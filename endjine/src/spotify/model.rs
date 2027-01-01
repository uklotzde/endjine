// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Objects of the Spotify Web API.
//!
//! Only the fields that are needed for synchronization.

use itertools::Itertools as _;
use serde::Deserialize;

/// A page of items.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Paging<T> {
    pub(crate) items: Vec<T>,

    /// URL of the next page.
    #[serde(default)]
    pub(crate) next: Option<String>,
}

/// Metadata of a playlist.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Playlist {
    pub(crate) name: String,
    pub(crate) snapshot_id: String,
    pub(crate) owner: User,

    /// Missing if the items are not accessible.
    #[serde(default)]
    items: Option<PlaylistItems>,

    /// Deprecated alias of `items` that is still returned.
    #[serde(default)]
    tracks: Option<PlaylistItems>,
}

impl Playlist {
    /// The total number of items, if known.
    #[must_use]
    pub(crate) fn item_count(&self) -> Option<usize> {
        self.items
            .as_ref()
            .or(self.tracks.as_ref())
            .map(|items| items.total)
    }
}

/// Summary of the items of a playlist.
#[derive(Debug, Clone, Deserialize)]
struct PlaylistItems {
    total: usize,
}

/// A Spotify user.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct User {
    pub(crate) id: String,
}

/// An item of a playlist.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PlaylistItem {
    /// Local file that is not available on Spotify.
    #[serde(default)]
    pub(crate) is_local: bool,

    /// The track or episode, `null` if unavailable.
    #[serde(default)]
    pub(crate) item: Option<PlayableItem>,

    /// Deprecated alias of `item` that is still returned.
    #[serde(default)]
    track: Option<PlayableItem>,
}

impl PlaylistItem {
    #[must_use]
    pub(crate) fn playable(&self) -> Option<&PlayableItem> {
        self.item.as_ref().or(self.track.as_ref())
    }

    #[must_use]
    pub(crate) fn into_playable(self) -> Option<PlayableItem> {
        self.item.or(self.track)
    }
}

/// A track that the user has liked.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SavedTrack {
    #[serde(default)]
    pub(crate) track: Option<Track>,
}

/// The contents of a playlist item.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum PlayableItem {
    Track(Track),
    Episode(Episode),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Track {
    pub(crate) uri: String,

    pub(crate) name: String,

    #[serde(default)]
    pub(crate) artists: Vec<Artist>,

    #[serde(default)]
    pub(crate) album: Option<Album>,

    #[serde(default)]
    pub(crate) duration_ms: Option<u64>,

    #[serde(default)]
    pub(crate) external_ids: Option<ExternalIds>,

    #[serde(default)]
    pub(crate) is_local: bool,

    /// Whether the track is playable in the user's market, if known.
    #[serde(default)]
    pub(crate) is_playable: Option<bool>,

    /// The original track in a playlist if Spotify has replaced it by
    /// this track that is playable in the user's market.
    #[serde(default)]
    pub(crate) linked_from: Option<LinkedTrack>,
}

impl Track {
    /// Identifies the track in a playlist.
    ///
    /// A relinked track is identified by the original track.
    #[must_use]
    pub(crate) fn original_uri(&self) -> &str {
        self.linked_from
            .as_ref()
            .map_or(&self.uri, |linked_from| &linked_from.uri)
    }

    #[must_use]
    pub(crate) fn isrc(&self) -> Option<&str> {
        self.external_ids.as_ref()?.isrc.as_deref()
    }

    /// Artist names joined by ", ".
    #[must_use]
    pub(crate) fn artist_names(&self) -> String {
        self.artists
            .iter()
            .map(|artist| artist.name.as_str())
            .join(", ")
    }

    #[must_use]
    pub(crate) fn album_name(&self) -> Option<&str> {
        self.album.as_ref().map(|album| album.name.as_str())
    }

    /// Duration in seconds.
    #[must_use]
    pub(crate) fn duration_secs(&self) -> Option<f64> {
        #[expect(clippy::cast_precision_loss, reason = "durations are small")]
        self.duration_ms.map(|ms| ms as f64 / 1000.0)
    }
}

/// The original track of a relinked track.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LinkedTrack {
    pub(crate) uri: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Episode {
    pub(crate) uri: String,
    pub(crate) name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Artist {
    pub(crate) name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Album {
    pub(crate) name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ExternalIds {
    #[serde(default)]
    pub(crate) isrc: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SearchResponse {
    pub(crate) tracks: Paging<Option<Track>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SnapshotResponse {
    pub(crate) snapshot_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_playlist() {
        for (items, item_count) in [
            (r#","items": {"total": 3}"#, Some(3)),
            (r#","tracks": {"total": 3}"#, Some(3)),
            (r#","items": {"total": 3}, "tracks": {"total": 3}"#, Some(3)),
            (r#","items": null"#, None),
            ("", None),
        ] {
            let json =
                format!(r#"{{"name": "N", "snapshot_id": "S", "owner": {{"id": "me"}}{items}}}"#);
            let playlist: Playlist = serde_json::from_str(&json).unwrap();
            assert_eq!(playlist.owner.id, "me");
            assert_eq!(playlist.item_count(), item_count, "{json}");
        }
    }

    #[test]
    fn deserialize_playlist_items() {
        let json = r#"{
            "items": [
                {
                    "is_local": false,
                    "item": {
                        "type": "track",
                        "id": "abc",
                        "uri": "spotify:track:abc",
                        "name": "Song",
                        "artists": [{"name": "A"}, {"name": "B"}],
                        "album": {"name": "Album"},
                        "duration_ms": 201000,
                        "external_ids": {"isrc": "USRC17607839"},
                        "linked_from": {"id": "def", "uri": "spotify:track:def"}
                    },
                    "track": {
                        "type": "track",
                        "uri": "spotify:track:abc",
                        "name": "Song"
                    }
                },
                {"is_local": false, "item": null},
                {"is_local": false, "item": {"type": "episode", "uri": "spotify:episode:x", "name": "E"}},
                {"is_local": true, "track": {"type": "track", "id": null, "uri": "spotify:local:a:b:c:1", "name": "Local", "is_local": true}},
                {"item": {"type": "video"}}
            ],
            "next": null
        }"#;
        let page: Paging<PlaylistItem> = serde_json::from_str(json).unwrap();
        assert_eq!(page.items.len(), 5);
        let Some(PlayableItem::Track(track)) = page.items[0].playable() else {
            panic!("track expected");
        };
        assert_eq!(track.artist_names(), "A, B");
        assert_eq!(track.isrc(), Some("USRC17607839"));
        assert_eq!(track.album_name(), Some("Album"));
        assert_eq!(
            track
                .linked_from
                .as_ref()
                .map(|linked_from| linked_from.uri.as_str()),
            Some("spotify:track:def")
        );
        assert!(page.items[1].playable().is_none());
        assert!(matches!(
            page.items[2].playable(),
            Some(PlayableItem::Episode(_))
        ));
        assert!(page.items[3].is_local);
        assert!(matches!(
            page.items[4].playable(),
            Some(PlayableItem::Unknown)
        ));
    }
}
