// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Minimal parser for M3U playlists.
//!
//! Only reads the location of each entry. Comments and all directives
//! of the extended format, e.g. `#EXTINF`, are ignored.

use std::{
    io::{self, BufRead, Read as _},
    path::PathBuf,
};

use anyhow::Context as _;
use url::Url;

/// The location of a playlist entry.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// An absolute or relative file path.
    Path(PathBuf),
    /// A URL with a host or an absolute file URL.
    Url(Url),
}

/// Reads all entries.
///
/// A leading UTF-8 byte order mark is ignored.
pub(crate) fn read_entries(
    reader: impl BufRead,
) -> io::Result<impl Iterator<Item = anyhow::Result<Entry>>> {
    let lines = skip_utf8_bom(reader)?.lines();
    Ok(lines.filter_map(|line| match line {
        Ok(line) => parse_line(&line).transpose(),
        Err(err) => Some(Err(err.into())),
    }))
}

/// Skips a leading UTF-8 byte order mark, if any.
///
/// Written by some Windows applications. It would become part of the first line.
fn skip_utf8_bom(mut reader: impl BufRead) -> io::Result<impl BufRead> {
    const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";
    let mut head = Vec::with_capacity(UTF8_BOM.len());
    reader
        .by_ref()
        .take(UTF8_BOM.len() as u64)
        .read_to_end(&mut head)?;
    if head == UTF8_BOM {
        head.clear();
    }
    Ok(io::Cursor::new(head).chain(reader))
}

/// Parses a single line.
///
/// Returns `None` for empty lines, comments, and directives.
fn parse_line(line: &str) -> anyhow::Result<Option<Entry>> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let entry = if is_file_url(line) {
        let url = Url::parse(line).with_context(|| format!("invalid URL \"{line}\""))?;
        Entry::Url(url)
    } else {
        // Windows paths like `C:\file` are parsed as a URL without a host.
        Url::parse(line)
            .ok()
            .filter(|url| url.host_str().is_some())
            .map_or_else(|| Entry::Path(line.into()), Entry::Url)
    };
    Ok(Some(entry))
}

/// Checks for an absolute file URL, e.g. `file:///path` or `file:/path`.
fn is_file_url(line: &str) -> bool {
    const PREFIX: &str = "file:/";
    line.get(..PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(m3u: &[u8]) -> anyhow::Result<Vec<Entry>> {
        read_entries(m3u)?.collect()
    }

    fn path(path: &str) -> Entry {
        Entry::Path(path.into())
    }

    fn url(url: &str) -> Entry {
        Entry::Url(Url::parse(url).unwrap())
    }

    #[test]
    fn skip_comments_directives_and_empty_lines() {
        let m3u = "#EXTM3U\r\n\r\n#EXTINF:123,Artist - Title\r\n  a b.mp3 \r\n \t\n  # Comment\nDJ/#1.mp3";
        assert_eq!(
            read_all(m3u.as_bytes()).unwrap(),
            [path("a b.mp3"), path("DJ/#1.mp3")]
        );
    }

    #[test]
    fn distinguish_paths_from_urls() {
        for line in [
            "/DJ/100%.mp3",
            "../a.mp3",
            r"C:\DJ\a.mp3",
            "C:/DJ/a.mp3",
            r"\\server\share\a.mp3",
            "Artist: Title.mp3",
            "file:a.mp3",
            "é.mp3",
        ] {
            assert_eq!(parse_line(line).unwrap(), Some(path(line)), "{line}");
        }
        for line in [
            "file:///DJ/a%20b.mp3",
            "FILE:/DJ/a.mp3",
            "file://localhost/DJ/a.mp3",
            "https://example.com/a.mp3",
        ] {
            assert_eq!(parse_line(line).unwrap(), Some(url(line)), "{line}");
        }
    }

    #[test]
    fn reject_invalid_input() {
        assert!(read_all(b"file://[/a.mp3").is_err());
        // Not encoded as UTF-8.
        assert!(read_all(b"\xe9.mp3\n").is_err());
    }
}
