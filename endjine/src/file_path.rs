// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

use std::{
    fmt,
    path::{Component, Path, PathBuf},
};

use relative_path::{RelativePath, RelativePathBuf};

/// A path that cannot be imported, because it is not valid UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonUtf8PathError {
    pub path: PathBuf,
}

impl fmt::Display for NonUtf8PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { path } = self;
        write!(f, "path \"{}\" is not valid UTF-8", path.display())
    }
}

impl std::error::Error for NonUtf8PathError {}

/// Portable file path.
///
/// Decomposed into minimal base path and (normalized) relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePath {
    base: PathBuf,
    relative: RelativePathBuf,
}

impl FilePath {
    /// Imports a file system path.
    ///
    /// Fails if a directory or file name is not valid UTF-8.
    pub fn import_path(path: impl AsRef<Path>) -> Result<Self, NonUtf8PathError> {
        // Monomorphization: Use a single, shared implementation for all generic arg types.
        Self::import_path_impl(path.as_ref())
    }

    fn import_path_impl(path: &Path) -> Result<Self, NonUtf8PathError> {
        let mut base_prefix = None;
        let mut base_root_dir = None;
        let relative = path
            .components()
            .filter_map(|component| match component {
                base_component @ Component::Prefix(_) => {
                    debug_assert!(base_root_dir.is_none());
                    base_prefix = Some(base_component);
                    None
                }
                base_component @ Component::RootDir => {
                    base_root_dir = Some(base_component);
                    None
                }
                Component::CurDir => None,
                Component::ParentDir => Some(Ok(relative_path::Component::ParentDir)),
                Component::Normal(normal) => Some(
                    normal
                        .to_str()
                        .map(relative_path::Component::Normal)
                        .ok_or_else(|| NonUtf8PathError {
                            path: path.to_path_buf(),
                        }),
                ),
            })
            .collect::<Result<RelativePathBuf, _>>()?
            // TODO: How to avoid duplicate allocation by collect + normalize?
            .normalize();
        let base = base_prefix.into_iter().chain(base_root_dir).collect();
        Ok(Self { base, relative })
    }

    /// Base path.
    ///
    /// Empty for relative file paths.
    #[must_use]
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// Relative path part.
    ///
    /// Already normalized.
    #[must_use]
    pub fn relative(&self) -> &RelativePath {
        &self.relative
    }

    /// Relative path part.
    ///
    /// Already normalized.
    #[must_use]
    pub fn into_relative(self) -> RelativePathBuf {
        let Self { base: _, relative } = self;
        relative
    }

    #[must_use]
    pub fn is_relative(&self) -> bool {
        self.base.is_relative()
    }

    /// Reconstructs the file system path.
    #[must_use]
    pub fn to_path(&self) -> PathBuf {
        let Self { base, relative } = self;
        relative.to_path(base)
    }

    #[must_use]
    pub(crate) fn to_parent_path(&self) -> Option<Self> {
        let Self { base, relative } = self;
        let relative = relative.parent()?;
        Some(Self {
            base: base.clone(),
            relative: relative.to_owned(),
        })
    }

    /// Appends a relative path in-place.
    pub(crate) fn append_relative_suffix(&mut self, suffix: impl AsRef<RelativePath>) {
        self.relative = self.relative.join_normalized(suffix);
    }

    /// Prepends a relative path in-place.
    pub(crate) fn prepend_relative_prefix(&mut self, prefix: impl AsRef<RelativePath>) {
        self.relative = prefix.as_ref().join_normalized(&self.relative);
    }

    /// Strips a relative path prefix in-place.
    ///
    /// Returns `false` on mismatch without modifying the path.
    #[must_use]
    pub(crate) fn strip_relative_prefix(&mut self, prefix: impl AsRef<RelativePath>) -> bool {
        let Ok(stripped) = self.relative.strip_prefix(prefix) else {
            return false;
        };
        self.relative = stripped.to_owned();
        true
    }
}

impl fmt::Display for FilePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.to_path().display().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use crate::test_path::root_path;

    use super::*;

    #[test]
    fn import_file_path() {
        let empty_root_path = Path::new("");

        let root_path = root_path();
        assert!(root_path.is_absolute());

        //
        // 1 path segment without a separator (relative/absolute).
        //

        for path_segment in ["..", "foo"] {
            let file_path = FilePath::import_path(path_segment).unwrap();
            assert!(file_path.is_relative());
            assert_eq!(file_path.base(), empty_root_path);
            assert_eq!(file_path.relative(), RelativePath::new(path_segment));

            let file_path = FilePath::import_path(root_path.join(path_segment)).unwrap();
            assert!(!file_path.is_relative());
            assert_eq!(file_path.base(), root_path);
            assert_eq!(file_path.relative(), RelativePath::new(path_segment));
        }

        //
        // Multiple path segments with a separator (relative/absolute).
        //

        let file_path =
            FilePath::import_path(Path::new("..").join("foo").join("bar").join("..")).unwrap();
        assert!(file_path.is_relative());
        assert_eq!(file_path.base(), empty_root_path);
        assert_eq!(file_path.relative(), RelativePath::new("../foo"));

        let file_path =
            FilePath::import_path(root_path.join("..").join("foo").join("bar").join("..")).unwrap();
        assert!(!file_path.is_relative());
        assert_eq!(file_path.base(), root_path);
        assert_eq!(file_path.relative(), RelativePath::new("../foo"));
    }

    #[cfg(unix)]
    #[test]
    fn import_file_path_rejects_non_utf8() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

        let name = OsStr::from_bytes(b"\xff");
        for path in [
            root_path().join(name).join("foo"),
            root_path().join("foo").join(name),
            Path::new(name).join("foo"),
        ] {
            assert_eq!(FilePath::import_path(&path).unwrap_err().path, path);
        }
    }
}
