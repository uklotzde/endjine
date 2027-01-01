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

/// Who is allowed to access a new file.
#[cfg(feature = "playlist-sync")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileAccess {
    /// The default permissions of the system.
    Default,

    /// Only accessible by the owner, only supported on Unix.
    #[cfg_attr(
        not(feature = "spotify"),
        expect(dead_code, reason = "only needed for access tokens")
    )]
    OwnerOnly,
}

/// Flushes all data of a file to the storage device.
pub(crate) fn sync_file(path: &Path) -> anyhow::Result<()> {
    // Windows requires write access for flushing a file.
    File::options()
        .write(true)
        .open(path)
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
    pub(crate) fn copy_from(path: &Path) -> anyhow::Result<Self> {
        let temp_file = Self::beside(path)?;
        fs::copy(path, temp_file.path()).context("copy file")?;
        Ok(temp_file)
    }

    /// Creates a file with the given contents next to the given file.
    ///
    /// The access is restricted from the start, i.e. before any contents
    /// have been written.
    #[cfg(feature = "playlist-sync")]
    pub(crate) fn write_beside(
        path: &Path,
        contents: &[u8],
        access: FileAccess,
    ) -> anyhow::Result<Self> {
        use std::io::Write as _;

        let temp_file = Self::beside(path)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        match access {
            FileAccess::Default => (),
            FileAccess::OwnerOnly => {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
        }
        #[cfg(not(unix))]
        let _ = access;
        let mut file = options.open(temp_file.path()).context("create file")?;
        file.write_all(contents).context("write file")?;
        Ok(temp_file)
    }

    pub(crate) fn path(&self) -> &Path {
        self.path.as_deref().expect("not yet replaced")
    }

    /// Atomically replaces the given file with this file.
    ///
    /// The contents are flushed to the storage device before. Only returns an
    /// error if the given file has not been replaced.
    pub(crate) fn replace(mut self, path: &Path) -> anyhow::Result<()> {
        sync_file(self.path())?;
        fs::rename(self.path(), path).context("replace file")?;
        // Nothing left to delete when dropped.
        self.path = None;
        // Persist the rename. Some network and FUSE file systems don't support this.
        #[cfg(unix)]
        {
            // A bare file name has an empty parent, i.e. the current directory.
            let dir_path = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if let Err(err) = File::open(dir_path).and_then(|dir| dir.sync_all()) {
                log::warn!(
                    "Failed to sync directory \"{dir_path}\" after replacing a file: {err}",
                    dir_path = dir_path.display()
                );
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_file_preserves_contents() {
        let dir = crate::test_dir::TestDir::new("sync");
        let path = dir.join("file");
        fs::write(&path, b"contents").unwrap();
        sync_file(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"contents");
        fs::remove_file(&path).unwrap();
        // Must not create a missing file.
        assert!(sync_file(&path).is_err());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn replace_file_in_directory_that_cannot_be_synced() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = crate::test_dir::TestDir::new("replace");
        let set_mode = |mode| {
            fs::set_permissions(dir.join(""), fs::Permissions::from_mode(mode)).unwrap();
        };
        let path = dir.join("file");
        fs::write(&path, b"old").unwrap();
        // Files can be replaced, but the directory cannot be opened, except by root.
        set_mode(0o300);
        let temp_file = TempFile::copy_from(&path).unwrap();
        fs::write(temp_file.path(), b"new").unwrap();
        let result = temp_file.replace(&path);
        set_mode(0o700);
        result.unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }
}
