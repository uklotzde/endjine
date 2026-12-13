// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of a local playlist with a Spotify playlist.

use std::{cell::OnceCell, collections::HashSet, fmt};

use anyhow::{Context as _, bail, ensure};
use itertools::Itertools as _;
use sqlx::SqlitePool;
use tokio::task::block_in_place;

use crate::{
    OriginTrackRef, Playlist, PlaylistId, TrackFileResolver,
    playlist_sync::{
        InitialSync, ListEdit, LocalLibrary, LocalPlaylistItem, LocalTrack, Mapping, MappingStatus,
        MappingStore, MatchOutcome, MatchThresholds, MergeConflict, PairKey, ReportCandidate,
        ReportConflict, ReportTrack, Side, SideChanges, SideItem, SyncPlan, SyncReport, SyncState,
        TrackMetadata, UnpairedReason, UnpairedTrack, load_local_playlist, load_local_tracks,
        plan_list_edits, plan_sync, select_best_match,
    },
    read_audio_file_isrc,
};

use super::{
    client::{MAX_ITEMS_PER_REQUEST, SpotifyClient},
    model::{PlayableItem, PlaylistItem, Track},
};

/// Identifies an item of the Spotify playlist.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RemoteKey {
    /// An item with a URI.
    Uri(String),

    /// An unavailable item without a URI.
    ///
    /// Only identified by its position when reading the playlist. It is
    /// never removed or inserted, i.e. only moved along with other items.
    Unavailable { position: usize },
}

impl RemoteKey {
    fn uri(&self) -> Option<&str> {
        match self {
            Self::Uri(uri) => Some(uri),
            Self::Unavailable { .. } => None,
        }
    }
}

impl fmt::Display for RemoteKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uri(uri) => f.write_str(uri),
            Self::Unavailable { position } => write!(f, "unavailable:{position}"),
        }
    }
}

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

/// Pairing status of a playlist entry.
enum Status {
    /// Not paired yet.
    Pending,
    Paired(PairKey),
    Ignored,
    /// Not paired, but might still be paired by a mapping.
    Unpaired(UnpairedTrack),
}

impl Status {
    /// Checks if the entry might still be paired.
    const fn is_open(&self) -> bool {
        matches!(self, Self::Pending | Self::Unpaired(_))
    }

    const fn pair(&self) -> Option<&PairKey> {
        match self {
            Self::Paired(pair) => Some(pair),
            _ => None,
        }
    }

    /// Pairs or ignores an open entry according to its mapping.
    fn apply_mapping(&mut self, mapping: Option<&Mapping>) {
        let Some(mapping) = mapping.filter(|_| self.is_open()) else {
            return;
        };
        if mapping.status == MappingStatus::Ignored {
            *self = Self::Ignored;
        } else if let Some(pair) = mapping.pair() {
            *self = Self::Paired(pair);
        }
    }
}

/// An entry of the local playlist.
struct LocalEntry {
    item: LocalPlaylistItem,
    key: String,
    status: Status,
    /// Lazily read from the file.
    isrc: OnceCell<Option<String>>,
}

impl LocalEntry {
    const fn track(&self) -> Option<&LocalTrack> {
        match &self.item {
            LocalPlaylistItem::Track(track) => Some(track),
            LocalPlaylistItem::Missing(_) => None,
        }
    }

    fn isrc(&self, resolver: &TrackFileResolver) -> Option<String> {
        let track = self.track()?;
        self.isrc
            .get_or_init(|| read_local_isrc(resolver, track))
            .clone()
    }
}

/// A synchronizable Spotify track.
struct RemoteTrack {
    track: Track,
    metadata: TrackMetadata,
}

/// A unique entry of the Spotify playlist.
struct RemoteEntry {
    key: RemoteKey,
    /// Only for synchronizable tracks.
    track: Option<RemoteTrack>,
    report: ReportTrack,
    status: Status,
}

