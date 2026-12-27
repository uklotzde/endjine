// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Relocating missing track files by matching the metadata of
//! audio files that are not referenced by the database yet.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs::{self, File},
    future,
    io::{self, BufReader},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail, ensure};
use futures_util::TryStreamExt as _;
use lofty::{
    file::{AudioFile as _, TaggedFileExt as _},
    probe::Probe,
    tag::{Accessor as _, ItemKey},
};
use relative_path::RelativePath;
use sqlx::SqlitePool;
use tokio::task::block_in_place;
use unicode_normalization::UnicodeNormalization as _;

use super::map_concurrently;
use crate::{
    TEMP_FILE_SUFFIX, TrackFileResolver, TrackId,
    audio_file_comment::relaxed_parse_options,
    batch::{
        MissingTrack,
        find_track_file_issues::{MissingTrackRow, fetch_track_paths, find_missing_track_ids},
    },
    database::begin_exclusive,
    track_matching::{MatchOutcome, MatchThresholds, MetadataIndex, TrackMetadata, track_metadata},
};

/// File extensions of audio files, lowercase.
const AUDIO_FILE_EXTENSIONS: &[&str] = &[
    "aac", "aif", "aiff", "alac", "flac", "m4a", "mp3", "mp4", "ogg", "opus", "wav",
];

/// Default thresholds for accepting a file as the replacement of a missing track.
///
/// Stricter than for pairing playlist entries, because moving a track to
/// the file of a different version would go unnoticed.
pub const RELOCATION_MATCH_THRESHOLDS: MatchThresholds = MatchThresholds {
    accept: 0.95,
    margin: 0.05,
    candidate: 0.6,
};

/// An audio file that is not referenced by the database.
#[derive(Debug, Clone)]
pub struct RelocationFile {
    pub file_path: PathBuf,

    /// The track path in the database after relocation.
    pub track_path: String,

    pub file_bytes: u64,
}

/// How a missing track has been relocated.
#[derive(Debug, Clone)]
pub enum RelocationOutcome {
    /// The track has been relocated to the file, unless in a dry run.
    Relocated {
        file: RelocationFile,
        score: f64,

        /// The file content has probably changed and the track has been
        /// marked for reanalysis and metadata import by Engine DJ.
        ///
        /// Determined by comparing the file size, and the file type and
        /// duration if the size differs.
        reanalyze: bool,
    },

    /// The file also matches other missing tracks, either unambiguously
    /// or as one of multiple candidates.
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

    /// Number of directories and directory entries that could not be read
    /// and have been skipped.
    pub unreadable_dir_count: usize,
}

