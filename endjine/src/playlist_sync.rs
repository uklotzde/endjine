// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of playlists with external playlists.
//!
//! Independent of the external source:
//!
//! - Fuzzy matching of tracks by their metadata, see [`MatchThresholds`].
//! - Pairing of the tracks of both playlists, using the local library
//!   and searching the remote service.
//! - Persistent [mappings](MappingStore) between local and remote tracks.
//! - Three-way merge of ordered lists relative to the [state](SyncState)
//!   of the previous synchronization.
//! - Planning of the target contents of both sides, keeping
//!   unpaired tracks in place.
//! - Edit operations for transforming a remote list.
//! - Reading, modifying, and verifying both playlists, with detection of
//!   concurrent modifications.
//! - [Reports](SyncReport) for manual post-processing.

mod edit;
#[cfg(test)]
pub(crate) use self::edit::move_range;
pub(crate) use self::edit::{ListEdit, plan_list_edits};

mod isrc;

mod library;
pub(crate) use self::library::LocalLibrary;

mod local;
pub use self::local::local_track_key;
pub(crate) use self::local::{
    LocalPlaylistItem, LocalTrack, load_local_playlist, load_local_playlist_keys, load_local_tracks,
};

pub use crate::track_matching::MatchThresholds;
pub(crate) use crate::track_matching::{MatchOutcome, TrackMetadata, select_best_match};

mod merge;
pub use self::merge::{MergeConflict, Side};

mod pairing;
pub(crate) use self::pairing::{
    Entries, LocalEntry, PairingParams, RemoteCandidate, RemoteEntry, RemoteSearch, RemoteTrack,
    SearchTerms, Status, pair_entries,
};

mod plan;
pub use self::plan::InitialSync;
pub(crate) use self::plan::{SideItem, SideKey, SyncPlan, plan_sync, target_keys};

mod report;
pub use self::report::{
    ReportCandidate, ReportTrack, SideChanges, SyncReport, UnpairedReason, UnpairedTrack,
};

mod state;
pub use self::state::{Mapping, MappingStatus, MappingStore, PairKey, SyncState};

mod sync;
pub use self::sync::SyncParams;
pub(crate) use self::sync::{RemoteItem, RemotePlaylist, RemotePlaylistInfo, sync_playlist};
#[cfg(test)]
pub(crate) use self::sync::{plan_remote_edits, remote_entries};
