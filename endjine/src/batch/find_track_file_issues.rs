// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{
    cell::OnceCell,
    collections::HashMap,
    fs, future, io,
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use futures_util::{StreamExt as _, TryStreamExt as _, stream::BoxStream};
use sqlx::{FromRow, SqliteExecutor};
use tokio::task::block_in_place;

use crate::{DbUuid, OriginTrackRef, TrackFileResolver, TrackId};

#[derive(Debug)]
pub enum TrackFileIssue {
    /// The track path could not be resolved into a file path.
    ///
    /// The track is located outside of the overridden music directory.
    PathUnresolved(anyhow::Error),
    FileError {
        file_path: PathBuf,
        err: io::Error,
    },
    FileMissing {
        file_path: PathBuf,
    },
}

#[derive(Debug)]
pub struct TrackFileIssueItem {
    pub db_id: TrackId,
    pub db_path: String,

    /// The issue.
    pub file_issue: TrackFileIssue,
}

/// Finds track file issues.
///
/// Track file paths in the database are resolved by the given resolver.
pub fn find_track_file_issues<'a>(
    executor: impl SqliteExecutor<'a> + 'a,
    resolver: &'a TrackFileResolver,
) -> BoxStream<'a, sqlx::Result<TrackFileIssueItem>> {
    fetch_track_paths(executor)
        .try_filter_map({
            // Many tracks share the same parent directory.
            let mut canonical_parent_paths = HashMap::new();
            let checker = TrackFileChecker::new(resolver);
            move |(db_id, db_path)| {
                log::debug!("Checking path \"{db_path}\" of track {db_id}");
                // Blocking file I/O operations.
                let file_issue =
                    block_in_place(|| checker.find_issue(&mut canonical_parent_paths, &db_path));
                future::ready(Ok(file_issue.map(|file_issue| TrackFileIssueItem {
                    db_id,
                    db_path,
                    file_issue,
                })))
            }
        })
        .boxed()
}

/// Fetches the paths of all tracks with a path.
pub(crate) fn fetch_track_paths<'a>(
    executor: impl SqliteExecutor<'a> + 'a,
) -> BoxStream<'a, sqlx::Result<(TrackId, String)>> {
    sqlx::query_as(r#"SELECT "id","path" FROM "Track" WHERE "path" IS NOT NULL"#).fetch(executor)
}

/// Finds all tracks whose file is missing.
///
/// Tracks whose path cannot be resolved or whose file is inaccessible,
/// e.g. because of a dangling symbolic link, are not considered missing.
/// Files in a missing directory are only considered missing if the nearest
/// existing ancestor directory is located inside of the
/// [root directory](TrackFileResolver::root_dir).
///
/// Tracks that might be located on an unmounted volume are skipped.
pub(crate) async fn find_missing_track_ids<'a>(
    executor: impl SqliteExecutor<'a> + 'a,
    resolver: &'a TrackFileResolver,
) -> sqlx::Result<Vec<TrackId>> {
    // Many tracks share the same parent directory.
    let mut maybe_unmounted_parent_paths = HashMap::<PathBuf, bool>::new();
    find_track_file_issues(executor, resolver)
        .try_filter_map(|item| {
            let TrackFileIssueItem {
                db_id,
                db_path,
                file_issue,
            } = item;
            let file_path = match file_issue {
                TrackFileIssue::FileMissing { file_path } => file_path,
                TrackFileIssue::PathUnresolved(_) | TrackFileIssue::FileError { .. } => {
                    return future::ready(Ok(None));
                }
            };
            let parent_path = file_path.parent().unwrap_or(&file_path);
            let maybe_unmounted = maybe_unmounted_parent_paths
                .get(parent_path)
                .copied()
                .unwrap_or_else(|| {
                    let maybe_unmounted = block_in_place(|| is_nearest_dir_empty(&file_path));
                    maybe_unmounted_parent_paths.insert(parent_path.to_path_buf(), maybe_unmounted);
                    maybe_unmounted
                });
            if maybe_unmounted {
                log::warn!(
                    "Skipping track {db_id}, its file \"{db_path}\" is missing in an empty directory that might be an unmounted volume"
                );
                return future::ready(Ok(None));
            }
            future::ready(Ok(Some(db_id)))
        })
        .try_collect()
        .await
}

/// A track whose file is missing.
#[derive(Debug, Clone)]
pub struct MissingTrack {
    pub id: TrackId,

    /// The track path in the database.
    pub path: String,

    pub artist: Option<String>,
    pub title: Option<String>,
}

