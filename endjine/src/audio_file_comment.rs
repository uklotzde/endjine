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
//! The version of an `ID3v2.3` tag is preserved, unless it contains frames that
//! are only defined by `ID3v2.4`. Such a tag is converted into `ID3v2.4`, because
//! these frames would get lost otherwise.
//!
//! See [`FileWriteMode`] for how files are modified.

use std::{fs, path::Path};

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
};

/// Reads the comment of an audio file.
///
/// Returns `Ok(None)` if the file has no comment. Embedded cover art is
/// ignored, even if it is invalid.
pub fn read_audio_file_comment(path: &Path) -> anyhow::Result<Option<String>> {
    // Cover art might be large and is only needed for writing the tag.
    let tag = read_tag(path, parse_options().read_cover_art(false))?;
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
        FileType::Mpeg => {
            let mut file = MpegFile::read_from(&mut reader, options)?;
            CommentTag::Id3v2(file.remove_id3v2().unwrap_or_default())
        }
        FileType::Aiff => {
            let mut file = AiffFile::read_from(&mut reader, options)?;
            CommentTag::Id3v2(file.remove_id3v2().unwrap_or_default())
        }
        FileType::Wav => {
            let mut file = WavFile::read_from(&mut reader, options)?;
            CommentTag::Id3v2(file.remove_id3v2().unwrap_or_default())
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

    /// Updates the comment and returns the version and the sorted frames of the tag.
    fn update_mp3_file(
        test_name: &str,
        frames: &[(&str, &str)],
    ) -> (Id3v2Version, Vec<(String, String)>) {
        let dir = crate::test_dir::TestDir::new(test_name);
        let path = dir.join("a.mp3");
        fs::write(&path, mp3_file(frames)).unwrap();
        verify_audio_file_tag(&path).unwrap();
        update_audio_file_comment(&path, FileWriteMode::CopyAndReplace, |comment| {
            assert_eq!(comment, None);
            Ok("new".to_owned())
        })
        .unwrap();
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
