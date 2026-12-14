// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Relocating missing track files by matching the metadata of
//! audio files that are not referenced by the database yet.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail, ensure};
use futures_util::TryStreamExt as _;
use lofty::{
    config::{ParseOptions, ParsingMode},
    file::{AudioFile as _, TaggedFileExt as _},
    probe::Probe,
    tag::{Accessor as _, ItemKey},
};
use sqlx::SqlitePool;
use tokio::task::block_in_place;

use crate::{
    TEMP_FILE_SUFFIX, Track, TrackFileResolver, TrackId,
    audio_file_comment::MAX_JUNK_BYTES,
    batch::{TrackFileIssue, TrackFileIssueItem, find_track_file_issues},
    track_matching::{MatchOutcome, MatchThresholds, MetadataIndex, TrackMetadata, track_metadata},
};

/// File extensions of audio files, lowercase.
const AUDIO_FILE_EXTENSIONS: &[&str] = &[
    "aac", "aif", "aiff", "alac", "flac", "m4a", "mp3", "mp4", "ogg", "opus", "wav",
];

/// Thresholds for accepting a file as the replacement of a missing track.
///
/// Stricter than for pairing playlist entries, because moving a track to
/// the file of a different version would go unnoticed.
pub const RELOCATION_MATCH_THRESHOLDS: MatchThresholds = MatchThresholds {
    accept: 0.95,
    margin: 0.05,
    candidate: 0.6,
};

/// A track whose file is missing.
#[derive(Debug, Clone)]
pub struct MissingTrack {
    pub id: TrackId,

    /// The track path in the database.
    pub path: String,

    pub artist: Option<String>,
    pub title: Option<String>,
}

/// An audio file that is not referenced by the database.
#[derive(Debug, Clone)]
pub struct RelocationFile {
    pub file_path: PathBuf,

    /// The track path in the database after relocation.
    pub track_path: String,

    pub file_bytes: u64,

    pub artist: Option<String>,
    pub title: Option<String>,

    /// Duration in seconds.
    pub duration_secs: Option<f64>,
}

/// How a missing track has been relocated.
#[derive(Debug, Clone)]
pub enum RelocationOutcome {
    /// The track has been relocated to the file, unless in a dry run.
    Relocated { file: RelocationFile, score: f64 },

    /// The file also matches other missing tracks.
    ///
    /// None of them is relocated.
    Conflict {
        file: RelocationFile,
        score: f64,
        other_track_ids: Vec<TrackId>,
    },

    /// Multiple files with similar scores, best first.
    Ambiguous {
        candidates: Vec<(RelocationFile, f64)>,
    },

    /// No suitable file.
    Unmatched,

    /// The metadata of the track is insufficient for matching.
    Unmatchable,
}

#[derive(Debug, Clone)]
pub struct RelocatedTrack {
    pub track: MissingTrack,
    pub outcome: RelocationOutcome,
}

#[derive(Debug, Default)]
pub struct RelocateMissingTracksSummary {
    /// All missing tracks with their outcome.
    pub tracks: Vec<RelocatedTrack>,

    /// Number of audio files that are not referenced by the database.
    pub unreferenced_file_count: usize,

    /// Number of audio files whose tags could not be read.
    pub unreadable_file_count: usize,
}

impl RelocateMissingTracksSummary {
    /// Number of relocated tracks.
    #[must_use]
    pub fn relocated_count(&self) -> usize {
        self.tracks
            .iter()
            .filter(|track| matches!(track.outcome, RelocationOutcome::Relocated { .. }))
            .count()
    }
}

