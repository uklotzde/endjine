// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of a local playlist with a remote playlist.

use std::{collections::HashSet, fmt, path::Path};

use anyhow::{Context as _, ensure};
use sqlx::SqlitePool;

use crate::{OriginTrackRef, Playlist, PlaylistId, TrackFileResolver, database::begin_exclusive};

use super::{
    Entries, InitialSync, ListEdit, LocalEntry, MappingStore, MatchThresholds, PairingParams,
    RemoteEntry, RemoteSearch, RemoteTrack, ReportTrack, Side, SideChanges, SideKey, Status,
    SyncPlan, SyncReport, SyncState, UnpairedReason, UnpairedTrack, load_local_playlist,
    load_local_playlist_keys, pair_entries, plan_list_edits, plan_sync, rekey_base, target_keys,
};

/// Name and version of a remote playlist.
pub(crate) struct RemotePlaylistInfo {
    pub name: String,

    /// Changes whenever the playlist is modified.
    pub version: String,
}

/// An item of a remote playlist.
pub(crate) struct RemoteItem<K> {
    pub key: K,

    /// The track, or why the item cannot be paired if it is not a track.
    pub track: Result<RemoteTrack, &'static str>,

    pub report: ReportTrack,
}

/// A remote playlist that is synchronized with a local playlist.
pub(crate) trait RemotePlaylist: RemoteSearch {
    type Key: SideKey + fmt::Display;

    /// Maximum number of items that are removed or inserted by a single edit.
    const MAX_ITEMS_PER_EDIT: usize;

    /// Identifies the playlist.
    fn id(&self) -> &str;

    /// Reads the name and the current version.
    async fn info(&self) -> anyhow::Result<RemotePlaylistInfo>;

    /// Reads all items in order.
    async fn read_items(&self) -> anyhow::Result<Vec<RemoteItem<Self::Key>>>;

    /// Applies an edit to the playlist with the given version.
    ///
    /// Returns the new version.
    async fn apply_edit(&self, edit: ListEdit<String>, version: &str) -> anyhow::Result<String>;

    /// Verifies the contents after modifying the playlist.
    async fn verify(&self, target_keys: &[Self::Key]) -> anyhow::Result<()>;
}

/// Parameters of a synchronization.
#[derive(Debug, Clone)]
pub struct SyncParams<'a> {
    /// For reading the ISRC from audio files.
    pub resolver: &'a TrackFileResolver,

    /// Path of the local playlist.
    pub local_playlist_path: &'a str,

    /// How to combine both playlists without a previous state.
    ///
    /// Required for the first synchronization, otherwise ignored.
    pub initial: Option<InitialSync>,

    /// The side that wins conflicts.
    pub preferred: Side,

    pub thresholds: MatchThresholds,

    /// Search the remote service for local tracks that are not contained
    /// in the remote playlist.
    pub search: bool,

    /// Only report what would be changed without modifying the playlists.
    pub dry_run: bool,

    /// Back up the database into this new file before modifying the local playlist.
    ///
    /// No backup is created if the local playlist remains unchanged.
    pub backup_file_path: Option<&'a Path>,

    /// File with the state of the previous synchronization, if any.
    ///
    /// The new state is saved after the changes have been applied.
    pub state_file: &'a Path,

    /// File with the mappings, which are saved if they have been modified.
    pub mapping_file: &'a Path,
}

/// Synchronizes a local playlist with a remote playlist.
///
/// The new state is saved after the changes have been applied, before anything else
/// could fail. Otherwise the next synchronization would merge against an
/// outdated base.
///
/// New automatic matches are added to the mappings, which are saved
/// in any case, i.e. also after a dry run or a failure.
pub(crate) async fn sync_playlist<R: RemotePlaylist>(
    pool: &SqlitePool,
    remote: &R,
    params: &SyncParams<'_>,
) -> anyhow::Result<SyncReport> {
    let mut mappings = MappingStore::load(params.mapping_file).context("load mappings")?;
    let result = sync(pool, remote, &mut mappings, params).await;
    let saved = mappings.save_if_modified(params.mapping_file);
    match result {
        Ok(report) => saved.map(|()| report),
        Err(err) => {
            if let Err(save_err) = saved {
                log::error!("Failed to save mappings: {save_err:#}");
            }
            Err(err)
        }
    }
}

