// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{
    fs,
    ops::Deref,
    path::{Path, PathBuf},
};

/// A temporary directory for tests that is deleted when dropped.
pub(crate) struct TestDir(PathBuf);

impl TestDir {
    /// The `name` must be unique among all tests.
    pub(crate) fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("endjine-test-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        // Must not panic, the test might already have failed.
        drop(fs::remove_dir_all(&self.0));
    }
}
