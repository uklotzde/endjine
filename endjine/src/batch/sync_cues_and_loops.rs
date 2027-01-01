// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Synchronize quick cues, main cue, and loops with the comment of audio files.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context as _, anyhow, ensure};
use sqlx::{FromRow, SqliteExecutor, SqlitePool};
use tokio::task::block_in_place;

use super::map_concurrently;
use crate::{
    CuesAndLoops, CuesAndLoopsColumns, FileWriteMode, PerformanceData, RunMode, TrackFileResolver,
    TrackId, audio_file_comment::verify_audio_file_tag, database::begin_exclusive_unless_dry_run,
    decode_track_data_sample_rate, read_audio_file_comment, update_audio_file_comment,
};

/// Number of files that are read concurrently in advance.
///
/// Limits the delay for aborting the operation.
const CHUNK_SIZE: usize = 64;

/// How to export cues and loops into file tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    /// Only report what would be changed without modifying any files.
    ///
    /// Files with tags that could not be written back losslessly are
    /// also counted as failed.
    DryRun,

    /// Modify the files.
    Apply { write_mode: FileWriteMode },
}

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

    /// Decodes the sample rate to which the sample offsets refer.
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

/// Result of comparing the data in the database with the tags in the file.
enum Prepared<U> {
    /// Nothing needs to be modified.
    Finished(Outcome),
    /// Pending update.
    Update(U),
}

/// Reads and compares the files of multiple tracks concurrently.
///
/// Tracks whose path cannot be resolved are only counted as failed. Blocks the
/// current thread.
fn prepare_chunk<'a, U: Send>(
    rows: &'a [TrackRow],
    resolver: &TrackFileResolver,
    summary: &mut SyncCuesAndLoopsSummary,
    prepare: impl Fn(&TrackRow, &Path) -> anyhow::Result<Prepared<U>> + Sync,
) -> Vec<(&'a TrackRow, PathBuf, anyhow::Result<Prepared<U>>)> {
    let files = rows
        .iter()
        .filter_map(|row| Some((row, summary.resolve_file_path(resolver, row)?)))
        .collect::<Vec<_>>();
    let prepared =
        block_in_place(|| map_concurrently(&files, |(row, file_path)| prepare(row, file_path)));
    files
        .into_iter()
        .zip(prepared)
        .map(|((row, file_path), prepared)| (row, file_path, prepared))
        .collect()
}

