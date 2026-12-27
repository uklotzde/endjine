// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Reading and writing JSON files.

use std::{fs, io, path::Path};

use anyhow::Context as _;
use serde::{Serialize, de::DeserializeOwned};

use crate::temp_file::{FileAccess, TempFile};

/// Reads a JSON file.
///
/// Returns `Ok(None)` if the file doesn't exist.
pub(crate) fn read_json_file<T: DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("read file \"{}\"", path.display()));
        }
    };
    serde_json::from_slice(&contents)
        .map(Some)
        .with_context(|| format!("parse file \"{}\"", path.display()))
}

/// Writes a JSON file atomically by replacing it with a temporary file.
///
/// Creates missing parent directories.
pub(crate) fn write_json_file<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    write_file_atomically(
        path,
        &serde_json::to_vec_pretty(value)?,
        FileAccess::Default,
    )
}

/// Writes a JSON file that is only accessible by the owner.
///
/// Like [`write_json_file`], but the file is never accessible by others,
/// not even temporarily.
#[cfg(feature = "spotify")]
pub(crate) fn write_private_json_file<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    write_file_atomically(
        path,
        &serde_json::to_vec_pretty(value)?,
        FileAccess::OwnerOnly,
    )
}

/// Writes a file atomically by replacing it with a temporary file.
///
/// Creates missing parent directories.
fn write_file_atomically(path: &Path, contents: &[u8], access: FileAccess) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create directory \"{}\"", parent.display()))?;
    }
    TempFile::write_beside(path, contents, access)
        .and_then(|temp_file| temp_file.replace(path))
        .with_context(|| format!("write file \"{}\"", path.display()))
}
