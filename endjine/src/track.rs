// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{
    borrow::Cow,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context as _, bail, ensure};
use futures_util::stream::BoxStream;
use relative_path::{RelativePath, RelativePathBuf};
use sqlx::{FromRow, SqliteExecutor};

use crate::{AlbumArtId, DbUuid, FilePath, LibraryPath, UnixTimestamp};

crate::db_id!(TrackId);

#[derive(Debug, Clone, FromRow)]
#[sqlx(rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Reverse-engineered from database schema."
)]
pub struct Track {
    pub id: TrackId,
    pub play_order: Option<i64>,
    pub length: Option<u64>,
    pub bpm: Option<i64>,
    pub year: Option<i64>,
    pub path: Option<String>,
    pub filename: Option<String>,
    pub bitrate: Option<i64>,
    pub bpm_analyzed: Option<f64>,
    pub album_art_id: AlbumArtId,
    pub file_bytes: Option<u64>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub comment: Option<String>,
    pub label: Option<String>,
    pub composer: Option<String>,
    pub remixer: Option<String>,
    pub key: Option<u8>,
    pub rating: Option<i64>,
    pub album_art: Option<String>,
    pub time_last_played: Option<UnixTimestamp>,
    pub is_played: bool,
    pub file_type: Option<String>,
    pub is_analyzed: bool,
    pub date_created: UnixTimestamp,
    pub date_added: UnixTimestamp,
    pub is_available: bool,
    pub is_metadata_of_packed_track_changed: bool,
    // Typo in column name of database schema requires renaming.
    #[sqlx(rename = "isPerfomanceDataOfPackedTrackChanged")]
    pub is_performance_data_of_packed_track_changed: bool,
    pub played_indicator: Option<i64>,
    pub is_metadata_imported: bool,
    pub pdb_import_key: Option<i64>,
    pub streaming_source: Option<String>,
    pub uri: Option<String>,
    pub is_beat_grid_locked: bool,
    // The columns is nullable, but a database trigger ensures that could never become NULL.
    pub origin_database_uuid: DbUuid,
    // The columns is nullable, but a database trigger ensures that could never become NULL.
    pub origin_track_id: TrackId,
    pub streaming_flags: i64,
    pub explicit_lyrics: bool,
    pub last_edit_time: UnixTimestamp,
    pub album_art_source_hash: Option<String>, // CHAR(40)
}

impl Track {
    #[must_use]
    pub const fn to_ref(&self) -> TrackRef {
        let Self {
            id,
            origin_track_id,
            origin_database_uuid,
            ..
        } = self;
        TrackRef {
            id: *id,
            origin_track_id: *origin_track_id,
            origin_database_uuid: *origin_database_uuid,
        }
    }
}

/// References a track within the local and its origin database.
///
/// Subset of fields/columns from [`Track`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromRow)]
#[sqlx(rename_all = "camelCase")]
pub struct TrackRef {
    id: TrackId,
    origin_track_id: TrackId,
    origin_database_uuid: DbUuid,
}

impl TrackRef {
    pub fn to_origin(&self, local_db_uuid: DbUuid) -> anyhow::Result<OriginTrackRef> {
        let Self {
            id,
            origin_track_id,
            origin_database_uuid,
        } = self;
        if (local_db_uuid == *origin_database_uuid) && id != origin_track_id {
            bail!("mismatching track ids");
        }
        Ok(OriginTrackRef {
            id: *origin_track_id,
            db_uuid: *origin_database_uuid,
        })
    }
}

/// References a track within its origin database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OriginTrackRef {
    pub id: TrackId,
    pub db_uuid: DbUuid,
}

impl Track {
    /// Default non-null album art.
    ///
    /// Engine DJ writes this string into the `albumArt` column. But many
    /// tracks just contain NULL. This value doesn't seem to be needed and
    /// the column value could safely be set to NULL.
    pub const DEFAULT_ALBUM_ART: &str = "image://planck/0";