async fn sync<R: RemotePlaylist>(
    pool: &SqlitePool,
    remote: &R,
    mappings: &mut MappingStore,
    params: &SyncParams<'_>,
) -> anyhow::Result<SyncReport> {
    let SyncParams {
        local_playlist_path,
        initial,
        preferred,
        dry_run,
        state_file,
        resolver,
        thresholds,
        search,
        ..
    } = *params;
    let remote_playlist_id = remote.id();

    let state = SyncState::load(state_file).context("load sync state")?;
    let initial = if let Some(state) = &state {
        state.ensure_playlists(local_playlist_path, remote_playlist_id)?;
        // Irrelevant with a common base.
        InitialSync::default()
    } else {
        initial.context(
            "first synchronization of this playlist: specify how to combine both playlists with the \"initial\" option",
        )?
    };
    let local_playlist_id = Playlist::load_id_by_path(pool, local_playlist_path).await?;

    let mut report = SyncReport {
        local_playlist: local_playlist_path.to_owned(),
        remote_playlist: remote_playlist_id.to_owned(),
        ..Default::default()
    };
    let (mut entries, remote_current_keys, version) = read_playlists(
        pool,
        remote,
        local_playlist_id,
        &mut report.remote_duplicates,
    )
    .await?;

    let pairing_params = PairingParams {
        pool,
        resolver,
        thresholds,
        search: search.then_some(remote),
    };
    let library = pair_entries(&pairing_params, mappings, &mut entries).await?;

    // Plan the synchronization.
    let base = state
        .as_ref()
        .map(|state| rekey_base(&state.base, mappings, &library));
    let plan = plan_sync(
        base.as_deref(),
        entries.local_items(),
        entries.remote_items(),
        initial,
        preferred,
    );
    let local_current_keys = entries
        .local
        .iter()
        .map(|entry| entry.key.clone())
        .collect::<Vec<_>>();
    let remote_unique_keys = entries
        .remote
        .iter()
        .map(|entry| entry.key.clone())
        .collect::<Vec<_>>();
    let local_target_keys = target_keys(&plan.local_target, Side::Local);
    let remote_target_keys = target_keys(&plan.remote_target, Side::Remote);
    let local_target_refs = entries.local_track_refs(&local_target_keys, &library)?;
    let remote_edits = plan_remote_edits::<R>(&remote_current_keys, &remote_target_keys)?;

    report.local_changes = SideChanges::between(&local_current_keys, &local_target_keys);
    report.remote_changes = SideChanges::between(&remote_unique_keys, &remote_target_keys);
    entries.fill_report(&mut report, plan.conflicts);

    if dry_run {
        return Ok(report);
    }

    let changes = PlannedChanges {
        local_playlist_id,
        local_target: (local_current_keys != local_target_keys)
            .then_some((local_target_refs, local_target_keys.as_slice())),
        local_current_keys: &local_current_keys,
        remote_edits,
        remote_target_keys: &remote_target_keys,
    };
    let version = apply_changes(pool, remote, params, version, changes).await?;
    report.applied = true;

    let SyncPlan { merged, .. } = plan;
    SyncState::new(
        local_playlist_path.to_owned(),
        remote_playlist_id.to_owned(),
        Some(version),
        merged,
    )
    .save(state_file)
    .context("save sync state")?;
    log::info!(
        "Stored sync state in \"{state_file}\"",
        state_file = state_file.display()
    );
    Ok(report)
}

/// Reads both playlists.
///
/// Returns the entries, the keys of all remote playlist items including
/// duplicates, and the version of the remote playlist.
async fn read_playlists<R: RemotePlaylist>(
    pool: &SqlitePool,
    remote: &R,
    local_playlist_id: PlaylistId,
    remote_duplicates: &mut Vec<ReportTrack>,
) -> anyhow::Result<(Entries<R::Key>, Vec<R::Key>, String)> {
    let read_local = async {
        let mut connection = pool.acquire().await?;
        load_local_playlist(&mut connection, local_playlist_id)
            .await
            .context("load local playlist")
    };
    let read_remote = async {
        let info = remote.info().await?;
        let items = remote.read_items().await?;
        ensure!(
            remote.info().await?.version == info.version,
            "the {service} playlist has been modified while reading it, please try again",
            service = R::SERVICE
        );
        Ok((info, items))
    };
    let (local_items, (remote_info, remote_items)) =
        futures_util::try_join!(read_local, read_remote)?;
    log::info!(
        "Local playlist: {count} track(s)",
        count = local_items.len()
    );
    log::info!(
        "{service} playlist \"{name}\": {count} item(s)",
        service = R::SERVICE,
        name = remote_info.name,
        count = remote_items.len()
    );

    let local = local_items.into_iter().map(LocalEntry::new).collect();
    let (remote_current_keys, remote) = remote_entries(remote_items, remote_duplicates);
    Ok((
        Entries { local, remote },
        remote_current_keys,
        remote_info.version,
    ))
}

