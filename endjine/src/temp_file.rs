// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Replacing files atomically with temporary files.

use std::{
    ffi::OsString,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};

/// Suffix of temporary files.
///
/// Temporary files are created next to the file that they replace
/// as hidden files with this suffix.
pub const TEMP_FILE_SUFFIX: &str = ".endjine-tmp";

/// Flushes all data of a file to the storage device.
#[cfg(feature = "file-tags")]
pub(crate) fn sync_file(path: &Path) -> anyhow::Result<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .context("sync file")
}

/// A temporary file that is deleted when dropped.
#[derive(Debug)]
pub(crate) struct TempFile {
    path: Option<PathBuf>,
}

impl TempFile {
    /// Reserves a temporary file next to the given file.
    ///
    /// Removes a stale temporary file that might have been left
    /// behind by a previous, aborted operation.
    fn beside(path: &Path) -> anyhow::Result<Self> {
        let Some(file_name) = path.file_name() else {
            bail!("missing file name");
        };
        let mut temp_file_name = OsString::from(".");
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
        // Create the guard before writing to remove a partial file on failure.
        Ok(Self {
            path: Some(temp_path),
        })
    }

    /// Creates a copy of the file in the same directory.
    ///
    /// Also copies the permissions.
    #[cfg(feature = "file-tags")]
    pub(crate) fn copy_from(path: &Path) -> anyhow::Result<Self> {
        let temp_file = Self::beside(path)?;
        fs::copy(path, temp_file.path()).context("copy file")?;
        Ok(temp_file)
    }

    /// Creates a file with the given contents next to the given file.
    ///
    /// The contents are flushed to the storage device. A `private` file is
    /// only accessible by the owner from the start, i.e. before any contents
    /// have been written.
    #[cfg(feature = "playlist-sync")]
    pub(crate) fn write_beside(
        path: &Path,
        contents: &[u8],
        private: bool,
    ) -> anyhow::Result<Self> {
        use std::io::Write as _;

        let temp_file = Self::beside(path)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut file = options.open(temp_file.path()).context("create file")?;
        file.write_all(contents).context("write file")?;
        file.sync_all().context("sync file")?;
        Ok(temp_file)
    }

    pub(crate) fn path(&self) -> &Path {
        self.path.as_deref().expect("not yet replaced")
    }

    /// Atomically replaces the given file with this file.
    pub(crate) fn replace(mut self, path: &Path) -> anyhow::Result<()> {
        let temp_path = self.path.take().expect("not yet replaced");
        if let Err(err) = fs::rename(&temp_path, path) {
            self.path = Some(temp_path);
            return Err(err).context("replace file");
        }
        // Persist the rename.
        #[cfg(unix)]
        {
            // A bare file name has an empty parent, i.e. the current directory.
            let dir_path = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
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
