// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Fuzzy matching of tracks by their metadata.

use std::{cmp::Ordering, collections::HashSet};

use itertools::Itertools as _;
use strsim::sorensen_dice;

use super::normalize::{
    has_same_version_words, is_year, normalize_title, parse_isrcs, split_artists,
};

/// Metadata of a track for matching.
///
/// Prepared once from the raw metadata and then compared repeatedly.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TrackMetadata {
    /// Normalized title without featured artists and ignored decorations.
    pub title: String,

    /// The title without suffixes that lenient version matching tolerates,
    /// if it contains any.
    pub base_title: Option<String>,

    /// Normalized names in the title that distinguish versions, e.g. of the remixers.
    pub version_names: Vec<String>,

    /// Normalized artist names, including featured artists from the title.
    pub artists: Vec<String>,

    /// Duration in seconds.
    pub duration_secs: Option<f64>,

    /// Normalized ISRCs.
    ///
    /// Tracks might have multiple ISRCs, e.g. for releases in different countries.
    pub isrcs: Vec<String>,
}

impl TrackMetadata {
    /// Replaces the ISRCs.
    ///
    /// `isrc` might contain multiple ISRCs, see [`parse_isrcs()`].
    #[must_use]
    pub(crate) fn with_isrc(self, isrc: Option<&str>) -> Self {
        Self {
            isrcs: isrc.map_or_else(Vec::new, parse_isrcs),
            ..self
        }
    }

    /// Checks if both tracks share an ISRC.
    #[must_use]
    pub(crate) fn shares_isrc(&self, other: &Self) -> bool {
        self.isrcs.iter().any(|isrc| other.isrcs.contains(isrc))
    }

    /// Prepares metadata for matching.
    ///
    /// `artists` might contain multiple names in a single string that
    /// are split by common separators.
    #[must_use]
    pub(crate) fn new<'a>(
        title: &str,
        artists: impl IntoIterator<Item = &'a str>,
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
            base_title: title.base_title,
            version_names: title.version_names,
            artists,
            duration_secs: duration_secs.filter(|secs| *secs > 0.0),
            isrcs: Vec::new(),
        }
        .with_isrc(isrc)
    }

    /// Checks if the metadata is sufficient for matching.
    #[must_use]
    pub(crate) const fn is_matchable(&self) -> bool {
        !self.isrcs.is_empty() || (!self.title.is_empty() && !self.artists.is_empty())
    }
}

/// Minimum difference in seconds between the duration differences of
/// equally scored candidates for selecting the closest one.
///
/// Accounts for rounding and different encodings.
const DURATION_TOLERANCE_SECS: f64 = 3.0;

/// Minimum duration difference in seconds that prevents accepting
/// a match without a shared ISRC.
///
/// Different edits of a track, e.g. an album and a single version,
/// might have the same normalized title. Their durations usually
/// differ much more than reported durations of the same version.
const DURATION_MISMATCH_SECS: f64 = 45.0;

const TITLE_WEIGHT: f64 = 0.45;
const ARTIST_WEIGHT: f64 = 0.35;

/// Similarity below which the title is considered as a mismatch.
const MIN_TITLE_SIMILARITY: f64 = 0.7;

/// Similarity below which the artists are considered as a mismatch.
const MIN_ARTIST_SIMILARITY: f64 = 0.6;

/// Score that is assigned to a mismatch.
const MISMATCH_SCORE: f64 = 0.5;

/// Reduction of the score of a match that ignores a suffix of a title.
///
/// Exceeds the default margin, i.e. the same version is preferred.
const TOLERATED_VERSION_PENALTY: f64 = 0.06;

/// Result of comparing two tracks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MatchScore {
    /// Overall similarity in the range [0, 1].
    pub score: f64,

    /// Both tracks have the same ISRC.
    pub isrc_match: bool,

    /// Absolute duration difference in seconds, if both are known.
    ///
    /// Not part of the score, only for selecting among similar candidates.
    pub duration_diff_secs: Option<f64>,
}