/// Both playlists during pairing.
struct Entries {
    local: Vec<LocalEntry>,
    remote: Vec<RemoteEntry>,
}

impl Entries {
    /// Pairs or ignores open entries according to their mappings.
    fn apply_mappings(&mut self, mappings: &MappingStore) {
        for entry in &mut self.local {
            if entry.track().is_some() {
                entry
                    .status
                    .apply_mapping(mappings.find_by_local(&entry.key));
            }
        }
        for entry in &mut self.remote {
            if let Some(RemoteTrack { track, .. }) = &entry.track {
                entry
                    .status
                    .apply_mapping(mappings.find_by_remote(&track.uri));
            }
        }
    }
}

/// Synchronizes a local playlist with a Spotify playlist.
///
/// New automatic matches are added to `mappings`, which should be saved
/// even after a dry run. The returned state must be saved after the changes
/// have been applied.
pub async fn sync_spotify_playlist(
    pool: &SqlitePool,
    client: &mut SpotifyClient,
    mappings: &mut MappingStore,
    state: Option<&SyncState>,
    params: &SpotifySyncParams<'_>,
) -> anyhow::Result<SpotifySyncOutcome> {
    let SpotifySyncParams {
        local_playlist_path,
        spotify_playlist_id,
        initial,
        preferred,
        apply,
        ..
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

    let mut report = SyncReport {
        local_playlist: local_playlist_path.to_owned(),
        remote_playlist: spotify_playlist_id.to_owned(),
        ..Default::default()
    };
    let (mut entries, remote_current_keys, snapshot_id) =
        read_playlists(pool, client, params, &mut report.remote_duplicates).await?;

    let mut library = None;
    pair_entries(pool, client, mappings, params, &mut entries, &mut library).await?;

    // Plan the synchronization.
    let plan = plan_sync(
        state.map(|state| state.base.as_slice()),
        &side_items(
            entries
                .local
                .iter()
                .map(|entry| (&entry.key, &entry.status)),
        ),
        &side_items(
            entries
                .remote
                .iter()
                .map(|entry| (&entry.key, &entry.status)),
        ),
        initial,
        preferred,
    );
    let local_current_keys = entries
        .local
        .iter()
        .map(|entry| entry.key.clone())
        .collect::<Vec<_>>();
    let local_target_keys = target_keys(&plan.local_target, |pair| pair.local.clone());
    let remote_target_keys = target_keys(&plan.remote_target, |pair| {
        RemoteKey::Uri(pair.remote.clone())
    });
    let local_target_refs = local_track_refs(&local_target_keys, &entries, library.as_ref())?;
    let remote_edits = plan_remote_edits(&remote_current_keys, &remote_target_keys)?;

    report.local_changes = SideChanges::between(&local_current_keys, &local_target_keys);
    report.remote_changes = SideChanges::between(
        &remote_current_keys
            .iter()
            .unique()
            .cloned()
            .collect::<Vec<_>>(),
        &remote_target_keys,
    );
    fill_report(&mut report, entries, plan.conflicts);

    if !apply {
        return Ok(SpotifySyncOutcome {
            report,
            state: None,
        });
    }

    let local_target = (local_current_keys != local_target_keys)
        .then_some((local_target_refs, local_target_keys.as_slice()));
    let snapshot_id = apply_changes(
        pool,
        client,
        params,
        snapshot_id,
        local_target,
        remote_edits,
        &remote_target_keys,
    )
    .await?;
    report.applied = true;

    let SyncPlan { merged, .. } = plan;
    let state = SyncState::new(
        local_playlist_path.to_owned(),
        spotify_playlist_id.to_owned(),
        Some(snapshot_id),
        merged,
    );
    Ok(SpotifySyncOutcome {
        report,
        state: Some(state),
    })
}

/// Reads both playlists.
///
/// Returns the entries, the keys of all Spotify playlist items including
/// duplicates, and the snapshot id of the Spotify playlist.
async fn read_playlists(
    pool: &SqlitePool,
    client: &mut SpotifyClient,
    params: &SpotifySyncParams<'_>,
    remote_duplicates: &mut Vec<ReportTrack>,
) -> anyhow::Result<(Entries, Vec<RemoteKey>, String)> {
    let SpotifySyncParams {
        local_playlist_id,
        spotify_playlist_id,
        ..
    } = *params;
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

    let local = local_items
        .into_iter()
        .map(|item| LocalEntry {
            key: item.key(),
            item,
            status: Status::Pending,
            isrc: OnceCell::new(),
        })
        .collect();
    let (remote_current_keys, remote) = remote_entries(&spotify_items, remote_duplicates);
    Ok((Entries { local, remote }, remote_current_keys, snapshot_id))
}

/// Pairs the entries of both playlists.
///
/// 1. Existing mappings.
/// 2. Matching within both playlists.
/// 3. Matching Spotify tracks with the local library.
/// 4. Searching Spotify for local tracks.
///
/// Finally, paired Spotify tracks must be available locally.
async fn pair_entries(
    pool: &SqlitePool,
    client: &mut SpotifyClient,
    mappings: &mut MappingStore,
    params: &SpotifySyncParams<'_>,
    entries: &mut Entries,
    library: &mut Option<LocalLibrary>,
) -> anyhow::Result<()> {
    let SpotifySyncParams {
        resolver,
        thresholds,
        search,
        ..
    } = *params;

    entries.apply_mappings(mappings);
    match_within_playlists(mappings, entries, resolver, &thresholds);
    entries.apply_mappings(mappings);
    if entries
        .remote
        .iter()
        .any(|entry| entry.status.is_open() && entry.track.is_some())
    {
        let library = load_library(pool, library).await?;
        match_with_library(mappings, entries, library, resolver, &thresholds);
        entries.apply_mappings(mappings);
    }
    search_local_tracks(client, mappings, entries, resolver, &thresholds, search).await;
    entries.apply_mappings(mappings);
    ensure_local_availability(pool, entries, library).await
}

/// Matches unpaired tracks within both playlists.
fn match_within_playlists(
    mappings: &mut MappingStore,
    entries: &Entries,
    resolver: &TrackFileResolver,
    thresholds: &MatchThresholds,
) {
    for entry in &entries.local {
        if !entry.status.is_open() {
            continue;
        }
        let Some(track) = entry.track() else {
            continue;
        };
        let metadata = track.metadata(entry.isrc(resolver).as_deref());
        if !metadata.is_matchable() {
            continue;
        }
        let (keys, candidates): (Vec<_>, Vec<_>) = entries
            .remote
            .iter()
            .filter(|remote| remote.status.is_open())
            .filter_map(|remote| {
                let RemoteTrack { track, metadata } = remote.track.as_ref()?;
                Some((&track.uri, metadata))
            })
            .unzip();
        if let MatchOutcome::Matched { index, score } =
            select_best_match(&metadata, candidates, thresholds)
        {
            mappings.insert_auto(&entry.key, keys[index], score.score);
        }
    }
}

/// Matches unpaired Spotify tracks with the local library.
fn match_with_library(
    mappings: &mut MappingStore,
    entries: &mut Entries,
    library: &LocalLibrary,
    resolver: &TrackFileResolver,
    thresholds: &MatchThresholds,
) {
    for entry in &mut entries.remote {
        if !entry.status.is_open() {
            continue;
        }
        let Some(RemoteTrack { track, metadata }) = &entry.track else {
            continue;
        };
        let outcome = library.find(metadata, thresholds, |local| {
            read_local_isrc(resolver, local)
        });
        let report_candidate = |index: usize, score: f64| ReportCandidate {
            track: library.tracks()[index].report_track(None, library.isrc(index)),
            score,
        };
        if let Some((reason, candidates)) = resolve_outcome(
            outcome,
            |index, score| mappings.insert_auto(&library.tracks()[index].key, &track.uri, score),
            report_candidate,
        ) {
            let unpaired =
                UnpairedTrack::new(entry.report.clone(), reason).with_candidates(candidates);
            entry.status = Status::Unpaired(if reason == UnpairedReason::NotFound {
                unpaired.with_message("not found in the local library")
            } else {
                unpaired
            });
        }
    }
}

/// Searches Spotify for unpaired local tracks.
async fn search_local_tracks(
    client: &mut SpotifyClient,
    mappings: &mut MappingStore,
    entries: &mut Entries,
    resolver: &TrackFileResolver,
    thresholds: &MatchThresholds,
    search: bool,
) {
    let search_count = entries
        .local
        .iter()
        .filter(|entry| entry.status.is_open())
        .count();
    if search && search_count > 0 {
        log::info!("Searching Spotify for {search_count} local track(s)...");
    }
    for (position, entry) in entries.local.iter_mut().enumerate() {
        if !entry.status.is_open() {
            continue;
        }
        let Some(track) = entry.track() else {
            let report_track = ReportTrack {
                key: entry.key.clone(),
                position: Some(position),
                ..Default::default()
            };
            entry.status =
                Status::Unpaired(UnpairedTrack::new(report_track, UnpairedReason::Missing));
            continue;
        };
        let isrc = entry.isrc(resolver);
        let report_track = track.report_track(Some(position), isrc.as_deref());
        let metadata = track.metadata(isrc.as_deref());
        let unpaired = if !metadata.is_matchable() {
            UnpairedTrack::new(report_track, UnpairedReason::InsufficientMetadata)
        } else if !search {
            UnpairedTrack::new(report_track, UnpairedReason::NotFound)
                .with_message("not found in the Spotify playlist, searching is disabled")
        } else {
            match search_spotify(client, mappings, &entry.key, &metadata, thresholds).await {
                Ok(None) => {
                    entry
                        .status
                        .apply_mapping(mappings.find_by_local(&entry.key));
                    continue;
                }
                Ok(Some((reason, candidates))) => {
                    UnpairedTrack::new(report_track, reason).with_candidates(candidates)
                }
                Err(err) => {
                    log::warn!(
                        "Failed to search for local track \"{}\": {err:#}",
                        entry.key
                    );
                    UnpairedTrack::new(report_track, UnpairedReason::Failed)
                        .with_message(format!("{err:#}"))
                }
            }
        };
        entry.status = Status::Unpaired(unpaired);
    }
}

/// Unpairs Spotify tracks whose mapped local track is missing in the library.
async fn ensure_local_availability(
    pool: &SqlitePool,
    entries: &mut Entries,
    library: &mut Option<LocalLibrary>,
) -> anyhow::Result<()> {
    for entry in &mut entries.remote {
        let Some(local_key) = entry.status.pair().map(|pair| pair.local.clone()) else {
            continue;
        };
        if entries.local.iter().any(|local| local.key == local_key) {
            continue;
        }
        let library = load_library(pool, library).await?;
        if library.track_ref(&local_key).is_none() {
            entry.status = Status::Unpaired(
                UnpairedTrack::new(entry.report.clone(), UnpairedReason::NotFound).with_message(
                    format!("the mapped local track \"{local_key}\" is missing in the library"),
                ),
            );
        }
    }
    Ok(())
}

/// Loads the local library once.
async fn load_library<'a>(
    pool: &SqlitePool,
    library: &'a mut Option<LocalLibrary>,
) -> anyhow::Result<&'a LocalLibrary> {
    if library.is_none() {
        log::info!("Loading local library for matching Spotify tracks...");
        let tracks = load_local_tracks(pool)
            .await
            .context("load local library")?;
        *library = Some(LocalLibrary::new(tracks));
    }
    Ok(library.as_ref().expect("loaded"))
}

