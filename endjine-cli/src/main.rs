// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{
    borrow::Cow,
    io,
    path::{self, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context as _, bail};
use clap::{Parser, Subcommand, ValueEnum};
use futures_util::{StreamExt as _, stream::BoxStream};
use log::LevelFilter;
use sqlx::{SqliteExecutor, SqlitePool};

use endjine::{
    AlbumArt, DbUuid, FilePath, Historylist, HistorylistEntity, LibraryPath, MatchThresholds,
    PerformanceData, Playlist, PlaylistEntity, PreparelistEntity, Smartlist, Track,
    TrackFileResolver, batch, new_backup_file_path, open_database,
    resolve_playlist_track_refs_from_file_paths,
};

/// Default log level for debug builds.
#[cfg(debug_assertions)]
const DEFAULT_LOG_FILTER_LEVEL: LevelFilter = LevelFilter::Debug;

/// Reduce log verbosity for release builds.
#[cfg(not(debug_assertions))]
const DEFAULT_LOG_FILTER_LEVEL: LevelFilter = LevelFilter::Info;

#[cfg(feature = "spotify")]
mod spotify;

const DEFAULT_DB_FILE: &str = "m.db";

#[derive(Debug, Subcommand)]
enum Command {
    /// Scan database for consistency and missing or inaccessible track files (read-only).
    Analyze,
    /// Find missing or inaccessible track files (read-only).
    FindMissingTracks(MusicDirArgs),
    /// Relocate missing track files.
    ///
    /// Missing tracks are matched by their metadata against audio files
    /// that are not referenced by the database yet. Only unambiguous matches
    /// are relocated, and only if no other missing track matches the same file.
    /// Relocated tracks whose file size has changed are marked for reanalysis
    /// and metadata import by Engine DJ. Tracks that could not be relocated
    /// are listed at the end with the scores of their potential candidates.
    RelocateMissingTracks(RelocateMissingTracksArgs),
    /// Delete tracks whose files are missing.
    ///
    /// Deletes the tracks with their performance data, i.e. cue points,
    /// loops, and beat grids, and removes them from all playlists. Tracks
    /// whose path cannot be resolved or whose file is inaccessible are kept.
    /// Consider relocating missing tracks first. Engine DJ must be closed.
    DeleteMissingTracks(DeleteMissingTracksArgs),
    /// Import playlist from M3U file.
    ImportPlaylist(ImportPlaylistArgs),
    /// Delete all empty playlists.
    DeleteEmptyPlaylists(DryRunArgs),
    /// Purge all album art for re-import.
    PurgeAlbumArt(DryRunArgs),
    /// Purge cruft from the database.
    Housekeeping(DryRunArgs),
    /// Optimize the database.
    Optimize,
    /// Export cue points and loops as tags into the comment of the audio files.
    ///
    /// Replaces all "enginedj" tags in the comment. The database is not modified.
    ///
    /// Files are modified safely by replacing them with a modified copy,
    /// unless --in-place is given.
    ///
    /// Press Ctrl+C once to stop after the current track.
    ExportCuesAndLoops(ExportCuesAndLoopsArgs),
    /// Restore cue points and loops from the tags in the comment of the audio files.
    ///
    /// Replaces all cue points and loops of tracks with "enginedj" tags
    /// in the comment. Tracks without those tags are not modified.
    ///
    /// Press Ctrl+C once to abort, the database then remains unmodified.
    RestoreCuesAndLoops(SyncCuesAndLoopsArgs),
    /// Synchronize playlists with Spotify.
    #[cfg(feature = "spotify")]
    Spotify(spotify::SpotifyArgs),
}

#[derive(Debug, Parser)]
struct ExportCuesAndLoopsArgs {
    #[command(flatten)]
    sync: SyncCuesAndLoopsArgs,

    /// Modify audio files in place instead of replacing them with a modified copy.
    ///
    /// Faster and needs no additional disk space, but files might become
    /// corrupt if the export is killed or the system crashes while writing.
    #[arg(long)]
    in_place: bool,
}

#[derive(Debug, Parser)]
struct SyncCuesAndLoopsArgs {
    /// Report what would be changed without modifying anything.
    #[arg(long)]
    dry_run: bool,

    #[command(flatten)]
    music_dir: MusicDirArgs,
}

#[derive(Debug, Parser)]
struct RelocateMissingTracksArgs {
    /// Report what would be relocated without modifying anything.
    #[arg(long)]
    dry_run: bool,

    /// Base directory of the relocated files.
    ///
    /// Required. Missing tracks are only relocated to audio files in this
    /// directory and its subdirectories. Must be inside the music directory
    /// if --music-dir is given.
    #[arg(long)]
    base_dir: PathBuf,

