// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Platform-independent paths for tests.

use std::path::Path;

use crate::{FilePath, LibraryPath, library_path::LIBRARY_DIRECTORY_NAME};

/// Platform-specific, absolute root path.
pub(crate) fn root_path() -> &'static Path {
    Path::new(if cfg!(target_os = "windows") {
        "C:\\"
    } else {
        "/"
    })
}

/// The path of the library in the given directory.
pub(crate) fn library_path(parent_dir: &Path) -> LibraryPath {
    let db_file_path = parent_dir
        .join(LIBRARY_DIRECTORY_NAME)
        .join("Database2")
        .join("m.db");
    LibraryPath::new(&FilePath::import_path(&db_file_path).unwrap()).unwrap()
}