/// Resolves the outcome of matching a track.
///
/// `insert` adds the mapping for a match and returns `false` if the
/// candidate is already paired. Returns `None` if the mapping has been
/// added, otherwise the reason and the candidates.
fn resolve_outcome(
    outcome: MatchOutcome,
    insert: impl FnOnce(usize, f64) -> bool,
    report_candidate: impl Fn(usize, f64) -> ReportCandidate,
) -> Option<(UnpairedReason, Vec<ReportCandidate>)> {
    match outcome {
        MatchOutcome::Matched { index, score } => {
            if insert(index, score.score) {
                return None;
            }
            Some((
                UnpairedReason::CandidateAlreadyPaired,
                vec![report_candidate(index, score.score)],
            ))
        }
        MatchOutcome::Ambiguous { candidates } => Some((
            UnpairedReason::Ambiguous,
            candidates
                .into_iter()
                .map(|(index, score)| report_candidate(index, score.score))
                .collect(),
        )),
        MatchOutcome::Unmatched => Some((UnpairedReason::NotFound, Vec::new())),
    }
}

/// Resolves the keys of local tracks.
fn local_track_refs(
    keys: &[String],
    entries: &Entries,
    library: Option<&LocalLibrary>,
) -> anyhow::Result<Vec<OriginTrackRef>> {
    keys.iter()
        .map(|key| {
            entries
                .local
                .iter()
                .find(|entry| &entry.key == key)
                .map(|entry| entry.item.track_ref())
                .or_else(|| library.and_then(|library| library.track_ref(key)))
                .with_context(|| format!("unknown local track \"{key}\""))
        })
        .collect()
}

