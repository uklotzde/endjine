// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of a local playlist with a remote playlist.

use std::{collections::HashSet, fmt, path::Path};

use anyhow::{Context as _, ensure};
use itertools::Itertools as _;
use sqlx::SqlitePool;

use crate::{
    Information, OriginTrackRef, Playlist, PlaylistId, RunMode, TrackFileResolver,
    database::begin_exclusive,
};

use super::{
    Entries, InitialSync, ListEdit, LocalEntry, MappingStore, MatchThresholds, PairingParams,
    RemoteEntry, RemoteSearch, ReportTrack, Side, SideChanges, SideKey, Status, SyncReport,
    SyncState, TrackMetadata, UnpairedReason, UnpairedTrack, load_local_playlist,
    load_local_playlist_keys, pair_entries, plan_list_edits, plan_missing_inserts, plan_sync,
    rekey_base, target_keys,
};

/// Metadata of a remote playlist.
pub(crate) struct RemotePlaylistInfo {
    pub name: String,

    /// The number of items, if known.
    pub item_count: Option<usize>,

    /// Changes whenever the playlist is modified.
    pub version: String,
}

/// An item of a remote playlist.
pub(crate) struct RemoteItem<K> {
    pub key: K,

    /// The metadata of a track, or why the item cannot be paired if it is not a track.
    pub metadata: Result<TrackMetadata, &'static str>,

    pub report: ReportTrack,
}

/// A remote playlist that is synchronized with a local playlist.
pub(crate) trait RemotePlaylist: RemoteSearch {
    type Key: SideKey + fmt::Display;

    /// Maximum number of items that are removed or inserted by a single edit.
    const MAX_ITEMS_PER_EDIT: usize;

    /// Identifies the playlist.
    fn id(&self) -> &str;

    /// Reads the metadata with the current version.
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

    /// Applies to both playlists.
    ///
    /// The database is only backed up if the local playlist is modified.
    pub run_mode: &'a RunMode,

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
/// Duplicates in the remote playlist are removed and re-inserted. If this fails
/// or is interrupted, the next synchronization must not mistake the missing
/// items for removals by the user. Their pairs are removed from the stored
/// state in advance.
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
        preferred,
        run_mode,
        state_file,
        resolver,
        thresholds,
        search,
        ..
    } = *params;
    let remote_playlist_id = remote.id();
    let local_database = Information::load(&mut *pool.acquire().await?)
        .await
        .context("load database information record")?
        .uuid()
        .to_string();

    let (state, initial) = load_state(params, &local_database, remote_playlist_id)?;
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
        .map(|state| rekey_base(state, mappings, &library));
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
    report.conflicts = plan.conflicts;
    entries.fill_report(&mut report);

    let RunMode::Apply { backup_file_path } = run_mode else {
        return Ok(report);
    };

    let changes = PlannedChanges {
        backup_file_path: backup_file_path.as_deref(),
        local_playlist_id,
        local_target: (local_current_keys != local_target_keys)
            .then_some((local_target_refs, local_target_keys.as_slice())),
        local_current_keys: &local_current_keys,
        remote_edits,
        remote_target_keys: &remote_target_keys,
        previous_state: state,
    };
    let version = apply_changes(pool, remote, params, version, changes).await?;
    report.applied = true;

    SyncState::new(
        local_database,
        local_playlist_path.to_owned(),
        remote_playlist_id.to_owned(),
        Some(version),
        plan.merged,
    )
    .with_local_refs(&library)
    .save(state_file)
    .context("save sync state")?;
    log::info!(
        "Stored sync state in \"{state_file}\"",
        state_file = state_file.display()
    );
    Ok(report)
}