/// Relocates missing track files.
///
/// Missing tracks are matched by their metadata against audio files in the
/// base directory and its subdirectories that are not referenced by any
/// track. Files that are already referenced are never used, even if they
/// match better. See [`RELOCATION_MATCH_THRESHOLDS`] for the thresholds.
/// Only unambiguous matches are relocated, and only if no other missing
/// track matches the same file. The path, file name, file type, and file
/// size of relocated tracks are updated in a single transaction.
///
/// The database is not modified in a dry run.
pub async fn relocate_missing_tracks(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    base_dir: &Path,
    thresholds: &MatchThresholds,
    dry_run: bool,
) -> anyhow::Result<RelocateMissingTracksSummary> {
    let missing = find_missing_tracks(pool, resolver).await?;
    log::info!("Found {count} missing track file(s)", count = missing.len());
    if missing.is_empty() {
        return Ok(RelocateMissingTracksSummary::default());
    }
    let referenced_paths =
        sqlx::query_scalar::<_, String>(r#"SELECT "path" FROM "Track" WHERE "path" IS NOT NULL"#)
            .fetch(pool)
            .try_collect::<HashSet<_>>()
            .await?;
    let FileScan {
        files,
        metadata,
        unreadable_count,
    } = block_in_place(|| scan_unreferenced_files(resolver, base_dir, &referenced_paths))?;
    log::info!(
        "Found {count} audio file(s) that are not referenced by the database",
        count = files.len()
    );
    let index = MetadataIndex::new(metadata);
    let mut matched = missing
        .into_iter()
        .map(|(track, metadata)| {
            let outcome = if metadata.is_matchable() {
                index.find(&metadata, thresholds)
            } else {
                // Distinguished from unmatched tracks below.
                MatchOutcome::Unmatched
            };
            (track, metadata.is_matchable(), outcome)
        })
        .collect::<Vec<_>>();
    // Files that are matched by multiple tracks.
    let mut tracks_by_file = HashMap::<usize, Vec<TrackId>>::new();
    for (track, _, outcome) in &matched {
        if let MatchOutcome::Matched { index, .. } = outcome {
            tracks_by_file.entry(*index).or_default().push(track.id);
        }
    }
    let tracks = matched
        .drain(..)
        .map(|(track, is_matchable, outcome)| {
            let outcome = match outcome {
                MatchOutcome::Matched { index, score } => {
                    let other_track_ids = tracks_by_file[&index]
                        .iter()
                        .copied()
                        .filter(|id| *id != track.id)
                        .collect::<Vec<_>>();
                    let file = files[index].clone();
                    if other_track_ids.is_empty() {
                        RelocationOutcome::Relocated {
                            file,
                            score: score.score,
                        }
                    } else {
                        RelocationOutcome::Conflict {
                            file,
                            score: score.score,
                            other_track_ids,
                        }
                    }
                }
                MatchOutcome::Ambiguous { candidates } => RelocationOutcome::Ambiguous {
                    candidates: candidates
                        .into_iter()
                        .map(|(index, score)| (files[index].clone(), score.score))
                        .collect(),
                },
                MatchOutcome::Unmatched if is_matchable => RelocationOutcome::Unmatched,
                MatchOutcome::Unmatched => RelocationOutcome::Unmatchable,
            };
            RelocatedTrack { track, outcome }
        })
        .collect::<Vec<_>>();
    let summary = RelocateMissingTracksSummary {
        tracks,
        unreferenced_file_count: files.len(),
        unreadable_file_count: unreadable_count,
    };
    if !dry_run {
        update_track_paths(pool, &summary.tracks).await?;
    }
    Ok(summary)
}

/// Loads the missing tracks with their metadata for matching.
async fn find_missing_tracks(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
) -> anyhow::Result<Vec<(MissingTrack, TrackMetadata)>> {
    let missing_ids = find_track_file_issues(pool, resolver)
        .try_filter_map(|item| {
            let TrackFileIssueItem {
                db_id, file_issue, ..
            } = item;
            std::future::ready(Ok(
                matches!(file_issue, TrackFileIssue::FileMissing).then_some(db_id)
            ))
        })
        .try_collect::<Vec<_>>()
        .await?;
    let mut missing = Vec::with_capacity(missing_ids.len());
    for id in missing_ids {
        let Some(track) = Track::try_load(pool, id).await? else {
            // Deleted concurrently.
            continue;
        };
        let Some(path) = track.path else {
            continue;
        };
        // Engine DJ uses the file name as title if the file has no title.
        let title = track.title.clone().or_else(|| {
            track
                .filename
                .as_deref()
                .map(|file_name| file_stem(Path::new(file_name)))
        });
        #[expect(clippy::cast_precision_loss, reason = "durations are small")]
        let metadata = track_metadata(
            title.as_deref(),
            track.artist.as_deref(),
            track.album.as_deref(),
            track.remixer.as_deref(),
            track.length.map(|length| length as f64),
        );
        missing.push((
            MissingTrack {
                id,
                path,
                artist: track.artist,
                title: track.title,
            },
            metadata,
        ));
    }
    Ok(missing)
}

struct FileScan {
    files: Vec<RelocationFile>,
    metadata: Vec<TrackMetadata>,
    unreadable_count: usize,
}

/// Reads the metadata of all audio files that are not referenced.
///
/// Blocking file I/O.
fn scan_unreferenced_files(
    resolver: &TrackFileResolver,
    base_dir: &Path,
    referenced_paths: &HashSet<String>,
) -> anyhow::Result<FileScan> {
    ensure!(
        base_dir.is_dir(),
        "base directory \"{}\" not found",
        base_dir.display()
    );
    // Fail early instead of skipping all files.
    if let Err(err) = resolver.track_path(&base_dir.join("_")) {
        log::debug!("Unresolvable file in base directory: {err:#}");
        bail!(
            "files in base directory \"{}\" cannot be referenced by the database",
            base_dir.display()
        );
    }
    log::info!(
        "Searching audio files in directory \"{}\"",
        base_dir.display()
    );
    let mut file_paths = Vec::new();
    collect_audio_files(base_dir, &mut file_paths)
        .with_context(|| format!("base directory \"{}\"", base_dir.display()))?;
    let mut scan = FileScan {
        files: Vec::new(),
        metadata: Vec::new(),
        unreadable_count: 0,
    };
    for file_path in file_paths {
        let track_path = match resolver.track_path(&file_path) {
            Ok(track_path) => track_path.into_string(),
            Err(err) => {
                log::debug!("Skipping file \"{}\": {err:#}", file_path.display());
                continue;
            }
        };
        if referenced_paths.contains(&track_path) {
            continue;
        }
        log::debug!("Reading tags of file \"{}\"", file_path.display());
        let (file, metadata) = match read_file(file_path.clone(), track_path) {
            Ok(ok) => ok,
            Err(err) => {
                log::warn!(
                    "Failed to read tags of file \"{}\": {err:#}",
                    file_path.display()
                );
                scan.unreadable_count += 1;
                continue;
            }
        };
        scan.files.push(file);
        scan.metadata.push(metadata);
    }
    Ok(scan)
}

/// Collects the paths of all audio files in a directory recursively.
///
/// Symbolic links to files are followed, but not to directories.
fn collect_audio_files(dir: &Path, file_paths: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            log::debug!("Skipping non-UTF-8 path \"{}\"", path.display());
            continue;
        };
        // Hidden files, e.g. AppleDouble files "._*" and temporary files.
        if file_name.starts_with('.') || file_name.ends_with(TEMP_FILE_SUFFIX) {
            continue;
        }
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_audio_files(&path, file_paths)?;
            continue;
        }
        let is_file = file_type.is_file()
            || (file_type.is_symlink() && fs::metadata(&path).is_ok_and(|meta| meta.is_file()));
        if is_file && is_audio_file(&path) {
            file_paths.push(path);
        }
    }
    Ok(())
}

fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            AUDIO_FILE_EXTENSIONS
                .iter()
                .any(|audio| extension.eq_ignore_ascii_case(audio))
        })
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned())
}

/// Reads the tags and properties of an audio file.
fn read_file(
    file_path: PathBuf,
    track_path: String,
) -> anyhow::Result<(RelocationFile, TrackMetadata)> {
    let file_bytes = fs::metadata(&file_path).context("metadata")?.len();
    let options = ParseOptions::new()
        .read_cover_art(false)
        .parsing_mode(ParsingMode::Relaxed)
        .max_junk_bytes(MAX_JUNK_BYTES);
    let tagged_file = Probe::open(&file_path)
        .context("open file")?
        .options(options)
        .guess_file_type()
        .context("guess file type")?
        .read()
        .context("read tags")?;
    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());
    let tag_string = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    };
    let title = tag
        .and_then(|tag| tag_string(tag.title().as_deref()))
        // Engine DJ uses the file name as title if the file has no title.
        .or_else(|| Some(file_stem(&file_path)));
    let artist = tag.and_then(|tag| tag_string(tag.artist().as_deref()));
    let album = tag.and_then(|tag| tag_string(tag.album().as_deref()));
    let remixer = tag.and_then(|tag| tag_string(tag.get_string(ItemKey::Remixer)));
    let duration_secs =
        Some(tagged_file.properties().duration().as_secs_f64()).filter(|secs| *secs > 0.0);
    let metadata = track_metadata(
        title.as_deref(),
        artist.as_deref(),
        album.as_deref(),
        remixer.as_deref(),
        duration_secs,
    );
    let file = RelocationFile {
        file_path,
        track_path,
        file_bytes,
        artist,
        title,
        duration_secs,
    };
    Ok((file, metadata))
}

/// Updates the file of all relocated tracks in a single transaction.
async fn update_track_paths(pool: &SqlitePool, tracks: &[RelocatedTrack]) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    for RelocatedTrack { track, outcome } in tracks {
        let RelocationOutcome::Relocated { file, .. } = outcome else {
            continue;
        };
        let file_name = file
            .file_path
            .file_name()
            .map(|file_name| file_name.to_string_lossy().into_owned());
        let file_type = file
            .file_path
            .extension()
            .map(|extension| extension.to_string_lossy().to_lowercase());
        let file_bytes = i64::try_from(file.file_bytes).context("file size")?;
        // The path must not have been modified concurrently.
        let result = sqlx::query(
            r#"UPDATE "Track" SET "path"=?1,"filename"=?2,"fileType"=?3,"fileBytes"=?4 WHERE "id"=?5 AND "path"=?6"#,
        )
        .bind(&file.track_path)
        .bind(file_name)
        .bind(file_type)
        .bind(file_bytes)
        .bind(track.id)
        .bind(&track.path)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("update path of track {id}", id = track.id))?;
        ensure!(
            result.rows_affected() == 1,
            "path of track {id} has been modified concurrently",
            id = track.id
        );
    }
    tx.commit().await?;
    Ok(())
}