    /// Minimum score in the range [0, 1] for accepting a match automatically.
    ///
    /// Lower values relocate more tracks, but risk relocating tracks to the
    /// file of a different version, e.g. a remix or a live recording.
    #[arg(long, default_value_t = batch::RELOCATION_MATCH_THRESHOLDS.accept, value_parser = parse_score)]
    min_score: f64,

    /// Don't create a backup of the database before relocating tracks.
    #[arg(long, conflicts_with = "dry_run")]
    no_backup: bool,

    #[command(flatten)]
    music_dir: MusicDirArgs,
}

#[derive(Debug, Parser)]
struct DeleteMissingTracksArgs {
    /// Report what would be deleted without modifying anything.
    #[arg(long)]
    dry_run: bool,

    /// Don't create a backup of the database before deleting tracks.
    #[arg(long, conflicts_with = "dry_run")]
    no_backup: bool,

    #[command(flatten)]
    music_dir: MusicDirArgs,
}

#[derive(Debug, Parser)]
struct MusicDirArgs {
    /// Directory of the music files.
    ///
    /// Optional. Replaces the directory "Music" next to the "Engine Library"
    /// directory, e.g. the track path "../Music/a/b.mp3" in the database
    /// becomes the file "a/b.mp3" in this directory. Tracks outside of
    /// "../Music" fail. See also --music-dir-prefix.
    #[arg(long)]
    music_dir: Option<PathBuf>,

    /// Prefix of track paths that is replaced by the music directory.
    ///
    /// Optional. Defaults to "../Music". Relative to the "Engine Library"
    /// directory like the track paths in the database, e.g. with
    /// "../Music/Tracks" the track path "../Music/Tracks/a/b.mp3" becomes
    /// the file "a/b.mp3" in the music directory. Requires --music-dir.
    #[arg(long, requires = "music_dir")]
    music_dir_prefix: Option<String>,
}

impl MusicDirArgs {
    fn track_file_resolver(&self, library_path: LibraryPath) -> anyhow::Result<TrackFileResolver> {
        let resolver = TrackFileResolver::new(library_path);
        let Some(music_dir) = &self.music_dir else {
            return Ok(resolver);
        };
        let resolver = if let Some(music_dir_prefix) = &self.music_dir_prefix {
            resolver
                .with_music_dir_prefix(music_dir_prefix)
                .context("invalid music directory prefix")?
        } else {
            resolver
        };
        let music_dir = path::absolute(music_dir).context("music directory")?;
        if !music_dir.is_dir() {
            bail!(
                "music directory \"{music_dir}\" not found",
                music_dir = music_dir.display()
            );
        }
        log::info!(
            "Music directory: {music_dir} (replaces \"{music_dir_prefix}\")",
            music_dir = music_dir.display(),
            music_dir_prefix = resolver.music_dir_prefix()
        );
        Ok(resolver.with_music_dir(music_dir))
    }
}

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
enum ImportPlaylistMode {
    /// Appends tracks to a playlist.
    #[default]
    Append,
    /// Replaces all tracks of a playlist.
    Replace,
}

#[derive(Debug, Parser)]
struct DryRunArgs {
    /// Report what would be changed without modifying anything.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Parser)]
struct ImportPlaylistArgs {
    /// Report what would be imported without modifying anything.
    #[arg(long)]
    dry_run: bool,

    /// M3U file path.
    ///
    /// Optional. Defaults to reading from stdin instead of a file.
    #[arg(long)]
    m3u_file: Option<PathBuf>,

    /// Absolute base path for resolving relative M3U file paths.
    ///
    /// Optional. Defaults to the parent directory of the M3U file.
    #[arg(long)]
    m3u_base_path: Option<PathBuf>,

    /// Path in the playlist hierarchy.
    ///
    /// Optional. Defaults to the M3U file name without extension.
    ///
    /// The playlist path in Engine DJ is composed from the playlist titles
    /// in the library hierarchy. Path segments are separated by semicolons (';').
    /// A trailing semicolon is allowed.
    ///
    /// Example: "Parent Title;Child Title" or "Parent Title;Child Title;"
    #[arg(long)]
    playlist_path: Option<String>,

    /// Controls how tracks are added to the playlist.
    ///
    /// Optional. Defaults to "append" (non-destructive).
    #[arg(long)]
    mode: Option<ImportPlaylistMode>,
}

#[derive(Debug, Parser)]
struct Args {
    #[arg(long)]
    db_file: Option<PathBuf>,

    #[clap(subcommand)]
    command: Command,
}

#[expect(clippy::too_many_lines, reason = "TODO")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::new()
        .filter_level(DEFAULT_LOG_FILTER_LEVEL)
        // Parse environment variables after configuring all default option(s).
        .parse_default_env()
        .init();

