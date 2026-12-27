// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

#![expect(rustdoc::invalid_rust_codeblocks)] // Do not interpret code blocks, e.g. license comments.
#![doc = include_str!("../README.md")]

mod album_art;

use std::{
    borrow::Cow,
    fmt,
    ops::Deref,
    path::{Component, Path, PathBuf},
};

use anyhow::bail;
use relative_path::{RelativePath, RelativePathBuf};

pub use self::album_art::{AlbumArt, AlbumArtId};

#[cfg(feature = "file-tags")]
mod audio_file_comment;
#[cfg(feature = "file-tags")]
pub use self::audio_file_comment::{
    FileWriteMode, read_audio_file_comment, update_audio_file_comment,
};

#[cfg(feature = "file-tags")]
mod audio_file_isrc;
#[cfg(feature = "file-tags")]
pub use self::audio_file_isrc::read_audio_file_isrc;

mod changelog;
pub use self::changelog::{ChangeLog, ChangeLogId};

mod database;
pub use self::database::{backup_database, new_backup_file_path, open_database, optimize_database};

mod db_id;
pub(crate) use self::db_id::db_id;

mod db_uuid;
pub use self::db_uuid::DbUuid;
pub(crate) use self::db_uuid::db_uuid;

mod historylist;
pub use self::historylist::{Historylist, HistorylistEntity, HistorylistEntityId, HistorylistId};

mod information;

#[cfg(feature = "playlist-sync")]
mod json_file;
pub use self::information::{
    Information, InformationId, SCHEMA_VERSION_MAJOR, SCHEMA_VERSION_MINOR, SCHEMA_VERSION_PATCH,
};

mod pack;
pub use self::pack::{Pack, PackId, PackUuid};

mod performance;
pub use self::performance::{
    Color, CuesAndLoops, CuesAndLoopsColumns, GIGTAG_FACET, GigTag, Loop, MainCue, PerformanceData,
    QuickCue, SLOT_COUNT, UNSET_SAMPLE_OFFSET, decode_track_data_sample_rate, is_gigtag,
};

mod playlist;
pub use self::playlist::{
    PLAYLIST_PATH_SEGMENT_SEPARATOR, Playlist, PlaylistAllChildren, PlaylistAllChildrenId,
    PlaylistAllParent, PlaylistAllParentId, PlaylistEntity, PlaylistEntityId, PlaylistId,
    PlaylistPath, PlaylistPathId, concat_playlist_path_segments_to_string,
    is_valid_playlist_path_segment, resolve_playlist_track_refs_from_file_paths,
};

#[cfg(feature = "playlist-sync")]
#[cfg_attr(
    not(feature = "spotify"),
    allow(
        dead_code,
        unused_imports,
        reason = "only partially used without synchronizing with Spotify"
    )
)]
pub mod playlist_sync;

mod preparelist;
pub use self::preparelist::{PreparelistEntity, PreparelistEntityId};

mod smartlist;
pub use self::smartlist::{
    Smartlist, SmartlistRules, SmartlistRulesItem, SmartlistRulesMatch, SmartlistUuid,
};

#[cfg(feature = "spotify")]
pub mod spotify;

#[cfg(feature = "file-tags")]
mod temp_file;
#[cfg(feature = "file-tags")]
pub use self::temp_file::TEMP_FILE_SUFFIX;

#[cfg(all(test, any(feature = "batch", feature = "playlist-sync")))]
mod test_rng;

#[cfg(test)]
#[cfg_attr(
    not(feature = "batch"),
    allow(dead_code, reason = "only partially used without all features")
)]
mod test_db;

#[cfg(test)]
mod test_dir;

mod track;
pub use self::track::{
    OriginTrackRef, RELATIVE_MUSIC_DIR_PATH, Track, TrackFileResolver, TrackId, TrackRef,
    import_track_file_path,
};

#[cfg(any(feature = "batch", feature = "playlist-sync"))]
#[cfg_attr(
    not(all(feature = "batch", feature = "playlist-sync")),
    allow(
        dead_code,
        unused_imports,
        reason = "partially used by relocating tracks or synchronizing playlists"
    )
)]
mod track_matching;
#[cfg(any(feature = "batch", feature = "playlist-sync"))]
pub use self::track_matching::MatchThresholds;

mod unix_timestamp;
pub use self::unix_timestamp::UnixTimestamp;

#[cfg(feature = "batch")]
pub mod batch;

/// A path that cannot be imported, because it is not valid UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonUtf8PathError {
    pub path: PathBuf,
}

impl fmt::Display for NonUtf8PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { path } = self;
        write!(f, "path \"{}\" is not valid UTF-8", path.display())
    }
}

impl std::error::Error for NonUtf8PathError {}

/// Portable file path.
///
/// Decomposed into minimal base path and (normalized) relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePath<'a> {
    base: Cow<'a, Path>,
    relative: Cow<'a, RelativePath>,
}

