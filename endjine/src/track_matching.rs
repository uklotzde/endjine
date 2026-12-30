// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Normalization and fuzzy matching of tracks by their metadata.
//!
//! Shared by relocating missing track files and synchronizing playlists.

use std::{borrow::Cow, ffi::OsStr, path::Path};

mod index;
pub(crate) use self::index::MetadataIndex;

mod matching;
#[cfg(any(test, feature = "playlist-sync"))]
pub(crate) use self::matching::MatchScore;
pub(crate) use self::matching::{MatchOutcome, TrackMetadata};
pub use self::matching::{MatchThresholds, VersionMatching};
#[cfg(feature = "playlist-sync")]
pub(crate) use self::matching::{
    score_candidates, select_best_match, select_best_preferred, select_best_scored,
};

mod normalize;
use self::normalize::normalize_text;

/// The trimmed value, unless it is blank.
pub(crate) fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Metadata of a track in the library or of an audio file for matching.
///
/// The remixer is appended to the title if it is not mentioned yet,
/// because remote services usually include it in the title.
/// See [`full_title()`].
#[must_use]
pub(crate) fn track_metadata(
    title: Option<&str>,
    file_path: Option<&Path>,
    artist: Option<&str>,
    remixer: Option<&str>,
    duration_secs: Option<f64>,
) -> TrackMetadata {
    TrackMetadata::new(
        &full_title(title, file_path, remixer),
        artist,
        duration_secs,
        None,
    )
}

/// The title including the remixer, if not already mentioned.
///
/// The file name replaces a blank title, like in Engine DJ.
pub(crate) fn full_title(
    title: Option<&str>,
    file_path: Option<&Path>,
    remixer: Option<&str>,
) -> String {
    let title = non_blank(title).map_or_else(
        || {
            file_path
                .and_then(Path::file_stem)
                .map_or_else(Cow::default, OsStr::to_string_lossy)
        },
        Cow::Borrowed,
    );
    let title = title.as_ref();
    match remixer.filter(|remixer| !remixer.is_empty()) {
        Some(remixer) if !normalize_text(title).contains(&normalize_text(remixer)) => {
            format!("{title} ({remixer} Remix)")
        }
        _ => title.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::full_title;

    #[test]
    fn file_name_replaces_blank_title() {
        let file_path = Some(Path::new("../Music/Song.flac"));
        for title in [None, Some(""), Some(" ")] {
            assert_eq!(full_title(title, file_path, None), "Song");
        }
        assert_eq!(full_title(Some("Title"), file_path, None), "Title");
        assert_eq!(full_title(None, None, None), "");
    }
}
