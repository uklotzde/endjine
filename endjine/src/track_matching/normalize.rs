// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Normalization of track titles and artist names for matching.

use itertools::Itertools as _;
use unicode_normalization::{UnicodeNormalization as _, char::is_combining_mark};

/// Normalizes text for comparison.
///
/// Case-folded, diacritics removed, punctuation replaced by spaces,
/// and whitespace collapsed.
#[must_use]
pub(crate) fn normalize_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.nfkd().filter(|c| !is_combining_mark(*c)) {
        if c == '&' {
            // Keep the semantics, e.g. for "Simon & Garfunkel".
            if !normalized.is_empty() {
                normalized.push(' ');
            }
            normalized.push_str("and");
            pending_space = true;
            continue;
        }
        if c.is_alphanumeric() {
            if pending_space && !normalized.is_empty() {
                normalized.push(' ');
            }
            pending_space = false;
            normalized.extend(c.to_lowercase());
        } else if c == '\'' || c == '\u{2019}' {
            // Ignore apostrophes, e.g. "Don't" -> "dont".
        } else {
            pending_space = true;
        }
    }
    normalized
}

/// Separators between multiple artists, all lowercase.
///
/// Matched case-insensitively within the original text. Separators
/// consisting of words are padded with spaces to only match whole words.
const ARTIST_SEPARATORS: &[&str] = &[
    ",",
    ";",
    "/",
    "&",
    " and ",
    " feat. ",
    " feat ",
    " featuring ",
    " ft. ",
    " ft ",
    " vs. ",
    " vs ",
    " x ",
    " with ",
];

/// Splits a string with multiple artists into normalized artist names.
///
/// Empty names and duplicates are omitted.
#[must_use]
pub(crate) fn split_artists(artists: &str) -> Vec<String> {
    let artists = artists.to_lowercase();
    let mut parts = vec![artists.as_str()];
    for separator in ARTIST_SEPARATORS {
        parts = parts
            .into_iter()
            .flat_map(|part| part.split(separator))
            .collect();
    }
    parts
        .into_iter()
        .map(normalize_text)
        .filter(|name| !name.is_empty())
        .unique()
        .collect()
}

/// Prefixes of featured artists within titles, all lowercase.
const FEATURING_PREFIXES: &[&str] = &["feat. ", "feat ", "featuring ", "ft. ", "ft ", WITH_PREFIX];

/// Prefix of either featured artists or a description of the version.
const WITH_PREFIX: &str = "with ";

/// Words that describe the version of a track after [`WITH_PREFIX`]
/// instead of naming an artist, all normalized.
const ACCOMPANIMENT_WORDS: &[&str] = &[
    "choir",
    "drums",
    "guitar",
    "intro",
    "lyrics",
    "orchestra",
    "outro",
    "piano",
    "strings",
    "vocal",
    "vocals",
];

/// Checks if the text consists only of [`ACCOMPANIMENT_WORDS`], e.g. "Strings and Choir".
///
/// Names that only contain such a word are artists, e.g. "London Symphony Orchestra".
fn is_accompaniment(text: &str) -> bool {
    let normalized = normalize_text(text);
    let mut words = normalized
        .split(' ')
        .filter(|word| !matches!(*word, "" | "a" | "an" | "and" | "the"))
        .peekable();
    words.peek().is_some() && words.all(|word| ACCOMPANIMENT_WORDS.contains(&word))
}

/// Words that distinguish versions of a track, all normalized.
///
/// Supplemented by [`ACCOMPANIMENT_WORDS`].
const VERSION_WORDS: &[&str] = &[
    "acapella",
    "acappella",
    "acoustic",
    "bootleg",
    "capella",
    "cappella",
    "club",
    "cover",
    "demo",
    "dub",
    "edit",
    "extended",
    "instrumental",
    "karaoke",
    "live",
    "mashup",
    "mix",
    "orchestral",
    "radio",
    "remix",
    "reprise",
    "rework",
    "rmx",
    "unplugged",
    "version",
    "vip",
];