impl<'a> FilePath<'a> {
    /// Base path.
    ///
    /// Empty for relative file paths.
    #[must_use]
    pub const fn base(&self) -> &Cow<'_, Path> {
        &self.base
    }

    /// Relative path part.
    ///
    /// Already normalized.
    #[must_use]
    pub const fn relative(&self) -> &Cow<'_, RelativePath> {
        &self.relative
    }

    /// Relative path part.
    ///
    /// Already normalized.
    #[must_use]
    pub fn into_relative(self) -> Cow<'a, RelativePath> {
        let Self { base: _, relative } = self;
        relative
    }

    #[must_use]
    pub(crate) fn to_parent_path(&'a self) -> Option<Self> {
        let Self { base, relative } = self;
        let relative = relative.parent()?;
        Some(Self {
            base: base.clone(),
            relative: relative.into(),
        })
    }
}

impl FilePath<'_> {
    #[must_use]
    pub fn is_relative(&self) -> bool {
        let Self { base, relative: _ } = self;
        base.is_relative()
    }

    /// Imports a file system path.
    ///
    /// Fails if a directory or file name is not valid UTF-8.
    pub fn import_path<P>(path: &P) -> Result<FilePath<'static>, NonUtf8PathError>
    where
        P: ?Sized + AsRef<Path>,
    {
        // Monomorphization: Use a single, shared implementation for all generic arg types.
        Self::import_path_impl(path.as_ref())
    }

    fn import_path_impl(path: &Path) -> Result<FilePath<'static>, NonUtf8PathError> {
        if path.is_relative()
            && let Ok(relative) = RelativePath::from_path(path)
        {
            let base = Path::new("").into();
            let relative = relative.normalize().into();
            let file_path = FilePath { base, relative };
            debug_assert!(file_path.is_relative());
            return Ok(file_path);
        }
        let mut base_prefix = None;
        let mut base_root_dir = None;
        let relative = path
            .components()
            .filter_map(|component| match component {
                base_component @ Component::Prefix(_) => {
                    debug_assert!(base_root_dir.is_none());
                    base_prefix = Some(base_component);
                    None
                }
                base_component @ Component::RootDir => {
                    base_root_dir = Some(base_component);
                    None
                }
                Component::CurDir => None,
                Component::ParentDir => Some(Ok(relative_path::Component::ParentDir)),
                Component::Normal(normal) => Some(
                    normal
                        .to_str()
                        .map(relative_path::Component::Normal)
                        .ok_or_else(|| NonUtf8PathError {
                            path: path.to_path_buf(),
                        }),
                ),
            })
            .collect::<Result<RelativePathBuf, _>>()?
            // TODO: How to avoid duplicate allocation by collect + normalize?
            .normalize()
            .into();
        let base = base_prefix
            .into_iter()
            .chain(base_root_dir)
            .collect::<PathBuf>()
            .into();
        Ok(FilePath { base, relative })
    }

    #[must_use]
    pub(crate) fn into_owned(self) -> FilePath<'static> {
        let Self { base, relative } = self;
        let base = base.into_owned();
        let relative = relative.into_owned();
        FilePath {
            base: Cow::Owned(base),
            relative: Cow::Owned(relative),
        }
    }

    /// Appends a relative path in-place.
    pub(crate) fn append_relative_suffix<P>(&mut self, suffix: &P)
    where
        P: ?Sized + AsRef<RelativePath>,
    {
        let Self { base: _, relative } = self;
        *relative = Cow::Owned(relative.join_normalized(suffix));
    }

    /// Prepends a relative path in-place.
    pub(crate) fn prepend_relative_prefix<P>(&mut self, prefix: &P)
    where
        P: AsRef<RelativePath> + ?Sized,
    {
        let Self { base: _, relative } = self;
        *relative = Cow::Owned(prefix.as_ref().join_normalized(&relative));
    }

    /// Strips a relative path prefix in-place.
    ///
    /// Returns `true` if modified and `false` on mismatch.
    #[must_use]
    pub(crate) fn strip_relative_prefix<P>(&mut self, prefix: &P) -> bool
    where
        P: AsRef<RelativePath> + ?Sized,
    {
        let Self { base: _, relative } = self;
        let Ok(stripped) = relative.strip_prefix(prefix) else {
            // Prefix mismatch.
            return false;
        };
        debug_assert!(stripped.as_str().len() <= relative.as_str().len());
        if stripped != relative {
            // We have to re-allocate and cannot reuse the suffix part.
            *relative = Cow::Owned(stripped.to_relative_path_buf());
        }
        true
    }

    /// Reconstructs the file system path.
    #[must_use]
    pub fn to_path(&self) -> PathBuf {
        let Self { base, relative } = self;
        relative.to_path(base)
    }
}

