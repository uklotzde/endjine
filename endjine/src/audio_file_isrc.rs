// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Reading the ISRC of audio files.

use std::path::Path;

use anyhow::Context as _;
use lofty::{
    config::{ParseOptions, ParsingMode},
    file::TaggedFileExt as _,
    probe::Probe,
    tag::ItemKey,
};

/// Some files contain more than the default 1024 bytes of padding
/// after the `ID3v2` tag, which prevents detecting the file type.
const MAX_JUNK_BYTES: usize = 64 * 1024;

/// Reads the ISRC from the tags of an audio file.
///
/// The primary tag is preferred, then all other tags are searched.
/// Returns `Ok(None)` if the file has no ISRC.
pub fn read_audio_file_isrc(path: &Path) -> anyhow::Result<Option<String>> {
    let options = ParseOptions::new()
        .read_properties(false)
        .read_cover_art(false)
        .parsing_mode(ParsingMode::Relaxed)
        .max_junk_bytes(MAX_JUNK_BYTES);
    let tagged_file = Probe::open(path)
        .context("open file")?
        .options(options)
        .guess_file_type()
        .context("guess file type")?
        .read()
        .context("read tags")?;
    let isrc = tagged_file
        .primary_tag()
        .into_iter()
        .chain(tagged_file.tags())
        .find_map(|tag| tag.get_string(ItemKey::Isrc))
        .map(str::trim)
        .filter(|isrc| !isrc.is_empty())
        .map(ToOwned::to_owned);
    Ok(isrc)
}