/// Loads the state of the previous synchronization, if any.
///
/// Also returns how to combine both playlists without a common base.
fn load_state(
    params: &SyncParams<'_>,
    local_database: &str,
    remote_playlist_id: &str,
) -> anyhow::Result<(Option<SyncState>, InitialSync)> {
    let SyncParams {
        local_playlist_path,
        initial,
        state_file,
        ..
    } = *params;
    let state = SyncState::load(state_file).context("load sync state")?;
    let initial = if let Some(state) = &state {
        state.ensure_playlists(local_database, local_playlist_path, remote_playlist_id)?;
        // Irrelevant with a common base.
        InitialSync::default()
    } else {
        initial.context(
            "first synchronization of this playlist: specify how to combine both playlists with the \"initial\" option",
        )?
    };
    Ok((state, initial))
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
        ensure_all_items_read(R::SERVICE, &info, items.len())?;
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

/// Ensures that all items of the remote playlist have been read.
///
/// Missing items would be mistaken for removals by the user. An empty
/// playlist is only accepted if it is known to be empty.
fn ensure_all_items_read(
    service: &str,
    info: &RemotePlaylistInfo,
    read_count: usize,
) -> anyhow::Result<()> {
    let RemotePlaylistInfo {
        name,
        item_count,
        version: _,
    } = info;
    if let Some(item_count) = *item_count {
        ensure!(
            read_count >= item_count,
            "only {read_count} of {item_count} item(s) of the {service} playlist \"{name}\" are accessible"
        );
    } else {
        ensure!(
            read_count > 0,
            "the items of the {service} playlist \"{name}\" are not accessible"
        );
    }
    Ok(())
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
            metadata,
            report,
        } = item;
        keys.push(key.clone());
        if !seen.insert(key.clone()) {
            duplicates.push(report);
            continue;
        }
        let (metadata, status) = match metadata {
            Ok(metadata) => (Some(metadata), Status::Pending),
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
            metadata,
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
    plan_list_edits(current_keys, target_keys, R::MAX_ITEMS_PER_EDIT)
        .into_iter()
        .map(|edit| edit.try_map_items(pair_keys::<R>))
        .collect()
}

/// Converts the keys of items that are removed or inserted.
///
/// Only paired items are removed or inserted, all others must only be moved.
fn pair_keys<R: RemotePlaylist>(keys: Vec<R::Key>) -> anyhow::Result<Vec<String>> {
    keys.into_iter()
        .map(|key| {
            key.pair_key().map(ToOwned::to_owned).with_context(|| {
                format!(
                    "unexpected modification of {service} playlist item {key}",
                    service = R::SERVICE
                )
            })
        })
        .collect()
}

/// The items that are removed and then inserted again by the edits.
fn reinserted_items(edits: &[ListEdit<String>]) -> HashSet<String> {
    let mut removed = HashSet::new();
    let mut reinserted = HashSet::new();
    for edit in edits {
        match edit {
            ListEdit::Remove { items } => removed.extend(items),
            ListEdit::Insert { items, .. } => {
                reinserted.extend(items.iter().filter(|item| removed.contains(item)).cloned());
            }
            ListEdit::Move { .. } => (),
        }
    }
    reinserted
}

/// Applies the edits to the remote playlist.
///
/// If an edit fails, the `reinserted` items that are missing are inserted
/// again before returning the error. Returns the new version.
async fn apply_remote_edits<R: RemotePlaylist>(
    remote: &R,
    mut version: String,
    edits: Vec<ListEdit<String>>,
    reinserted: &HashSet<String>,
    target_keys: &[R::Key],
) -> anyhow::Result<String> {
    for edit in edits {
        match remote.apply_edit(edit, &version).await {
            Ok(new_version) => version = new_version,
            Err(err) => {
                if !reinserted.is_empty()
                    && let Err(restore_err) =
                        restore_missing_items(remote, reinserted, target_keys).await
                {
                    log::error!(
                        "Failed to restore items of the {service} playlist, some of them might be missing: {items}: {restore_err:#}",
                        service = R::SERVICE,
                        items = reinserted.iter().join(", ")
                    );
                }
                return Err(err);
            }
        }
    }
    Ok(version)
}

/// Inserts those of the `reinserted` items that are missing in the remote playlist.
///
/// The playlist is read again, because a failed edit might have been applied anyway.
async fn restore_missing_items<R: RemotePlaylist>(
    remote: &R,
    reinserted: &HashSet<String>,
    target_keys: &[R::Key],
) -> anyhow::Result<()> {
    let mut version = remote.info().await?.version;
    let current_keys = remote
        .read_items()
        .await?
        .into_iter()
        .map(|item| item.key)
        .collect::<Vec<_>>();
    // Other items are only identified by their previous position.
    let target_keys = target_keys
        .iter()
        .filter(|key| key.pair_key().is_some())
        .cloned()
        .collect::<Vec<_>>();
    let restorable = reinserted
        .iter()
        .map(|key| R::Key::from_pair_key(key))
        .collect();
    let edits = plan_missing_inserts(
        &current_keys,
        &target_keys,
        &restorable,
        R::MAX_ITEMS_PER_EDIT,
    );
    for edit in edits {
        version = remote
            .apply_edit(edit.try_map_items(pair_keys::<R>)?, &version)
            .await?;
    }
    Ok(())
}

/// The planned changes of both playlists.
struct PlannedChanges<'a, K> {
    /// Back up the database into this new file before modifying the local playlist.
    backup_file_path: Option<&'a Path>,
    local_playlist_id: PlaylistId,
    /// The keys of the local playlist from which the changes have been planned.
    local_current_keys: &'a [String],
    /// The new tracks and their keys, if the local playlist is modified.
    local_target: Option<(Vec<OriginTrackRef>, &'a [String])>,
    remote_edits: Vec<ListEdit<String>>,
    remote_target_keys: &'a [K],
    /// The state of the previous synchronization, if any.
    previous_state: Option<SyncState>,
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
        backup_file_path,
        local_playlist_id,
        local_current_keys,
        local_target,
        remote_edits,
        remote_target_keys,
        previous_state,
    } = changes;
    let SyncParams {
        local_playlist_path,
        state_file,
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
        let reinserted = reinserted_items(&remote_edits);
        if let Some(mut state) = previous_state.filter(|_| !reinserted.is_empty()) {
            state.base.retain(|pair| !reinserted.contains(&pair.remote));
            state.save(state_file).context("save interim sync state")?;
        }
        version = apply_remote_edits(
            remote,
            version,
            remote_edits,
            &reinserted,
            remote_target_keys,
        )
        .await
        .with_context(|| {
            format!("modify {service} playlist, the local playlist remains unmodified")
        })?;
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

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        future,
        path::PathBuf,
    };

    use anyhow::bail;

    use crate::{
        playlist_sync::{
            PairKey, RemoteCandidate, RemoteSearch, SearchTerms, apply_list_edit, load_local_tracks,
        },
        test_db::{empty_database, execute, insert_information, insert_track},
        test_dir::TestDir,
        test_path::library_path,
    };

    use super::*;

    /// A remote playlist whose inserts fail for a number of times.
    struct FakePlaylist {
        items: RefCell<Vec<String>>,
        failing_inserts: Cell<usize>,
        /// Whether the items are returned when reading the playlist.
        is_accessible: bool,
    }

    impl FakePlaylist {
        fn new(items: &[&str]) -> Self {
            Self {
                items: RefCell::new(items.iter().copied().map(ToOwned::to_owned).collect()),
                failing_inserts: Cell::new(0),
                is_accessible: true,
            }
        }
    }

    impl RemoteSearch for FakePlaylist {
        const SERVICE: &'static str = "Fake";

        fn isrc_query(&self, isrc: &str) -> String {
            isrc.to_owned()
        }

        fn text_queries(&self, _terms: &SearchTerms, _metadata: &TrackMetadata) -> Vec<String> {
            Vec::new()
        }

        async fn search(&self, _query: &str) -> anyhow::Result<Vec<RemoteCandidate>> {
            future::ready(Ok(Vec::new())).await
        }

        async fn liked_tracks(&self) -> anyhow::Result<Vec<RemoteCandidate>> {
            future::ready(Ok(Vec::new())).await
        }
    }

    impl RemotePlaylist for FakePlaylist {
        type Key = String;

        const MAX_ITEMS_PER_EDIT: usize = 10;

        fn id(&self) -> &'static str {
            "remote"
        }

        async fn info(&self) -> anyhow::Result<RemotePlaylistInfo> {
            let info = RemotePlaylistInfo {
                name: String::new(),
                item_count: Some(self.items.borrow().len()),
                version: String::new(),
            };
            future::ready(Ok(info)).await
        }

        async fn read_items(&self) -> anyhow::Result<Vec<RemoteItem<String>>> {
            let items = self
                .items
                .borrow()
                .iter()
                .filter(|_| self.is_accessible)
                .map(|id| RemoteItem {
                    key: id.clone(),
                    metadata: Ok(TrackMetadata::default()),
                    report: ReportTrack::default(),
                })
                .collect();
            future::ready(Ok(items)).await
        }

        async fn apply_edit(
            &self,
            edit: ListEdit<String>,
            _version: &str,
        ) -> anyhow::Result<String> {
            if matches!(edit, ListEdit::Insert { .. })
                && let Some(remaining) = self.failing_inserts.get().checked_sub(1)
            {
                self.failing_inserts.set(remaining);
                bail!("insert failed");
            }
            apply_list_edit(&mut self.items.borrow_mut(), &edit);
            future::ready(Ok(String::new())).await
        }

        async fn verify(&self, target_keys: &[String]) -> anyhow::Result<()> {
            let is_equal = *self.items.borrow() == target_keys;
            future::ready(is_equal.then_some(()).context("mismatch")).await
        }
    }

    /// A local playlist that has been synchronized before.
    ///
    /// Contains the tracks "a", "x", and "b", which are mapped manually.
    struct SyncedPlaylist {
        pool: SqlitePool,
        resolver: TrackFileResolver,
        state_file: PathBuf,
        mapping_file: PathBuf,
        base: Vec<PairKey>,
        _dir: TestDir,
    }

    impl SyncedPlaylist {
        const DATABASE: &str = "00000000-0000-0000-0000-000000000001";

        async fn new(test_name: &str) -> Self {
            let dir = TestDir::new(test_name);
            let state_file = dir.join("state.json");
            let mapping_file = dir.join("mappings.json");
            let pool = empty_database().await;
            insert_information(&pool, Self::DATABASE).await;
            execute(
                &pool,
                r#"INSERT INTO "Playlist" ("id","title","parentListId","isPersisted","nextListId","lastEditTime","isExplicitlyExported") VALUES
                (1,'local',0,1,0,'2026-01-01 00:00:00',0);"#,
            )
            .await;
            let mut mappings = MappingStore::default();
            let mut base = Vec::new();
            for (id, name) in [(1, "a"), (2, "x"), (3, "b")] {
                let pair = PairKey {
                    local: format!("../{name}.mp3"),
                    remote: format!("r{name}"),
                };
                insert_track(&pool, id, &pair.local).await;
                mappings.set_manual(&pair.local, &pair.remote);
                base.push(pair);
            }
            mappings.save(&mapping_file).unwrap();
            let track_refs = load_local_tracks(&pool)
                .await
                .unwrap()
                .into_iter()
                .map(|track| track.track_ref);
            Playlist::append_tracks(
                &mut pool.acquire().await.unwrap(),
                PlaylistId::new(1),
                track_refs,
            )
            .await
            .unwrap();
            SyncState::new(
                Self::DATABASE.into(),
                "local".into(),
                "remote".into(),
                None,
                base.clone(),
            )
            .save(&state_file)
            .unwrap();
            Self {
                pool,
                resolver: TrackFileResolver::new(library_path(&dir)),
                state_file,
                mapping_file,
                base,
                _dir: dir,
            }
        }

        async fn sync(&self, remote: &FakePlaylist) -> anyhow::Result<SyncReport> {
            let params = SyncParams {
                resolver: &self.resolver,
                local_playlist_path: "local",
                initial: None,
                preferred: Side::Local,
                thresholds: MatchThresholds::default(),
                search: false,
                run_mode: &RunMode::Apply {
                    backup_file_path: None,
                },
                state_file: &self.state_file,
                mapping_file: &self.mapping_file,
            };
            sync_playlist(&self.pool, remote, &params).await
        }

        async fn local_keys(&self) -> Vec<String> {
            load_local_playlist_keys(&mut self.pool.acquire().await.unwrap(), PlaylistId::new(1))
                .await
                .unwrap()
        }

        fn stored_state(&self) -> SyncState {
            SyncState::load(&self.state_file).unwrap().unwrap()
        }

        fn stored_base(&self) -> Vec<PairKey> {
            self.stored_state().base
        }
    }

    #[tokio::test]
    async fn failed_reinsertion_of_duplicates_is_not_a_removal() {
        // The first insert fails, then also the insert for restoring the items.
        for (failing_inserts, expected_after_failure) in
            [(1, &["ra", "rx", "rb"][..]), (2, &["ra", "rb"])]
        {
            let synced = SyncedPlaylist::new(&format!("sync-reinsert-{failing_inserts}")).await;
            let remote = FakePlaylist {
                failing_inserts: Cell::new(failing_inserts),
                ..FakePlaylist::new(&["ra", "rx", "rb", "rx"])
            };

            assert!(synced.sync(&remote).await.is_err());
            assert_eq!(*remote.items.borrow(), expected_after_failure);

            synced.sync(&remote).await.unwrap();
            assert_eq!(*remote.items.borrow(), ["ra", "rx", "rb"]);
            assert_eq!(
                synced.local_keys().await,
                ["../a.mp3", "../x.mp3", "../b.mp3"]
            );
            assert_eq!(synced.stored_base(), synced.base);
        }
    }

    #[tokio::test]
    async fn inaccessible_items_are_not_removed() {
        let synced = SyncedPlaylist::new("sync-inaccessible").await;
        let local_keys = synced.local_keys().await;
        let mut remote = FakePlaylist::new(&["ra", "rx", "rb"]);
        remote.is_accessible = false;
        assert!(synced.sync(&remote).await.is_err());
        assert_eq!(synced.local_keys().await, local_keys);
        assert_eq!(synced.stored_base(), synced.base);

        // The user has removed all items.
        synced.sync(&FakePlaylist::new(&[])).await.unwrap();
        assert_eq!(synced.local_keys().await, [] as [&str; 0]);
    }

    #[tokio::test]
    async fn state_of_another_database_is_rejected() {
        let synced = SyncedPlaylist::new("sync-database").await;
        let keys = ["ra", "rx", "rb"];
        let remote = FakePlaylist::new(&keys);

        // The database is unknown in files of previous versions.
        let mut state = synced.stored_state();
        state.local_database = None;
        state.save(&synced.state_file).unwrap();
        synced.sync(&remote).await.unwrap();
        let state = synced.stored_state();
        assert_eq!(
            state.local_database.as_deref(),
            Some(SyncedPlaylist::DATABASE)
        );

        // Another library with an empty playlist at the same path.
        execute(
            &synced.pool,
            r#"DELETE FROM "PlaylistEntity";
            UPDATE "Information" SET "uuid"='00000000-0000-0000-0000-000000000002';"#,
        )
        .await;
        assert!(synced.sync(&remote).await.is_err());
        assert_eq!(*remote.items.borrow(), keys);
        assert_eq!(synced.stored_state(), state);
    }

    #[test]
    fn empty_playlist_must_be_known_to_be_empty() {
        for (item_count, read_count, expected) in [
            (Some(0), 0, true),
            (Some(2), 2, true),
            (Some(2), 1, false),
            (None, 0, false),
            (None, 1, true),
        ] {
            let info = RemotePlaylistInfo {
                name: String::new(),
                item_count,
                version: String::new(),
            };
            assert_eq!(
                ensure_all_items_read("Fake", &info, read_count).is_ok(),
                expected,
                "{item_count:?} {read_count}"
            );
        }
    }
}
