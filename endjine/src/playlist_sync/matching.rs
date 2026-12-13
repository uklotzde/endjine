// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Fuzzy matching of tracks by their metadata.

use std::cmp::Ordering;

use itertools::Itertools as _;
use strsim::sorensen_dice;

use super::normalize::{normalize_isrc, normalize_text, normalize_title, split_artists};

/// Metadata of a track for matching.
///
/// Prepared once from the raw metadata and then compared repeatedly.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TrackMetadata {
    /// Normalized title without featured artists and ignored decorations.
    pub title: String,

    /// Normalized artist names, including featured artists from the title.
    pub artists: Vec<String>,

    /// Normalized album title.
    pub album: Option<String>,

    /// Duration in seconds.
    pub duration_secs: Option<f64>,

    /// Normalized ISRC.
    pub isrc: Option<String>,
}

impl TrackMetadata {
    /// Replaces the ISRC.
    #[must_use]
    pub(crate) fn with_isrc(self, isrc: Option<&str>) -> Self {
        Self {
            isrc: isrc.and_then(normalize_isrc),
            ..self
        }
    }

    /// Prepares metadata for matching.
    ///
    /// `artists` might contain multiple names in a single string that
    /// are split by common separators.
    #[must_use]
    pub(crate) fn new<'a>(
        title: &str,
        artists: impl IntoIterator<Item = &'a str>,
        album: Option<&str>,
        duration_secs: Option<f64>,
        isrc: Option<&str>,
    ) -> Self {
        let title = normalize_title(title);
        let artists = artists
            .into_iter()
            .flat_map(split_artists)
            .chain(title.featured_artists)
            .unique()
            .collect();
        Self {
            title: title.title,
            artists,
            album: album.map(normalize_text).filter(|album| !album.is_empty()),
            duration_secs: duration_secs.filter(|secs| *secs > 0.0),
            isrc: isrc.and_then(normalize_isrc),
        }
    }

    /// Checks if the metadata is sufficient for matching.
    #[must_use]
    pub(crate) const fn is_matchable(&self) -> bool {
        self.isrc.is_some() || (!self.title.is_empty() && !self.artists.is_empty())
    }
}

/// Maximum duration difference in seconds that is considered as equal.
///
/// Accounts for rounding and different encodings.
const DURATION_TOLERANCE_SECS: f64 = 3.0;

/// Duration difference in seconds that is considered as a mismatch.
const DURATION_MISMATCH_SECS: f64 = 15.0;

const TITLE_WEIGHT: f64 = 0.45;
const ARTIST_WEIGHT: f64 = 0.35;
const DURATION_WEIGHT: f64 = 0.20;

/// Similarity below which the title is considered as a mismatch.
const MIN_TITLE_SIMILARITY: f64 = 0.7;

/// Similarity below which the artists are considered as a mismatch.
const MIN_ARTIST_SIMILARITY: f64 = 0.6;

/// Score that is assigned to a mismatch.
const MISMATCH_SCORE: f64 = 0.5;

/// Result of comparing two tracks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MatchScore {
    /// Overall similarity in the range [0, 1].
    pub score: f64,

    /// Both tracks have the same ISRC.
    pub isrc_match: bool,

    /// Absolute duration difference in seconds, if both are known.
    pub duration_diff_secs: Option<f64>,
}

/// Compares two tracks.
#[cfg(test)]
#[must_use]
fn match_score(lhs: &TrackMetadata, rhs: &TrackMetadata) -> MatchScore {
    match_score_at_least(lhs, rhs, f64::NEG_INFINITY).expect("any score")
}

