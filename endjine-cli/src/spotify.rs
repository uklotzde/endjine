// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Synchronization of playlists with Spotify.

use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, bail, ensure};
use clap::{Args, Subcommand, ValueEnum};
use sqlx::SqlitePool;

use endjine::{
    FilePath, LibraryPath, Playlist, Track, import_track_file_path,
    playlist_sync::{
        InitialSync, MappingStore, MatchThresholds, Side, SyncReport, SyncState, UnpairedTrack,
    },
    spotify::{
        SpotifyClient, SpotifySyncParams,
        auth::{DEFAULT_REDIRECT_PORT, login, redirect_uri},
        parse_spotify_id, parse_spotify_track_uri, sync_spotify_playlist,
    },
};

use crate::MusicDirArgs;

#[derive(Debug, Args)]
pub(crate) struct SpotifyArgs {
    /// File with the Spotify access token.
    ///
    /// Optional. Defaults to "spotify/token.json" in the "endjine"
    /// configuration directory.
    #[arg(long, global = true)]
    token_file: Option<PathBuf>,

    /// File with the mappings between local and Spotify tracks.
    ///
    /// Optional. Shared by all playlists. Defaults to "spotify/mappings.json"
    /// in the "endjine" configuration directory.
    #[arg(long, global = true)]
    mapping_file: Option<PathBuf>,

    #[command(subcommand)]
    command: SpotifyCommand,
}

impl SpotifyArgs {
    /// Checks if the command needs the database.
    pub(crate) const fn needs_database(&self) -> bool {
        !matches!(self.command, SpotifyCommand::Login(_))
    }
}

#[derive(Debug, Subcommand)]
enum SpotifyCommand {
    /// Authorize access to your Spotify playlists.
    ///
    /// Needs an app in the Spotify developer dashboard with the redirect URI
    /// `http://127.0.0.1:<port>/callback`. Opens the authorization page in the
    /// browser and stores the token for subsequent commands.
    Login(LoginArgs),

    /// Synchronize a local playlist with a Spotify playlist in both directions.
    ///
    /// Merges additions, removals, and reordering of both playlists since the
    /// last synchronization. Tracks without a counterpart on the other side
    /// stay in place and are reported for manual post-processing, see the
    /// "map" command.
    ///
    /// Only reports the changes unless --apply is given.
    Sync(SyncArgs),

    /// Map a local track to a Spotify track manually, or ignore a track.
    ///
    /// Manual mappings are never overridden by automatic matching.
    Map(MapArgs),
}

#[derive(Debug, Args)]
struct LoginArgs {
    /// Client id of your Spotify app.
    #[arg(long, env = "SPOTIFY_CLIENT_ID")]
    client_id: String,

