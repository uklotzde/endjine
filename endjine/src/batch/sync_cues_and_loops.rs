// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Synchronize quick cues, main cue, and loops with the comment of audio files.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context as _, ensure};
use sqlx::{FromRow, SqliteConnection, SqliteExecutor, SqlitePool};
use tokio::task::block_in_place;

use super::read_files_concurrently;
use crate::{
    CuesAndLoops, FileWriteMode, PerformanceData, TrackFileResolver, TrackId,
    decode_track_data_sample_rate, read_audio_file_comment, update_audio_file_comment,
};

/// Number of files that are read concurrently in advance when restoring.
///
/// Limits the delay for aborting the operation.
const RESTORE_CHUNK_SIZE: usize = 64;

/// Summary of a batch operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncCuesAndLoopsSummary {
    /// Number of updated tracks.
    pub updated: usize,

    /// Number of tracks that are already up to date.
    pub unchanged: usize,

    /// Number of skipped tracks, see log messages for details.
    pub skipped: usize,

    /// Number of failed tracks, see log messages for details.
    pub failed: usize,

    /// The operation has been aborted before all tracks have been processed.
    pub aborted: bool,
}

/// Checks if the operation should be aborted before processing the next track.
fn is_aborted(abort: &AtomicBool, summary: &mut SyncCuesAndLoopsSummary) -> bool {
    if abort.load(Ordering::Relaxed) {
        log::info!("Aborting");
        summary.aborted = true;
    }
    summary.aborted
}

#[derive(Debug, FromRow)]
#[sqlx(rename_all = "camelCase")]
struct TrackRow {
    id: TrackId,
    path: String,
    quick_cues: Option<Vec<u8>>,
    loops: Option<Vec<u8>>,
    active_on_load_loops: Option<i64>,
    track_data: Option<Vec<u8>>,
}

impl TrackRow {
    async fn fetch_all(executor: impl SqliteExecutor<'_>) -> sqlx::Result<Vec<Self>> {
        sqlx::query_as(
            r#"SELECT "Track"."id","Track"."path","quickCues","loops","activeOnLoadLoops","trackData"
            FROM "Track" JOIN "PerformanceData" ON "PerformanceData"."trackId"="Track"."id"
            WHERE "Track"."path" IS NOT NULL ORDER BY "Track"."id""#,
        )
        .fetch_all(executor)
        .await
    }

    fn is_analyzed(&self) -> bool {
        self.track_data
            .as_ref()
            .is_some_and(|track_data| !track_data.is_empty())
    }

    /// Decodes the sample rate for informational purposes.
    ///
    /// Returns `None` if not available or undecodable.
    fn sample_rate(&self) -> Option<f64> {
        let track_data = self.track_data.as_deref().filter(|data| !data.is_empty())?;
        decode_track_data_sample_rate(track_data)
            .inspect_err(|err| {
                log::warn!(
                    "Track {track_id}: Failed to decode sample rate: {err:#}",
                    track_id = self.id
                );
            })
            .ok()
    }

    /// Decodes the current data.
    ///
    /// Returns `Ok(None)` if not available, i.e. if the track has not been analyzed yet.
    fn decode(&self) -> anyhow::Result<Option<CuesAndLoops>> {
        let Self {
            quick_cues,
            loops,
            active_on_load_loops,
            ..
        } = self;
        let (Some(quick_cues), Some(loops)) = (quick_cues, loops) else {
            return Ok(None);
        };
        if !self.is_analyzed() || quick_cues.is_empty() || loops.is_empty() {
            return Ok(None);
        }
        CuesAndLoops::decode(quick_cues, loops, *active_on_load_loops).map(Some)
    }
}

enum Outcome {
    Updated,
    Unchanged,
    Skipped,
}