/// Relocates missing track files.
///
/// Missing tracks are matched by their metadata against audio files in the
/// base directory and its subdirectories that are not referenced by any
/// track. Files that are already referenced are never used, even if they
/// match better. The default [`RELOCATION_MATCH_THRESHOLDS`] are stricter
/// than for synchronizing playlists. Files of a different version according
/// to the title, e.g. live or instrumental, are never used. Only unambiguous matches are relocated, and
/// only if the file is neither matched by another missing track nor a
/// candidate of an ambiguous match. The path, file name, file type, and file
/// size of relocated tracks are updated in a single, exclusive transaction.
/// Engine DJ must be closed.
///
/// Tracks whose nearest existing directory is empty are skipped, because it
/// might be the mount point of an unmounted volume.
///
/// Relocated tracks whose audio has probably changed are marked as not analyzed
/// and their metadata as not imported to be reanalyzed and reimported by
/// Engine DJ. All other tracks keep their analysis results and metadata, because
/// reanalysis would discard manual adjustments like a corrected beat grid and
/// reimport would overwrite metadata edited in Engine DJ.
///
/// The audio is considered as unchanged if the file size equals the stored
/// size. Otherwise the file type and the duration must be the same, because
/// writing tags might also change the file size, e.g. when exporting cues and
/// loops. Tracks without a stored size are always reanalyzed.
///
/// The database is backed up before into the given file, if any, but only
/// if tracks are relocated. The database is neither modified nor backed up
/// in a dry run.
pub async fn relocate_missing_tracks(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    base_dir: &Path,
    thresholds: &MatchThresholds,
    backup_file_path: Option<&Path>,
    dry_run: bool,
) -> anyhow::Result<RelocateMissingTracksSummary> {
    ensure!(
        (0.0..=1.0).contains(&thresholds.accept)
            && (0.0..=1.0).contains(&thresholds.margin)
            && (0.0..=1.0).contains(&thresholds.candidate),
        "match thresholds must be in the range [0, 1]: {thresholds:?}"
    );
    let missing = find_missing_tracks(pool, resolver).await?;
    log::info!("Found {count} missing track file(s)", count = missing.len());
    if missing.is_empty() {
        return Ok(RelocateMissingTracksSummary::default());
    }
    // The path of a missing track might only differ from the path of its
    // actual file in the letter case or Unicode representation.
    let missing_ids = missing
        .iter()
        .map(|(track, _, _)| track.id)
        .collect::<HashSet<_>>();
    let referenced_paths = fetch_track_paths(pool)
        .try_filter_map(|(id, path)| {
            future::ready(Ok(
                (!missing_ids.contains(&id)).then(|| track_path_key(&path))
            ))
        })
        .try_collect::<HashSet<_>>()
        .await?;
    let FileScan {
        files,
        metadata,
        unreadable_count,
        unreadable_dir_count,
    } = block_in_place(|| scan_unreferenced_files(resolver, base_dir, &referenced_paths))?;
    log::info!(
        "Found {count} audio file(s) that are not referenced by the database",
        count = files.len()
    );
    let index = MetadataIndex::new(metadata);
    // `None` if the metadata is insufficient for matching.
    let outcomes = block_in_place(|| {
        map_concurrently(&missing, |(_, _, metadata)| {
            metadata
                .is_matchable()
                .then(|| index.find_same_version(metadata, thresholds))
        })
    });
    let matched = missing
        .into_iter()
        .zip(outcomes)
        .map(|((track, file_bytes, _), outcome)| (track, file_bytes, outcome))
        .collect::<Vec<_>>();
    let tracks = relocation_outcomes(matched, &files);
    let summary = RelocateMissingTracksSummary {
        tracks,
        unreferenced_file_count: files.len(),
        unreadable_file_count: unreadable_count,
        unreadable_dir_count,
    };
    let relocate_any = summary
        .tracks
        .iter()
        .any(|track| matches!(track.outcome, RelocationOutcome::Relocated { .. }));
    if relocate_any && !dry_run {
        update_track_paths(pool, backup_file_path, &summary.tracks).await?;
    }
    Ok(summary)
}

/// Maximum duration difference in seconds of the same audio.
///
/// The durations in the database are whole seconds.
const SAME_AUDIO_DURATION_TOLERANCE_SECS: f64 = 1.0;

/// Checks if the audio of a relocated track has probably changed.
fn is_audio_changed(
    old_track_path: &str,
    old_file_bytes: Option<u64>,
    file: &RelocationFile,
    duration_diff_secs: Option<f64>,
) -> bool {
    let Some(old_file_bytes) = old_file_bytes else {
        return true;
    };
    if old_file_bytes == file.file_bytes {
        return false;
    }
    // The size also changes when writing tags.
    let is_same_file_type = Path::new(old_track_path)
        .extension()
        .zip(file.file_path.extension())
        .is_some_and(|(old, new)| old.eq_ignore_ascii_case(new));
    let is_same_duration =
        duration_diff_secs.is_some_and(|diff| diff <= SAME_AUDIO_DURATION_TOLERANCE_SECS);
    !(is_same_file_type && is_same_duration)
}

