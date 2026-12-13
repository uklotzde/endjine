// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of a local playlist with a Spotify playlist.

use std::{
    cell::OnceCell,
    collections::{HashMap, HashSet},
};

use anyhow::{Context as _, bail, ensure};
use sqlx::SqlitePool;
use tokio::task::block_in_place;

use crate::{
    OriginTrackRef, Playlist, PlaylistId, TrackFileResolver,
    playlist_sync::{
        InitialSync, ListEdit, LocalPlaylistItem, LocalTrack, MappingStatus, MappingStore,
        MatchOutcome, MatchThresholds, PairKey, ReportCandidate, ReportTrack, Side, SideChanges,
        SideItem, SyncReport, SyncState, TrackMetadata, UnpairedReason, UnpairedTrack,
        load_local_playlist, load_local_tracks, match_score, plan_list_edits, plan_sync,
        select_best_match,
    },
    read_audio_file_isrc,
};

use super::{
    client::{MAX_ITEMS_PER_REQUEST, SpotifyClient},
    model::{PlayableItem, PlaylistItem, Track},
};

/// Prefix of keys for unavailable items in a Spotify playlist.
///
/// These items have no URI and are only identified by their position.
const UNAVAILABLE_KEY_PREFIX: &str = "#unavailable:";

/// Number of the best library candidates whose ISRC is read from the file.
const MAX_ISRC_CANDIDATES: usize = 5;

/// Parameters of a synchronization.
#[derive(Debug, Clone)]
pub struct SpotifySyncParams<'a> {
    /// For reading the ISRC from audio files.
    pub resolver: &'a TrackFileResolver,

    /// Path of the local playlist, for identifying the state.
    pub local_playlist_path: &'a str,

    pub local_playlist_id: PlaylistId,

    pub spotify_playlist_id: &'a str,

    /// How to combine both playlists without a previous state.
    pub initial: InitialSync,

    /// The side that wins conflicts.
    pub preferred: Side,

    pub thresholds: MatchThresholds,

    /// Search Spotify for local tracks that are not contained in the Spotify playlist.
    pub search: bool,

    /// Apply the changes. Otherwise only report what would be changed.
    pub apply: bool,
}

/// Result of a synchronization.
#[derive(Debug, Clone)]
pub struct SpotifySyncOutcome {
    pub report: SyncReport,

    /// The new state after the changes have been applied successfully.
    ///
    /// `None` for a dry run.
    pub state: Option<SyncState>,
}

/// An entry of the local playlist.
struct LocalEntry {
    item: LocalPlaylistItem,
    key: String,
    pair: Option<PairKey>,
    ignored: bool,
    /// Lazily read from the file.
    isrc: OnceCell<Option<String>>,
    unpaired: Option<UnpairedTrack>,
}

/// A unique entry of the Spotify playlist.
struct RemoteEntry {
    key: String,
    /// Only for synchronizable tracks.
    track: Option<Track>,
    report: ReportTrack,
    pair: Option<PairKey>,
    ignored: bool,
    unpaired: Option<UnpairedTrack>,
}

