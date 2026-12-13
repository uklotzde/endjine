// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of a local playlist with a Spotify playlist.

use std::{collections::HashSet, fmt, path::Path};

use anyhow::{Context as _, bail, ensure};
use itertools::Itertools as _;
use sqlx::{SqliteConnection, SqlitePool};

use crate::{
    OriginTrackRef, Playlist, PlaylistId, TrackFileResolver, backup_database,
    playlist_sync::{
        Entries, InitialSync, ListEdit, LocalEntry, MappingStore, MatchThresholds, PairKey,
        PairingParams, RemoteCandidate, RemoteEntry, RemoteSearch, RemoteTrack, ReportTrack, Side,
        SideChanges, SideItem, SideKey, Status, SyncPlan, SyncReport, SyncState, TrackMetadata,
        UnpairedReason, UnpairedTrack, load_local_playlist, pair_entries, plan_list_edits,
        plan_sync,
    },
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

impl SideKey for RemoteKey {
    fn pair_key(&self) -> Option<&str> {
        match self {
            Self::Uri(uri) => Some(uri),
            // Never paired.
            Self::Unavailable { .. } | Self::LocalFile { .. } => None,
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

    /// File for the new state, which is saved after the changes have been applied.
    pub state_file: &'a Path,

    /// File for the mappings, which are saved if they have been modified.
    pub mapping_file: &'a Path,
}

/// Synchronizes a local playlist with a Spotify playlist.
///
/// `state` is the state of the previous synchronization, if any. The new
/// state is saved after the changes have been applied, before anything else
/// could fail. Otherwise the next synchronization would merge against an
/// outdated base.
///
/// New automatic matches are added to `mappings`, which are saved
/// in any case, i.e. also after a dry run or a failure.
pub async fn sync_spotify_playlist(
    pool: &SqlitePool,
    client: &SpotifyClient,
    mappings: &mut MappingStore,
    state: Option<&SyncState>,
    params: &SpotifySyncParams<'_>,
) -> anyhow::Result<SyncReport> {
    let result = sync(pool, client, mappings, state, params).await;
    let saved = save_mappings(mappings, params.mapping_file);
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

fn save_mappings(mappings: &mut MappingStore, mapping_file: &Path) -> anyhow::Result<()> {
    if mappings
        .save_if_modified(mapping_file)
        .context("save mappings")?
    {
        log::info!(
            "Stored mappings in \"{mapping_file}\"",
            mapping_file = mapping_file.display()
        );
    }
    Ok(())
}

async fn sync(
    pool: &SqlitePool,
    client: &SpotifyClient,
    mappings: &mut MappingStore,
    state: Option<&SyncState>,
    params: &SpotifySyncParams<'_>,
) -> anyhow::Result<SyncReport> {
    let SpotifySyncParams {
        local_playlist_path,
        spotify_playlist_id,
        initial,
        preferred,
        apply,
        state_file,
        resolver,
        thresholds,
        search,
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

    let pairing_params = PairingParams {
        pool,
        resolver,
        thresholds,
        search: search.then_some(client),
        remote_name: "Spotify",
    };
    let library = pair_entries(&pairing_params, mappings, &mut entries).await?;

    // Plan the synchronization.
    let base = state.map(|state| state.base.as_slice());
    let plan = plan_sync(
        base,
        entries.local_items(),
        entries.remote_items(|key| matches!(key, RemoteKey::Unavailable { .. })),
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
    let local_target_refs = entries.local_track_refs(&local_target_keys, library.as_ref())?;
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
    let snapshot_id = apply_changes(pool, client, params, snapshot_id, changes).await?;
    report.applied = true;

    let SyncPlan { merged, .. } = plan;
    SyncState::new(
        local_playlist_path.to_owned(),
        spotify_playlist_id.to_owned(),
        Some(snapshot_id),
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
/// Returns the entries, the keys of all Spotify playlist items including
/// duplicates, and the snapshot id of the Spotify playlist.
async fn read_playlists(
    pool: &SqlitePool,
    client: &SpotifyClient,
    params: &SpotifySyncParams<'_>,
    remote_duplicates: &mut Vec<ReportTrack>,
) -> anyhow::Result<(Entries<RemoteKey>, Vec<RemoteKey>, String)> {
    let SpotifySyncParams {
        local_playlist_id,
        spotify_playlist_id,
        ..
    } = *params;
    let read_local = async {
        let mut connection = pool.acquire().await?;
        load_local_playlist(&mut connection, local_playlist_id)
            .await
            .context("load local playlist")
    };
    let read_remote = async {
        let spotify_playlist = client.playlist(spotify_playlist_id).await?;
        let spotify_items = client.playlist_items(spotify_playlist_id).await?;
        ensure!(
            client.playlist(spotify_playlist_id).await?.snapshot_id == spotify_playlist.snapshot_id,
            "the Spotify playlist has been modified while reading it, please try again"
        );
        Ok((spotify_playlist, spotify_items))
    };
    let (local_items, (spotify_playlist, spotify_items)) =
        tokio::try_join!(read_local, read_remote)?;
    log::info!(
        "Local playlist: {count} track(s)",
        count = local_items.len()
    );
    log::info!(
        "Spotify playlist \"{name}\": {count} item(s)",
        name = spotify_playlist.name,
        count = spotify_items.len()
    );

    let local = local_items.into_iter().map(LocalEntry::new).collect();
    let (remote_current_keys, remote) = remote_entries(spotify_items, remote_duplicates);
    Ok((
        Entries { local, remote },
        remote_current_keys,
        spotify_playlist.snapshot_id,
    ))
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
        .map(|edit| edit.try_map_items(uris))
        .collect()
}

fn target_keys<K: Clone>(items: &[SideItem<K>], paired: impl Fn(&PairKey) -> K) -> Vec<K> {
    items
        .iter()
        .map(|item| match item {
            SideItem::Paired(pair) => paired(pair),
            SideItem::Unpaired(key) | SideItem::Unknown(key) => key.clone(),
        })
        .collect()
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
    client: &SpotifyClient,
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

/// Identifies an item of the Spotify playlist at a position.
///
/// A relinked track is identified by the original track in the playlist.
fn remote_key(position: usize, item: &PlaylistItem) -> RemoteKey {
    match item.playable() {
        Some(PlayableItem::Track(track)) if item.is_local || track.is_local => {
            RemoteKey::LocalFile {
                uri: track.uri.clone(),
                position,
            }
        }
        Some(PlayableItem::Track(track)) => RemoteKey::Uri(
            track
                .linked_from
                .as_ref()
                .map_or(&track.uri, |linked_from| &linked_from.uri)
                .clone(),
        ),
        Some(PlayableItem::Episode(episode)) => RemoteKey::Uri(episode.uri.clone()),
        Some(PlayableItem::Unknown) | None => RemoteKey::Unavailable { position },
    }
}

/// Classifies the items of the Spotify playlist.
///
/// Returns the keys of all items in order, including duplicates,
/// and the unique entries.
fn remote_entries(
    items: Vec<PlaylistItem>,
    duplicates: &mut Vec<ReportTrack>,
) -> (Vec<RemoteKey>, Vec<RemoteEntry<RemoteKey>>) {
    let mut keys = Vec::with_capacity(items.len());
    let mut entries = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for (position, item) in items.into_iter().enumerate() {
        let key = remote_key(position, &item);
        let (track, report, unsupported) = match (item.into_playable(), &key) {
            (Some(PlayableItem::Track(mut track)), RemoteKey::Uri(uri)) => {
                // Match a relinked track by the relinked metadata.
                let metadata = spotify_metadata(&track);
                track.linked_from = None;
                track.uri.clone_from(uri);
                let report = spotify_report_track(&track, Some(position));
                let id = track.uri;
                (Some(RemoteTrack { id, metadata }), report, None)
            }
            (Some(PlayableItem::Track(track)), _) => (
                None,
                spotify_report_track(&track, Some(position)),
                Some("local file"),
            ),
            (Some(PlayableItem::Episode(episode)), _) => (
                None,
                ReportTrack {
                    key: episode.uri,
                    title: Some(episode.name),
                    position: Some(position),
                    ..Default::default()
                },
                Some("podcast episode"),
            ),
            (Some(PlayableItem::Unknown) | None, _) => (
                None,
                ReportTrack {
                    key: key.to_string(),
                    position: Some(position),
                    ..Default::default()
                },
                Some("unavailable"),
            ),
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

/// Maximum number of ISRCs of a local track that are searched for.
const MAX_ISRC_SEARCHES: usize = 3;

impl RemoteSearch for SpotifyClient {
    async fn search(&self, metadata: &TrackMetadata) -> anyhow::Result<Vec<RemoteCandidate>> {
        let mut candidates = Vec::<RemoteCandidate>::new();
        for isrc in metadata.isrcs.iter().take(MAX_ISRC_SEARCHES) {
            let found = spotify_candidates(self.search_tracks(&format!("isrc:{isrc}")).await?);
            // The ISRCs of the candidates are normalized, i.e. only valid ISRCs match.
            if found
                .iter()
                .any(|candidate| candidate.metadata.shares_isrc(metadata))
            {
                return Ok(found);
            }
            for track in found {
                if candidates.iter().all(|other| other.id != track.id) {
                    candidates.push(track);
                }
            }
        }
        for query in search_queries(metadata) {
            let mut found = spotify_candidates(self.search_tracks(&query).await?);
            found.retain(|track| candidates.iter().all(|other| other.id != track.id));
            if !found.is_empty() {
                candidates.extend(found);
                break;
            }
        }
        Ok(candidates)
    }
}

fn spotify_candidates(tracks: Vec<Track>) -> Vec<RemoteCandidate> {
    tracks
        .into_iter()
        .map(|track| RemoteCandidate {
            metadata: spotify_metadata(&track),
            report: spotify_report_track(&track, None),
            id: track.uri,
        })
        .collect()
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
    client: &SpotifyClient,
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
    client: &SpotifyClient,
    playlist_id: &str,
    target_keys: &[RemoteKey],
) -> anyhow::Result<()> {
    let items = client.playlist_items(playlist_id).await?;
    let keys = items
        .iter()
        .enumerate()
        .map(|(position, item)| remote_key(position, item))
        .collect::<Vec<_>>();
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
        let (keys, entries) = remote_entries(items, &mut Vec::new());
        assert_eq!(keys, [uri("a")]);
        assert_eq!(entries[0].track.as_ref().unwrap().id, "spotify:track:a");
        assert_eq!(entries[0].report.key, "spotify:track:a");
    }

    fn pair(id: &str) -> PairKey {
        PairKey {
            local: format!("local/{id}"),
            remote: format!("spotify:track:{id}"),
        }
    }

    #[test]
    fn local_items_are_kept_if_spotify_items_are_unavailable() {
        let base = [pair("a"), pair("b"), pair("c")];
        let local_items = vec![
            SideItem::<String>::Paired(pair("a")),
            SideItem::Paired(pair("b")),
            SideItem::Paired(pair("c")),
        ];
        // "b" became unavailable without a URI.
        let remote_items = vec![
            SideItem::Paired(pair("a")),
            SideItem::Unknown(RemoteKey::Unavailable { position: 1 }),
            SideItem::Paired(pair("c")),
        ];
        let plan = plan_sync(
            Some(&base),
            local_items.clone(),
            remote_items.clone(),
            InitialSync::Union,
            Side::Local,
        );
        assert_eq!(plan.merged, base);
        assert_eq!(plan.local_target, local_items);
        assert_eq!(plan.remote_target, remote_items);
        let remote_target_keys = target_keys(&plan.remote_target, |pair| {
            RemoteKey::Uri(pair.remote.clone())
        });
        assert_eq!(
            remote_target_keys,
            [uri("a"), RemoteKey::Unavailable { position: 1 }, uri("c")]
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