    let Args { db_file, command } = Args::parse();

    #[cfg(feature = "spotify")]
    if let Command::Spotify(args) = &command
        && let Some(login_args) = args.login_args()
    {
        return spotify::login(args, login_args).await;
    }

    let db_file_path = path::absolute(db_file.as_deref().unwrap_or(Path::new(DEFAULT_DB_FILE)))?;

    let (pool, info) = match open_database(&db_file_path, None).await {
        Ok(pool) => {
            log::info!(
                "Opened database file \"{db_file_path}\"",
                db_file_path = db_file_path.display()
            );
            pool
        }
        Err(err) => {
            log::error!(
                "Failed to open database file \"{db_file_path}\": {err:#}",
                db_file_path = db_file_path.display()
            );
            bail!("aborted");
        }
    };

    let db_file_path = FilePath::import_path(&db_file_path);
    let library_path = match LibraryPath::new(&db_file_path) {
        Ok(library_path) => library_path,
        Err(err) => {
            log::warn!(
                "Failed to determine library directory from database file path \"{db_file_path}\": {err:#}"
            );
            return Ok(());
        }
    };
    log::info!("Library directory: {library_path}");

    log::info!("Database UUID: {uuid}", uuid = info.uuid());

    match command {
        Command::Analyze => {
            scan_rows("Track", Track::fetch_all(&pool)).await;
            scan_rows("Playlist", Playlist::fetch_all(&pool)).await;
            scan_rows("PlaylistEntity", PlaylistEntity::fetch_all(&pool)).await;
            scan_rows_if_available(
                "Smartlist",
                Smartlist::is_available(&pool).await,
                Smartlist::fetch_all(&pool),
            )
            .await;
            scan_rows_if_available(
                "PreparelistEntity",
                PreparelistEntity::is_available(&pool).await,
                PreparelistEntity::fetch_all(&pool),
            )
            .await;
            if scan_rows_if_available(
                "Historylist",
                Historylist::is_available(&pool).await,
                Historylist::fetch_all(&pool),
            )
            .await
            {
                scan_rows("HistorylistEntity", HistorylistEntity::fetch_all(&pool)).await;
            }
            scan_rows("PerformanceData", PerformanceData::fetch_all(&pool)).await;
        }
        Command::FindMissingTracks(music_dir) => {
            let resolver = music_dir.track_file_resolver(library_path)?;
            find_track_file_issues(&pool, &resolver).await;
        }
        Command::RelocateMissingTracks(RelocateMissingTracksArgs {
            dry_run,
            base_dir,
            min_score,
            no_backup,
            music_dir,
        }) => {
            let resolver = music_dir.track_file_resolver(library_path)?;
            let base_dir = path::absolute(&base_dir).context("base directory")?;
            let defaults = batch::RELOCATION_MATCH_THRESHOLDS;
            let thresholds = MatchThresholds {
                accept: min_score,
                // Report near misses below a lowered minimum score as candidates.
                candidate: defaults.candidate.min(min_score),
                ..defaults
            };
            let backup_file_path = (!dry_run && !no_backup)
                .then(|| new_backup_file_path(&db_file_path.to_path()))
                .transpose()?;
            relocate_missing_tracks(
                &pool,
                &resolver,
                &base_dir,
                &thresholds,
                backup_file_path.as_deref(),
                dry_run,
            )
            .await?;
        }
        Command::DeleteMissingTracks(DeleteMissingTracksArgs {
            dry_run,
            no_backup,
            music_dir,
        }) => {
            let resolver = music_dir.track_file_resolver(library_path)?;
            let backup_file_path = (!dry_run && !no_backup)
                .then(|| new_backup_file_path(&db_file_path.to_path()))
                .transpose()?;
            delete_missing_tracks(&pool, &resolver, backup_file_path.as_deref(), dry_run).await?;
        }
        Command::DeleteEmptyPlaylists(DryRunArgs { dry_run }) => {
            playlist_delete_empty(&pool, dry_run).await;
        }
        Command::PurgeAlbumArt(DryRunArgs { dry_run }) => {
            album_art_purge_images(&pool, dry_run).await;
        }
        Command::ImportPlaylist(ImportPlaylistArgs {
            dry_run,
            playlist_path,
            mode,
            m3u_file,
            m3u_base_path,
        }) => {
            let mode = mode.unwrap_or_default();
            let Some(playlist_path) = playlist_path.map(Cow::Owned).or_else(|| {
                m3u_file
                    .as_deref()
                    .and_then(Path::file_prefix)
                    .and_then(|file_name| file_name.to_str().map(Cow::Borrowed))
            }) else {
                bail!("Missing playlist path");
            };
            log::info!("Playlist path: {playlist_path}");
            let source = if let Some(m3u_file) = &m3u_file {
                Cow::Owned(format!("file \"{}\"", m3u_file.display()))
            } else {
                Cow::Borrowed("stdin")
            };
            log::info!("Importing M3U playlist from {source}");
            let result = async {
                let track_file_paths = read_track_file_paths_from_m3u_file(
                    m3u_file.as_deref(),
                    m3u_base_path.as_deref(),
                )?;
                import_playlist_from_track_file_paths(
                    &pool,
                    *info.uuid(),
                    &library_path,
                    &playlist_path,
                    mode,
                    track_file_paths,
                    dry_run,
                )
                .await
            }
            .await;
            if let Err(err) = result {
                bail!("Failed to import M3U playlist from {source}: {err:#}");
            }
        }
        Command::Housekeeping(DryRunArgs { dry_run }) => {
            housekeeping(&pool, dry_run).await?;
        }
        Command::Optimize => {
            optimize_database(&pool).await;
        }
        Command::ExportCuesAndLoops(ExportCuesAndLoopsArgs {
            sync: args,
            in_place,
        }) => {
            let resolver = args.music_dir.track_file_resolver(library_path)?;
            let dry_run = args.dry_run;
            let write_mode = if in_place {
                log::info!("Modifying files in place");
                endjine::FileWriteMode::InPlace
            } else {
                endjine::FileWriteMode::CopyAndReplace
            };
            let abort = install_abort_handler();
            log::info!("Exporting cue points and loops into file tags...");
            let summary = batch::export_cues_and_loops_to_file_tags(
                &pool, &resolver, dry_run, write_mode, &abort,
            )
            .await
            .context("export cue points and loops")?;
            log_sync_cues_and_loops_summary(&summary, dry_run);
            if summary.aborted {
                bail!("aborted");
            }
        }
        #[cfg(feature = "spotify")]
        Command::Spotify(args) => {
            spotify::run(&pool, &db_file_path.to_path(), library_path, &args).await?;
        }
        Command::RestoreCuesAndLoops(args) => {
            let resolver = args.music_dir.track_file_resolver(library_path)?;
            let dry_run = args.dry_run;
            let abort = install_abort_handler();
            log::info!("Restoring cue points and loops from file tags...");
            let summary = restore_cues_and_loops_in_transaction(&pool, &resolver, dry_run, &abort)
                .await
                .context("restore cue points and loops")?;
            log_sync_cues_and_loops_summary(&summary, dry_run);
            if summary.aborted {
                bail!("aborted, the database has not been modified");
            }
        }
    }