/// Columns of a missing track that are needed for relocating or deleting it.
///
/// Subset of [`crate::Track`]. Unexpected values in other columns must not
/// prevent processing the track.
#[derive(Debug, Clone, FromRow)]
#[sqlx(rename_all = "camelCase")]
pub(crate) struct MissingTrackRow {
    pub id: TrackId,
    pub path: String,
    pub filename: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub remixer: Option<String>,
    length: Option<i64>,
    file_bytes: Option<i64>,
    origin_database_uuid: DbUuid,
    origin_track_id: TrackId,
}

impl MissingTrackRow {
    /// Loads a missing track.
    ///
    /// Returns `None` if the track has been deleted concurrently or has no path.
    pub(crate) async fn try_load(
        executor: impl SqliteExecutor<'_>,
        id: TrackId,
    ) -> anyhow::Result<Option<Self>> {
        sqlx::query_as(
            r#"SELECT "id","path","filename","title","artist","remixer","length","fileBytes","originDatabaseUuid","originTrackId" FROM "Track" WHERE "id"=?1 AND "path" IS NOT NULL"#,
        )
        .bind(id)
        .fetch_optional(executor)
        .await
        .with_context(|| format!("load track {id}"))
    }

    /// Duration in seconds, if valid.
    pub(crate) fn duration_secs(&self) -> Option<f64> {
        #[expect(clippy::cast_precision_loss, reason = "durations are small")]
        self.length
            .filter(|length| *length > 0)
            .map(|length| length as f64)
    }

    /// Stored file size, if valid.
    pub(crate) fn file_bytes(&self) -> Option<u64> {
        self.file_bytes
            .and_then(|file_bytes| u64::try_from(file_bytes).ok())
    }

    /// Reference of playlist entries.
    pub(crate) const fn origin(&self) -> OriginTrackRef {
        OriginTrackRef {
            id: self.origin_track_id,
            db_uuid: self.origin_database_uuid,
        }
    }

    pub(crate) fn into_missing_track(self) -> MissingTrack {
        let Self {
            id,
            path,
            title,
            artist,
            ..
        } = self;
        MissingTrack {
            id,
            path,
            artist,
            title,
        }
    }
}

/// Result of checking if the file of a track is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MissingFile {
    /// The file exists, is inaccessible, or its path cannot be resolved.
    NotMissing,

    /// The file might be located on an unmounted volume.
    MaybeUnmounted,

    Missing,
}

/// Checks the files of tracks.
pub(crate) struct TrackFileChecker<'a> {
    resolver: &'a TrackFileResolver,

    /// Initialized on first use, `None` if inaccessible.
    canonical_root_dir: OnceCell<Option<PathBuf>>,
}

impl<'a> TrackFileChecker<'a> {
    pub(crate) const fn new(resolver: &'a TrackFileResolver) -> Self {
        Self {
            resolver,
            canonical_root_dir: OnceCell::new(),
        }
    }

    /// Checks if the file of a track is missing.
    ///
    /// Same semantics as [`find_missing_track_ids()`]. Blocking file I/O.
    ///
    /// Parent directories are always checked again, because their volume
    /// might have been unmounted in the meantime.
    pub(crate) fn find_missing_file(&self, db_path: &str) -> MissingFile {
        match self.find_issue(&mut HashMap::new(), db_path) {
            Some(TrackFileIssue::FileMissing { file_path }) => {
                if is_nearest_dir_empty(&file_path) {
                    MissingFile::MaybeUnmounted
                } else {
                    MissingFile::Missing
                }
            }
            Some(TrackFileIssue::PathUnresolved(_) | TrackFileIssue::FileError { .. }) | None => {
                MissingFile::NotMissing
            }
        }
    }

    /// Blocking file I/O.
    fn find_issue(
        &self,
        canonical_parent_paths: &mut HashMap<PathBuf, PathBuf>,
        db_path: &str,
    ) -> Option<TrackFileIssue> {
        let mut file_path = match self.resolver.resolve(db_path) {
            Ok(file_path) => file_path,
            Err(err) => return Some(TrackFileIssue::PathUnresolved(err)),
        };
        let canonical_root_dir = self
            .canonical_root_dir
            .get_or_init(|| canonical_root_dir(self.resolver));
        match check_file_exists(
            canonical_parent_paths,
            canonical_root_dir.as_deref(),
            &mut file_path,
        ) {
            Ok(true) => None,
            Ok(false) => Some(TrackFileIssue::FileMissing { file_path }),
            Err(err) => Some(TrackFileIssue::FileError { file_path, err }),
        }
    }
}