impl fmt::Display for FilePath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.to_path().display().fmt(f)
    }
}

pub(crate) const LIBRARY_DIRECTORY_NAME: &str = "Engine Library";

/// Directory that contains the _Engine Library_.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryPath(FilePath<'static>);

impl LibraryPath {
    /// Creates a new instance given the database file path.
    ///
    /// Does not verify that the resulting file path actually
    /// references a directory.
    pub fn new(db_file_path: &FilePath<'_>) -> anyhow::Result<Self> {
        let Some(library_path) = grandparent_file_path(db_file_path) else {
            bail!("invalid database file path");
        };
        let Some(dir_name) = library_path.relative().file_name() else {
            // The (relative) library path must not be empty.
            debug_assert_eq!(library_path.relative().as_str(), "");
            bail!("invalid library directory");
        };
        if !dir_name.eq_ignore_ascii_case(LIBRARY_DIRECTORY_NAME) {
            bail!("invalid library directory name \"{dir_name}\"");
        }
        Ok(Self(library_path))
    }

    #[must_use]
    pub const fn file_path(&self) -> &FilePath<'static> {
        let Self(inner) = self;
        inner
    }

    /// Resolves a track path from the database.
    ///
    /// Track paths in the database are relative to the library path.
    #[must_use]
    pub(crate) fn resolve_track_path(&self, track_path: &str) -> FilePath<'static> {
        let mut file_path = self.file_path().clone();
        file_path.append_relative_suffix(track_path);
        file_path
    }
}

impl From<LibraryPath> for FilePath<'static> {
    fn from(from: LibraryPath) -> Self {
        let LibraryPath(inner) = from;
        inner
    }
}

impl AsRef<FilePath<'static>> for LibraryPath {
    fn as_ref(&self) -> &FilePath<'static> {
        let Self(inner) = self;
        inner
    }
}

impl Deref for LibraryPath {
    type Target = FilePath<'static>;

    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

impl fmt::Display for LibraryPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(inner) = self;
        inner.fmt(f)
    }
}

#[must_use]
fn grandparent_file_path<'a>(file_path: &'a FilePath<'a>) -> Option<FilePath<'static>> {
    let parent_path = file_path.to_parent_path()?;
    parent_path.to_parent_path().map(FilePath::into_owned)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use relative_path::RelativePath;

    use crate::{FilePath, LIBRARY_DIRECTORY_NAME, LibraryPath};

    /// Platform-specific, absolute root path.
    pub(crate) fn root_path() -> &'static Path {
        Path::new(if cfg!(target_os = "windows") {
            "C:\\"
        } else {
            "/"
        })
    }

    /// The path of the library in the given directory.
    pub(crate) fn library_path(parent_dir: &Path) -> LibraryPath {
        let db_file_path = parent_dir
            .join(LIBRARY_DIRECTORY_NAME)
            .join("Database2")
            .join("m.db");
        LibraryPath::new(&FilePath::import_path(&db_file_path).unwrap()).unwrap()
    }

    #[test]
    fn import_file_path() {
        let empty_root_path = Path::new("");

        let root_path = root_path();
        assert!(root_path.is_absolute());

        //
        // 1 path segment without a separator (relative/absolute).
        //

        for path_segment in ["..", "foo"] {
            let file_path = FilePath::import_path(path_segment).unwrap();
            assert!(file_path.is_relative());
            assert_eq!(file_path.base(), empty_root_path);
            assert_eq!(file_path.relative(), RelativePath::new(path_segment));

            let file_path = FilePath::import_path(&root_path.join(path_segment)).unwrap();
            assert!(!file_path.is_relative());
            assert_eq!(file_path.base(), root_path);
            assert_eq!(file_path.relative(), RelativePath::new(path_segment));
        }

        //
        // Multiple path segments with a separator (relative/absolute).
        //

        let file_path =
            FilePath::import_path(&Path::new("..").join("foo").join("bar").join("..")).unwrap();
        assert!(file_path.is_relative());
        assert_eq!(file_path.base(), empty_root_path);
        assert_eq!(file_path.relative(), RelativePath::new("../foo"));

        let file_path =
            FilePath::import_path(&root_path.join("..").join("foo").join("bar").join(".."))
                .unwrap();
        assert!(!file_path.is_relative());
        assert_eq!(file_path.base(), root_path);
        assert_eq!(file_path.relative(), RelativePath::new("../foo"));
    }

    #[cfg(unix)]
    #[test]
    fn import_file_path_rejects_non_utf8() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

        let name = OsStr::from_bytes(b"\xff");
        for path in [
            root_path().join(name).join("foo"),
            root_path().join("foo").join(name),
            Path::new(name).join("foo"),
        ] {
            assert_eq!(FilePath::import_path(&path).unwrap_err().path, path);
        }
    }
}
