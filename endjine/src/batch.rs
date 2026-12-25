// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

mod find_track_file_issues;
use self::find_track_file_issues::find_missing_track_ids;
pub use self::find_track_file_issues::{
    MissingTrack, TrackFileIssue, TrackFileIssueItem, find_track_file_issues,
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
    RELOCATION_MATCH_THRESHOLDS, RelocateMissingTracksSummary, RelocatedTrack, RelocationFile,
    RelocationOutcome, relocate_missing_tracks,
};

/// Maximum number of files that are read concurrently.
const MAX_CONCURRENT_FILE_READS: usize = 8;

/// Reads multiple files concurrently.
///
/// Returns the results in the order of the files. Blocking file I/O.
fn read_files_concurrently<T, R>(files: &[T], read_file: impl Fn(&T) -> R + Sync) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    let next_index = AtomicUsize::new(0);
    let read_next_files = || {
        let mut results = Vec::new();
        loop {
            let index = next_index.fetch_add(1, Ordering::Relaxed);
            let Some(file) = files.get(index) else {
                return results;
            };
            results.push((index, read_file(file)));
        }
    };
    let mut results = thread::scope(|scope| {
        let threads = (0..files.len().min(MAX_CONCURRENT_FILE_READS))
            .map(|_| scope.spawn(read_next_files))
            .collect::<Vec<_>>();
        threads
            .into_iter()
            .flat_map(|thread| thread.join().expect("no panic"))
            .collect::<Vec<_>>()
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_results_are_in_order() {
        for count in [0, 1, MAX_CONCURRENT_FILE_READS, 1000] {
            let files = (0..count).collect::<Vec<_>>();
            assert_eq!(files, read_files_concurrently(&files, |file| *file));
        }
    }
}