/// Checks if the nearest existing directory of a missing file is empty.
///
/// The directory might be the mount point of an unmounted volume. Also
/// returns `true` if the directory cannot be read. Blocking file I/O.
fn is_nearest_dir_empty(file_path: &Path) -> bool {
    file_path
        .ancestors()
        .skip(1)
        .find(|ancestor| ancestor.is_dir())
        .and_then(|dir| fs::read_dir(dir).ok())
        .is_none_or(|mut entries| entries.next().is_none())
}

fn check_file_exists(
    canonical_parent_paths: &mut HashMap<PathBuf, PathBuf>,
    canonical_root_dir: Option<&Path>,
    file_path: &mut PathBuf,
) -> io::Result<bool> {
    if let (Some(parent_path), Some(file_name)) = (file_path.parent(), file_path.file_name()) {
        let canonical_parent_path = match canonicalize_cached(canonical_parent_paths, parent_path) {
            Ok(canonical_parent_path) => canonical_parent_path,
            Err(err) => {
                if err.kind() == io::ErrorKind::NotFound
                    && canonical_root_dir
                        .is_some_and(|root_dir| has_existing_ancestor_in(parent_path, root_dir))
                {
                    // The parent directory has been renamed or deleted.
                    return Ok(false);
                }
                return Err(err);
            }
        };
        *file_path = canonical_parent_path.join(file_name);
    }
    if file_path.try_exists()? {
        return Ok(true);
    }
    if exists_without_following(file_path) {
        // The target might be located on an unmounted volume.
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "dangling symbolic link",
        ));
    }
    Ok(false)
}

/// Checks if the nearest existing ancestor of a missing directory
/// is located inside of the (canonical) root directory.
///
/// Prevents that files on an unmounted volume are considered missing.
/// The directory itself or an ancestor might be a dangling symbolic link
/// to such a volume, which must not be skipped.
fn has_existing_ancestor_in(missing_dir: &Path, canonical_root_dir: &Path) -> bool {
    missing_dir
        .ancestors()
        .find(|path| exists_without_following(path))
        .and_then(|path| path.canonicalize().ok())
        .is_some_and(|path| path.is_dir() && path.starts_with(canonical_root_dir))
}

/// Checks if a path exists without following a symbolic link.
///
/// A path that is inaccessible for other reasons is supposed to exist.
fn exists_without_following(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

/// Canonicalizes the root directory of track files.
///
/// Returns `None` if it is inaccessible.
fn canonical_root_dir(resolver: &TrackFileResolver) -> Option<PathBuf> {
    let root_dir = resolver.root_dir();
    root_dir
        .canonicalize()
        .inspect_err(|err| {
            log::warn!(
                "Root directory \"{}\" is inaccessible: {err}",
                root_dir.display()
            );
        })
        .ok()
}

/// Only successful results are cached.
fn canonicalize_cached<'a>(
    canonical_paths: &'a mut HashMap<PathBuf, PathBuf>,
    path: &Path,
) -> io::Result<&'a Path> {
    if !canonical_paths.contains_key(path) {
        let canonical_path = path.canonicalize()?;
        canonical_paths.insert(path.to_path_buf(), canonical_path);
    }
    Ok(&canonical_paths[path])
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, path::PathBuf};

    use crate::test_dir::TestDir;

    use super::check_file_exists;

    #[test]
    fn file_in_missing_directory() {
        let root_dir = TestDir::new("missing-dir");
        fs::create_dir_all(root_dir.join("Album")).unwrap();
        fs::write(root_dir.join("Album/track.mp3"), b"").unwrap();
        let canonical_root_dir = root_dir.canonicalize().unwrap();

        let check = |file_path: PathBuf, root_dir: Option<&std::path::Path>| {
            check_file_exists(&mut HashMap::new(), root_dir, &mut file_path.clone())
        };

        // Existing file.
        assert!(check(root_dir.join("Album/track.mp3"), Some(&canonical_root_dir)).unwrap());
        // Missing file in existing directory.
        assert!(!check(root_dir.join("Album/other.mp3"), Some(&canonical_root_dir)).unwrap());
        // Missing (nested) directory inside of the root directory.
        assert!(
            !check(
                root_dir.join("Renamed/track.mp3"),
                Some(&canonical_root_dir)
            )
            .unwrap()
        );
        assert!(
            !check(
                root_dir.join("Renamed/CD1/track.mp3"),
                Some(&canonical_root_dir)
            )
            .unwrap()
        );
        // Missing directory outside of the root directory, e.g. an unmounted volume.
        assert!(check(root_dir.join("Renamed/track.mp3"), None).is_err());
        let other_root_dir = canonical_root_dir.join("Album");
        assert!(check(root_dir.join("Renamed/track.mp3"), Some(&other_root_dir)).is_err());
    }
}
