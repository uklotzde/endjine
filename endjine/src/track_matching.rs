// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Normalization and fuzzy matching of tracks by their metadata.
//!
//! Shared by relocating missing track files and synchronizing playlists.

mod index;
pub(crate) use self::index::MetadataIndex;

mod matching;
#[cfg(test)]
pub(crate) use self::matching::MatchScore;
pub use self::matching::MatchThresholds;
pub(crate) use self::matching::{
    MatchOutcome, TrackMetadata, match_score_at_least, select_best_match,
};

mod normalize;
use self::normalize::normalize_text;

/// Metadata of a track in the library or of an audio file for matching.
///
/// The remixer is appended to the title if it is not mentioned yet,
/// because remote services usually include it in the title.
#[must_use]
pub(crate) fn track_metadata(
    title: Option<&str>,
    artist: Option<&str>,
    album: Option<&str>,
    remixer: Option<&str>,
    duration_secs: Option<f64>,
) -> TrackMetadata {
    TrackMetadata::new(
        &full_title(title, remixer),
        artist,
        album,
        duration_secs,
        None,
    )
}

/// The title including the remixer, if not already mentioned.
pub(crate) fn full_title(title: Option<&str>, remixer: Option<&str>) -> String {
    let title = title.unwrap_or_default();
    match remixer.filter(|remixer| !remixer.is_empty()) {
        Some(remixer) if !normalize_text(title).contains(&normalize_text(remixer)) => {
            format!("{title} ({remixer} Remix)")
        }
        _ => title.to_owned(),
    }
}
