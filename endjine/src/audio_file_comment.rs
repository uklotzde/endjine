// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Reading and writing the comment field of audio files.
//!
//! Only a single, format-specific tag is read and written, all other
//! tags and their contents are preserved:
//!
//! | File type             | Tag                          |
//! |-----------------------|------------------------------|
//! | MP3, AIFF, WAV        | `ID3v2` (`COMM`)             |
//! | MP4/M4A               | `ilst` (`©cmt`)              |
//! | FLAC, Ogg Vorbis/Opus | Vorbis comments (`COMMENT`)  |
//!
//! If the tag contains multiple comments, only the first one without a
//! description is read and written. All others are preserved.
//!
//! An MP3, AIFF, or WAV file might only contain other tags: `ID3v1`, `APE`,
//! `RIFF INFO`, or the text chunks of AIFF. The new `ID3v2` tag then contains a
//! copy of their contents, because most applications ignore all other tags as
//! soon as a file contains an `ID3v2` tag.
//!
//! The version of an `ID3v2.3` tag is preserved, unless it contains frames that
//! are only defined by `ID3v2.4`. Such a tag is converted into `ID3v2.4`, because
//! these frames would get lost otherwise.
//!
//! See [`FileWriteMode`] for how files are modified.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use anyhow::{Context as _, bail, ensure};

use crate::temp_file::{TempFile, sync_file};
use lofty::{
    config::{ParseOptions, ParsingMode, WriteOptions},
    file::{AudioFile, FileType},
    flac::FlacFile,
    id3::v2::{Frame, Id3v2Tag, Id3v2Version},
    iff::{aiff::AiffFile, wav::WavFile},
    mp4::{Atom, AtomData, AtomIdent, Mp4File},
    mpeg::MpegFile,
    ogg::{OggPictureStorage as _, OpusFile, VorbisFile, tag::VorbisComments},
    prelude::{Accessor as _, TagExt},
    probe::Probe,
    tag::{ItemKey, ItemValue, Tag, TagItem, TagType},
};

/// Reads the comment of an audio file.
///
/// Returns `Ok(None)` if the file has no comment. All other contents like
/// embedded cover art are ignored, even if they are invalid.
pub fn read_audio_file_comment(path: &Path) -> anyhow::Result<Option<String>> {
    let tag = read_tag(path, relaxed_parse_options().read_properties(false))?;
    Ok(tag.comment())
}

/// How audio files are modified.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FileWriteMode {
    /// Modify a temporary copy and atomically replace the original file.
    ///
    /// If aborted at any time, either the original or the modified file
    /// remains intact. Requires additional disk space and I/O for copying
    /// the file. The modified file is a new file that replaces the original,
    /// e.g. extended file attributes are not preserved. Files with multiple
    /// hard links are rejected, because the links would be broken.
    ///
    /// The temporary file is created next to the original file as a hidden
    /// file with the suffix [`TEMP_FILE_SUFFIX`](crate::TEMP_FILE_SUFFIX).
    #[default]
    CopyAndReplace,

    /// Modify the original file in place.
    ///
    /// Faster, but the file might become corrupt if the operation is
    /// aborted while writing, e.g. MP4 files are rewritten completely.
    InPlace,
}

/// Updates the comment of an audio file.
///
/// The closure receives the current comment and returns the new comment.
/// The file is only written if the comment has changed. Symbolic links
/// are resolved, i.e. the target file is modified.
///
/// Returns `true` if the file has been modified.
pub fn update_audio_file_comment(
    path: &Path,
    write_mode: FileWriteMode,
    update: impl FnOnce(Option<&str>) -> anyhow::Result<String>,
) -> anyhow::Result<bool> {
    // Modify the target instead of replacing a symbolic link.
    let path = fs::canonicalize(path).context("resolve path")?;
    let mut tag = read_writable_tag(&path)?;
    let old_comment = tag.comment();
    let new_comment = update(old_comment.as_deref())?;
    if old_comment.as_deref() == Some(new_comment.as_str()) {
        return Ok(false);
    }
    tag.set_comment(new_comment);
    match write_mode {
        FileWriteMode::CopyAndReplace => save_copy_and_replace(&tag, &path)?,
        FileWriteMode::InPlace => {
            tag.save(&path)?;
            sync_file(&path)?;
        }
    }
    Ok(true)
}

