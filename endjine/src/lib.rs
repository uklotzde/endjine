// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

#![expect(rustdoc::invalid_rust_codeblocks)] // Do not interpret code blocks, e.g. license comments.
#![doc = include_str!("../README.md")]

mod album_art;
pub use self::album_art::{AlbumArt, AlbumArtId};

#[cfg(feature = "file-tags")]
mod audio_file_comment;
#[cfg(feature = "file-tags")]
pub use self::audio_file_comment::{
    FileWriteMode, read_audio_file_comment, update_audio_file_comment,
};

#[cfg(feature = "file-tags")]
mod audio_file_isrc;
#[cfg(feature = "file-tags")]
pub use self::audio_file_isrc::read_audio_file_isrc;

#[cfg(feature = "batch")]
pub mod batch;

mod changelog;
pub use self::changelog::{ChangeLog, ChangeLogId};

mod database;
#[cfg(any(feature = "batch", feature = "playlist-sync"))]
pub use self::database::RunMode;
pub use self::database::{backup_database, new_backup_file_path, open_database, optimize_database};

mod db_id;
pub(crate) use self::db_id::db_id;

mod db_uuid;
pub use self::db_uuid::DbUuid;
pub(crate) use self::db_uuid::db_uuid;

mod file_path;
pub use self::file_path::{FilePath, NonUtf8PathError};

mod historylist;
pub use self::historylist::{Historylist, HistorylistEntity, HistorylistEntityId, HistorylistId};

mod information;
pub use self::information::{
    Information, InformationId, SCHEMA_VERSION_MAJOR, SCHEMA_VERSION_MINOR, SCHEMA_VERSION_PATCH,
    SchemaVersion,
};

#[cfg(feature = "playlist-sync")]
mod json_file;

mod library_path;
pub use self::library_path::LibraryPath;

mod pack;
pub use self::pack::{Pack, PackId, PackUuid};

mod performance;
pub use self::performance::{
    Color, CuesAndLoops, CuesAndLoopsColumns, GIGTAG_FACET, GigTag, Loop, MainCue, PerformanceData,
    QuickCue, SLOT_COUNT, UNSET_SAMPLE_OFFSET, decode_track_data_sample_rate, is_gigtag,
};

mod playlist;
pub use self::playlist::{
    PLAYLIST_PATH_SEGMENT_SEPARATOR, Playlist, PlaylistAllChildren, PlaylistAllParent,
    PlaylistEntity, PlaylistEntityId, PlaylistId, PlaylistPath,
    concat_playlist_path_segments_to_string, is_valid_playlist_path_segment,
    resolve_playlist_track_refs_from_file_paths,
};

#[cfg(feature = "playlist-sync")]
#[cfg_attr(
    not(feature = "spotify"),
    allow(
        dead_code,
        unused_imports,
        reason = "only partially used without synchronizing with Spotify"
    )
)]
pub mod playlist_sync;

mod preparelist;
pub use self::preparelist::{PreparelistEntity, PreparelistEntityId};

mod smartlist;
pub use self::smartlist::{
    Smartlist, SmartlistRules, SmartlistRulesItem, SmartlistRulesMatch, SmartlistUuid,
};

#[cfg(feature = "spotify")]
pub mod spotify;

#[cfg(feature = "file-tags")]
mod temp_file;
#[cfg(feature = "file-tags")]
pub use self::temp_file::TEMP_FILE_SUFFIX;

#[cfg(test)]
#[cfg_attr(
    not(feature = "batch"),
    allow(dead_code, reason = "only partially used without all features")
)]
mod test_db;

#[cfg(test)]
mod test_dir;

#[cfg(test)]
mod test_path;

#[cfg(all(test, any(feature = "batch", feature = "playlist-sync")))]
mod test_rng;

mod track;
pub use self::track::{
    OriginTrackRef, RELATIVE_MUSIC_DIR_PATH, Track, TrackFileResolver, TrackId,
    import_track_file_path,
};

#[cfg(any(feature = "batch", feature = "playlist-sync"))]
#[cfg_attr(
    not(all(feature = "batch", feature = "playlist-sync")),
    allow(
        dead_code,
        unused_imports,
        reason = "partially used by relocating tracks or synchronizing playlists"
    )
)]
mod track_matching;
#[cfg(any(feature = "batch", feature = "playlist-sync"))]
pub use self::track_matching::{MatchThresholds, VersionMatching};

mod unix_timestamp;
pub use self::unix_timestamp::UnixTimestamp;
