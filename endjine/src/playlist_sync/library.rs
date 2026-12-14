// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Matching remote tracks with the local library.

use std::collections::HashMap;

use futures_util::future;

use crate::OriginTrackRef;

use crate::track_matching::{
    MatchOutcome, MatchThresholds, MetadataIndex, TrackMetadata, match_score_at_least,
    select_best_match,
};

use super::{isrc::LocalIsrcs, local::LocalTrack};

/// Number of the best candidates whose ISRC is compared.
const MAX_ISRC_CANDIDATES: usize = 5;

/// The local library, prepared for matching.
#[derive(Debug)]
pub(crate) struct LocalLibrary {
    tracks: Vec<LocalTrack>,
    index: MetadataIndex,
    by_key: HashMap<String, usize>,
}

impl LocalLibrary {
    #[must_use]
    pub(crate) fn new(tracks: Vec<LocalTrack>) -> Self {
        let index = MetadataIndex::new(tracks.iter().map(|track| track.metadata(None)).collect());
        let by_key = tracks
            .iter()
            .enumerate()
            .map(|(index, track)| (track.key.clone(), index))
            .collect();
        Self {
            tracks,
            index,
            by_key,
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

    /// Finds a track in the library.
    ///
    /// The best candidates by metadata are compared by their ISRC, which is
    /// only read for them. The indexes of the outcome refer
    /// to [`LocalLibrary::tracks()`].
    pub(crate) async fn find(
        &self,
        metadata: &TrackMetadata,
        thresholds: &MatchThresholds,
        isrcs: &LocalIsrcs<'_>,
    ) -> MatchOutcome {
        let has_isrc = !metadata.isrcs.is_empty();
        let mut scored = self
            .index
            .candidate_indexes(metadata)
            .into_iter()
            .filter_map(|index| {
                match_score_at_least(
                    metadata,
                    &self.index.metadata()[index],
                    thresholds.candidate,
                )
                .map(|score| (index, score.score))
            })
            .collect::<Vec<_>>();
        scored.sort_by(|(_, lhs), (_, rhs)| rhs.total_cmp(lhs));
        scored.truncate(MAX_ISRC_CANDIDATES);
        let indexes = scored
            .into_iter()
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let candidates = future::join_all(indexes.iter().map(|&index| async move {
            let candidate = self.index.metadata()[index].clone();
            if has_isrc {
                let isrc = isrcs.get(&self.tracks[index]).await;
                candidate.with_isrc(isrc.as_deref())
            } else {
                candidate
            }
        }))
        .await;
        select_best_match(metadata, &candidates, thresholds).map_index(|index| indexes[index])
    }
}