/// Verifies that the tag with the comment could be modified without losing content.
///
/// Only reads the file. Writing might still fail for other reasons, e.g.
/// missing permissions.
#[cfg(feature = "batch")]
pub(crate) fn verify_audio_file_tag(path: &Path) -> anyhow::Result<()> {
    read_writable_tag(path).map(drop)
}

fn save_copy_and_replace(tag: &CommentTag, path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let nlink = fs::metadata(path).context("read metadata")?.nlink();
        ensure!(
            nlink <= 1,
            "file has {nlink} hard links that would be broken when replacing it"
        );
    }
    let temp_file = TempFile::copy_from(path)?;
    tag.save(temp_file.path())?;
    temp_file.replace(path)
}

/// The tag that contains the comment.
enum CommentTag {
    Id3v2(Id3v2Tag),
    Ilst(lofty::mp4::Ilst),
    VorbisComments(VorbisComments),
}

/// Options for reading a tag that is modified and written.
fn parse_options() -> ParseOptions {
    ParseOptions::new()
        .read_properties(false)
        .read_cover_art(true)
        // Fail instead of silently discarding unparsable content
        // that would get lost when writing the tag.
        .parsing_mode(ParsingMode::Strict)
        // Keep all frames as is.
        .implicit_conversions(false)
        .max_junk_bytes(MAX_JUNK_BYTES)
}

/// Some files contain more than the default 1024 bytes of padding
/// after the `ID3v2` tag, which prevents detecting the file type.
const MAX_JUNK_BYTES: usize = 64 * 1024;

/// Options for only reading selected tags, ignoring invalid content.
pub(crate) fn relaxed_parse_options() -> ParseOptions {
    ParseOptions::new()
        .read_cover_art(false)
        .parsing_mode(ParsingMode::Relaxed)
        .max_junk_bytes(MAX_JUNK_BYTES)
}

/// Reads the tag for modifying and writing it.
///
/// Fails if content of the tag would get lost.
fn read_writable_tag(path: &Path) -> anyhow::Result<CommentTag> {
    let tag = read_tag(path, parse_options())?;
    match &tag {
        CommentTag::Id3v2(id3v2)
            if id3v2.original_version() == Id3v2Version::V3
                && !is_writable_as_id3v23(id3v2)
                && !contains_any_frame(id3v2, CONVERTED_ID3V24_FRAMES) =>
        {
            read_tag(path, parse_options().implicit_conversions(true))
                .context("convert ID3v2.3 tag into ID3v2.4")
        }
        _ => Ok(tag),
    }
}

/// Frames that are only defined by `ID3v2.4`.
///
/// Lofty either discards them when writing an `ID3v2.3` tag or converts
/// them with a potential loss of information.
const ID3V24_FRAMES: &[&str] = &[
    "ASPI", "EQU2", "RVA2", "SEEK", "SIGN", "TDEN", "TDOR", "TDRC", "TDRL", "TDTG", "TIPL", "TMCL",
    "TMOO", "TPRO", "TSOA", "TSOP", "TSOT", "TSST",
];

/// Frames that replace those of `ID3v2.3` when converting a tag into `ID3v2.4`.
///
/// If a tag already contains any of them, it is written as is. Otherwise
/// the contents of one of the frames would get lost.
const CONVERTED_ID3V24_FRAMES: &[&str] = &["TDOR", "TDRC", "TIPL"];

fn contains_any_frame(tag: &Id3v2Tag, ids: &[&str]) -> bool {
    tag.into_iter().any(|frame| ids.contains(&frame.id_str()))
}

fn is_writable_as_id3v23(tag: &Id3v2Tag) -> bool {
    !contains_any_frame(tag, ID3V24_FRAMES)
}

/// `ID3v2` language code for an unknown language.
const UNKNOWN_LANGUAGE: [u8; 3] = *b"XXX";