/// Determines the relocation outcomes from the match outcomes.
///
/// `None` if the metadata of the track is insufficient for matching.
fn relocation_outcomes(
    matched: Vec<(MissingTrack, Option<u64>, Option<MatchOutcome>)>,
    files: &[RelocationFile],
) -> Vec<RelocatedTrack> {
    // Files that are matched by multiple tracks, including the
    // candidates of ambiguous matches.
    let mut tracks_by_file = HashMap::<usize, Vec<TrackId>>::new();
    for (track, _, outcome) in &matched {
        match outcome {
            Some(MatchOutcome::Matched { index, .. }) => {
                tracks_by_file.entry(*index).or_default().push(track.id);
            }
            Some(MatchOutcome::Ambiguous { candidates }) => {
                for (index, _) in candidates {
                    tracks_by_file.entry(*index).or_default().push(track.id);
                }
            }
            Some(MatchOutcome::Unmatched) | None => (),
        }
    }
    matched
        .into_iter()
        .map(|(track, file_bytes, outcome)| {
            let outcome = match outcome {
                Some(MatchOutcome::Matched { index, score }) => {
                    let other_track_ids = tracks_by_file[&index]
                        .iter()
                        .copied()
                        .filter(|id| *id != track.id)
                        .collect::<Vec<_>>();
                    let file = files[index].clone();
                    if other_track_ids.is_empty() {
                        let reanalyze = is_audio_changed(
                            &track.path,
                            file_bytes,
                            &file,
                            score.duration_diff_secs,
                        );
                        RelocationOutcome::Relocated {
                            file,
                            score: score.score,
                            reanalyze,
                        }
                    } else {
                        RelocationOutcome::Conflict {
                            file,
                            score: score.score,
                            other_track_ids,
                        }
                    }
                }
                Some(MatchOutcome::Ambiguous { candidates }) => RelocationOutcome::Ambiguous {
                    candidates: candidates
                        .into_iter()
                        .map(|(index, score)| (files[index].clone(), score.score))
                        .collect(),
                },
                Some(MatchOutcome::Unmatched) => RelocationOutcome::Unmatched,
                None => RelocationOutcome::Unmatchable,
            };
            RelocatedTrack { track, outcome }
        })
        .collect()
}

/// Loads the missing tracks with their stored file size and their metadata for matching.
///
/// Tracks that might be located on an unmounted volume are skipped.
async fn find_missing_tracks(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
) -> anyhow::Result<Vec<(MissingTrack, Option<u64>, TrackMetadata)>> {
    let missing_ids = find_missing_track_ids(pool, resolver).await?;
    let mut missing = Vec::with_capacity(missing_ids.len());
    for id in missing_ids {
        let Some(track) = MissingTrackRow::try_load(pool, id).await? else {
            continue;
        };
        // Engine DJ uses the file name as title if the file has no title.
        let title = track
            .title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
            .map(Cow::Borrowed)
            .or_else(|| {
                track
                    .filename
                    .as_deref()
                    .map(|file_name| Cow::Owned(file_stem(Path::new(file_name))))
            });
        let metadata = track_metadata(
            title.as_deref(),
            track.artist.as_deref(),
            track.remixer.as_deref(),
            track.duration_secs(),
        );
        let file_bytes = track.file_bytes();
        missing.push((track.into_missing_track(), file_bytes, metadata));
    }
    Ok(missing)
}

struct FileScan {
    files: Vec<RelocationFile>,
    metadata: Vec<TrackMetadata>,
    unreadable_count: usize,
    unreadable_dir_count: usize,
}