/// Compares two tracks, but only if they reach a minimum score.
///
/// Cheaper than computing the full score for rejecting mismatches,
/// if the minimum score exceeds the score of a mismatch.
#[must_use]
pub(crate) fn match_score_at_least(
    lhs: &TrackMetadata,
    rhs: &TrackMetadata,
    min_score: f64,
) -> Option<MatchScore> {
    let duration_diff_secs = lhs
        .duration_secs
        .zip(rhs.duration_secs)
        .map(|(lhs, rhs)| (lhs - rhs).abs());
    let isrc_match = lhs.isrc.is_some() && lhs.isrc == rhs.isrc;
    let score = if isrc_match {
        1.0
    } else {
        // Mismatches are rejected before the expensive comparisons.
        let reject_mismatch = min_score > MISMATCH_SCORE;
        let duration_mismatch =
            duration_diff_secs.is_some_and(|diff| diff >= DURATION_MISMATCH_SECS);
        if reject_mismatch && duration_mismatch {
            return None;
        }
        let title_similarity = text_similarity(&lhs.title, &rhs.title);
        if reject_mismatch && title_similarity < MIN_TITLE_SIMILARITY {
            return None;
        }
        let artist_similarity = artist_similarity(&lhs.artists, &rhs.artists);
        let mut score = TITLE_WEIGHT * title_similarity + ARTIST_WEIGHT * artist_similarity;
        if let Some(diff) = duration_diff_secs {
            score += DURATION_WEIGHT * duration_similarity(diff);
        } else {
            // Redistribute the weight if the duration is unknown.
            score /= TITLE_WEIGHT + ARTIST_WEIGHT;
        }
        if duration_mismatch
            || title_similarity < MIN_TITLE_SIMILARITY
            || artist_similarity < MIN_ARTIST_SIMILARITY
        {
            score = score.min(MISMATCH_SCORE);
        }
        score
    };
    (score >= min_score).then_some(MatchScore {
        score,
        isrc_match,
        duration_diff_secs,
    })
}

fn duration_similarity(diff_secs: f64) -> f64 {
    if diff_secs <= DURATION_TOLERANCE_SECS {
        return 1.0;
    }
    (1.0 - (diff_secs - DURATION_TOLERANCE_SECS)
        / (DURATION_MISMATCH_SECS - DURATION_TOLERANCE_SECS))
        .max(0.0)
}

/// Similarity of two normalized strings.
///
/// The maximum of the Sørensen-Dice coefficient of character bigrams,
/// which tolerates small differences, and the overlap of whole words,
/// which is robust against reordered words.
fn text_similarity(lhs: &str, rhs: &str) -> f64 {
    if lhs == rhs {
        return 1.0;
    }
    if lhs.is_empty() || rhs.is_empty() {
        return 0.0;
    }
    sorensen_dice(lhs, rhs).max(word_overlap(lhs, rhs))
}

/// Dice coefficient of the words of two strings.
fn word_overlap(lhs: &str, rhs: &str) -> f64 {
    let lhs_words = lhs.split(' ').collect::<Vec<_>>();
    let rhs_words = rhs.split(' ').collect::<Vec<_>>();
    let common = lhs_words
        .iter()
        .filter(|word| rhs_words.contains(word))
        .count();
    #[expect(clippy::cast_precision_loss, reason = "small numbers")]
    let overlap = (2 * common) as f64 / (lhs_words.len() + rhs_words.len()) as f64;
    overlap
}

/// Similarity of two sets of normalized artist names.
///
/// Every artist of the smaller set is compared with the most similar
/// artist of the other set. Additional artists are only slightly penalized,
/// because featured artists are often missing.
fn artist_similarity(lhs: &[String], rhs: &[String]) -> f64 {
    if lhs.is_empty() || rhs.is_empty() {
        return 0.0;
    }
    let (smaller, larger) = if lhs.len() <= rhs.len() {
        (lhs, rhs)
    } else {
        (rhs, lhs)
    };
    let sum = smaller
        .iter()
        .map(|artist| {
            larger
                .iter()
                .map(|other| text_similarity(artist, other))
                .fold(0.0, f64::max)
        })
        .sum::<f64>();
    #[expect(clippy::cast_precision_loss, reason = "small numbers")]
    let average = sum / smaller.len() as f64;
    #[expect(clippy::cast_precision_loss, reason = "small numbers")]
    let penalty = 0.02 * (larger.len() - smaller.len()) as f64;
    // Compare the joined names as a fallback, e.g. for names that
    // have been split differently.
    let joined = text_similarity(&sorted_joined(lhs), &sorted_joined(rhs));
    (average - penalty).max(joined).max(0.0)
}