    Ok(())
}

/// Reads all rows to verify the schema definition.
async fn scan_rows<T>(label: &str, rows: BoxStream<'_, sqlx::Result<T>>) {
    log::info!("{label}: Scanning...");
    let (ok_count, err_count) = rows
        .fold((0, 0), |(ok_count, err_count), result| {
            let counts = match result {
                Ok(_) => (ok_count + 1, err_count),
                Err(err) => {
                    log::warn!("{label}: Failed to read row: {err:#}");
                    (ok_count, err_count + 1)
                }
            };
            std::future::ready(counts)
        })
        .await;
    let count = ok_count + err_count;
    if err_count > 0 {
        log::warn!("{label}: Scanned {count} row(s): {err_count} unreadable");
    } else {
        log::info!("{label}: Scanned {count} row(s)");
    }
}

/// Scans an optional table only if it exists in the database.
///
/// Returns `true` if the table is available.
async fn scan_rows_if_available<T>(
    label: &str,
    is_available: sqlx::Result<bool>,
    rows: BoxStream<'_, sqlx::Result<T>>,
) -> bool {
    if !matches!(is_available, Ok(true)) {
        log::info!("{label}: Not available in database");
        return false;
    }
    scan_rows(label, rows).await;
    true
}

async fn find_track_file_issues(pool: &SqlitePool, resolver: &TrackFileResolver) {
    log::info!("Track: Scanning for file issues...");
    batch::find_track_file_issues(pool, resolver)
        .for_each(|next_result| {
            match next_result {
                Ok(batch::TrackFileIssueItem { db_id, db_path, file_path, file_issue }) => match file_issue {
                    batch::TrackFileIssue::PathUnresolved(err) => {
                        log::warn!("Track: Path \"{db_path}\" of track {db_id} is unresolvable: {err:#}");
                    }
                    batch::TrackFileIssue::FileMissing => {
                        let file_path = file_path.unwrap_or_default();
                        log::warn!(
                            "Track: File \"{file_path}\" of track {db_id} with path \"{db_path}\" is missing",
                            file_path = file_path.display()
                        );
                    }
                    batch::TrackFileIssue::FileError(err) => {
                        let file_path = file_path.unwrap_or_default();
                        log::warn!(
                            "Track: File \"{file_path}\" of track {db_id} with path \"{db_path}\" is inaccessible: {err:#}",
                            file_path = file_path.display()
                        );
                    }
                },
                Err(err) => {
                    // Should not occur.
                    log::error!("Database error: {err:#}");
                }
            }
            std::future::ready(())
        })
        .await;
}