/// Key for comparing track paths.
///
/// Track paths in the database might not be normalized, neither as a path
/// nor in their Unicode representation (NFC vs. NFD on macOS). Letter case
/// is ignored, because most file systems of DJ media are case-insensitive.
/// Erroneously considering an unreferenced file as referenced only excludes
/// it from relocation, while the opposite would result in multiple tracks
/// that reference the same file.
fn track_path_key(track_path: &str) -> String {
    RelativePath::new(track_path)
        .normalize()
        .as_str()
        .nfc()
        .collect::<String>()
        .to_lowercase()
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
    let mut unreadable_dir_count = 0;
    collect_audio_files(base_dir, &mut file_paths, &mut unreadable_dir_count)
        .with_context(|| format!("base directory \"{}\"", base_dir.display()))?;
    let mut scan = FileScan {
        files: Vec::new(),
        metadata: Vec::new(),
        unreadable_count: 0,
        unreadable_dir_count,
    };
    let mut unreferenced = Vec::new();
    for file_path in file_paths {
        let track_path = match resolver.track_path(&file_path) {
            Ok(track_path) => track_path.into_string(),
            Err(err) => {
                log::debug!("Skipping file \"{}\": {err:#}", file_path.display());
                continue;
            }
        };
        if !referenced_paths.contains(&track_path_key(&track_path)) {
            unreferenced.push((file_path, track_path));
        }
    }
    let results = map_concurrently(&unreferenced, |(file_path, _)| {
        log::debug!("Reading tags of file \"{}\"", file_path.display());
        read_file(file_path)
    });
    for ((file_path, track_path), result) in unreferenced.into_iter().zip(results) {
        let (file_bytes, metadata) = match result {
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
        scan.files.push(RelocationFile {
            file_path,
            track_path,
            file_bytes,
        });
        scan.metadata.push(metadata);
    }
    Ok(scan)
}

/// Collects the paths of all audio files in a directory recursively.
///
/// Symbolic links to files are followed, but not to directories.
/// Subdirectories and entries that cannot be read are skipped and counted.
/// Only fails if the directory itself cannot be read.
fn collect_audio_files(
    dir: &Path,
    file_paths: &mut Vec<PathBuf>,
    unreadable_count: &mut usize,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                log::warn!(
                    "Failed to read entry in directory \"{}\": {err}",
                    dir.display()
                );
                *unreadable_count += 1;
                continue;
            }
        };
        let path = entry.path();
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            log::debug!("Skipping non-UTF-8 path \"{}\"", path.display());
            continue;
        };
        if is_hidden_or_temp_file(file_name) {
            log::debug!("Skipping hidden or temporary path \"{}\"", path.display());
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) => {
                log::warn!("Failed to read type of \"{}\": {err}", path.display());
                *unreadable_count += 1;
                continue;
            }
        };
        if file_type.is_dir() {
            if let Err(err) = collect_audio_files(&path, file_paths, unreadable_count) {
                // E.g. "System Volume Information" or "$RECYCLE.BIN" on Windows volumes.
                log::warn!(
                    "Skipping unreadable directory \"{}\": {err}",
                    path.display()
                );
                *unreadable_count += 1;
            }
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

/// Checks for hidden files, e.g. `AppleDouble` files `._*`, and temporary files.
///
/// Names with a leading ellipsis are not considered as hidden,
/// because they are common for titles.
fn is_hidden_or_temp_file(file_name: &str) -> bool {
    (file_name.starts_with('.') && !file_name.starts_with(".."))
        || file_name.ends_with(TEMP_FILE_SUFFIX)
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

/// Reads the size, tags, and properties of an audio file.
fn read_file(file_path: &Path) -> anyhow::Result<(u64, TrackMetadata)> {
    let file = File::open(file_path).context("open file")?;
    let file_bytes = file.metadata().context("metadata")?.len();
    let tagged_file = Probe::new(BufReader::new(file))
        .options(relaxed_parse_options())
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
        .or_else(|| Some(file_stem(file_path)));
    let artist = tag.and_then(|tag| tag_string(tag.artist().as_deref()));
    let remixer = tag.and_then(|tag| tag_string(tag.get_string(ItemKey::Remixer)));
    let duration_secs =
        Some(tagged_file.properties().duration().as_secs_f64()).filter(|secs| *secs > 0.0);
    let metadata = track_metadata(
        title.as_deref(),
        artist.as_deref(),
        remixer.as_deref(),
        duration_secs,
    );
    Ok((file_bytes, metadata))
}

/// Updates the file of all relocated tracks in a single transaction.
///
/// The database is backed up before into the given file, if any.
async fn update_track_paths(
    pool: &SqlitePool,
    backup_file_path: Option<&Path>,
    tracks: &[RelocatedTrack],
) -> anyhow::Result<()> {
    let mut tx = begin_exclusive(pool, backup_file_path).await?;
    for RelocatedTrack { track, outcome } in tracks {
        let RelocationOutcome::Relocated {
            file, reanalyze, ..
        } = outcome
        else {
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
        // The path must not have been modified concurrently and
        // the file must not be referenced by another track.
        // Engine DJ analyzes tracks that are marked as not analyzed
        // and imports the metadata of tracks that are marked as not imported.
        let result = sqlx::query(
            r#"UPDATE "Track" SET "path"=?1,"filename"=?2,"fileType"=?3,"fileBytes"=?4,"isAnalyzed"=CASE WHEN ?7 THEN 0 ELSE "isAnalyzed" END,"isMetadataImported"=CASE WHEN ?7 THEN 0 ELSE "isMetadataImported" END WHERE "id"=?5 AND "path"=?6 AND NOT EXISTS (SELECT 1 FROM "Track" WHERE "path"=?1 AND "id"<>?5)"#,
        )
        .bind(&file.track_path)
        .bind(file_name)
        .bind(file_type)
        .bind(file_bytes)
        .bind(track.id)
        .bind(&track.path)
        .bind(reanalyze)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("update path of track {id}", id = track.id))?;
        let path = &file.track_path;
        ensure!(
            result.rows_affected() == 1,
            "path of track {id} has been modified concurrently or file \"{path}\" is already referenced",
            id = track.id
        );
        log::info!(
            "Relocated track {id} from \"{old_path}\" to \"{path}\"",
            id = track.id,
            old_path = track.path
        );
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::{
        MissingTrack, RELOCATION_MATCH_THRESHOLDS, RelocatedTrack, RelocationFile,
        RelocationOutcome, collect_audio_files, is_audio_changed, relocate_missing_tracks,
        relocation_outcomes, track_path_key,
    };
    use crate::{
        TrackFileResolver, TrackId,
        audio_file_comment::tests::flac_file,
        test_db::{empty_database, execute, insert_track},
        test_dir::TestDir,
        tests::library_path,
        track_matching::{MatchOutcome, MatchScore},
    };

    fn missing_track(id: i64) -> MissingTrack {
        MissingTrack {
            id: TrackId::new(id),
            path: format!("../Music/missing{id}.mp3"),
            artist: None,
            title: None,
        }
    }

    fn file(name: &str) -> RelocationFile {
        RelocationFile {
            file_path: PathBuf::from(format!("/Music/{name}")),
            track_path: format!("../Music/{name}"),
            file_bytes: 1000,
        }
    }

    fn score(score: f64) -> MatchScore {
        MatchScore {
            score,
            isrc_match: false,
            duration_diff_secs: None,
        }
    }

    #[test]
    fn ambiguous_candidate_conflicts_with_match() {
        let files = [file("x.mp3"), file("y.mp3"), file("z.mp3")];
        let matched = vec![
            (
                missing_track(1),
                None,
                Some(MatchOutcome::Matched {
                    index: 0,
                    score: score(0.97),
                }),
            ),
            (
                missing_track(2),
                None,
                Some(MatchOutcome::Ambiguous {
                    candidates: vec![(0, score(0.96)), (1, score(0.95))],
                }),
            ),
            (
                missing_track(3),
                Some(1000),
                Some(MatchOutcome::Matched {
                    index: 2,
                    score: score(0.99),
                }),
            ),
        ];
        let outcomes = relocation_outcomes(matched, &files);
        assert!(matches!(
            &outcomes[0].outcome,
            RelocationOutcome::Conflict { other_track_ids, .. }
                if *other_track_ids == [TrackId::new(2)]
        ));
        assert!(matches!(
            outcomes[1].outcome,
            RelocationOutcome::Ambiguous { .. }
        ));
        assert!(matches!(
            outcomes[2].outcome,
            RelocationOutcome::Relocated {
                reanalyze: false,
                ..
            }
        ));
    }

    #[test]
    fn reanalyze_if_file_size_differs_or_is_unknown() {
        let files = [file("x.mp3")];
        let matched = |file_bytes| {
            vec![(
                missing_track(1),
                file_bytes,
                Some(MatchOutcome::Matched {
                    index: 0,
                    score: score(0.99),
                }),
            )]
        };
        for (file_bytes, expected) in [(Some(1000), false), (Some(999), true), (None, true)] {
            let outcomes = relocation_outcomes(matched(file_bytes), &files);
            assert!(
                matches!(
                    outcomes[0].outcome,
                    RelocationOutcome::Relocated { reanalyze, .. } if reanalyze == expected
                ),
                "{file_bytes:?}"
            );
        }
    }

    #[test]
    fn audio_is_unchanged_after_writing_tags() {
        let file = file("x.mp3");
        for (old_path, old_file_bytes, duration_diff_secs, expected) in [
            // Only the tags have changed.
            ("../a.mp3", Some(999), Some(0.0), false),
            ("../a.MP3", Some(999), Some(0.9), false),
            // Different duration or file type.
            ("../a.mp3", Some(999), Some(1.1), true),
            ("../a.flac", Some(999), Some(0.0), true),
            // Unknown duration or size.
            ("../a.mp3", Some(999), None, true),
            ("../a.mp3", None, Some(0.0), true),
            // Same size.
            ("../a.mp3", Some(1000), None, false),
        ] {
            assert_eq!(
                is_audio_changed(old_path, old_file_bytes, &file, duration_diff_secs),
                expected,
                "{old_path} {old_file_bytes:?} {duration_diff_secs:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn relocate_only_to_same_version() {
        const TITLE: &str = "Everybody Wants to Rule the World";
        let dir = TestDir::new("version");
        let music_dir = dir.join("Music");
        fs::create_dir_all(&music_dir).unwrap();
        let write_file = |file_name: &str, title: &str| {
            fs::write(
                music_dir.join(file_name),
                flac_file(&[&format!("TITLE={title}"), "ARTIST=Artist"]),
            )
            .unwrap();
        };
        write_file("studio.flac", TITLE);
        let pool = empty_database().await;
        insert_track(&pool, 1, "../Music/missing.flac").await;
        let relocate = async |title: &str| {
            sqlx::query(r#"UPDATE "Track" SET "title"=?1,"artist"='Artist' WHERE "id"=1"#)
                .bind(title)
                .execute(&pool)
                .await
                .unwrap();
            let mut tracks = relocate_missing_tracks(
                &pool,
                &TrackFileResolver::new(library_path(&dir)),
                &dir,
                &RELOCATION_MATCH_THRESHOLDS,
                None,
                true,
            )
            .await
            .unwrap()
            .tracks;
            assert_eq!(tracks.len(), 1);
            match tracks.remove(0).outcome {
                RelocationOutcome::Relocated { file, .. } => Some(file.track_path),
                _ => None,
            }
        };

        for version in ["Live", "Instrumental", "With Vocals"] {
            assert_eq!(relocate(&format!("{TITLE} ({version})")).await, None);
        }
        assert_eq!(
            relocate(TITLE).await.as_deref(),
            Some("../Music/studio.flac")
        );

        // The other version is not an ambiguous candidate.
        write_file("live.flac", &format!("{TITLE} (Live)"));
        assert_eq!(
            relocate(&format!("{TITLE} (Live)")).await.as_deref(),
            Some("../Music/live.flac")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn relocate_file_with_different_letter_case() {
        let dir = TestDir::new("case");
        let artist_dir = dir.join("Music").join("Artist");
        fs::create_dir_all(&artist_dir).unwrap();
        let is_case_sensitive = !dir.join("Music").join("artist").exists();
        for title in ["a", "b"] {
            fs::write(
                artist_dir.join(title).with_extension("flac"),
                flac_file(&[&format!("TITLE={title}"), "ARTIST=Artist"]),
            )
            .unwrap();
        }
        let pool = empty_database().await;
        insert_track(&pool, 1, "../Music/artist/a.flac").await;
        insert_track(&pool, 2, "../Music/Artist/b.flac").await;
        execute(
            &pool,
            r#"UPDATE "Track" SET "title"='a',"artist"='Artist' WHERE "id"=1"#,
        )
        .await;

        let summary = relocate_missing_tracks(
            &pool,
            &TrackFileResolver::new(library_path(&dir)),
            &dir,
            &RELOCATION_MATCH_THRESHOLDS,
            None,
            false,
        )
        .await
        .unwrap();

        // The file is not missing if the file system ignores the letter case.
        if is_case_sensitive {
            assert_eq!(summary.unreferenced_file_count, 1);
            let paths =
                sqlx::query_scalar::<_, String>(r#"SELECT "path" FROM "Track" ORDER BY "id""#)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(paths, ["../Music/Artist/a.flac", "../Music/Artist/b.flac"]);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn match_file_name_if_title_is_blank() {
        let dir = TestDir::new("blank-title");
        fs::create_dir_all(dir.join("Music").join("New")).unwrap();
        fs::write(
            dir.join("Music").join("New").join("Song.flac"),
            flac_file(&["ARTIST=Artist"]),
        )
        .unwrap();
        let pool = empty_database().await;
        insert_track(&pool, 1, "../Music/Song.flac").await;
        for title in ["NULL", "''", "' '"] {
            // Unexpected values of other columns are ignored.
            execute(
                &pool,
                &format!(
                    r#"UPDATE "Track" SET "title"={title},"artist"='Artist',"filename"='Song.flac',"dateAdded"=NULL,"length"=-1"#
                ),
            )
            .await;
            let summary = relocate_missing_tracks(
                &pool,
                &TrackFileResolver::new(library_path(&dir)),
                &dir,
                &RELOCATION_MATCH_THRESHOLDS,
                None,
                true,
            )
            .await
            .unwrap();
            assert!(
                matches!(
                    summary.tracks[..],
                    [RelocatedTrack {
                        outcome: RelocationOutcome::Relocated { .. },
                        ..
                    }]
                ),
                "{title}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn skip_tracks_of_unmounted_volumes() {
        let dir = TestDir::new("relocate-unmounted");
        for sub_dir in ["Mounted", "Backup"] {
            fs::create_dir_all(dir.join(sub_dir)).unwrap();
        }
        fs::write(
            dir.join("Backup").join("a.flac"),
            flac_file(&["TITLE=a", "ARTIST=Artist"]),
        )
        .unwrap();
        let pool = empty_database().await;
        insert_track(&pool, 1, "../Mounted/Album/a.flac").await;
        execute(
            &pool,
            r#"UPDATE "Track" SET "title"='a',"artist"='Artist' WHERE "id"=1"#,
        )
        .await;
        let resolver = TrackFileResolver::new(library_path(&dir));
        let relocate = async || {
            relocate_missing_tracks(
                &pool,
                &resolver,
                &dir.join("Backup"),
                &RELOCATION_MATCH_THRESHOLDS,
                None,
                false,
            )
            .await
            .unwrap()
            .tracks
        };

        assert!(relocate().await.is_empty());

        // The volume is mounted, but the file is missing.
        fs::write(dir.join("Mounted").join("other.txt"), b"").unwrap();
        assert!(matches!(
            relocate().await[..],
            [RelocatedTrack {
                outcome: RelocationOutcome::Relocated { .. },
                ..
            }]
        ));
    }

    #[test]
    fn collect_audio_files_with_leading_ellipsis() {
        let dir = TestDir::new("dots");
        let mut expected = Vec::new();
        for (sub_dir, file_name, is_collected) in [
            ("...And Justice for All", "One.mp3", true),
            ("Album", "...Baby One More Time.mp3", true),
            ("Album", "..Two Dots.mp3", true),
            ("Album", "._One.mp3", false),
            ("Album", ".hidden.mp3", false),
            ("Album", ".One.mp3.endjine-tmp", false),
            ("Album", "....Baby One More Time.mp3.endjine-tmp", false),
            (".Trashes", "One.mp3", false),
        ] {
            let path = dir.join(sub_dir).join(file_name);
            fs::create_dir_all(dir.join(sub_dir)).unwrap();
            fs::write(&path, b"").unwrap();
            if is_collected {
                expected.push(path);
            }
        }
        let mut file_paths = Vec::new();
        let mut unreadable_count = 0;
        collect_audio_files(&dir, &mut file_paths, &mut unreadable_count).unwrap();
        file_paths.sort();
        expected.sort();
        assert_eq!(file_paths, expected);
        assert_eq!(unreadable_count, 0);
    }

    #[test]
    fn track_path_key_normalizes() {
        // NFC vs. NFD
        assert_eq!(
            track_path_key("../Music/Beyonc\u{e9}/x.mp3"),
            track_path_key("../Music/Beyonce\u{301}/x.mp3")
        );
        // Path normalization
        assert_eq!(
            track_path_key("../Music/./Artist/../Artist/x.mp3"),
            track_path_key("../Music/Artist/x.mp3")
        );
        // Letter case
        assert_eq!(
            track_path_key("../Music/Artist/X.MP3"),
            track_path_key("../music/artist/x.mp3")
        );
        assert_ne!(
            track_path_key("../Music/Artist/x.mp3"),
            track_path_key("../Music/Artist/y.mp3")
        );
    }
}
