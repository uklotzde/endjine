// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Three-way merge of ordered lists with unique items.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

use itertools::Itertools as _;

/// One of the two sides of a synchronization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Side {
    /// The local playlist.
    Local,

    /// The remote playlist.
    Remote,
}

impl Side {
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::Local => Self::Remote,
            Self::Remote => Self::Local,
        }
    }
}

/// A conflict that has been resolved automatically while merging.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum MergeConflict<K> {
    /// The item has been removed on one side and moved on the other side.
    ///
    /// The removal wins.
    RemovedAndMoved {
        #[serde(rename = "pair")]
        item: K,
        removed_on: Side,
    },

    /// The item has been moved on both sides.
    ///
    /// The position of the preferred side wins.
    MovedOnBothSides {
        #[serde(rename = "pair")]
        item: K,
        winner: Side,
    },
}

/// Result of a three-way merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergeOutcome<K> {
    /// The merged list.
    pub merged: Vec<K>,

    /// Conflicts that have been resolved automatically.
    pub conflicts: Vec<MergeConflict<K>>,
}

/// Merges the changes of two lists relative to a common base.
///
/// All lists must contain unique items, duplicates are ignored.
///
/// - Items that have been removed on either side are removed.
/// - Items that have been added on either side are added after their
///   predecessor on that side.
/// - The order of items that have been moved on only one side is taken
///   from that side. If an item has been moved on both sides then the
///   `preferred` side wins.
///
/// Without a base all items are considered as added, i.e. the result is the
/// union of both lists in the order of the `preferred` side, with additional
/// items from the other side inserted after their predecessors.
#[must_use]
pub(crate) fn merge<K>(base: &[K], local: &[K], remote: &[K], preferred: Side) -> MergeOutcome<K>
where
    K: Clone + Eq + Hash,
{
    let base = dedup(base);
    let local = dedup(local);
    let remote = dedup(remote);
    let list = |side: Side| match side {
        Side::Local => &local[..],
        Side::Remote => &remote[..],
    };

    let base_set = base.iter().collect::<HashSet<_>>();
    let local_set = local.iter().collect::<HashSet<_>>();
    let remote_set = remote.iter().collect::<HashSet<_>>();

    let mut conflicts = Vec::new();

    // Report items that have been removed on one side and moved on the other side.
    for side in [Side::Local, Side::Remote] {
        let (this_set, other_list, other_set) = match side {
            Side::Local => (&local_set, &remote[..], &remote_set),
            Side::Remote => (&remote_set, &local[..], &local_set),
        };
        let kept_by_other = base
            .iter()
            .filter(|item| other_set.contains(item))
            .cloned()
            .collect::<Vec<_>>();
        let other_kept = other_list
            .iter()
            .filter(|item| base_set.contains(item))
            .cloned()
            .collect::<Vec<_>>();
        for item in moved_items(&kept_by_other, &other_kept) {
            if !this_set.contains(&item) {
                conflicts.push(MergeConflict::RemovedAndMoved {
                    item,
                    removed_on: side,
                });
            }
        }
    }

    // Order the items that are kept on both sides.
    let kept_set = base
        .iter()
        .filter(|item| local_set.contains(item) && remote_set.contains(item))
        .collect::<HashSet<_>>();
    let restrict = |list: &[K]| {
        list.iter()
            .filter(|item| kept_set.contains(item))
            .cloned()
            .collect::<Vec<_>>()
    };
    let kept_base = restrict(&base);
    let kept_local = restrict(&local);
    let kept_remote = restrict(&remote);
    let mut merged = if kept_local == kept_base {
        kept_remote
    } else if kept_remote == kept_base || kept_local == kept_remote {
        kept_local
    } else {
        let moved_local = moved_items(&kept_base, &kept_local)
            .into_iter()
            .collect::<HashSet<_>>();
        let moved_remote = moved_items(&kept_base, &kept_remote)
            .into_iter()
            .collect::<HashSet<_>>();
        for item in &kept_base {
            if moved_local.contains(item) && moved_remote.contains(item) {
                conflicts.push(MergeConflict::MovedOnBothSides {
                    item: item.clone(),
                    winner: preferred,
                });
            }
        }
        let mut merged = kept_base
            .iter()
            .filter(|item| !moved_local.contains(item) && !moved_remote.contains(item))
            .cloned()
            .collect();
        // Items moved on the preferred side first, including those moved
        // on both sides, then the items only moved on the other side.
        for side in [preferred, preferred.other()] {
            let moved = match side {
                Side::Local => &moved_local,
                Side::Remote => &moved_remote,
            };
            insert_missing_from(&mut merged, list(side), |item| moved.contains(item));
        }
        merged
    };

    // Insert added items, first from the preferred side.
    for side in [preferred, preferred.other()] {
        insert_missing_from(&mut merged, list(side), |item| !base_set.contains(item));
    }

    MergeOutcome { merged, conflicts }
}