async fn relocate_missing_tracks(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    base_dir: &Path,
    thresholds: &MatchThresholds,
    backup_file_path: Option<&Path>,
    dry_run: bool,
) -> anyhow::Result<()> {
    log::info!(
        "Track: Relocating missing files with minimum score {min_score:.2}...",
        min_score = thresholds.accept
    );
    let summary = batch::relocate_missing_tracks(
        pool,
        resolver,
        base_dir,
        thresholds,
        backup_file_path,
        dry_run,
    )
    .await
    .context("relocate missing tracks")?;
    let mut relocated = 0;
    let mut reanalyze_count = 0;
    let mut conflicting = 0;
    let mut ambiguous = 0;
    let mut unmatched = 0;
    let mut unmatchable = 0;
    // Tracks that have not been relocated with a description of their outcome
    // and the best candidate score, if any.
    let mut not_relocated = Vec::new();
    for batch::RelocatedTrack { track, outcome } in &summary.tracks {
        let batch::MissingTrack { id, path, .. } = track;
        let artist_title = artist_title(track);
        match outcome {
            batch::RelocationOutcome::Relocated {
                file,
                score,
                reanalyze,
            } => {
                relocated += 1;
                let reanalyze_label = if *reanalyze {
                    reanalyze_count += 1;
                    ", file size changed, reanalyze and reimport metadata"
                } else {
                    ""
                };
                log::info!(
                    "Track: Relocating track {id} \"{artist_title}\" from \"{path}\" to \"{new_path}\" (score {score:.2}{reanalyze_label})",
                    new_path = file.track_path
                );
                continue;
            }
            batch::RelocationOutcome::Conflict { .. } => conflicting += 1,
            batch::RelocationOutcome::Ambiguous { .. } => ambiguous += 1,
            batch::RelocationOutcome::Unmatched => unmatched += 1,
            batch::RelocationOutcome::Unmatchable => unmatchable += 1,
        }
        let (reason, best_score) = not_relocated_reason(outcome, thresholds);
        not_relocated.push((track, reason, best_score));
    }
    if !not_relocated.is_empty() {
        // Most promising candidates first.
        not_relocated.sort_by(|(_, _, lhs), (_, _, rhs)| {
            rhs.unwrap_or(-1.0).total_cmp(&lhs.unwrap_or(-1.0))
        });
        log::warn!(
            "Track: {count} missing track(s) not relocated:",
            count = not_relocated.len()
        );
        for (track, reason, _) in &not_relocated {
            let batch::MissingTrack { id, path, .. } = track;
            log::warn!(
                "Track: - {id} \"{artist_title}\" with path \"{path}\": {reason}",
                artist_title = artist_title(track)
            );
        }
    }
    let missing = summary.tracks.len();
    let unreferenced = summary.unreferenced_file_count;
    let unreadable = summary.unreadable_file_count;
    let unreadable_dirs = summary.unreadable_dir_count;
    let relocated_label = if dry_run {
        "would be relocated"
    } else {
        "relocated"
    };
    log::info!(
        "Track: {missing} missing, {relocated} {relocated_label} ({reanalyze_count} to be reanalyzed and reimported), {conflicting} conflicting, {ambiguous} ambiguous, {unmatched} unmatched, {unmatchable} unmatchable; {unreferenced} unreferenced file(s), {unreadable} unreadable, {unreadable_dirs} unreadable director(ies) skipped"
    );
    Ok(())
}

