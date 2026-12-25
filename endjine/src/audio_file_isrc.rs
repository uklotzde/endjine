// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Reading the ISRC of audio files.

use std::path::Path;

use anyhow::Context as _;
use lofty::{
    file::{AudioFile as _, FileType, TaggedFile, TaggedFileExt as _},
    flac::FlacFile,
    id3::v2::{Frame, Id3v2Tag},
    mp4::{AtomData, AtomIdent, Ilst, Mp4File},
    mpeg::MpegFile,
    ogg::tag::VorbisComments,
    probe::Probe,
    tag::ItemKey,
};

use crate::audio_file_comment::relaxed_parse_options;

/// Separator between multiple ISRCs in the returned value.
const ISRC_SEPARATOR: &str = ";";

/// Reads the ISRC from the tags of an audio file.
///
/// The primary tag is preferred, then all other tags are searched.
/// Multiple values of the same tag are joined by semicolons. Non-standard
/// tags are read as a fallback: user-defined `ID3v2` `TXXX:ISRC` frames,
/// Vorbis comments of FLAC files with a lowercase key, and iTunes "xid "
/// atoms, which contain the ISRC with a prefix like
/// "Provider:isrc:USRC17607839". The value is returned as is.
///
/// Returns `Ok(None)` if the file has no ISRC.
pub fn read_audio_file_isrc(path: &Path) -> anyhow::Result<Option<String>> {
    let options = relaxed_parse_options().read_properties(false);
    let probe = Probe::open(path)
        .context("open file")?
        .options(options)
        .guess_file_type()
        .context("guess file type")?;
    // The non-standard tags are lost when converting to a `TaggedFile`.
    let (tagged_file, fallback) = match probe.file_type() {
        Some(FileType::Mpeg) => {
            let file =
                MpegFile::read_from(&mut probe.into_inner(), options).context("read tags")?;
            let fallback = file.id3v2().and_then(id3v2_user_isrc);
            (TaggedFile::from(file), fallback)
        }
        Some(FileType::Flac) => {
            let file =
                FlacFile::read_from(&mut probe.into_inner(), options).context("read tags")?;
            let fallback = file
                .vorbis_comments()
                .and_then(vorbis_comments_isrc)
                .or_else(|| file.id3v2().and_then(id3v2_user_isrc));
            (TaggedFile::from(file), fallback)
        }
        Some(FileType::Mp4) => {
            let file = Mp4File::read_from(&mut probe.into_inner(), options).context("read tags")?;
            let fallback = file.ilst().and_then(ilst_xid);
            (TaggedFile::from(file), fallback)
        }
        _ => (probe.read().context("read tags")?, None),
    };
    Ok(tagged_file_isrc(&tagged_file).or(fallback))
}

fn tagged_file_isrc(tagged_file: &TaggedFile) -> Option<String> {
    tagged_file
        .primary_tag()
        .into_iter()
        .chain(tagged_file.tags())
        .find_map(|tag| join_values(tag.get_strings(ItemKey::Isrc)))
}

/// Values of user-defined text frames with the description "ISRC".
fn id3v2_user_isrc(tag: &Id3v2Tag) -> Option<String> {
    join_values(tag.into_iter().filter_map(|frame| match frame {
        Frame::UserText(frame) if frame.description.eq_ignore_ascii_case("ISRC") => {
            Some(frame.content.as_ref())
        }
        _ => None,
    }))
}

/// Values of "ISRC" comments.
///
/// Unlike the conversion into a generic tag, the key is matched
/// case-insensitively, as required by the specification.
fn vorbis_comments_isrc(tag: &VorbisComments) -> Option<String> {
    join_values(tag.get_all("ISRC"))
}

/// Values of iTunes "xid " atoms.
fn ilst_xid(ilst: &Ilst) -> Option<String> {
    let atom = ilst.get(&AtomIdent::Fourcc(*b"xid "))?;
    join_values(atom.data().filter_map(|data| match data {
        AtomData::UTF8(text) | AtomData::UTF16(text) => Some(text.as_str()),
        _ => None,
    }))
}

/// Joins the non-empty values, if any.
fn join_values<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let values = values
        .into_iter()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join(ISRC_SEPARATOR))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{audio_file_comment::tests::flac_file, test_dir::TestDir};

    use super::*;

    fn read_flac_isrc(comments: &[&str]) -> Option<String> {
        let dir = TestDir::new("isrc");
        let path = dir.join("file.flac");
        fs::write(&path, flac_file(comments)).unwrap();
        read_audio_file_isrc(&path).unwrap()
    }

    #[test]
    fn flac_vorbis_comments() {
        assert_eq!(
            read_flac_isrc(&["TITLE=Song", "ISRC=USRC17607839"]).as_deref(),
            Some("USRC17607839")
        );
        assert_eq!(
            read_flac_isrc(&["title=Song", "isrc=USRC17607839"]).as_deref(),
            Some("USRC17607839")
        );
        assert_eq!(
            read_flac_isrc(&["ISRC=USRC17607839", "ISRC=DEC229200600"]).as_deref(),
            Some("USRC17607839;DEC229200600")
        );
        assert_eq!(read_flac_isrc(&["TITLE=Song"]), None);
    }
}
