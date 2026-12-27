// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Planning of edit operations for transforming a list into a target list.

use std::{collections::HashSet, hash::Hash};

use itertools::Itertools as _;

use super::merge::stable_items;

/// An edit operation on a list.
///
/// Positions refer to the list before the operation has been applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListEdit<K> {
    /// Removes all occurrences of the items.
    Remove { items: Vec<K> },

    /// Moves a range of consecutive items.
    ///
    /// `insert_before` is the position of the item before which the moved
    /// items are inserted, or the length of the list for moving them to the end.
    /// It must not be within the moved range.
    Move {
        from: usize,
        length: usize,
        insert_before: usize,
    },

    /// Inserts consecutive items at a position.
    Insert { position: usize, items: Vec<K> },
}

impl<K> ListEdit<K> {
    /// Converts the items of the operation.
    pub(crate) fn try_map_items<U, E>(
        self,
        mut map: impl FnMut(Vec<K>) -> Result<Vec<U>, E>,
    ) -> Result<ListEdit<U>, E> {
        let edit = match self {
            Self::Remove { items } => ListEdit::Remove { items: map(items)? },
            Self::Move {
                from,
                length,
                insert_before,
            } => ListEdit::Move {
                from,
                length,
                insert_before,
            },
            Self::Insert { position, items } => ListEdit::Insert {
                position,
                items: map(items)?,
            },
        };
        Ok(edit)
    }
}

/// Applies an edit operation to a list.
#[cfg(test)]
pub(crate) fn apply_list_edit<K>(list: &mut Vec<K>, edit: &ListEdit<K>)
where
    K: Clone + Eq + Hash,
{
    match edit {
        ListEdit::Remove { items } => {
            let items = items.iter().collect::<HashSet<_>>();
            list.retain(|item| !items.contains(item));
        }
        ListEdit::Move {
            from,
            length,
            insert_before,
        } => move_range(list, *from, *length, *insert_before),
        ListEdit::Insert { position, items } => {
            list.splice(*position..*position, items.iter().cloned());
        }
    }
}

/// Moves a range of consecutive items, see [`ListEdit::Move`].
fn move_range<T>(list: &mut Vec<T>, from: usize, length: usize, insert_before: usize) {
    debug_assert!(insert_before <= from || insert_before >= from + length);
    let items = list.drain(from..from + length).collect::<Vec<_>>();
    let position = if insert_before > from {
        insert_before - length
    } else {
        insert_before
    };
    list.splice(position..position, items);
}

/// Plans edit operations for transforming a list into a target list.
///
/// The target must contain unique items. Duplicates in the current list
/// are removed and re-inserted once, because only all occurrences of an item
/// could be removed. Each remove and insert operation contains at most
/// `max_batch_size` items.
///
/// The operations are ordered: removals first, then moves, then inserts.
#[must_use]
pub(crate) fn plan_list_edits<K>(
    current: &[K],
    target: &[K],
    max_batch_size: usize,
) -> Vec<ListEdit<K>>
where
    K: Clone + Eq + Hash,
{
    debug_assert!(max_batch_size > 0);
    debug_assert!(
        target.iter().all_unique(),
        "target must contain unique items"
    );
    let target_set = target.iter().collect::<HashSet<_>>();
    let counts = current.iter().counts();

    let mut edits = Vec::new();

    // Removals, including all duplicates.
    let is_removed = |item: &K| !target_set.contains(item) || counts[item] > 1;
    let removed = current
        .iter()
        .filter(|item| is_removed(item))
        .unique()
        .cloned()
        .collect::<Vec<_>>();
    let mut working = current
        .iter()
        .filter(|item| !is_removed(item))
        .cloned()
        .collect::<Vec<_>>();
    edits.extend(
        removed
            .chunks(max_batch_size)
            .map(|items| ListEdit::Remove {
                items: items.to_vec(),
            }),
    );

    // Moves of the remaining items into the target order.
    let working_set = working.iter().cloned().collect::<HashSet<_>>();
    let stable = stable_items(target, &working)
        .into_iter()
        .cloned()
        .collect::<HashSet<_>>();
    let ordered = target
        .iter()
        .filter(|item| working_set.contains(*item))
        .cloned()
        .collect::<Vec<_>>();
    let mut ordered_index = 0;
    while ordered_index < ordered.len() {
        let item = &ordered[ordered_index];
        if stable.contains(item) {
            ordered_index += 1;
            continue;
        }
        let from = working
            .iter()
            .position(|other| other == item)
            .expect("contained");
        // Extend the range with the following moved items that are
        // already consecutive.
        let length = 1 + ordered[ordered_index + 1..]
            .iter()
            .zip(&working[from + 1..])
            .take_while(|(next, other)| !stable.contains(*next) && next == other)
            .count();
        // Insert after the predecessor in the target order, which
        // is either stable or has already been moved.
        let insert_before = if ordered_index == 0 {
            0
        } else {
            let predecessor = &ordered[ordered_index - 1];
            working
                .iter()
                .position(|other| other == predecessor)
                .expect("contained")
                + 1
        };
        ordered_index += length;
        if insert_before == from || insert_before == from + length {
            // Already in place.
            continue;
        }
        move_range(&mut working, from, length, insert_before);
        edits.push(ListEdit::Move {
            from,
            length,
            insert_before,
        });
    }
    debug_assert!(working == ordered);

    // Inserts of missing items in ascending target order.
    for (position, item) in target.iter().enumerate() {
        if working_set.contains(item) {
            continue;
        }
        push_insert(&mut edits, position, item.clone(), max_batch_size);
    }

    edits
}

