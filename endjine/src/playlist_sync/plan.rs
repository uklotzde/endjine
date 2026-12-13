// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Planning of a bidirectional synchronization.

use std::{collections::HashSet, hash::Hash};

use super::merge::{MergeConflict, Side, merge};

/// An item of a playlist on one side of a synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SideItem<P, K> {
    /// An item with a counterpart on the other side, identified by the pair.
    Paired(P),

    /// An item without a counterpart on the other side.
    ///
    /// Remains on its side and is not propagated.
    Unpaired(K),
}

impl<P, K> SideItem<P, K> {
    #[must_use]
    pub const fn paired(&self) -> Option<&P> {
        match self {
            Self::Paired(pair) => Some(pair),
            Self::Unpaired(_) => None,
        }
    }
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
pub struct SyncPlan<P, L, R> {
    /// The merged sequence of pairs, i.e. the new common base.
    pub merged: Vec<P>,

    /// The new contents of the local playlist.
    pub local_target: Vec<SideItem<P, L>>,

    /// The new contents of the remote playlist.
    pub remote_target: Vec<SideItem<P, R>>,

    /// Conflicts that have been resolved automatically.
    pub conflicts: Vec<MergeConflict<P>>,
}

/// Plans a bidirectional synchronization.
///
/// Paired items are merged relative to the common `base` of the previous
/// synchronization. Without a base, `initial` decides how both sides are
/// combined. Unpaired items stay on their side after their nearest paired
/// predecessor.
///
/// Both sides must not contain duplicate items, duplicates are ignored.
#[must_use]
pub fn plan_sync<P, L, R>(
    base: Option<&[P]>,
    local: &[SideItem<P, L>],
    remote: &[SideItem<P, R>],
    initial: InitialSync,
    preferred: Side,
) -> SyncPlan<P, L, R>
where
    P: Clone + Eq + Hash,
    L: Clone + Eq + Hash,
    R: Clone + Eq + Hash,
{
    let local_pairs = paired_items(local);
    let remote_pairs = paired_items(remote);
    let (merged, conflicts) = if let Some(base) = base {
        let outcome = merge(base, &local_pairs, &remote_pairs, preferred);
        (outcome.merged, outcome.conflicts)
    } else {
        match initial {
            InitialSync::Local => (local_pairs, Vec::new()),
            InitialSync::Remote => (remote_pairs, Vec::new()),
            InitialSync::Union => {
                let outcome = merge(&[], &local_pairs, &remote_pairs, preferred);
                (outcome.merged, outcome.conflicts)
            }
        }
    };
    let local_target = side_target(local, &merged);
    let remote_target = side_target(remote, &merged);
    SyncPlan {
        merged,
        local_target,
        remote_target,
        conflicts,
    }
}

fn paired_items<P, K>(items: &[SideItem<P, K>]) -> Vec<P>
where
    P: Clone + Eq + Hash,
{
    let mut seen = HashSet::new();
    items
        .iter()
        .filter_map(SideItem::paired)
        .filter(|pair| seen.insert(*pair))
        .cloned()
        .collect()
}

/// Composes the target of a side from the merged pairs and its unpaired items.
fn side_target<P, K>(current: &[SideItem<P, K>], merged: &[P]) -> Vec<SideItem<P, K>>
where
    P: Clone + Eq + Hash,
    K: Clone + Eq + Hash,
{
    let merged_set = merged.iter().collect::<HashSet<_>>();
    // Unpaired items, grouped by their nearest predecessor that remains.
    let mut leading = Vec::new();
    let mut anchored = Vec::<(&P, Vec<&K>)>::new();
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
            SideItem::Unpaired(key) => {
                if let Some(anchor) = anchor {
                    match anchored.last_mut() {
                        Some((last_anchor, keys)) if *last_anchor == anchor => keys.push(key),
                        _ => anchored.push((anchor, vec![key])),
                    }
                } else {
                    leading.push(key);
                }
            }
        }
    }
    let mut target = Vec::with_capacity(merged.len() + seen.len());
    target.extend(leading.into_iter().cloned().map(SideItem::Unpaired));
    for pair in merged {
        target.push(SideItem::Paired(pair.clone()));
        if let Some((_, keys)) = anchored.iter().find(|(anchor, _)| *anchor == pair) {
            target.extend(keys.iter().copied().cloned().map(SideItem::Unpaired));
        }
    }
    target
}

#[cfg(test)]
mod tests {
    use super::*;

    type Item = SideItem<char, char>;

    /// Uppercase letters are paired, lowercase are unpaired.
    fn items(s: &str) -> Vec<Item> {
        s.chars()
            .map(|c| {
                if c.is_uppercase() {
                    SideItem::Paired(c)
                } else {
                    SideItem::Unpaired(c)
                }
            })
            .collect()
    }

    fn render(items: &[Item]) -> String {
        items
            .iter()
            .map(|item| match item {
                SideItem::Paired(c) | SideItem::Unpaired(c) => *c,
            })
            .collect()
    }

    fn sync(
        base: Option<&str>,
        local: &str,
        remote: &str,
        initial: InitialSync,
    ) -> (String, String) {
        let base = base.map(|base| base.chars().collect::<Vec<_>>());
        let plan = plan_sync(
            base.as_deref(),
            &items(local),
            &items(remote),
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
}