/// Checks if the normalized word distinguishes versions of a track.
fn is_version_word(word: &str) -> bool {
    VERSION_WORDS.contains(&word) || ACCOMPANIMENT_WORDS.contains(&word)
}

/// Checks if two normalized titles contain the same words that distinguish versions.
///
/// Repeated words must occur equally often, e.g. "Live Forever (Live)" is
/// a different version of "Live Forever".
#[must_use]
pub(crate) fn has_same_version_words(lhs: &str, rhs: &str) -> bool {
    fn version_words(title: &str) -> impl Iterator<Item = &str> {
        title
            .split(' ')
            .filter(|word| is_version_word(word))
            .sorted_unstable()
    }

    lhs == rhs || version_words(lhs).eq(version_words(rhs))
}

/// Decorations of titles that don't distinguish versions, all normalized.
///
/// Matched against the normalized contents of a bracketed or dash-separated
/// title suffix.
const IGNORED_TITLE_DECORATIONS: &[&str] = &[
    "album mix",
    "album version",
    "clean",
    "explicit",
    "lp version",
    "main",
    "main version",
    "mono",
    "mono version",
    "original",
    "original mix",
    "original version",
    "radio edit",
    "radio mix",
    "radio version",
    "single edit",
    "single mix",
    "single version",
    "stereo",
    "stereo version",
];

/// Prefix of the source of a track, e.g. "from the movie", all normalized.
const SOURCE_PREFIX: &str = "from ";

/// Prefix of title decorations that describe a remaster, all normalized.
const REMASTER_PREFIX: &str = "remaster";

/// Suffixes of title decorations that describe a remaster, all normalized.
const REMASTER_SUFFIXES: &[&str] = &["remaster", "remastered", "remastered version"];

/// [`VERSION_WORDS`] that also occur in descriptions of a remaster without
/// denoting a different version, e.g. "Remastered Radio Edit".
const REMASTER_VERSION_WORDS: &[&str] = &["edit", "mix", "radio", "version"];

/// Title decorations that lenient version matching tolerates, all normalized.
///
/// Only those that usually don't denote a different arrangement of a track.
const TOLERATED_TITLE_DECORATIONS: &[&str] = &["long version"];

/// A title that has been prepared for matching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NormalizedTitle {
    /// The normalized title without ignored decorations and featured artists.
    pub title: String,

    /// The title without [`TOLERATED_TITLE_DECORATIONS`], if it contains any.
    pub base_title: Option<String>,

    /// Normalized names of featured artists that have been extracted from the title.
    pub featured_artists: Vec<String>,
}

/// Normalizes a title by removing featured artists and decorations
/// that don't distinguish between different versions of a track.
///
/// Version information like "Extended Mix" or "XYZ Remix" is preserved.
#[must_use]
pub(crate) fn normalize_title(title: &str) -> NormalizedTitle {
    let mut featured_artists = Vec::new();
    let mut kept_parts = Vec::new();
    let mut base_parts = Vec::new();
    for (part, is_decoration) in split_title_parts(title) {
        let lowercase = part.trim().to_lowercase();
        // Only decorations contain featured artists, a title might start
        // with a prefix like "With".
        if let Some(artists) = FEATURING_PREFIXES
            .iter()
            .filter(|_| is_decoration)
            .find_map(|prefix| {
                lowercase
                    .strip_prefix(prefix)
                    .filter(|artists| *prefix != WITH_PREFIX || !is_accompaniment(artists))
            })
        {
            featured_artists.extend(split_artists(artists));
            continue;
        }
        if is_decoration {
            let decoration = normalize_text(&lowercase);
            if is_ignored_decoration(&decoration) {
                continue;
            }
            if TOLERATED_TITLE_DECORATIONS.contains(&without_year(&decoration)) {
                kept_parts.push(part);
                continue;
            }
        }
        kept_parts.push(part);
        base_parts.push(part);
    }
    let base_title =
        (base_parts.len() < kept_parts.len()).then(|| normalize_text(&base_parts.join(" ")));
    NormalizedTitle {
        title: normalize_text(&kept_parts.join(" ")),
        base_title,
        featured_artists: featured_artists.into_iter().unique().collect(),
    }
}

