// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{
    borrow::Cow,
    fs::File,
    io::{self, BufRead, BufReader},
    path::{self, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context as _, bail, ensure};
use clap::{
    Parser, Subcommand, ValueEnum,
    builder::{PathBufValueParser, TypedValueParser},
};
use futures_util::{StreamExt as _, TryStreamExt as _, stream::BoxStream};
use log::LevelFilter;
use sqlx::{Sqlite, SqlitePool, Transaction};

use endjine::{
    AlbumArt, FilePath, FileWriteMode, Historylist, HistorylistEntity, LibraryPath,
    MatchThresholds, PerformanceData, Playlist, PlaylistEntity, PreparelistEntity, RunMode,
    Smartlist, Track, TrackFileResolver, TrackId, batch, new_backup_file_path, open_database,
    resolve_playlist_track_refs_from_file_paths,
};

/// Default log level for debug builds.
#[cfg(debug_assertions)]
const DEFAULT_LOG_FILTER_LEVEL: LevelFilter = LevelFilter::Debug;

/// Reduce log verbosity for release builds.
#[cfg(not(debug_assertions))]
const DEFAULT_LOG_FILTER_LEVEL: LevelFilter = LevelFilter::Info;

mod m3u;
#[cfg(feature = "spotify")]
mod spotify;

const DEFAULT_DB_FILE: &str = "m.db";

#[derive(Debug, Subcommand)]
enum Command {
    #[command(flatten)]
    Library(LibraryCommand),
    /// Synchronize playlists with Spotify.
    #[cfg(feature = "spotify")]
    Spotify(spotify::SpotifyArgs),
}

// Commands that need the database. Not a doc comment, which would
// replace the description of the application.
#[derive(Debug, Subcommand)]
enum LibraryCommand {
    /// Scan database for consistency and missing or inaccessible track files (read-only).
    Analyze,
    /// Find missing or inaccessible track files (read-only).
    FindMissingTracks(MusicDirArgs),
    /// Relocate missing track files.
    ///
    /// Missing tracks are matched by their metadata against audio files
    /// that are not referenced by the database yet. Only unambiguous matches
    /// are relocated, and only if no other missing track matches the same file.
    /// Relocated tracks whose audio has probably changed are marked for reanalysis
    /// and metadata import by Engine DJ. Tracks that could not be relocated
    /// are listed at the end with the scores of their potential candidates.
    /// Tracks whose file is missing in an empty directory are skipped,
    /// because it might be the mount point of an unmounted volume.
    RelocateMissingTracks(RelocateMissingTracksArgs),
    /// Delete tracks whose files are missing.
    ///
    /// Deletes the tracks with their performance data, i.e. cue points,
    /// loops, and beat grids, and removes them from all playlists. Tracks
    /// whose path cannot be resolved or whose file is inaccessible are kept.
    /// Tracks whose file is missing in an empty directory are also kept,
    /// because it might be the mount point of an unmounted volume. Fails if
    /// none of the track files exists.
    /// Consider relocating missing tracks first. Engine DJ must be closed.
    DeleteMissingTracks(DeleteMissingTracksArgs),
    /// Import playlist from M3U file.
    ImportPlaylist(ImportPlaylistArgs),
    /// Delete all empty playlists.
    ///
    /// Playlists that contain or directly follow a smartlist are kept.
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
    /// Engine DJ must be closed.
    ///
    /// Press Ctrl+C once to abort, the database then remains unmodified.
    RestoreCuesAndLoops(RestoreCuesAndLoopsArgs),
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
struct RestoreCuesAndLoopsArgs {
    #[command(flatten)]
    sync: SyncCuesAndLoopsArgs,

    /// Don't create a backup of the database before restoring cue points and loops.
    #[arg(long, conflicts_with = "dry_run")]
    no_backup: bool,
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
    #[arg(long, value_parser = absolute_path_parser())]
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
    #[arg(long, value_parser = absolute_path_parser())]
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
        Ok(resolver.with_music_dir(music_dir.clone()))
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
    #[arg(long, value_parser = absolute_path_parser())]
    m3u_file: Option<PathBuf>,

    /// Base path for resolving relative M3U file paths.
    ///
    /// Optional. Defaults to the parent directory of the M3U file. A relative
    /// base path refers to the current directory.
    #[arg(long, value_parser = absolute_path_parser())]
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

