// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

/// Macro for defining type-safe database ID wrappers for _SQLx_.
///
/// This macro creates a newtype wrapper for defining type-safe database IDs.
#[allow(clippy::doc_markdown, reason = "SQLx")]
macro_rules! db_id {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type)]
        #[sqlx(transparent)]
        #[repr(transparent)]
        pub struct $name(i64);

        impl $name {
            /// Exclusive lower bound.
            ///
            /// Does never occur in a table all valid IDs are strictly positive.
            pub const INVALID_MIN_EXCLUSIVE: Self = Self(-1);

            /// Zero.
            ///
            /// Some columns use the value `0` instead of `NULL`, even though this practice
            /// prevents to define foreign key constraints in the database!? Probably to circumvent
            /// issues around indexing `NULL` values in _SQLite_.
            ///
            /// See also:
            ///   - <https://www.sqlite.org/nulls.html>
            ///   - <https://www.sqlite.org/partialindex.html>
            #[allow(clippy::doc_markdown, reason = "SQLite")]
            pub const INVALID_ZERO: Self = Self(0);

            /// Creates a new id.
            #[must_use]
            #[allow(dead_code, reason = "not used for each generated type")]
            pub const fn new(raw_id: i64) -> Self {
                Self(raw_id)
            }

            /// Checks if the ID is valid.
            #[must_use]
            pub const fn is_valid(self) -> bool {
                self.0 > Self::INVALID_ZERO.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}
pub(crate) use db_id;

#[cfg(test)]
#[allow(unreachable_pub, reason = "generated type is only used by the tests")]
mod tests {
    db_id!(TestId);

    #[test]
    fn is_valid() {
        assert!(!TestId::INVALID_MIN_EXCLUSIVE.is_valid());
        assert!(!TestId::INVALID_ZERO.is_valid());
        assert!(!TestId(TestId::INVALID_ZERO.0 - 1).is_valid());
        assert!(TestId(TestId::INVALID_ZERO.0 + 1).is_valid());
    }

    #[test]
    fn default_is_invalid_zero() {
        assert_eq!(TestId::default(), TestId::INVALID_ZERO);
    }
}
