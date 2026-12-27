// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Low-level helpers for decoding and encoding binary performance data.

use std::io::{Read as _, Write as _};

use anyhow::{Context as _, bail, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};

/// Maximum capacity that is reserved in advance for decompressing a blob.
///
/// The size prefix might be corrupt and must not be trusted.
const MAX_INITIAL_CAPACITY: usize = 64 * 1024;

/// Decompresses a blob that has been compressed by `qCompress()` (Qt).
///
/// The zlib stream is prefixed with its uncompressed size as
/// a 32-bit big-endian integer.
pub(super) fn q_uncompress(blob: &[u8]) -> anyhow::Result<Vec<u8>> {
    let Some((size_prefix, compressed)) = blob.split_first_chunk::<4>() else {
        bail!("missing size prefix");
    };
    let size = u32::from_be_bytes(*size_prefix) as usize;
    let mut uncompressed = Vec::with_capacity(size.min(MAX_INITIAL_CAPACITY));
    // A single excess byte is sufficient for detecting a mismatch.
    ZlibDecoder::new(compressed)
        .take(size as u64 + 1)
        .read_to_end(&mut uncompressed)
        .context("decompress")?;
    ensure!(
        uncompressed.len() == size,
        "mismatching uncompressed size: expected {size} bytes, got {actual}{or_more} bytes",
        actual = uncompressed.len(),
        or_more = if uncompressed.len() > size {
            " or more"
        } else {
            ""
        }
    );
    Ok(uncompressed)
}

/// Compresses a blob like `qCompress()` (Qt).
///
/// See also: [`q_uncompress()`]
pub(super) fn q_compress(uncompressed: &[u8]) -> anyhow::Result<Vec<u8>> {
    let size = u32::try_from(uncompressed.len()).context("too large")?;
    let mut encoder = ZlibEncoder::new(size.to_be_bytes().to_vec(), Compression::default());
    encoder.write_all(uncompressed).context("compress")?;
    encoder.finish().context("compress")
}

/// Sequential reader for binary data.
#[derive(Debug)]
pub(super) struct Reader<'a> {
    remaining: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(super) const fn new(bytes: &'a [u8]) -> Self {
        Self { remaining: bytes }
    }

    pub(super) fn read_array<const N: usize>(&mut self) -> anyhow::Result<[u8; N]> {
        let Some((head, tail)) = self.remaining.split_first_chunk::<N>() else {
            bail!("unexpected end of data");
        };
        self.remaining = tail;
        Ok(*head)
    }

    pub(super) fn read_bytes(&mut self, len: usize) -> anyhow::Result<&'a [u8]> {
        let Some((head, tail)) = self.remaining.split_at_checked(len) else {
            bail!("unexpected end of data");
        };
        self.remaining = tail;
        Ok(head)
    }

    pub(super) fn read_u8(&mut self) -> anyhow::Result<u8> {
        self.read_array::<1>().map(|[byte]| byte)
    }

    pub(super) fn read_bool(&mut self) -> anyhow::Result<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            invalid => bail!("invalid boolean value {invalid}"),
        }
    }

    pub(super) fn read_i64_be(&mut self) -> anyhow::Result<i64> {
        self.read_array().map(i64::from_be_bytes)
    }

    pub(super) fn read_i64_le(&mut self) -> anyhow::Result<i64> {
        self.read_array().map(i64::from_le_bytes)
    }

    pub(super) fn read_f64_be(&mut self) -> anyhow::Result<f64> {
        self.read_array().map(f64::from_be_bytes)
    }

    pub(super) fn read_f64_le(&mut self) -> anyhow::Result<f64> {
        self.read_array().map(f64::from_le_bytes)
    }

    /// Reads a UTF-8 string, prefixed by its length in bytes as a single byte.
    pub(super) fn read_label(&mut self) -> anyhow::Result<String> {
        let len = self.read_u8()?;
        let bytes = self.read_bytes(len.into())?;
        String::from_utf8(bytes.to_vec()).context("invalid label")
    }

    /// Reads the number of entries that follow.
    pub(super) fn read_count_be(&mut self) -> anyhow::Result<usize> {
        self.read_i64_be().and_then(decode_count)
    }

    /// Reads the number of entries that follow.
    pub(super) fn read_count_le(&mut self) -> anyhow::Result<usize> {
        self.read_i64_le().and_then(decode_count)
    }

    /// Ensures that all data has been consumed.
    pub(super) fn finish(self) -> anyhow::Result<()> {
        let Self { remaining } = self;
        ensure!(
            remaining.is_empty(),
            "{len} unexpected trailing byte(s)",
            len = remaining.len()
        );
        Ok(())
    }
}

/// Upper bound for the number of entries, i.e. quick cues or loops.
///
/// Only for detecting corrupt data.
const MAX_ENTRY_COUNT: usize = 255;

/// Writes a UTF-8 string, prefixed by its length in bytes as a single byte.
pub(super) fn write_label(bytes: &mut Vec<u8>, label: &str) -> anyhow::Result<()> {
    let len = u8::try_from(label.len())
        .with_context(|| format!("label \"{label}\" exceeds 255 bytes"))?;
    bytes.push(len);
    bytes.extend_from_slice(label.as_bytes());
    Ok(())
}

fn decode_count(count: i64) -> anyhow::Result<usize> {
    usize::try_from(count)
        .ok()
        .filter(|count| *count <= MAX_ENTRY_COUNT)
        .with_context(|| format!("invalid number of entries: {count}"))
}

/// Converts the number of entries that follow for writing.
pub(super) fn encode_count(count: usize) -> i64 {
    // A `usize` always fits into an `i64` on all supported platforms.
    i64::try_from(count).expect("valid count")
}

#[cfg(test)]
mod tests {
    use super::{MAX_INITIAL_CAPACITY, q_compress, q_uncompress};

    #[test]
    fn q_compress_roundtrip() {
        for data in [&b""[..], b"x", &[0u8; 129]] {
            let compressed = q_compress(data).unwrap();
            assert_eq!(
                u32::from_be_bytes(compressed[..4].try_into().unwrap()) as usize,
                data.len()
            );
            assert_eq!(q_uncompress(&compressed).unwrap(), data);
        }
    }

    #[test]
    fn q_uncompress_rejects_mismatching_size() {
        let mut compressed = q_compress(b"abc").unwrap();
        for size in [0, 2, 4, u32::MAX] {
            compressed[..4].copy_from_slice(&size.to_be_bytes());
            assert!(q_uncompress(&compressed).is_err(), "{size}");
        }
    }

    #[test]
    fn q_uncompress_more_than_initial_capacity() {
        let data = vec![1; MAX_INITIAL_CAPACITY + 1];
        assert_eq!(q_uncompress(&q_compress(&data).unwrap()).unwrap(), data);
    }
}
