// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Report of a synchronization for manual post-processing.

use std::{collections::HashSet, fmt, hash::Hash, path::Path};

use serde::Serialize;

use super::{
    merge::{MergeConflict, Side},
    state::PairKey,
};
use crate::json_file::write_json_file;

/// A track in the report.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ReportTrack {
    /// Key for referencing the track, e.g. in manual mappings.
    pub key: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,

    /// Zero-based position in the playlist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<usize>,
}

impl ReportTrack {
    /// Short description for log messages.
    #[must_use]
    pub fn describe(&self) -> String {
        match (&self.artist, &self.title) {
            (Some(artist), Some(title)) => format!("{artist} - {title} [{}]", self.key),
            (None, Some(title)) => format!("{title} [{}]", self.key),
            _ => self.key.clone(),
        }
    }
}

/// A candidate of an ambiguous match.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReportCandidate {
    pub track: ReportTrack,
    pub score: f64,
}

/// Why a track has not been paired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnpairedReason {
    /// No suitable candidate found.
    NotFound,

    /// Multiple candidates with similar scores.
    Ambiguous,

    /// The best candidate is already paired with a different track.
    CandidateAlreadyPaired,

    /// The metadata is insufficient for matching.
    InsufficientMetadata,

    /// The track of a local playlist entry is missing in the library.
    Missing,

    /// The item could not be synchronized, e.g. a local file or a podcast
    /// episode in the remote playlist.
    Unsupported,

    /// Failed to search for candidates.
    Failed,
}

/// A track that has not been paired.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnpairedTrack {
    pub track: ReportTrack,
    pub reason: UnpairedReason,

    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<ReportCandidate>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl UnpairedTrack {
    #[must_use]
    pub const fn new(track: ReportTrack, reason: UnpairedReason) -> Self {
        Self {
            track,
            reason,
            candidates: Vec::new(),
            message: None,
        }
    }

    #[must_use]
    pub fn with_message(self, message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            ..self
        }
    }

    #[must_use]
    pub fn with_candidates(self, candidates: Vec<ReportCandidate>) -> Self {
        Self { candidates, ..self }
    }
}

/// A conflict that has been resolved automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ReportConflict {
    /// Removed on one side and moved on the other side, the removal wins.
    RemovedAndMoved { pair: PairKey, removed_on: Side },

    /// Moved on both sides, the position of the winner is used.
    MovedOnBothSides { pair: PairKey, winner: Side },
}

impl From<MergeConflict<PairKey>> for ReportConflict {
    fn from(from: MergeConflict<PairKey>) -> Self {
        match from {
            MergeConflict::RemovedAndMoved { item, removed_on } => Self::RemovedAndMoved {
                pair: item,
                removed_on,
            },
            MergeConflict::MovedOnBothSides { item, winner } => {
                Self::MovedOnBothSides { pair: item, winner }
            }
        }
    }
}

/// Changes of one side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SideChanges {
    pub added: Vec<String>,
    pub removed: Vec<String>,

    /// The order has changed.
    pub reordered: bool,
}

impl SideChanges {
    /// Compares the current and the target contents of a side.
    #[must_use]
    pub fn between<K>(current: &[K], target: &[K]) -> Self
    where
        K: Eq + Hash + fmt::Display,
    {
        let current_set = current.iter().collect::<HashSet<_>>();
        let target_set = target.iter().collect::<HashSet<_>>();
        let added = target
            .iter()
            .filter(|key| !current_set.contains(key))
            .map(ToString::to_string)
            .collect();
        let removed = current
            .iter()
            .filter(|key| !target_set.contains(key))
            .map(ToString::to_string)
            .collect();
        let reordered = !current
            .iter()
            .filter(|key| target_set.contains(key))
            .eq(target.iter().filter(|key| current_set.contains(key)));
        Self {
            added,
            removed,
            reordered,
        }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && !self.reordered
    }
}

/// Report of a synchronization.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SyncReport {
    pub local_playlist: String,
    pub remote_playlist: String,

    /// The changes have been applied, i.e. this was not a dry run.
    pub applied: bool,

    /// Local tracks without a remote counterpart.
    pub local_unpaired: Vec<UnpairedTrack>,

    /// Remote tracks without a local counterpart.
    pub remote_unpaired: Vec<UnpairedTrack>,

    /// Remote duplicates that are removed, keeping the first occurrence.
    pub remote_duplicates: Vec<ReportTrack>,

    /// Number of ignored local tracks.
    pub local_ignored: usize,

    /// Number of ignored remote tracks.
    pub remote_ignored: usize,

    pub conflicts: Vec<ReportConflict>,

    pub local_changes: SideChanges,
    pub remote_changes: SideChanges,
}

impl SyncReport {
    /// Writes the report into a JSON file.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_json_file(path, self)
    }

    /// Checks if manual post-processing is needed.
    #[must_use]
    pub const fn needs_attention(&self) -> bool {
        !self.local_unpaired.is_empty()
            || !self.remote_unpaired.is_empty()
            || !self.conflicts.is_empty()
    }
}