fn sorted_joined(names: &[String]) -> String {
    names.iter().sorted_unstable().join(" ")
}

/// Thresholds for accepting a match.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MatchThresholds {
    /// Minimum score of an accepted match.
    pub accept: f64,

    /// Minimum score difference between the best and the second best candidate.
    pub margin: f64,

    /// Minimum score of candidates that are reported for an ambiguous match.
    pub candidate: f64,
}

impl MatchThresholds {
    /// Candidates with a lower score cannot affect the outcome of [`select_best_match()`].
    ///
    /// They can neither be accepted nor reported, and they are too far behind
    /// an accepted candidate to violate the margin.
    #[must_use]
    fn min_relevant_score(&self) -> f64 {
        self.candidate.min(self.accept - self.margin)
    }
}

impl Default for MatchThresholds {
    fn default() -> Self {
        Self {
            accept: 0.85,
            margin: 0.05,
            candidate: 0.6,
        }
    }
}

/// Maximum number of candidates that are reported for ambiguous matches.
const MAX_REPORTED_CANDIDATES: usize = 3;

/// Outcome of matching a track against candidates.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MatchOutcome {
    /// Unambiguous match with the index of the selected candidate.
    Matched { index: usize, score: MatchScore },

    /// Multiple candidates with similar scores, best first.
    Ambiguous {
        candidates: Vec<(usize, MatchScore)>,
    },

    /// No suitable candidate.
    Unmatched,
}

impl MatchOutcome {
    /// Converts the candidate indexes.
    #[must_use]
    pub(crate) fn map_index(self, map: impl Fn(usize) -> usize) -> Self {
        match self {
            Self::Matched { index, score } => Self::Matched {
                index: map(index),
                score,
            },
            Self::Ambiguous { candidates } => Self::Ambiguous {
                candidates: candidates
                    .into_iter()
                    .map(|(index, score)| (map(index), score))
                    .collect(),
            },
            Self::Unmatched => Self::Unmatched,
        }
    }
}

/// Selects the best candidate for a track.
///
/// Candidates with the same ISRC are preferred, ties are resolved
/// by the duration difference and then by the order of the candidates.
#[must_use]
pub(crate) fn select_best_match<'a>(
    track: &TrackMetadata,
    candidates: impl IntoIterator<Item = &'a TrackMetadata>,
    thresholds: &MatchThresholds,
) -> MatchOutcome {
    select_best_match_at_least(
        track,
        candidates,
        thresholds,
        thresholds.min_relevant_score(),
    )
}

/// Ignores candidates below a minimum score.
fn select_best_match_at_least<'a>(
    track: &TrackMetadata,
    candidates: impl IntoIterator<Item = &'a TrackMetadata>,
    thresholds: &MatchThresholds,
    min_score: f64,
) -> MatchOutcome {
    let mut scored = candidates
        .into_iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            match_score_at_least(track, candidate, min_score).map(|score| (index, score))
        })
        .collect::<Vec<_>>();
    if let Some((index, score)) = scored.iter().filter(|(_, score)| score.isrc_match).min_by(
        // Returns the first of equal candidates.
        |(_, lhs), (_, rhs)| compare_duration_diff(lhs.duration_diff_secs, rhs.duration_diff_secs),
    ) {
        return MatchOutcome::Matched {
            index: *index,
            score: *score,
        };
    }
    // Stable sort preserves the order of candidates with equal scores.
    scored.sort_by(|(_, lhs), (_, rhs)| rhs.score.total_cmp(&lhs.score));
    let Some(&(best_index, best_score)) = scored.first() else {
        return MatchOutcome::Unmatched;
    };
    let second_score = scored.get(1).map(|(_, score)| score.score);
    if best_score.score >= thresholds.accept
        && second_score.is_none_or(|second| best_score.score - second >= thresholds.margin)
    {
        return MatchOutcome::Matched {
            index: best_index,
            score: best_score,
        };
    }
    let candidates = scored
        .into_iter()
        .filter(|(_, score)| score.score >= thresholds.candidate)
        .take(MAX_REPORTED_CANDIDATES)
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        MatchOutcome::Unmatched
    } else {
        MatchOutcome::Ambiguous { candidates }
    }
}