/// Skips a leading year, e.g. "2011 remaster".
fn without_year(decoration: &str) -> &str {
    decoration
        .split_once(' ')
        .filter(|(first, _)| first.len() == 4 && first.chars().all(|c| c.is_ascii_digit()))
        .map_or(decoration, |(_, rest)| rest)
}

fn is_ignored_decoration(decoration: &str) -> bool {
    let decoration = without_year(decoration);
    decoration.is_empty()
        || IGNORED_TITLE_DECORATIONS.contains(&decoration)
        || decoration.starts_with(SOURCE_PREFIX)
        || is_remaster_of_same_version(decoration)
}

/// Checks if the decoration describes a remaster, but not of a different version.
///
/// A remaster of e.g. a live recording or a remix is not ignored.
fn is_remaster_of_same_version(decoration: &str) -> bool {
    let is_remaster = decoration.starts_with(REMASTER_PREFIX)
        || REMASTER_SUFFIXES
            .iter()
            .any(|suffix| decoration.ends_with(suffix));
    is_remaster
        && !decoration
            .split(' ')
            .any(|word| is_version_word(word) && !REMASTER_VERSION_WORDS.contains(&word))
}

/// Splits a title into its main part and decorations.
///
/// Decorations are enclosed in brackets or separated by " - ".
/// Returns tuples of (part, `is_decoration`).
fn split_title_parts(title: &str) -> Vec<(&str, bool)> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (index, c) in title.char_indices() {
        match c {
            '(' | '[' | '{' => {
                if depth == 0 {
                    push_title_part(&mut parts, &title[start..index], start > 0);
                    start = index + c.len_utf8();
                }
                depth += 1;
            }
            ')' | ']' | '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    push_title_part(&mut parts, &title[start..index], true);
                    start = index + c.len_utf8();
                }
            }
            _ => (),
        }
    }
    push_title_part(&mut parts, &title[start..], start > 0);
    // Split dash-separated suffixes from the main part, e.g. "Title - Extended Mix".
    let mut split_parts = Vec::with_capacity(parts.len());
    for (part, is_decoration) in parts {
        let mut segments = part.split(" - ");
        if let Some(first) = segments.next() {
            push_title_part(&mut split_parts, first, is_decoration);
        }
        for segment in segments {
            push_title_part(&mut split_parts, segment, true);
        }
    }
    split_parts
}

fn push_title_part<'a>(parts: &mut Vec<(&'a str, bool)>, part: &'a str, is_decoration: bool) {
    let part = part.trim();
    if part.is_empty() {
        return;
    }
    // Only the first part could be the main part.
    let is_decoration = is_decoration || !parts.is_empty();
    parts.push((part, is_decoration));
}

/// Normalizes an ISRC.
///
/// Removes separators and converts to uppercase. Returns `None`
/// if the result is not a valid ISRC with 12 alphanumeric characters.
#[must_use]
pub(crate) fn normalize_isrc(isrc: &str) -> Option<String> {
    let normalized = isrc
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .map(|c| c.to_ascii_uppercase())
        .collect::<String>();
    (normalized.len() == 12 && normalized.chars().all(|c| c.is_ascii_alphanumeric()))
        .then_some(normalized)
}

/// Separators between multiple ISRCs in a single tag value.
const ISRC_SEPARATORS: &[char] = &[';', ',', '/', '|', '\n', '\r', '\0'];

