// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of a local playlist with a Spotify playlist.

use std::fmt;

use anyhow::ensure;
use sqlx::SqlitePool;

use crate::playlist_sync::{
    ListEdit, RemoteCandidate, RemoteItem, RemotePlaylist, RemotePlaylistInfo, RemoteSearch,
    ReportTrack, SearchTerms, SideKey, SyncParams, SyncReport, TrackMetadata, sync_playlist,
};

use super::{
    client::{MAX_ITEMS_PER_REQUEST, SpotifyClient},
    model::{PlayableItem, Playlist, PlaylistItem, SavedTrack, Track, User},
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

    fn from_pair_key(key: &str) -> Self {
        Self::Uri(key.to_owned())
    }

    fn is_unknown(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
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

/// Synchronizes a local playlist with a Spotify playlist.
///
/// Fails if the playlist is not owned by the user who has logged in.
///
/// See [`SyncParams`] for the parameters.
pub async fn sync_spotify_playlist(
    pool: &SqlitePool,
    client: &SpotifyClient,
    spotify_playlist_id: &str,
    params: &SyncParams<'_>,
) -> anyhow::Result<SyncReport> {
    let (playlist, user) =
        futures_util::try_join!(client.playlist(spotify_playlist_id), client.current_user())?;
    ensure_owner(&playlist, &user)?;
    let playlist = SpotifyPlaylist {
        client,
        id: spotify_playlist_id,
    };
    sync_playlist(pool, &playlist, params).await
}

/// Ensures that a playlist is owned by the given user.
///
/// The playlists of other users might appear empty, as if all items had
/// been removed.
fn ensure_owner(playlist: &Playlist, user: &User) -> anyhow::Result<()> {
    ensure!(
        playlist.owner.id == user.id,
        "the Spotify playlist \"{name}\" is owned by the user \"{owner}\", but you are logged in as \"{user}\"",
        name = playlist.name,
        owner = playlist.owner.id,
        user = user.id
    );
    Ok(())
}

/// A Spotify playlist.
struct SpotifyPlaylist<'a> {
    client: &'a SpotifyClient,
    id: &'a str,
}

impl RemotePlaylist for SpotifyPlaylist<'_> {
    type Key = RemoteKey;

    const MAX_ITEMS_PER_EDIT: usize = MAX_ITEMS_PER_REQUEST;

    fn id(&self) -> &str {
        self.id
    }

    async fn info(&self) -> anyhow::Result<RemotePlaylistInfo> {
        let playlist = self.client.playlist(self.id).await?;
        Ok(RemotePlaylistInfo {
            item_count: playlist.item_count(),
            name: playlist.name,
            version: playlist.snapshot_id,
        })
    }

    async fn read_items(&self) -> anyhow::Result<Vec<RemoteItem<RemoteKey>>> {
        let items = self.client.playlist_items(self.id).await?;
        Ok(remote_items(items))
    }

    async fn apply_edit(&self, edit: ListEdit<String>, version: &str) -> anyhow::Result<String> {
        let Self { client, id } = *self;
        match edit {
            ListEdit::Remove { items } => {
                log::debug!("Removing {} item(s)", items.len());
                client.remove_items(id, &items, version).await
            }
            ListEdit::Move {
                from,
                length,
                insert_before,
            } => {
                log::debug!("Moving {length} item(s) from {from} before {insert_before}");
                client
                    .move_items(id, from, length, insert_before, version)
                    .await
            }
            ListEdit::Insert { position, items } => {
                log::debug!("Inserting {} item(s) at {position}", items.len());
                client.add_items(id, &items, position).await
            }
        }
    }

    /// Compares the URIs. Unavailable items are compared by their position,
    /// because their keys refer to the positions before the modification.
    async fn verify(&self, target_keys: &[RemoteKey]) -> anyhow::Result<()> {
        let items = self.client.playlist_items(self.id).await?;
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
}

impl RemoteSearch for SpotifyPlaylist<'_> {
    const SERVICE: &'static str = "Spotify";

    fn isrc_query(&self, isrc: &str) -> String {
        format!("isrc:{isrc}")
    }

    fn text_queries(&self, terms: &SearchTerms, metadata: &TrackMetadata) -> Vec<String> {
        search_queries(terms, metadata)
    }

    async fn search(&self, query: &str) -> anyhow::Result<Vec<RemoteCandidate>> {
        let tracks = self.client.search_tracks(query).await?;
        Ok(tracks.iter().map(remote_candidate).collect())
    }

    async fn liked_tracks(&self) -> anyhow::Result<Vec<RemoteCandidate>> {
        let saved_tracks = self.client.saved_tracks().await?;
        Ok(liked_candidates(&saved_tracks))
    }
}

fn remote_candidate(track: &Track) -> RemoteCandidate {
    RemoteCandidate {
        id: track.original_uri().to_owned(),
        metadata: spotify_metadata(track),
        report: spotify_report_track(track, None),
    }
}