fn read_tag(path: &Path, options: ParseOptions) -> anyhow::Result<CommentTag> {
    // Falls back to the file extension if guessing from the contents fails.
    let probe = Probe::open(path)
        .context("open file")?
        .options(options)
        .guess_file_type()
        .context("guess file type")?;
    let Some(file_type) = probe.file_type() else {
        bail!("unknown file type");
    };
    let mut reader = probe.into_inner();
    let tag = match file_type {
        FileType::Mpeg => CommentTag::Id3v2(read_mpeg_tag(&mut reader, options)?),
        FileType::Aiff => {
            let mut file = AiffFile::read_from(&mut reader, options)?;
            let tag = file
                .remove_id3v2()
                .unwrap_or_else(|| new_id3v2_tag(file.remove_text_chunks().map(Tag::from)));
            CommentTag::Id3v2(tag)
        }
        FileType::Wav => {
            let mut file = WavFile::read_from(&mut reader, options)?;
            let tag = file
                .remove_id3v2()
                .unwrap_or_else(|| new_id3v2_tag(file.remove_riff_info().map(Tag::from)));
            CommentTag::Id3v2(tag)
        }
        FileType::Mp4 => {
            let mut file = Mp4File::read_from(&mut reader, options)?;
            CommentTag::Ilst(file.remove_ilst().unwrap_or_default())
        }
        FileType::Flac => {
            let mut file = FlacFile::read_from(&mut reader, options)?;
            let mut tag = file.remove_vorbis_comments().unwrap_or_default();
            // The pictures of a FLAC file are stored separately from the
            // Vorbis comments and would get lost when saving only the tag.
            for (picture, info) in file.remove_pictures() {
                tag.insert_picture(picture, Some(info))
                    .context("preserve picture")?;
            }
            CommentTag::VorbisComments(tag)
        }
        FileType::Vorbis => {
            let mut file = VorbisFile::read_from(&mut reader, options)?;
            CommentTag::VorbisComments(file.remove_vorbis_comments())
        }
        FileType::Opus => {
            let mut file = OpusFile::read_from(&mut reader, options)?;
            CommentTag::VorbisComments(file.remove_vorbis_comments())
        }
        unsupported => bail!("unsupported file type {unsupported:?}"),
    };
    Ok(tag)
}

/// Reads the `ID3v2` tag of an MP3 file, or creates it from the other tags.
fn read_mpeg_tag(
    reader: &mut (impl Read + Seek),
    options: ParseOptions,
) -> anyhow::Result<Id3v2Tag> {
    // An ID3v1 tag is not modified, but strict parsing would fail if it is
    // invalid, e.g. if the year is missing.
    let len = len_without_id3v1(reader).context("find ID3v1 tag")?;
    let mut file = MpegFile::read_from(&mut reader.by_ref().take(len), options)?;
    if let Some(tag) = file.remove_id3v2() {
        return Ok(tag);
    }
    // The other tags are not modified and may contain invalid content.
    reader.rewind()?;
    let mut file = MpegFile::read_from(reader, relaxed_parse_options().read_properties(false))?;
    // Writing a new tag would replace the existing tag.
    ensure!(
        file.id3v2().is_none(),
        "unsupported ID3v2 tag after invalid data"
    );
    let ape = file.remove_ape().map(Tag::from);
    let id3v1 = file.remove_id3v1().map(Tag::from);
    Ok(new_id3v2_tag(ape.into_iter().chain(id3v1)))
}

/// Length of an `ID3v1` tag, which is located at the end of a file.
const ID3V1_LEN: u64 = 128;

const ID3V1_MARKER: [u8; 3] = *b"TAG";

/// Determines the length of a file without `ID3v1` tags.
///
/// Rewinds to the start of the file.
fn len_without_id3v1(reader: &mut (impl Read + Seek)) -> io::Result<u64> {
    let mut len = reader.seek(SeekFrom::End(0))?;
    // Some files contain multiple tags.
    while let Some(start) = len.checked_sub(ID3V1_LEN) {
        let mut marker = [0; ID3V1_MARKER.len()];
        reader.seek(SeekFrom::Start(start))?;
        reader.read_exact(&mut marker)?;
        if marker != ID3V1_MARKER {
            break;
        }
        len = start;
    }
    reader.rewind()?;
    Ok(len)
}

/// Creates an `ID3v2` tag with the contents of other tags.
///
/// The first tag that contains an item takes precedence.
fn new_id3v2_tag(tags: impl IntoIterator<Item = Tag>) -> Id3v2Tag {
    let mut new_tag = Tag::new(TagType::Id3v2);
    for tag in tags {
        let missing_items = tag
            .items()
            .filter(|item| new_tag.get(item.key()).is_none())
            .cloned()
            .collect::<Vec<_>>();
        for item in missing_items {
            new_tag.push_unchecked(item);
        }
    }
    // ID3v2 has no separate item for the year.
    if new_tag.get(ItemKey::RecordingDate).is_none()
        && let Some(year) = new_tag.get_string(ItemKey::Year).map(ToOwned::to_owned)
    {
        new_tag.push_unchecked(TagItem::new(ItemKey::RecordingDate, ItemValue::Text(year)));
    }
    new_tag.into()
}