    #[command(flatten)]
    music_dir: MusicDirArgs,
}

/// Parses paths that are relative to the current directory.
///
/// The library considers relative paths as relative to the library directory.
fn absolute_path_parser() -> impl TypedValueParser<Value = PathBuf> {
    PathBufValueParser::new().try_map(path::absolute::<PathBuf>)
}

#[derive(Debug, Parser)]
struct Args {
    /// Database file path.
    #[arg(long, default_value = DEFAULT_DB_FILE, value_parser = absolute_path_parser())]
    db_file: PathBuf,

    #[clap(subcommand)]
    command: Command,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::new()
        .filter_level(DEFAULT_LOG_FILTER_LEVEL)
        // Parse environment variables after configuring all default option(s).
        .parse_default_env()
        .init();

    let Args {
        db_file: db_file_path,
        command,
    } = Args::parse();

    match command {
        Command::Library(command) => run_library_command(&db_file_path, command).await,
        #[cfg(feature = "spotify")]
        Command::Spotify(args) => spotify::run(&db_file_path, &args).await,
    }
}

/// An opened library.
struct Library {
    pool: SqlitePool,
    path: LibraryPath,
}

async fn open_library(db_file_path: &Path) -> anyhow::Result<Library> {
    let (pool, info) = match open_database(db_file_path).await {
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

    let path = FilePath::import_path(db_file_path)
        .map_err(Into::into)
        .and_then(|db_file_path| LibraryPath::new(&db_file_path))
        .with_context(|| {
            format!(
                "determine library directory from database file path \"{db_file_path}\"",
                db_file_path = db_file_path.display()
            )
        })?;
    log::info!("Library directory: {path}");

    log::info!("Database UUID: {uuid}", uuid = info.uuid());

    Ok(Library { pool, path })
}

async fn run_library_command(db_file_path: &Path, command: LibraryCommand) -> anyhow::Result<()> {
    let Library {
        pool,
        path: library_path,
    } = open_library(db_file_path).await?;
    match command {
        LibraryCommand::Analyze => analyze(&pool).await?,
        LibraryCommand::FindMissingTracks(music_dir) => {
            let resolver = music_dir.track_file_resolver(library_path)?;
            find_track_file_issues(&pool, &resolver).await?;
        }
        LibraryCommand::RelocateMissingTracks(args) => {
            relocate_missing_tracks(&pool, db_file_path, library_path, args).await?;
        }
        LibraryCommand::DeleteMissingTracks(DeleteMissingTracksArgs {
            dry_run,
            no_backup,
            music_dir,
        }) => {
            let resolver = music_dir.track_file_resolver(library_path)?;
            let run_mode = run_mode(db_file_path, dry_run, no_backup)?;
            delete_missing_tracks(&pool, &resolver, &run_mode).await?;
        }
        LibraryCommand::DeleteEmptyPlaylists(DryRunArgs { dry_run }) => {
            playlist_delete_empty(&pool, dry_run).await?;
        }
        LibraryCommand::PurgeAlbumArt(DryRunArgs { dry_run }) => {
            album_art_purge_images(&pool, dry_run).await?;
        }
        LibraryCommand::ImportPlaylist(args) => {
            import_playlist(&pool, library_path, args).await?;
        }
        LibraryCommand::Housekeeping(DryRunArgs { dry_run }) => {
            housekeeping(&pool, dry_run).await?;
        }
        LibraryCommand::Optimize => {
            optimize_database(&pool).await?;
        }
        LibraryCommand::ExportCuesAndLoops(args) => {
            export_cues_and_loops(&pool, library_path, args).await?;
        }
        LibraryCommand::RestoreCuesAndLoops(args) => {
            restore_cues_and_loops(&pool, db_file_path, library_path, &args).await?;
        }
    }

    Ok(())
}

/// Changes are applied after backing up the database, unless disabled.
fn run_mode(db_file_path: &Path, dry_run: bool, no_backup: bool) -> anyhow::Result<RunMode> {
    if dry_run {
        return Ok(RunMode::DryRun);
    }
    let backup_file_path = (!no_backup)
        .then(|| new_backup_file_path(db_file_path))
        .transpose()?;
    Ok(RunMode::Apply { backup_file_path })
}

/// Scans all tables of the database.
///
/// Fails after scanning all tables if any row is unreadable.
async fn analyze(pool: &SqlitePool) -> anyhow::Result<()> {
    let mut unreadable_count = scan_rows("Track", Track::fetch_all(pool)).await
        + scan_rows("Playlist", Playlist::fetch_all(pool)).await
        + scan_rows("PlaylistEntity", PlaylistEntity::fetch_all(pool)).await;
    if is_table_available("Smartlist", Smartlist::is_available(pool).await)? {
        unreadable_count += scan_rows("Smartlist", Smartlist::fetch_all(pool)).await;
    }
    if is_table_available(
        "PreparelistEntity",
        PreparelistEntity::is_available(pool).await,
    )? {
        unreadable_count +=
            scan_rows("PreparelistEntity", PreparelistEntity::fetch_all(pool)).await;
    }
    if is_table_available("Historylist", Historylist::is_available(pool).await)? {
        unreadable_count += scan_rows("Historylist", Historylist::fetch_all(pool)).await
            + scan_rows("HistorylistEntity", HistorylistEntity::fetch_all(pool)).await;
    }
    unreadable_count += scan_rows("PerformanceData", PerformanceData::fetch_all(pool)).await;
    ensure!(
        unreadable_count == 0,
        "found {unreadable_count} unreadable row(s)"
    );
    Ok(())
}

/// Reads all rows to verify the schema definition.
///
/// Returns the number of unreadable rows.
async fn scan_rows<T>(label: &str, rows: BoxStream<'_, sqlx::Result<T>>) -> usize {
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
    err_count
}

/// Reports if an optional table does not exist in the database.
fn is_table_available(label: &str, is_available: sqlx::Result<bool>) -> anyhow::Result<bool> {
    let is_available = is_available.with_context(|| format!("find table {label}"))?;
    if !is_available {
        log::info!("{label}: Not available in database");
    }
    Ok(is_available)
}

async fn find_track_file_issues(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
) -> anyhow::Result<()> {
    log::info!("Track: Scanning for file issues...");
    batch::find_track_file_issues(pool, resolver)
        .try_for_each(|item| {
            log_track_file_issue(&item);
            std::future::ready(Ok(()))
        })
        .await
        .context("find track file issues")
}

fn log_track_file_issue(item: &batch::TrackFileIssueItem) {
    let batch::TrackFileIssueItem {
        db_id,
        db_path,
        file_issue,
    } = item;
    match file_issue {
        batch::TrackFileIssue::PathUnresolved(err) => {
            log::warn!("Track: Path \"{db_path}\" of track {db_id} is unresolvable: {err:#}");
        }
        batch::TrackFileIssue::FileMissing { file_path } => {
            log::warn!(
                "Track: File \"{file_path}\" of track {db_id} with path \"{db_path}\" is missing",
                file_path = file_path.display()
            );
        }
        batch::TrackFileIssue::FileError { file_path, err } => {
            log::warn!(
                "Track: File \"{file_path}\" of track {db_id} with path \"{db_path}\" is inaccessible: {err:#}",
                file_path = file_path.display()
            );
        }
    }
}

async fn relocate_missing_tracks(
    pool: &SqlitePool,
    db_file_path: &Path,
    library_path: LibraryPath,
    args: RelocateMissingTracksArgs,
) -> anyhow::Result<()> {
    let RelocateMissingTracksArgs {
        dry_run,
        base_dir,
        min_score,
        no_backup,
        music_dir,
    } = args;
    let resolver = music_dir.track_file_resolver(library_path)?;
    let thresholds = batch::RELOCATION_MATCH_THRESHOLDS.with_accept(min_score);
    let run_mode = run_mode(db_file_path, dry_run, no_backup)?;
    log::info!("Track: Relocating missing files with minimum score {min_score:.2}...");
    let summary =
        batch::relocate_missing_tracks(pool, &resolver, &base_dir, &thresholds, &run_mode)
            .await
            .context("relocate missing tracks")?;
    log_relocation_summary(&summary, &thresholds, dry_run);
    Ok(())
}

fn log_relocation_summary(
    summary: &batch::RelocateMissingTracksSummary,
    thresholds: &MatchThresholds,
    dry_run: bool,
) {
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
        let (reason, best_score) = match outcome {
            batch::RelocationOutcome::Relocated {
                file,
                score,
                reanalyze,
            } => {
                relocated += 1;
                let reanalyze_label = if *reanalyze {
                    reanalyze_count += 1;
                    ", audio probably changed, reanalyze and reimport metadata"
                } else {
                    ""
                };
                log::info!(
                    "Track: Relocating track {id} \"{artist_title}\" from \"{path}\" to \"{new_path}\" (score {score:.2}{reanalyze_label})",
                    new_path = file.track_path
                );
                continue;
            }
            batch::RelocationOutcome::Conflict {
                file,
                score,
                other_track_ids,
            } => {
                conflicting += 1;
                (conflict_reason(file, *score, other_track_ids), Some(*score))
            }
            batch::RelocationOutcome::Ambiguous { candidates } => {
                ambiguous += 1;
                (
                    ambiguous_reason(candidates, thresholds),
                    candidates.first().map(|(_, score)| *score),
                )
            }
            batch::RelocationOutcome::Unmatched => {
                unmatched += 1;
                (
                    format!(
                        "unmatched, no candidate with score {min_score:.2} or higher",
                        min_score = thresholds.candidate
                    ),
                    None,
                )
            }
            batch::RelocationOutcome::Unmatchable => {
                unmatchable += 1;
                ("unmatchable, insufficient metadata".to_owned(), None)
            }
        };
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
    let relocated_label = modified_label(dry_run, "relocated", "would be relocated");
    log::info!(
        "Track: {missing} missing, {relocated} {relocated_label} ({reanalyze_count} to be reanalyzed and reimported), {conflicting} conflicting, {ambiguous} ambiguous, {unmatched} unmatched, {unmatchable} unmatchable; {unreferenced} unreferenced file(s), {unreadable} unreadable, {unreadable_dirs} unreadable director(ies) skipped"
    );
}

fn conflict_reason(
    file: &batch::RelocationFile,
    score: f64,
    other_track_ids: &[TrackId],
) -> String {
    let other_track_ids = other_track_ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "conflict, candidate \"{new_path}\" ({score:.2}) also matches track(s) {other_track_ids}",
        new_path = file.track_path
    )
}

fn ambiguous_reason(
    candidates: &[(batch::RelocationFile, f64)],
    thresholds: &MatchThresholds,
) -> String {
    let reason = if candidates
        .iter()
        .all(|(_, score)| *score < thresholds.accept)
    {
        "below minimum score"
    } else {
        "ambiguous"
    };
    let candidates = candidates
        .iter()
        .map(|(file, score)| format!("\"{}\" ({score:.2})", file.track_path))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{reason}, candidate(s) {candidates}")
}

async fn delete_missing_tracks(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    run_mode: &RunMode,
) -> anyhow::Result<()> {
    let dry_run = run_mode.is_dry_run();
    log::info!("Track: Deleting tracks with missing files...");
    let deleted = batch::delete_missing_tracks(pool, resolver, run_mode)
        .await
        .context("delete missing tracks")?;
    let verb = modified_label(dry_run, "Deleted", "Would delete");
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
    log_dry_run(dry_run);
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
/// Nothing is modified if any step fails.
async fn housekeeping(pool: &SqlitePool, dry_run: bool) -> anyhow::Result<()> {
    in_transaction(pool, dry_run, async |tx| {
        let deleted = modified_label(dry_run, "Deleted", "Would delete");
        log::info!("PerformanceData: Deleting orphaned...");
        log_rows_affected(
            PerformanceData::delete_orphaned(&mut **tx).await,
            |count| format!("PerformanceData: {deleted} {count} orphaned row(s)"),
            "PerformanceData: No orphaned rows found",
        )
        .context("delete orphaned performance data")?;
        log::info!("Track: Resetting unused default album art...");
        log_rows_affected(
            Track::reset_unused_default_album_art(&mut **tx).await,
            |count| {
                let reset = modified_label(dry_run, "Reset", "Would reset");
                format!(
                    "Track: {reset} {count} row(s) with unused default album art \"{}\"",
                    Track::DEFAULT_ALBUM_ART
                )
            },
            "Track: No unused default album art found",
        )
        .context("reset unused default album art")?;
        log::info!("AlbumArt: Deleting unused...");
        log_rows_affected(
            AlbumArt::delete_unused(&mut **tx).await,
            |count| format!("AlbumArt: {deleted} {count} unused row(s)"),
            "AlbumArt: No unused found",
        )
        .context("delete unused album art")?;
        anyhow::Ok(())
    })
    .await?;
    log_dry_run(dry_run);
    Ok(())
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

/// Logs the result of a housekeeping step.
fn log_rows_affected(
    result: sqlx::Result<u64>,
    modified: impl FnOnce(u64) -> String,
    none: &str,
) -> sqlx::Result<()> {
    match result? {
        0 => log::info!("{none}"),
        rows_affected => log::info!("{}", modified(rows_affected)),
    }
    Ok(())
}

/// Runs an operation within a single transaction.
///
/// The transaction is rolled back if the operation fails and in a dry run.
async fn in_transaction<T, E>(
    pool: &SqlitePool,
    dry_run: bool,
    run: impl AsyncFnOnce(&mut Transaction<'static, Sqlite>) -> Result<T, E>,
) -> anyhow::Result<T>
where
    E: Into<anyhow::Error>,
{
    let mut tx = pool.begin().await.context("begin transaction")?;
    let result = run(&mut tx).await.map_err(Into::into)?;
    if dry_run {
        tx.rollback().await
    } else {
        tx.commit().await
    }
    .context("finish transaction")?;
    Ok(result)
}

async fn album_art_purge_images(pool: &SqlitePool, dry_run: bool) -> anyhow::Result<()> {
    log::info!("AlbumArt: Purging images...");
    let purged_count = in_transaction(pool, dry_run, batch::purge_album_art)
        .await
        .context("purge album art")?;
    let purged = modified_label(dry_run, "Purged", "Would purge");
    log::info!("AlbumArt: {purged} {purged_count} image(s)");
    log_dry_run(dry_run);
    Ok(())
}

async fn playlist_delete_empty(pool: &SqlitePool, dry_run: bool) -> anyhow::Result<()> {
    log::info!("Playlist: Deleting empty...");
    let deleted_count = in_transaction(pool, dry_run, async |tx| {
        Playlist::delete_all_empty(tx).await
    })
    .await
    .context("delete empty playlists")?;
    let deleted = modified_label(dry_run, "Deleted", "Would delete");
    log::info!("Playlist: {deleted} {deleted_count} empty");
    log_dry_run(dry_run);
    Ok(())
}

fn import_m3u(
    reader: impl BufRead,
    entry_base_path: Option<&Path>,
) -> anyhow::Result<Vec<FilePath>> {
    m3u::read_entries(reader)
        .context("read M3U file")?
        .map(|entry| import_m3u_entry(entry?, entry_base_path))
        .collect()
}

fn import_m3u_entry(entry: m3u::Entry, entry_base_path: Option<&Path>) -> anyhow::Result<FilePath> {
    let mut file_path = m3u_entry_to_file_path(entry).context("M3U entry file path")?;
    if file_path.is_relative() {
        let Some(entry_base_path) = entry_base_path else {
            bail!(
                "unresolved relative file path \"{file_path}\"",
                file_path = file_path.display()
            );
        };
        file_path = entry_base_path.join(file_path);
    }
    FilePath::import_path(&file_path).map_err(Into::into)
}

fn m3u_entry_to_file_path(entry: m3u::Entry) -> anyhow::Result<PathBuf> {
    match entry {
        m3u::Entry::Path(file_path) => Ok(file_path),
        m3u::Entry::Url(url) => {
            let Ok(file_path) = url.to_file_path() else {
                bail!("URL \"{url}\" is not a (local) file path");
            };
            Ok(file_path)
        }
    }
}

/// Reads the track file paths from an M3U file or stdin.
fn read_track_file_paths_from_m3u_file(
    m3u_file_path: Option<&Path>,
    m3u_base_path: Option<&Path>,
) -> anyhow::Result<Vec<FilePath>> {
    // Defaults to the directory that contains the M3U file.
    let m3u_base_path = m3u_base_path.or_else(|| m3u_file_path?.parent());
    if let Some(m3u_base_path) = m3u_base_path {
        log::info!(
            "M3U base path: {m3u_base_path}",
            m3u_base_path = m3u_base_path.display()
        );
    }

    let track_file_paths = if let Some(m3u_file_path) = m3u_file_path {
        File::open(m3u_file_path)
            .context("open M3U file")
            .and_then(|file| import_m3u(BufReader::new(file), m3u_base_path))
    } else {
        import_m3u(io::stdin().lock(), m3u_base_path)
    }
    .context("import track file paths")?;
    log::info!(
        "Imported {count} track file path(s) from M3U playlist",
        count = track_file_paths.len()
    );
    Ok(track_file_paths)
}

/// The name of the M3U file without extension.
fn default_playlist_path(m3u_file: &Path) -> Option<&str> {
    // The name might contain additional dots, which are not part of the extension.
    m3u_file.file_stem()?.to_str()
}

async fn import_playlist(
    pool: &SqlitePool,
    library_path: LibraryPath,
    args: ImportPlaylistArgs,
) -> anyhow::Result<()> {
    let ImportPlaylistArgs {
        dry_run,
        playlist_path,
        mode,
        m3u_file,
        m3u_base_path,
        music_dir,
    } = args;
    let resolver = music_dir.track_file_resolver(library_path)?;
    let mode = mode.unwrap_or_default();
    let Some(playlist_path) = playlist_path.map(Cow::Owned).or_else(|| {
        m3u_file
            .as_deref()
            .and_then(default_playlist_path)
            .map(Cow::Borrowed)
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
        let track_file_paths =
            read_track_file_paths_from_m3u_file(m3u_file.as_deref(), m3u_base_path.as_deref())?;
        import_playlist_from_track_file_paths(
            pool,
            &resolver,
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
    Ok(())
}

async fn import_playlist_from_track_file_paths(
    pool: &SqlitePool,
    resolver: &TrackFileResolver,
    playlist_path: &str,
    mode: ImportPlaylistMode,
    track_file_paths: impl IntoIterator<Item = FilePath>,
    dry_run: bool,
) -> anyhow::Result<()> {
    let track_refs = resolve_playlist_track_refs_from_file_paths(pool, resolver, track_file_paths)
        .await
        .context("resolve track refs from file paths")?;

    // TODO: Create new playlist if not found.
    let playlist_id = Playlist::load_id_by_path(pool, playlist_path).await?;

    // Modify playlist within a transaction.
    let ignored_track_refs = in_transaction(pool, dry_run, async |tx| {
        anyhow::Ok(match mode {
            ImportPlaylistMode::Append => {
                log::info!(
                    "Appending {track_count} track(s) to playlist \"{playlist_path}\"",
                    track_count = track_refs.len()
                );
                Playlist::append_tracks(tx, playlist_id, track_refs)
                    .await
                    .context("append tracks to playlist")?
            }
            ImportPlaylistMode::Replace => {
                log::info!(
                    "Replacing playlist \"{playlist_path}\" with {track_count} track(s)",
                    track_count = track_refs.len()
                );
                Playlist::replace_tracks(tx, playlist_id, track_refs)
                    .await
                    .context("replace tracks of playlist")?
            }
        })
    })
    .await?;
    if !ignored_track_refs.is_empty() {
        log::warn!(
            "Ignored {ignored_count} duplicate track(s) in playlist \"{playlist_path}\"",
            ignored_count = ignored_track_refs.len()
        );
    }
    log_dry_run(dry_run);
    Ok(())
}

async fn export_cues_and_loops(
    pool: &SqlitePool,
    library_path: LibraryPath,
    args: ExportCuesAndLoopsArgs,
) -> anyhow::Result<()> {
    let ExportCuesAndLoopsArgs {
        sync: args,
        in_place,
    } = args;
    let resolver = args.music_dir.track_file_resolver(library_path)?;
    let dry_run = args.dry_run;
    let export_mode = if dry_run {
        batch::ExportMode::DryRun
    } else {
        let write_mode = if in_place {
            log::info!("Modifying files in place");
            FileWriteMode::InPlace
        } else {
            FileWriteMode::CopyAndReplace
        };
        batch::ExportMode::Apply { write_mode }
    };
    let abort = install_abort_handler();
    log::info!("Exporting cue points and loops into file tags...");
    let summary = batch::export_cues_and_loops_to_file_tags(pool, &resolver, export_mode, &abort)
        .await
        .context("export cue points and loops")?;
    log_sync_cues_and_loops_summary(&summary, dry_run);
    if summary.aborted {
        bail!("aborted");
    }
    Ok(())
}

async fn restore_cues_and_loops(
    pool: &SqlitePool,
    db_file_path: &Path,
    library_path: LibraryPath,
    args: &RestoreCuesAndLoopsArgs,
) -> anyhow::Result<()> {
    let RestoreCuesAndLoopsArgs {
        sync: SyncCuesAndLoopsArgs { dry_run, music_dir },
        no_backup,
    } = args;
    let dry_run = *dry_run;
    let resolver = music_dir.track_file_resolver(library_path)?;
    let run_mode = run_mode(db_file_path, dry_run, *no_backup)?;
    let abort = install_abort_handler();
    log::info!("Restoring cue points and loops from file tags...");
    let summary = batch::restore_cues_and_loops_from_file_tags(pool, &resolver, &run_mode, &abort)
        .await
        .context("restore cue points and loops")?;
    log_sync_cues_and_loops_summary(&summary, dry_run);
    if summary.aborted {
        bail!("aborted, the database has not been modified");
    }
    Ok(())
}

fn log_sync_cues_and_loops_summary(summary: &batch::SyncCuesAndLoopsSummary, dry_run: bool) {
    let batch::SyncCuesAndLoopsSummary {
        updated,
        unchanged,
        skipped,
        failed,
        aborted,
    } = summary;
    let updated_label = modified_label(dry_run, "updated", "would update");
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

async fn optimize_database(pool: &SqlitePool) -> anyhow::Result<()> {
    log::info!("Optimizing database...");
    endjine::optimize_database(pool)
        .await
        .context("optimize database")?;
    log::info!("Optimized database");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use sqlx::sqlite::SqliteConnectOptions;

    use super::*;

    #[test]
    fn import_m3u_entries_with_file_urls() {
        let (root, root_url) = if cfg!(windows) {
            ("C:\\", "C:/")
        } else {
            ("/", "")
        };
        let song = Path::new(root).join("DJ").join("My Song.mp3");
        let m3u = format!(
            "#EXTM3U\nfile:///{root_url}DJ/My%20Song.mp3\nFILE:/{root_url}DJ/My%20Song.mp3\nfile://localhost/{root_url}DJ/My%20Song.mp3\nMy%20Song.mp3\nfile:My Song.mp3\n"
        );
        let base_path = Path::new(root).join("Base");
        let file_paths = import_m3u(m3u.as_bytes(), Some(&base_path)).unwrap();
        let expected = [
            song.clone(),
            song.clone(),
            song,
            base_path.join("My%20Song.mp3"),
            base_path.join("file:My Song.mp3"),
        ]
        .map(|path| FilePath::import_path(&path).unwrap());
        assert_eq!(file_paths, expected);

        assert!(import_m3u("https://example.com/a.mp3".as_bytes(), Some(&base_path)).is_err());
    }

    #[test]
    fn import_m3u_with_utf8_bom() {
        let base_path = std::env::current_dir().unwrap();
        let expected = [FilePath::import_path(base_path.join("a.mp3")).unwrap()];
        for m3u in [
            "\u{feff}#EXTM3U\na.mp3\n",
            "\u{feff}a.mp3",
            "#EXTM3U\na.mp3\n",
            "a.mp3",
        ] {
            let file_paths = import_m3u(m3u.as_bytes(), Some(&base_path)).unwrap();
            assert_eq!(file_paths, expected, "{m3u:?}");
        }
        for m3u in ["", "\u{feff}", "\n"] {
            assert_eq!(import_m3u(m3u.as_bytes(), None).unwrap(), [], "{m3u:?}");
        }
    }

    #[test]
    fn path_args_are_absolute() {
        let current_dir = std::env::current_dir().unwrap();
        let args = Args::parse_from([
            "endjine",
            "import-playlist",
            "--m3u-file",
            "dir/set.m3u",
            "--m3u-base-path",
            "base",
        ]);
        assert_eq!(args.db_file, current_dir.join(DEFAULT_DB_FILE));
        let Command::Library(LibraryCommand::ImportPlaylist(args)) = args.command else {
            unreachable!();
        };
        assert_eq!(args.m3u_file, Some(current_dir.join("dir").join("set.m3u")));
        assert_eq!(args.m3u_base_path, Some(current_dir.join("base")));

        let args = Args::parse_from([
            "endjine",
            "--db-file",
            "a/m.db",
            "relocate-missing-tracks",
            "--base-dir",
            "new",
            "--music-dir",
            "music",
        ]);
        assert_eq!(args.db_file, current_dir.join("a").join("m.db"));
        let Command::Library(LibraryCommand::RelocateMissingTracks(args)) = args.command else {
            unreachable!();
        };
        assert_eq!(args.base_dir, current_dir.join("new"));
        assert_eq!(args.music_dir.music_dir, Some(current_dir.join("music")));
    }

    #[tokio::test]
    async fn back_up_database_before_restoring_cues_and_loops() {
        let base_dir =
            std::env::temp_dir().join(format!("endjine-cli-test-restore-{}", std::process::id()));
        for (extra_args, backup_count) in [(&[][..], 1), (&["--no-backup"], 0), (&["--dry-run"], 0)]
        {
            let db_dir = base_dir.join("Engine Library").join("Database2");
            fs::create_dir_all(&db_dir).unwrap();
            let db_file_path = db_dir.join(DEFAULT_DB_FILE);
            let options = SqliteConnectOptions::new()
                .filename(&db_file_path)
                .create_if_missing(true);
            let pool = SqlitePool::connect_with(options).await.unwrap();
            sqlx::raw_sql(
                r#"CREATE TABLE "Track" ("id" INTEGER,"path" TEXT);
                CREATE TABLE "PerformanceData" ("trackId" INTEGER,"trackData" BLOB,"quickCues" BLOB,"loops" BLOB,"activeOnLoadLoops" INTEGER);"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            let library_path =
                LibraryPath::new(&FilePath::import_path(&db_file_path).unwrap()).unwrap();
            let args = Args::parse_from(
                ["endjine", "restore-cues-and-loops"]
                    .iter()
                    .chain(extra_args),
            );
            let Command::Library(LibraryCommand::RestoreCuesAndLoops(args)) = args.command else {
                unreachable!();
            };

            let result = restore_cues_and_loops(&pool, &db_file_path, library_path, &args).await;
            pool.close().await;
            let file_count = fs::read_dir(&db_dir).unwrap().count();
            fs::remove_dir_all(&base_dir).unwrap();
            result.unwrap();
            assert_eq!(file_count, 1 + backup_count, "{extra_args:?}");
        }
        // Nothing is modified by a dry run.
        assert!(
            Args::try_parse_from([
                "endjine",
                "restore-cues-and-loops",
                "--dry-run",
                "--no-backup"
            ])
            .is_err()
        );
    }

    #[tokio::test]
    async fn read_only_checks_report_database_errors() {
        // All tables are missing.
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        assert!(analyze(&pool).await.is_err());

        let db_file_path = std::env::current_dir()
            .unwrap()
            .join("Engine Library")
            .join("Database2")
            .join(DEFAULT_DB_FILE);
        let library_path =
            LibraryPath::new(&FilePath::import_path(&db_file_path).unwrap()).unwrap();
        let resolver = TrackFileResolver::new(library_path);
        assert!(find_track_file_issues(&pool, &resolver).await.is_err());
    }

    #[test]
    fn is_table_available_reports_errors() {
        assert!(is_table_available("Table", Ok(true)).unwrap());
        assert!(!is_table_available("Table", Ok(false)).unwrap());
        assert!(is_table_available("Table", Err(sqlx::Error::PoolTimedOut)).is_err());
    }

    #[test]
    fn default_playlist_path_without_extension() {
        for (m3u_file, expected) in [
            ("Vol. 1.m3u", "Vol. 1"),
            ("dir.d/Parent;Child.m3u8", "Parent;Child"),
            ("Playlist", "Playlist"),
        ] {
            assert_eq!(default_playlist_path(Path::new(m3u_file)), Some(expected));
        }
    }
}
