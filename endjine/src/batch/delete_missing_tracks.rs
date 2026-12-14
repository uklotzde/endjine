// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Deleting tracks whose files are missing.

use std::{collections::HashSet, path::Path};

use anyhow::{Context as _, ensure};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::task::block_in_place;

use crate::{
    Track, TrackFileResolver, TrackId, backup_database,
    batch::{
        MissingTrack, find_missing_track_ids,
        find_track_file_issues::{is_track_file_missing, try_load_missing_track},
    },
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
/// kept. The tracks are removed from all playlists, unless another track
/// shares their reference. Their performance data and other dependent rows
/// are deleted by the database. Engine DJ must be closed.
///
/// All tracks are deleted in a single, exclusive transaction. The database
/// is backed up before into the given file, if any, but only if there are
/// missing tracks. A dry run only reads the database and creates no backup.
///
/// Returns the deleted tracks.
pub async fn delete_missing_tracks(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    backup_file_path: Option<&Path>,
    dry_run: bool,
) -> anyhow::Result<Vec<DeletedTrack>> {
    let missing_ids = find_missing_track_ids(pool, resolver).await?;
    log::info!(
        "Found {count} missing track file(s)",
        count = missing_ids.len()
    );
    if missing_ids.is_empty() {
        return Ok(Vec::new());
    }
    if let (Some(backup_file_path), false) = (backup_file_path, dry_run) {
        // A backup cannot be created within a transaction.
        backup_database(pool, backup_file_path)
            .await
            .context("back up database")?;
    }
    let mut tx = if dry_run {
        // Deferred transaction that only acquires a shared lock for reading.
        pool.begin().await?
    } else {
        pool.begin_with("BEGIN EXCLUSIVE")
            .await
            .context("lock the database for writing, make sure that Engine DJ is closed")?
    };
    let mut deleted = Vec::with_capacity(missing_ids.len());
    // Tracks that would have been deleted in a dry run.
    let mut dry_run_deleted_ids = HashSet::new();
    for id in missing_ids {
        let Some((missing, track)) = try_load_missing_track(&mut *tx, id).await? else {
            continue;
        };
        let path = &missing.path;
        // The file might have reappeared in the meantime.
        if !block_in_place(|| is_track_file_missing(resolver, path)) {
            log::info!("Keeping track {id}, its file \"{path}\" is no longer missing");
            continue;
        }
        // Playlist entries reference the track by its origin. Rows of
        // multiple origin databases might share the same reference.
        if dry_run {
            let playlist_entry_count =
                count_playlist_entries_dry_run(&mut tx, &track, &dry_run_deleted_ids).await?;
            dry_run_deleted_ids.insert(id);
            deleted.push(DeletedTrack {
                track: missing,
                playlist_entry_count,
            });
            continue;
        }
        let playlist_entry_count = sqlx::query(r#"DELETE FROM "PlaylistEntity" WHERE "databaseUuid"=?1 AND "trackId"=?2 AND NOT EXISTS (SELECT 1 FROM "Track" WHERE "originDatabaseUuid"=?1 AND "originTrackId"=?2 AND "id"<>?3)"#)
            .bind(track.origin_database_uuid)
            .bind(track.origin_track_id)
            .bind(id)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("delete playlist entries of track {id}"))?
            .rows_affected();
        let result = sqlx::query(r#"DELETE FROM "Track" WHERE "id"=?1 AND "path"=?2"#)
            .bind(id)
            .bind(path)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("delete track {id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "track {id} has been modified concurrently"
        );
        deleted.push(DeletedTrack {
            track: missing,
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

/// Counts the playlist entries that would be deleted with a track.
///
/// Read-only equivalent of deleting the playlist entries, considering
/// the tracks that would have been deleted before.
async fn count_playlist_entries_dry_run(
    tx: &mut SqliteConnection,
    track: &Track,
    deleted_ids: &HashSet<TrackId>,
) -> anyhow::Result<u64> {
    let id = track.id;
    let other_ids = sqlx::query_scalar::<_, TrackId>(
        r#"SELECT "id" FROM "Track" WHERE "originDatabaseUuid"=?1 AND "originTrackId"=?2 AND "id"<>?3"#,
    )
    .bind(track.origin_database_uuid)
    .bind(track.origin_track_id)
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
    let count = sqlx::query_scalar::<_, i64>(
        r#"SELECT COUNT(*) FROM "PlaylistEntity" WHERE "databaseUuid"=?1 AND "trackId"=?2"#,
    )
    .bind(track.origin_database_uuid)
    .bind(track.origin_track_id)
    .fetch_one(&mut *tx)
    .await
    .with_context(|| format!("count playlist entries of track {id}"))?;
    Ok(count.try_into().unwrap_or_default())
}