/// The liked tracks that could be added to a playlist and played.
fn liked_candidates(saved_tracks: &[SavedTrack]) -> Vec<RemoteCandidate> {
    saved_tracks
        .iter()
        .filter_map(|SavedTrack { track }| track.as_ref())
        .filter(|track| !track.is_local && track.is_playable != Some(false))
        .map(remote_candidate)
        .collect()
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
        Some(PlayableItem::Track(track)) => RemoteKey::Uri(track.original_uri().to_owned()),
        Some(PlayableItem::Episode(episode)) => RemoteKey::Uri(episode.uri.clone()),
        Some(PlayableItem::Unknown) | None => RemoteKey::Unavailable { position },
    }
}

/// Classifies the items of the Spotify playlist.
fn remote_items(items: Vec<PlaylistItem>) -> Vec<RemoteItem<RemoteKey>> {
    items
        .into_iter()
        .enumerate()
        .map(|(position, item)| {
            let key = remote_key(position, &item);
            let (metadata, report) = match (item.into_playable(), &key) {
                (Some(PlayableItem::Track(track)), RemoteKey::Uri(_)) => {
                    // Match a relinked track by the relinked metadata.
                    let metadata = spotify_metadata(&track);
                    let report = spotify_report_track(&track, Some(position));
                    (Ok(metadata), report)
                }
                (Some(PlayableItem::Track(track)), _) => (
                    Err("local file"),
                    spotify_report_track(&track, Some(position)),
                ),
                (Some(PlayableItem::Episode(episode)), _) => (
                    Err("podcast episode"),
                    ReportTrack {
                        key: episode.uri,
                        title: Some(episode.name),
                        position: Some(position),
                        ..Default::default()
                    },
                ),
                (Some(PlayableItem::Unknown) | None, _) => (
                    Err("unavailable"),
                    ReportTrack {
                        key: key.to_string(),
                        position: Some(position),
                        ..Default::default()
                    },
                ),
            };
            RemoteItem {
                key,
                metadata,
                report,
            }
        })
        .collect()
}

fn spotify_metadata(track: &Track) -> TrackMetadata {
    TrackMetadata::new(
        &track.name,
        track.artists.iter().map(|artist| artist.name.as_str()),
        track.duration_secs(),
        track.isrc(),
    )
}

fn spotify_report_track(track: &Track, position: Option<usize>) -> ReportTrack {
    ReportTrack {
        key: track.original_uri().to_owned(),
        artist: Some(track.artist_names()).filter(|artist| !artist.is_empty()),
        title: Some(track.name.clone()),
        album: track.album_name().map(ToOwned::to_owned),
        duration_secs: track.duration_secs(),
        isrc: track.isrc().map(ToOwned::to_owned),
        position,
    }
}

