// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Planning of a bidirectional synchronization.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

use itertools::Itertools as _;

use super::{
    PairKey,
    merge::{MergeConflict, Side, insert_missing_from, merge},
};

/// The key of an item on one side.
pub(crate) trait SideKey: Clone + Eq + Hash {
    /// The key of the item within a [`PairKey`].
    ///
    /// `None` if the item could not be paired.
    fn pair_key(&self) -> Option<&str>;

    /// The key of a paired item, see [`SideKey::pair_key()`].
    fn from_pair_key(key: &str) -> Self;

    /// Whether the item cannot be identified, see [`SideItem::Unknown`].
    fn is_unknown(&self) -> bool {
        false
    }
}

impl SideKey for String {
    fn pair_key(&self) -> Option<&str> {
        Some(self)
    }

    fn from_pair_key(key: &str) -> Self {
        key.to_owned()
    }
}

/// An item of a playlist on one side of a synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum SideItem<K> {
    /// An item with a counterpart on the other side, identified by the pair.
    Paired(PairKey),

    /// An item without a counterpart on the other side.
    ///
    /// Remains on its side and is not propagated.
    Unpaired(K),

    /// An item that cannot be identified, e.g. an unavailable remote item.
    ///
    /// Remains on its side like an unpaired item. It might be the counterpart
    /// of any pair of the base that is missing on its side. Such pairs are
    /// neither removed nor propagated, and they are retained in the new base.
    Unknown(K),
}

impl<K> SideItem<K> {
    #[must_use]
    pub(crate) const fn paired(&self) -> Option<&PairKey> {
        match self {
            Self::Paired(pair) => Some(pair),
            Self::Unpaired(_) | Self::Unknown(_) => None,
        }
    }
}

/// The keys of the target items of one side.
pub(crate) fn target_keys<K: SideKey>(items: &[SideItem<K>], side: Side) -> Vec<K> {
    items
        .iter()
        .map(|item| match item {
            SideItem::Paired(pair) => K::from_pair_key(pair.key(side)),
            SideItem::Unpaired(key) | SideItem::Unknown(key) => key.clone(),
        })
        .collect()
}

/// Which side wins for the initial synchronization without a common base.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InitialSync {
    /// The local playlist replaces the remote playlist.
    Local,

    /// The remote playlist replaces the local playlist.
    Remote,

    /// The union of both playlists.
    ///
    /// The order of the preferred side wins.
    #[default]
    Union,
}

/// Planned synchronization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncPlan<L, R> {
    /// The merged sequence of pairs, i.e. the new common base.
    pub merged: Vec<PairKey>,

    /// The new contents of the local playlist.
    pub local_target: Vec<SideItem<L>>,

    /// The new contents of the remote playlist.
    pub remote_target: Vec<SideItem<R>>,

    /// Conflicts that have been resolved automatically.
    pub conflicts: Vec<MergeConflict<PairKey>>,
}

