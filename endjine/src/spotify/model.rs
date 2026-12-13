// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Objects of the Spotify Web API.
//!
//! Only the fields that are needed for synchronization.

use serde::Deserialize;

/// A page of items.
#[derive(Debug, Clone, Deserialize)]
pub struct Paging<T> {
    pub items: Vec<T>,

    /// URL of the next page.
    #[serde(default)]
    pub next: Option<String>,
}

/// Metadata of a playlist.
#[derive(Debug, Clone, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub snapshot_id: String,
    pub owner: User,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: String,
}

/// An item of a playlist.
#[derive(Debug, Clone, Deserialize)]
pub struct PlaylistItem {
    /// Local file that is not available on Spotify.
    #[serde(default)]
    pub is_local: bool,

    /// The track or episode, `null` if unavailable.
    #[serde(default)]
    pub item: Option<PlayableItem>,

    /// Deprecated alias of `item` that is still returned.
    #[serde(default)]
    track: Option<PlayableItem>,
}

impl PlaylistItem {
    #[must_use]
    pub fn playable(&self) -> Option<&PlayableItem> {
        self.item.as_ref().or(self.track.as_ref())
    }
}

/// The contents of a playlist item.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PlayableItem {
    Track(Track),
    Episode(Episode),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Track {
    /// `null` for local files.
    #[serde(default)]
    pub id: Option<String>,

    pub uri: String,

    pub name: String,

    #[serde(default)]
    pub artists: Vec<Artist>,

    #[serde(default)]
    pub album: Option<Album>,

    #[serde(default)]
    pub duration_ms: Option<u64>,

    #[serde(default)]
    pub external_ids: Option<ExternalIds>,

    #[serde(default)]
    pub is_local: bool,
}

impl Track {
    #[must_use]
    pub fn isrc(&self) -> Option<&str> {
        self.external_ids.as_ref()?.isrc.as_deref()
    }

    /// Artist names joined by ", ".
    #[must_use]
    pub fn artist_names(&self) -> String {
        self.artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    #[must_use]
    pub fn album_name(&self) -> Option<&str> {
        self.album.as_ref().map(|album| album.name.as_str())
    }

    /// Duration in seconds.
    #[must_use]
    pub fn duration_secs(&self) -> Option<f64> {
        #[expect(clippy::cast_precision_loss, reason = "durations are small")]
        self.duration_ms.map(|ms| ms as f64 / 1000.0)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Episode {
    pub uri: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Artist {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Album {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExternalIds {
    #[serde(default)]
    pub isrc: Option<String>,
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
                        "external_ids": {"isrc": "USRC17607839"}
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