impl MatchScore {
    /// Orders matches with a shared ISRC first, then by descending score
    /// and by ascending duration difference.
    #[must_use]
    pub(crate) fn cmp_best_first(&self, other: &Self) -> Ordering {
        other
            .isrc_match
            .cmp(&self.isrc_match)
            .then_with(|| other.score.total_cmp(&self.score))
            .then_with(|| compare_duration_diff(self.duration_diff_secs, other.duration_diff_secs))
    }

    /// Checks if the durations are known and differ by too much.
    fn is_duration_mismatch(&self) -> bool {
        self.duration_diff_secs
            .is_some_and(|diff| diff >= DURATION_MISMATCH_SECS)
    }
}

/// Compares two tracks.
#[cfg(test)]
#[must_use]
fn match_score(lhs: &TrackMetadata, rhs: &TrackMetadata) -> MatchScore {
    match_score_at_least(lhs, rhs, f64::NEG_INFINITY, VersionWords::Distinguish).expect("any score")
}

/// How different words that distinguish versions of a track affect the score.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VersionWords {
    /// The titles don't match. Such a word, e.g. "live" or "instrumental",
    /// hardly affects the similarity of long titles.
    Distinguish,

    /// Like [`VersionWords::Distinguish`], but suffixes like "Long Version" are
    /// tolerated with a lower score.
    Tolerate,

    /// Only for preselecting candidates whose ISRC still needs to be read.
    Ignore,
}

impl From<VersionMatching> for VersionWords {
    fn from(from: VersionMatching) -> Self {
        match from {
            VersionMatching::Strict => Self::Distinguish,
            VersionMatching::Lenient => Self::Tolerate,
        }
    }
}

