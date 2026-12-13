// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of a local playlist with a Spotify playlist.

use std::{
    cell::{OnceCell, RefCell},
    collections::{HashMap, HashSet},
    fmt,
    path::Path,
};

use anyhow::{Context as _, bail, ensure};
use itertools::Itertools as _;
use sqlx::{SqliteConnection, SqlitePool};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    task::block_in_place,
};

use crate::{
    OriginTrackRef, Playlist, PlaylistId, TrackFileResolver, backup_database,
    playlist_sync::{
        InitialSync, ListEdit, LocalLibrary, LocalPlaylistItem, LocalTrack, Mapping, MappingStatus,
        MappingStore, MatchOutcome, MatchThresholds, MergeConflict, PairKey, ReportCandidate,
        ReportConflict, ReportTrack, Side, SideChanges, SideItem, SyncPlan, SyncReport, SyncState,
        TrackMetadata, UnpairedReason, UnpairedTrack, load_local_playlist, load_local_tracks,
        normalize_isrc, plan_list_edits, plan_sync, select_best_match,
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

    /// A local file.
    ///
    /// Only identified by its position when reading the playlist, because
    /// the Web API cannot add local files. Removing and re-inserting
    /// duplicates would lose them. It is never removed or inserted, i.e.
    /// only moved along with other items.
    LocalFile { uri: String, position: usize },
}

impl RemoteKey {
    fn uri(&self) -> Option<&str> {
        match self {
            Self::Uri(uri) | Self::LocalFile { uri, .. } => Some(uri),
            Self::Unavailable { .. } => None,
        }
    }
}

impl fmt::Display for RemoteKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uri(uri) | Self::LocalFile { uri, .. } => f.write_str(uri),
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

    /// Back up the database into this new file before modifying the local playlist.
    ///
    /// No backup is created if the local playlist remains unchanged.
    pub backup_file_path: Option<&'a Path>,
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
    /// Lazily prepared for matching.
    metadata: OnceCell<TrackMetadata>,
}

impl LocalEntry {
    const fn track(&self) -> Option<&LocalTrack> {
        match &self.item {
            LocalPlaylistItem::Track(track) => Some(track),
            LocalPlaylistItem::Missing(_) => None,
        }
    }

