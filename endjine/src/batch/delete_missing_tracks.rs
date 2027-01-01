// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Deleting tracks whose files are missing.

use std::collections::HashSet;

use anyhow::{Context as _, ensure};
use futures_util::TryStreamExt as _;
use sqlx::{SqliteConnection, SqlitePool};
use tokio::task::block_in_place;

use crate::{
    RunMode, TrackFileResolver, TrackId,
    batch::{
        MissingTrack, TrackFileIssue, find_track_file_issues,
        find_track_file_issues::{MissingFile, MissingTrackRow, TrackFileChecker},
    },
    database::begin_exclusive_unless_dry_run,
};

/// A deleted track.
#[derive(Debug, Clone)]
pub struct DeletedTrack {
    pub track: MissingTrack,

    /// Number of removed playlist entries.
    pub playlist_entry_count: u64,
}

/// Deletes all tracks whose file is missing.
///
/// Tracks whose path cannot be resolved or whose file is inaccessible are
/// kept. The files of an unmounted volume must not be considered missing:
/// Fails if none of the track files exists, and tracks whose nearest existing
/// directory is empty are kept, because it might be a mount point.
///
/// The tracks are removed from all playlists, unless another track
/// shares their reference. Their performance data and other dependent rows
/// are deleted by the database. Engine DJ must be closed.
///
/// All tracks are deleted in a single, exclusive transaction. The database
/// is only backed up if there are missing tracks.
///
/// Returns the deleted tracks.
pub async fn delete_missing_tracks(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    run_mode: &RunMode,
) -> anyhow::Result<Vec<DeletedTrack>> {
    let dry_run = run_mode.is_dry_run();
    let issues = find_track_file_issues(pool, resolver)
        .try_collect::<Vec<_>>()
        .await?;
    let issue_count = issues.len();
    let missing_ids = issues
        .into_iter()
        .filter(|item| matches!(item.file_issue, TrackFileIssue::FileMissing { .. }))
        .map(|item| item.db_id)
        .collect::<Vec<_>>();
    log::info!(
        "Found {count} missing track file(s)",
        count = missing_ids.len()
    );
    if missing_ids.is_empty() {
        return Ok(Vec::new());
    }
    let track_count =
        sqlx::query_scalar::<_, u64>(r#"SELECT COUNT(*) FROM "Track" WHERE "path" IS NOT NULL"#)
            .fetch_one(pool)
            .await?;
    ensure!(
        u64::try_from(issue_count)? < track_count,
        "none of the {track_count} track file(s) exists in \"{root_dir}\", make sure that the volume with the music files is mounted",
        root_dir = resolver.root_dir().display()
    );
    let mut tx = begin_exclusive_unless_dry_run(pool, run_mode).await?;
    let mut deleted = Vec::with_capacity(missing_ids.len());
    // Tracks that would have been deleted in a dry run.
    let mut dry_run_deleted_ids = HashSet::new();
    let file_checker = TrackFileChecker::new(resolver);
    for id in missing_ids {
        let Some(track) = MissingTrackRow::try_load(&mut *tx, id).await? else {
            continue;
        };
        let path = &track.path;
        match block_in_place(|| file_checker.find_missing_file(path)) {
            MissingFile::Missing => (),
            // The file might have reappeared in the meantime.
            MissingFile::NotMissing => {
                log::info!("Keeping track {id}, its file \"{path}\" is no longer missing");
                continue;
            }
            MissingFile::MaybeUnmounted => {
                log::warn!(
                    "Keeping track {id}, its file \"{path}\" is missing in an empty directory that might be an unmounted volume"
                );
                continue;
            }
        }
        // Playlist entries reference the track by its origin. Rows of
        // multiple origin databases might share the same reference.
        let playlist_entry_count = if dry_run {
            let playlist_entry_count =
                count_playlist_entries_dry_run(&mut tx, &track, &dry_run_deleted_ids).await?;
            dry_run_deleted_ids.insert(id);
            playlist_entry_count
        } else {
            delete_track(&mut tx, &track).await?
        };
        deleted.push(DeletedTrack {
            track: track.into_missing_track(),
            playlist_entry_count,
        });
    }
    if dry_run {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(deleted)
}

/// Deletes a track and its playlist entries.
///
/// Returns the number of deleted playlist entries.
async fn delete_track(tx: &mut SqliteConnection, track: &MissingTrackRow) -> anyhow::Result<u64> {
    let id = track.id;
    let origin = track.origin();
    // Restricting the playlist allows to use the index instead of scanning all entries.
    let playlist_entry_count = sqlx::query(r#"DELETE FROM "PlaylistEntity" WHERE "listId" IN (SELECT "id" FROM "Playlist") AND "databaseUuid"=?1 AND "trackId"=?2 AND NOT EXISTS (SELECT 1 FROM "Track" WHERE "originDatabaseUuid"=?1 AND "originTrackId"=?2 AND "id"<>?3)"#)
        .bind(origin.db_uuid)
        .bind(origin.id)
        .bind(id)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("delete playlist entries of track {id}"))?
        .rows_affected();
    let result = sqlx::query(r#"DELETE FROM "Track" WHERE "id"=?1 AND "path"=?2"#)
        .bind(id)
        .bind(&track.path)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("delete track {id}"))?;
    ensure!(
        result.rows_affected() == 1,
        "track {id} has been modified concurrently"
    );
    Ok(playlist_entry_count)
}

/// Counts the playlist entries that would be deleted with a track.
///
/// Read-only equivalent of deleting the playlist entries, considering
/// the tracks that would have been deleted before.
async fn count_playlist_entries_dry_run(
    tx: &mut SqliteConnection,
    track: &MissingTrackRow,
    deleted_ids: &HashSet<TrackId>,
) -> anyhow::Result<u64> {
    let id = track.id;
    let origin = track.origin();
    let other_ids = sqlx::query_scalar::<_, TrackId>(
        r#"SELECT "id" FROM "Track" WHERE "originDatabaseUuid"=?1 AND "originTrackId"=?2 AND "id"<>?3"#,
    )
    .bind(origin.db_uuid)
    .bind(origin.id)
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .with_context(|| format!("load tracks sharing the reference of track {id}"))?;
    if !other_ids
        .iter()
        .all(|other_id| deleted_ids.contains(other_id))
    {
        return Ok(0);
    }
    sqlx::query_scalar::<_, u64>(
        r#"SELECT COUNT(*) FROM "PlaylistEntity" WHERE "listId" IN (SELECT "id" FROM "Playlist") AND "databaseUuid"=?1 AND "trackId"=?2"#,
    )
    .bind(origin.db_uuid)
    .bind(origin.id)
    .fetch_one(&mut *tx)
    .await
    .with_context(|| format!("count playlist entries of track {id}"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{
        test_db::{empty_database, execute, insert_track},
        test_dir::TestDir,
        test_path::library_path,
    };

    use super::*;

    async fn delete(
        pool: &SqlitePool,
        resolver: &TrackFileResolver,
    ) -> anyhow::Result<Vec<TrackId>> {
        let dry_run = delete_missing_tracks(pool, resolver, &RunMode::DryRun).await;
        let apply = RunMode::Apply {
            backup_file_path: None,
        };
        let deleted = delete_missing_tracks(pool, resolver, &apply).await;
        assert_eq!(dry_run.is_ok(), deleted.is_ok());
        let ids = |tracks: Vec<DeletedTrack>| {
            let mut ids = tracks
                .into_iter()
                .map(|deleted| deleted.track.id)
                .collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        };
        let deleted = ids(deleted?);
        assert_eq!(ids(dry_run?), deleted);
        Ok(deleted)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn keep_tracks_of_unmounted_volumes() {
        let dir = TestDir::new("delete-missing");
        fs::create_dir_all(dir.join("Engine Library").join("Database2")).unwrap();
        let resolver = TrackFileResolver::new(library_path(&dir));
        let pool = empty_database().await;
        for (id, path) in [
            (1, "../Music/Album/a.mp3"),
            (2, "../Music/Album/b.mp3"),
            (3, "../Mounted/c.mp3"),
            (4, "../Mounted/Album/d.mp3"),
            (5, "../Music/Deleted/e.mp3"),
        ] {
            insert_track(&pool, id, path).await;
        }

        // All files are missing.
        fs::create_dir_all(dir.join("Music")).unwrap();
        fs::create_dir_all(dir.join("Mounted")).unwrap();
        assert!(delete(&pool, &resolver).await.is_err());

        // Only one of the volumes is mounted.
        fs::create_dir_all(dir.join("Music/Album")).unwrap();
        fs::write(dir.join("Music/Album/a.mp3"), b"").unwrap();
        assert_eq!(
            delete(&pool, &resolver).await.unwrap(),
            [2, 5].map(TrackId::new)
        );
        assert_eq!(delete(&pool, &resolver).await.unwrap(), []);

        // Both volumes are mounted.
        fs::write(dir.join("Mounted/other.mp3"), b"").unwrap();
        assert_eq!(
            delete(&pool, &resolver).await.unwrap(),
            [3, 4].map(TrackId::new)
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn keep_tracks_of_linked_unmounted_volumes() {
        use std::os::unix::fs::symlink;

        let dir = TestDir::new("delete-linked");
        let volume_dir = dir.join("volume");
        let dj_dir = dir.join("DJ");
        fs::create_dir_all(dj_dir.join("Local")).unwrap();
        fs::write(dj_dir.join("Local/a.mp3"), b"").unwrap();
        // Dangling links to a directory and to a file.
        symlink(&volume_dir, dj_dir.join("Music")).unwrap();
        symlink(volume_dir.join("e.mp3"), dj_dir.join("Local/e.mp3")).unwrap();
        let resolver = TrackFileResolver::new(library_path(&dj_dir));
        let pool = empty_database().await;
        for (id, path) in [
            (1, "../Local/a.mp3"),
            (2, "../Local/b.mp3"),
            (3, "../Music/c.mp3"),
            (4, "../Music/Album/d.mp3"),
            (5, "../Local/e.mp3"),
        ] {
            insert_track(&pool, id, path).await;
        }
        assert_eq!(delete(&pool, &resolver).await.unwrap(), [TrackId::new(2)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_tracks_with_unexpected_values() {
        let dir = TestDir::new("delete-unexpected");
        fs::create_dir_all(dir.join("Music")).unwrap();
        fs::write(dir.join("Music").join("a.mp3"), b"").unwrap();
        let resolver = TrackFileResolver::new(library_path(&dir));
        let pool = empty_database().await;
        insert_track(&pool, 1, "../Music/a.mp3").await;
        insert_track(&pool, 2, "../Music/b.mp3").await;
        execute(
            &pool,
            r#"UPDATE "Track" SET "dateCreated"=NULL,"dateAdded"=NULL,"length"=-1,"fileBytes"=-1,"key"=-1"#,
        )
        .await;
        assert_eq!(delete(&pool, &resolver).await.unwrap(), [TrackId::new(2)]);
    }
}