/// Plans the edit operations for the Spotify playlist.
///
/// Items are removed and inserted by their URI. Unavailable items
/// without a URI must never be removed or inserted.
fn plan_remote_edits(
    current_keys: &[RemoteKey],
    target_keys: &[RemoteKey],
) -> anyhow::Result<Vec<ListEdit<String>>> {
    let uris = |keys: Vec<RemoteKey>| {
        keys.into_iter()
            .map(|key| match key {
                RemoteKey::Uri(uri) => Ok(uri),
                RemoteKey::Unavailable { position } => {
                    bail!(
                        "unexpected modification of unavailable Spotify playlist item #{position}"
                    )
                }
            })
            .collect::<anyhow::Result<Vec<_>>>()
    };
    plan_list_edits(current_keys, target_keys, MAX_ITEMS_PER_REQUEST)
        .into_iter()
        .map(|edit| match edit {
            ListEdit::Remove { items } => Ok(ListEdit::Remove {
                items: uris(items)?,
            }),
            ListEdit::Move {
                from,
                insert_before,
            } => Ok(ListEdit::Move {
                from,
                insert_before,
            }),
            ListEdit::Insert { position, items } => Ok(ListEdit::Insert {
                position,
                items: uris(items)?,
            }),
        })
        .collect()
}

