// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Tracks of the local Engine DJ library for synchronization.

use std::{
    collections::HashMap,
    path::{self, Path},
};

use futures_util::{TryStreamExt as _, future};
use relative_path::RelativePath;
use sqlx::{FromRow, SqliteConnection, SqliteExecutor, SqlitePool};

use anyhow::{Context as _, bail};

use crate::{
    DbUuid, OriginTrackRef, PlaylistEntity, PlaylistId, Track, TrackFileResolver, TrackId,
    track::RELATIVE_TRACK_PATH_PREFIX,
};

use crate::track_matching::{TrackMetadata, full_title, track_metadata};

use super::{LocalLibrary, MappingStore, report::ReportTrack};

/// A track of the local library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalTrack {
    /// Stable key that identifies the track, see [`LocalTrack::key()`].
    pub key: String,

    /// Reference for playlist entries.
    pub track_ref: OriginTrackRef,

    /// Path relative to the library directory.
    pub path: Option<String>,

    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub remixer: Option<String>,

    /// Duration in seconds.
    pub length: Option<u64>,
}

/// Prefix of keys of tracks without a path that are identified by their URI.
const URI_KEY_PREFIX: &str = "uri:";

/// Prefix of keys of tracks without a path and URI.
const TRACK_KEY_PREFIX: &str = "track:";

impl LocalTrack {
    /// Checks if a key is the path of a track, see [`LocalTrack::key()`].
    #[must_use]
    pub(crate) fn is_path_key(key: &str) -> bool {
        !key.starts_with(URI_KEY_PREFIX) && !key.starts_with(TRACK_KEY_PREFIX)
    }

    /// Duration in seconds.
    #[must_use]
    pub(crate) fn duration_secs(&self) -> Option<f64> {
        #[expect(clippy::cast_precision_loss, reason = "durations are small")]
        self.length.map(|length| length as f64)
    }

    /// Determines the stable key of a track.
    ///
    /// The path of the file, which unlike the database id survives
    /// a re-import, then the URI of streaming tracks, and finally the
    /// reference in the origin database.
    #[must_use]
    pub(crate) fn key(path: Option<&str>, uri: Option<&str>, track_ref: &OriginTrackRef) -> String {
        if let Some(path) = path.filter(|path| !path.is_empty()) {
            return path.to_owned();
        }
        if let Some(uri) = uri.filter(|uri| !uri.is_empty()) {
            return format!("{URI_KEY_PREFIX}{uri}");
        }
        Self::ref_key(track_ref)
    }

    /// The key of a track without a path and URI.
    #[must_use]
    pub(crate) fn ref_key(track_ref: &OriginTrackRef) -> String {
        let OriginTrackRef { id, db_uuid } = track_ref;
        format!("{TRACK_KEY_PREFIX}{db_uuid}:{id}")
    }

    fn file_path(&self) -> Option<&Path> {
        self.path.as_deref().map(Path::new)
    }

    /// Metadata for matching.
    ///
    /// The remixer is appended to the title if it is not mentioned yet,
    /// because remote services usually include it in the title.
    #[must_use]
    pub(crate) fn metadata(&self, isrc: Option<&str>) -> TrackMetadata {
        track_metadata(
            self.title.as_deref(),
            self.file_path(),
            self.artist.as_deref(),
            self.remixer.as_deref(),
            self.duration_secs(),
        )
        .with_isrc(isrc)
    }

    /// The title including the remixer, if not already mentioned.
    #[must_use]
    pub(crate) fn full_title(&self) -> String {
        full_title(
            self.title.as_deref(),
            self.file_path(),
            self.remixer.as_deref(),
        )
    }

    /// Summary for reports.
    #[must_use]
    pub(crate) fn report_track(&self, position: Option<usize>, isrc: Option<&str>) -> ReportTrack {
        ReportTrack {
            key: self.key.clone(),
            artist: self.artist.clone(),
            title: self.title.clone(),
            album: self.album.clone(),
            duration_secs: self.duration_secs(),
            isrc: isrc.map(ToOwned::to_owned),
            position,
        }
    }
}

