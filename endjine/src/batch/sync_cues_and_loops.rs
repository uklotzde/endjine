// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Synchronize quick cues, main cue, and loops with the comment of audio files.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context as _, anyhow, ensure};
use sqlx::{FromRow, SqliteConnection, SqliteExecutor, SqlitePool};
use tokio::task::block_in_place;

use super::map_concurrently;
use crate::{
    CuesAndLoops, FileWriteMode, PerformanceData, TrackFileResolver, TrackId,
    database::begin_exclusive, decode_track_data_sample_rate, read_audio_file_comment,
    update_audio_file_comment,
};

/// Number of files that are read concurrently in advance.
///
/// Limits the delay for aborting the operation.
const CHUNK_SIZE: usize = 64;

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
/// With `dry_run` no files are modified. Otherwise files are modified
/// according to `write_mode`.
///
/// Setting `abort` stops the operation before the next track, but only after
/// pending file reads have finished. Files that have already been modified
/// remain modified.
pub async fn export_cues_and_loops_to_file_tags(
    executor: impl SqliteExecutor<'_>,
    resolver: &TrackFileResolver,
    dry_run: bool,
    write_mode: FileWriteMode,
    abort: &AtomicBool,
) -> sqlx::Result<SyncCuesAndLoopsSummary> {
    let rows = TrackRow::fetch_all(executor).await?;
    let mut summary = SyncCuesAndLoopsSummary::default();
    'chunks: for rows in rows.chunks(CHUNK_SIZE) {
        if is_aborted(abort, &mut summary) {
            break;
        }
        let files = rows
            .iter()
            .filter_map(|row| Some((row, summary.resolve_file_path(resolver, row)?)))
            .collect::<Vec<_>>();
        // Most files are usually up to date and only need to be read.
        let prepared = block_in_place(|| {
            map_concurrently(&files, |(row, file_path)| prepare_export(row, file_path))
        });
        for ((row, file_path), prepared) in files.iter().zip(prepared) {
            if is_aborted(abort, &mut summary) {
                break 'chunks;
            }
            let result = prepared.and_then(|prepared| match prepared {
                PreparedExport::Finished(outcome) => Ok(outcome),
                PreparedExport::Update(_) if dry_run => Ok(Outcome::Updated),
                PreparedExport::Update(update) => {
                    block_in_place(|| update.write(file_path, write_mode))
                }
            });
            if matches!(result, Ok(Outcome::Updated)) {
                log::debug!(
                    "Exported to file \"{file_path}\" of track {track_id}",
                    file_path = file_path.display(),
                    track_id = row.id
                );
            }
            summary.add(row.id, file_path, result);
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

enum PreparedExport {
    /// The file does not need to be modified.
    Finished(Outcome),
    Update(CommentUpdate),
}

/// Checks if the comment of an audio file needs to be updated.
///
/// Only reads the file.
fn prepare_export(row: &TrackRow, file_path: &Path) -> anyhow::Result<PreparedExport> {
    let Some(cues_and_loops) = row.decode().context("decode database")? else {
        log::debug!("Skipping track {track_id}: Not analyzed", track_id = row.id);
        return Ok(PreparedExport::Finished(Outcome::Skipped));
    };
    verify_columns(&cues_and_loops)?;
    let update = CommentUpdate {
        cues_and_loops,
        sample_rate: row.sample_rate(),
    };
    let old_comment = read_audio_file_comment(file_path)?;
    let new_comment = update.new_comment(old_comment.as_deref())?;
    if old_comment.as_deref() == Some(new_comment.as_str()) {
        Ok(PreparedExport::Finished(Outcome::Unchanged))
    } else {
        Ok(PreparedExport::Update(update))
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
/// All tracks are restored in a single, exclusive transaction. Engine DJ
/// must be closed. Database errors abort the operation without modifying
/// the database, while tracks with unreadable files or invalid tags are only
/// counted as failed. With `dry_run` the database is not modified.
///
/// Setting `abort` stops the operation before the next track, but only after
/// pending file reads have finished. The database is not modified if the
/// returned summary indicates that the operation has been aborted.
pub async fn restore_cues_and_loops_from_file_tags(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    dry_run: bool,
    abort: &AtomicBool,
) -> anyhow::Result<SyncCuesAndLoopsSummary> {
    let mut tx = if dry_run {
        // Deferred transaction that only acquires a shared lock for reading.
        pool.begin().await?
    } else {
        begin_exclusive(pool, None).await?
    };
    // All rows must be fetched in advance before modifying the database.
    let rows = TrackRow::fetch_all(&mut *tx).await?;
    let mut summary = SyncCuesAndLoopsSummary::default();
    'chunks: for rows in rows.chunks(CHUNK_SIZE) {
        if is_aborted(abort, &mut summary) {
            break;
        }
        let files = rows
            .iter()
            .filter_map(|row| Some((row, summary.resolve_file_path(resolver, row)?)))
            .collect::<Vec<_>>();
        let prepared = block_in_place(|| {
            map_concurrently(&files, |(row, file_path)| {
                prepare_restore_track(row, file_path)
            })
        });
        for ((row, file_path), prepared) in files.into_iter().zip(prepared) {
            if is_aborted(abort, &mut summary) {
                break 'chunks;
            }
            let result = match prepared {
                Ok(Some(cues_and_loops)) => restore_track(&mut tx, row, &cues_and_loops, dry_run)
                    .await
                    .with_context(|| format!("update track {track_id}", track_id = row.id))?,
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

/// Updates the database if the data differs.
///
/// Database errors are returned separately from errors that only affect this track.
async fn restore_track(
    connection: &mut SqliteConnection,
    row: &TrackRow,
    cues_and_loops: &CuesAndLoops,
    dry_run: bool,
) -> sqlx::Result<anyhow::Result<Outcome>> {
    // Overwrite undecodable data.
    let current = row.decode().ok().flatten();
    if current.as_ref() == Some(cues_and_loops) {
        return Ok(Ok(Outcome::Unchanged));
    }
    let columns = match cues_and_loops.encode() {
        Ok(columns) => columns,
        Err(err) => return Ok(Err(err)),
    };
    if !dry_run {
        let updated = PerformanceData::update_cues_and_loops(connection, row.id, &columns).await?;
        if !updated {
            return Ok(Err(anyhow!("not found")));
        }
    }
    log::debug!("Restored track {track_id}", track_id = row.id);
    Ok(Ok(Outcome::Updated))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{
        Loop, MainCue, QuickCue, SLOT_COUNT,
        audio_file_comment::tests::flac_file,
        test_db::{empty_database, execute, insert_track},
        test_dir::TestDir,
        tests::library_path,
    };

    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn export_only_outdated_files() {
        let dir = TestDir::new("export");
        fs::create_dir_all(dir.join("Music")).unwrap();
        let file_path = dir.join("Music").join("a.flac");
        fs::write(&file_path, flac_file(&["COMMENT=text"])).unwrap();
        let resolver = TrackFileResolver::new(library_path(&dir));
        let pool = empty_database().await;
        let cues_and_loops = CuesAndLoops {
            quick_cues: vec![QuickCue::EMPTY; SLOT_COUNT],
            main_cue: MainCue {
                adjusted_sample_offset: 1000.0,
                is_adjusted: true,
                default_sample_offset: 0.0,
            },
            loops: vec![Loop::EMPTY; SLOT_COUNT],
            active_on_load_loops: 0,
        };
        let columns = cues_and_loops.encode().unwrap();
        // Up to date after the first export, missing file, not analyzed.
        for (id, path, is_analyzed) in [
            (1, "../Music/a.flac", true),
            (2, "../Music/missing.flac", true),
            (3, "../Music/b.flac", false),
        ] {
            insert_track(&pool, id, path).await;
            sqlx::query(
                r#"INSERT OR REPLACE INTO "PerformanceData" ("trackId","trackData","quickCues","loops","activeOnLoadLoops") VALUES (?1,?2,?3,?4,?5)"#,
            )
            .bind(id)
            .bind(is_analyzed.then_some([0_u8].as_slice()))
            .bind(&columns.quick_cues)
            .bind(&columns.loops)
            .bind(columns.active_on_load_loops)
            .execute(&pool)
            .await
            .unwrap();
        }
        let export = async |dry_run, abort| {
            export_cues_and_loops_to_file_tags(
                &pool,
                &resolver,
                dry_run,
                FileWriteMode::default(),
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

        assert!(export(false, true).await.aborted);
        assert_eq!(export(true, false).await, outdated);
        assert_eq!(read_comment(), "text");

        assert_eq!(export(false, false).await, outdated);
        let comment = read_comment();
        assert_ne!(comment, "text");

        let up_to_date = SyncCuesAndLoopsSummary {
            updated: 0,
            unchanged: 1,
            ..outdated
        };
        assert_eq!(export(false, false).await, up_to_date);
        assert_eq!(read_comment(), comment);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restore_rolls_back_after_database_error() {
        let dir = TestDir::new("restore");
        let resolver = TrackFileResolver::new(library_path(&dir));
        let pool = empty_database().await;
        let mut cues_and_loops = CuesAndLoops {
            quick_cues: vec![QuickCue::EMPTY; SLOT_COUNT],
            main_cue: MainCue {
                adjusted_sample_offset: 1000.0,
                is_adjusted: true,
                default_sample_offset: 0.0,
            },
            loops: vec![Loop::EMPTY; SLOT_COUNT],
            active_on_load_loops: 0,
        };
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
            sqlx::query(
                r#"INSERT OR REPLACE INTO "PerformanceData" ("trackId","trackData","quickCues","loops","activeOnLoadLoops") VALUES (?1,?2,?3,?4,?5)"#,
            )
            .bind(id)
            .bind([0_u8].as_slice())
            .bind(&columns.quick_cues)
            .bind(&columns.loops)
            .bind(columns.active_on_load_loops)
            .execute(&pool)
            .await
            .unwrap();
        }
        let restore = async || {
            restore_cues_and_loops_from_file_tags(&pool, &resolver, false, &AtomicBool::new(false))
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