fn side_items<'a, K: Clone + 'a>(
    entries: impl Iterator<Item = (&'a K, &'a Status)>,
) -> Vec<SideItem<PairKey, K>> {
    entries
        .map(|(key, status)| {
            status.pair().map_or_else(
                || SideItem::Unpaired(key.clone()),
                |pair| SideItem::Paired(pair.clone()),
            )
        })
        .collect()
}

fn target_keys<K: Clone>(items: &[SideItem<PairKey, K>], paired: impl Fn(&PairKey) -> K) -> Vec<K> {
    items
        .iter()
        .map(|item| match item {
            SideItem::Paired(pair) => paired(pair),
            SideItem::Unpaired(key) => key.clone(),
        })
        .collect()
}

fn fill_report(report: &mut SyncReport, entries: Entries, conflicts: Vec<MergeConflict<PairKey>>) {
    report.conflicts = conflicts.into_iter().map(ReportConflict::new).collect();
    for entry in entries.local {
        match entry.status {
            Status::Ignored => report.local_ignored += 1,
            Status::Unpaired(unpaired) => report.local_unpaired.push(unpaired),
            Status::Pending | Status::Paired(_) => (),
        }
    }
    for entry in entries.remote {
        match entry.status {
            Status::Ignored => report.remote_ignored += 1,
            Status::Unpaired(unpaired) => report.remote_unpaired.push(unpaired),
            Status::Pending => report
                .remote_unpaired
                .push(UnpairedTrack::new(entry.report, UnpairedReason::NotFound)),
            Status::Paired(_) => (),
        }
    }
}

