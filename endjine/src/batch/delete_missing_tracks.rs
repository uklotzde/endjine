// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Deleting tracks whose files are missing.

use std::path::Path;

use anyhow::{Context as _, ensure};
use sqlx::SqlitePool;
use tokio::task::block_in_place;

use crate::{Track, TrackFileResolver, TrackId, backup_database, batch::find_missing_track_ids};

/// A deleted track.
#[derive(Debug, Clone)]
pub struct DeletedTrack {
    pub id: TrackId,

    /// The track path in the database.
    pub path: String,

    pub artist: Option<String>,
    pub title: Option<String>,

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
/// All tracks are deleted in a single transaction. The database is backed
/// up before into the given file, if any, but only if there are missing
/// tracks. In a dry run the transaction is rolled back and no backup is
/// created.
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
            .context("backup database")?;
        log::info!(
            "Backed up database into \"{backup_file_path}\"",
            backup_file_path = backup_file_path.display()
        );
    }
    let mut tx = pool.begin().await?;
    let mut deleted = Vec::with_capacity(missing_ids.len());
    for id in missing_ids {
        let Some(track) = Track::try_load(&mut *tx, id).await? else {
            // Deleted concurrently.
            continue;
        };
        let Some(path) = track.path else {
            continue;
        };
        // The file might have reappeared in the meantime.
        let file_exists = resolver
            .resolve(&path)
            .is_ok_and(|file_path| block_in_place(|| file_path.try_exists().unwrap_or(true)));
        if file_exists {
            log::info!("Keeping track {id}, its file \"{path}\" is no longer missing");
            continue;
        }
        // Playlist entries reference the track by its origin. Rows of
        // multiple origin databases might share the same reference.
        let playlist_entry_count = sqlx::query(
            r#"DELETE FROM "PlaylistEntity" WHERE "databaseUuid"=?1 AND "trackId"=?2 AND NOT EXISTS (SELECT 1 FROM "Track" WHERE "originDatabaseUuid"=?1 AND "originTrackId"=?2 AND "id"<>?3)"#,
        )
        .bind(track.origin_database_uuid)
        .bind(track.origin_track_id)
        .bind(id)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("delete playlist entries of track {id}"))?
        .rows_affected();
        let result = sqlx::query(r#"DELETE FROM "Track" WHERE "id"=?1 AND "path"=?2"#)
            .bind(id)
            .bind(&path)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("delete track {id}"))?;
        ensure!(
            result.rows_affected() == 1,
            "track {id} has been modified concurrently"
        );
        deleted.push(DeletedTrack {
            id,
            path,
            artist: track.artist,
            title: track.title,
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