/// Search queries from the most to the least specific.
///
/// The queries use the original tags, which match the metadata on
/// Spotify more closely. A query with the normalized title is the
/// last resort, e.g. if decorations of the title don't match.
fn search_queries(terms: &SearchTerms, metadata: &TrackMetadata) -> Vec<String> {
    let clean = |text: &str| text.replace('"', "").trim().to_owned();
    let title = clean(&terms.title);
    if title.is_empty() {
        // E.g. a track that is only matchable by its ISRC.
        return Vec::new();
    }
    let artist = terms
        .artist
        .as_deref()
        .map(clean)
        .filter(|artist| !artist.is_empty());
    let normalized_title = clean(&metadata.title);
    let mut queries = Vec::with_capacity(4);
    if let Some(artist) = &artist {
        queries.push(format!("track:\"{title}\" artist:\"{artist}\""));
    }
    let base_title = terms.base_title.as_deref().map_or_else(String::new, clean);
    for title in [title, normalized_title, base_title] {
        if title.is_empty() {
            continue;
        }
        let query = match &artist {
            Some(artist) => format!("{title} {artist}"),
            None => title,
        };
        // Case is irrelevant for searching.
        if queries
            .iter()
            .all(|other| !other.eq_ignore_ascii_case(&query))
        {
            queries.push(query);
        }
    }
    queries
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use super::*;
    use crate::playlist_sync::{
        InitialSync, PairKey, Side, SideItem, apply_list_edit, plan_remote_edits, plan_sync,
        remote_entries, target_keys,
    };

    fn plan_edits(
        current: &[RemoteKey],
        target: &[RemoteKey],
    ) -> anyhow::Result<Vec<ListEdit<String>>> {
        plan_remote_edits::<SpotifyPlaylist<'_>>(current, target)
    }

    fn uri(id: &str) -> RemoteKey {
        RemoteKey::Uri(format!("spotify:track:{id}"))
    }

    /// The URIs of the items, `None` for unavailable items.
    fn uris(keys: &[RemoteKey]) -> Vec<Option<String>> {
        keys.iter()
            .map(|key| key.uri().map(ToOwned::to_owned))
            .collect()
    }

    /// Applies the edits like the Spotify API, i.e. by URI and position.
    fn apply(keys: &[RemoteKey], edits: Vec<ListEdit<String>>) -> Vec<Option<String>> {
        let mut uris = uris(keys);
        for edit in edits {
            let Ok(edit) = edit
                .try_map_items(|items| Ok::<_, Infallible>(items.into_iter().map(Some).collect()));
            apply_list_edit(&mut uris, &edit);
        }
        uris
    }

    #[test]
    fn playlists_of_other_users_are_rejected() {
        let playlist: Playlist =
            serde_json::from_str(r#"{"name": "N", "snapshot_id": "S", "owner": {"id": "a"}}"#)
                .unwrap();
        let user = |id: &str| User { id: id.to_owned() };
        assert!(ensure_owner(&playlist, &user("a")).is_ok());
        assert!(ensure_owner(&playlist, &user("b")).is_err());
    }

    #[test]
    fn unavailable_items_are_only_moved() {
        let unavailable = RemoteKey::Unavailable { position: 1 };
        let current = [uri("a"), unavailable.clone(), uri("b"), uri("x")];
        let target = [uri("b"), unavailable, uri("a"), uri("c")];
        let edits = plan_edits(&current, &target).unwrap();
        assert_eq!(apply(&current, edits), uris(&target));
    }

    #[test]
    fn unavailable_items_must_not_be_removed() {
        let current = [uri("a"), RemoteKey::Unavailable { position: 1 }];
        assert!(plan_edits(&current, &[uri("a")]).is_err());
    }

    #[test]
    fn duplicate_local_files_are_only_moved() {
        let local_file = |position| RemoteKey::LocalFile {
            uri: "spotify:local:a:b:c:1".into(),
            position,
        };
        let current = [local_file(0), uri("a"), local_file(2)];
        let target = [uri("a"), local_file(0), local_file(2), uri("b")];
        let edits = plan_edits(&current, &target).unwrap();
        assert!(
            edits
                .iter()
                .all(|edit| !matches!(edit, ListEdit::Remove { .. }))
        );
        assert_eq!(apply(&current, edits), uris(&target));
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
        let (keys, entries) = remote_entries(remote_items(items), &mut Vec::new());
        assert_eq!(keys, [uri("a")]);
        assert_eq!(entries[0].track().unwrap().0, "spotify:track:a");
        assert_eq!(entries[0].report.key, "spotify:track:a");
    }

    #[test]
    fn unusable_liked_tracks_are_skipped() {
        let saved_tracks: Vec<SavedTrack> = serde_json::from_str(
            r#"[
                {"added_at": "2026-01-01T00:00:00Z", "track": {"uri": "spotify:track:a", "name": "A"}},
                {"track": {"uri": "spotify:track:b", "name": "B", "is_playable": true}},
                {"track": {"uri": "spotify:track:c", "name": "C", "is_playable": false}},
                {"track": {"uri": "spotify:local:d", "name": "D", "is_local": true}},
                {"track": null}
            ]"#,
        )
        .unwrap();
        let ids = liked_candidates(&saved_tracks)
            .into_iter()
            .map(|candidate| candidate.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, ["spotify:track:a", "spotify:track:b"]);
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
        let remote_target_keys = target_keys(&plan.remote_target, Side::Remote);
        assert_eq!(
            remote_target_keys,
            [uri("a"), RemoteKey::Unavailable { position: 1 }, uri("c")]
        );
    }

    fn search_terms(title: &str, artist: Option<&str>) -> (SearchTerms, TrackMetadata) {
        let terms = SearchTerms {
            title: title.to_owned(),
            artist: artist.map(ToOwned::to_owned),
            base_title: None,
        };
        let metadata = TrackMetadata::new(title, artist, None, None);
        (terms, metadata)
    }

    #[test]
    fn search_queries_require_a_title() {
        let (terms, metadata) = search_terms("", Some("Artist"));
        assert_eq!(search_queries(&terms, &metadata), Vec::<String>::new());
        let (terms, metadata) = search_terms("Title", None);
        assert_eq!(search_queries(&terms, &metadata), ["Title"]);
    }

    #[test]
    fn search_queries_without_tolerated_suffix() {
        let (mut terms, metadata) = search_terms("Song - Long Version", Some("Artist"));
        terms.base_title.clone_from(&metadata.base_title);
        assert_eq!(
            search_queries(&terms, &metadata).last().map(String::as_str),
            Some("song Artist")
        );
    }

    #[test]
    fn search_queries_use_the_original_tags() {
        let (terms, metadata) = search_terms("Highway to Hell", Some("AC/DC"));
        assert_eq!(
            search_queries(&terms, &metadata),
            [
                "track:\"Highway to Hell\" artist:\"AC/DC\"",
                "Highway to Hell AC/DC",
            ]
        );
        let (terms, metadata) = search_terms("Don't \"Stop\" (Original Mix)", Some("A & B"));
        assert_eq!(
            search_queries(&terms, &metadata),
            [
                "track:\"Don't Stop (Original Mix)\" artist:\"A & B\"",
                "Don't Stop (Original Mix) A & B",
                "dont stop A & B",
            ]
        );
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
