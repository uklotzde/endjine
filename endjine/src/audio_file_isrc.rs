// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Reading the ISRC of audio files.

use std::path::Path;

use anyhow::Context as _;
use lofty::{
    config::{ParseOptions, ParsingMode},
    file::{AudioFile as _, FileType, TaggedFile, TaggedFileExt as _},
    flac::FlacFile,
    id3::v2::{Frame, Id3v2Tag},
    mp4::{AtomData, AtomIdent, Ilst, Mp4File},
    mpeg::MpegFile,
    ogg::tag::VorbisComments,
    probe::Probe,
    tag::ItemKey,
};

use crate::audio_file_comment::MAX_JUNK_BYTES;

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
    let options = ParseOptions::new()
        .read_properties(false)
        .read_cover_art(false)
        .parsing_mode(ParsingMode::Relaxed)
        .max_junk_bytes(MAX_JUNK_BYTES);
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
    use std::{fs, path::PathBuf};

    use super::*;

    /// Writes a FLAC file without audio frames, but with Vorbis comments.
    fn write_flac(name: &str, comments: &[&str]) -> PathBuf {
        fn block_header(block_type: u8, is_last: bool, len: usize) -> [u8; 4] {
            let len = u32::try_from(len).unwrap().to_be_bytes();
            [
                block_type | if is_last { 0x80 } else { 0 },
                len[1],
                len[2],
                len[3],
            ]
        }
        let mut bytes = b"fLaC".to_vec();
        // STREAMINFO: block sizes 4096, 44.1 kHz, 2 channels, 16 bits, 0 samples.
        let mut stream_info = vec![0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0];
        stream_info.extend([0x0A, 0xC4, 0x42, 0xF0, 0, 0, 0, 0]);
        stream_info.extend([0; 16]);
        bytes.extend(block_header(0, false, stream_info.len()));
        bytes.extend(stream_info);
        let mut vorbis_comment = Vec::new();
        let vendor = b"endjine";
        vorbis_comment.extend(u32::try_from(vendor.len()).unwrap().to_le_bytes());
        vorbis_comment.extend(vendor);
        vorbis_comment.extend(u32::try_from(comments.len()).unwrap().to_le_bytes());
        for comment in comments {
            vorbis_comment.extend(u32::try_from(comment.len()).unwrap().to_le_bytes());
            vorbis_comment.extend(comment.as_bytes());
        }
        bytes.extend(block_header(4, true, vorbis_comment.len()));
        bytes.extend(vorbis_comment);
        let path = std::env::temp_dir().join(format!(
            "endjine-isrc-{pid}-{name}.flac",
            pid = std::process::id()
        ));
        fs::write(&path, bytes).unwrap();
        path
    }

    fn read_flac_isrc(name: &str, comments: &[&str]) -> Option<String> {
        let path = write_flac(name, comments);
        let isrc = read_audio_file_isrc(&path);
        fs::remove_file(&path).unwrap();
        isrc.unwrap()
    }

    #[test]
    fn flac_vorbis_comments() {
        assert_eq!(
            read_flac_isrc("upper", &["TITLE=Song", "ISRC=USRC17607839"]).as_deref(),
            Some("USRC17607839")
        );
        assert_eq!(
            read_flac_isrc("lower", &["title=Song", "isrc=USRC17607839"]).as_deref(),
            Some("USRC17607839")
        );
        assert_eq!(
            read_flac_isrc("multiple", &["ISRC=USRC17607839", "ISRC=DEC229200600"]).as_deref(),
            Some("USRC17607839;DEC229200600")
        );
        assert_eq!(read_flac_isrc("none", &["TITLE=Song"]), None);
    }
}