fn dedup<K>(list: &[K]) -> Vec<K>
where
    K: Clone + Eq + Hash,
{
    list.iter().unique().cloned().collect()
}

/// Determines the items that have been moved.
///
/// Both lists must contain the same unique items. Items outside of a
/// longest common subsequence are considered as moved.
fn moved_items<K>(before: &[K], after: &[K]) -> Vec<K>
where
    K: Clone + Eq + Hash,
{
    debug_assert_eq!(before.len(), after.len());
    let stable = stable_items(before, after);
    after
        .iter()
        .filter(|item| !stable.contains(item))
        .cloned()
        .collect()
}

/// Determines the items of a list that keep their relative order
/// in another list, i.e. a longest common subsequence.
///
/// All items of `list` must be contained in `order`.
pub(super) fn stable_items<'a, K>(order: &[K], list: &'a [K]) -> HashSet<&'a K>
where
    K: Eq + Hash,
{
    let order_index = order
        .iter()
        .enumerate()
        .map(|(index, item)| (item, index))
        .collect::<HashMap<_, _>>();
    let positions = list
        .iter()
        .map(|item| order_index[item])
        .collect::<Vec<_>>();
    longest_increasing_subsequence(&positions)
        .into_iter()
        .map(|index| &list[index])
        .collect()
}

/// Computes a longest strictly increasing subsequence.
///
/// Returns the indexes of the elements in ascending order.
fn longest_increasing_subsequence(values: &[usize]) -> Vec<usize> {
    // Index of the smallest tail element of all increasing subsequences
    // with length i + 1.
    let mut tails: Vec<usize> = Vec::new();
    let mut predecessors = vec![None; values.len()];
    for (index, value) in values.iter().enumerate() {
        let length = tails.partition_point(|&tail| values[tail] < *value);
        if length > 0 {
            predecessors[index] = Some(tails[length - 1]);
        }
        if length == tails.len() {
            tails.push(index);
        } else {
            tails[length] = index;
        }
    }
    let mut sequence = Vec::with_capacity(tails.len());
    let mut next = tails.last().copied();
    while let Some(index) = next {
        sequence.push(index);
        next = predecessors[index];
    }
    sequence.reverse();
    sequence
}