/// Describes why a track has not been relocated.
///
/// Returns the description and the best candidate score, if any.
fn not_relocated_reason(
    outcome: &batch::RelocationOutcome,
    thresholds: &MatchThresholds,
) -> (String, Option<f64>) {
    match outcome {
        batch::RelocationOutcome::Conflict {
            file,
            score,
            other_track_ids,
        } => {
            let other_track_ids = other_track_ids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            (
                format!(
                    "conflict, candidate \"{new_path}\" ({score:.2}) also matches track(s) {other_track_ids}",
                    new_path = file.track_path
                ),
                Some(*score),
            )
        }
        batch::RelocationOutcome::Ambiguous { candidates } => {
            let reason = if candidates
                .iter()
                .all(|(_, score)| *score < thresholds.accept)
            {
                "below minimum score"
            } else {
                "ambiguous"
            };
            (
                format!(
                    "{reason}, candidate(s) {candidates}",
                    candidates = candidates
                        .iter()
                        .map(|(file, score)| format!("\"{}\" ({score:.2})", file.track_path))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                candidates.first().map(|(_, score)| *score),
            )
        }
        batch::RelocationOutcome::Unmatched => (
            format!(
                "unmatched, no candidate with score {min_score:.2} or higher",
                min_score = thresholds.candidate
            ),
            None,
        ),
        batch::RelocationOutcome::Unmatchable => {
            ("unmatchable, insufficient metadata".to_owned(), None)
        }
        batch::RelocationOutcome::Relocated { .. } => unreachable!("relocated"),
    }
}

async fn delete_missing_tracks(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    backup_file_path: Option<&Path>,
    dry_run: bool,
) -> anyhow::Result<()> {
    log::info!("Track: Deleting tracks with missing files...");
    let deleted = batch::delete_missing_tracks(pool, resolver, backup_file_path, dry_run)
        .await
        .context("delete missing tracks")?;
    let verb = if dry_run { "Would delete" } else { "Deleted" };
    for batch::DeletedTrack {
        track,
        playlist_entry_count,
    } in &deleted
    {
        let batch::MissingTrack { id, path, .. } = track;
        let artist_title = artist_title(track);
        log::info!(
            "Track: {verb} track {id} \"{artist_title}\" with path \"{path}\" and {playlist_entry_count} playlist entr(y/ies)"
        );
    }
    let count = deleted.len();
    let playlist_entry_count = deleted
        .iter()
        .map(|track| track.playlist_entry_count)
        .sum::<u64>();
    log::info!("Track: {verb} {count} track(s) and {playlist_entry_count} playlist entr(y/ies)");
    if dry_run {
        log::info!("Dry run: nothing has been modified");
    }
    Ok(())
}

/// Parses a score in the range [0, 1].
fn parse_score(arg: &str) -> Result<f64, String> {
    let score = arg.parse::<f64>().map_err(|err| err.to_string())?;
    if (0.0..=1.0).contains(&score) {
        Ok(score)
    } else {
        Err(format!("{score} is not in the range [0, 1]"))
    }
}

fn artist_title(track: &batch::MissingTrack) -> String {
    let artist = track.artist.as_deref().unwrap_or_default();
    let title = track.title.as_deref().unwrap_or_default();
    format!("{artist} - {title}")
}

/// Purges cruft from the database within a single transaction.
///
/// Failed steps are logged and skipped.
async fn housekeeping(pool: &SqlitePool, dry_run: bool) -> anyhow::Result<()> {
    let mut tx = pool.begin().await.context("begin transaction")?;
    performance_data_delete_orphaned(&mut *tx, dry_run).await;
    track_reset_unused_default_album_art(&mut *tx, dry_run).await;
    album_art_delete_unused(&mut *tx, dry_run).await;
    finish_transaction(tx, dry_run)
        .await
        .context("finish transaction")?;
    log_dry_run(dry_run);
    Ok(())
}

/// Commits the transaction, or rolls it back in a dry run.
async fn finish_transaction(
    tx: sqlx::Transaction<'_, sqlx::Sqlite>,
    dry_run: bool,
) -> sqlx::Result<()> {
    if dry_run {
        tx.rollback().await
    } else {
        tx.commit().await
    }
}

fn log_dry_run(dry_run: bool) {
    if dry_run {
        log::info!("Dry run: nothing has been modified, omit --dry-run to apply the changes");
    }
}

/// Past tense of a modification, or its conditional form in a dry run.
const fn modified_label(
    dry_run: bool,
    past: &'static str,
    conditional: &'static str,
) -> &'static str {
    if dry_run { conditional } else { past }
}

async fn performance_data_delete_orphaned(executor: impl SqliteExecutor<'_>, dry_run: bool) {
    log::info!("PerformanceData: Deleting orphaned...");
    match PerformanceData::delete_orphaned(executor).await {
        Ok(rows_affected) => {
            if rows_affected > 0 {
                let deleted = modified_label(dry_run, "Deleted", "Would delete");
                log::info!("PerformanceData: {deleted} {rows_affected} orphaned row(s)");
            } else {
                log::info!("PerformanceData: No orphaned rows found");
            }
        }
        Err(err) => {
            log::warn!("PerformanceData: Failed to delete orphaned: {err}");
        }
    }
}

async fn track_reset_unused_default_album_art(executor: impl SqliteExecutor<'_>, dry_run: bool) {
    log::info!("Track: Resetting unused default album art...");
    match Track::reset_unused_default_album_art(executor).await {
        Ok(rows_affected) => {
            if rows_affected > 0 {
                let reset = modified_label(dry_run, "Reset", "Would reset");
                log::info!(
                    "Track: {reset} {rows_affected} row(s) with unused default album art \"{}\"",
                    Track::DEFAULT_ALBUM_ART
                );
            } else {
                log::info!("Track: No unused default album art found");
            }
        }
        Err(err) => {
            log::warn!("Track: Failed to reset unused default album art: {err}");
        }
    }
}

