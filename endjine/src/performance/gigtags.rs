// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Lossless mapping of [`CuesAndLoops`] to and from _gig tags_.
//!
//! All tags share the facet [`GIGTAG_FACET`]. The first property
//! determines the kind of tag. All positions are sample offsets,
//! formatted as the shortest decimal number that parses back into
//! the exact same `f64` value.
//!
//! - Main cue (always present):
//!   `enginedj?main=<adjusted>[&at=<m:ss>][&rate=<Hz>]&default=<default>[&adjusted=1]`
//! - Quick cue in slot `n` (1-based, only if not empty):
//!   `enginedj?cue=<n>[&at=<m:ss>][&sample=<offset>][&color=<hex>][&label=<text>]`
//! - Loop in slot `n` (1-based, only if not empty):
//!   `enginedj?loop=<n>[&at=<m:ss>-<m:ss>][&start=<offset>][&end=<offset>][&color=<hex>][&label=<text>][&active=1]`
//!
//! The property `rate` contains the sample rate of all sample offsets, if
//! known. The sample offsets are converted when decoding the tags for an
//! audio file with a different sample rate, e.g. after replacing the file.
//!
//! If the sample rate is known, the property `at` is inserted after the
//! first property. It contains the position in a human-readable format
//! `[-]m:ss`, truncated to whole seconds: The adjusted main cue, the
//! quick cue, or `<start>-<end>` of a loop (each part only if set). When
//! decoding, this property is only used for detecting a different sample
//! rate in tags of previous versions without `rate`.
//!
//! Optional properties are omitted if they have their default value:
//! An unset position, an empty label, the color of an empty slot
//! (transparent black), or a `false` flag. Colors are formatted as
//! `rrggbb` if opaque and `aarrggbb` otherwise.
//!
//! Slots without a tag are empty. A text without any tag of this facet
//! contains no information about cues and loops. Otherwise it contains
//! the complete information.

use std::collections::HashMap;

use anyhow::{Context as _, bail, ensure};
use gigtag::{DecodedTags, TagParts};
use itertools::Itertools as _;

use super::cues_and_loops::{
    Color, CuesAndLoops, Loop, MainCue, QuickCue, SLOT_COUNT, UNSET_SAMPLE_OFFSET,
    is_sample_offset_set,
};

/// The facet of all tags.
pub const GIGTAG_FACET: &str = "enginedj";

pub type GigTag = gigtag::Tag<String, String, String, String>;

type GigTagProperty = gigtag::Property<String, String>;

const PROP_MAIN: &str = "main";
const PROP_DEFAULT: &str = "default";
const PROP_ADJUSTED: &str = "adjusted";
const PROP_CUE: &str = "cue";
const PROP_SAMPLE: &str = "sample";
const PROP_LOOP: &str = "loop";
const PROP_START: &str = "start";
const PROP_END: &str = "end";
const PROP_COLOR: &str = "color";
const PROP_LABEL: &str = "label";
const PROP_ACTIVE: &str = "active";
const PROP_RATE: &str = "rate";
const PROP_AT: &str = "at";

const FLAG_VALUE: &str = "1";

/// Prefix of encoded tags of [`GIGTAG_FACET`].
const GIGTAG_TOKEN_PREFIX: &str = "enginedj?";

/// Checks if a token of a text is supposed to be a tag of [`GIGTAG_FACET`].
fn is_gigtag_token(token: &str) -> bool {
    token.starts_with(GIGTAG_TOKEN_PREFIX)
}

/// Checks if the tag is the first of a set of tags.
fn is_main_gigtag(tag: &GigTag) -> bool {
    is_gigtag(tag)
        && tag
            .props()
            .first()
            .is_some_and(|prop| prop.name() == PROP_MAIN)
}

/// Removes all tags of [`GIGTAG_FACET`] from a text, wherever they occur.
fn remove_gigtag_tokens(text: &str) -> String {
    let mut remaining = String::with_capacity(text.len());
    // Tokens include the trailing whitespace character.
    for token in text.split_inclusive(char::is_whitespace) {
        if !is_gigtag_token(token) {
            remaining.push_str(token);
        } else if token.ends_with('\n') && !remaining.is_empty() && !remaining.ends_with('\n') {
            // Preserve the line break after other text.
            remaining.push('\n');
        }
    }
    remaining
}

fn prop(name: &str, value: impl Into<String>) -> anyhow::Result<GigTagProperty> {
    GigTagProperty::new(name.to_owned(), value.into())
        .with_context(|| format!("property \"{name}\""))
}

fn format_sample_offset(sample_offset: f64) -> anyhow::Result<String> {
    ensure!(
        sample_offset.is_finite(),
        "invalid sample offset {sample_offset}"
    );
    // The `Display` impl produces the shortest representation that
    // round-trips and never uses an exponent.
    Ok(sample_offset.to_string())
}