/// Synchronizes a local playlist with a Spotify playlist.
///
/// New automatic matches are added to `mappings`, which should be saved
/// even after a dry run. The returned state must be saved after the changes
/// have been applied.
#[expect(clippy::too_many_lines, reason = "sequential steps")]
pub async fn sync_spotify_playlist(
    pool: &SqlitePool,
    client: &mut SpotifyClient,
    mappings: &mut MappingStore,
    state: Option<&SyncState>,
    params: &SpotifySyncParams<'_>,
) -> anyhow::Result<SpotifySyncOutcome> {
    let SpotifySyncParams {
        resolver,
        local_playlist_path,
        local_playlist_id,
        spotify_playlist_id,
        initial,
        preferred,
        thresholds,
        search,
        apply,
    } = *params;

    if let Some(state) = state {
        ensure!(
            state.local_playlist == local_playlist_path
                && state.remote_playlist == spotify_playlist_id,
            "the sync state belongs to the playlists \"{}\" and \"{}\"",
            state.local_playlist,
            state.remote_playlist
        );
    }

    // Read both playlists.
    let local_items = load_local_playlist(&mut *pool.acquire().await?, local_playlist_id)
        .await
        .context("load local playlist")?;
    log::info!(
        "Local playlist: {count} track(s)",
        count = local_items.len()
    );
    let spotify_playlist = client.playlist(spotify_playlist_id).await?;
    let snapshot_id = spotify_playlist.snapshot_id;
    let spotify_items = client.playlist_items(spotify_playlist_id).await?;
    ensure!(
        client.playlist(spotify_playlist_id).await?.snapshot_id == snapshot_id,
        "the Spotify playlist has been modified while reading it, please try again"
    );
    log::info!(
        "Spotify playlist \"{name}\": {count} item(s)",
        name = spotify_playlist.name,
        count = spotify_items.len()
    );

    let mut report = SyncReport {
        local_playlist: local_playlist_path.to_owned(),
        remote_playlist: spotify_playlist_id.to_owned(),
        applied: false,
        ..Default::default()
    };

    let mut local_entries = local_items
        .into_iter()
        .map(|item| LocalEntry {
            key: item.key(),
            item,
            pair: None,
            ignored: false,
            isrc: OnceCell::new(),
            unpaired: None,
        })
        .collect::<Vec<_>>();
    let (remote_current_keys, mut remote_entries) =
        remote_entries(&spotify_items, &mut report.remote_duplicates);

    // Pair tracks with existing mappings.
    lookup_mappings(mappings, &mut local_entries, &mut remote_entries);

    // Match unpaired tracks within both playlists.
    for entry in &mut local_entries {
        if entry.pair.is_some() || entry.ignored {
            continue;
        }
        let LocalPlaylistItem::Track(track) = &entry.item else {
            continue;
        };
        let isrc = local_isrc(resolver, track, &entry.isrc);
        let metadata = track.metadata(isrc.as_deref());
        if !metadata.is_matchable() {
            continue;
        }
        let candidates = remote_entries
            .iter()
            .filter(|remote| remote.pair.is_none() && !remote.ignored)
            .filter_map(|remote| remote.track.as_ref().map(|track| (remote, track)))
            .map(|(remote, track)| (remote.key.clone(), spotify_metadata(track)))
            .collect::<Vec<_>>();
        if let MatchOutcome::Matched { index, score } = select_best_match(
            &metadata,
            candidates.iter().map(|(_, metadata)| metadata),
            &thresholds,
        ) {
            let uri = &candidates[index].0;
            if mappings.insert_auto(&entry.key, uri, score.score) {
                log::debug!("Matched local track \"{}\" with {uri}", entry.key);
            }
        }
    }
    lookup_mappings(mappings, &mut local_entries, &mut remote_entries);

    // Match unpaired Spotify tracks with the local library.
    let mut library = None;
    if remote_entries
        .iter()
        .any(|entry| entry.pair.is_none() && !entry.ignored && entry.track.is_some())
    {
        log::info!("Loading local library for matching Spotify tracks...");
        let tracks = load_local_tracks(pool)
            .await
            .context("load local library")?;
        library = Some(Library::new(tracks));
    }
    if let Some(library) = &library {
        for entry in &mut remote_entries {
            if entry.pair.is_some() || entry.ignored {
                continue;
            }
            let Some(track) = &entry.track else {
                continue;
            };
            entry.unpaired = match_remote_with_library(
                resolver,
                library,
                mappings,
                track,
                &entry.report,
                &thresholds,
            );
        }
        lookup_mappings(mappings, &mut local_entries, &mut remote_entries);
    }

    // Search Spotify for unpaired local tracks.
    let search_count = local_entries
        .iter()
        .filter(|entry| entry.pair.is_none() && !entry.ignored)
        .count();
    if search && search_count > 0 {
        log::info!("Searching Spotify for {search_count} local track(s)...");
    }
    for (position, entry) in local_entries.iter_mut().enumerate() {
        if entry.pair.is_some() || entry.ignored {
            continue;
        }
        let LocalPlaylistItem::Track(track) = &entry.item else {
            entry.unpaired = Some(UnpairedTrack {
                track: ReportTrack {
                    key: entry.key.clone(),
                    position: Some(position),
                    ..Default::default()
                },
                reason: UnpairedReason::InsufficientMetadata,
                candidates: Vec::new(),
                message: Some("the track is missing in the library".to_owned()),
            });
            continue;
        };
        let isrc = local_isrc(resolver, track, &entry.isrc);
        let report_track = track.report_track(Some(position), isrc.as_deref());
        let metadata = track.metadata(isrc.as_deref());
        if !metadata.is_matchable() {
            entry.unpaired = Some(UnpairedTrack {
                track: report_track,
                reason: UnpairedReason::InsufficientMetadata,
                candidates: Vec::new(),
                message: None,
            });
            continue;
        }
        if !search {
            entry.unpaired = Some(UnpairedTrack {
                track: report_track,
                reason: UnpairedReason::NotFound,
                candidates: Vec::new(),
                message: Some(
                    "not found in the Spotify playlist, searching is disabled".to_owned(),
                ),
            });
            continue;
        }
        entry.unpaired = Some(
            match search_spotify(client, mappings, &entry.key, &metadata, &thresholds).await {
                Ok(None) => {
                    lookup_local_mapping(mappings, entry);
                    continue;
                }
                Ok(Some((reason, candidates))) => UnpairedTrack {
                    track: report_track,
                    reason,
                    candidates,
                    message: None,
                },
                Err(err) => {
                    log::warn!(
                        "Failed to search for local track \"{}\": {err:#}",
                        entry.key
                    );
                    UnpairedTrack {
                        track: report_track,
                        reason: UnpairedReason::Failed,
                        candidates: Vec::new(),
                        message: Some(format!("{err:#}")),
                    }
                }
            },
        );
    }
    lookup_mappings(mappings, &mut local_entries, &mut remote_entries);

    // Paired Spotify tracks must be available locally.
    let local_refs = local_entries
        .iter()
        .map(|entry| (entry.key.clone(), entry.item.track_ref()))
        .collect::<HashMap<_, _>>();
    for entry in &mut remote_entries {
        let Some(pair) = entry.pair.clone() else {
            continue;
        };
        if local_refs.contains_key(&pair.local)
            || library
                .as_ref()
                .is_some_and(|library| library.track_ref(&pair.local).is_some())
        {
            continue;
        }
        if library.is_none() {
            let tracks = load_local_tracks(pool)
                .await
                .context("load local library")?;
            library = Some(Library::new(tracks));
        }
        if library
            .as_ref()
            .and_then(|library| library.track_ref(&pair.local))
            .is_none()
        {
            entry.pair = None;
            entry.unpaired = Some(UnpairedTrack {
                track: entry.report.clone(),
                reason: UnpairedReason::NotFound,
                candidates: Vec::new(),
                message: Some(format!(
                    "the mapped local track \"{}\" is missing in the library",
                    pair.local
                )),
            });
        }
    }

    // Plan the synchronization.
    let local_side = local_entries
        .iter()
        .map(|entry| side_item(entry.pair.as_ref(), &entry.key))
        .collect::<Vec<_>>();
    let remote_side = remote_entries
        .iter()
        .map(|entry| side_item(entry.pair.as_ref(), &entry.key))
        .collect::<Vec<_>>();
    let plan = plan_sync(
        state.map(|state| state.base.as_slice()),
        &local_side,
        &remote_side,
        initial,
        preferred,
    );

    let local_current_keys = local_entries
        .iter()
        .map(|entry| entry.key.clone())
        .collect::<Vec<_>>();
    let local_target_keys = plan
        .local_target
        .iter()
        .map(|item| match item {
            SideItem::Paired(pair) => pair.local.clone(),
            SideItem::Unpaired(key) => key.clone(),
        })
        .collect::<Vec<_>>();
    let local_target_refs = local_target_keys
        .iter()
        .map(|key| {
            local_refs
                .get(key)
                .copied()
                .or_else(|| library.as_ref().and_then(|library| library.track_ref(key)))
                .with_context(|| format!("unknown local track \"{key}\""))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let remote_target_keys = plan
        .remote_target
        .iter()
        .map(|item| match item {
            SideItem::Paired(pair) => pair.remote.clone(),
            SideItem::Unpaired(key) => key.clone(),
        })
        .collect::<Vec<_>>();
    let remote_edits = plan_list_edits(
        &remote_current_keys,
        &remote_target_keys,
        MAX_ITEMS_PER_REQUEST,
    );
    for edit in &remote_edits {
        let keys = match edit {
            ListEdit::Remove { items } | ListEdit::Insert { items, .. } => items.as_slice(),
            ListEdit::Move { .. } => &[],
        };
        if let Some(key) = keys
            .iter()
            .find(|key| key.starts_with(UNAVAILABLE_KEY_PREFIX))
        {
            bail!("unexpected modification of unavailable Spotify playlist item {key}");
        }
    }

    // Fill the report.
    report.local_changes = side_changes(&local_current_keys, &local_target_keys);
    report.remote_changes = side_changes(&unique(&remote_current_keys), &remote_target_keys);
    report.conflicts = plan.conflicts.into_iter().map(Into::into).collect();
    for entry in &local_entries {
        if entry.ignored {
            report.local_ignored += 1;
        } else if entry.pair.is_none()
            && let Some(unpaired) = &entry.unpaired
        {
            report.local_unpaired.push(unpaired.clone());
        }
    }
    for entry in &remote_entries {
        if entry.ignored {
            report.remote_ignored += 1;
        } else if entry.pair.is_none() {
            report
                .remote_unpaired
                .push(entry.unpaired.clone().unwrap_or_else(|| UnpairedTrack {
                    track: entry.report.clone(),
                    reason: UnpairedReason::NotFound,
                    candidates: Vec::new(),
                    message: None,
                }));
        }
    }

    if !apply {
        return Ok(SpotifySyncOutcome {
            report,
            state: None,
        });
    }

    // Apply the changes.
    let local_modified = local_current_keys != local_target_keys;
    let mut snapshot_id = snapshot_id;
    if local_modified || !remote_edits.is_empty() {
        ensure!(
            client.playlist(spotify_playlist_id).await?.snapshot_id == snapshot_id,
            "the Spotify playlist has been modified concurrently, please try again"
        );
        // The local changes are only committed after the Spotify playlist
        // has been modified successfully.
        let mut tx = pool.begin().await?;
        if local_modified {
            log::info!(
                "Updating local playlist \"{local_playlist_path}\" with {count} track(s)",
                count = local_target_refs.len()
            );
            let ignored =
                Playlist::replace_tracks(&mut tx, local_playlist_id, local_target_refs).await?;
            ensure!(
                ignored.is_empty(),
                "unexpected duplicate tracks in local playlist"
            );
        }
        if !remote_edits.is_empty() {
            log::info!(
                "Updating Spotify playlist with {count} operation(s)",
                count = remote_edits.len()
            );
        }
        for edit in remote_edits {
            snapshot_id = apply_remote_edit(client, spotify_playlist_id, edit, &snapshot_id)
                .await
                .context("modify Spotify playlist, the local playlist remains unmodified")?;
        }
        verify_remote(client, spotify_playlist_id, &remote_target_keys).await?;
        tx.commit().await?;
        let local_keys = load_local_playlist(&mut *pool.acquire().await?, local_playlist_id)
            .await?
            .into_iter()
            .map(|item| item.key())
            .collect::<Vec<_>>();
        ensure!(
            local_keys == local_target_keys,
            "the local playlist does not match the expected contents after updating it"
        );
        snapshot_id = client.playlist(spotify_playlist_id).await?.snapshot_id;
    }
    report.applied = true;

    let state = SyncState::new(
        local_playlist_path.to_owned(),
        spotify_playlist_id.to_owned(),
        Some(snapshot_id),
        plan.merged,
    );
    Ok(SpotifySyncOutcome {
        report,
        state: Some(state),
    })
}

/// Classifies the items of the Spotify playlist.
///
/// Returns the keys of all items in order, including duplicates,
/// and the unique entries.
fn remote_entries(
    items: &[PlaylistItem],
    duplicates: &mut Vec<ReportTrack>,
) -> (Vec<String>, Vec<RemoteEntry>) {
    let mut keys = Vec::with_capacity(items.len());
    let mut entries = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for (position, item) in items.iter().enumerate() {
        let (key, track, report, unsupported) = match item.playable() {
            Some(PlayableItem::Track(track)) => {
                let report = spotify_report_track(track, Some(position));
                if item.is_local || track.is_local {
                    (track.uri.clone(), None, report, Some("local file"))
                } else {
                    (track.uri.clone(), Some(track.clone()), report, None)
                }
            }
            Some(PlayableItem::Episode(episode)) => (
                episode.uri.clone(),
                None,
                ReportTrack {
                    key: episode.uri.clone(),
                    title: Some(episode.name.clone()),
                    position: Some(position),
                    ..Default::default()
                },
                Some("podcast episode"),
            ),
            Some(PlayableItem::Unknown) | None => {
                let key = format!("{UNAVAILABLE_KEY_PREFIX}{position}");
                (
                    key.clone(),
                    None,
                    ReportTrack {
                        key,
                        position: Some(position),
                        ..Default::default()
                    },
                    Some("unavailable"),
                )
            }
        };
        keys.push(key.clone());
        if !seen.insert(key.clone()) {
            duplicates.push(report);
            continue;
        }
        let unpaired = unsupported.map(|message| UnpairedTrack {
            track: report.clone(),
            reason: UnpairedReason::Unsupported,
            candidates: Vec::new(),
            message: Some(message.to_owned()),
        });
        entries.push(RemoteEntry {
            key,
            track,
            report,
            pair: None,
            ignored: false,
            unpaired,
        });
    }
    (keys, entries)
}

fn lookup_mappings(
    mappings: &MappingStore,
    local_entries: &mut [LocalEntry],
    remote_entries: &mut [RemoteEntry],
) {
    for entry in local_entries {
        if entry.pair.is_none() && !entry.ignored {
            lookup_local_mapping(mappings, entry);
        }
    }
    for entry in remote_entries {
        if entry.pair.is_some() || entry.ignored || entry.track.is_none() {
            continue;
        }
        let Some(mapping) = mappings.find_by_remote(&entry.key) else {
            continue;
        };
        if mapping.status == MappingStatus::Ignored {
            entry.ignored = true;
        } else {
            entry.pair = mapping.pair();
        }
    }
}

fn lookup_local_mapping(mappings: &MappingStore, entry: &mut LocalEntry) {
    if !matches!(entry.item, LocalPlaylistItem::Track(_)) {
        return;
    }
    let Some(mapping) = mappings.find_by_local(&entry.key) else {
        return;
    };
    if mapping.status == MappingStatus::Ignored {
        entry.ignored = true;
    } else {
        entry.pair = mapping.pair();
    }
}

fn side_item(pair: Option<&PairKey>, key: &str) -> SideItem<PairKey, String> {
    pair.map_or_else(
        || SideItem::Unpaired(key.to_owned()),
        |pair| SideItem::Paired(pair.clone()),
    )
}

fn unique(keys: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    keys.iter()
        .filter(|key| seen.insert(*key))
        .cloned()
        .collect()
}

fn side_changes(current: &[String], target: &[String]) -> SideChanges {
    let current_set = current.iter().collect::<HashSet<_>>();
    let target_set = target.iter().collect::<HashSet<_>>();
    let added = target
        .iter()
        .filter(|key| !current_set.contains(key))
        .cloned()
        .collect();
    let removed = current
        .iter()
        .filter(|key| !target_set.contains(key))
        .cloned()
        .collect();
    let common_current = current
        .iter()
        .filter(|key| target_set.contains(key))
        .collect::<Vec<_>>();
    let common_target = target
        .iter()
        .filter(|key| current_set.contains(key))
        .collect::<Vec<_>>();
    SideChanges {
        added,
        removed,
        reordered: common_current != common_target,
    }
}

/// Reads the ISRC of a local track once.
fn local_isrc(
    resolver: &TrackFileResolver,
    track: &LocalTrack,
    cached: &OnceCell<Option<String>>,
) -> Option<String> {
    cached
        .get_or_init(|| read_local_isrc(resolver, track))
        .clone()
}

fn read_local_isrc(resolver: &TrackFileResolver, track: &LocalTrack) -> Option<String> {
    let path = track.path.as_deref()?;
    let file_path = resolver
        .resolve(path)
        .inspect_err(|err| log::debug!("Failed to resolve track path \"{path}\": {err:#}"))
        .ok()?;
    block_in_place(|| read_audio_file_isrc(&file_path))
        .inspect_err(|err| {
            log::debug!(
                "Failed to read ISRC from file \"{}\": {err:#}",
                file_path.display()
            );
        })
        .ok()
        .flatten()
}

fn spotify_metadata(track: &Track) -> TrackMetadata {
    TrackMetadata::new(
        &track.name,
        track.artists.iter().map(|artist| artist.name.as_str()),
        track.album_name(),
        track.duration_secs(),
        track.isrc(),
    )
}

fn spotify_report_track(track: &Track, position: Option<usize>) -> ReportTrack {
    ReportTrack {
        key: track.uri.clone(),
        artist: Some(track.artist_names()).filter(|artist| !artist.is_empty()),
        title: Some(track.name.clone()),
        album: track.album_name().map(ToOwned::to_owned),
        duration_secs: track.duration_secs(),
        isrc: track.isrc().map(ToOwned::to_owned),
        position,
    }
}

/// The local library, prepared for matching.
struct Library {
    tracks: Vec<LocalTrack>,
    metadata: Vec<TrackMetadata>,
    by_key: HashMap<String, usize>,
    /// Indexes of the tracks by the words of their title and artists.
    by_word: HashMap<String, Vec<usize>>,
}

/// Words of the title and the artists.
fn metadata_words(metadata: &TrackMetadata) -> impl Iterator<Item = &str> {
    metadata
        .artists
        .iter()
        .chain(std::iter::once(&metadata.title))
        .flat_map(|text| text.split(' '))
        .filter(|word| !word.is_empty())
}

impl Library {
    fn new(tracks: Vec<LocalTrack>) -> Self {
        let metadata = tracks
            .iter()
            .map(|track| track.metadata(None))
            .collect::<Vec<_>>();
        let by_key = tracks
            .iter()
            .enumerate()
            .map(|(index, track)| (track.key.clone(), index))
            .collect();
        let mut by_word = HashMap::<String, Vec<usize>>::new();
        for (index, metadata) in metadata.iter().enumerate() {
            for word in metadata_words(metadata) {
                let indexes = by_word.entry(word.to_owned()).or_default();
                // Words might occur repeatedly in the same track.
                if indexes.last() != Some(&index) {
                    indexes.push(index);
                }
            }
        }
        Self {
            tracks,
            metadata,
            by_key,
            by_word,
        }
    }

    /// Indexes of all tracks that share at least one word with the given metadata.
    ///
    /// Other tracks could not reach the minimum similarity of both
    /// the title and the artists.
    fn candidate_indexes(&self, metadata: &TrackMetadata) -> Vec<usize> {
        let mut indexes = metadata_words(metadata)
            .filter_map(|word| self.by_word.get(word))
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        indexes.sort_unstable();
        indexes.dedup();
        indexes
    }

    fn track_ref(&self, key: &str) -> Option<OriginTrackRef> {
        self.by_key
            .get(key)
            .map(|&index| self.tracks[index].track_ref)
    }
}

/// Matches a Spotify track with the local library.
///
/// The best candidates by metadata are verified by their ISRC, which is
/// read from the files. Adds a mapping for an unambiguous match and returns
/// `None`. Otherwise returns the report of the unpaired track.
fn match_remote_with_library(
    resolver: &TrackFileResolver,
    library: &Library,
    mappings: &mut MappingStore,
    track: &Track,
    report_track: &ReportTrack,
    thresholds: &MatchThresholds,
) -> Option<UnpairedTrack> {
    let metadata = spotify_metadata(track);
    let mut scored = library
        .candidate_indexes(&metadata)
        .into_iter()
        .map(|index| {
            (
                index,
                match_score(&metadata, &library.metadata[index]).score,
            )
        })
        .filter(|(_, score)| *score >= thresholds.candidate)
        .collect::<Vec<_>>();
    scored.sort_by(|(_, lhs), (_, rhs)| rhs.total_cmp(lhs));
    scored.truncate(MAX_ISRC_CANDIDATES);
    let candidates = scored
        .iter()
        .map(|&(index, _)| {
            let local = &library.tracks[index];
            let isrc = metadata
                .isrc
                .is_some()
                .then(|| read_local_isrc(resolver, local))
                .flatten();
            (local, isrc)
        })
        .collect::<Vec<_>>();
    let candidate_metadata = candidates
        .iter()
        .map(|(local, isrc)| local.metadata(isrc.as_deref()))
        .collect::<Vec<_>>();
    let report_candidate = |index: usize, score: f64| {
        let (local, isrc) = &candidates[index];
        ReportCandidate {
            track: local.report_track(None, isrc.as_deref()),
            score,
        }
    };
    match select_best_match(&metadata, &candidate_metadata, thresholds) {
        MatchOutcome::Matched { index, score } => {
            let local = candidates[index].0;
            if mappings.insert_auto(&local.key, &track.uri, score.score) {
                log::debug!("Matched {} with local track \"{}\"", track.uri, local.key);
                return None;
            }
            Some(UnpairedTrack {
                track: report_track.clone(),
                reason: UnpairedReason::CandidateAlreadyPaired,
                candidates: vec![report_candidate(index, score.score)],
                message: None,
            })
        }
        MatchOutcome::Ambiguous { candidates } => Some(UnpairedTrack {
            track: report_track.clone(),
            reason: UnpairedReason::Ambiguous,
            candidates: candidates
                .into_iter()
                .map(|(index, score)| report_candidate(index, score.score))
                .collect(),
            message: None,
        }),
        MatchOutcome::Unmatched => Some(UnpairedTrack {
            track: report_track.clone(),
            reason: UnpairedReason::NotFound,
            candidates: Vec::new(),
            message: Some("not found in the local library".to_owned()),
        }),
    }
}

/// Searches Spotify for a local track.
///
/// Adds a mapping for an unambiguous match and returns `None`.
/// Otherwise returns the reason and the candidates.
async fn search_spotify(
    client: &mut SpotifyClient,
    mappings: &mut MappingStore,
    local_key: &str,
    metadata: &TrackMetadata,
    thresholds: &MatchThresholds,
) -> anyhow::Result<Option<(UnpairedReason, Vec<ReportCandidate>)>> {
    let mut tracks = Vec::new();
    if let Some(isrc) = &metadata.isrc {
        tracks = client.search_tracks(&format!("isrc:{isrc}")).await?;
    }
    if !tracks.iter().any(|track| {
        track
            .isrc()
            .is_some_and(|isrc| Some(isrc) == metadata.isrc.as_deref())
    }) {
        for query in search_queries(metadata) {
            let mut found = client.search_tracks(&query).await?;
            found.retain(|track| tracks.iter().all(|other: &Track| other.uri != track.uri));
            let any_found = !found.is_empty();
            tracks.extend(found);
            if any_found {
                break;
            }
        }
    }
    let candidates = tracks.iter().map(spotify_metadata).collect::<Vec<_>>();
    let report_candidate = |index: usize, score: f64| ReportCandidate {
        track: spotify_report_track(&tracks[index], None),
        score,
    };
    match select_best_match(metadata, &candidates, thresholds) {
        MatchOutcome::Matched { index, score } => {
            let uri = &tracks[index].uri;
            if mappings.insert_auto(local_key, uri, score.score) {
                log::debug!("Found {uri} for local track \"{local_key}\"");
                return Ok(None);
            }
            Ok(Some((
                UnpairedReason::CandidateAlreadyPaired,
                vec![report_candidate(index, score.score)],
            )))
        }
        MatchOutcome::Ambiguous { candidates } => Ok(Some((
            UnpairedReason::Ambiguous,
            candidates
                .into_iter()
                .map(|(index, score)| report_candidate(index, score.score))
                .collect(),
        ))),
        MatchOutcome::Unmatched => Ok(Some((UnpairedReason::NotFound, Vec::new()))),
    }
}

/// Search queries from the most to the least specific.
fn search_queries(metadata: &TrackMetadata) -> Vec<String> {
    let clean = |text: &str| text.replace('"', "");
    let title = clean(&metadata.title);
    let Some(artist) = metadata.artists.first().map(|artist| clean(artist)) else {
        return vec![title];
    };
    vec![
        format!("track:\"{title}\" artist:\"{artist}\""),
        format!("{title} {artist}"),
    ]
}

async fn apply_remote_edit(
    client: &mut SpotifyClient,
    playlist_id: &str,
    edit: ListEdit<String>,
    snapshot_id: &str,
) -> anyhow::Result<String> {
    let mut snapshot_id = snapshot_id.to_owned();
    match edit {
        ListEdit::Remove { items } => {
            for chunk in items.chunks(MAX_ITEMS_PER_REQUEST) {
                log::debug!("Removing {} item(s)", chunk.len());
                snapshot_id = client
                    .remove_items(playlist_id, chunk, &snapshot_id)
                    .await?;
            }
        }
        ListEdit::Move {
            from,
            insert_before,
        } => {
            log::debug!("Moving item from {from} before {insert_before}");
            snapshot_id = client
                .move_item(playlist_id, from, insert_before, &snapshot_id)
                .await?;
        }
        ListEdit::Insert { position, items } => {
            log::debug!("Inserting {} item(s) at {position}", items.len());
            snapshot_id = client.add_items(playlist_id, &items, position).await?;
        }
    }
    Ok(snapshot_id)
}

/// Verifies the contents of the Spotify playlist after modifying it.
///
/// Unavailable items are only compared by their number, because their
/// keys depend on the position.
async fn verify_remote(
    client: &mut SpotifyClient,
    playlist_id: &str,
    target_keys: &[String],
) -> anyhow::Result<()> {
    let items = client.playlist_items(playlist_id).await?;
    let (keys, _) = remote_entries(&items, &mut Vec::new());
    let available = |keys: &[String]| {
        keys.iter()
            .filter(|key| !key.starts_with(UNAVAILABLE_KEY_PREFIX))
            .cloned()
            .collect::<Vec<_>>()
    };
    ensure!(
        keys.len() == target_keys.len() && available(&keys) == available(target_keys),
        "the Spotify playlist does not match the expected contents after updating it"
    );
    Ok(())
}
