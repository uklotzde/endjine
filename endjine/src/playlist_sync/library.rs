// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Matching remote tracks with the local library.

use std::{cell::OnceCell, collections::HashMap};

use futures_util::future;

use crate::OriginTrackRef;

use crate::track_matching::{
    MatchOutcome, MatchThresholds, MetadataIndex, TrackMetadata, select_best_match,
};

use super::{isrc::LocalIsrcs, local::LocalTrack};

/// Number of the best candidates whose ISRC is compared.
const MAX_ISRC_CANDIDATES: usize = 5;

/// The current key of a local track that has been stored with its reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CurrentKey<'a> {
    /// The key has not changed, or the reference is either unknown or ambiguous.
    Unchanged,

    /// The same track has a different key, e.g. after relocating its file.
    Changed(&'a str),

    /// The library no longer contains the referenced track.
    ///
    /// The key might belong to a different track by now.
    Orphaned,
}

/// The keys of all tracks by their [`LocalTrack::ref_key()`].
///
/// The key is `None` if multiple tracks share the same reference.
#[derive(Debug)]
pub(crate) struct KeysByRef<'a>(HashMap<String, Option<&'a str>>);

impl<'a> KeysByRef<'a> {
    /// Finds the current key of a track by its stored key and reference.
    #[must_use]
    pub(crate) fn current_key(&self, key: &str, local_ref: Option<&str>) -> CurrentKey<'a> {
        let Self(keys_by_ref) = self;
        let Some(local_ref) = local_ref else {
            return CurrentKey::Unchanged;
        };
        match keys_by_ref.get(local_ref) {
            Some(Some(current)) if *current != key => CurrentKey::Changed(current),
            Some(_) => CurrentKey::Unchanged,
            None => CurrentKey::Orphaned,
        }
    }
}

/// The local library, prepared for matching.
#[derive(Debug)]
pub(crate) struct LocalLibrary {
    tracks: Vec<LocalTrack>,
    /// Only built when needed for matching.
    index: OnceCell<MetadataIndex>,
    by_key: HashMap<String, usize>,
}

impl LocalLibrary {
    #[must_use]
    pub(crate) fn new(tracks: Vec<LocalTrack>) -> Self {
        let by_key = tracks
            .iter()
            .enumerate()
            .map(|(index, track)| (track.key.clone(), index))
            .collect();
        Self {
            tracks,
            index: OnceCell::new(),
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

    #[must_use]
    pub(crate) fn keys_by_ref(&self) -> KeysByRef<'_> {
        let mut keys_by_ref = HashMap::<String, Option<&str>>::new();
        for track in &self.tracks {
            keys_by_ref
                .entry(LocalTrack::ref_key(&track.track_ref))
                .and_modify(|key| *key = None)
                .or_insert(Some(&track.key));
        }
        KeysByRef(keys_by_ref)
    }

    /// Checks if the library contains a track with the given key.
    #[must_use]
    pub(crate) fn contains(&self, key: &str) -> bool {
        self.by_key.contains_key(key)
    }

    fn index(&self) -> &MetadataIndex {
        self.index.get_or_init(|| {
            MetadataIndex::new(
                self.tracks
                    .iter()
                    .map(|track| track.metadata(None))
                    .collect(),
            )
        })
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
        let library_index = self.index();
        let indexes = library_index.best_candidates(
            metadata,
            thresholds.min_relevant_score(),
            thresholds.version_matching,
            MAX_ISRC_CANDIDATES,
        );
        let candidates = future::join_all(indexes.iter().map(|&index| async move {
            let candidate = library_index.metadata()[index].clone();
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

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use crate::{
        DbUuid, TrackFileResolver, TrackId,
        test_path::{library_path, root_path},
    };

    use super::*;

    #[test]
    fn accepts_scores_below_the_default_candidate_threshold() {
        let track_ref = OriginTrackRef {
            id: TrackId::new(1),
            db_uuid: DbUuid::nil(),
        };
        // Without a path no file is read.
        let library = LocalLibrary::new(vec![LocalTrack {
            key: LocalTrack::key(None, None, &track_ref),
            track_ref,
            path: None,
            title: Some("Song".to_owned()),
            artist: Some("Artist".to_owned()),
            album: None,
            remixer: None,
            length: Some(200),
        }]);
        let resolver = TrackFileResolver::new(library_path(root_path()));
        let isrcs = LocalIsrcs::new(&resolver);
        let find = |wanted: &TrackMetadata, thresholds: &MatchThresholds| {
            library
                .find(wanted, thresholds, &isrcs)
                .now_or_never()
                .expect("no pending file access")
        };
        // Same title by a different artist.
        let wanted = TrackMetadata::new("Song", ["Unknown"], Some(200.0), None);

        let defaults = MatchThresholds::default();
        assert_eq!(find(&wanted, &defaults), MatchOutcome::Unmatched);
        // Also if only the accepted score has been lowered.
        for thresholds in [
            defaults.with_accept(0.4),
            MatchThresholds {
                accept: 0.4,
                ..defaults
            },
        ] {
            let outcome = find(&wanted, &thresholds);
            assert!(
                matches!(outcome, MatchOutcome::Matched { index: 0, .. }),
                "{outcome:?}"
            );
        }
    }
}
