// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

mod find_track_file_issues;
pub use self::find_track_file_issues::{
    TrackFileIssue, TrackFileIssueItem, find_track_file_issues,
};

mod purge_album_art;
pub use self::purge_album_art::purge_album_art;

#[cfg(feature = "file-tags")]
mod sync_cues_and_loops;
#[cfg(feature = "file-tags")]
pub use self::sync_cues_and_loops::{
    SyncCuesAndLoopsSummary, export_cues_and_loops_to_file_tags,
    restore_cues_and_loops_from_file_tags,
};