/// Plans a bidirectional synchronization.
///
/// Paired items are merged relative to the common `base` of the previous
/// synchronization. Without a base, `initial` decides how both sides are
/// combined. Unpaired items stay on their side after their nearest paired
/// predecessor.
///
/// With a base, pairs of the base are reconciled with the current pairing
/// before merging, so that only changes of the playlists are merged:
///
/// - Unpaired items whose keys are no longer paired as in the base,
///   e.g. after remapping one of the keys, are removed.
/// - Unpaired items that are still paired as in the base, e.g. after
///   ignoring the mapping, are considered as paired.
/// - Pairs of the base that might be hidden by [unknown](SideItem::Unknown)
///   items are considered as present on that side.
///
/// Both sides must not contain duplicate items, duplicates are ignored.
#[must_use]
pub(crate) fn plan_sync<L, R>(
    base: Option<&[PairKey]>,
    mut local: Vec<SideItem<L>>,
    mut remote: Vec<SideItem<R>>,
    initial: InitialSync,
    preferred: Side,
) -> SyncPlan<L, R>
where
    L: SideKey,
    R: SideKey,
{
    let mut local_unknown = HashSet::new();
    let mut remote_unknown = HashSet::new();
    let (merged, conflicts) = match (base, initial) {
        (None, InitialSync::Local) => (paired_items(&local), Vec::new()),
        (None, InitialSync::Remote) => (paired_items(&remote), Vec::new()),
        (None, InitialSync::Union) => {
            let outcome = merge(
                &[],
                &paired_items(&local),
                &paired_items(&remote),
                preferred,
            );
            (outcome.merged, outcome.conflicts)
        }
        (Some(base), _) => {
            remove_superseded_items(base, &mut local, &mut remote);
            protect_base_pairs(base, &mut local, &mut remote);
            local_unknown = unknown_pairs(base, &local, Side::Local);
            remote_unknown = unknown_pairs(base, &remote, Side::Remote);
            if !local_unknown.is_empty() || !remote_unknown.is_empty() {
                log::warn!(
                    "Keeping {count} track(s) that might be unavailable on one side",
                    count = local_unknown.len() + remote_unknown.len()
                );
            }
            let mut local_pairs = paired_items(&local);
            let mut remote_pairs = paired_items(&remote);
            insert_missing_from(&mut local_pairs, base, |pair| local_unknown.contains(pair));
            insert_missing_from(&mut remote_pairs, base, |pair| {
                remote_unknown.contains(pair)
            });
            let outcome = merge(base, &local_pairs, &remote_pairs, preferred);
            (outcome.merged, outcome.conflicts)
        }
    };
    let local_target = side_target(&local, &merged, &local_unknown);
    let remote_target = side_target(&remote, &merged, &remote_unknown);
    SyncPlan {
        merged,
        local_target,
        remote_target,
        conflicts,
    }
}

fn paired_items<K>(items: &[SideItem<K>]) -> Vec<PairKey> {
    items
        .iter()
        .filter_map(SideItem::paired)
        .unique()
        .cloned()
        .collect()
}

/// Removes the previous counterparts of remapped keys.
///
/// If a key of a pair of the base is now paired with a different key, e.g.
/// after it has been remapped manually, its previous counterpart would be
/// kept as an unpaired item next to the new counterpart. Such unpaired items
/// are removed, unless their keys are paired otherwise.
fn remove_superseded_items<L, R>(
    base: &[PairKey],
    local: &mut Vec<SideItem<L>>,
    remote: &mut Vec<SideItem<R>>,
) where
    L: SideKey,
    R: SideKey,
{
    let current = local
        .iter()
        .filter_map(SideItem::paired)
        .chain(remote.iter().filter_map(SideItem::paired))
        .collect::<HashSet<_>>();
    let paired_keys = |side| {
        current
            .iter()
            .map(|pair| pair.key(side))
            .collect::<HashSet<_>>()
    };
    let paired_locals = paired_keys(Side::Local);
    let paired_remotes = paired_keys(Side::Remote);
    let mut superseded_locals = HashSet::new();
    let mut superseded_remotes = HashSet::new();
    for pair in base.iter().filter(|pair| !current.contains(pair)) {
        let local_paired = paired_locals.contains(pair.local.as_str());
        let remote_paired = paired_remotes.contains(pair.remote.as_str());
        if local_paired && !remote_paired {
            superseded_remotes.insert(pair.remote.clone());
        }
        if remote_paired && !local_paired {
            superseded_locals.insert(pair.local.clone());
        }
    }
    remove_unpaired(local, &superseded_locals);
    remove_unpaired(remote, &superseded_remotes);
}

fn remove_unpaired<K: SideKey>(items: &mut Vec<SideItem<K>>, keys: &HashSet<String>) {
    if keys.is_empty() {
        return;
    }
    items.retain(|item| {
        !matches!(item, SideItem::Unpaired(key)
            if key.pair_key().is_some_and(|key| keys.contains(key)))
    });
}

