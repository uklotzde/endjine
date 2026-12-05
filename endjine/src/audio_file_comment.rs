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
//! See [`FileWriteMode`] for how files are modified.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail, ensure};
use lofty::{
    config::{ParseOptions, ParsingMode, WriteOptions},
    file::{AudioFile, FileType},
    flac::FlacFile,
    id3::v2::{Frame, Id3v2Tag, Id3v2Version},
    iff::{aiff::AiffFile, wav::WavFile},
    mp4::Mp4File,
    mpeg::MpegFile,
    ogg::{OggPictureStorage as _, OpusFile, VorbisFile, tag::VorbisComments},
    prelude::{Accessor as _, TagExt},
    probe::Probe,
};

/// Reads the comment of an audio file.
///
/// Returns `Ok(None)` if the file has no comment.
pub fn read_audio_file_comment(path: &Path) -> anyhow::Result<Option<String>> {
    let tag = read_tag(path)?;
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
    /// file with the suffix [`TEMP_FILE_SUFFIX`].
    #[default]
    CopyAndReplace,

    /// Modify the original file in place.
    ///
    /// Faster, but the file might become corrupt if the operation is
    /// aborted while writing, e.g. MP4 files are rewritten completely.
    InPlace,
}

/// Suffix of temporary files, see [`FileWriteMode::CopyAndReplace`].
pub const TEMP_FILE_SUFFIX: &str = ".endjine-tmp";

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
    let mut tag = read_tag(&path)?;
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
    sync_file(temp_file.path())?;
    temp_file.replace(path)
}

/// Flushes all data of a file to the storage device.
fn sync_file(path: &Path) -> anyhow::Result<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .context("sync file")
}

/// A temporary file that is deleted when dropped.
struct TempFile {
    path: Option<PathBuf>,
}

impl TempFile {
    /// Creates a copy of the file in the same directory.
    ///
    /// Replaces a stale temporary file that might have been left
    /// behind by a previous, aborted operation.
    fn copy_from(path: &Path) -> anyhow::Result<Self> {
        let Some(file_name) = path.file_name() else {
            bail!("missing file name");
        };
        let mut temp_file_name = std::ffi::OsString::from(".");
        temp_file_name.push(file_name);
        temp_file_name.push(TEMP_FILE_SUFFIX);
        let temp_path = path.with_file_name(temp_file_name);
        match fs::remove_file(&temp_path) {
            Ok(()) => {
                log::info!(
                    "Removed stale temporary file \"{temp_path}\"",
                    temp_path = temp_path.display()
                );
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => {
                return Err(err).context("remove stale temporary file");
            }
        }
        // Create the guard before copying to remove a partial copy on failure.
        let temp_file = Self {
            path: Some(temp_path),
        };
        // Also copies the permissions.
        fs::copy(path, temp_file.path()).context("copy file")?;
        Ok(temp_file)
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("not yet replaced")
    }

    /// Atomically replaces the given file with this file.
    fn replace(mut self, path: &Path) -> anyhow::Result<()> {
        let temp_path = self.path.take().expect("not yet replaced");
        if let Err(err) = fs::rename(&temp_path, path) {
            self.path = Some(temp_path);
            return Err(err).context("replace file");
        }
        // Persist the rename.
        #[cfg(unix)]
        if let Some(dir_path) = path.parent() {
            File::open(dir_path)
                .and_then(|dir| dir.sync_all())
                .context("sync directory")?;
        }
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        if let Err(err) = fs::remove_file(&path) {
            log::warn!(
                "Failed to remove temporary file \"{path}\": {err}",
                path = path.display()
            );
        }
    }
}

/// The tag that contains the comment.
enum CommentTag {
    Id3v2(Id3v2Tag),
    Ilst(lofty::mp4::Ilst),
    VorbisComments(VorbisComments),
}

fn parse_options() -> ParseOptions {
    ParseOptions::new()
        .read_properties(false)
        .read_cover_art(true)
        // Fail instead of silently discarding unparsable content
        // that would get lost when writing the tag.
        .parsing_mode(ParsingMode::Strict)
        // Keep all frames as is.
        .implicit_conversions(false)
        // Some files contain more than the default 1024 bytes of padding
        // after the ID3v2 tag, which prevents detecting the file type.
        .max_junk_bytes(MAX_JUNK_BYTES)
}

const MAX_JUNK_BYTES: usize = 64 * 1024;

/// `ID3v2` language code for an unknown language.
const UNKNOWN_LANGUAGE: [u8; 3] = *b"XXX";

fn read_tag(path: &Path) -> anyhow::Result<CommentTag> {
    // Falls back to the file extension if guessing from the contents fails.
    let probe = Probe::open(path)
        .context("open file")?
        .options(parse_options())
        .guess_file_type()
        .context("guess file type")?;
    let Some(file_type) = probe.file_type() else {
        bail!("unknown file type");
    };
    let mut reader = probe.into_inner();
    let options = parse_options();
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
                tag.set_comment(comment);
                fix_invalid_languages(tag);
            }
            Self::Ilst(tag) => tag.set_comment(comment),
            Self::VorbisComments(tag) => tag.set_comment(comment),
        }
    }

    fn save(&self, path: &Path) -> anyhow::Result<()> {
        let write_options = WriteOptions::new()
            .parse_options(parse_options())
            // Fail instead of replacing unsupported characters.
            .lossy_text_encoding(false);
        match self {
            Self::Id3v2(tag) => {
                // Preserve the version, ID3v2.2 could not be written.
                let use_id3v23 = tag.original_version() == Id3v2Version::V3;
                save_tag(tag, path, write_options.clone().use_id3v23(use_id3v23))
            }
            Self::Ilst(tag) => save_tag(tag, path, write_options),
            Self::VorbisComments(tag) => save_tag(tag, path, write_options),
        }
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