    /// Determines the file path given the library path.
    #[must_use]
    pub fn to_file_path(&self, library_path: &LibraryPath) -> Option<FilePath<'static>> {
        self.path
            .as_deref()
            .map(|path| library_path.resolve_track_path(path))
    }

    /// Fetches all [`Track`]s asynchronously.
    ///
    /// Unfiltered and in no particular order.
    pub fn fetch_all<'a>(
        executor: impl SqliteExecutor<'a> + 'a,
    ) -> BoxStream<'a, sqlx::Result<Self>> {
        sqlx::query_as(r#"SELECT * FROM "Track" ORDER BY "id""#).fetch(executor)
    }

    /// Loads a single [`Track`] by ID.
    ///
    /// Returns `Ok(None)` if the requested [`Track`] has not been found.
    pub async fn try_load(
        executor: impl SqliteExecutor<'_>,
        id: TrackId,
    ) -> sqlx::Result<Option<Self>> {
        sqlx::query_as(r#"SELECT * FROM "Track" WHERE "id"=?1"#)
            .bind(id)
            .fetch_optional(executor)
            .await
    }

    /// Reset unused default album art for tracks with album art.
    pub async fn reset_unused_default_album_art(
        executor: impl SqliteExecutor<'_>,
    ) -> sqlx::Result<u64> {
        let result = sqlx::query(r#"UPDATE "Track" SET "albumArt"=NULL WHERE "albumArt"=?1 AND "albumArtId" IS NOT NULL"#)
            .bind(Self::DEFAULT_ALBUM_ART)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }

    /// Finds the [`TrackRef`] for the given path.
    ///
    /// The path must be relative and match the path in the database.
    pub async fn find_ref_by_path(
        executor: impl SqliteExecutor<'_>,
        path: &RelativePath,
    ) -> sqlx::Result<Option<TrackRef>> {
        debug_assert!(path.starts_with(RELATIVE_TRACK_PATH_PREFIX));
        sqlx::query_as(
            r#"SELECT "id","originDatabaseUuid","originTrackId" FROM "Track" WHERE "path"=?1"#,
        )
        .bind(path.to_string())
        .fetch_optional(executor)
        .await
    }
}

/// Parent directory of "Engine Library".
pub(crate) const RELATIVE_TRACK_PATH_PREFIX: &str = "..";

/// Default directory of the music files, relative to "Engine Library".
pub const RELATIVE_MUSIC_DIR_PATH: &str = "../Music";

/// Resolves track paths from the database into file paths.
#[derive(Debug, Clone)]
pub struct TrackFileResolver {
    library_path: LibraryPath,
    music_dir: Option<PathBuf>,
    music_dir_prefix: RelativePathBuf,
}

impl TrackFileResolver {
    /// Resolves track paths relative to the library directory.
    #[must_use]
    pub fn new(library_path: LibraryPath) -> Self {
        Self {
            library_path,
            music_dir: None,
            music_dir_prefix: RelativePathBuf::from(RELATIVE_MUSIC_DIR_PATH),
        }
    }

    /// Overrides the music directory.
    ///
    /// Replaces the [music directory prefix](Self::music_dir_prefix) of
    /// track paths when resolving them. Tracks outside of this prefix could
    /// no longer be resolved.
    #[must_use]
    pub fn with_music_dir(self, music_dir: PathBuf) -> Self {
        Self {
            music_dir: Some(music_dir),
            ..self
        }
    }

    /// Overrides the prefix of track paths that is replaced by the music directory.
    ///
    /// The prefix is relative to the library directory like the track paths
    /// in the database, e.g. `../Music/Tracks`. Only used if the music directory
    /// has been overridden.
    ///
    /// Default: [`RELATIVE_MUSIC_DIR_PATH`]
    pub fn with_music_dir_prefix(self, music_dir_prefix: &str) -> anyhow::Result<Self> {
        let music_dir_prefix = RelativePath::new(music_dir_prefix).normalize();
        ensure!(
            !music_dir_prefix.as_str().is_empty(),
            "empty music directory prefix"
        );
        Ok(Self {
            music_dir_prefix,
            ..self
        })
    }

    #[must_use]
    pub const fn library_path(&self) -> &LibraryPath {
        &self.library_path
    }

    #[must_use]
    pub fn music_dir(&self) -> Option<&Path> {
        self.music_dir.as_deref()
    }

    #[must_use]
    pub fn music_dir_prefix(&self) -> &RelativePath {
        &self.music_dir_prefix
    }

    /// The root directory of resolved track files.
    ///
    /// The overridden music directory or otherwise the parent directory
    /// of the library directory.
    #[must_use]
    pub fn root_dir(&self) -> PathBuf {
        if let Some(music_dir) = &self.music_dir {
            return music_dir.clone();
        }
        self.library_path
            .resolve_track_path(RELATIVE_TRACK_PATH_PREFIX)
            .to_path()
    }

    /// Resolves the file path of a track path from the database.
    pub fn resolve(&self, track_path: &str) -> anyhow::Result<PathBuf> {
        let Some(music_dir) = &self.music_dir else {
            return Ok(self.library_path.resolve_track_path(track_path).to_path());
        };
        let music_dir_prefix = &self.music_dir_prefix;
        let track_path = RelativePath::new(track_path).normalize();
        let path_in_music_dir = track_path
            .strip_prefix(music_dir_prefix)
            .ok()
            .filter(|path| is_inside_dir(path))
            .with_context(|| {
                format!("track path \"{track_path}\" is outside of \"{music_dir_prefix}\"")
            })?;
        Ok(path_in_music_dir.to_path(music_dir))
    }

    /// Determines the track path in the database of a file path.
    ///
    /// Inverse of [`TrackFileResolver::resolve()`]. The file path must be
    /// absolute. Files outside of the overridden music directory fail,
    /// otherwise files outside of the parent directory of the library.
    pub fn track_path(&self, file_path: &Path) -> anyhow::Result<RelativePathBuf> {
        ensure!(
            file_path.is_absolute(),
            "file path \"{}\" is not absolute",
            file_path.display()
        );
        let Some(music_dir) = &self.music_dir else {
            return import_track_file_path(&self.library_path, FilePath::import_path(file_path)?)
                .map(Cow::into_owned);
        };
        // Both paths might contain "..". Non-UTF-8 names are only
        // supported within the music directory itself.
        let path_in_music_dir = normalize_path(file_path)
            .strip_prefix(normalize_path(music_dir))
            .ok()
            // Converts platform-specific separators, unlike `RelativePath::from_path()`.
            .and_then(|path| RelativePathBuf::from_path(path).ok())
            .filter(|path| is_inside_dir(path))
            .with_context(|| {
                format!(
                    "file path \"{}\" is outside of the music directory \"{}\"",
                    file_path.display(),
                    music_dir.display()
                )
            })?;
        Ok(self.music_dir_prefix.join_normalized(path_in_music_dir))
    }
}

/// Resolves all `.` and `..` components without accessing the file system.
fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => (),
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component);
            }
        }
    }
    normalized
}