/// Prevents removals of pairs of the base that the user did not cause.
///
/// A pair of the base might no longer be paired on a side although its item
/// is still present, e.g. if the mapping is ignored now. Such items are
/// considered as kept, unless their keys are paired differently by now.
fn protect_base_pairs<L, R>(base: &[PairKey], local: &mut [SideItem<L>], remote: &mut [SideItem<R>])
where
    L: SideKey,
    R: SideKey,
{
    let mut paired_by_local = HashMap::<&str, Vec<&PairKey>>::new();
    let mut paired_by_remote = HashMap::<&str, Vec<&PairKey>>::new();
    for pair in local
        .iter()
        .filter_map(SideItem::paired)
        .chain(remote.iter().filter_map(SideItem::paired))
    {
        paired_by_local.entry(&pair.local).or_default().push(pair);
        paired_by_remote.entry(&pair.remote).or_default().push(pair);
    }
    let is_repaired_by = |paired: &HashMap<&str, Vec<&PairKey>>, key: &str, pair: &PairKey| {
        paired
            .get(key)
            .is_some_and(|others| others.iter().any(|other| *other != pair))
    };
    // The first base pair of a key wins.
    let mut protected_by_local = HashMap::<&str, &PairKey>::new();
    let mut protected_by_remote = HashMap::<&str, &PairKey>::new();
    for pair in base.iter().filter(|pair| {
        !is_repaired_by(&paired_by_local, &pair.local, pair)
            && !is_repaired_by(&paired_by_remote, &pair.remote, pair)
    }) {
        protected_by_local.entry(&pair.local).or_insert(pair);
        protected_by_remote.entry(&pair.remote).or_insert(pair);
    }
    pair_unpaired(local, &protected_by_local);
    pair_unpaired(remote, &protected_by_remote);
}

fn pair_unpaired<K: SideKey>(items: &mut [SideItem<K>], pairs: &HashMap<&str, &PairKey>) {
    for item in items {
        if let SideItem::Unpaired(key) = item
            && let Some(pair) = key.pair_key().and_then(|key| pairs.get(key))
        {
            *item = SideItem::Paired((*pair).clone());
        }
    }
}

/// Pairs of the base that are missing on a side and might be hidden by
/// unknown items.
///
/// An unknown item might only hide a missing pair that was located between
/// the same neighbors in the base, i.e. between the nearest preceding and
/// following items that are present on that side and in the base. Which of
/// multiple missing pairs in such a gap is hidden is unknown, so all of
/// them are protected. Missing pairs elsewhere have been removed.
fn unknown_pairs<K: SideKey>(
    base: &[PairKey],
    items: &[SideItem<K>],
    side: Side,
) -> HashSet<PairKey> {
    fn item_key<K: SideKey>(item: &SideItem<K>, side: Side) -> Option<&str> {
        match item {
            SideItem::Paired(pair) => Some(pair.key(side)),
            SideItem::Unpaired(key) | SideItem::Unknown(key) => key.pair_key(),
        }
    }

    if !items
        .iter()
        .any(|item| matches!(item, SideItem::Unknown(_)))
    {
        return HashSet::new();
    }
    let mut base_positions = HashMap::<&str, usize>::new();
    for (position, pair) in base.iter().enumerate() {
        // The first position of a key wins.
        base_positions.entry(pair.key(side)).or_insert(position);
    }
    let present = items
        .iter()
        .filter_map(|item| item_key(item, side))
        .collect::<HashSet<_>>();
    // Positions in the base of the items that are present in the base.
    let positions = items
        .iter()
        .map(|item| {
            item_key(item, side)
                .filter(|_| !matches!(item, SideItem::Unknown(_)))
                .and_then(|key| base_positions.get(key).copied())
        })
        .collect::<Vec<_>>();
    let mut unknown = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        if !matches!(item, SideItem::Unknown(_)) {
            continue;
        }
        let previous = positions[..index]
            .iter()
            .rev()
            .find_map(|position| *position);
        let next = positions[index + 1..].iter().find_map(|position| *position);
        let gap = match (previous, next) {
            // The neighbors might have been reordered.
            (Some(previous), Some(next)) => previous.min(next) + 1..previous.max(next),
            (Some(previous), None) => previous + 1..base.len(),
            (None, Some(next)) => 0..next,
            (None, None) => 0..base.len(),
        };
        unknown.extend(
            base.get(gap)
                .unwrap_or_default()
                .iter()
                .filter(|pair| !present.contains(pair.key(side)))
                .cloned(),
        );
    }
    unknown
}

