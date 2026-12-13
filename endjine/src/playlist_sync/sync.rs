// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of a local playlist with a remote playlist.

use std::{collections::HashSet, fmt, path::Path};

use anyhow::{Context as _, ensure};
use itertools::Itertools as _;
use sqlx::SqlitePool;

use crate::{OriginTrackRef, Playlist, PlaylistId, TrackFileResolver, backup_database};

use super::{
    Entries, InitialSync, ListEdit, LocalEntry, MappingStore, MatchThresholds, PairingParams,
    RemoteEntry, RemoteSearch, RemoteTrack, ReportTrack, Side, SideChanges, SideKey, Status,
    SyncPlan, SyncReport, SyncState, UnpairedReason, UnpairedTrack, load_local_playlist,
    load_local_playlist_keys, pair_entries, plan_list_edits, plan_sync, target_keys,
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

    /// The track, if it can be paired.
    pub track: Option<RemoteTrack>,

    pub report: ReportTrack,

    /// Why the item cannot be paired, if it is not a track.
    pub unsupported: Option<&'static str>,
}

/// A remote playlist that is synchronized with a local playlist.
pub(crate) trait RemotePlaylist: RemoteSearch {
    type Key: SideKey + fmt::Display;

    /// Name of the remote service for messages.
    const SERVICE: &'static str;

    /// Maximum number of items that are inserted by a single edit.
    const MAX_ITEMS_PER_EDIT: usize;

    /// Identifies the playlist.
    fn id(&self) -> &str;

    /// Reads the name and the current version.
    async fn info(&self) -> anyhow::Result<RemotePlaylistInfo>;

    /// Reads all items in order.
    async fn read_items(&self) -> anyhow::Result<Vec<RemoteItem<Self::Key>>>;

    /// The item that is removed or inserted for a key.
    ///
    /// Fails for items that must only be moved.
    fn edit_item(key: Self::Key) -> anyhow::Result<String>;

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

    /// Path of the local playlist, for identifying the state.
    pub local_playlist_path: &'a str,

    pub local_playlist_id: PlaylistId,

    /// How to combine both playlists without a previous state.
    pub initial: InitialSync,

    /// The side that wins conflicts.
    pub preferred: Side,

    pub thresholds: MatchThresholds,

    /// Search the remote service for local tracks that are not contained
    /// in the remote playlist.
    pub search: bool,

    /// Apply the changes. Otherwise only report what would be changed.
    pub apply: bool,

    /// Back up the database into this new file before modifying the local playlist.
    ///
    /// No backup is created if the local playlist remains unchanged.
    pub backup_file_path: Option<&'a Path>,

    /// File for the new state, which is saved after the changes have been applied.
    pub state_file: &'a Path,

    /// File for the mappings, which are saved if they have been modified.
    pub mapping_file: &'a Path,
}

/// Synchronizes a local playlist with a remote playlist.
///
/// `state` is the state of the previous synchronization, if any. The new
/// state is saved after the changes have been applied, before anything else
/// could fail. Otherwise the next synchronization would merge against an
/// outdated base.
///
/// New automatic matches are added to `mappings`, which are saved
/// in any case, i.e. also after a dry run or a failure.
pub(crate) async fn sync_playlist<R: RemotePlaylist>(
    pool: &SqlitePool,
    remote: &R,
    mappings: &mut MappingStore,
    state: Option<&SyncState>,
    params: &SyncParams<'_>,
) -> anyhow::Result<SyncReport> {
    let result = sync(pool, remote, mappings, state, params).await;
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
    state: Option<&SyncState>,
    params: &SyncParams<'_>,
) -> anyhow::Result<SyncReport> {
    let SyncParams {
        local_playlist_path,
        initial,
        preferred,
        apply,
        state_file,
        resolver,
        thresholds,
        search,
        ..
    } = *params;
    let remote_playlist_id = remote.id();

    if let Some(state) = state {
        state.ensure_playlists(local_playlist_path, remote_playlist_id)?;
    }

    let mut report = SyncReport {
        local_playlist: local_playlist_path.to_owned(),
        remote_playlist: remote_playlist_id.to_owned(),
        ..Default::default()
    };
    let (mut entries, remote_current_keys, version) =
        read_playlists(pool, remote, params, &mut report.remote_duplicates).await?;

    let pairing_params = PairingParams {
        pool,
        resolver,
        thresholds,
        search: search.then_some(remote),
        remote_name: R::SERVICE,
    };
    let library = pair_entries(&pairing_params, mappings, &mut entries).await?;

    // Plan the synchronization.
    let base = state.map(|state| state.base.as_slice());
    let plan = plan_sync(
        base,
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
    let local_target_keys = target_keys(&plan.local_target, |pair| pair.local.clone());
    let remote_target_keys = target_keys(&plan.remote_target, |pair| {
        R::Key::from_pair_key(&pair.remote)
    });
    let local_target_refs = entries.local_track_refs(&local_target_keys, library.as_ref())?;
    let remote_edits = plan_remote_edits::<R>(&remote_current_keys, &remote_target_keys)?;

    report.local_changes = SideChanges::between(&local_current_keys, &local_target_keys);
    report.remote_changes = SideChanges::between(
        &remote_current_keys
            .iter()
            .unique()
            .cloned()
            .collect::<Vec<_>>(),
        &remote_target_keys,
    );
    entries.fill_report(&mut report, plan.conflicts);

    if !apply {
        return Ok(report);
    }

    let changes = PlannedChanges {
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
    params: &SyncParams<'_>,
    remote_duplicates: &mut Vec<ReportTrack>,
) -> anyhow::Result<(Entries<R::Key>, Vec<R::Key>, String)> {
    let read_local = async {
        let mut connection = pool.acquire().await?;
        load_local_playlist(&mut connection, params.local_playlist_id)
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
        let RemoteItem {
            key,
            track,
            report,
            unsupported,
        } = item;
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

/// Plans the edit operations for the remote playlist.
pub(crate) fn plan_remote_edits<R: RemotePlaylist>(
    current_keys: &[R::Key],
    target_keys: &[R::Key],
) -> anyhow::Result<Vec<ListEdit<String>>> {
    let items = |keys: Vec<R::Key>| {
        keys.into_iter()
            .map(R::edit_item)
            .collect::<anyhow::Result<Vec<_>>>()
    };
    plan_list_edits(current_keys, target_keys, R::MAX_ITEMS_PER_EDIT)
        .into_iter()
        .map(|edit| edit.try_map_items(items))
        .collect()
}

/// The planned changes of both playlists.
struct PlannedChanges<'a, K> {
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
        local_current_keys,
        local_target,
        remote_edits,
        remote_target_keys,
    } = changes;
    let SyncParams {
        local_playlist_path,
        local_playlist_id,
        backup_file_path,
        ..
    } = *params;
    let service = R::SERVICE;
    if local_target.is_none() && remote_edits.is_empty() {
        return Ok(version);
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
    // Lock the database before modifying the remote playlist. This fails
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