/// Ensures that the data could be written back losslessly into the database.
///
/// Restoring from the tags is verified by [`CuesAndLoops::to_gigtags()`].
fn verify_columns(cues_and_loops: &CuesAndLoops) -> anyhow::Result<()> {
    let columns = cues_and_loops.encode()?;
    let decoded = CuesAndLoops::decode(
        &columns.quick_cues,
        &columns.loops,
        Some(columns.active_on_load_loops),
    )?;
    ensure!(
        decoded == *cues_and_loops,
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
/// Setting `abort` stops the operation before the next track, but only after
/// pending file reads have finished. Files that have already been modified
/// remain modified.
pub async fn export_cues_and_loops_to_file_tags(
    executor: impl SqliteExecutor<'_>,
    resolver: &TrackFileResolver,
    export_mode: ExportMode,
    abort: &AtomicBool,
) -> sqlx::Result<SyncCuesAndLoopsSummary> {
    let rows = TrackRow::fetch_all(executor).await?;
    let prepare = |row: &TrackRow, file_path: &Path| {
        let prepared = prepare_export(row, file_path)?;
        if export_mode == ExportMode::DryRun && matches!(prepared, Prepared::Update(_)) {
            // Otherwise verified when writing the file.
            verify_audio_file_tag(file_path)?;
        }
        Ok(prepared)
    };
    let mut summary = SyncCuesAndLoopsSummary::default();
    'chunks: for rows in rows.chunks(CHUNK_SIZE) {
        if is_aborted(abort, &mut summary) {
            break;
        }
        // Most files are usually up to date and only need to be read.
        for (row, file_path, prepared) in prepare_chunk(rows, resolver, &mut summary, prepare) {
            if is_aborted(abort, &mut summary) {
                break 'chunks;
            }
            let result = prepared.and_then(|prepared| match prepared {
                Prepared::Finished(outcome) => Ok(outcome),
                Prepared::Update(update) => match export_mode {
                    ExportMode::DryRun => Ok(Outcome::Updated),
                    ExportMode::Apply { write_mode } => {
                        block_in_place(|| update.write(&file_path, write_mode))
                    }
                },
            });
            if matches!(result, Ok(Outcome::Updated)) {
                log::debug!(
                    "Exported to file \"{file_path}\" of track {track_id}",
                    file_path = file_path.display(),
                    track_id = row.id
                );
            }
            summary.add(row.id, &file_path, result);
        }
    }
    Ok(summary)
}

/// Pending update of the comment of an audio file.
struct CommentUpdate {
    cues_and_loops: CuesAndLoops,
    sample_rate: Option<f64>,
}

impl CommentUpdate {
    fn new_comment(&self, old_comment: Option<&str>) -> anyhow::Result<String> {
        self.cues_and_loops
            .update_gigtags_in_text(old_comment.unwrap_or_default(), self.sample_rate)
    }

    fn write(&self, file_path: &Path, write_mode: FileWriteMode) -> anyhow::Result<Outcome> {
        let updated =
            update_audio_file_comment(file_path, write_mode, |comment| self.new_comment(comment))?;
        Ok(if updated {
            Outcome::Updated
        } else {
            Outcome::Unchanged
        })
    }
}

/// Checks if the comment of an audio file needs to be updated.
///
/// Only reads the file.
fn prepare_export(row: &TrackRow, file_path: &Path) -> anyhow::Result<Prepared<CommentUpdate>> {
    let Some(cues_and_loops) = row.decode().context("decode database")? else {
        log::debug!("Skipping track {track_id}: Not analyzed", track_id = row.id);
        return Ok(Prepared::Finished(Outcome::Skipped));
    };
    verify_columns(&cues_and_loops)?;
    let update = CommentUpdate {
        cues_and_loops,
        sample_rate: row.sample_rate(),
    };
    let old_comment = read_audio_file_comment(file_path)?;
    let new_comment = update.new_comment(old_comment.as_deref())?;
    if old_comment.as_deref() == Some(new_comment.as_str()) {
        Ok(Prepared::Finished(Outcome::Unchanged))
    } else {
        Ok(Prepared::Update(update))
    }
}

/// Restores quick cues, main cue, and loops in the database from
/// the comment of the audio files.
///
/// Replaces all quick cues, the main cue, and all loops of tracks with
/// tags of facet [`crate::GIGTAG_FACET`] in the comment of their audio file.
/// Tracks without those tags are not modified.
///
/// The positions are converted if the sample rate of the audio file has
/// changed since exporting the tags.
///
/// Tracks that have not been analyzed yet are skipped.
///
/// All tracks are restored in a single, exclusive transaction. Engine DJ
/// must be closed. The database is backed up before reading any files, i.e.
/// even if no track needs to be restored. Database errors abort the operation without modifying
/// the database, while tracks with unreadable files or invalid tags are only
/// counted as failed.
///
/// Setting `abort` stops the operation before the next track, but only after
/// pending file reads have finished. The database is not modified if the
/// returned summary indicates that the operation has been aborted.
pub async fn restore_cues_and_loops_from_file_tags(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    run_mode: &RunMode,
    abort: &AtomicBool,
) -> anyhow::Result<SyncCuesAndLoopsSummary> {
    let dry_run = run_mode.is_dry_run();
    let mut tx = begin_exclusive_unless_dry_run(pool, run_mode).await?;
    // All rows must be fetched in advance before modifying the database.
    let rows = TrackRow::fetch_all(&mut *tx).await?;
    let mut summary = SyncCuesAndLoopsSummary::default();
    'chunks: for rows in rows.chunks(CHUNK_SIZE) {
        if is_aborted(abort, &mut summary) {
            break;
        }
        for (row, file_path, prepared) in
            prepare_chunk(rows, resolver, &mut summary, prepare_restore)
        {
            if is_aborted(abort, &mut summary) {
                break 'chunks;
            }
            let result = match prepared {
                Ok(Prepared::Finished(outcome)) => Ok(outcome),
                Ok(Prepared::Update(_)) if dry_run => Ok(Outcome::Updated),
                Ok(Prepared::Update(columns)) => {
                    PerformanceData::update_cues_and_loops(&mut *tx, row.id, &columns)
                        .await
                        .with_context(|| format!("update track {track_id}", track_id = row.id))?
                        .then_some(Outcome::Updated)
                        .ok_or_else(|| anyhow!("not found"))
                }
                Err(err) => Err(err),
            };
            if matches!(result, Ok(Outcome::Updated)) {
                log::debug!("Restored track {track_id}", track_id = row.id);
            }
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

/// Checks if the database needs to be updated from the tags in the file.
///
/// Only reads the file.
fn prepare_restore(
    row: &TrackRow,
    file_path: &Path,
) -> anyhow::Result<Prepared<CuesAndLoopsColumns>> {
    let Some(comment) = read_audio_file_comment(file_path)? else {
        log::debug!("Skipping track {track_id}: No comment", track_id = row.id);
        return Ok(Prepared::Finished(Outcome::Skipped));
    };
    let Some(cues_and_loops) =
        CuesAndLoops::from_gigtags_in_text(&comment, row.sample_rate()).context("decode tags")?
    else {
        log::debug!("Skipping track {track_id}: No tags", track_id = row.id);
        return Ok(Prepared::Finished(Outcome::Skipped));
    };
    if !row.is_analyzed() {
        log::warn!(
            "Skipping track {track_id} with file \"{file_path}\": Not analyzed",
            track_id = row.id,
            file_path = file_path.display()
        );
        return Ok(Prepared::Finished(Outcome::Skipped));
    }
    // Overwrite undecodable data.
    let current = row.decode().ok().flatten();
    if current.as_ref() == Some(&cues_and_loops) {
        return Ok(Prepared::Finished(Outcome::Unchanged));
    }
    cues_and_loops.encode().map(Prepared::Update)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{
        Loop, MainCue, QuickCue, SLOT_COUNT,
        audio_file_comment::tests::{flac_file, flac_file_with_invalid_cover_art},
        performance::q_compress,
        test_db::{empty_database, execute, insert_track},
        test_dir::TestDir,
        test_path::library_path,
    };

    use super::*;

    fn cues_and_loops() -> CuesAndLoops {
        CuesAndLoops {
            quick_cues: vec![QuickCue::EMPTY; SLOT_COUNT],
            main_cue: MainCue {
                adjusted_sample_offset: 1000.0,
                is_adjusted: true,
                default_sample_offset: 0.0,
            },
            loops: vec![Loop::EMPTY; SLOT_COUNT],
            active_on_load_loops: 0,
        }
    }

    async fn insert_performance_data(
        pool: &SqlitePool,
        track_id: i64,
        track_data: Option<&[u8]>,
        columns: &CuesAndLoopsColumns,
    ) {
        let CuesAndLoopsColumns {
            quick_cues,
            loops,
            active_on_load_loops,
        } = columns;
        sqlx::query(
            r#"INSERT OR REPLACE INTO "PerformanceData" ("trackId","trackData","quickCues","loops","activeOnLoadLoops") VALUES (?1,?2,?3,?4,?5)"#,
        )
        .bind(track_id)
        .bind(track_data)
        .bind(quick_cues)
        .bind(loops)
        .bind(active_on_load_loops)
        .execute(pool)
        .await
        .unwrap();
    }

    const APPLY: ExportMode = ExportMode::Apply {
        write_mode: FileWriteMode::CopyAndReplace,
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn export_only_outdated_files() {
        let dir = TestDir::new("export");
        fs::create_dir_all(dir.join("Music")).unwrap();
        let file_path = dir.join("Music").join("a.flac");
        fs::write(&file_path, flac_file(&["COMMENT=text"])).unwrap();
        let resolver = TrackFileResolver::new(library_path(&dir));
        let pool = empty_database().await;
        let cues_and_loops = cues_and_loops();
        let columns = cues_and_loops.encode().unwrap();
        // Up to date after the first export, missing file, not analyzed.
        for (id, path, is_analyzed) in [
            (1, "../Music/a.flac", true),
            (2, "../Music/missing.flac", true),
            (3, "../Music/b.flac", false),
        ] {
            insert_track(&pool, id, path).await;
            insert_performance_data(&pool, id, is_analyzed.then_some(&[0]), &columns).await;
        }
        let export = async |export_mode, abort| {
            export_cues_and_loops_to_file_tags(
                &pool,
                &resolver,
                export_mode,
                &AtomicBool::new(abort),
            )
            .await
            .unwrap()
        };
        let read_comment = || read_audio_file_comment(&file_path).unwrap().unwrap();
        let outdated = SyncCuesAndLoopsSummary {
            updated: 1,
            skipped: 1,
            failed: 1,
            ..Default::default()
        };

        assert!(export(APPLY, true).await.aborted);
        assert_eq!(export(ExportMode::DryRun, false).await, outdated);
        assert_eq!(read_comment(), "text");

        assert_eq!(export(APPLY, false).await, outdated);
        let comment = read_comment();
        assert_ne!(comment, "text");

        let up_to_date = SyncCuesAndLoopsSummary {
            updated: 0,
            unchanged: 1,
            ..outdated
        };
        assert_eq!(export(APPLY, false).await, up_to_date);
        assert_eq!(read_comment(), comment);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dry_run_of_export_reports_unwritable_files() {
        let dir = TestDir::new("export-unwritable");
        let file_path = dir.join("a.flac");
        let resolver = TrackFileResolver::new(library_path(&dir));
        let pool = empty_database().await;
        let cues_and_loops = cues_and_loops();
        insert_track(&pool, 1, "../a.flac").await;
        insert_performance_data(&pool, 1, Some(&[0]), &cues_and_loops.encode().unwrap()).await;
        let up_to_date = cues_and_loops.update_gigtags_in_text("", None).unwrap();
        // Unwritable files only fail if they need to be updated.
        for (comment, unchanged, failed) in [("outdated", 0, 1), (up_to_date.as_str(), 1, 0)] {
            let contents = flac_file_with_invalid_cover_art(&[&format!("COMMENT={comment}")]);
            fs::write(&file_path, &contents).unwrap();
            for export_mode in [ExportMode::DryRun, APPLY] {
                let summary = export_cues_and_loops_to_file_tags(
                    &pool,
                    &resolver,
                    export_mode,
                    &AtomicBool::new(false),
                )
                .await
                .unwrap();
                assert_eq!(
                    summary,
                    SyncCuesAndLoopsSummary {
                        unchanged,
                        failed,
                        ..Default::default()
                    },
                    "{comment} {export_mode:?}"
                );
                assert_eq!(fs::read(&file_path).unwrap(), contents);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restore_into_file_with_other_sample_rate() {
        let dir = TestDir::new("restore-sample-rate");
        let resolver = TrackFileResolver::new(library_path(&dir));
        let pool = empty_database().await;
        let track_data = |sample_rate| q_compress(&f64::to_be_bytes(sample_rate)).unwrap();
        let mut cues_and_loops = cues_and_loops();
        cues_and_loops.quick_cues[0].sample_offset = 2_646_000.0;
        let columns = cues_and_loops.encode().unwrap();
        fs::write(dir.join("a.flac"), flac_file(&[])).unwrap();
        insert_track(&pool, 1, "../a.flac").await;
        insert_performance_data(&pool, 1, Some(&track_data(44_100.0)), &columns).await;
        let abort = AtomicBool::new(false);
        let summary = export_cues_and_loops_to_file_tags(&pool, &resolver, APPLY, &abort)
            .await
            .unwrap();
        assert_eq!(summary.updated, 1);

        // The file has been replaced and analyzed again.
        insert_performance_data(&pool, 1, Some(&track_data(48_000.0)), &columns).await;
        let apply = RunMode::Apply {
            backup_file_path: None,
        };
        for (updated, unchanged) in [(1, 0), (0, 1)] {
            let summary = restore_cues_and_loops_from_file_tags(&pool, &resolver, &apply, &abort)
                .await
                .unwrap();
            assert_eq!(
                summary,
                SyncCuesAndLoopsSummary {
                    updated,
                    unchanged,
                    ..Default::default()
                }
            );
            let rows = TrackRow::fetch_all(&pool).await.unwrap();
            let restored = rows[0].decode().unwrap().unwrap();
            assert_eq!(restored.quick_cues[0].sample_offset, 2_880_000.0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restore_rolls_back_after_database_error() {
        let dir = TestDir::new("restore");
        let resolver = TrackFileResolver::new(library_path(&dir));
        let pool = empty_database().await;
        let mut cues_and_loops = cues_and_loops();
        let comment = cues_and_loops.update_gigtags_in_text("", None).unwrap();
        // The database differs from the tags.
        cues_and_loops.main_cue.adjusted_sample_offset = 2000.0;
        let columns = cues_and_loops.encode().unwrap();
        for id in [1, 2] {
            fs::write(
                dir.join(format!("{id}.flac")),
                flac_file(&[&format!("COMMENT={comment}")]),
            )
            .unwrap();
            insert_track(&pool, id, &format!("../{id}.flac")).await;
            insert_performance_data(&pool, id, Some(&[0]), &columns).await;
        }
        let apply = RunMode::Apply {
            backup_file_path: None,
        };
        let restore = async || {
            restore_cues_and_loops_from_file_tags(&pool, &resolver, &apply, &AtomicBool::new(false))
                .await
        };

        execute(
            &pool,
            r#"CREATE TRIGGER "fail" BEFORE UPDATE ON "PerformanceData" WHEN NEW."trackId"=2 BEGIN SELECT RAISE(ABORT,'fail'); END"#,
        )
        .await;
        assert!(restore().await.is_err());
        execute(&pool, r#"DROP TRIGGER "fail""#).await;

        // The first track has not been modified before.
        let updated = |updated, unchanged| SyncCuesAndLoopsSummary {
            updated,
            unchanged,
            ..Default::default()
        };
        assert_eq!(restore().await.unwrap(), updated(2, 0));
        assert_eq!(restore().await.unwrap(), updated(0, 2));
    }
}