/// Applies the changes to both playlists.
///
/// The local changes are only committed after the Spotify playlist has
/// been modified successfully. Returns the new snapshot id.
async fn apply_changes(
    pool: &SqlitePool,
    client: &mut SpotifyClient,
    params: &SpotifySyncParams<'_>,
    mut snapshot_id: String,
    local_target: Option<(Vec<OriginTrackRef>, &[String])>,
    remote_edits: Vec<ListEdit<String>>,
    remote_target_keys: &[RemoteKey],
) -> anyhow::Result<String> {
    let SpotifySyncParams {
        local_playlist_path,
        local_playlist_id,
        spotify_playlist_id,
        ..
    } = *params;
    if local_target.is_none() && remote_edits.is_empty() {
        return Ok(snapshot_id);
    }
    // Lock the database before modifying the Spotify playlist. This fails
    // early if another application like Engine DJ is accessing it, and the
    // final commit cannot be blocked by readers.
    let mut tx = if local_target.is_some() {
        Some(
            pool.begin_with("BEGIN EXCLUSIVE")
                .await
                .context("lock the database for writing, make sure that Engine DJ is closed")?,
        )
    } else {
        None
    };
    ensure!(
        client.playlist(spotify_playlist_id).await?.snapshot_id == snapshot_id,
        "the Spotify playlist has been modified concurrently, please try again"
    );
    if let (Some(tx), Some((track_refs, _))) = (&mut tx, &local_target) {
        log::info!(
            "Updating local playlist \"{local_playlist_path}\" with {count} track(s)",
            count = track_refs.len()
        );
        let ignored =
            Playlist::replace_tracks(tx, local_playlist_id, track_refs.iter().copied()).await?;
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
        for edit in remote_edits {
            snapshot_id = apply_remote_edit(client, spotify_playlist_id, edit, &snapshot_id)
                .await
                .context("modify Spotify playlist, the local playlist remains unmodified")?;
        }
        verify_remote(client, spotify_playlist_id, remote_target_keys).await?;
    }
    if let Some(tx) = tx {
        tx.commit().await?;
    }
    if let Some((_, target_keys)) = local_target {
        let keys = load_local_playlist(&mut *pool.acquire().await?, local_playlist_id)
            .await?
            .into_iter()
            .map(|item| item.key())
            .collect::<Vec<_>>();
        ensure!(
            keys == target_keys,
            "the local playlist does not match the expected contents after updating it"
        );
    }
    Ok(snapshot_id)
}