/// Unknown durations are considered as the worst.
fn compare_duration_diff(lhs: Option<f64>, rhs: Option<f64>) -> Ordering {
    match (lhs, rhs) {
        (Some(lhs), Some(rhs)) => lhs.total_cmp(&rhs),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playlist_sync::test_rng::TestRng;

    fn track(title: &str, artist: &str, duration_secs: Option<f64>) -> TrackMetadata {
        TrackMetadata::new(title, [artist], None, duration_secs, None)
    }

    #[test]
    fn minimum_score_rejects_like_full_score() {
        let tracks = [
            track("Song", "Artist", Some(200.0)),
            track("Song", "Artist", Some(230.0)),
            track("Song (Extended Mix)", "Artist", Some(201.0)),
            track("Other Song", "Artist", Some(200.0)),
            track("Song", "Another Artist", None),
            track("Sonng", "Artits", Some(199.0)),
            track("Completely Different", "Somebody", None),
        ];
        for lhs in &tracks {
            for rhs in &tracks {
                let full = match_score(lhs, rhs);
                for min_score in [0.0, 0.5, 0.6, 0.85, 1.0] {
                    assert_eq!(
                        match_score_at_least(lhs, rhs, min_score),
                        (full.score >= min_score).then_some(full),
                        "{lhs:?} {rhs:?} {min_score}"
                    );
                }
            }
        }
    }

    #[test]
    fn ignoring_irrelevant_candidates_keeps_the_outcome() {
        let with_isrc = |title: &str, artist: &str, duration_secs: f64| {
            TrackMetadata::new(
                title,
                [artist],
                None,
                Some(duration_secs),
                Some("USRC17607839"),
            )
        };
        let tracks = [
            track("Song", "Artist", Some(200.0)),
            track("Song", "Artist", Some(203.0)),
            track("Song", "Artist", Some(230.0)),
            track("Song (Extended Mix)", "Artist", Some(201.0)),
            track("Other Song", "Artist", Some(200.0)),
            track("Song", "Another Artist", None),
            track("Sonng", "Artits", Some(199.0)),
            track("Song Two", "Artist", Some(200.0)),
            track("Completely Different", "Somebody", None),
            with_isrc("Song", "Artist", 200.0),
            with_isrc("Something Else", "Nobody", 100.0),
        ];
        let mut rng = TestRng(42);
        for accept in [0.0, 0.5, 0.6, 0.7, 0.85, 1.0] {
            for margin in [0.0, 0.05, 0.3] {
                let thresholds = MatchThresholds {
                    accept,
                    margin,
                    ..Default::default()
                };
                for track in &tracks {
                    for _ in 0..20 {
                        let count = rng.next() % (tracks.len() + 1);
                        let candidates = rng
                            .permutation(tracks.len())
                            .into_iter()
                            .take(count)
                            .map(|index| &tracks[index])
                            .collect::<Vec<_>>();
                        assert_eq!(
                            select_best_match(track, candidates.iter().copied(), &thresholds),
                            select_best_match_at_least(
                                track,
                                candidates.iter().copied(),
                                &thresholds,
                                f64::NEG_INFINITY
                            ),
                            "{track:?} {candidates:?} {thresholds:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn identical_tracks_match() {
        let lhs = track("Song (Original Mix)", "Artist", Some(300.0));
        let rhs = track("Song", "artist", Some(301.0));
        let score = match_score(&lhs, &rhs);
        assert!((score.score - 1.0).abs() < 1e-9, "{score:?}");
    }

    #[test]
    fn featured_artists_in_title_are_artists() {
        let lhs = track("Song (feat. B)", "A", Some(200.0));
        let rhs = TrackMetadata::new("Song", ["A", "B"], None, Some(200.0), None);
        assert_eq!(lhs.artists, rhs.artists);
        assert!(match_score(&lhs, &rhs).score > 0.99);
    }

    #[test]
    fn different_versions_do_not_match() {
        let radio = track("Song (Radio Edit)", "Artist", Some(200.0));
        let extended = track("Song (Extended Mix)", "Artist", Some(380.0));
        assert!(match_score(&radio, &extended).score <= MISMATCH_SCORE);
    }

    #[test]
    fn different_artists_do_not_match() {
        let lhs = track("Song", "Somebody", Some(200.0));
        let rhs = track("Song", "Nobody Else", Some(200.0));
        assert!(match_score(&lhs, &rhs).score <= MISMATCH_SCORE);
    }

    #[test]
    fn isrc_match_wins() {
        let lhs = TrackMetadata::new("A", ["B"], None, Some(100.0), Some("USRC17607839"));
        let rhs = TrackMetadata::new("Other", ["Other"], None, Some(300.0), Some("usrc17607839"));
        let score = match_score(&lhs, &rhs);
        assert!(score.isrc_match);
        assert!((score.score - 1.0).abs() < 1e-9);
    }

    #[test]
    fn select_prefers_isrc_with_closest_duration() {
        let wanted = TrackMetadata::new("A", ["B"], None, Some(100.0), Some("USRC17607839"));
        let candidates = [
            track("A", "B", Some(100.0)),
            TrackMetadata::new("A", ["B"], None, Some(110.0), Some("USRC17607839")),
            TrackMetadata::new("A", ["B"], None, Some(101.0), Some("USRC17607839")),
        ];
        assert!(matches!(
            select_best_match(&wanted, &candidates, &MatchThresholds::default()),
            MatchOutcome::Matched { index: 2, .. }
        ));
    }

    #[test]
    fn select_reports_ambiguous_candidates() {
        let wanted = track("Song", "Artist", None);
        let candidates = [
            track("Song", "Artist", Some(200.0)),
            track("Song", "Artist", Some(300.0)),
            track("Unrelated", "Nobody", Some(300.0)),
        ];
        let outcome = select_best_match(&wanted, &candidates, &MatchThresholds::default());
        let MatchOutcome::Ambiguous { candidates } = outcome else {
            panic!("unexpected outcome {outcome:?}");
        };
        assert_eq!(
            candidates
                .iter()
                .map(|(index, _)| *index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
    }

    #[test]
    fn select_accepts_unambiguous_match() {
        let wanted = track("Song", "Artist", Some(200.0));
        let candidates = [
            track("Song (Extended Mix)", "Artist", Some(400.0)),
            track("Song", "Artist", Some(201.0)),
        ];
        assert!(matches!(
            select_best_match(&wanted, &candidates, &MatchThresholds::default()),
            MatchOutcome::Matched { index: 1, .. }
        ));
    }

    #[test]
    fn select_without_candidates() {
        let wanted = track("Song", "Artist", Some(200.0));
        assert_eq!(
            select_best_match(&wanted, &[], &MatchThresholds::default()),
            MatchOutcome::Unmatched
        );
        assert_eq!(
            select_best_match(
                &wanted,
                &[track("Other", "Nobody", Some(10.0))],
                &MatchThresholds::default()
            ),
            MatchOutcome::Unmatched
        );
    }
}
