// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of playlists with external playlists.
//!
//! Independent of the external source:
//!
//! - Normalization and fuzzy matching of tracks by their metadata.
//! - Persistent [mappings](MappingStore) between local and remote tracks.
//! - Three-way merge of ordered lists relative to the [state](SyncState)
//!   of the previous synchronization.
//! - Planning of the target contents of both sides, keeping
//!   unpaired tracks in place.
//! - Edit operations for transforming a remote list.
//! - [Reports](SyncReport) for manual post-processing.

mod edit;
#[cfg(test)]
pub(crate) use self::edit::move_range;
pub(crate) use self::edit::{ListEdit, plan_list_edits};

mod library;
pub(crate) use self::library::LocalLibrary;

mod local;
pub use self::local::local_track_key;
pub(crate) use self::local::{
    LocalPlaylistItem, LocalTrack, load_local_playlist, load_local_tracks,
};

mod matching;
pub use self::matching::MatchThresholds;
pub(crate) use self::matching::{MatchOutcome, TrackMetadata, select_best_match};

mod merge;
pub(crate) use self::merge::MergeConflict;
pub use self::merge::Side;

mod normalize;
pub(crate) use self::normalize::normalize_isrc;

mod plan;
pub use self::plan::InitialSync;
pub(crate) use self::plan::{SideItem, SyncPlan, plan_sync};

mod report;
pub use self::report::{
    ReportCandidate, ReportConflict, ReportTrack, SideChanges, SyncReport, UnpairedReason,
    UnpairedTrack,
};

mod state;
pub use self::state::{Mapping, MappingStatus, MappingStore, PairKey, SyncState};

#[cfg(test)]
mod test_rng;