    /// Port of the redirect URI on the loopback interface.
    #[arg(long, default_value_t = DEFAULT_REDIRECT_PORT)]
    redirect_port: u16,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum InitialArg {
    /// Replace the Spotify playlist with the local playlist.
    Local,
    /// Replace the local playlist with the Spotify playlist.
    Spotify,
    /// Combine both playlists.
    Union,
}

impl From<InitialArg> for InitialSync {
    fn from(from: InitialArg) -> Self {
        match from {
            InitialArg::Local => Self::Local,
            InitialArg::Spotify => Self::Remote,
            InitialArg::Union => Self::Union,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SideArg {
    Local,
    Spotify,
}

impl From<SideArg> for Side {
    fn from(from: SideArg) -> Self {
        match from {
            SideArg::Local => Self::Local,
            SideArg::Spotify => Self::Remote,
        }
    }
}

#[derive(Debug, Args)]
struct SyncArgs {
    /// Path of the local playlist in the playlist hierarchy.
    ///
    /// Path segments are separated by semicolons (';'), e.g. "Parent;Child".
    #[arg(long)]
    playlist_path: String,

    /// The Spotify playlist: URL, URI, or id.
    ///
    /// The playlist must be owned by you.
    #[arg(long)]
    spotify_playlist: String,

    /// How to combine both playlists for the first synchronization.
    ///
    /// Required for the first synchronization, ignored afterwards.
    #[arg(long, value_enum)]
    initial: Option<InitialArg>,

    /// The side that wins conflicting changes.
    #[arg(long, value_enum, default_value = "local")]
    prefer: SideArg,

    /// Apply the changes.
    ///
    /// Otherwise only report what would be changed. Automatic matches
    /// are stored in any case.
    #[arg(long)]
    apply: bool,

    /// Don't create a backup of the database before applying changes.
    #[arg(long, requires = "apply")]
    no_backup: bool,

    /// Don't search Spotify for local tracks that are not in the Spotify playlist.
    #[arg(long)]
    no_search: bool,

    /// Minimum score in the range [0, 1] for accepting a match automatically.
    #[arg(long, default_value_t = MatchThresholds::default().accept)]
    min_score: f64,

    /// File with the state of the last synchronization.
    ///
    /// Optional. Defaults to "spotify/playlists/<id>.json" in the "endjine"
    /// configuration directory.
    #[arg(long)]
    state_file: Option<PathBuf>,

    /// File for the report in JSON format.
    ///
    /// Optional. Defaults to the state file with the extension ".report.json".
    #[arg(long)]
    report_file: Option<PathBuf>,

    #[command(flatten)]
    music_dir: MusicDirArgs,
}

#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("track").required(true).multiple(true).args(["local", "spotify"]))]
struct MapArgs {
    /// The local track: path of the audio file or path in the database.
    #[arg(long)]
    local: Option<String>,

    /// The Spotify track: URL, URI, or id.
    #[arg(long)]
    spotify: Option<String>,

    /// Ignore the given track for synchronization.
    #[arg(long, conflicts_with = "unmap")]
    ignore: bool,

    /// Remove the mapping of the given track.
    #[arg(long)]
    unmap: bool,
}

fn config_dir() -> anyhow::Result<PathBuf> {
    let Some(config_dir) = dirs::config_dir() else {
        bail!("unknown configuration directory");
    };
    Ok(config_dir.join("endjine").join("spotify"))
}

fn token_file(args: &SpotifyArgs) -> anyhow::Result<PathBuf> {
    args.token_file
        .clone()
        .map_or_else(|| Ok(config_dir()?.join("token.json")), Ok)
}

fn mapping_file(args: &SpotifyArgs) -> anyhow::Result<PathBuf> {
    args.mapping_file
        .clone()
        .map_or_else(|| Ok(config_dir()?.join("mappings.json")), Ok)
}

/// Runs a command that doesn't need the database.
pub(crate) async fn run_without_database(args: &SpotifyArgs) -> anyhow::Result<()> {
    match &args.command {
        SpotifyCommand::Login(LoginArgs {
            client_id,
            redirect_port,
        }) => {
            let token_file = token_file(args)?;
            log::info!(
                "The redirect URI \"{redirect_uri}\" must be registered for your Spotify app",
                redirect_uri = redirect_uri(*redirect_port)
            );
            let token = login(client_id, *redirect_port, |url| {
                println!("Open the following URL in your browser to authorize access:\n\n{url}\n");
            })
            .await
            .context("log in to Spotify")?;
            token.save(&token_file)?;
            log::info!(
                "Stored Spotify token in \"{token_file}\"",
                token_file = token_file.display()
            );
            Ok(())
        }
        SpotifyCommand::Sync(_) | SpotifyCommand::Map(_) => unreachable!("needs database"),
    }
}

/// Runs a command with the database.
pub(crate) async fn run(
    pool: &SqlitePool,
    db_file_path: &Path,
    library_path: LibraryPath,
    args: &SpotifyArgs,
) -> anyhow::Result<()> {
    match &args.command {
        SpotifyCommand::Login(_) => run_without_database(args).await,
        SpotifyCommand::Sync(sync_args) => {
            sync(pool, db_file_path, library_path, args, sync_args).await
        }
        SpotifyCommand::Map(map_args) => map(pool, &library_path, args, map_args).await,
    }
}

async fn sync(
    pool: &SqlitePool,
    db_file_path: &Path,
    library_path: LibraryPath,
    args: &SpotifyArgs,
    sync_args: &SyncArgs,
) -> anyhow::Result<()> {
    let SyncArgs {
        playlist_path,
        spotify_playlist,
        initial,
        prefer,
        apply,
        no_backup,
        no_search,
        min_score,
        state_file,
        report_file,
        music_dir,
    } = sync_args;
    ensure!(
        (0.0..=1.0).contains(min_score),
        "the minimum score must be in the range [0, 1]"
    );
    let spotify_playlist_id = parse_spotify_id(spotify_playlist, "playlist")?;
    let resolver = music_dir.track_file_resolver(library_path)?;
    let Some(local_playlist_id) = Playlist::find_id_by_path(pool, playlist_path)
        .await
        .context("find playlist by path")?
    else {
        bail!("playlist \"{playlist_path}\" not found");
    };

    let state_file = state_file.clone().map_or_else(
        || {
            Ok::<_, anyhow::Error>(
                config_dir()?
                    .join("playlists")
                    .join(format!("{spotify_playlist_id}.json")),
            )
        },
        Ok,
    )?;
    let report_file = report_file
        .clone()
        .unwrap_or_else(|| state_file.with_extension("report.json"));
    let state = SyncState::load(&state_file).context("load sync state")?;
    let initial = match (&state, initial) {
        (Some(_), _) => InitialSync::default(),
        (None, Some(initial)) => (*initial).into(),
        (None, None) => {
            bail!(
                "first synchronization of this playlist: specify how to combine both playlists with --initial"
            );
        }
    };

    let mapping_file = mapping_file(args)?;
    let mut mappings = MappingStore::load(&mapping_file).context("load mappings")?;
    let mut client = SpotifyClient::new(token_file(args)?)?;

    if *apply && !no_backup {
        backup_database(pool, db_file_path).await?;
    }

    let thresholds = MatchThresholds {
        accept: *min_score,
        ..Default::default()
    };
    let params = SpotifySyncParams {
        resolver: &resolver,
        local_playlist_path: playlist_path,
        local_playlist_id,
        spotify_playlist_id: &spotify_playlist_id,
        initial,
        preferred: (*prefer).into(),
        thresholds,
        search: !no_search,
        apply: *apply,
    };
    let result =
        sync_spotify_playlist(pool, &mut client, &mut mappings, state.as_ref(), &params).await;

    // Store automatic matches even if the synchronization failed.
    if mappings.is_modified() {
        mappings.save(&mapping_file).context("save mappings")?;
        log::info!(
            "Stored mappings in \"{mapping_file}\"",
            mapping_file = mapping_file.display()
        );
    }
    let outcome = result?;

    outcome.report.save(&report_file).context("save report")?;
    log_report(&outcome.report);
    log::info!(
        "Stored report in \"{report_file}\"",
        report_file = report_file.display()
    );
    if let Some(state) = outcome.state {
        state.save(&state_file).context("save sync state")?;
        log::info!(
            "Stored sync state in \"{state_file}\"",
            state_file = state_file.display()
        );
    } else {
        log::info!("Dry run: nothing has been modified, use --apply to apply the changes");
    }
    Ok(())
}

/// Creates a consistent copy of the database next to the database file.
async fn backup_database(pool: &SqlitePool, db_file_path: &Path) -> anyhow::Result<()> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut backup_file_name = db_file_path
        .file_name()
        .context("missing database file name")?
        .to_os_string();
    backup_file_name.push(format!(".backup-{timestamp}"));
    let backup_file_path = db_file_path.with_file_name(backup_file_name);
    let Some(backup_file_path_str) = backup_file_path.to_str() else {
        bail!("unsupported backup file path");
    };
    sqlx::query("VACUUM INTO ?1")
        .bind(backup_file_path_str)
        .execute(pool)
        .await
        .context("back up database")?;
    log::info!(
        "Backed up database into \"{backup_file_path}\"",
        backup_file_path = backup_file_path.display()
    );
    Ok(())
}

fn log_unpaired(side: &str, unpaired: &[UnpairedTrack]) {
    if unpaired.is_empty() {
        return;
    }
    log::warn!(
        "{side}: {count} track(s) without counterpart",
        count = unpaired.len()
    );
    for UnpairedTrack {
        track,
        reason,
        candidates,
        message,
    } in unpaired
    {
        let position = track
            .position
            .map_or_else(String::new, |position| format!("#{} ", position + 1));
        let message = message
            .as_deref()
            .map_or_else(String::new, |message| format!(": {message}"));
        log::warn!(
            "  {position}{track} ({reason:?}{message})",
            track = track.describe()
        );
        for candidate in candidates {
            log::warn!(
                "    candidate {track} (score {score:.2})",
                track = candidate.track.describe(),
                score = candidate.score
            );
        }
    }
}

fn log_report(report: &SyncReport) {
    let verb = if report.applied { "" } else { "would be " };
    for (side, changes) in [
        ("Local", &report.local_changes),
        ("Spotify", &report.remote_changes),
    ] {
        if changes.is_empty() {
            log::info!("{side}: unchanged");
        } else {
            log::info!(
                "{side}: {added} track(s) {verb}added, {removed} {verb}removed{reordered}",
                added = changes.added.len(),
                removed = changes.removed.len(),
                reordered = if changes.reordered {
                    format!(", {verb}reordered")
                } else {
                    String::new()
                }
            );
        }
    }
    log_unpaired("Local", &report.local_unpaired);
    log_unpaired("Spotify", &report.remote_unpaired);
    if !report.remote_duplicates.is_empty() {
        log::warn!(
            "Spotify: {count} duplicate(s) {verb}removed",
            count = report.remote_duplicates.len()
        );
    }
    for conflict in &report.conflicts {
        log::warn!("Conflict: {conflict:?}");
    }
    if report.local_ignored > 0 || report.remote_ignored > 0 {
        log::info!(
            "Ignored: {local} local, {remote} Spotify track(s)",
            local = report.local_ignored,
            remote = report.remote_ignored
        );
    }
    if report.needs_attention() {
        log::warn!(
            "Use \"spotify map\" to pair or ignore unpaired tracks manually, see the report for details"
        );
    }
}

/// Converts a local track argument into the key of the track.
async fn local_track_key(
    pool: &SqlitePool,
    library_path: &LibraryPath,
    local: &str,
) -> anyhow::Result<String> {
    if local.starts_with("uri:") || local.starts_with("track:") {
        return Ok(local.to_owned());
    }
    let path = import_track_file_path(library_path, FilePath::import_path(local))
        .with_context(|| format!("import track file path \"{local}\""))?;
    if Track::find_ref_by_path(pool, &path).await?.is_none() {
        bail!("track \"{path}\" not found in the library");
    }
    Ok(path.into_owned().into_string())
}

async fn map(
    pool: &SqlitePool,
    library_path: &LibraryPath,
    args: &SpotifyArgs,
    map_args: &MapArgs,
) -> anyhow::Result<()> {
    let MapArgs {
        local,
        spotify,
        ignore,
        unmap,
    } = map_args;
    let local = if let Some(local) = local {
        Some(local_track_key(pool, library_path, local).await?)
    } else {
        None
    };
    let spotify = spotify
        .as_deref()
        .map(parse_spotify_track_uri)
        .transpose()?;
    let mapping_file = mapping_file(args)?;
    let mut mappings = MappingStore::load(&mapping_file).context("load mappings")?;
    match (local.as_deref(), spotify.as_deref()) {
        (Some(local), Some(spotify)) => {
            ensure!(
                !ignore && !unmap,
                "--ignore and --unmap need a single track"
            );
            mappings.set_manual(local, spotify);
            log::info!("Mapped local track \"{local}\" to {spotify}");
        }
        (Some(local), None) => {
            if *ignore {
                mappings.ignore_local(local);
                log::info!("Ignoring local track \"{local}\"");
            } else if *unmap {
                if !mappings.remove_local(local) {
                    log::info!("Local track \"{local}\" is not mapped");
                }
            } else {
                bail!("specify the Spotify track, --ignore, or --unmap");
            }
        }
        (None, Some(spotify)) => {
            if *ignore {
                mappings.ignore_remote(spotify);
                log::info!("Ignoring Spotify track {spotify}");
            } else if *unmap {
                if !mappings.remove_remote(spotify) {
                    log::info!("Spotify track {spotify} is not mapped");
                }
            } else {
                bail!("specify the local track, --ignore, or --unmap");
            }
        }
        (None, None) => unreachable!("required by clap"),
    }
    if mappings.is_modified() {
        mappings.save(&mapping_file).context("save mappings")?;
        log::info!(
            "Stored mappings in \"{mapping_file}\"",
            mapping_file = mapping_file.display()
        );
    }
    Ok(())
}