#[derive(Debug, FromRow)]
#[sqlx(rename_all = "camelCase")]
struct TrackRow {
    origin_database_uuid: DbUuid,
    origin_track_id: TrackId,
    path: Option<String>,
    uri: Option<String>,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    remixer: Option<String>,
    /// Might be invalid, i.e. not positive.
    length: Option<i64>,
}

impl From<TrackRow> for LocalTrack {
    fn from(from: TrackRow) -> Self {
        let TrackRow {
            origin_database_uuid,
            origin_track_id,
            path,
            uri,
            title,
            artist,
            album,
            remixer,
            length,
        } = from;
        let track_ref = OriginTrackRef {
            id: origin_track_id,
            db_uuid: origin_database_uuid,
        };
        Self {
            key: Self::key(path.as_deref(), uri.as_deref(), &track_ref),
            track_ref,
            path,
            title,
            artist,
            album,
            remixer,
            length: length
                .and_then(|length| u64::try_from(length).ok())
                .filter(|length| *length > 0),
        }
    }
}

macro_rules! select_tracks {
    ($condition:literal) => {
        concat!(
            r#"SELECT "originDatabaseUuid","originTrackId","path","uri","title","artist","album","remixer","length" FROM "Track" "#,
            $condition
        )
    };
}

/// Loads all tracks of the library.
pub(crate) async fn load_local_tracks<'a>(
    executor: impl SqliteExecutor<'a> + 'a,
) -> sqlx::Result<Vec<LocalTrack>> {
    sqlx::query_as::<_, TrackRow>(select_tracks!(r#"ORDER BY "id""#))
        .fetch(executor)
        .map_ok(Into::into)
        .try_collect()
        .await
}

/// Determines the key of a local track for manual mappings.
///
/// Accepts the path of an audio file, the path of a track in the database,
/// or the key of a track without a path. A relative path refers to the
/// current directory. Only if no such track is found it is considered as
/// a path in the database. Fails if the track is not found.
pub async fn local_track_key(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    track: &str,
) -> anyhow::Result<String> {
    if !LocalTrack::is_path_key(track) {
        return Ok(track.to_owned());
    }
    let context = || format!("import track file path \"{track}\"");
    let file_path = path::absolute(track).with_context(context)?;
    let imported = resolver.track_path(&file_path);
    if let Ok(path) = &imported
        && Track::find_ref_by_path(pool, path).await?.is_some()
    {
        return Ok(path.to_string());
    }
    let db_path = RelativePath::new(track).normalize();
    if db_path.starts_with(RELATIVE_TRACK_PATH_PREFIX)
        && Track::find_ref_by_path(pool, &db_path).await?.is_some()
    {
        return Ok(db_path.into_string());
    }
    let path = imported.with_context(context)?;
    bail!("track \"{path}\" not found in the library");
}

/// Edits the mappings after updating those of local tracks whose path has changed.
///
/// Also stores the references that are needed for finding the tracks
/// after their path has changed, including those of new mappings.
pub async fn edit_mappings(
    pool: &SqlitePool,
    mappings: &mut MappingStore,
    edit: impl FnOnce(&mut MappingStore) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let library = LocalLibrary::new(load_local_tracks(pool).await?);
    mappings.update_local_tracks(&library);
    edit(mappings)?;
    mappings.update_local_tracks(&library);
    Ok(())
}

/// An entry of a local playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalPlaylistItem {
    /// An entry with its track.
    Track(LocalTrack),

    /// An entry that references a missing track.
    Missing(OriginTrackRef),
}

impl LocalPlaylistItem {
    #[must_use]
    pub(crate) const fn track_ref(&self) -> OriginTrackRef {
        match self {
            Self::Track(track) => track.track_ref,
            Self::Missing(track_ref) => *track_ref,
        }
    }

    /// Stable key, see [`LocalTrack::key()`].
    #[must_use]
    pub(crate) fn key(&self) -> String {
        match self {
            Self::Track(track) => track.key.clone(),
            Self::Missing(track_ref) => LocalTrack::key(None, None, track_ref),
        }
    }
}

/// Loads the entries of a playlist in order.
pub(crate) async fn load_local_playlist(
    connection: &mut SqliteConnection,
    playlist_id: PlaylistId,
) -> sqlx::Result<Vec<LocalPlaylistItem>> {
    let entries = PlaylistEntity::load_list(&mut *connection, playlist_id).await?;
    // Track rows of multiple origin databases might share the same
    // reference. Keep the first one, like a single lookup would.
    let mut tracks = HashMap::<OriginTrackRef, LocalTrack>::with_capacity(entries.len());
    sqlx::query_as::<_, TrackRow>(select_tracks!(
        r#"JOIN "PlaylistEntity" ON "Track"."originDatabaseUuid"="PlaylistEntity"."databaseUuid" AND "Track"."originTrackId"="PlaylistEntity"."trackId" WHERE "PlaylistEntity"."listId"=?1 ORDER BY "Track"."id""#
    ))
    .bind(playlist_id)
    .fetch(&mut *connection)
    .try_for_each(|row| {
        let track = LocalTrack::from(row);
        tracks.entry(track.track_ref).or_insert(track);
        future::ready(Ok(()))
    })
    .await?;
    let items = entries
        .into_iter()
        .map(|entry| {
            let track_ref = entry.track_ref();
            tracks.get(&track_ref).cloned().map_or(
                LocalPlaylistItem::Missing(track_ref),
                LocalPlaylistItem::Track,
            )
        })
        .collect();
    Ok(items)
}

/// Loads the keys of the entries of a playlist in order.
pub(crate) async fn load_local_playlist_keys(
    connection: &mut SqliteConnection,
    playlist_id: PlaylistId,
) -> sqlx::Result<Vec<String>> {
    let keys = load_local_playlist(connection, playlist_id)
        .await?
        .into_iter()
        .map(|item| item.key())
        .collect();
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use crate::{
        test_db::{empty_database, execute, insert_track},
        test_path::library_path,
    };

    use super::*;

    #[tokio::test]
    async fn load_tracks_with_invalid_length() {
        let pool = empty_database().await;
        for id in 1..=4 {
            insert_track(&pool, id, &format!("../{id}.mp3")).await;
        }
        execute(
            &pool,
            r#"UPDATE "Track" SET "length"=CASE "id" WHEN 1 THEN 200 WHEN 2 THEN -1 WHEN 3 THEN 0 END"#,
        )
        .await;
        let tracks = load_local_tracks(&pool).await.unwrap();
        assert_eq!(
            tracks.iter().map(|track| track.length).collect::<Vec<_>>(),
            [Some(200), None, None, None]
        );
    }

    #[tokio::test]
    async fn local_track_key_of_paths() {
        // The library is located next to the current directory.
        let current_dir = std::env::current_dir().unwrap();
        let dir_name = current_dir.file_name().unwrap().to_str().unwrap();
        let resolver = TrackFileResolver::new(library_path(current_dir.parent().unwrap()));
        let file_key = format!("../{dir_name}/a.mp3");
        let pool = empty_database().await;
        insert_track(&pool, 1, &file_key).await;
        insert_track(&pool, 2, "../a.mp3").await;
        insert_track(&pool, 3, "../../b.mp3").await;

        let key = async |track: &str| local_track_key(&pool, &resolver, track).await;
        for file in [
            "a.mp3",
            "./a.mp3",
            current_dir.join("a.mp3").to_str().unwrap(),
        ] {
            assert_eq!(key(file).await.unwrap(), file_key, "{file}");
        }
        // Both a file path and a path in the database.
        assert_eq!(key("../a.mp3").await.unwrap(), "../a.mp3");
        // Only a path in the database.
        assert_eq!(key(&file_key).await.unwrap(), file_key);
        assert_eq!(key("../../b.mp3").await.unwrap(), "../../b.mp3");
        assert_eq!(key("uri:x").await.unwrap(), "uri:x");
        assert!(key("b.mp3").await.is_err());
        assert!(key("../b.mp3").await.is_err());

        // Overridden music directory.
        let music_dir = current_dir.join("mnt");
        insert_track(&pool, 4, "../Music/c.mp3").await;
        let resolver = resolver.clone().with_music_dir(music_dir.clone());
        for track in [music_dir.join("c.mp3").to_str().unwrap(), "../Music/c.mp3"] {
            assert_eq!(
                local_track_key(&pool, &resolver, track).await.unwrap(),
                "../Music/c.mp3"
            );
        }
    }
}