/// Classifies the items of the remote playlist.
///
/// Returns the keys of all items in order, including duplicates,
/// and the unique entries.
pub(crate) fn remote_entries<K: SideKey>(
    items: Vec<RemoteItem<K>>,
    duplicates: &mut Vec<ReportTrack>,
) -> (Vec<K>, Vec<RemoteEntry<K>>) {
    let mut keys = Vec::with_capacity(items.len());
    let mut entries = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for item in items {
        let RemoteItem { key, track, report } = item;
        keys.push(key.clone());
        if !seen.insert(key.clone()) {
            duplicates.push(report);
            continue;
        }
        let (track, status) = match track {
            Ok(track) => (Some(track), Status::Pending),
            Err(message) => (
                None,
                Status::Unpaired(
                    UnpairedTrack::new(report.clone(), UnpairedReason::Unsupported)
                        .with_message(message),
                ),
            ),
        };
        entries.push(RemoteEntry {
            key,
            track,
            report,
            status,
        });
    }
    (keys, entries)
}

/// Plans the edit operations for the remote playlist.
pub(crate) fn plan_remote_edits<R: RemotePlaylist>(
    current_keys: &[R::Key],
    target_keys: &[R::Key],
) -> anyhow::Result<Vec<ListEdit<String>>> {
    // Only paired items are removed or inserted, all others must only be moved.
    let items = |keys: Vec<R::Key>| {
        keys.into_iter()
            .map(|key| {
                key.pair_key().map(ToOwned::to_owned).with_context(|| {
                    format!(
                        "unexpected modification of {service} playlist item {key}",
                        service = R::SERVICE
                    )
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()
    };
    plan_list_edits(current_keys, target_keys, R::MAX_ITEMS_PER_EDIT)
        .into_iter()
        .map(|edit| edit.try_map_items(items))
        .collect()
}

/// The planned changes of both playlists.
struct PlannedChanges<'a, K> {
    local_playlist_id: PlaylistId,
    /// The keys of the local playlist from which the changes have been planned.
    local_current_keys: &'a [String],
    /// The new tracks and their keys, if the local playlist is modified.
    local_target: Option<(Vec<OriginTrackRef>, &'a [String])>,
    remote_edits: Vec<ListEdit<String>>,
    remote_target_keys: &'a [K],
}

/// Applies the changes to both playlists.
///
/// The local changes are only committed after the remote playlist has
/// been modified successfully. Returns the new version of the remote playlist.
async fn apply_changes<R: RemotePlaylist>(
    pool: &SqlitePool,
    remote: &R,
    params: &SyncParams<'_>,
    mut version: String,
    changes: PlannedChanges<'_, R::Key>,
) -> anyhow::Result<String> {
    let PlannedChanges {
        local_playlist_id,
        local_current_keys,
        local_target,
        remote_edits,
        remote_target_keys,
    } = changes;
    let SyncParams {
        local_playlist_path,
        backup_file_path,
        ..
    } = *params;
    let service = R::SERVICE;
    if local_target.is_none() && remote_edits.is_empty() {
        return Ok(version);
    }
    // Lock the database before modifying the remote playlist. This fails
    // early if another application like Engine DJ is accessing it, and the
    // final commit cannot be blocked by readers.
    let mut tx = if local_target.is_some() {
        Some(begin_exclusive(pool, backup_file_path).await?)
    } else {
        None
    };
    // The changes have been planned from the contents that have been read
    // initially. Both playlists might have been modified in the meantime.
    let load_local_keys = async {
        let keys = if let Some(tx) = &mut tx {
            load_local_playlist_keys(tx, local_playlist_id).await?
        } else {
            load_local_playlist_keys(&mut *pool.acquire().await?, local_playlist_id).await?
        };
        anyhow::Ok(keys)
    };
    let (local_keys, remote_info) = futures_util::try_join!(load_local_keys, remote.info())?;
    ensure!(
        local_keys == local_current_keys,
        "the local playlist has been modified concurrently, please try again"
    );
    ensure!(
        remote_info.version == version,
        "the {service} playlist has been modified concurrently, please try again"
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
            "Updating {service} playlist with {count} operation(s)",
            count = remote_edits.len()
        );
        for edit in remote_edits {
            version = remote.apply_edit(edit, &version).await.with_context(|| {
                format!("modify {service} playlist, the local playlist remains unmodified")
            })?;
        }
        remote.verify(remote_target_keys).await?;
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
    Ok(version)
}