/// Adds the insert of an item.
///
/// Extends the preceding insert if the items are consecutive.
fn push_insert<K>(edits: &mut Vec<ListEdit<K>>, position: usize, item: K, max_batch_size: usize) {
    if let Some(ListEdit::Insert {
        position: start,
        items,
    }) = edits.last_mut()
        && *start + items.len() == position
        && items.len() < max_batch_size
    {
        items.push(item);
    } else {
        edits.push(ListEdit::Insert {
            position,
            items: vec![item],
        });
    }
}

/// Plans the inserts of missing items after their predecessor in the target list.
///
/// Only items that are contained in both `restorable` and the target are
/// inserted. All other differences between both lists are ignored. The
/// current list might contain duplicates.
#[must_use]
pub(crate) fn plan_missing_inserts<K>(
    current: &[K],
    target: &[K],
    restorable: &HashSet<K>,
    max_batch_size: usize,
) -> Vec<ListEdit<K>>
where
    K: Clone + Eq + Hash,
{
    debug_assert!(max_batch_size > 0);
    let mut working = current.to_vec();
    let mut edits = Vec::new();
    for (index, item) in target.iter().enumerate() {
        if !restorable.contains(item) || working.contains(item) {
            continue;
        }
        let position = target[..index]
            .iter()
            .rev()
            .find_map(|predecessor| working.iter().position(|other| other == predecessor))
            .map_or(0, |predecessor| predecessor + 1);
        push_insert(&mut edits, position, item.clone(), max_batch_size);
        working.insert(position, item.clone());
    }
    edits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::TestRng;

    fn check(current: &[usize], target: &[usize], max_batch_size: usize) -> Vec<ListEdit<usize>> {
        let edits = plan_list_edits(current, target, max_batch_size);
        let mut list = current.to_vec();
        for edit in &edits {
            if let ListEdit::Remove { items } | ListEdit::Insert { items, .. } = edit {
                assert!(items.len() <= max_batch_size);
            }
            apply_list_edit(&mut list, edit);
        }
        assert_eq!(list, target, "{current:?} -> {target:?}: {edits:?}");
        edits
    }

    #[test]
    fn no_edits_if_equal() {
        assert_eq!(check(&[1, 2, 3], &[1, 2, 3], 10), []);
    }

    #[test]
    fn single_move() {
        assert_eq!(
            check(&[1, 2, 3, 4], &[2, 3, 4, 1], 10),
            [ListEdit::Move {
                from: 0,
                length: 1,
                insert_before: 4
            }]
        );
        assert_eq!(
            check(&[1, 2, 3, 4], &[4, 1, 2, 3], 10),
            [ListEdit::Move {
                from: 3,
                length: 1,
                insert_before: 0
            }]
        );
    }

    #[test]
    fn consecutive_items_are_moved_together() {
        assert!(matches!(
            check(&[1, 2, 3, 4, 5, 6], &[4, 5, 6, 1, 2, 3], 10)[..],
            [ListEdit::Move { length: 3, .. }]
        ));
        assert_eq!(
            check(&[1, 2, 3, 4, 5, 6, 7], &[1, 5, 6, 2, 3, 4, 7], 10),
            [ListEdit::Move {
                from: 4,
                length: 2,
                insert_before: 1
            }]
        );
    }

    #[test]
    fn removals_and_inserts() {
        assert_eq!(
            check(&[1, 2, 3], &[5, 1, 3, 4], 10),
            [
                ListEdit::Remove { items: vec![2] },
                ListEdit::Insert {
                    position: 0,
                    items: vec![5]
                },
                ListEdit::Insert {
                    position: 3,
                    items: vec![4]
                },
            ]
        );
    }

    #[test]
    fn batched_inserts() {
        let edits = check(&[], &[1, 2, 3, 4, 5], 2);
        assert_eq!(edits.len(), 3);
    }

    #[test]
    fn duplicates_are_reinserted() {
        check(&[1, 2, 1, 3], &[1, 2, 3], 10);
        check(&[1, 1], &[1], 10);
    }

    #[test]
    fn missing_items_are_inserted_after_their_predecessor() {
        // 1 and 7 are missing, but not restorable. 9 is not contained in the target.
        let mut list = vec![5, 3, 5];
        let edits = plan_missing_inserts(
            &list,
            &[1, 2, 3, 4, 6, 7, 8, 5],
            &[2, 3, 4, 6, 8, 9].into(),
            2,
        );
        for edit in &edits {
            apply_list_edit(&mut list, edit);
        }
        assert_eq!(list, [2, 5, 3, 4, 6, 8, 5]);
        assert_eq!(edits.len(), 3);
    }

    #[test]
    fn random_edits() {
        let mut rng = TestRng(0xdead_beef_cafe_f00d);
        for _ in 0..1000 {
            let len = rng.next() % 12;
            let mut current = rng.permutation(len);
            current.retain(|_| !rng.next().is_multiple_of(5));
            if rng.next().is_multiple_of(4) && !current.is_empty() {
                // Duplicate.
                let item = current[rng.next() % current.len()];
                current.push(item);
                rng.shuffle(&mut current);
            }
            let mut target = rng.permutation(len);
            target.retain(|_| !rng.next().is_multiple_of(5));
            target.extend(100..100 + rng.next() % 4);
            rng.shuffle(&mut target);
            check(&current, &target, 1 + rng.next() % 3);
        }
    }
}