impl SyncCuesAndLoopsSummary {
    fn resolve_file_path(
        &mut self,
        resolver: &TrackFileResolver,
        row: &TrackRow,
    ) -> Option<PathBuf> {
        match resolver.resolve(&row.path) {
            Ok(file_path) => Some(file_path),
            Err(err) => {
                log::warn!("Track {track_id}: {err:#}", track_id = row.id);
                self.failed += 1;
                None
            }
        }
    }

    fn add(&mut self, track_id: TrackId, file_path: &Path, result: anyhow::Result<Outcome>) {
        match result {
            Ok(Outcome::Updated) => self.updated += 1,
            Ok(Outcome::Unchanged) => self.unchanged += 1,
            Ok(Outcome::Skipped) => self.skipped += 1,
            Err(err) => {
                log::warn!(
                    "Track {track_id} with file \"{file_path}\": {err:#}",
                    file_path = file_path.display()
                );
                self.failed += 1;
            }
        }
    }
}

/// Ensures that the data could be restored losslessly from the tags.
fn verify_restorable(
    cues_and_loops: &CuesAndLoops,
    sample_rate: Option<f64>,
) -> anyhow::Result<()> {
    let tags = cues_and_loops.to_gigtags(sample_rate)?;
    let restored = CuesAndLoops::from_gigtags(&tags)?.context("no tags")?;
    ensure!(
        restored == *cues_and_loops,
        "mismatching data after decoding tags"
    );
    let columns = restored.encode()?;
    let decoded = CuesAndLoops::decode(
        &columns.quick_cues,
        &columns.loops,
        Some(columns.active_on_load_loops),
    )?;
    ensure!(
        decoded == restored,
        "mismatching data after re-encoding columns"
    );
    Ok(())
}

/// Exports quick cues, main cue, and loops from the database into
/// the comment of the audio files.
///
/// All existing tags of facet [`crate::GIGTAG_FACET`] in the comment
/// are replaced. The database is not modified.
///
/// Tracks that have not been analyzed yet are skipped.
///
/// With `dry_run` no files are modified. Otherwise files are modified
/// according to `write_mode`.
///
/// Setting `abort` stops the operation before the next track. Files that
/// have already been modified remain modified.
pub async fn export_cues_and_loops_to_file_tags(
    executor: impl SqliteExecutor<'_>,
    resolver: &TrackFileResolver,
    dry_run: bool,
    write_mode: FileWriteMode,
    abort: &AtomicBool,
) -> sqlx::Result<SyncCuesAndLoopsSummary> {
    let rows = TrackRow::fetch_all(executor).await?;
    let mut summary = SyncCuesAndLoopsSummary::default();
    for row in rows {
        if is_aborted(abort, &mut summary) {
            break;
        }
        let Some(file_path) = summary.resolve_file_path(resolver, &row) else {
            continue;
        };
        let result = block_in_place(|| export_track(&row, &file_path, dry_run, write_mode));
        summary.add(row.id, &file_path, result);
    }
    Ok(summary)
}

fn export_track(
    row: &TrackRow,
    file_path: &Path,
    dry_run: bool,
    write_mode: FileWriteMode,
) -> anyhow::Result<Outcome> {
    let Some(cues_and_loops) = row.decode().context("decode database")? else {
        log::debug!("Skipping track {track_id}: Not analyzed", track_id = row.id);
        return Ok(Outcome::Skipped);
    };
    let sample_rate = row.sample_rate();
    verify_restorable(&cues_and_loops, sample_rate)?;
    let update_comment = |comment: Option<&str>| {
        cues_and_loops.update_gigtags_in_text(comment.unwrap_or_default(), sample_rate)
    };
    let updated = if dry_run {
        let old_comment = read_audio_file_comment(file_path)?;
        let new_comment = update_comment(old_comment.as_deref())?;
        old_comment.as_deref() != Some(new_comment.as_str())
    } else {
        update_audio_file_comment(file_path, write_mode, update_comment)?
    };
    if updated {
        log::debug!(
            "Exported to file \"{file_path}\" of track {track_id}",
            file_path = file_path.display(),
            track_id = row.id
        );
        Ok(Outcome::Updated)
    } else {
        Ok(Outcome::Unchanged)
    }
}

