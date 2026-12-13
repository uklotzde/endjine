// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Matching remote tracks with the local library.

use std::collections::HashMap;

use crate::OriginTrackRef;

use super::{
    local::LocalTrack,
    matching::{
        MatchOutcome, MatchThresholds, TrackMetadata, match_score_at_least, select_best_match,
    },
};

/// Number of the best candidates whose ISRC is compared.
const MAX_ISRC_CANDIDATES: usize = 5;

/// Words that occur in more tracks are not used for finding candidates,
/// unless all words of a track are that common.
const MAX_TRACKS_PER_WORD: usize = 500;

/// The local library, prepared for matching.
#[derive(Debug)]
pub(crate) struct LocalLibrary {
    tracks: Vec<LocalTrack>,
    metadata: Vec<TrackMetadata>,
    by_key: HashMap<String, usize>,
    /// Indexes of the tracks by the words of their title and artists.
    by_word: HashMap<String, Vec<usize>>,
}

/// Words of the title and the artists.
fn metadata_words(metadata: &TrackMetadata) -> impl Iterator<Item = &str> {
    metadata
        .artists
        .iter()
        .chain(std::iter::once(&metadata.title))
        .flat_map(|text| text.split(' '))
        .filter(|word| !word.is_empty())
}

impl LocalLibrary {
    #[must_use]
    pub(crate) fn new(tracks: Vec<LocalTrack>) -> Self {
        let metadata = tracks
            .iter()
            .map(|track| track.metadata(None))
            .collect::<Vec<_>>();
        let by_key = tracks
            .iter()
            .enumerate()
            .map(|(index, track)| (track.key.clone(), index))
            .collect();
        let mut by_word = HashMap::<String, Vec<usize>>::new();
        for (index, metadata) in metadata.iter().enumerate() {
            for word in metadata_words(metadata) {
                let indexes = by_word.entry(word.to_owned()).or_default();
                // Words might occur repeatedly in the same track.
                if indexes.last() != Some(&index) {
                    indexes.push(index);
                }
            }
        }
        Self {
            tracks,
            metadata,
            by_key,
            by_word,
        }
    }

    #[must_use]
    pub(crate) fn tracks(&self) -> &[LocalTrack] {
        &self.tracks
    }

    #[must_use]
    pub(crate) fn track_ref(&self, key: &str) -> Option<OriginTrackRef> {
        self.by_key
            .get(key)
            .map(|&index| self.tracks[index].track_ref)
    }

    /// Indexes of all tracks that share at least one word with the given metadata.
    ///
    /// Other tracks could not reach the minimum similarity of both
    /// the title and the artists. Common words are ignored.
    fn candidate_indexes(&self, metadata: &TrackMetadata) -> Vec<usize> {
        let postings = metadata_words(metadata)
            .filter_map(|word| self.by_word.get(word))
            .collect::<Vec<_>>();
        let rare_postings = postings
            .iter()
            .filter(|indexes| indexes.len() <= MAX_TRACKS_PER_WORD)
            .copied()
            .collect::<Vec<_>>();
        let selected = if rare_postings.is_empty() {
            postings
                .into_iter()
                .min_by_key(|indexes| indexes.len())
                .into_iter()
                .collect()
        } else {
            rare_postings
        };
        let mut indexes = selected.into_iter().flatten().copied().collect::<Vec<_>>();
        indexes.sort_unstable();
        indexes.dedup();
        indexes
    }

    /// Finds a track in the library.
    ///
    /// The best candidates by metadata are compared by their ISRC, which is
    /// read with `read_isrc`. The indexes of the outcome refer
    /// to [`LocalLibrary::tracks()`].
    #[must_use]
    pub(crate) fn find(
        &self,
        metadata: &TrackMetadata,
        thresholds: &MatchThresholds,
        read_isrc: impl Fn(&LocalTrack) -> Option<String>,
    ) -> MatchOutcome {
        let mut scored = self
            .candidate_indexes(metadata)
            .into_iter()
            .filter_map(|index| {
                match_score_at_least(metadata, &self.metadata[index], thresholds.candidate)
                    .map(|score| (index, score.score))
            })
            .collect::<Vec<_>>();
        scored.sort_by(|(_, lhs), (_, rhs)| rhs.total_cmp(lhs));
        scored.truncate(MAX_ISRC_CANDIDATES);
        let indexes = scored
            .into_iter()
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let candidates = indexes
            .iter()
            .map(|&index| {
                if metadata.isrc.is_none() {
                    return self.metadata[index].clone();
                }
                let track = &self.tracks[index];
                track.metadata(read_isrc(track).as_deref())
            })
            .collect::<Vec<_>>();
        match select_best_match(metadata, &candidates, thresholds) {
            MatchOutcome::Matched { index, score } => MatchOutcome::Matched {
                index: indexes[index],
                score,
            },
            MatchOutcome::Ambiguous { candidates } => MatchOutcome::Ambiguous {
                candidates: candidates
                    .into_iter()
                    .map(|(index, score)| (indexes[index], score))
                    .collect(),
            },
            MatchOutcome::Unmatched => MatchOutcome::Unmatched,
        }
    }
}