/// Composes the target of a side from the merged pairs and its other items.
///
/// Pairs that are only considered as present on that side are omitted.
fn side_target<K>(
    current: &[SideItem<K>],
    merged: &[PairKey],
    unknown: &HashSet<PairKey>,
) -> Vec<SideItem<K>>
where
    K: Clone + Eq + Hash,
{
    let merged_set = merged.iter().collect::<HashSet<_>>();
    // Other items, grouped by their nearest predecessor that remains.
    let mut leading = Vec::new();
    let mut anchored = HashMap::<&PairKey, Vec<&SideItem<K>>>::new();
    let mut anchor = None;
    let mut seen = HashSet::new();
    for item in current {
        if !seen.insert(item) {
            continue;
        }
        match item {
            SideItem::Paired(pair) => {
                if merged_set.contains(pair) {
                    anchor = Some(pair);
                }
            }
            SideItem::Unpaired(_) | SideItem::Unknown(_) => {
                if let Some(anchor) = anchor {
                    anchored.entry(anchor).or_default().push(item);
                } else {
                    leading.push(item);
                }
            }
        }
    }
    let mut target = Vec::with_capacity(merged.len() + seen.len());
    target.extend(leading.into_iter().cloned());
    for pair in merged {
        if !unknown.contains(pair) {
            target.push(SideItem::Paired(pair.clone()));
        }
        if let Some(items) = anchored.get(pair) {
            target.extend(items.iter().copied().cloned());
        }
    }
    target
}

#[cfg(test)]
mod tests {
    use super::*;

    type Item = SideItem<String>;

    fn pair(c: char) -> PairKey {
        PairKey {
            local: c.to_string(),
            remote: c.to_string(),
        }
    }

    /// Uppercase letters are paired, lowercase are unpaired, digits are unknown.
    fn items(s: &str) -> Vec<Item> {
        s.chars()
            .map(|c| {
                if c.is_uppercase() {
                    SideItem::Paired(pair(c))
                } else if c.is_ascii_digit() {
                    SideItem::Unknown(c.to_string())
                } else {
                    SideItem::Unpaired(c.to_string())
                }
            })
            .collect()
    }

    fn render(items: &[Item]) -> String {
        items
            .iter()
            .map(|item| match item {
                SideItem::Paired(pair) => pair.local.as_str(),
                SideItem::Unpaired(key) | SideItem::Unknown(key) => key.as_str(),
            })
            .collect()
    }

    fn base(base: &str) -> Vec<PairKey> {
        base.chars().map(pair).collect()
    }

    fn sync(
        base_pairs: Option<&str>,
        local: &str,
        remote: &str,
        initial: InitialSync,
    ) -> (String, String) {
        let base_pairs = base_pairs.map(base);
        let plan = plan_sync(
            base_pairs.as_deref(),
            items(local),
            items(remote),
            initial,
            Side::Local,
        );
        (render(&plan.local_target), render(&plan.remote_target))
    }

    #[test]
    fn unpaired_items_stay_after_their_anchor() {
        assert_eq!(
            sync(Some("ABC"), "xAyBC", "ABzC", InitialSync::Union),
            ("xAyBC".into(), "ABzC".into())
        );
        // Remote reorders, local keeps the unpaired items after their anchors.
        assert_eq!(
            sync(Some("ABC"), "xAyBC", "CBzA", InitialSync::Union),
            ("xCBAy".into(), "CBzA".into())
        );
    }

    #[test]
    fn anchor_removed() {
        // "B" is removed remotely, the unpaired "y" moves to the previous anchor "A".
        assert_eq!(
            sync(Some("ABC"), "AByC", "AC", InitialSync::Union),
            ("AyC".into(), "AC".into())
        );
    }

