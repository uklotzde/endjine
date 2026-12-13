// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Reading and writing JSON files.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use serde::{Serialize, de::DeserializeOwned};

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
    write_file_atomically(path, &serde_json::to_vec_pretty(value)?)
}

/// Writes a file atomically by replacing it with a temporary file.
///
/// Creates missing parent directories.
pub(crate) fn write_file_atomically(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create directory \"{}\"", parent.display()))?;
    }
    let mut temp_path = PathBuf::from(path).into_os_string();
    temp_path.push(".tmp");
    let temp_path = PathBuf::from(temp_path);
    fs::write(&temp_path, contents)
        .with_context(|| format!("write file \"{}\"", temp_path.display()))?;
    fs::rename(&temp_path, path).with_context(|| format!("replace file \"{}\"", path.display()))
}