fn parse_sample_offset(value: &str) -> anyhow::Result<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|sample_offset| sample_offset.is_finite())
        .with_context(|| format!("invalid sample offset \"{value}\""))
}

const fn is_valid_sample_rate(sample_rate: f64) -> bool {
    sample_rate.is_finite() && sample_rate > 0.0
}

fn parse_sample_rate(value: &str) -> anyhow::Result<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|sample_rate| is_valid_sample_rate(*sample_rate))
        .with_context(|| format!("invalid sample rate \"{value}\""))
}

/// Formats a sample offset as a human-readable position `[-]m:ss`.
///
/// Truncated to whole seconds.
fn format_position(sample_offset: f64, sample_rate: f64) -> String {
    debug_assert!(sample_rate > 0.0);
    let seconds = (sample_offset / sample_rate).abs().trunc();
    // Saturating conversion, only for display purposes.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let seconds = seconds as u64;
    let sign = if sample_offset < 0.0 && seconds > 0 {
        "-"
    } else {
        ""
    };
    format!(
        "{sign}{minutes}:{seconds:02}",
        minutes = seconds / 60,
        seconds = seconds % 60
    )
}

fn parse_slot(value: &str) -> anyhow::Result<usize> {
    value
        .parse::<usize>()
        .ok()
        .filter(|slot| (1..=SLOT_COUNT).contains(slot))
        .with_context(|| format!("invalid slot \"{value}\""))
}

fn parse_flag(value: &str) -> anyhow::Result<bool> {
    ensure!(value == FLAG_VALUE, "invalid flag value \"{value}\"");
    Ok(true)
}

fn new_tag(props: Vec<GigTagProperty>) -> anyhow::Result<GigTag> {
    GigTag::from_parts(TagParts {
        facet: GIGTAG_FACET.to_owned(),
        label: String::new(),
        props,
    })
    .context("create tag")
}

/// Checks if the tag belongs to [`GIGTAG_FACET`].
#[must_use]
pub fn is_gigtag(tag: &GigTag) -> bool {
    tag.facet() == GIGTAG_FACET
}

impl CuesAndLoops {
    /// Encodes all information as _gig tags_.
    ///
    /// The `sample_rate` in Hz is needed for restoring the sample offsets if the
    /// sample rate of the audio file has changed, and for the human-readable
    /// positions. Both are omitted if it is `None` or invalid.
    ///
    /// Fails if the information could not be restored losslessly from the tags.
    pub fn to_gigtags(&self, sample_rate: Option<f64>) -> anyhow::Result<Vec<GigTag>> {
        let Self {
            quick_cues,
            main_cue,
            loops,
            active_on_load_loops,
        } = self;
        let sample_rate = sample_rate.filter(|sample_rate| is_valid_sample_rate(*sample_rate));
        let mut tags = Vec::with_capacity(1 + quick_cues.len() + loops.len());

        tags.push(main_cue_tag(main_cue, sample_rate)?);

        for (index, quick_cue) in quick_cues.iter().enumerate() {
            if quick_cue.is_empty() {
                continue;
            }
            tags.push(quick_cue_tag(index, quick_cue, sample_rate)?);
        }

        let mut unhandled_active_on_load_loops = *active_on_load_loops;
        for (index, lp) in loops.iter().enumerate() {
            let is_active_on_load = self.is_loop_active_on_load(index);
            if lp.is_empty() && !is_active_on_load {
                continue;
            }
            let mut props = loop_props(index, lp, sample_rate)?;
            if is_active_on_load {
                props.push(prop(PROP_ACTIVE, FLAG_VALUE)?);
                unhandled_active_on_load_loops &= !(1 << index);
            }
            tags.push(new_tag(props)?);
        }
        ensure!(
            unhandled_active_on_load_loops == 0,
            "active on load loops {active_on_load_loops:#b} refer to missing loops"
        );

        // Covers everything that is not checked above, e.g. the number of slots.
        let restored = Self::from_gigtags(&tags, sample_rate)
            .context("decode tags")?
            .context("no tags")?;
        ensure!(restored == *self, "mismatching data after decoding tags");

        Ok(tags)
    }