/// Restores quick cues, main cue, and loops in the database from
/// the comment of the audio files.
///
/// Replaces all quick cues, the main cue, and all loops of tracks with
/// tags of facet [`crate::GIGTAG_FACET`] in the comment of their audio file.
/// Tracks without those tags are not modified.
///
/// Tracks that have not been analyzed yet are skipped.
///
/// All tracks are restored in a single transaction. With `dry_run` the
/// database is not modified.
///
/// Setting `abort` stops the operation before the next track, but only after
/// pending file reads have finished. The database is not modified if the
/// returned summary indicates that the operation has been aborted.
pub async fn restore_cues_and_loops_from_file_tags(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    dry_run: bool,
    abort: &AtomicBool,
) -> sqlx::Result<SyncCuesAndLoopsSummary> {
    let mut tx = pool.begin().await?;
    // All rows must be fetched in advance before modifying the database.
    let rows = TrackRow::fetch_all(&mut *tx).await?;
    let mut summary = SyncCuesAndLoopsSummary::default();
    'chunks: for rows in rows.chunks(RESTORE_CHUNK_SIZE) {
        if is_aborted(abort, &mut summary) {
            break;
        }
        let files = rows
            .iter()
            .filter_map(|row| Some((row, summary.resolve_file_path(resolver, row)?)))
            .collect::<Vec<_>>();
        let prepared = block_in_place(|| {
            read_files_concurrently(&files, |(row, file_path)| {
                prepare_restore_track(row, file_path)
            })
        });
        for ((row, file_path), prepared) in files.into_iter().zip(prepared) {
            if is_aborted(abort, &mut summary) {
                break 'chunks;
            }
            let result = match prepared {
                Ok(Some(cues_and_loops)) => {
                    restore_track(&mut tx, row, &cues_and_loops, dry_run).await
                }
                Ok(None) => Ok(Outcome::Skipped),
                Err(err) => Err(err),
            };
            summary.add(row.id, &file_path, result);
        }
    }
    if dry_run || summary.aborted {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(summary)
}

/// Reads and decodes the tags from the file.
///
/// Returns `Ok(None)` if the track should be skipped.
fn prepare_restore_track(row: &TrackRow, file_path: &Path) -> anyhow::Result<Option<CuesAndLoops>> {
    let Some(comment) = read_audio_file_comment(file_path)? else {
        log::debug!("Skipping track {track_id}: No comment", track_id = row.id);
        return Ok(None);
    };
    let Some(cues_and_loops) =
        CuesAndLoops::from_gigtags_in_text(&comment).context("decode tags")?
    else {
        log::debug!("Skipping track {track_id}: No tags", track_id = row.id);
        return Ok(None);
    };
    if !row.is_analyzed() {
        log::warn!(
            "Skipping track {track_id} with file \"{file_path}\": Not analyzed",
            track_id = row.id,
            file_path = file_path.display()
        );
        return Ok(None);
    }
    Ok(Some(cues_and_loops))
}

async fn restore_track(
    connection: &mut SqliteConnection,
    row: &TrackRow,
    cues_and_loops: &CuesAndLoops,
    dry_run: bool,
) -> anyhow::Result<Outcome> {
    // Overwrite undecodable data.
    let current = row.decode().ok().flatten();
    if current.as_ref() == Some(cues_and_loops) {
        return Ok(Outcome::Unchanged);
    }
    let columns = cues_and_loops.encode()?;
    if !dry_run {
        let updated = PerformanceData::update_cues_and_loops(connection, row.id, &columns)
            .await
            .context("update database")?;
        ensure!(updated, "not found");
    }
    log::debug!("Restored track {track_id}", track_id = row.id);
    Ok(Outcome::Updated)
}
