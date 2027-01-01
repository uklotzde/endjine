// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{fmt, ops::Deref};

use anyhow::bail;

use crate::FilePath;

pub(crate) const LIBRARY_DIRECTORY_NAME: &str = "Engine Library";

/// Directory that contains the _Engine Library_.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryPath(FilePath);

impl LibraryPath {
    /// Creates a new instance given the database file path.
    ///
    /// Does not verify that the resulting file path actually
    /// references a directory.
    pub fn new(db_file_path: &FilePath) -> anyhow::Result<Self> {
        let Some(library_path) = db_file_path
            .to_parent_path()
            .and_then(|parent_path| parent_path.to_parent_path())
        else {
            bail!("invalid database file path");
        };
        let Some(dir_name) = library_path.relative().file_name() else {
            // The (relative) library path must not be empty.
            debug_assert_eq!(library_path.relative().as_str(), "");
            bail!("invalid library directory");
        };
        if !dir_name.eq_ignore_ascii_case(LIBRARY_DIRECTORY_NAME) {
            bail!("invalid library directory name \"{dir_name}\"");
        }
        Ok(Self(library_path))
    }

    #[must_use]
    pub const fn file_path(&self) -> &FilePath {
        let Self(inner) = self;
        inner
    }

    /// Resolves a track path from the database.
    ///
    /// Track paths in the database are relative to the library path.
    #[must_use]
    pub(crate) fn resolve_track_path(&self, track_path: &str) -> FilePath {
        let mut file_path = self.file_path().clone();
        file_path.append_relative_suffix(track_path);
        file_path
    }
}

impl From<LibraryPath> for FilePath {
    fn from(from: LibraryPath) -> Self {
        let LibraryPath(inner) = from;
        inner
    }
}

impl AsRef<FilePath> for LibraryPath {
    fn as_ref(&self) -> &FilePath {
        self.file_path()
    }
}

impl Deref for LibraryPath {
    type Target = FilePath;

    fn deref(&self) -> &Self::Target {
        self.file_path()
    }
}

impl fmt::Display for LibraryPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(inner) = self;
        inner.fmt(f)
    }
}