async fn album_art_delete_unused(executor: impl SqliteExecutor<'_>, dry_run: bool) {
    log::info!("AlbumArt: Deleting unused...");
    match AlbumArt::delete_unused(executor).await {
        Ok(rows_affected) => {
            if rows_affected > 0 {
                let deleted = modified_label(dry_run, "Deleted", "Would delete");
                log::info!("AlbumArt: {deleted} {rows_affected} unused row(s)");
            } else {
                log::info!("AlbumArt: No unused found");
            }
        }
        Err(err) => {
            log::warn!("AlbumArt: Failed to delete unused: {err}");
        }
    }
}

async fn album_art_purge_images(pool: &SqlitePool, dry_run: bool) {
    log::info!("AlbumArt: Purging images...");
    match purge_album_art_in_transaction(pool, dry_run).await {
        Ok(purged_count) => {
            let purged = modified_label(dry_run, "Purged", "Would purge");
            log::info!("AlbumArt: {purged} {purged_count} image(s)");
            log_dry_run(dry_run);
        }
        Err(err) => {
            log::warn!("AlbumArt: Purging of images aborted with error: {err}");
        }
    }
}

async fn purge_album_art_in_transaction(pool: &SqlitePool, dry_run: bool) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let purged_count = batch::purge_album_art(&mut tx).await?;
    finish_transaction(tx, dry_run).await?;
    Ok(purged_count)
}

async fn playlist_delete_empty(pool: &SqlitePool, dry_run: bool) {
    log::info!("Playlist: Deleting empty...");
    match delete_empty_playlists_in_transaction(pool, dry_run).await {
        Ok(deleted_count) => {
            let deleted = modified_label(dry_run, "Deleted", "Would delete");
            log::info!("Playlist: {deleted} {deleted_count} empty");
            log_dry_run(dry_run);
        }
        Err(err) => {
            log::warn!("Playlist: Failed to delete empty: {err}");
        }
    }
}

async fn delete_empty_playlists_in_transaction(
    pool: &SqlitePool,
    dry_run: bool,
) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let deleted_count = Playlist::delete_all_empty(&mut tx).await?;
    finish_transaction(tx, dry_run).await?;
    Ok(deleted_count)
}

fn import_track_file_paths_from_m3u_file(
    file_path: Option<&Path>,
    entry_base_path: Option<&Path>,
) -> anyhow::Result<Vec<FilePath<'static>>> {
    if let Some(file_path) = file_path {
        let mut reader = m3u::Reader::open(file_path).context("open M3U file")?;
        import_m3u_entries(reader.entries(), entry_base_path)
    } else {
        let mut reader = m3u::Reader::new(io::stdin().lock());
        import_m3u_entries(reader.entries(), entry_base_path)
    }
}

fn import_m3u_entries<T>(
    entries: m3u::Entries<'_, T>,
    entry_base_path: Option<&Path>,
) -> anyhow::Result<Vec<FilePath<'static>>>
where
    T: io::BufRead,
{
    entries
        .map(|entry| import_m3u_entry(&entry?, entry_base_path))
        .collect()
}

fn import_m3u_entry(
    entry: &m3u::Entry,
    entry_base_path: Option<&Path>,
) -> anyhow::Result<FilePath<'static>> {
    let mut file_path = m3u_entry_to_file_path(entry).context("M3U entry file path")?;
    if file_path.is_relative() {
        let Some(entry_base_path) = entry_base_path else {
            bail!(
                "unresolved relative file path \"{file_path}\"",
                file_path = file_path.display()
            );
        };
        file_path = Cow::Owned(entry_base_path.join(file_path));
    }
    Ok(FilePath::import_path(&file_path))
}

fn m3u_entry_to_file_path(entry: &m3u::Entry) -> anyhow::Result<Cow<'_, Path>> {
    match entry {
        m3u::Entry::Path(file_path) => Ok(Cow::Borrowed(file_path)),
        m3u::Entry::Url(url) => match url.to_file_path() {
            Ok(file_path) => Ok(Cow::Owned(file_path)),
            Err(()) => {
                bail!("URL \"{url}\" is not a (local) file path");
            }
        },
    }
}