/// Checks that a normalized path neither is empty nor escapes from
/// the directory that it is relative to.
fn is_inside_dir(path: &RelativePath) -> bool {
    path.components()
        .next()
        .is_some_and(|first| first != relative_path::Component::ParentDir)
}

/// Determines the track path in the database of a file path.
///
/// Absolute file paths must be located in the parent directory of the
/// library, i.e. also on the same drive or network share on Windows.
pub fn import_track_file_path<'p>(
    library_path: &LibraryPath,
    mut file_path: FilePath<'p>,
) -> anyhow::Result<Cow<'p, RelativePath>> {
    if file_path.is_relative() {
        // Windows: Neither absolute nor relative to the library, e.g. "C:a.mp3".
        ensure!(
            file_path.base().as_os_str().is_empty(),
            "ambiguous relative path \"{file_path}\""
        );
        if file_path.relative().starts_with(RELATIVE_TRACK_PATH_PREFIX) {
            // Leave relative with matching prefix as is.
            return Ok(file_path.into_relative());
        }
    } else {
        ensure!(
            file_path.base() == library_path.base(),
            "mismatching root directory \"{file_base}\", expected \"{library_base}\"",
            file_base = file_path.base().display(),
            library_base = library_path.base().display()
        );
        let Some(base_path) = library_path.relative().parent() else {
            bail!("invalid library path");
        };
        if !file_path.strip_relative_prefix(base_path) {
            bail!("mismatching base path \"{base_path}\"");
        }
    }
    file_path.prepend_relative_prefix(RelativePath::new(RELATIVE_TRACK_PATH_PREFIX));
    Ok(file_path.into_relative())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use relative_path::RelativePath;

    use crate::{
        FilePath,
        tests::{library_path, root_path},
    };

    use super::{RELATIVE_TRACK_PATH_PREFIX, TrackFileResolver};

    #[test]
    fn resolve_track_file_path() {
        let root_path = root_path();

        let resolver = TrackFileResolver::new(library_path(&root_path.join("DJ")));
        assert_eq!(
            resolver.resolve("../Music/a/b.mp3").unwrap(),
            root_path.join("DJ").join("Music").join("a").join("b.mp3")
        );
        assert_eq!(
            resolver.resolve("../Other/b.mp3").unwrap(),
            root_path.join("DJ").join("Other").join("b.mp3")
        );

        let music_dir = root_path.join("mnt").join("Music");
        let resolver = resolver.with_music_dir(music_dir.clone());
        assert_eq!(
            resolver.resolve("../Music/a/b.mp3").unwrap(),
            music_dir.join("a").join("b.mp3")
        );
        assert_eq!(
            resolver.resolve("../Music/a/../b.mp3").unwrap(),
            music_dir.join("b.mp3")
        );
        for outside in [
            "../Other/b.mp3",
            "../Musicx/b.mp3",
            "../Music",
            "../Music/../Other/b.mp3",
            "../../Music/b.mp3",
            "Music/b.mp3",
        ] {
            assert!(resolver.resolve(outside).is_err(), "{outside}");
        }

        // Custom prefix, normalized.
        let resolver = resolver.with_music_dir_prefix("../Music/./a/").unwrap();
        assert_eq!(
            resolver.resolve("../Music/a/b.mp3").unwrap(),
            music_dir.join("b.mp3")
        );
        assert!(resolver.resolve("../Music/c/b.mp3").is_err());

        // Parent directory of "Engine Library" as prefix.
        let resolver = resolver.with_music_dir_prefix("..").unwrap();
        assert_eq!(
            resolver.resolve("../Music/a/b.mp3").unwrap(),
            music_dir.join("Music").join("a").join("b.mp3")
        );
        // Must not escape from the music directory.
        assert!(resolver.resolve("../../b.mp3").is_err());

        for invalid in ["", ".", "a/.."] {
            assert!(
                TrackFileResolver::new(library_path(&root_path.join("DJ")))
                    .with_music_dir_prefix(invalid)
                    .is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn track_path_of_file_path() {
        let root_path = root_path();

        let resolver = TrackFileResolver::new(library_path(&root_path.join("DJ")));
        let file_path = root_path.join("DJ").join("Music").join("a").join("b.mp3");
        assert_eq!(resolver.track_path(&file_path).unwrap(), "../Music/a/b.mp3");
        assert_eq!(
            resolver
                .resolve(resolver.track_path(&file_path).unwrap().as_str())
                .unwrap(),
            file_path
        );
        assert!(resolver.track_path(&root_path.join("b.mp3")).is_err());
        assert!(resolver.track_path(Path::new("b.mp3")).is_err());

        let music_dir = root_path.join("Other");
        let resolver = TrackFileResolver::new(library_path(&root_path.join("DJ")))
            .with_music_dir(music_dir.clone())
            .with_music_dir_prefix("../Music/Tracks")
            .unwrap();
        let file_path = music_dir.join("a").join("b.mp3");
        assert_eq!(
            resolver.track_path(&file_path).unwrap(),
            "../Music/Tracks/a/b.mp3"
        );
        assert_eq!(
            resolver
                .resolve(resolver.track_path(&file_path).unwrap().as_str())
                .unwrap(),
            file_path
        );
        assert!(resolver.track_path(&music_dir).is_err());

        // Not normalized.
        let resolver = resolver.with_music_dir(root_path.join("DJ").join("..").join("Other"));
        assert_eq!(
            resolver.track_path(&file_path).unwrap(),
            "../Music/Tracks/a/b.mp3"
        );
        assert!(
            resolver
                .track_path(&root_path.join("DJ").join("Music").join("b.mp3"))
                .is_err()
        );
    }

    #[test]
    fn import_track_file_path() {
        let root_path = root_path();
        assert!(root_path.is_absolute());

        let base_path = RelativePath::new("foo/bar").to_relative_path_buf();
        let abs_base_path = base_path.to_path(root_path);

        let library_path = library_path(&abs_base_path);

        // Valid paths.
        assert_eq!(
            super::import_track_file_path(
                &library_path,
                FilePath::import_path(RELATIVE_TRACK_PATH_PREFIX).unwrap()
            )
            .unwrap(),
            RelativePath::new(RELATIVE_TRACK_PATH_PREFIX)
        );
        assert_eq!(
            super::import_track_file_path(
                &library_path,
                FilePath::import_path(&abs_base_path).unwrap()
            )
            .unwrap(),
            RelativePath::new(RELATIVE_TRACK_PATH_PREFIX)
        );
        assert_eq!(
            super::import_track_file_path(
                &library_path,
                FilePath::import_path(&abs_base_path.join("lorem")).unwrap()
            )
            .unwrap(),
            RelativePath::new(RELATIVE_TRACK_PATH_PREFIX).join("lorem")
        );
        assert_eq!(
            super::import_track_file_path(
                &library_path,
                FilePath::import_path(&abs_base_path.join("lorem").join("ipsum")).unwrap()
            )
            .unwrap(),
            RelativePath::new(RELATIVE_TRACK_PATH_PREFIX)
                .join("lorem")
                .join("ipsum")
        );
        assert_eq!(
            super::import_track_file_path(
                &library_path,
                FilePath::import_path(&abs_base_path.join(RELATIVE_TRACK_PATH_PREFIX).join("bar"))
                    .unwrap()
            )
            .unwrap(),
            RelativePath::new(RELATIVE_TRACK_PATH_PREFIX)
        );

        // Invalid paths.
        assert!(
            super::import_track_file_path(
                &library_path,
                FilePath::import_path(&RelativePath::new("foo").to_path(root_path)).unwrap()
            )
            .is_err()
        );
        assert!(
            super::import_track_file_path(
                &library_path,
                FilePath::import_path(&RelativePath::new("bar").to_path(root_path)).unwrap()
            )
            .is_err()
        );
        assert!(
            super::import_track_file_path(
                &library_path,
                FilePath::import_path(&RelativePath::new("bar/foo").to_path(root_path)).unwrap()
            )
            .is_err()
        );
    }

    #[cfg(windows)]
    #[test]
    fn import_track_file_path_rejects_other_drives() {
        let library_path = library_path(Path::new("D:\\"));
        let import = |path: &str| {
            super::import_track_file_path(&library_path, FilePath::import_path(path).unwrap())
                .map(|path| path.to_string())
        };
        assert_eq!(import("D:\\Music\\a.mp3").unwrap(), "../Music/a.mp3");
        assert_eq!(import("d:\\Music\\a.mp3").unwrap(), "../Music/a.mp3");
        for path in [
            "C:\\Music\\a.mp3",
            "\\\\server\\share\\Music\\a.mp3",
            "C:Music\\a.mp3",
            "\\Music\\a.mp3",
        ] {
            assert!(import(path).is_err(), "{path}");
        }
    }
}