/// Classifies the items of the Spotify playlist.
///
/// Returns the keys of all items in order, including duplicates,
/// and the unique entries.
fn remote_entries(
    items: &[PlaylistItem],
    duplicates: &mut Vec<ReportTrack>,
) -> (Vec<RemoteKey>, Vec<RemoteEntry>) {
    let mut keys = Vec::with_capacity(items.len());
    let mut entries = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for (position, item) in items.iter().enumerate() {
        let (key, track, report, unsupported) = match item.playable() {
            Some(PlayableItem::Track(track)) => {
                let report = spotify_report_track(track, Some(position));
                let key = RemoteKey::Uri(track.uri.clone());
                if item.is_local || track.is_local {
                    (key, None, report, Some("local file"))
                } else {
                    let track = RemoteTrack {
                        metadata: spotify_metadata(track),
                        track: track.clone(),
                    };
                    (key, Some(track), report, None)
                }
            }
            Some(PlayableItem::Episode(episode)) => (
                RemoteKey::Uri(episode.uri.clone()),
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
                let key = RemoteKey::Unavailable { position };
                let report = ReportTrack {
                    key: key.to_string(),
                    position: Some(position),
                    ..Default::default()
                };
                (key, None, report, Some("unavailable"))
            }
        };
        keys.push(key.clone());
        if !seen.insert(key.clone()) {
            duplicates.push(report);
            continue;
        }
        let status = unsupported.map_or(Status::Pending, |message| {
            Status::Unpaired(
                UnpairedTrack::new(report.clone(), UnpairedReason::Unsupported)
                    .with_message(message),
            )
        });
        entries.push(RemoteEntry {
            key,
            track,
            report,
            status,
        });
    }
    (keys, entries)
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
    Ok(resolve_outcome(
        select_best_match(metadata, &candidates, thresholds),
        |index, score| mappings.insert_auto(local_key, &tracks[index].uri, score),
        |index, score| ReportCandidate {
            track: spotify_report_track(&tracks[index], None),
            score,
        },
    ))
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
/// Compares the URIs. Unavailable items are compared by their position,
/// because their keys refer to the positions before the modification.
async fn verify_remote(
    client: &mut SpotifyClient,
    playlist_id: &str,
    target_keys: &[RemoteKey],
) -> anyhow::Result<()> {
    let items = client.playlist_items(playlist_id).await?;
    let (keys, _) = remote_entries(&items, &mut Vec::new());
    ensure!(
        keys.iter()
            .map(RemoteKey::uri)
            .eq(target_keys.iter().map(RemoteKey::uri)),
        "the Spotify playlist does not match the expected contents after updating it"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(id: &str) -> RemoteKey {
        RemoteKey::Uri(format!("spotify:track:{id}"))
    }

    /// Applies the edits like the Spotify API, i.e. by URI and position.
    fn apply(keys: &[RemoteKey], edits: Vec<ListEdit<String>>) -> Vec<Option<String>> {
        let mut uris = keys
            .iter()
            .map(|key| key.uri().map(ToOwned::to_owned))
            .collect::<Vec<_>>();
        for edit in edits {
            match edit {
                ListEdit::Remove { items } => {
                    uris.retain(|uri| uri.as_ref().is_none_or(|uri| !items.contains(uri)));
                }
                ListEdit::Move {
                    from,
                    insert_before,
                } => {
                    let uri = uris.remove(from);
                    let position = if insert_before > from {
                        insert_before - 1
                    } else {
                        insert_before
                    };
                    uris.insert(position, uri);
                }
                ListEdit::Insert { position, items } => {
                    uris.splice(position..position, items.into_iter().map(Some));
                }
            }
        }
        uris
    }

    #[test]
    fn unavailable_items_are_only_moved() {
        let unavailable = RemoteKey::Unavailable { position: 1 };
        let current = [uri("a"), unavailable.clone(), uri("b"), uri("x")];
        let target = [uri("b"), unavailable, uri("a"), uri("c")];
        let edits = plan_remote_edits(&current, &target).unwrap();
        assert_eq!(
            apply(&current, edits),
            target
                .iter()
                .map(|key| key.uri().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn unavailable_items_must_not_be_removed() {
        let current = [uri("a"), RemoteKey::Unavailable { position: 1 }];
        assert!(plan_remote_edits(&current, &[uri("a")]).is_err());
    }

    #[test]
    fn remote_key_display() {
        assert_eq!(uri("a").to_string(), "spotify:track:a");
        assert_eq!(
            RemoteKey::Unavailable { position: 3 }.to_string(),
            "unavailable:3"
        );
    }
}