/// Compares two tracks, but only if they reach a minimum score.
///
/// The score only depends on the title and the artists, or the ISRC.
/// Different versions of a track usually differ in their title, while
/// durations of the same version are often reported inconsistently.
///
/// Cheaper than computing the full score for rejecting mismatches,
/// if the minimum score exceeds the score of a mismatch.
#[must_use]
pub(crate) fn match_score_at_least(
    lhs: &TrackMetadata,
    rhs: &TrackMetadata,
    min_score: f64,
    version_words: VersionWords,
) -> Option<MatchScore> {
    let duration_diff_secs = lhs
        .duration_secs
        .zip(rhs.duration_secs)
        .map(|(lhs, rhs)| (lhs - rhs).abs());
    let isrc_match = lhs.shares_isrc(rhs);
    let score = if isrc_match {
        1.0
    } else {
        // Mismatches are rejected before the expensive comparisons.
        let reject_mismatch = min_score > MISMATCH_SCORE;
        let TitleComparison {
            similarity: title_similarity,
            is_mismatch: is_title_mismatch,
            penalty,
        } = compare_titles(lhs, rhs, version_words);
        if reject_mismatch && is_title_mismatch {
            return None;
        }
        let artist_similarity = artist_similarity(&lhs.artists, &rhs.artists);
        let mut score = (TITLE_WEIGHT * title_similarity + ARTIST_WEIGHT * artist_similarity)
            / (TITLE_WEIGHT + ARTIST_WEIGHT)
            - penalty;
        if is_title_mismatch || artist_similarity < MIN_ARTIST_SIMILARITY {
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

struct TitleComparison {
    similarity: f64,
    is_mismatch: bool,
    /// Reduces the score.
    penalty: f64,
}

fn compare_titles(
    lhs: &TrackMetadata,
    rhs: &TrackMetadata,
    version_words: VersionWords,
) -> TitleComparison {
    let has_conflicting_version_names =
        has_conflicting_version_names(&lhs.version_names, &rhs.version_names);
    let compare = |lhs: &str, rhs: &str, penalty| {
        let similarity = text_similarity(lhs, rhs);
        let is_mismatch = similarity < MIN_TITLE_SIMILARITY
            || has_conflicting_numbers(lhs, rhs, version_words)
            || (version_words != VersionWords::Ignore
                && (!has_same_version_words(lhs, rhs) || has_conflicting_version_names));
        TitleComparison {
            similarity,
            is_mismatch,
            penalty,
        }
    };
    let comparison = compare(&lhs.title, &rhs.title, 0.0);
    if !comparison.is_mismatch
        || version_words == VersionWords::Distinguish
        || (lhs.base_title.is_none() && rhs.base_title.is_none())
    {
        return comparison;
    }
    compare(
        lhs.base_title.as_ref().unwrap_or(&lhs.title),
        rhs.base_title.as_ref().unwrap_or(&rhs.title),
        TOLERATED_VERSION_PENALTY,
    )
}

/// Checks if both titles name different persons for their version.
///
/// Distinguishes remixes by different remixers, whose names hardly affect the
/// similarity of long titles. A name in only one of the titles is accepted.
fn has_conflicting_version_names(lhs: &[String], rhs: &[String]) -> bool {
    !lhs.is_empty() && !rhs.is_empty() && artist_similarity(lhs, rhs) < MIN_ARTIST_SIMILARITY
}

/// Checks if the titles contain different numbers.
///
/// Distinguishes the parts of a series like "No. 1" and "No. 2", whose
/// titles are very similar. Additional numbers in only one of the titles
/// are only accepted if all of them are years, e.g. "Song" and "Song, Pt. 2"
/// are different tracks. With [`VersionWords::Ignore`] all of them are accepted.
fn has_conflicting_numbers(lhs: &str, rhs: &str, version_words: VersionWords) -> bool {
    fn numbers(title: &str) -> HashSet<&str> {
        title
            .split(|c: char| !c.is_ascii_digit())
            .filter(|number| !number.is_empty())
            .map(|number| number.trim_start_matches('0'))
            .collect()
    }

    if lhs == rhs {
        return false;
    }
    let (lhs, rhs) = (numbers(lhs), numbers(rhs));
    if !lhs.is_subset(&rhs) && !rhs.is_subset(&lhs) {
        return true;
    }
    match version_words {
        VersionWords::Distinguish | VersionWords::Tolerate => lhs
            .symmetric_difference(&rhs)
            .any(|number| !is_year(number)),
        VersionWords::Ignore => false,
    }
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
///
/// Repeated words are counted as often as they occur in both strings.
fn word_overlap(lhs: &str, rhs: &str) -> f64 {
    let mut unmatched_rhs_words = rhs.split(' ').collect::<Vec<_>>();
    let rhs_word_count = unmatched_rhs_words.len();
    let mut lhs_word_count = 0;
    let mut common = 0_usize;
    for word in lhs.split(' ') {
        lhs_word_count += 1;
        if let Some(index) = unmatched_rhs_words.iter().position(|other| *other == word) {
            unmatched_rhs_words.swap_remove(index);
            common += 1;
        }
    }
    #[expect(clippy::cast_precision_loss, reason = "small numbers")]
    let overlap = (2 * common) as f64 / (lhs_word_count + rhs_word_count) as f64;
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
    if let ([lhs], [rhs]) = (lhs, rhs) {
        return text_similarity(lhs, rhs);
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

/// How to match different versions of a track, e.g. "Song - Long Version" and "Song".
///
/// Irrelevant for tracks with a shared ISRC.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VersionMatching {
    /// Different versions don't match.
    #[default]
    Strict,

    /// Additionally ignores the suffix "Long Version" with a lower score.
    Lenient,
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

    pub version_matching: VersionMatching,
}

impl MatchThresholds {
    /// Replaces the minimum score of an accepted match.
    ///
    /// The minimum score of reported candidates is lowered along with it,
    /// so that every acceptable candidate is also reported if ambiguous.
    #[must_use]
    pub const fn with_accept(self, accept: f64) -> Self {
        Self {
            accept,
            candidate: self.candidate.min(accept),
            ..self
        }
    }

    /// Candidates with a lower score cannot affect the outcome of [`select_best_match()`].
    ///
    /// They can neither be accepted nor reported, and they are too far behind
    /// an accepted candidate to violate the margin.
    #[must_use]
    pub(crate) fn min_relevant_score(&self) -> f64 {
        self.candidate.min(self.accept - self.margin)
    }
}

impl Default for MatchThresholds {
    fn default() -> Self {
        Self {
            accept: 0.85,
            margin: 0.05,
            candidate: 0.6,
            version_matching: VersionMatching::Strict,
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
    /// Orders matches by their score, best first, before all other outcomes.
    #[must_use]
    pub(crate) fn cmp_best_first(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Matched { score: lhs, .. }, Self::Matched { score: rhs, .. }) => {
                lhs.cmp_best_first(rhs)
            }
            (Self::Matched { .. }, _) => Ordering::Less,
            (_, Self::Matched { .. }) => Ordering::Greater,
            _ => Ordering::Equal,
        }
    }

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
///
/// Otherwise the best candidate by its score is accepted, if no other
/// candidate is within the margin. Among multiple candidates within the
/// margin, the one with a clearly closer duration is accepted. A match
/// whose duration differs by too much is only reported as ambiguous.
#[must_use]
pub(crate) fn select_best_match<'a>(
    track: &TrackMetadata,
    candidates: impl IntoIterator<Item = &'a TrackMetadata>,
    thresholds: &MatchThresholds,
) -> MatchOutcome {
    select_best_scored(
        score_candidates(
            track,
            candidates,
            thresholds.min_relevant_score(),
            thresholds.version_matching,
        ),
        thresholds,
    )
}

/// Compares a track with candidates.
///
/// Returns the indexes and scores of all candidates that reach the minimum score.
#[must_use]
pub(crate) fn score_candidates<'a>(
    track: &TrackMetadata,
    candidates: impl IntoIterator<Item = &'a TrackMetadata>,
    min_score: f64,
    version_matching: VersionMatching,
) -> Vec<(usize, MatchScore)> {
    candidates
        .into_iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            match_score_at_least(track, candidate, min_score, version_matching.into())
                .map(|score| (index, score))
        })
        .collect()
}

/// Selects the best of the scored candidates, see [`select_best_match()`].
///
/// The candidates must be in their original order.
#[must_use]
pub(crate) fn select_best_scored(
    mut scored: Vec<(usize, MatchScore)>,
    thresholds: &MatchThresholds,
) -> MatchOutcome {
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
    let Some(&(_, best_score)) = scored.first() else {
        return MatchOutcome::Unmatched;
    };
    if best_score.score >= thresholds.accept {
        // Candidates that are too similar to the best one.
        let contenders = scored
            .iter()
            .take_while(|(_, score)| best_score.score - score.score < thresholds.margin)
            .collect::<Vec<_>>();
        let selected = if let [single] = contenders.as_slice() {
            Some(*single)
        } else {
            select_closest_duration(&contenders)
        };
        if let Some(&(index, score)) = selected.filter(|(_, score)| !score.is_duration_mismatch()) {
            return MatchOutcome::Matched { index, score };
        }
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

/// Selects the best of the preferred candidates.
///
/// Only considers candidates that are acceptable on their own and whose
/// score is within the margin of `best_score`, the score of the best
/// candidate including those that are not preferred. A shared ISRC of
/// a candidate that is not preferred is irrelevant.
#[must_use]
pub(crate) fn select_best_preferred(
    scored: &[(usize, MatchScore)],
    best_score: f64,
    thresholds: &MatchThresholds,
    is_preferred: impl Fn(usize) -> bool,
) -> Option<(usize, MatchScore)> {
    scored
        .iter()
        .filter(|(index, score)| {
            score.score >= thresholds.accept
                && best_score - score.score < thresholds.margin
                && (score.isrc_match || !score.is_duration_mismatch())
                && is_preferred(*index)
        })
        // Returns the first of equal candidates.
        .min_by(|(_, lhs), (_, rhs)| lhs.cmp_best_first(rhs))
        .copied()
}

/// Selects the candidate with a clearly closer duration than all others.
///
/// Requires the durations of all candidates.
fn select_closest_duration<'a>(
    candidates: &[&'a (usize, MatchScore)],
) -> Option<&'a (usize, MatchScore)> {
    let mut diffs = candidates
        .iter()
        .map(|candidate| {
            candidate
                .1
                .duration_diff_secs
                .map(|diff| (diff, *candidate))
        })
        .collect::<Option<Vec<_>>>()?;
    // Stable sort preserves the order of candidates with equal differences.
    diffs.sort_by(|(lhs, _), (rhs, _)| lhs.total_cmp(rhs));
    match diffs.as_slice() {
        [(closest, candidate), (second, _), ..] if second - closest >= DURATION_TOLERANCE_SECS => {
            Some(candidate)
        }
        _ => None,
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
    use crate::test_rng::TestRng;

    fn track(title: &str, artist: &str, duration_secs: Option<f64>) -> TrackMetadata {
        TrackMetadata::new(title, [artist], duration_secs, None)
    }

    #[test]
    fn word_overlap_counts_repeated_words_once_per_occurrence() {
        // "the" occurs twice on the left, but only once on the right.
        let overlap = word_overlap("the house of the rising sun", "house of the rising sun");
        assert!((overlap - 10.0 / 11.0).abs() < 1e-9, "{overlap}");
        assert!((word_overlap("a a", "a a") - 1.0).abs() < 1e-9);
        assert!((word_overlap("a a", "a b") - 0.5).abs() < 1e-9);
        let score = match_score(
            &track("The House of the Rising Sun", "The Animals", None),
            &track("House of the Rising Sun", "The Animals", None),
        );
        assert!(score.score <= 1.0, "{score:?}");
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
                        match_score_at_least(lhs, rhs, min_score, VersionWords::Distinguish),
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
            TrackMetadata::new(title, [artist], Some(duration_secs), Some("USRC17607839"))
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
                            select_best_scored(
                                score_candidates(
                                    track,
                                    candidates.iter().copied(),
                                    f64::NEG_INFINITY,
                                    thresholds.version_matching,
                                ),
                                &thresholds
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
        let rhs = TrackMetadata::new("Song", ["A", "B"], Some(200.0), None);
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
    fn different_remixers_do_not_match() {
        const TITLE: &str = "Everybody Wants to Rule the World";
        for (lhs, rhs, expected) in [
            ("Tiesto Remix", "Armin Remix", false),
            ("Tiesto Extended Mix", "Armin Extended Mix", false),
            ("Long Version", "Short Version", false),
            ("Tiesto Remix", "DJ Tiësto Remix", true),
            ("Tiesto & Hardwell Remix", "Hardwell Remix", true),
            ("Tiesto Remix", "Remix", true),
        ] {
            let lhs = track(&format!("{TITLE} ({lhs})"), "Artist", None);
            let rhs = track(&format!("{TITLE} ({rhs})"), "Artist", None);
            for (lhs, rhs) in [(&lhs, &rhs), (&rhs, &lhs)] {
                let score = match_score(lhs, rhs);
                assert_eq!(score.score > MISMATCH_SCORE, expected, "{lhs:?} {rhs:?}");
            }
            // The ISRC might still be the same.
            assert!(
                match_score_at_least(&lhs, &rhs, 0.85, VersionWords::Ignore).is_some(),
                "{lhs:?} {rhs:?}"
            );
        }
    }

    #[test]
    fn different_numbers_do_not_match() {
        for (lhs, rhs) in [
            ("Symphony No. 1", "Symphony No. 2"),
            ("Symphony No. 1 in C, Op. 21", "Symphony No. 2 in D, Op. 36"),
            ("Song, Pt. 1 (2020)", "Song, Pt. 2 (2020)"),
            (
                "Papa Was a Rollin' Stone",
                "Papa Was a Rollin' Stone, Pt. 2",
            ),
            ("Song", "Song 2"),
            ("Song", "Song 2 (2023)"),
        ] {
            let lhs = track(lhs, "Artist", Some(200.0));
            let rhs = track(rhs, "Artist", Some(200.0));
            for (lhs, rhs) in [(&lhs, &rhs), (&rhs, &lhs)] {
                let score = match_score(lhs, rhs);
                assert!(score.score <= MISMATCH_SCORE, "{lhs:?} {rhs:?} {score:?}");
            }
        }
        for (lhs, rhs) in [
            ("Symphony No. 01", "Symphony No. 1"),
            ("99 Luftballons", "99 Luftballons 2023"),
        ] {
            let score = match_score(
                &track(lhs, "Artist", Some(200.0)),
                &track(rhs, "Artist", Some(200.0)),
            );
            assert!(score.score >= 0.85, "{lhs} {rhs} {score:?}");
        }
        // Additional numbers are accepted if the ISRC still needs to be read.
        let preselected = match_score_at_least(
            &track("Symphony No. 1", "Artist", None),
            &track("Symphony No. 1, Op. 21", "Artist", None),
            MatchThresholds::default().candidate,
            VersionWords::Ignore,
        );
        assert!(preselected.is_some());
    }

    #[test]
    fn different_artists_do_not_match() {
        let lhs = track("Song", "Somebody", Some(200.0));
        let rhs = track("Song", "Nobody Else", Some(200.0));
        assert!(match_score(&lhs, &rhs).score <= MISMATCH_SCORE);
    }

    #[test]
    fn isrc_match_wins() {
        let lhs = TrackMetadata::new("A", ["B"], Some(100.0), Some("USRC17607839"));
        let rhs = TrackMetadata::new("Other", ["Other"], Some(300.0), Some("usrc17607839"));
        let score = match_score(&lhs, &rhs);
        assert!(score.isrc_match);
        assert!((score.score - 1.0).abs() < 1e-9);
    }

    #[test]
    fn lenient_version_matching_tolerates_some_suffixes() {
        let lenient = MatchThresholds {
            version_matching: VersionMatching::Lenient,
            ..Default::default()
        };
        let wanted = track("Song - Long Version", "Artist", Some(200.0));
        let plain = track("Song", "Artist", Some(200.0));
        for thresholds in [MatchThresholds::default(), lenient] {
            let outcome = select_best_match(&wanted, [&plain], &thresholds);
            assert_eq!(
                matches!(outcome, MatchOutcome::Matched { .. }),
                thresholds.version_matching == VersionMatching::Lenient,
                "{outcome:?}"
            );
        }
        // The same version is preferred.
        let outcome = select_best_match(&wanted, [&plain, &wanted], &lenient);
        assert!(
            matches!(outcome, MatchOutcome::Matched { index: 1, .. }),
            "{outcome:?}"
        );
        // Other versions still differ.
        for title in ["Song (Live)", "Song (Extended Mix)"] {
            assert_eq!(
                select_best_match(&wanted, [&track(title, "Artist", None)], &lenient),
                MatchOutcome::Unmatched,
                "{title}"
            );
        }
        // A different duration still needs to be confirmed.
        let long = track("Song", "Artist", Some(300.0));
        assert!(matches!(
            select_best_match(&wanted, [&long], &lenient),
            MatchOutcome::Ambiguous { .. }
        ));
    }

    #[test]
    fn any_shared_isrc_matches_regardless_of_duration() {
        let remote = TrackMetadata::new(
            "One Night in Bangkok",
            ["Murray Head"],
            Some(236.0),
            Some("SEAYD8403110"),
        );
        let local = track(
            "One Night In Bangkok (Long Version)",
            "Murray Head",
            Some(342.0),
        );
        let thresholds = MatchThresholds::default();
        // A candidate for comparing the ISRC, regardless of the version and duration.
        assert!(
            match_score_at_least(&remote, &local, thresholds.candidate, VersionWords::Ignore)
                .is_some()
        );
        // Without an ISRC the versions differ.
        assert!(
            match_score_at_least(
                &remote,
                &local,
                thresholds.candidate,
                VersionWords::Distinguish
            )
            .is_none()
        );
        let local = local.with_isrc(Some("DEGE91100015;FRR849913902;SEAYD8403110"));
        assert!(matches!(
            select_best_match(&remote, [&local], &thresholds),
            MatchOutcome::Matched { index: 0, score } if score.isrc_match
        ));
    }

    #[test]
    fn duration_does_not_affect_the_score() {
        let lhs = track("Song", "Artist", Some(332.0));
        for duration_secs in [None, Some(331.0), Some(314.0), Some(100.0)] {
            let score = match_score(&lhs, &track("Song", "Artist", duration_secs));
            assert!((score.score - 1.0).abs() < 1e-9, "{score:?}");
        }
    }

    #[test]
    fn select_ignores_different_duration_of_unambiguous_match() {
        let wanted = track("Rhythm Is a Dancer", "SNAP!", Some(332.0));
        let candidates = [
            track("Rhythm Is a Dancer (7\" Edit)", "Snap!", Some(222.0)),
            track("Rhythm Is a Dancer", "Snap!", Some(314.0)),
            track("Rhythm Is a Dancer (Ext. Mix)", "USA Projekt", Some(304.0)),
        ];
        assert!(matches!(
            select_best_match(&wanted, &candidates, &MatchThresholds::default()),
            MatchOutcome::Matched { index: 1, .. }
        ));
    }

    #[test]
    fn select_rejects_unambiguous_match_with_very_different_duration() {
        let wanted = track("Song (Album Version)", "Artist", Some(430.0));
        let candidates = [track("Song - Single Version", "Artist", Some(200.0))];
        let outcome = select_best_match(&wanted, &candidates, &MatchThresholds::default());
        assert!(
            matches!(&outcome, MatchOutcome::Ambiguous { candidates } if candidates.len() == 1),
            "{outcome:?}"
        );
        // Unknown durations can't be compared.
        let candidates = [track("Song - Single Version", "Artist", None)];
        assert!(matches!(
            select_best_match(&wanted, &candidates, &MatchThresholds::default()),
            MatchOutcome::Matched { index: 0, .. }
        ));
    }

    #[test]
    fn select_disambiguates_by_clearly_closer_duration() {
        let wanted = track("Song", "Artist", Some(200.0));
        let candidates = [
            track("Song", "Artist", Some(380.0)),
            track("Song", "Artist", Some(230.0)),
            track("Song", "Artist", None),
        ];
        // Unknown durations can't be compared.
        assert!(matches!(
            select_best_match(&wanted, &candidates, &MatchThresholds::default()),
            MatchOutcome::Ambiguous { .. }
        ));
        assert!(matches!(
            select_best_match(&wanted, &candidates[..2], &MatchThresholds::default()),
            MatchOutcome::Matched { index: 1, .. }
        ));
        // Not clearly closer.
        let candidates = [
            track("Song", "Artist", Some(201.0)),
            track("Song", "Artist", Some(202.0)),
        ];
        assert!(matches!(
            select_best_match(&wanted, &candidates, &MatchThresholds::default()),
            MatchOutcome::Ambiguous { .. }
        ));
    }

    #[test]
    fn select_prefers_isrc_with_closest_duration() {
        let wanted = TrackMetadata::new("A", ["B"], Some(100.0), Some("USRC17607839"));
        let candidates = [
            track("A", "B", Some(100.0)),
            TrackMetadata::new("A", ["B"], Some(110.0), Some("USRC17607839")),
            TrackMetadata::new("A", ["B"], Some(101.0), Some("USRC17607839")),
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
