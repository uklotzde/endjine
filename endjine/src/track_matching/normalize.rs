// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Normalization of track titles and artist names for matching.

use std::borrow::Cow;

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

/// Prefix of words that describe a remaster, e.g. "remastered", all normalized.
const REMASTER_PREFIX: &str = "remaster";

/// Remainders of a remaster description that don't denote a different version,
/// e.g. "Remastered Mix", all normalized.
const GENERIC_REMASTER_REMAINDERS: &[&str] = &["edit", "mix", "radio", "version"];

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

    /// Normalized names that distinguish versions, e.g. of the remixers.
    ///
    /// Also part of the title.
    pub version_names: Vec<String>,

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
    let mut version_names = Vec::new();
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
        let mut part = Cow::Borrowed(part);
        if is_decoration {
            let normalized = normalize_text(&lowercase);
            let mut decoration = without_year(&normalized);
            let remaster_of = without_remaster(decoration);
            if let Some(remainder) = &remaster_of {
                if !is_remastered_version(remainder) {
                    continue;
                }
                decoration = remainder;
                part = Cow::Owned(remainder.clone());
            } else if is_ignored_decoration(decoration) {
                continue;
            }
            version_names.extend(split_version_names(&part));
            if TOLERATED_TITLE_DECORATIONS.contains(&decoration) {
                kept_parts.push(part);
                continue;
            }
        }
        kept_parts.push(part.clone());
        base_parts.push(part);
    }
    let base_title =
        (base_parts.len() < kept_parts.len()).then(|| normalize_text(&base_parts.join(" ")));
    NormalizedTitle {
        title: normalize_text(&kept_parts.join(" ")),
        base_title,
        version_names: version_names.into_iter().unique().collect(),
        featured_artists: featured_artists.into_iter().unique().collect(),
    }
}

/// Extracts the normalized names from the description of a version.
///
/// All words before the last of the [`VERSION_WORDS`], e.g. "Tiësto" and "Hardwell" from
/// "Tiësto & Hardwell Extended Remix". Returns no names for other decorations
/// or if the names follow, e.g. "Live at Wembley".
fn split_version_names(decoration: &str) -> Vec<String> {
    let words = decoration
        .split_whitespace()
        .map(|word| (word, normalize_text(word)))
        .collect::<Vec<_>>();
    let Some(last_version_word) = words
        .iter()
        .rposition(|(_, normalized)| VERSION_WORDS.contains(&normalized.as_str()))
    else {
        return Vec::new();
    };
    // The original words still contain the separators between the names.
    let names = words[..last_version_word]
        .iter()
        .filter(|(_, normalized)| !is_version_word(normalized) && !is_year(normalized))
        .map(|(word, _)| word)
        .join(" ");
    split_artists(&names)
}

pub(super) fn is_year(word: &str) -> bool {
    word.len() == 4 && word.chars().all(|c| c.is_ascii_digit())
}

/// Skips a leading year, e.g. "1999 single version".
fn without_year(decoration: &str) -> &str {
    decoration
        .split_once(' ')
        .filter(|(first, _)| is_year(first))
        .map_or(decoration, |(_, rest)| rest)
}

fn is_ignored_decoration(decoration: &str) -> bool {
    decoration.is_empty()
        || IGNORED_TITLE_DECORATIONS.contains(&decoration)
        || decoration.starts_with(SOURCE_PREFIX)
}

/// Removes the description of a remaster from a decoration.
///
/// Also removes adjacent years and a directly following "version", e.g.
/// "live 2011 remastered version" becomes "live". Returns `None` if the
/// decoration doesn't describe a remaster.
fn without_remaster(decoration: &str) -> Option<String> {
    let is_remaster = |word: &str| word.starts_with(REMASTER_PREFIX);
    if !decoration.split(' ').any(is_remaster) {
        return None;
    }
    let mut remainder = String::with_capacity(decoration.len());
    let mut follows_remaster = false;
    let mut words = decoration.split(' ').peekable();
    while let Some(word) = words.next() {
        let is_noise = is_remaster(word)
            || (follows_remaster && (word == "version" || is_year(word)))
            || (is_year(word) && words.peek().is_some_and(|next| is_remaster(next)));
        follows_remaster = is_remaster(word);
        if is_noise {
            continue;
        }
        if !remainder.is_empty() {
            remainder.push(' ');
        }
        remainder.push_str(word);
    }
    Some(remainder)
}

/// Checks if the remainder of a remaster description denotes a different version.
///
/// Other remainders like "of 1983" or the name of an engineer are irrelevant.
fn is_remastered_version(remainder: &str) -> bool {
    !is_ignored_decoration(remainder)
        && !GENERIC_REMASTER_REMAINDERS.contains(&remainder)
        && remainder.split(' ').any(is_version_word)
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
                version_names: vec![],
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
                version_names: vec![],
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
                version_names: vec![],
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
            ("Song (Live / Remastered)", "song live"),
            ("Song (Live Remastered Version)", "song live"),
            ("Song (Remastered 2011 Live)", "song live"),
            ("Song (Remastered Live Version)", "song live version"),
            ("Song - 2011 Acoustic Remaster", "song acoustic"),
            ("Song (Acoustic 2011 Remaster)", "song acoustic"),
            ("Song (XYZ Remix Remastered)", "song xyz remix"),
            ("Song (XYZ Mix Remastered)", "song xyz mix"),
            ("Song (XYZ Edit Remastered)", "song xyz edit"),
            ("Song (Remastered Dance Mix)", "song dance mix"),
            // Still ignored.
            ("Song (Remastered Version)", "song"),
            ("Song - 2011 Remastered Mix", "song"),
            ("Song (Radio Edit / Remastered)", "song"),
            ("Song (Digitally Remastered)", "song"),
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
            ("Song (Long Version / Remastered)", Some("song")),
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
                    version_names: vec![],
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
    fn normalize_title_extracts_version_names() {
        for (title, names) in [
            ("Song (Tiësto Remix)", &["tiesto"][..]),
            (
                "Song - Tiësto & Hardwell Extended Remix",
                &["tiesto", "hardwell"],
            ),
            ("Song (A, B Remix) [C Edit]", &["a", "b", "c"]),
            ("Song (2011 XYZ Mix / Remastered)", &["xyz"]),
            ("Song (Long Version)", &["long"]),
            ("Song (Extended Mix)", &[]),
            ("Song (Radio Edit)", &[]),
            ("Song (Live at Wembley)", &[]),
            ("Song (Tiësto Remix with Vocals)", &["tiesto"]),
            ("Song (With Strings & Choir)", &[]),
            ("Song (Subtitle)", &[]),
            // Not a decoration.
            ("Tiësto Remix", &[]),
        ] {
            assert_eq!(normalize_title(title).version_names, names, "{title}");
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