/// Reads the track file paths from an M3U file or stdin.
fn read_track_file_paths_from_m3u_file(
    m3u_file_path: Option<&Path>,
    m3u_base_path: Option<&Path>,
) -> anyhow::Result<Vec<FilePath<'static>>> {
    let m3u_base_path = m3u_base_path.or_else(|| m3u_file_path.and_then(Path::parent));
    if let Some(m3u_base_path) = m3u_base_path {
        log::info!(
            "M3U base path: {m3u_base_path}",
            m3u_base_path = m3u_base_path.display()
        );
    }

    let track_file_paths = import_track_file_paths_from_m3u_file(m3u_file_path, m3u_base_path)
        .context("import track file paths")?;
    log::info!(
        "Imported {count} track file path(s) from M3U playlist",
        count = track_file_paths.len()
    );
    Ok(track_file_paths)
}

async fn import_playlist_from_track_file_paths(
    pool: &SqlitePool,
    local_db_uuid: DbUuid,
    library_path: &LibraryPath,
    playlist_path: &str,
    mode: ImportPlaylistMode,
    track_file_paths: impl IntoIterator<Item = FilePath<'_>>,
    dry_run: bool,
) -> anyhow::Result<()> {
    let track_refs = resolve_playlist_track_refs_from_file_paths(
        pool,
        local_db_uuid,
        library_path,
        track_file_paths,
    )
    .await
    .context("resolve track refs from file paths")?;

    let Some(playlist_id) = Playlist::find_id_by_path(pool, playlist_path)
        .await
        .context("find playlist by path")?
    else {
        // TODO: Create new playlist.
        bail!("playlist \"{playlist_path}\" not found");
    };

    // Modify playlist within a transaction.
    let mut tx = pool.begin().await?;
    let ignored_track_refs = match mode {
        ImportPlaylistMode::Append => {
            log::info!(
                "Appending {track_count} track(s) to playlist \"{playlist_path}\"",
                track_count = track_refs.len()
            );
            Playlist::append_tracks(&mut tx, playlist_id, track_refs)
                .await
                .context("append tracks to playlist")?
        }
        ImportPlaylistMode::Replace => {
            log::info!(
                "Replacing playlist \"{playlist_path}\" with {track_count} track(s)",
                track_count = track_refs.len()
            );
            Playlist::replace_tracks(&mut tx, playlist_id, track_refs)
                .await
                .context("replace tracks of playlist")?
        }
    };
    if !ignored_track_refs.is_empty() {
        log::warn!(
            "Ignored {ignored_count} duplicate track(s) in playlist \"{playlist_path}\"",
            ignored_count = ignored_track_refs.len()
        );
    }
    finish_transaction(tx, dry_run).await?;
    log_dry_run(dry_run);
    Ok(())
}

async fn restore_cues_and_loops_in_transaction(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    dry_run: bool,
    abort: &AtomicBool,
) -> sqlx::Result<batch::SyncCuesAndLoopsSummary> {
    let mut tx = pool.begin().await?;
    let summary =
        batch::restore_cues_and_loops_from_file_tags(&mut tx, resolver, dry_run, abort).await?;
    if dry_run || summary.aborted {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(summary)
}

fn log_sync_cues_and_loops_summary(summary: &batch::SyncCuesAndLoopsSummary, dry_run: bool) {
    let batch::SyncCuesAndLoopsSummary {
        updated,
        unchanged,
        skipped,
        failed,
        aborted,
    } = summary;
    let updated_label = if dry_run { "would update" } else { "updated" };
    let message = format!(
        "Tracks: {updated} {updated_label}, {unchanged} unchanged, {skipped} skipped, {failed} failed"
    );
    if *aborted {
        log::warn!("{message}, aborted");
    } else if *failed > 0 {
        log::warn!("{message}");
    } else {
        log::info!("{message}");
    }
}

/// Handles Ctrl+C (SIGINT) by setting the returned flag.
///
/// The operation should stop gracefully when the flag is set. Pressing
/// Ctrl+C again exits the process immediately.
fn install_abort_handler() -> Arc<AtomicBool> {
    let abort = Arc::new(AtomicBool::new(false));
    tokio::spawn({
        let abort = Arc::clone(&abort);
        async move {
            loop {
                if let Err(err) = tokio::signal::ctrl_c().await {
                    log::warn!("Failed to handle Ctrl+C: {err}");
                    return;
                }
                if abort.swap(true, Ordering::Relaxed) {
                    log::warn!("Exiting immediately");
                    // Conventional exit code for SIGINT.
                    std::process::exit(130);
                }
                log::warn!(
                    "Stopping after the current track, press Ctrl+C again to exit immediately"
                );
            }
        }
    });
    abort
}

async fn optimize_database(pool: &SqlitePool) {
    log::info!("Optimizing database...");
    match endjine::optimize_database(pool).await {
        Ok(()) => {
            log::info!("Optimized database");
        }
        Err(err) => {
            log::warn!("Failed to optimize database: {err}");
        }
    }
}