/// Inserts the selected items from a source list that are still missing.
///
/// Each item is inserted after its nearest predecessor in the source list
/// that is already contained, or at the front if there is none. Items that
/// are not contained in the source list, i.e. those that have been inserted
/// from the other side, are skipped. This keeps the items of the side that
/// has been inserted first next to their predecessors.
pub(super) fn insert_missing_from<K>(items: &mut Vec<K>, source: &[K], select: impl Fn(&K) -> bool)
where
    K: Clone + Eq + Hash,
{
    let source_set = source.iter().collect::<HashSet<_>>();
    let mut contained = items.iter().cloned().collect::<HashSet<_>>();
    for (source_index, item) in source.iter().enumerate() {
        if !select(item) || contained.contains(item) {
            continue;
        }
        let mut position = source[..source_index]
            .iter()
            .rev()
            .filter(|predecessor| contained.contains(*predecessor))
            .find_map(|predecessor| items.iter().position(|other| other == predecessor))
            .map_or(0, |index| index + 1);
        while items
            .get(position)
            .is_some_and(|next| !source_set.contains(next))
        {
            position += 1;
        }
        items.insert(position, item.clone());
        contained.insert(item.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playlist_sync::test_rng::TestRng;

    fn merge_str(base: &str, local: &str, remote: &str, preferred: Side) -> String {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        merge(&chars(base), &chars(local), &chars(remote), preferred)
            .merged
            .into_iter()
            .collect()
    }

    #[test]
    fn lis() {
        assert_eq!(longest_increasing_subsequence(&[]), Vec::<usize>::new());
        assert_eq!(longest_increasing_subsequence(&[0, 1, 2]), [0, 1, 2]);
        assert_eq!(longest_increasing_subsequence(&[2, 1, 0]).len(), 1);
        assert_eq!(longest_increasing_subsequence(&[3, 0, 1, 4, 2]), [1, 2, 4]);
    }

    #[test]
    fn unchanged() {
        assert_eq!(merge_str("abc", "abc", "abc", Side::Local), "abc");
    }

    #[test]
    fn one_side_changed() {
        assert_eq!(merge_str("abc", "cab", "abc", Side::Remote), "cab");
        assert_eq!(merge_str("abc", "abc", "bxc", Side::Local), "bxc");
    }

    #[test]
    fn additions_on_both_sides() {
        assert_eq!(merge_str("ac", "abc", "acd", Side::Local), "abcd");
        // Same position: preferred side first.
        assert_eq!(merge_str("ac", "axc", "ayc", Side::Local), "axyc");
        assert_eq!(merge_str("ac", "axc", "ayc", Side::Remote), "ayxc");
        // Added on both sides.
        assert_eq!(merge_str("a", "ab", "ab", Side::Local), "ab");
        // Prepended.
        assert_eq!(merge_str("a", "xa", "a", Side::Remote), "xa");
    }

    #[test]
    fn removals_on_both_sides() {
        assert_eq!(merge_str("abcd", "acd", "abc", Side::Local), "ac");
    }

    #[test]
    fn moves_on_both_sides_without_conflict() {
        // Local moves "a" to the end, remote moves "e" to the front.
        assert_eq!(merge_str("abcde", "bcdea", "eabcd", Side::Local), "ebcda");
    }

    #[test]
    fn moves_on_both_sides_with_conflict() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        // Local moves "a" to the end, remote moves "a" to the middle.
        let outcome = merge(
            &chars("abcde"),
            &chars("bcdea"),
            &chars("bcade"),
            Side::Local,
        );
        assert_eq!(outcome.merged.iter().collect::<String>(), "bcdea");
        assert_eq!(
            outcome.conflicts,
            [MergeConflict::MovedOnBothSides {
                item: 'a',
                winner: Side::Local
            }]
        );
        let outcome = merge(
            &chars("abcde"),
            &chars("bcdea"),
            &chars("bcade"),
            Side::Remote,
        );
        assert_eq!(outcome.merged.iter().collect::<String>(), "bcade");
    }

    #[test]
    fn removed_and_moved() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        let outcome = merge(&chars("abc"), &chars("bc"), &chars("bca"), Side::Remote);
        assert_eq!(outcome.merged.iter().collect::<String>(), "bc");
        assert_eq!(
            outcome.conflicts,
            [MergeConflict::RemovedAndMoved {
                item: 'a',
                removed_on: Side::Local
            }]
        );
    }

    #[test]
    fn without_base() {
        assert_eq!(merge_str("", "abc", "xbz", Side::Local), "axbcz");
        assert_eq!(merge_str("", "abc", "", Side::Remote), "abc");
    }

    #[test]
    fn duplicates_are_ignored() {
        assert_eq!(merge_str("ab", "abb", "aab", Side::Local), "ab");
    }

    #[test]
    fn merge_with_unchanged_side_returns_other_side() {
        let mut rng = TestRng(0x2545_f491_4f6c_dd1d);
        for _ in 0..500 {
            let base = rng.permutation(8);
            let mut changed = base.clone();
            rng.shuffle(&mut changed);
            changed.retain(|_| !rng.next().is_multiple_of(4));
            changed.extend(100..100 + rng.next() % 3);
            rng.shuffle(&mut changed);
            assert_eq!(merge(&base, &base, &changed, Side::Local).merged, changed);
            assert_eq!(merge(&base, &changed, &base, Side::Remote).merged, changed);
        }
    }

    #[test]
    fn merge_result_contains_expected_items() {
        let mut rng = TestRng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..500 {
            let base = rng.permutation(8);
            let mut local = base.clone();
            rng.shuffle(&mut local);
            local.retain(|_| !rng.next().is_multiple_of(5));
            local.extend(100..100 + rng.next() % 3);
            let mut remote = base.clone();
            rng.shuffle(&mut remote);
            remote.retain(|_| !rng.next().is_multiple_of(5));
            remote.extend(200..200 + rng.next() % 3);
            rng.shuffle(&mut remote);
            let merged = merge(&base, &local, &remote, Side::Local).merged;
            let mut expected = base
                .iter()
                .filter(|item| local.contains(item) && remote.contains(item))
                .chain(local.iter().filter(|item| !base.contains(item)))
                .chain(remote.iter().filter(|item| !base.contains(item)))
                .copied()
                .collect::<Vec<_>>();
            expected.sort_unstable();
            let mut actual = merged.clone();
            actual.sort_unstable();
            assert_eq!(actual, expected);
        }
    }
}