    #[test]
    fn additions_are_propagated() {
        assert_eq!(
            sync(Some("AB"), "AXB", "ABY", InitialSync::Union),
            ("AXBY".into(), "AXBY".into())
        );
    }

    #[test]
    fn initial_sync() {
        assert_eq!(
            sync(None, "ABx", "BCy", InitialSync::Local),
            ("ABx".into(), "ABy".into())
        );
        assert_eq!(
            sync(None, "ABx", "BCy", InitialSync::Remote),
            ("BxC".into(), "BCy".into())
        );
        assert_eq!(
            sync(None, "ABx", "BCy", InitialSync::Union),
            ("ABxC".into(), "ABCy".into())
        );
    }

    #[test]
    fn unpaired_but_present_items_are_kept() {
        // "B" is still present remotely, but no longer paired.
        let plan = plan_sync(
            Some(&base("AB")),
            items("AB"),
            vec![SideItem::Paired(pair('A')), SideItem::Unpaired("B".into())],
            InitialSync::Union,
            Side::Local,
        );
        assert_eq!(plan.merged, base("AB"));
        assert_eq!(plan.local_target, items("AB"));
        assert_eq!(plan.remote_target, items("AB"));
    }

    #[test]
    fn pairs_hidden_by_unknown_items_are_kept() {
        // "B" became unavailable remotely.
        let plan = plan_sync(
            Some(&base("ABC")),
            items("ABC"),
            items("A1C"),
            InitialSync::Union,
            Side::Local,
        );
        assert_eq!(plan.merged, base("ABC"));
        assert_eq!(render(&plan.local_target), "ABC");
        assert_eq!(plan.remote_target, items("A1C"));
        // Removals without unknown items are propagated.
        assert_eq!(
            sync(Some("AB"), "AB", "A", InitialSync::Union),
            ("A".into(), "A".into())
        );
        // Local removals are still propagated.
        assert_eq!(
            sync(Some("ABC"), "AC", "A1C", InitialSync::Union),
            ("AC".into(), "A1C".into())
        );
    }

    #[test]
    fn only_pairs_next_to_unknown_items_are_kept() {
        // "C" became unavailable remotely, "E" and "F" have been removed.
        let plan = plan_sync(
            Some(&base("ABCDEF")),
            items("ABCDEF"),
            items("AB1D"),
            InitialSync::Union,
            Side::Local,
        );
        assert_eq!(plan.merged, base("ABCD"));
        assert_eq!(render(&plan.local_target), "ABCD");
        assert_eq!(plan.remote_target, items("AB1D"));
        // Unknown items at the start and the end.
        assert_eq!(
            sync(Some("ABCDE"), "ABCDE", "1C2", InitialSync::Union),
            ("ABCDE".into(), "1C2".into())
        );
        // Reordered neighbors.
        assert_eq!(
            sync(Some("ABCDE"), "ABCDE", "D1A", InitialSync::Union),
            ("DABC".into(), "D1A".into())
        );
        // A new unknown item between adjacent pairs hides nothing.
        assert_eq!(
            sync(Some("ABC"), "ABC", "A1B", InitialSync::Union),
            ("AB".into(), "A1B".into())
        );
    }

    #[test]
    fn previous_counterparts_of_remapped_keys_are_removed() {
        // "a" has been remapped from the remote "a" to "c".
        let remapped = PairKey {
            local: "a".into(),
            remote: "c".into(),
        };
        let plan = plan_sync(
            Some(&[pair('a'), pair('b')]),
            vec![Item::Paired(remapped.clone()), SideItem::Paired(pair('b'))],
            vec![Item::Unpaired("a".into()), Item::Paired(pair('b'))],
            InitialSync::Union,
            Side::Local,
        );
        assert_eq!(plan.merged, [remapped.clone(), pair('b')]);
        assert_eq!(
            plan.remote_target,
            [SideItem::Paired(remapped), SideItem::Paired(pair('b'))]
        );
    }
}
