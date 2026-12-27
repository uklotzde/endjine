// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Finding candidates for matching by the words of their metadata.

use std::collections::HashMap;

use super::{
    matching::{
        MatchOutcome, MatchThresholds, TrackMetadata, match_score_at_least, select_best_match,
    },
    normalize::has_same_version_words,
};

/// Words that occur in more tracks are not used for finding candidates,
/// unless all words of a track are that common.
const MAX_TRACKS_PER_WORD: usize = 500;

/// Metadata of tracks, indexed for finding candidates.
#[derive(Debug)]
pub(crate) struct MetadataIndex {
    metadata: Vec<TrackMetadata>,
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

impl MetadataIndex {
    #[must_use]
    pub(crate) fn new(metadata: Vec<TrackMetadata>) -> Self {
        let mut by_word = HashMap::<String, Vec<usize>>::new();
        for (index, metadata) in metadata.iter().enumerate() {
            for word in metadata_words(metadata) {
                // Most words are already indexed and don't need to be allocated.
                let Some(indexes) = by_word.get_mut(word) else {
                    by_word.insert(word.to_owned(), vec![index]);
                    continue;
                };
                // Words might occur repeatedly in the same track.
                if indexes.last() != Some(&index) {
                    indexes.push(index);
                }
            }
        }
        Self { metadata, by_word }
    }

    /// The indexed metadata.
    #[must_use]
    pub(crate) fn metadata(&self) -> &[TrackMetadata] {
        &self.metadata
    }

    /// Indexes of all tracks that share at least one word with the given metadata.
    ///
    /// Other tracks could not reach the minimum similarity of both
    /// the title and the artists. Common words are ignored.
    #[must_use]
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

    /// Indexes of the best candidates with at least the minimum score.
    ///
    /// Sorted by descending score.
    #[must_use]
    pub(crate) fn best_candidates(
        &self,
        metadata: &TrackMetadata,
        min_score: f64,
        max_count: usize,
    ) -> Vec<usize> {
        let mut scored = self
            .candidate_indexes(metadata)
            .into_iter()
            .filter_map(|index| {
                match_score_at_least(metadata, &self.metadata[index], min_score)
                    .map(|score| (index, score.score))
            })
            .collect::<Vec<_>>();
        scored.sort_by(|(_, lhs), (_, rhs)| rhs.total_cmp(lhs));
        scored.truncate(max_count);
        scored.into_iter().map(|(index, _)| index).collect()
    }

    /// Finds the same version of a track by its metadata.
    ///
    /// Only the candidates by [`MetadataIndex::candidate_indexes()`]
    /// are compared. The indexes of the outcome refer to
    /// the indexed metadata.
    ///
    /// Tracks are ignored if only one of the titles contains a word like
    /// "live" or "instrumental". Such a word hardly affects the similarity
    /// of long titles.
    #[must_use]
    pub(crate) fn find_same_version(
        &self,
        metadata: &TrackMetadata,
        thresholds: &MatchThresholds,
    ) -> MatchOutcome {
        let mut indexes = self.candidate_indexes(metadata);
        indexes
            .retain(|&index| has_same_version_words(&metadata.title, &self.metadata[index].title));
        select_best_match(
            metadata,
            indexes.iter().map(|&index| &self.metadata[index]),
            thresholds,
        )
        .map_index(|index| indexes[index])
    }
}
