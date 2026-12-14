// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of a local playlist with a Spotify playlist.

use std::fmt;

use anyhow::ensure;
use sqlx::SqlitePool;

use crate::playlist_sync::{
    ListEdit, MappingStore, RemoteCandidate, RemoteItem, RemotePlaylist, RemotePlaylistInfo,
    RemoteSearch, RemoteTrack, ReportTrack, SearchTerms, SideKey, SyncParams, SyncReport,
    SyncState, TrackMetadata, sync_playlist,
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
/// See [`SyncParams`] for the parameters and [`sync_playlist`] for the
/// handling of `state` and `mappings`.
pub async fn sync_spotify_playlist(
    pool: &SqlitePool,
    client: &SpotifyClient,
    spotify_playlist_id: &str,
    mappings: &mut MappingStore,
    state: Option<&SyncState>,
    params: &SyncParams<'_>,
) -> anyhow::Result<SyncReport> {
    let playlist = SpotifyPlaylist {
        client,
        id: spotify_playlist_id,
    };
    sync_playlist(pool, &playlist, mappings, state, params).await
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
        let mut snapshot_id = version.to_owned();
        match edit {
            ListEdit::Remove { items } => {
                log::debug!("Removing {} item(s)", items.len());
                snapshot_id = client.remove_items(id, &items, &snapshot_id).await?;
            }
            ListEdit::Move {
                from,
                length,
                insert_before,
            } => {
                log::debug!("Moving {length} item(s) from {from} before {insert_before}");
                snapshot_id = client
                    .move_items(id, from, length, insert_before, &snapshot_id)
                    .await?;
            }
            ListEdit::Insert { position, items } => {
                log::debug!("Inserting {} item(s) at {position}", items.len());
                snapshot_id = client.add_items(id, &items, position).await?;
            }
        }
        Ok(snapshot_id)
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
        let candidates = tracks
            .into_iter()
            .map(|mut track| {
                // Identify a relinked track by the original track like
                // in the playlist, see `remote_key()`.
                if let Some(linked_from) = track.linked_from.take() {
                    track.uri = linked_from.uri;
                }
                RemoteCandidate {
                    metadata: spotify_metadata(&track),
                    report: spotify_report_track(&track, None),
                    id: track.uri,
                }
            })
            .collect();
        Ok(candidates)
    }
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
fn remote_items(items: Vec<PlaylistItem>) -> Vec<RemoteItem<RemoteKey>> {
    items
        .into_iter()
        .enumerate()
        .map(|(position, item)| {
            let key = remote_key(position, &item);
            let (track, report) = match (item.into_playable(), &key) {
                (Some(PlayableItem::Track(mut track)), RemoteKey::Uri(uri)) => {
                    // Match a relinked track by the relinked metadata.
                    let metadata = spotify_metadata(&track);
                    track.uri.clone_from(uri);
                    let report = spotify_report_track(&track, Some(position));
                    let id = track.uri;
                    (Ok(RemoteTrack { id, metadata }), report)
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
            RemoteItem { key, track, report }
        })
        .collect()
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
    let mut queries = Vec::with_capacity(3);
    if let Some(artist) = &artist {
        queries.push(format!("track:\"{title}\" artist:\"{artist}\""));
    }
    for title in [title, normalized_title] {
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
    use super::*;
    use crate::playlist_sync::{
        InitialSync, PairKey, Side, SideItem, move_range, plan_remote_edits, plan_sync,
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
        let edits = plan_edits(&current, &target).unwrap();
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
        let (keys, entries) = remote_entries(remote_items(items), &mut Vec::new());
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
        };
        let metadata = TrackMetadata::new(title, artist, None, None, None);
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
