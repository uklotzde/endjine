// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

mod find_track_file_issues;
use self::find_track_file_issues::find_missing_track_ids;
pub use self::find_track_file_issues::{
    TrackFileIssue, TrackFileIssueItem, find_track_file_issues,
};

mod delete_missing_tracks;
pub use self::delete_missing_tracks::{DeletedTrack, delete_missing_tracks};

mod purge_album_art;
pub use self::purge_album_art::purge_album_art;

mod sync_cues_and_loops;
pub use self::sync_cues_and_loops::{
    SyncCuesAndLoopsSummary, export_cues_and_loops_to_file_tags,
    restore_cues_and_loops_from_file_tags,
};

mod relocate_missing_tracks;
pub use self::relocate_missing_tracks::{
    MissingTrack, RELOCATION_MATCH_THRESHOLDS, RelocateMissingTracksSummary, RelocatedTrack,
    RelocationFile, RelocationOutcome, relocate_missing_tracks,
};

pub use crate::track_matching::MatchThresholds;