impl CommentTag {
    fn comment(&self) -> Option<String> {
        match self {
            Self::Id3v2(tag) => tag.comment(),
            Self::Ilst(tag) => tag.comment(),
            Self::VorbisComments(tag) => tag.comment(),
        }
        .map(Into::into)
    }

    fn set_comment(&mut self, comment: String) {
        match self {
            Self::Id3v2(tag) => {
                set_id3v2_comment(tag, comment);
                fix_invalid_languages(tag);
            }
            Self::Ilst(tag) => set_ilst_comment(tag, comment),
            Self::VorbisComments(tag) => set_vorbis_comment(tag, comment),
        }
    }

    fn save(&self, path: &Path) -> anyhow::Result<()> {
        let write_options = WriteOptions::new()
            .parse_options(parse_options())
            // Fail instead of replacing unsupported characters.
            .lossy_text_encoding(false);
        match self {
            Self::Id3v2(tag) => {
                // Preserve the version if possible, ID3v2.2 could not be written.
                let use_id3v23 =
                    tag.original_version() == Id3v2Version::V3 && is_writable_as_id3v23(tag);
                save_tag(tag, path, write_options.clone().use_id3v23(use_id3v23))
            }
            Self::Ilst(tag) => save_tag(tag, path, write_options),
            Self::VorbisComments(tag) => save_tag(tag, path, write_options),
        }
    }
}

/// Replaces the first comment without a description.
///
/// In contrast to [`Id3v2Tag::set_comment()`] all other comments
/// are preserved, e.g. in different languages.
fn set_id3v2_comment(tag: &mut Id3v2Tag, comment: String) {
    if tag.comment().is_none() {
        tag.set_comment(comment);
        return;
    }
    let mut comment = Some(comment);
    tag.retain_mut(|frame| {
        if let Frame::Comment(frame) = frame
            && frame.description.is_empty()
            && let Some(comment) = comment.take()
        {
            frame.content = comment.into();
        }
        true
    });
}

const ILST_COMMENT: AtomIdent<'_> = AtomIdent::Fourcc(*b"\xa9cmt");

/// Replaces the first comment.
///
/// In contrast to [`Ilst::set_comment()`] all other comments are preserved.
///
/// [`Ilst::set_comment()`]: lofty::mp4::Ilst
fn set_ilst_comment(tag: &mut lofty::mp4::Ilst, comment: String) {
    let has_comment = tag.comment().is_some();
    let other_data = tag
        .remove(&ILST_COMMENT)
        .flat_map(Atom::into_data)
        .skip(usize::from(has_comment))
        .collect::<Vec<_>>();
    let mut atom = Atom::new(ILST_COMMENT, AtomData::UTF8(comment));
    for data in other_data {
        atom.push_data(data);
    }
    tag.replace_atom(atom);
}

const VORBIS_COMMENT: &str = "COMMENT";

/// Replaces the first comment.
///
/// In contrast to [`VorbisComments::set_comment()`] all other comments
/// are preserved.
fn set_vorbis_comment(tag: &mut VorbisComments, comment: String) {
    if tag.comment().is_none() {
        tag.set_comment(comment);
        return;
    }
    let mut comment = Some(comment);
    for (key, value) in tag.take_items() {
        let value = if key.eq_ignore_ascii_case(VORBIS_COMMENT) {
            comment.take().unwrap_or(value)
        } else {
            value
        };
        tag.push(key, value);
    }
}

/// Replaces invalid language codes, which would prevent writing the tag.
///
/// Some files contain frames with a language code that is not
/// made of 3 ASCII letters, e.g. `\0\0\0`.
fn fix_invalid_languages(tag: &mut Id3v2Tag) {
    tag.retain_mut(|frame| {
        let language = match frame {
            Frame::Comment(frame) => &mut frame.language,
            Frame::UnsynchronizedText(frame) => &mut frame.language,
            _ => return true,
        };
        if !language.iter().all(u8::is_ascii_alphabetic) {
            log::debug!("Replacing invalid language {language:?} with {UNKNOWN_LANGUAGE:?}");
            *language = UNKNOWN_LANGUAGE;
        }
        true
    });
}

fn save_tag(tag: &impl TagExt, path: &Path, write_options: WriteOptions) -> anyhow::Result<()> {
    tag.save_to_path(path, write_options).context("save tag")
}

#[cfg(test)]
pub(crate) mod tests {
    use std::borrow::Cow;