    /// Decodes all information from _gig tags_.
    ///
    /// Tags of other facets are ignored. Returns `Ok(None)` if there
    /// are no tags of facet [`GIGTAG_FACET`].
    ///
    /// The `sample_rate` in Hz is that of the audio file. All sample offsets are
    /// converted if the tags contain a different one. Fails if the sample rate of the
    /// tags is unknown, but their positions indicate a different one. The
    /// sample offsets are returned as is if `sample_rate` is `None` or invalid.
    pub fn from_gigtags<'a>(
        tags: impl IntoIterator<Item = &'a GigTag>,
        sample_rate: Option<f64>,
    ) -> anyhow::Result<Option<Self>> {
        let mut tags = tags.into_iter().filter(|tag| is_gigtag(tag)).peekable();
        if tags.peek().is_none() {
            return Ok(None);
        }
        let sample_rate = sample_rate.filter(|sample_rate| is_valid_sample_rate(*sample_rate));
        let mut decoder = Decoder::new(sample_rate);
        for tag in tags {
            decoder
                .decode_tag(tag)
                .with_context(|| format!("tag \"{tag}\""))?;
        }
        decoder.finish().map(Some)
    }

    /// Replaces all tags of facet [`GIGTAG_FACET`] in a text field, e.g. a comment.
    ///
    /// The remaining text and all other tags are preserved. The new tags are appended.
    /// Existing tags are also replaced if they are followed by other text.
    ///
    /// See [`Self::to_gigtags()`] for `sample_rate`.
    pub fn update_gigtags_in_text(
        &self,
        text: &str,
        sample_rate: Option<f64>,
    ) -> anyhow::Result<String> {
        let mut decoded = DecodedTags::<String, String, String, String>::decode_str(text);
        decoded.tags.retain(|tag| !is_gigtag(tag));
        decoded.undecoded_prefix = remove_gigtag_tokens(&decoded.undecoded_prefix);
        decoded.tags.extend(self.to_gigtags(sample_rate)?);
        Ok(decoded.reencode())
    }

    /// Decodes all information from the tags in a text field, e.g. a comment.
    ///
    /// The tags might be followed by other text, e.g. after editing a comment
    /// manually. Tags at the end of the text take precedence.
    ///
    /// Returns `Ok(None)` if there are no tags of facet [`GIGTAG_FACET`].
    ///
    /// See [`Self::from_gigtags()`] for `sample_rate`.
    pub fn from_gigtags_in_text(
        text: &str,
        sample_rate: Option<f64>,
    ) -> anyhow::Result<Option<Self>> {
        let DecodedTags {
            tags,
            undecoded_prefix,
            ..
        } = DecodedTags::<String, String, String, String>::decode_str(text);
        if tags.iter().any(is_main_gigtag) {
            return Self::from_gigtags(&tags, sample_rate);
        }
        let mut all_tags = undecoded_prefix
            .split_whitespace()
            .filter(|token| is_gigtag_token(token))
            .map(|token| {
                GigTag::decode_str(token).with_context(|| format!("invalid tag \"{token}\""))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        all_tags.extend(tags);
        Self::from_gigtags(&all_tags, sample_rate)
    }
}

/// The position of the adjusted main cue, if set.
fn main_cue_position(main_cue: &MainCue) -> Option<f64> {
    Some(main_cue.adjusted_sample_offset)
        .filter(|sample_offset| is_sample_offset_set(*sample_offset))
}

/// The position of a quick cue, if set.
fn quick_cue_position(quick_cue: &QuickCue) -> Option<f64> {
    quick_cue.is_set().then_some(quick_cue.sample_offset)
}

/// The start and end position of a loop, if set.
fn loop_positions(lp: &Loop) -> [Option<f64>; 2] {
    [
        lp.is_start_set.then_some(lp.start_sample_offset),
        lp.is_end_set.then_some(lp.end_sample_offset),
    ]
}

fn main_cue_tag(main_cue: &MainCue, sample_rate: Option<f64>) -> anyhow::Result<GigTag> {
    let MainCue {
        adjusted_sample_offset,
        is_adjusted,
        default_sample_offset,
    } = main_cue;
    let mut props = vec![prop(
        PROP_MAIN,
        format_sample_offset(*adjusted_sample_offset)?,
    )?];
    push_at(&mut props, sample_rate, &[main_cue_position(main_cue)])?;
    if let Some(sample_rate) = sample_rate {
        props.push(prop(PROP_RATE, sample_rate.to_string())?);
    }
    props.push(prop(
        PROP_DEFAULT,
        format_sample_offset(*default_sample_offset)?,
    )?);
    if *is_adjusted {
        props.push(prop(PROP_ADJUSTED, FLAG_VALUE)?);
    }
    new_tag(props)
}

/// Encodes the quick cue in the slot with the given (0-based) index.
fn quick_cue_tag(
    index: usize,
    quick_cue: &QuickCue,
    sample_rate: Option<f64>,
) -> anyhow::Result<GigTag> {
    let slot = index + 1;
    ensure!(slot <= SLOT_COUNT, "unsupported quick cue slot {slot}");
    let QuickCue {
        label,
        sample_offset,
        color,
    } = quick_cue;
    let mut props = vec![prop(PROP_CUE, slot.to_string())?];
    push_at(&mut props, sample_rate, &[quick_cue_position(quick_cue)])?;
    if quick_cue.is_set() {
        props.push(prop(PROP_SAMPLE, format_sample_offset(*sample_offset)?)?);
    }
    push_color_and_label(&mut props, *color, label)?;
    new_tag(props)
}

/// Encodes the loop in the slot with the given (0-based) index.
///
/// Without [`PROP_ACTIVE`], which is not part of the loop.
fn loop_props(
    index: usize,
    lp: &Loop,
    sample_rate: Option<f64>,
) -> anyhow::Result<Vec<GigTagProperty>> {
    let slot = index + 1;
    ensure!(slot <= SLOT_COUNT, "unsupported loop slot {slot}");
    let Loop {
        label,
        start_sample_offset,
        end_sample_offset,
        is_start_set,
        is_end_set,
        color,
    } = lp;
    let mut props = vec![prop(PROP_LOOP, slot.to_string())?];
    push_at(&mut props, sample_rate, &loop_positions(lp))?;
    for (name, is_set, sample_offset) in [
        (PROP_START, *is_start_set, *start_sample_offset),
        (PROP_END, *is_end_set, *end_sample_offset),
    ] {
        if is_set {
            props.push(prop(name, format_sample_offset(sample_offset)?)?);
        } else {
            // Only the sentinel value could be restored.
            ensure!(
                !is_sample_offset_set(sample_offset),
                "unset {name} of loop {slot} has unexpected sample offset {sample_offset}"
            );
        }
    }
    push_color_and_label(&mut props, *color, label)?;
    Ok(props)
}

/// Appends the property [`PROP_AT`].
///
/// Nothing is appended if the sample rate is unknown or if all positions
/// are unset.
fn push_at(
    props: &mut Vec<GigTagProperty>,
    sample_rate: Option<f64>,
    sample_offsets: &[Option<f64>],
) -> anyhow::Result<()> {
    if let Some(sample_rate) = sample_rate
        && sample_offsets.iter().any(Option::is_some)
    {
        props.push(prop(PROP_AT, format_at(sample_offsets, sample_rate))?);
    }
    Ok(())
}

/// Formats the value of [`PROP_AT`].
///
/// Multiple positions are joined by `-`, unset positions are left empty.
fn format_at(sample_offsets: &[Option<f64>], sample_rate: f64) -> String {
    sample_offsets
        .iter()
        .map(|sample_offset| {
            sample_offset.map_or_else(String::new, |sample_offset| {
                format_position(sample_offset, sample_rate)
            })
        })
        .join("-")
}

fn push_color_and_label(
    props: &mut Vec<GigTagProperty>,
    color: Color,
    label: &str,
) -> anyhow::Result<()> {
    if !color.is_empty() {
        props.push(prop(PROP_COLOR, color.to_string())?);
    }
    if !label.is_empty() {
        props.push(prop(PROP_LABEL, label)?);
    }
    Ok(())
}

/// The contents of all tags that have been decoded so far.
struct Decoder {
    /// The sample rate of the audio file, if known.
    file_sample_rate: Option<f64>,

    /// The sample rate of the sample offsets in the tags, if known.
    tags_sample_rate: Option<f64>,

    /// Whether any [`PROP_AT`] differs from the position in the audio file.
    has_deviating_positions: bool,

    main_cue: Option<MainCue>,
    quick_cues: [Option<QuickCue>; SLOT_COUNT],
    loops: [Option<Loop>; SLOT_COUNT],
    active_on_load_loops: i64,
}

impl Decoder {
    const fn new(file_sample_rate: Option<f64>) -> Self {
        Self {
            file_sample_rate,
            tags_sample_rate: None,
            has_deviating_positions: false,
            main_cue: None,
            quick_cues: [const { None }; SLOT_COUNT],
            loops: [const { None }; SLOT_COUNT],
            active_on_load_loops: 0,
        }
    }

    /// Decodes a tag of facet [`GIGTAG_FACET`].
    ///
    /// The caller is responsible for adding the tag to the error.
    fn decode_tag(&mut self, tag: &GigTag) -> anyhow::Result<()> {
        let Self {
            file_sample_rate,
            tags_sample_rate,
            has_deviating_positions,
            main_cue,
            quick_cues,
            loops,
            active_on_load_loops,
        } = self;
        ensure!(!tag.has_label(), "unexpected label");
        let mut props = Props::new(tag.props())?;
        let mut check_at = |at: Option<&str>, sample_offsets: &[Option<f64>]| {
            if let (Some(at), Some(sample_rate)) = (at, *file_sample_rate) {
                *has_deviating_positions |= at != format_at(sample_offsets, sample_rate);
            }
        };
        let at = props.take(PROP_AT);
        match tag.props().first().map(|prop| prop.name().as_str()) {
            Some(PROP_MAIN) => {
                ensure!(main_cue.is_none(), "duplicate main cue");
                let decoded = props.take_main_cue()?;
                *tags_sample_rate = props.take(PROP_RATE).map(parse_sample_rate).transpose()?;
                props.finish()?;
                let decoded = decoded.context("incomplete main cue")?;
                check_at(at, &[main_cue_position(&decoded)]);
                *main_cue = Some(decoded);
            }
            Some(PROP_CUE) => {
                let index = props.take_slot(PROP_CUE)?;
                let quick_cue = props.take_quick_cue()?;
                props.finish()?;
                let slot = &mut quick_cues[index];
                ensure!(slot.is_none(), "duplicate quick cue {}", index + 1);
                check_at(at, &[quick_cue_position(&quick_cue)]);
                *slot = Some(quick_cue);
            }
            Some(PROP_LOOP) => {
                let index = props.take_slot(PROP_LOOP)?;
                let lp = props.take_loop()?;
                if props.take_flag(PROP_ACTIVE)? {
                    *active_on_load_loops |= 1 << index;
                }
                props.finish()?;
                let slot = &mut loops[index];
                ensure!(slot.is_none(), "duplicate loop {}", index + 1);
                check_at(at, &loop_positions(&lp));
                *slot = Some(lp);
            }
            _ => bail!("neither a main cue, a quick cue, nor a loop"),
        }
        Ok(())
    }

    fn finish(self) -> anyhow::Result<CuesAndLoops> {
        let Self {
            file_sample_rate,
            tags_sample_rate,
            has_deviating_positions,
            main_cue,
            quick_cues,
            loops,
            active_on_load_loops,
        } = self;
        let mut cues_and_loops = CuesAndLoops {
            quick_cues: quick_cues
                .into_iter()
                .map(|quick_cue| quick_cue.unwrap_or(QuickCue::EMPTY))
                .collect(),
            main_cue: main_cue.context("missing main cue")?,
            loops: loops
                .into_iter()
                .map(|lp| lp.unwrap_or(Loop::EMPTY))
                .collect(),
            active_on_load_loops,
        };
        match (tags_sample_rate, file_sample_rate) {
            (Some(tags_sample_rate), Some(file_sample_rate)) => {
                cues_and_loops.convert_sample_rate(tags_sample_rate, file_sample_rate);
            }
            (None, Some(file_sample_rate)) => ensure!(
                !has_deviating_positions,
                "the positions do not match the sample offsets at {file_sample_rate} Hz, the tags probably belong to a file with a different sample rate"
            ),
            (_, None) => (),
        }
        Ok(cues_and_loops)
    }
}

/// Properties of a tag by name that are consumed while parsing.
struct Props<'a> {
    values: HashMap<&'a str, &'a str>,
}