/// Parses all valid ISRCs from a tag value.
///
/// Tags might contain multiple ISRCs, e.g. "DEGE91100015;SEAYD8403110",
/// and iTunes stores them with a prefix, e.g. "Provider:isrc:USRC17607839".
/// Invalid values are ignored, duplicates are omitted.
#[must_use]
pub(crate) fn parse_isrcs(text: &str) -> Vec<String> {
    text.split(ISRC_SEPARATORS)
        .flat_map(|value| {
            // Only the code after the last colon of prefixed values.
            let value = value.rsplit(':').next().unwrap_or_default();
            // Spaces are either within a single ISRC or separate multiple ISRCs.
            normalize_isrc(value).map_or_else(
                || {
                    value
                        .split_whitespace()
                        .filter_map(normalize_isrc)
                        .collect()
                },
                |isrc| vec![isrc],
            )
        })
        .unique()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_text_folds_case_diacritics_and_punctuation() {
        assert_eq!(normalize_text("  Beyoncé -- Halo!  "), "beyonce halo");
        assert_eq!(normalize_text("Don't Stop"), "dont stop");
        assert_eq!(normalize_text("Simon & Garfunkel"), "simon and garfunkel");
        assert_eq!(normalize_text("Ｆｕｌｌｗｉｄｔｈ"), "fullwidth");
        assert_eq!(normalize_text(""), "");
    }

    #[test]
    fn split_artists_handles_separators() {
        assert_eq!(
            split_artists("Daft Punk feat. Pharrell Williams & Nile Rodgers"),
            ["daft punk", "pharrell williams", "nile rodgers"]
        );
        assert_eq!(split_artists("A, B; C / D"), ["a", "b", "c", "d"]);
        assert_eq!(split_artists("Above & Beyond"), ["above", "beyond"]);
        assert_eq!(split_artists("Tiësto vs. Hardwell"), ["tiesto", "hardwell"]);
        // No splitting within words.
        assert_eq!(split_artists("Xavier Fifty"), ["xavier fifty"]);
        assert_eq!(split_artists("A, a"), ["a"]);
    }

    #[test]
    fn normalize_title_strips_decorations() {
        assert_eq!(
            normalize_title("Song (Original Mix)"),
            NormalizedTitle {
                title: "song".into(),
                base_title: None,
                featured_artists: vec![],
            }
        );
        assert_eq!(normalize_title("Song - 2011 Remaster").title, "song");
        assert_eq!(normalize_title("Song - Remastered 2009").title, "song");
        // A leading year is skipped for all decorations.
        assert_eq!(normalize_title("Song - 1999 Single Version").title, "song");
        assert_eq!(
            normalize_title("Song (2004 Remaster of 1983)").title,
            "song"
        );
        assert_eq!(normalize_title("Song (1999 From \"Movie\")").title, "song");
        // A year alone is preserved.
        assert_eq!(normalize_title("Song (2011)").title, "song 2011");
        assert_eq!(normalize_title("Song [Explicit]").title, "song");
        assert_eq!(
            normalize_title("Song (feat. B & C) [Extended Mix]"),
            NormalizedTitle {
                title: "song extended mix".into(),
                base_title: None,
                featured_artists: vec!["b".into(), "c".into()],
            }
        );
        assert_eq!(normalize_title("Song - XYZ Remix").title, "song xyz remix");
        assert_eq!(normalize_title("(Intro)").title, "intro");
        // Featured artists are only extracted from decorations.
        assert_eq!(
            normalize_title("With or Without You"),
            NormalizedTitle {
                title: "with or without you".into(),
                base_title: None,
                featured_artists: vec![],
            }
        );
        assert_eq!(normalize_title("Song - With B").featured_artists, ["b"]);
        assert_eq!(normalize_title("A - B - Radio Edit").title, "a b");
    }

    #[test]
    fn normalize_title_ignores_all_listed_decorations() {
        for decoration in IGNORED_TITLE_DECORATIONS {
            let title = format!("Song ({decoration})");
            assert_eq!(normalize_title(&title).title, "song", "{title}");
        }
        // Only the whole decoration is ignored.
        assert_eq!(
            normalize_title("Song (XYZ Radio Mix)").title,
            "song xyz radio mix"
        );
    }

    #[test]
    fn normalize_title_preserves_remastered_versions() {
        for (title, normalized) in [
            ("Song (Live / Remastered)", "song live remastered"),
            ("Song (XYZ Remix Remastered)", "song xyz remix remastered"),
            (
                "Song (Remastered Live Version)",
                "song remastered live version",
            ),
            (
                "Song - 2011 Acoustic Remaster",
                "song 2011 acoustic remaster",
            ),
            // Still ignored.
            ("Song (Remastered Version)", "song"),
            ("Song - 2011 Remastered Mix", "song"),
            ("Song (Radio Edit / Remastered)", "song"),
            ("Song (From \"Live and Let Die\" / Remastered)", "song"),
        ] {
            assert_eq!(normalize_title(title).title, normalized, "{title}");
        }
    }

    #[test]
    fn normalize_title_separates_tolerated_decorations() {
        for (title, base_title) in [
            ("Song - Long Version", Some("song")),
            (
                "Song (2011 Long Version) [XYZ Remix]",
                Some("song xyz remix"),
            ),
            ("Song (Extended Mix)", None),
            ("Song (Edit)", None),
            // Always ignored.
            ("Song - Radio Edit", None),
            // Not a decoration.
            ("Long Version", None),
        ] {
            assert_eq!(
                normalize_title(title).base_title.as_deref(),
                base_title,
                "{title}"
            );
        }
    }

    #[test]
    fn normalize_title_preserves_accompaniment() {
        for (title, normalized) in [
            ("Song (With Vocals)", "song with vocals"),
            ("Song - with Strings & Choir", "song with strings and choir"),
            ("Song (with a Piano)", "song with a piano"),
        ] {
            assert_eq!(
                normalize_title(title),
                NormalizedTitle {
                    title: normalized.into(),
                    base_title: None,
                    featured_artists: vec![],
                }
            );
        }
        assert_eq!(
            normalize_title("Song (with London Symphony Orchestra)").featured_artists,
            ["london symphony orchestra"]
        );
    }

    #[test]
    fn version_words_distinguish_titles() {
        for (lhs, rhs, expected) in [
            ("song", "sonng", true),
            ("song live", "live song", true),
            ("song", "song live", false),
            ("live forever", "live forever live", false),
            ("song radio edit", "song extended mix", false),
            ("song with strings", "song", false),
            // Only whole words.
            ("song", "song alive", true),
        ] {
            assert_eq!(has_same_version_words(lhs, rhs), expected, "{lhs} {rhs}");
            assert_eq!(has_same_version_words(rhs, lhs), expected, "{rhs} {lhs}");
        }
    }

    #[test]
    fn normalize_isrc_validates() {
        assert_eq!(
            normalize_isrc("us-rc1-76-07839").as_deref(),
            Some("USRC17607839")
        );
        assert_eq!(
            normalize_isrc("USRC17607839").as_deref(),
            Some("USRC17607839")
        );
        assert_eq!(normalize_isrc("USRC1760783"), None);
        assert_eq!(normalize_isrc("USRC1760783?"), None);
    }

    #[test]
    fn parse_isrcs_handles_multiple_and_prefixed_values() {
        assert_eq!(parse_isrcs("us-rc1-76-07839"), ["USRC17607839"]);
        assert_eq!(
            parse_isrcs("DEGE91100015;FRR849913902; SEAYD8403110"),
            ["DEGE91100015", "FRR849913902", "SEAYD8403110"]
        );
        assert_eq!(
            parse_isrcs("BMGRightsManagementUKLtd:isrc:DEC229200600"),
            ["DEC229200600"]
        );
        assert_eq!(
            parse_isrcs("USRC17607839 DEC229200600\0USRC17607839"),
            ["USRC17607839", "DEC229200600"]
        );
        assert_eq!(parse_isrcs("invalid; "), Vec::<String>::new());
        assert_eq!(parse_isrcs(""), Vec::<String>::new());
    }
}
