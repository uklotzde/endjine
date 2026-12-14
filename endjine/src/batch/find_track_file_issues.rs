// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{
    collections::HashMap,
    future, io,
    path::{Path, PathBuf},
};

use futures_util::{StreamExt as _, TryStreamExt as _, stream::BoxStream};
use sqlx::SqliteExecutor;
use tokio::task::block_in_place;

use crate::{TrackFileResolver, TrackId};

#[derive(Debug)]
pub enum TrackFileIssue {
    /// The track path could not be resolved into a file path.
    ///
    /// The track is located outside of the overridden music directory.
    PathUnresolved(anyhow::Error),
    FileError(io::Error),
    FileMissing,
}

#[derive(Debug)]
pub struct TrackFileIssueItem {
    pub db_id: TrackId,
    pub db_path: String,

    /// The absolute file path.
    ///
    /// `None` if the track path could not be resolved.
    pub file_path: Option<PathBuf>,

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
    sqlx::query_as::<_, (TrackId, String)>(
        r#"SELECT "id","path" FROM "Track" WHERE "path" IS NOT NULL"#,
    )
    .fetch(executor)
    .filter_map({
        // Many tracks share the same parent directory.
        let mut canonical_parent_paths = HashMap::new();
        move |next_result| {
            let (db_id, db_path) = match next_result {
                Ok(ok) => ok,
                Err(err) => {
                    // Pass all errors through.
                    return future::ready(Some(Err(err)));
                }
            };
            log::debug!("Checking path \"{db_path}\" of track {db_id}");
            let mut file_path = match resolver.resolve(&db_path) {
                Ok(file_path) => file_path,
                Err(err) => {
                    return future::ready(Some(Ok(TrackFileIssueItem {
                        db_id,
                        db_path,
                        file_path: None,
                        file_issue: TrackFileIssue::PathUnresolved(err),
                    })));
                }
            };
            let file_issue = block_in_place(||
                // Blocking file I/O operations.
                match check_file_exists(&mut canonical_parent_paths, &mut file_path) {
                    Ok(true) => None,
                    Ok(false) => Some(TrackFileIssue::FileMissing),
                    Err(err) => Some(TrackFileIssue::FileError(err)),
                });
            let file_path = Some(file_path);
            future::ready(file_issue.map(|file_issue| {
                Ok(TrackFileIssueItem {
                    db_id,
                    db_path,
                    file_path,
                    file_issue,
                })
            }))
        }
    })
    .boxed()
}

/// Finds all tracks whose file is missing.
///
/// Tracks whose path cannot be resolved or whose file is inaccessible
/// are not considered missing.
pub(crate) async fn find_missing_track_ids<'a>(
    executor: impl SqliteExecutor<'a> + 'a,
    resolver: &'a TrackFileResolver,
) -> sqlx::Result<Vec<TrackId>> {
    find_track_file_issues(executor, resolver)
        .try_filter_map(|item| {
            let TrackFileIssueItem {
                db_id, file_issue, ..
            } = item;
            future::ready(Ok(
                matches!(file_issue, TrackFileIssue::FileMissing).then_some(db_id)
            ))
        })
        .try_collect()
        .await
}

fn check_file_exists(
    canonical_parent_paths: &mut HashMap<PathBuf, PathBuf>,
    file_path: &mut PathBuf,
) -> io::Result<bool> {
    if let (Some(parent_path), Some(file_name)) = (file_path.parent(), file_path.file_name()) {
        let canonical_parent_path = canonicalize_cached(canonical_parent_paths, parent_path)?;
        *file_path = canonical_parent_path.join(file_name);
    }
    file_path.try_exists()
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