impl<'a> Props<'a> {
    fn new(props: &'a [GigTagProperty]) -> anyhow::Result<Self> {
        let mut values = HashMap::with_capacity(props.len());
        for prop in props {
            let name = prop.name();
            ensure!(
                values
                    .insert(name.as_str(), prop.value().as_str())
                    .is_none(),
                "duplicate property \"{name}\""
            );
        }
        Ok(Self { values })
    }

    fn take(&mut self, name: &str) -> Option<&'a str> {
        self.values.remove(name)
    }

    fn take_slot(&mut self, name: &str) -> anyhow::Result<usize> {
        let value = self.take(name).unwrap_or_default();
        // Convert the 1-based slot into a 0-based index.
        parse_slot(value).map(|slot| slot - 1)
    }

    fn take_sample_offset(&mut self, name: &str) -> anyhow::Result<Option<f64>> {
        self.take(name).map(parse_sample_offset).transpose()
    }

    fn take_flag(&mut self, name: &str) -> anyhow::Result<bool> {
        self.take(name)
            .map_or(Ok(false), parse_flag)
            .with_context(|| format!("property \"{name}\""))
    }

    /// Returns an empty color if not available.
    fn take_color(&mut self) -> anyhow::Result<Color> {
        self.take(PROP_COLOR)
            .map_or(Ok(Color::EMPTY), Color::parse_hex)
    }

    fn take_label(&mut self) -> String {
        self.take(PROP_LABEL).unwrap_or_default().to_owned()
    }

    /// Returns `Ok(None)` if a sample offset is missing.
    fn take_main_cue(&mut self) -> anyhow::Result<Option<MainCue>> {
        let adjusted_sample_offset = self.take_sample_offset(PROP_MAIN)?;
        let default_sample_offset = self.take_sample_offset(PROP_DEFAULT)?;
        let is_adjusted = self.take_flag(PROP_ADJUSTED)?;
        Ok(adjusted_sample_offset.zip(default_sample_offset).map(
            |(adjusted_sample_offset, default_sample_offset)| MainCue {
                adjusted_sample_offset,
                is_adjusted,
                default_sample_offset,
            },
        ))
    }

    /// Takes all properties of a quick cue, except its slot.
    fn take_quick_cue(&mut self) -> anyhow::Result<QuickCue> {
        Ok(QuickCue {
            sample_offset: self
                .take_sample_offset(PROP_SAMPLE)?
                .unwrap_or(UNSET_SAMPLE_OFFSET),
            color: self.take_color()?,
            label: self.take_label(),
        })
    }

    /// Takes all properties of a loop, except its slot and [`PROP_ACTIVE`].
    fn take_loop(&mut self) -> anyhow::Result<Loop> {
        let start_sample_offset = self.take_sample_offset(PROP_START)?;
        let end_sample_offset = self.take_sample_offset(PROP_END)?;
        Ok(Loop {
            is_start_set: start_sample_offset.is_some(),
            is_end_set: end_sample_offset.is_some(),
            start_sample_offset: start_sample_offset.unwrap_or(UNSET_SAMPLE_OFFSET),
            end_sample_offset: end_sample_offset.unwrap_or(UNSET_SAMPLE_OFFSET),
            color: self.take_color()?,
            label: self.take_label(),
        })
    }

    fn finish(self) -> anyhow::Result<()> {
        let Self { values } = self;
        if let Some(name) = values.keys().next() {
            bail!("unknown property \"{name}\"");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::format_position;
    use crate::performance::cues_and_loops::{
        CuesAndLoops, Loop, MainCue, QuickCue, SLOT_COUNT, tests::sample,
    };

    const SAMPLE_RATE: f64 = 44_100.0;

    #[test]
    fn roundtrip() {
        let cues_and_loops = sample();
        let tags = cues_and_loops.to_gigtags(Some(SAMPLE_RATE)).unwrap();
        let encoded = tags.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            encoded,
            [
                "enginedj?main=10801.651736871034&at=0:00&rate=44100&default=10798.307617187485&adjusted=1",
                "enginedj?cue=1&at=0:00&sample=10798.307617187485&color=f4d338&label=Intro",
                "enginedj?cue=5&at=2:15&sample=5992943.374879633&color=1571e2&label=%20Drop%20%26%20%231%20/%20100%25%20%F0%9F%94%A5%20",
                "enginedj?cue=7&at=0:00&sample=-0.0000000000006821210263296962&color=80f4d338&label=x",
                "enginedj?loop=1&at=0:00-0:05&start=10798.307617187485&end=236543.7182323144&color=f4d338&label=CueLoop8",
                "enginedj?loop=4&at=2:18-2:23&start=6105666.928690541&end=6331412.339305668&color=1571e2&active=1",
            ]
        );
        let decoded = CuesAndLoops::from_gigtags(&tags, Some(SAMPLE_RATE))
            .unwrap()
            .unwrap();
        assert_eq!(decoded, cues_and_loops);
    }

    #[test]
    fn roundtrip_without_sample_rate() {
        let cues_and_loops = sample();
        for sample_rate in [None, Some(0.0), Some(f64::NAN)] {
            let tags = cues_and_loops.to_gigtags(sample_rate).unwrap();
            assert!(
                tags.iter()
                    .flat_map(gigtag::Tag::props)
                    .all(|prop| !["at", "rate"].contains(&prop.name().as_str()))
            );
            let decoded = CuesAndLoops::from_gigtags(&tags, sample_rate)
                .unwrap()
                .unwrap();
            assert_eq!(decoded, cues_and_loops);
        }
    }

    #[test]
    fn decoding_errors() {
        let decode = |text: &str| {
            let err = CuesAndLoops::from_gigtags_in_text(text, None).unwrap_err();
            format!("{err:#}")
        };
        assert_eq!(decode("enginedj?cue=1"), "missing main cue");
        // All other errors mention the invalid tag.
        for (valid_tags, invalid_tag, expected) in [
            ("", "enginedj?main=1", "incomplete main cue"),
            (
                "",
                "enginedj?main=x&default=2",
                "invalid sample offset \"x\"",
            ),
            ("", "enginedj?main=1&x=2", "unknown property \"x\""),
            ("", "enginedj?main=1&main=2", "duplicate property \"main\""),
            (
                "enginedj?main=1&default=2",
                "enginedj?main=x&default=2",
                "duplicate main cue",
            ),
            (
                "enginedj?main=1&default=2",
                "enginedj?cue=9&sample=x",
                "invalid slot \"9\"",
            ),
            (
                "enginedj?main=1&default=2",
                "enginedj?cue=1&sample=x&y=z",
                "invalid sample offset \"x\"",
            ),
            (
                "enginedj?main=1&default=2 enginedj?cue=2",
                "enginedj?cue=2&label=a",
                "duplicate quick cue 2",
            ),
            (
                "enginedj?main=1&default=2",
                "enginedj?loop=1&active=0&y=z",
                "property \"active\": invalid flag value \"0\"",
            ),
            (
                "enginedj?main=1&default=2 enginedj?loop=3",
                "enginedj?loop=3&active=1",
                "duplicate loop 3",
            ),
            (
                "enginedj?main=1&default=2",
                "enginedj?x=1",
                "neither a main cue, a quick cue, nor a loop",
            ),
        ] {
            assert_eq!(
                decode(&format!("{valid_tags} {invalid_tag}")),
                format!("tag \"{invalid_tag}\": {expected}")
            );
        }
    }

    #[test]
    fn format_positions() {
        for (seconds, expected) in [
            (0.0, "0:00"),
            (0.999, "0:00"),
            (-0.999, "0:00"),
            (-1.0, "-0:01"),
            (59.999, "0:59"),
            (60.0, "1:00"),
            (3599.5, "59:59"),
            (3600.0, "60:00"),
            (6000.0, "100:00"),
        ] {
            assert_eq!(
                format_position(seconds * SAMPLE_RATE, SAMPLE_RATE),
                expected,
                "{seconds}"
            );
        }
    }

    #[test]
    fn partially_set_loop() {
        let mut cues_and_loops = sample();
        let lp = &mut cues_and_loops.loops[0];
        lp.is_end_set = false;
        lp.end_sample_offset = -1.0;
        let text = cues_and_loops
            .update_gigtags_in_text("", Some(SAMPLE_RATE))
            .unwrap();
        assert!(text.contains("enginedj?loop=1&at=0:00-&start="), "{text}");
        let decoded = CuesAndLoops::from_gigtags_in_text(&text, None)
            .unwrap()
            .unwrap();
        assert_eq!(decoded, cues_and_loops);
    }

    #[test]
    fn convert_sample_offsets_to_other_sample_rate() {
        // A quick cue at 1:00 and a loop from 1:30 with an unset end.
        let text = "enginedj?main=441&at=0:00&rate=44100&default=-1 enginedj?cue=1&at=1:00&sample=2646000 enginedj?loop=1&at=1:30-&start=3969000";
        let decode = |sample_rate| {
            CuesAndLoops::from_gigtags_in_text(text, sample_rate)
                .unwrap()
                .unwrap()
        };
        let original = decode(Some(SAMPLE_RATE));
        assert_eq!(original.quick_cues[0].sample_offset, 2_646_000.0);
        assert_eq!(decode(None), original);

        let converted = decode(Some(48_000.0));
        assert_eq!(converted.main_cue.adjusted_sample_offset, 480.0);
        assert_eq!(converted.main_cue.default_sample_offset, -1.0);
        assert_eq!(converted.quick_cues[0].sample_offset, 2_880_000.0);
        assert_eq!(converted.quick_cues[1], QuickCue::EMPTY);
        assert_eq!(converted.loops[0].start_sample_offset, 4_320_000.0);
        assert_eq!(converted.loops[0].end_sample_offset, -1.0);
        assert_eq!(converted.loops[1], Loop::EMPTY);
    }

    #[test]
    fn detect_other_sample_rate_by_positions() {
        for text in [
            "enginedj?main=2646000&at=1:00&default=0",
            "enginedj?main=0&at=0:00&default=0 enginedj?cue=1&at=1:00&sample=2646000",
            "enginedj?main=0&default=0 enginedj?loop=1&at=0:00-1:00&start=0&end=2646000",
        ] {
            let decode = |sample_rate| CuesAndLoops::from_gigtags_in_text(text, sample_rate);
            assert!(decode(None).is_ok(), "{text}");
            assert!(decode(Some(SAMPLE_RATE)).is_ok(), "{text}");
            assert!(decode(Some(48_000.0)).is_err(), "{text}");
        }
    }

    #[test]
    fn ignore_positions_without_sample_rate() {
        let text = "enginedj?main=1&at=whatever&default=1 enginedj?cue=1&sample=2&at=9:99 enginedj?loop=1&at=&start=3";
        let decoded = CuesAndLoops::from_gigtags_in_text(text, None)
            .unwrap()
            .unwrap();
        let expected = CuesAndLoops::from_gigtags_in_text(
            "enginedj?main=1&default=1 enginedj?cue=1&sample=2 enginedj?loop=1&start=3",
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(decoded, expected);
    }

    #[test]
    fn roundtrip_empty() {
        let cues_and_loops = CuesAndLoops {
            quick_cues: vec![QuickCue::EMPTY; SLOT_COUNT],
            main_cue: MainCue {
                adjusted_sample_offset: -1.0,
                is_adjusted: false,
                default_sample_offset: -1.0,
            },
            loops: vec![Loop::EMPTY; SLOT_COUNT],
            active_on_load_loops: 0,
        };
        let text = cues_and_loops
            .update_gigtags_in_text("", Some(SAMPLE_RATE))
            .unwrap();
        assert_eq!(text, "enginedj?main=-1&rate=44100&default=-1");
        let decoded = CuesAndLoops::from_gigtags_in_text(&text, None)
            .unwrap()
            .unwrap();
        assert_eq!(decoded, cues_and_loops);
    }

    #[test]
    fn update_text_preserves_other_content() {
        let cues_and_loops = sample();
        let text = "Some comment #FloorFiller enginedj?cue=3&sample=1 wishlist@20220625#For%20you";
        let updated = cues_and_loops
            .update_gigtags_in_text(text, Some(SAMPLE_RATE))
            .unwrap();
        assert!(
            updated.starts_with(
                "Some comment #FloorFiller wishlist@20220625#For%20you enginedj?main="
            )
        );
        assert!(!updated.contains("cue=3"));
        let decoded = CuesAndLoops::from_gigtags_in_text(&updated, None)
            .unwrap()
            .unwrap();
        assert_eq!(decoded, cues_and_loops);
        // Idempotent.
        assert_eq!(
            cues_and_loops
                .update_gigtags_in_text(&updated, Some(SAMPLE_RATE))
                .unwrap(),
            updated
        );
    }

    #[test]
    fn tags_followed_by_text() {
        const TAGS: &str = "enginedj?main=1&default=1 enginedj?cue=1&sample=2";
        let expected = CuesAndLoops::from_gigtags_in_text(TAGS, None)
            .unwrap()
            .unwrap();
        for (text, remaining) in [
            (format!("{TAGS} great track"), "great track"),
            (format!("{TAGS}\n"), ""),
            (format!("{TAGS}\ngreat track"), "great track"),
            (format!("great {TAGS} track"), "great track"),
            (format!("great {TAGS}\ntrack"), "great \ntrack"),
            (format!("great\n{TAGS}\ntrack"), "great\ntrack"),
            (
                "enginedj?main=1&default=1 great track enginedj?cue=1&sample=2".to_owned(),
                "great track",
            ),
            // Tags at the end replace outdated tags.
            (
                format!("enginedj?main=5&default=5 enginedj?cue=3&sample=1 great track {TAGS}"),
                "great track",
            ),
            (format!("{TAGS} great #Tag"), "great #Tag"),
        ] {
            let decoded = CuesAndLoops::from_gigtags_in_text(&text, None)
                .unwrap()
                .unwrap();
            assert_eq!(decoded, expected, "{text}");
            let separator = if remaining.is_empty() { "" } else { " " };
            assert_eq!(
                expected.update_gigtags_in_text(&text, None).unwrap(),
                format!("{remaining}{separator}{TAGS}"),
                "{text}"
            );
        }
        // Truncated tag.
        let text = format!("{TAGS} enginedj?cue=2&sample=3&label=%F0%9F");
        assert!(CuesAndLoops::from_gigtags_in_text(&text, None).is_err());
    }

    #[test]
    fn no_tags() {
        assert!(
            CuesAndLoops::from_gigtags_in_text("", None)
                .unwrap()
                .is_none()
        );
        assert!(
            CuesAndLoops::from_gigtags_in_text("Some comment #FloorFiller", None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reject_invalid_tags() {
        const MAIN: &str = "enginedj?main=1&default=1";
        for invalid in [
            // Missing main cue.
            "enginedj?cue=1&sample=1",
            "enginedj?main=1",
            "enginedj?main=1&default=x",
            "enginedj?main=1&default=inf",
            "enginedj?main=1&default=1&adjusted=0",
            "enginedj?main=1&rate=0&default=1",
            "enginedj?main=1&rate=x&default=1",
            "enginedj?main=1&default=1#Label",
            "enginedj?default=1&main=1",
            "enginedj?unknown=1",
            "enginedj?main=1&default=1&unknown=1",
        ] {
            assert!(
                CuesAndLoops::from_gigtags_in_text(invalid, None).is_err(),
                "{invalid}"
            );
        }
        for invalid in [
            "enginedj?cue=0&sample=1",
            "enginedj?cue=9&sample=1",
            "enginedj?cue=x&sample=1",
            "enginedj?cue=1&sample=1&sample=2",
            "enginedj?cue=1&sample=1 enginedj?cue=1&sample=2",
            // Renamed property.
            "enginedj?cue=1&pos=1",
            "enginedj?cue=1&color=fff",
            "enginedj?cue=1&active=1",
            "enginedj?cue=1&rate=44100",
            "enginedj?loop=1&start=1&active=true",
            "enginedj?loop=1&start=1 enginedj?loop=1&end=2",
        ] {
            let text = format!("{MAIN} {invalid}");
            assert!(
                CuesAndLoops::from_gigtags_in_text(&text, None).is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn reject_lossy_encoding() {
        let mut cues_and_loops = sample();
        cues_and_loops.active_on_load_loops = 1 << SLOT_COUNT;
        assert!(cues_and_loops.to_gigtags(None).is_err());

        let mut cues_and_loops = sample();
        cues_and_loops.loops[1].is_end_set = false;
        cues_and_loops.loops[1].end_sample_offset = 1.0;
        assert!(cues_and_loops.to_gigtags(None).is_err());

        // Missing or additional empty slots.
        for slot_count in [SLOT_COUNT - 1, SLOT_COUNT + 1] {
            let mut cues_and_loops = sample();
            cues_and_loops
                .quick_cues
                .resize(slot_count, QuickCue::EMPTY);
            assert!(cues_and_loops.to_gigtags(None).is_err());
            assert!(cues_and_loops.update_gigtags_in_text("", None).is_err());

            let mut cues_and_loops = sample();
            cues_and_loops.loops.resize(slot_count, Loop::EMPTY);
            assert!(cues_and_loops.to_gigtags(None).is_err());
        }
    }
}