    use lofty::{TextEncoding, id3::v2::CommentFrame, mp4::Ilst};

    use super::*;

    #[test]
    fn preserve_other_id3v2_comments() {
        let frame = |language: &[u8; 3], description: &'static str, content: &'static str| {
            Frame::Comment(CommentFrame::new(
                TextEncoding::UTF8,
                *language,
                Cow::Borrowed(description),
                Cow::Borrowed(content),
            ))
        };
        let mut tag = Id3v2Tag::new();
        tag.insert(frame(b"eng", "described", "a"));
        tag.insert(frame(b"eng", "", "b"));
        tag.insert(frame(b"deu", "", "c"));
        let mut tag = CommentTag::Id3v2(tag);
        assert_eq!(tag.comment().as_deref(), Some("b"));
        tag.set_comment("new".to_owned());
        assert_eq!(tag.comment().as_deref(), Some("new"));
        let CommentTag::Id3v2(tag) = tag else {
            unreachable!();
        };
        let contents = (&tag)
            .into_iter()
            .filter_map(|frame| match frame {
                Frame::Comment(frame) => Some(frame.content.as_ref()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(contents, ["a", "new", "c"]);
    }

    #[test]
    fn preserve_other_ilst_comments() {
        let text = |text: &str| AtomData::UTF8(text.to_owned());
        let mut ilst = Ilst::new();
        ilst.replace_atom(Atom::from_collection(ILST_COMMENT, vec![text("a"), text("b")]).unwrap());
        let mut tag = CommentTag::Ilst(ilst);
        tag.set_comment("new".to_owned());
        assert_eq!(tag.comment().as_deref(), Some("new"));
        let CommentTag::Ilst(tag) = tag else {
            unreachable!();
        };
        let data = tag.get(&ILST_COMMENT).unwrap().data().collect::<Vec<_>>();
        assert_eq!(data, [&text("new"), &text("b")]);
    }

    #[test]
    fn set_missing_comment() {
        for mut tag in [
            CommentTag::Id3v2(Id3v2Tag::default()),
            CommentTag::Ilst(Ilst::default()),
            CommentTag::VorbisComments(VorbisComments::default()),
        ] {
            assert_eq!(tag.comment(), None);
            tag.set_comment("new".to_owned());
            assert_eq!(tag.comment().as_deref(), Some("new"));
        }
    }

    #[test]
    fn invalid_cover_art_only_prevents_writing() {
        let dir = crate::test_dir::TestDir::new("invalid-cover-art");
        let path = dir.join("a.flac");
        let contents = flac_file_with_invalid_cover_art(&["COMMENT=text"]);
        fs::write(&path, &contents).unwrap();
        assert_eq!(
            read_audio_file_comment(&path).unwrap().as_deref(),
            Some("text")
        );
        for write_mode in [FileWriteMode::CopyAndReplace, FileWriteMode::InPlace] {
            assert!(
                update_audio_file_comment(&path, write_mode, |_| Ok("new".to_owned())).is_err()
            );
            assert_eq!(fs::read(&path).unwrap(), contents);
        }
    }

    /// An MP3 file with an `ID3v2.3` tag that contains the given text frames.
    pub(crate) fn mp3_file(frames: &[(&str, &str)]) -> Vec<u8> {
        // MPEG 1 Layer III, 128 kbit/s, 44.1 kHz.
        const AUDIO_FRAME_HEADER: [u8; 4] = [0xff, 0xfb, 0x90, 0];
        const AUDIO_FRAME_LEN: usize = 417;
        let mut tag = Vec::new();
        for (id, text) in frames {
            tag.extend(id.as_bytes());
            tag.extend(u32::try_from(1 + text.len()).unwrap().to_be_bytes());
            // No flags, Latin-1.
            tag.extend([0; 3]);
            tag.extend(text.as_bytes());
        }
        let mut file = Vec::new();
        if !tag.is_empty() {
            file.extend(b"ID3\x03\0\0");
            // Only 7 bits of each byte are used.
            file.extend(
                [21, 14, 7, 0].map(|shift| u8::try_from((tag.len() >> shift) & 0x7f).unwrap()),
            );
            file.extend(tag);
        }
        for _ in 0..4 {
            file.extend(AUDIO_FRAME_HEADER);
            file.extend([0; AUDIO_FRAME_LEN - AUDIO_FRAME_HEADER.len()]);
        }
        file
    }

    /// An `ID3v1.1` tag for appending it to an MP3 file.
    fn id3v1_tag(
        title: &str,
        artist: &str,
        year: [u8; 4],
        comment: &str,
        track_number: u8,
    ) -> Vec<u8> {
        let padded = |text: &str, len: usize| {
            let mut bytes = text.as_bytes().to_vec();
            bytes.resize(len, 0);
            bytes
        };
        let album = padded("", 30);
        // The last byte is the genre "Techno".
        [
            b"TAG".to_vec(),
            padded(title, 30),
            padded(artist, 30),
            album,
            year.to_vec(),
            padded(comment, 29),
            vec![track_number, 18],
        ]
        .concat()
    }

    /// An `APEv2` tag for appending it to an MP3 file.
    fn ape_tag(items: &[(&str, &str)]) -> Vec<u8> {
        const FOOTER_LEN: usize = 32;
        let len = |len: usize| u32::try_from(len).unwrap().to_le_bytes();
        let mut tag = Vec::new();
        for (key, value) in items {
            tag.extend(len(value.len()));
            tag.extend([0; 4]);
            tag.extend(key.as_bytes());
            tag.push(0);
            tag.extend(value.as_bytes());
        }
        let size = tag.len() + FOOTER_LEN;
        tag.extend(b"APETAGEX");
        tag.extend(len(2000));
        tag.extend(len(size));
        tag.extend(len(items.len()));
        tag.extend([0; 12]);
        tag
    }

    fn iff_chunk(id: [u8; 4], contents: &[u8], encode_len: fn(u32) -> [u8; 4]) -> Vec<u8> {
        let mut chunk = id.to_vec();
        chunk.extend(encode_len(contents.len().try_into().unwrap()));
        chunk.extend(contents);
        if !contents.len().is_multiple_of(2) {
            chunk.push(0);
        }
        chunk
    }

    /// Updates the comment and returns the version and the sorted frames of the tag.
    fn update_mp3_file(
        test_name: &str,
        frames: &[(&str, &str)],
    ) -> (Id3v2Version, Vec<(String, String)>) {
        update_id3v2_file(test_name, "a.mp3", &mp3_file(frames), None)
    }

    /// Updates the comment and returns the version and the sorted frames of the tag.
    fn update_id3v2_file(
        test_name: &str,
        file_name: &str,
        contents: &[u8],
        old_comment: Option<&str>,
    ) -> (Id3v2Version, Vec<(String, String)>) {
        let dir = crate::test_dir::TestDir::new(test_name);
        let path = dir.join(file_name);
        fs::write(&path, contents).unwrap();
        verify_audio_file_tag(&path).unwrap();
        assert_eq!(
            read_audio_file_comment(&path).unwrap().as_deref(),
            old_comment
        );
        update_audio_file_comment(&path, FileWriteMode::CopyAndReplace, |comment| {
            assert_eq!(comment, old_comment);
            Ok("new".to_owned())
        })
        .unwrap();
        assert_eq!(
            read_audio_file_comment(&path).unwrap().as_deref(),
            Some("new")
        );
        let CommentTag::Id3v2(tag) = read_tag(&path, parse_options()).unwrap() else {
            unreachable!();
        };
        let mut frames = (&tag)
            .into_iter()
            .map(|frame| {
                let value = match frame {
                    Frame::Text(frame) => frame.value.to_string(),
                    Frame::Timestamp(frame) => frame.timestamp.to_string(),
                    Frame::Comment(frame) => frame.content.to_string(),
                    _ => unreachable!("{frame:?}"),
                };
                (frame.id_str().to_owned(), value)
            })
            .collect::<Vec<_>>();
        frames.sort();
        (tag.original_version(), frames)
    }

    fn owned_frames(frames: &[(&str, &str)]) -> Vec<(String, String)> {
        frames
            .iter()
            .map(|(id, value)| ((*id).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn preserve_id3v23_frames() {
        let frames = [("TDAT", "0305"), ("TIT2", "t"), ("TYER", "2011")];
        assert_eq!(
            update_mp3_file("id3v23", &frames),
            (
                Id3v2Version::V3,
                owned_frames(&[
                    ("COMM", "new"),
                    ("TDAT", "0305"),
                    ("TIT2", "t"),
                    ("TYER", "2011"),
                ])
            )
        );
    }

    #[test]
    fn preserve_id3v24_frames_in_id3v23_tag() {
        // The frames of ID3v2.3 are converted.
        assert_eq!(
            update_mp3_file(
                "id3v24-frames",
                &[
                    ("TDAT", "0305"),
                    ("TDRL", "2012-06"),
                    ("TIT2", "t"),
                    ("TMOO", "m"),
                    ("TORY", "1999"),
                    ("TSOA", "a"),
                    ("TSOP", "p"),
                    ("TSOT", "s"),
                    ("TYER", "2011"),
                ]
            ),
            (
                Id3v2Version::V4,
                owned_frames(&[
                    ("COMM", "new"),
                    ("TDOR", "1999"),
                    ("TDRC", "2011-05-03"),
                    ("TDRL", "2012-06"),
                    ("TIT2", "t"),
                    ("TMOO", "m"),
                    ("TSOA", "a"),
                    ("TSOP", "p"),
                    ("TSOT", "s"),
                ])
            )
        );
        // Converting the year would replace the date.
        assert_eq!(
            update_mp3_file("id3v24-frames", &[("TDRC", "2011-05"), ("TYER", "2012")]),
            (
                Id3v2Version::V4,
                owned_frames(&[("COMM", "new"), ("TDRC", "2011-05"), ("TYER", "2012")])
            )
        );
    }

    #[test]
    fn preserve_contents_of_other_tags() {
        let update = |file_name: &str, contents: &[u8], old_comment| {
            let (version, frames) =
                update_id3v2_file("other-tags", file_name, contents, old_comment);
            assert_eq!(version, Id3v2Version::V4);
            frames
        };

        let id3v1 = id3v1_tag("title", "artist", *b"2011", "old", 7);
        let mut mp3 = mp3_file(&[]);
        let audio_len = mp3.len();
        mp3.extend(&id3v1);
        assert_eq!(
            update("a.mp3", &mp3, Some("old")),
            owned_frames(&[
                ("COMM", "new"),
                ("TCON", "Techno"),
                ("TDRC", "2011"),
                ("TIT2", "title"),
                ("TPE1", "artist"),
                ("TRCK", "7"),
            ])
        );

        // The contents of an APE tag are usually more complete.
        mp3.truncate(audio_len);
        mp3.extend(ape_tag(&[("Title", "long title"), ("Year", "2012-06")]));
        mp3.extend(&id3v1);
        assert_eq!(
            update("a.mp3", &mp3, Some("old")),
            owned_frames(&[
                ("COMM", "new"),
                ("TCON", "Techno"),
                ("TDRC", "2012-06"),
                ("TIT2", "long title"),
                ("TPE1", "artist"),
                ("TRCK", "7"),
            ])
        );

        let chunk = |id: &[u8; 4], contents: &[u8]| iff_chunk(*id, contents, u32::to_le_bytes);
        let info = [
            b"INFO".to_vec(),
            chunk(b"INAM", b"title\0"),
            chunk(b"IART", b"artist\0"),
            chunk(b"ICMT", b"old\0"),
        ]
        .concat();
        let wave = [
            b"WAVE".to_vec(),
            // 16 bit PCM, mono, 44.1 kHz.
            chunk(
                b"fmt ",
                &[1, 0, 1, 0, 0x44, 0xac, 0, 0, 0x88, 0x58, 1, 0, 2, 0, 16, 0],
            ),
            chunk(b"data", &[0; 4]),
            chunk(b"LIST", &info),
        ]
        .concat();
        assert_eq!(
            update("a.wav", &chunk(b"RIFF", &wave), Some("old")),
            owned_frames(&[("COMM", "new"), ("TIT2", "title"), ("TPE1", "artist")])
        );

        let chunk = |id: &[u8; 4], contents: &[u8]| iff_chunk(*id, contents, u32::to_be_bytes);
        let aiff = [
            b"AIFF".to_vec(),
            chunk(b"NAME", b"title"),
            chunk(b"AUTH", b"artist"),
            chunk(b"ANNO", b"old"),
        ]
        .concat();
        assert_eq!(
            update("a.aiff", &chunk(b"FORM", &aiff), Some("old")),
            owned_frames(&[("COMM", "new"), ("TIT2", "title"), ("TPE1", "artist")])
        );
    }

    #[test]
    fn ignore_invalid_id3v1_tag() {
        // Strict parsing only accepts a year of 4 digits.
        let id3v1 = id3v1_tag("short", "artist", [0; 4], "", 0);
        for id3v1_count in [1, 2] {
            let id3v1 = id3v1.repeat(id3v1_count);
            for (frames, title) in [(&[("TIT2", "title")][..], "title"), (&[], "short")] {
                let dir = crate::test_dir::TestDir::new("id3v1");
                let path = dir.join("a.mp3");
                let contents = [mp3_file(frames), id3v1.clone()].concat();
                fs::write(&path, contents).unwrap();
                for (old_comment, new_comment) in [(None, "a"), (Some("a"), "b")] {
                    verify_audio_file_tag(&path).unwrap();
                    assert_eq!(
                        read_audio_file_comment(&path).unwrap().as_deref(),
                        old_comment
                    );
                    update_audio_file_comment(&path, FileWriteMode::CopyAndReplace, |_| {
                        Ok(new_comment.to_owned())
                    })
                    .unwrap();
                }
                let CommentTag::Id3v2(tag) = read_tag(&path, parse_options()).unwrap() else {
                    unreachable!();
                };
                assert_eq!(tag.title().as_deref(), Some(title));
                assert_eq!(tag.comment().as_deref(), Some("b"));
                // The audio data and the ID3v1 tag are preserved.
                let unmodified = [mp3_file(&[]), id3v1.clone()].concat();
                assert!(fs::read(&path).unwrap().ends_with(&unmodified));
            }
        }
    }

    #[test]
    fn preserve_id3v2_tag_after_invalid_data() {
        let dir = crate::test_dir::TestDir::new("junk");
        let path = dir.join("a.mp3");
        let contents = [b"junk".to_vec(), mp3_file(&[("TIT2", "title")])].concat();
        fs::write(&path, &contents).unwrap();
        assert!(verify_audio_file_tag(&path).is_err());
        assert!(
            update_audio_file_comment(&path, FileWriteMode::InPlace, |_| Ok("new".to_owned()))
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), contents);
    }

    /// A FLAC file whose comment can only be read, but not be written.
    pub(crate) fn flac_file_with_invalid_cover_art(comments: &[&str]) -> Vec<u8> {
        // Behind the marker and the stream info block.
        const PICTURE_POSITION: usize = 4 + 4 + 34;
        // A picture block of 4 bytes that ends after the picture type.
        const INVALID_PICTURE: [u8; 8] = [6, 0, 0, 4, 0, 0, 0, 3];
        let mut contents = flac_file(comments);
        contents.splice(PICTURE_POSITION..PICTURE_POSITION, INVALID_PICTURE);
        contents
    }

    /// A FLAC file without audio data.
    pub(crate) fn flac_file(comments: &[&str]) -> Vec<u8> {
        let mut vorbis_comments = Vec::new();
        let push_len = |bytes: &mut Vec<u8>, len: usize| {
            bytes.extend(u32::try_from(len).unwrap().to_le_bytes());
        };
        push_len(&mut vorbis_comments, 0);
        push_len(&mut vorbis_comments, comments.len());
        for comment in comments {
            push_len(&mut vorbis_comments, comment.len());
            vorbis_comments.extend(comment.as_bytes());
        }
        let mut stream_info = [0; 34];
        // Block sizes, sample rate (44.1 kHz), channels (2), and bits per sample (16).
        stream_info[..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
        stream_info[10..14].copy_from_slice(&[0x0a, 0xc4, 0x42, 0xf0]);
        let mut file = b"fLaC".to_vec();
        for (block_type, block) in [(0, stream_info.as_slice()), (0x84, &vorbis_comments)] {
            file.push(block_type);
            file.extend(&u32::try_from(block.len()).unwrap().to_be_bytes()[1..]);
            file.extend(block);
        }
        file
    }

    #[test]
    fn preserve_other_vorbis_comments_in_file() {
        let dir = crate::test_dir::TestDir::new("comment");
        let path = dir.join("file.flac");
        for write_mode in [FileWriteMode::CopyAndReplace, FileWriteMode::InPlace] {
            fs::write(&path, flac_file(&["TITLE=t", "Comment=a", "COMMENT=b"])).unwrap();
            let updated = update_audio_file_comment(&path, write_mode, |comment| {
                assert_eq!(comment, Some("a"));
                Ok("new".to_owned())
            })
            .unwrap();
            assert!(updated);
            let CommentTag::VorbisComments(tag) = read_tag(&path, parse_options()).unwrap() else {
                unreachable!();
            };
            assert_eq!(
                tag.items().collect::<Vec<_>>(),
                [("TITLE", "t"), ("Comment", "new"), ("COMMENT", "b")]
            );
        }
    }
}