    fn metadata(&self, isrcs: &LocalIsrcs<'_>) -> Option<&TrackMetadata> {
        let track = self.track()?;
        Some(
            self.metadata
                .get_or_init(|| track.metadata(isrcs.get(track).as_deref())),
        )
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
    let base = state.map(|state| state.base.as_slice());
    let mut local_items = side_items(
        entries
            .local
            .iter()
            .map(|entry| (&entry.key, &entry.status)),
    );
    let mut remote_items = side_items(
        entries
            .remote
            .iter()
            .map(|entry| (&entry.key, &entry.status)),
    );
    let retained = base.map_or_else(Vec::new, |base| {
        remove_superseded_items(base, &mut local_items, &mut remote_items);
        protect_base_pairs(base, &mut local_items, &mut remote_items)
    });
    let mut plan = plan_sync(base, &local_items, &remote_items, initial, preferred);
    if let Some(base) = base {
        reinsert_pairs(&mut plan.merged, base, &retained);
    }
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

    let changes = PlannedChanges {
        local_target: (local_current_keys != local_target_keys)
            .then_some((local_target_refs, local_target_keys.as_slice())),
        local_current_keys: &local_current_keys,
        remote_edits,
        remote_target_keys: &remote_target_keys,
    };
    let snapshot_id = apply_changes(pool, client, params, snapshot_id, changes).await?;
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
            metadata: OnceCell::new(),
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
    let isrcs = &LocalIsrcs::new(resolver);

    entries.apply_mappings(mappings);
    match_within_playlists(mappings, entries, isrcs, &thresholds);
    entries.apply_mappings(mappings);
    if entries
        .remote
        .iter()
        .any(|entry| entry.status.is_open() && entry.track.is_some())
    {
        let library = load_library(pool, library).await?;
        match_with_library(mappings, entries, library, isrcs, &thresholds);
        entries.apply_mappings(mappings);
    }
    search_local_tracks(client, mappings, entries, isrcs, &thresholds, search).await;
    entries.apply_mappings(mappings);
    ensure_local_availability(pool, entries, library).await
}

/// Matches unpaired tracks within both playlists.
fn match_within_playlists(
    mappings: &mut MappingStore,
    entries: &Entries,
    isrcs: &LocalIsrcs<'_>,
    thresholds: &MatchThresholds,
) {
    for entry in &entries.local {
        if !entry.status.is_open() {
            continue;
        }
        let Some(metadata) = entry.metadata(isrcs) else {
            continue;
        };
        if !metadata.is_matchable() {
            continue;
        }
        // Exclude Spotify tracks that have been mapped during this pass.
        let (keys, candidates): (Vec<_>, Vec<_>) = entries
            .remote
            .iter()
            .filter(|remote| remote.status.is_open())
            .filter_map(|remote| {
                let RemoteTrack { track, metadata } = remote.track.as_ref()?;
                Some((&track.uri, metadata))
            })
            .filter(|(uri, _)| mappings.find_by_remote(uri).is_none())
            .unzip();
        if let MatchOutcome::Matched { index, score } =
            select_best_match(metadata, candidates, thresholds)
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
    isrcs: &LocalIsrcs<'_>,
    thresholds: &MatchThresholds,
) {
    for entry in &mut entries.remote {
        if !entry.status.is_open() {
            continue;
        }
        let Some(RemoteTrack { track, metadata }) = &entry.track else {
            continue;
        };
        let outcome = library.find(metadata, thresholds, |local| isrcs.get(local));
        let report_candidate = |index: usize, score: f64| ReportCandidate {
            track: library.tracks()[index]
                .report_track(None, isrcs.cached(&library.tracks()[index]).as_deref()),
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
    isrcs: &LocalIsrcs<'_>,
    thresholds: &MatchThresholds,
    search: bool,
) {
    let search_count = if search {
        entries
            .local
            .iter()
            .filter(|entry| entry.status.is_open())
            .filter(|entry| {
                entry
                    .metadata(isrcs)
                    .is_some_and(TrackMetadata::is_matchable)
            })
            .count()
    } else {
        0
    };
    if search_count > 0 {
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
        let isrc = isrcs.get(track);
        let report_track = track.report_track(Some(position), isrc.as_deref());
        let metadata = entry
            .metadata
            .get_or_init(|| track.metadata(isrc.as_deref()));
        let unpaired = if !metadata.is_matchable() {
            UnpairedTrack::new(report_track, UnpairedReason::InsufficientMetadata)
        } else if !search {
            UnpairedTrack::new(report_track, UnpairedReason::NotFound)
                .with_message("not found in the Spotify playlist, searching is disabled")
        } else {
            match search_spotify(client, mappings, &entry.key, metadata, thresholds).await {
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
    let playlist_keys = entries
        .local
        .iter()
        .map(|entry| entry.key.as_str())
        .collect::<HashSet<_>>();
    for entry in &mut entries.remote {
        let Some(local_key) = entry.status.pair().map(|pair| pair.local.clone()) else {
            continue;
        };
        if playlist_keys.contains(local_key.as_str()) {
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
    // Reversed to keep the first entry of duplicate keys.
    let playlist_refs = entries
        .local
        .iter()
        .rev()
        .map(|entry| (entry.key.as_str(), entry.item.track_ref()))
        .collect::<HashMap<_, _>>();
    keys.iter()
        .map(|key| {
            playlist_refs
                .get(key.as_str())
                .copied()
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
                RemoteKey::LocalFile { uri, position } => {
                    bail!(
                        "unexpected modification of local file \"{uri}\" in Spotify playlist item #{position}"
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
                length,
                insert_before,
            } => Ok(ListEdit::Move {
                from,
                length,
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

/// Removes the previous counterparts of remapped keys.
///
/// If a key of a pair of the base is now paired with a different key, e.g.
/// after it has been remapped manually, its previous counterpart would be
/// kept as an unpaired item next to the new counterpart. Such unpaired items
/// are removed, unless their keys are paired otherwise.
fn remove_superseded_items(
    base: &[PairKey],
    local: &mut Vec<SideItem<PairKey, String>>,
    remote: &mut Vec<SideItem<PairKey, RemoteKey>>,
) {
    let current = local
        .iter()
        .filter_map(SideItem::paired)
        .chain(remote.iter().filter_map(SideItem::paired))
        .collect::<HashSet<_>>();
    let paired_locals = current
        .iter()
        .map(|pair| pair.local.as_str())
        .collect::<HashSet<_>>();
    let paired_remotes = current
        .iter()
        .map(|pair| pair.remote.as_str())
        .collect::<HashSet<_>>();
    let mut superseded_locals = HashSet::new();
    let mut superseded_remotes = HashSet::new();
    for pair in base.iter().filter(|pair| !current.contains(pair)) {
        if paired_locals.contains(pair.local.as_str())
            && !paired_remotes.contains(pair.remote.as_str())
        {
            superseded_remotes.insert(pair.remote.clone());
        }
        if paired_remotes.contains(pair.remote.as_str())
            && !paired_locals.contains(pair.local.as_str())
        {
            superseded_locals.insert(pair.local.clone());
        }
    }
    if !superseded_locals.is_empty() {
        local.retain(
            |item| !matches!(item, SideItem::Unpaired(key) if superseded_locals.contains(key)),
        );
    }
    if !superseded_remotes.is_empty() {
        remote.retain(|item| {
            !matches!(item, SideItem::Unpaired(RemoteKey::Uri(uri)) if superseded_remotes.contains(uri))
        });
    }
}

/// Prevents removals of pairs of the base that the user did not cause.
///
/// A pair of the base might no longer be paired on a side although its item
/// is still present, e.g. if the mapping is ignored now. Such items are
/// considered as kept, unless their keys are paired differently by now.
///
/// An unavailable Spotify item without a URI might be the counterpart of a
/// pair that is missing on the Spotify side. Such local items are neither
/// removed nor propagated, i.e. left unpaired, until the unavailable items
/// have been removed from the Spotify playlist. Returns these pairs, which
/// must be retained in the new base.
fn protect_base_pairs(
    base: &[PairKey],
    local: &mut [SideItem<PairKey, String>],
    remote: &mut [SideItem<PairKey, RemoteKey>],
) -> Vec<PairKey> {
    let mut paired_by_local = HashMap::<&str, Vec<&PairKey>>::new();
    let mut paired_by_remote = HashMap::<&str, Vec<&PairKey>>::new();
    for pair in local
        .iter()
        .filter_map(SideItem::paired)
        .chain(remote.iter().filter_map(SideItem::paired))
    {
        paired_by_local.entry(&pair.local).or_default().push(pair);
        paired_by_remote.entry(&pair.remote).or_default().push(pair);
    }
    let is_repaired_by = |paired: &HashMap<&str, Vec<&PairKey>>, key: &str, pair: &PairKey| {
        paired
            .get(key)
            .is_some_and(|others| others.iter().any(|other| *other != pair))
    };
    // The first base pair of a key wins.
    let mut protected_by_local = HashMap::<&str, &PairKey>::new();
    let mut protected_by_remote = HashMap::<&str, &PairKey>::new();
    for pair in base.iter().filter(|pair| {
        !is_repaired_by(&paired_by_local, &pair.local, pair)
            && !is_repaired_by(&paired_by_remote, &pair.remote, pair)
    }) {
        protected_by_local.entry(&pair.local).or_insert(pair);
        protected_by_remote.entry(&pair.remote).or_insert(pair);
    }
    for item in &mut *local {
        if let SideItem::Unpaired(key) = item
            && let Some(pair) = protected_by_local.get(key.as_str())
        {
            *item = SideItem::Paired((*pair).clone());
        }
    }
    for item in &mut *remote {
        if let SideItem::Unpaired(RemoteKey::Uri(uri)) = item
            && let Some(pair) = protected_by_remote.get(uri.as_str())
        {
            *item = SideItem::Paired((*pair).clone());
        }
    }

    if !remote
        .iter()
        .any(|item| matches!(item, SideItem::Unpaired(RemoteKey::Unavailable { .. })))
    {
        return Vec::new();
    }
    let remote_uris = remote
        .iter()
        .filter_map(|item| match item {
            SideItem::Paired(pair) => Some(pair.remote.as_str()),
            SideItem::Unpaired(key) => key.uri(),
        })
        .collect::<HashSet<_>>();
    let missing = base
        .iter()
        .filter(|pair| !remote_uris.contains(pair.remote.as_str()))
        .collect::<HashSet<_>>();
    let mut retained = Vec::new();
    for item in &mut *local {
        if let SideItem::Paired(pair) = item
            && missing.contains(pair)
        {
            retained.push(pair.clone());
            *item = SideItem::Unpaired(pair.local.clone());
        }
    }
    if !retained.is_empty() {
        log::warn!(
            "Keeping {count} local track(s) that might be unavailable on Spotify",
            count = retained.len()
        );
    }
    retained
}

/// Re-inserts retained pairs into the merged pairs after their predecessors in the base.
fn reinsert_pairs(merged: &mut Vec<PairKey>, base: &[PairKey], retained: &[PairKey]) {
    for (index, pair) in base.iter().enumerate() {
        if !retained.contains(pair) || merged.contains(pair) {
            continue;
        }
        let position = base[..index]
            .iter()
            .rev()
            .find_map(|predecessor| merged.iter().position(|other| other == predecessor))
            .map_or(0, |position| position + 1);
        merged.insert(position, pair.clone());
    }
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

/// The planned changes of both playlists.
struct PlannedChanges<'a> {
    /// The keys of the local playlist from which the changes have been planned.
    local_current_keys: &'a [String],
    /// The new tracks and their keys, if the local playlist is modified.
    local_target: Option<(Vec<OriginTrackRef>, &'a [String])>,
    remote_edits: Vec<ListEdit<String>>,
    remote_target_keys: &'a [RemoteKey],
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
    changes: PlannedChanges<'_>,
) -> anyhow::Result<String> {
    let PlannedChanges {
        local_current_keys,
        local_target,
        remote_edits,
        remote_target_keys,
    } = changes;
    let SpotifySyncParams {
        local_playlist_path,
        local_playlist_id,
        spotify_playlist_id,
        backup_file_path,
        ..
    } = *params;
    if local_target.is_none() && remote_edits.is_empty() {
        return Ok(snapshot_id);
    }
    // A backup cannot be created within a transaction, i.e. after locking.
    if let (Some(backup_file_path), Some(_)) = (backup_file_path, &local_target) {
        backup_database(pool, backup_file_path)
            .await
            .context("back up database")?;
        log::info!(
            "Backed up database into \"{backup_file_path}\"",
            backup_file_path = backup_file_path.display()
        );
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
    // The changes have been planned from the contents that have been read
    // initially. Both playlists might have been modified in the meantime.
    let local_keys = if let Some(tx) = &mut tx {
        load_local_playlist_keys(tx, local_playlist_id).await?
    } else {
        load_local_playlist_keys(&mut *pool.acquire().await?, local_playlist_id).await?
    };
    ensure!(
        local_keys == local_current_keys,
        "the local playlist has been modified concurrently, please try again"
    );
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
        let keys = load_local_playlist_keys(&mut *pool.acquire().await?, local_playlist_id).await?;
        ensure!(
            keys == target_keys,
            "the local playlist does not match the expected contents after updating it"
        );
    }
    Ok(snapshot_id)
}

async fn load_local_playlist_keys(
    connection: &mut SqliteConnection,
    playlist_id: PlaylistId,
) -> anyhow::Result<Vec<String>> {
    let keys = load_local_playlist(connection, playlist_id)
        .await?
        .into_iter()
        .map(|item| item.key())
        .collect();
    Ok(keys)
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
                if item.is_local || track.is_local {
                    let report = spotify_report_track(track, Some(position));
                    let key = RemoteKey::LocalFile {
                        uri: track.uri.clone(),
                        position,
                    };
                    (key, None, report, Some("local file"))
                } else {
                    // Identify a relinked track by the original track in
                    // the playlist, but match it by the relinked metadata.
                    let metadata = spotify_metadata(track);
                    let mut track = track.clone();
                    if let Some(linked_from) = track.linked_from.take() {
                        track.uri = linked_from.uri;
                    }
                    let report = spotify_report_track(&track, Some(position));
                    let key = RemoteKey::Uri(track.uri.clone());
                    (key, Some(RemoteTrack { track, metadata }), report, None)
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

/// ISRCs of local tracks, read lazily from their files.
///
/// Shared by the playlist entries and the library, so that
/// each file is read at most once.
struct LocalIsrcs<'a> {
    resolver: &'a TrackFileResolver,
    by_key: RefCell<HashMap<String, Option<String>>>,
}

impl<'a> LocalIsrcs<'a> {
    fn new(resolver: &'a TrackFileResolver) -> Self {
        Self {
            resolver,
            by_key: RefCell::default(),
        }
    }

    /// Reads the ISRC of a track once.
    fn get(&self, track: &LocalTrack) -> Option<String> {
        if let Some(isrc) = self.by_key.borrow().get(&track.key) {
            return isrc.clone();
        }
        let isrc = read_local_isrc(self.resolver, track);
        self.by_key
            .borrow_mut()
            .insert(track.key.clone(), isrc.clone());
        isrc
    }

    /// The ISRC of a track, if it has already been read.
    fn cached(&self, track: &LocalTrack) -> Option<String> {
        self.by_key.borrow().get(&track.key).cloned().flatten()
    }
}

fn read_local_isrc(resolver: &TrackFileResolver, track: &LocalTrack) -> Option<String> {
    let path = track.path.as_deref()?;
    let file_path = resolver
        .resolve(path)
        .inspect_err(|err| log::debug!("Failed to resolve track path \"{path}\": {err:#}"))
        .ok()?;
    // Blocking within the async context is only possible on the
    // multi-threaded runtime. Otherwise read the file directly.
    let can_block_in_place = Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == RuntimeFlavor::MultiThread);
    let isrc = if can_block_in_place {
        block_in_place(|| read_audio_file_isrc(&file_path))
    } else {
        read_audio_file_isrc(&file_path)
    };
    isrc.inspect_err(|err| {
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
            .and_then(normalize_isrc)
            .is_some_and(|isrc| Some(isrc.as_str()) == metadata.isrc.as_deref())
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
    if title.trim().is_empty() {
        // E.g. a track that is only matchable by its ISRC.
        return Vec::new();
    }
    let Some(artist) = metadata
        .artists
        .first()
        .map(|artist| clean(artist))
        .filter(|artist| !artist.trim().is_empty())
    else {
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
            length,
            insert_before,
        } => {
            log::debug!("Moving {length} item(s) from {from} before {insert_before}");
            snapshot_id = client
                .move_items(playlist_id, from, length, insert_before, &snapshot_id)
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
    use crate::playlist_sync::move_range;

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
                    length,
                    insert_before,
                } => move_range(&mut uris, from, length, insert_before),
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
    fn duplicate_local_files_are_only_moved() {
        let local_file = |position| RemoteKey::LocalFile {
            uri: "spotify:local:a:b:c:1".into(),
            position,
        };
        let current = [local_file(0), uri("a"), local_file(2)];
        let target = [uri("a"), local_file(0), local_file(2), uri("b")];
        let edits = plan_remote_edits(&current, &target).unwrap();
        assert!(
            edits
                .iter()
                .all(|edit| !matches!(edit, ListEdit::Remove { .. }))
        );
        assert_eq!(
            apply(&current, edits),
            target
                .iter()
                .map(|key| key.uri().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn relinked_tracks_are_identified_by_the_original_track() {
        let items: Vec<PlaylistItem> = serde_json::from_str(
            r#"[{"item": {
                "type": "track",
                "uri": "spotify:track:b",
                "name": "Song",
                "linked_from": {"uri": "spotify:track:a"}
            }}]"#,
        )
        .unwrap();
        let (keys, entries) = remote_entries(&items, &mut Vec::new());
        assert_eq!(keys, [uri("a")]);
        assert_eq!(
            entries[0].track.as_ref().unwrap().track.uri,
            "spotify:track:a"
        );
        assert_eq!(entries[0].report.key, "spotify:track:a");
    }

    fn pair(id: &str) -> PairKey {
        PairKey {
            local: format!("local/{id}"),
            remote: format!("spotify:track:{id}"),
        }
    }

    #[test]
    fn unpaired_but_present_items_are_kept() {
        let base = [pair("a"), pair("b")];
        let local = [SideItem::Paired(pair("a")), SideItem::Paired(pair("b"))];
        // "b" is still present on Spotify, but no longer paired.
        let remote = [SideItem::Paired(pair("a")), SideItem::Unpaired(uri("b"))];
        let (mut local_items, mut remote_items) = (local.to_vec(), remote.to_vec());
        let retained = protect_base_pairs(&base, &mut local_items, &mut remote_items);
        assert_eq!(retained, []);
        let plan = plan_sync(
            Some(&base),
            &local_items,
            &remote_items,
            InitialSync::Union,
            Side::Local,
        );
        assert_eq!(plan.merged, base);
        assert_eq!(plan.local_target, local);
    }

    #[test]
    fn local_items_are_kept_if_spotify_items_are_unavailable() {
        let base = [pair("a"), pair("b"), pair("c")];
        let mut local_items = vec![
            SideItem::Paired(pair("a")),
            SideItem::Paired(pair("b")),
            SideItem::Paired(pair("c")),
        ];
        // "b" became unavailable without a URI.
        let mut remote_items = vec![
            SideItem::Paired(pair("a")),
            SideItem::Unpaired(RemoteKey::Unavailable { position: 1 }),
            SideItem::Paired(pair("c")),
        ];
        let retained = protect_base_pairs(&base, &mut local_items, &mut remote_items);
        assert_eq!(retained, [pair("b")]);
        let mut plan = plan_sync(
            Some(&base),
            &local_items,
            &remote_items,
            InitialSync::Union,
            Side::Local,
        );
        reinsert_pairs(&mut plan.merged, &base, &retained);
        assert_eq!(plan.merged, base);
        assert_eq!(
            plan.local_target,
            [
                SideItem::Paired(pair("a")),
                SideItem::Unpaired(pair("b").local),
                SideItem::Paired(pair("c")),
            ]
        );
        assert_eq!(plan.remote_target, remote_items);
    }

    #[test]
    fn removals_without_unavailable_items_are_propagated() {
        let base = [pair("a"), pair("b")];
        let mut local_items = vec![SideItem::Paired(pair("a")), SideItem::Paired(pair("b"))];
        let mut remote_items = vec![SideItem::Paired(pair("a"))];
        assert_eq!(
            protect_base_pairs(&base, &mut local_items, &mut remote_items),
            []
        );
        let plan = plan_sync(
            Some(&base),
            &local_items,
            &remote_items,
            InitialSync::Union,
            Side::Local,
        );
        assert_eq!(plan.local_target, [SideItem::Paired(pair("a"))]);
    }

    #[test]
    fn previous_counterparts_of_remapped_keys_are_removed() {
        let base = [pair("a"), pair("b")];
        // "a" has been remapped from "spotify:track:a" to "spotify:track:c".
        let remapped = PairKey {
            local: pair("a").local,
            remote: pair("c").remote,
        };
        let mut local_items = vec![
            SideItem::Paired(remapped.clone()),
            SideItem::Paired(pair("b")),
        ];
        let mut remote_items = vec![SideItem::Unpaired(uri("a")), SideItem::Paired(pair("b"))];
        remove_superseded_items(&base, &mut local_items, &mut remote_items);
        let retained = protect_base_pairs(&base, &mut local_items, &mut remote_items);
        assert_eq!(retained, []);
        let plan = plan_sync(
            Some(&base),
            &local_items,
            &remote_items,
            InitialSync::Union,
            Side::Local,
        );
        assert_eq!(plan.merged, [remapped.clone(), pair("b")]);
        assert_eq!(
            plan.remote_target,
            [SideItem::Paired(remapped), SideItem::Paired(pair("b"))]
        );
    }

    #[test]
    fn search_queries_require_a_title() {
        let isrc_only = TrackMetadata::new("", ["Artist"], None, None, Some("USRC17607839"));
        assert_eq!(search_queries(&isrc_only), Vec::<String>::new());
        let without_artist = TrackMetadata::new("Title", [], None, None, None);
        assert_eq!(search_queries(&without_artist), ["title"]);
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
