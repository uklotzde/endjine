// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Persistent mappings between local and remote tracks and the state
//! of a synchronized playlist.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::json_file::{read_json_file, write_json_file};

use super::{CurrentKey, LocalLibrary, LocalTrack, Side};

/// Identifies a paired track by both its local and remote key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PairKey {
    pub local: String,
    pub remote: String,
}

impl PairKey {
    /// The key of one side.
    #[must_use]
    pub fn key(&self, side: Side) -> &str {
        match side {
            Side::Local => &self.local,
            Side::Remote => &self.remote,
        }
    }
}

/// How a mapping has been established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MappingStatus {
    /// Matched automatically, might be overridden manually.
    Auto,

    /// Defined manually, never overridden automatically.
    Manual,

    /// The track should not be synchronized.
    ///
    /// Only one of the keys is defined.
    Ignored,
}

/// A mapping between a local and a remote track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mapping {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,

    /// Identifies the local track after its key has changed.
    ///
    /// The key changes when the file of the track is relocated. Unknown
    /// until the mapping has been compared with the library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_ref: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,

    pub status: MappingStatus,

    /// Score of an automatic match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

impl Mapping {
    /// Checks if the track should not be synchronized.
    #[must_use]
    pub const fn is_ignored(&self) -> bool {
        match self.status {
            MappingStatus::Ignored => true,
            MappingStatus::Auto | MappingStatus::Manual => false,
        }
    }

    /// The pair of a non-ignored mapping.
    #[must_use]
    pub fn pair(&self) -> Option<PairKey> {
        if self.is_ignored() {
            return None;
        }
        Some(PairKey {
            local: self.local.clone()?,
            remote: self.remote.clone()?,
        })
    }
}

const MAPPING_STORE_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct MappingStoreFile<M> {
    version: u32,
    mappings: M,
}

/// One-to-one mappings between local and remote tracks.
///
/// Shared by all synchronized playlists with the same remote service.
#[derive(Debug, Clone, Default)]
pub struct MappingStore {
    mappings: Vec<Mapping>,
    by_local: HashMap<String, usize>,
    by_remote: HashMap<String, usize>,
    modified: bool,
}

impl MappingStore {
    /// Loads the mappings from a file.
    ///
    /// Returns an empty store if the file doesn't exist.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let Some(file) = read_json_file::<MappingStoreFile<Vec<Mapping>>>(path)? else {
            return Ok(Self::default());
        };
        if file.version != MAPPING_STORE_VERSION {
            bail!("unsupported mapping file version {}", file.version);
        }
        let mut store = Self::default();
        for mapping in file.mappings {
            if mapping.local.is_none() && mapping.remote.is_none() {
                continue;
            }
            store.insert(mapping);
        }
        store.modified = false;
        Ok(store)
    }

    /// Saves the mappings atomically into a file.
    pub fn save(&mut self, path: &Path) -> anyhow::Result<()> {
        let file = MappingStoreFile {
            version: MAPPING_STORE_VERSION,
            mappings: self.mappings.as_slice(),
        };
        write_json_file(path, &file)?;
        self.modified = false;
        Ok(())
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn is_modified(&self) -> bool {
        self.modified
    }

    /// Saves the mappings if they have been modified.
    pub fn save_if_modified(&mut self, path: &Path) -> anyhow::Result<()> {
        if !self.modified {
            return Ok(());
        }
        self.save(path).context("save mappings")?;
        log::info!("Stored mappings in \"{path}\"", path = path.display());
        Ok(())
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn mappings(&self) -> &[Mapping] {
        &self.mappings
    }

    /// Checks if any track of a pair should not be synchronized.
    #[must_use]
    pub(crate) fn is_pair_ignored(&self, pair: &PairKey) -> bool {
        let PairKey { local, remote } = pair;
        self.find_by_local(local)
            .into_iter()
            .chain(self.find_by_remote(remote))
            .any(Mapping::is_ignored)
    }

    #[must_use]
    pub fn find_by_local(&self, local: &str) -> Option<&Mapping> {
        self.by_local.get(local).map(|&index| &self.mappings[index])
    }

    #[must_use]
    pub fn find_by_remote(&self, remote: &str) -> Option<&Mapping> {
        self.by_remote
            .get(remote)
            .map(|&index| &self.mappings[index])
    }

    /// Updates the keys of local tracks that have changed, e.g. after relocating files.
    ///
    /// The tracks are identified by their reference, which is stored for all
    /// mapped tracks that are found by their key. An outdated mapping is removed
    /// if the new key of its track has already been mapped again, or if its track
    /// no longer exists and another mapped track has taken over the key.
    pub(crate) fn update_local_tracks(&mut self, library: &LocalLibrary) {
        let keys_by_ref = library.keys_by_ref();
        let current_key = |mapping: &Mapping| {
            let local = mapping.local.as_deref()?;
            Some(keys_by_ref.current_key(local, mapping.local_ref.as_deref()))
        };
        // Mappings with an up to date key take precedence.
        let mut seen_keys = self
            .mappings
            .iter()
            .filter(|mapping| current_key(mapping) == Some(CurrentKey::Unchanged))
            .filter_map(|mapping| mapping.local.clone())
            .collect::<HashSet<_>>();
        let mut modified = self.modified;
        let mut updated = Self::default();
        for mut mapping in std::mem::take(&mut self.mappings) {
            let old_key = mapping.local.as_deref().unwrap_or_default();
            let is_outdated = match current_key(&mapping) {
                Some(CurrentKey::Changed(key)) => !seen_keys.insert(key.to_owned()),
                // Replaced when inserting the other mapping if that follows later.
                Some(CurrentKey::Orphaned) => seen_keys.contains(old_key),
                Some(CurrentKey::Unchanged) | None => false,
            };
            if is_outdated {
                log::info!("Removed the outdated mapping of local track \"{old_key}\"");
                modified = true;
                continue;
            }
            if let Some(CurrentKey::Changed(key)) = current_key(&mapping) {
                log::info!("Mapped local track \"{old_key}\" has been relocated to \"{key}\"");
                mapping.local = Some(key.to_owned());
                modified = true;
            } else if let Some(track_ref) = library.track_ref(old_key) {
                let local_ref = Some(LocalTrack::ref_key(&track_ref));
                if mapping.local_ref != local_ref {
                    mapping.local_ref = local_ref;
                    modified = true;
                }
            }
            updated.insert(mapping);
        }
        updated.modified = modified;
        *self = updated;
    }

    /// Adds an automatic mapping if neither key is mapped yet.
    ///
    /// Returns `false` if one of the keys is already mapped.
    pub fn insert_auto(&mut self, local: &str, remote: &str, score: f64) -> bool {
        if self.by_local.contains_key(local) || self.by_remote.contains_key(remote) {
            return false;
        }
        self.insert(Mapping {
            local: Some(local.to_owned()),
            local_ref: None,
            remote: Some(remote.to_owned()),
            status: MappingStatus::Auto,
            score: Some(score),
        });
        true
    }

    /// Removes an outdated automatic mapping of a remote track.
    ///
    /// The mapping is outdated if the local track no longer exists, e.g.
    /// after its file has been relocated. It would prevent pairing the remote
    /// track again. Manual mappings are kept.
    ///
    /// Returns `true` if the mapping has been removed.
    pub(crate) fn remove_outdated_auto(
        &mut self,
        remote: &str,
        local_exists: impl FnOnce(&str) -> bool,
    ) -> bool {
        let is_outdated = self.find_by_remote(remote).is_some_and(|mapping| {
            mapping.status == MappingStatus::Auto
                && mapping
                    .local
                    .as_deref()
                    .is_some_and(|local| !local_exists(local))
        });
        is_outdated && self.remove_remote(remote)
    }

    /// Maps two tracks manually.
    ///
    /// Replaces all existing mappings of both keys.
    pub fn set_manual(&mut self, local: &str, remote: &str) {
        self.insert(Mapping {
            local: Some(local.to_owned()),
            local_ref: None,
            remote: Some(remote.to_owned()),
            status: MappingStatus::Manual,
            score: None,
        });
    }

    /// Ignores a local track.
    ///
    /// Replaces an existing mapping.
    pub fn ignore_local(&mut self, local: &str) {
        self.insert(Mapping {
            local: Some(local.to_owned()),
            local_ref: None,
            remote: None,
            status: MappingStatus::Ignored,
            score: None,
        });
    }

    /// Ignores a remote track.
    ///
    /// Replaces an existing mapping.
    pub fn ignore_remote(&mut self, remote: &str) {
        self.insert(Mapping {
            local: None,
            local_ref: None,
            remote: Some(remote.to_owned()),
            status: MappingStatus::Ignored,
            score: None,
        });
    }

    /// Removes the mapping of a local track.
    ///
    /// Returns `true` if a mapping has been removed.
    pub fn remove_local(&mut self, local: &str) -> bool {
        let Some(index) = self.by_local.get(local).copied() else {
            return false;
        };
        self.remove_at(index);
        true
    }

    /// Removes the mapping of a remote track.
    ///
    /// Returns `true` if a mapping has been removed.
    pub fn remove_remote(&mut self, remote: &str) -> bool {
        let Some(index) = self.by_remote.get(remote).copied() else {
            return false;
        };
        self.remove_at(index);
        true
    }

    fn insert(&mut self, mapping: Mapping) {
        // Enforce one-to-one mappings.
        if let Some(local) = &mapping.local {
            self.remove_local(local);
        }
        if let Some(remote) = &mapping.remote {
            self.remove_remote(remote);
        }
        let index = self.mappings.len();
        if let Some(local) = &mapping.local {
            self.by_local.insert(local.clone(), index);
        }
        if let Some(remote) = &mapping.remote {
            self.by_remote.insert(remote.clone(), index);
        }
        self.mappings.push(mapping);
        self.modified = true;
    }

    fn remove_at(&mut self, index: usize) {
        let mapping = self.mappings.remove(index);
        if let Some(local) = &mapping.local {
            self.by_local.remove(local);
        }
        if let Some(remote) = &mapping.remote {
            self.by_remote.remove(remote);
        }
        // Preserve the order of the stored mappings.
        for other in self
            .by_local
            .values_mut()
            .chain(self.by_remote.values_mut())
        {
            if *other > index {
                *other -= 1;
            }
        }
        self.modified = true;
    }
}

const SYNC_STATE_VERSION: u32 = 1;

/// State of a synchronized playlist after the last successful synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    pub version: u32,

    /// UUID of the database with the local playlist.
    ///
    /// Missing in files of previous versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_database: Option<String>,

    /// Identifies the local playlist within the database.
    pub local_playlist: String,

    /// Identifies the remote playlist.
    pub remote_playlist: String,

    /// Version of the remote playlist, if supported by the remote service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_version: Option<String>,

    /// The common sequence of paired tracks.
    pub base: Vec<PairKey>,

    /// References of the local tracks in `base` by their key.
    ///
    /// The key changes when the file of a track is relocated.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub local_refs: BTreeMap<String, String>,
}

impl SyncState {
    #[must_use]
    pub const fn new(
        local_database: String,
        local_playlist: String,
        remote_playlist: String,
        remote_version: Option<String>,
        base: Vec<PairKey>,
    ) -> Self {
        Self {
            version: SYNC_STATE_VERSION,
            local_database: Some(local_database),
            local_playlist,
            remote_playlist,
            remote_version,
            base,
            local_refs: BTreeMap::new(),
        }
    }

    /// Stores the references of the local tracks in the base.
    #[must_use]
    pub(crate) fn with_local_refs(mut self, library: &LocalLibrary) -> Self {
        self.local_refs = self
            .base
            .iter()
            .filter_map(|pair| {
                let track_ref = library.track_ref(&pair.local)?;
                Some((pair.local.clone(), LocalTrack::ref_key(&track_ref)))
            })
            .collect();
        self
    }

    /// Loads the state from a file.
    ///
    /// Returns `Ok(None)` if the file doesn't exist.
    pub fn load(path: &Path) -> anyhow::Result<Option<Self>> {
        let Some(state) = read_json_file::<Self>(path)? else {
            return Ok(None);
        };
        if state.version != SYNC_STATE_VERSION {
            bail!("unsupported sync state file version {}", state.version);
        }
        Ok(Some(state))
    }

    /// Ensures that the state belongs to the given playlists.
    ///
    /// Otherwise all tracks that are missing in an unrelated playlist would
    /// be considered as removed.
    pub fn ensure_playlists(
        &self,
        local_database: &str,
        local_playlist: &str,
        remote_playlist: &str,
    ) -> anyhow::Result<()> {
        if let Some(state_database) = &self.local_database {
            ensure!(
                state_database == local_database,
                "the sync state belongs to the database {state_database} instead of {local_database}, please use a separate state file for each database"
            );
        }
        ensure!(
            self.local_playlist == local_playlist && self.remote_playlist == remote_playlist,
            "the sync state belongs to the playlists \"{}\" and \"{}\"",
            self.local_playlist,
            self.remote_playlist
        );
        Ok(())
    }

    /// Saves the state atomically into a file.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_json_file(path, self)
    }
}

#[cfg(test)]
mod tests {
    use crate::{DbUuid, OriginTrackRef, TrackId};

    use super::*;

    #[test]
    fn mappings_are_one_to_one() {
        let mut store = MappingStore::default();
        assert!(store.insert_auto("l1", "r1", 0.9));
        assert!(!store.insert_auto("l1", "r2", 0.9));
        assert!(!store.insert_auto("l2", "r1", 0.9));
        store.set_manual("l2", "r1");
        assert!(store.find_by_local("l1").is_none());
        assert_eq!(
            store.find_by_remote("r1").and_then(Mapping::pair),
            Some(PairKey {
                local: "l2".into(),
                remote: "r1".into()
            })
        );
        store.ignore_local("l2");
        assert!(store.find_by_remote("r1").is_none());
        assert_eq!(
            store.find_by_local("l2").map(|mapping| mapping.status),
            Some(MappingStatus::Ignored)
        );
        assert_eq!(store.mappings().len(), 1);
    }

    #[test]
    fn remove_outdated_auto() {
        let mut store = MappingStore::default();
        store.insert_auto("l1", "r1", 0.9);
        store.set_manual("l2", "r2");
        store.ignore_remote("r3");
        assert!(!store.remove_outdated_auto("r1", |local| local == "l1"));
        for remote in ["r2", "r3", "r4"] {
            assert!(!store.remove_outdated_auto(remote, |_| false));
        }
        assert_eq!(store.mappings().len(), 3);
        assert!(store.remove_outdated_auto("r1", |_| false));
        assert!(store.find_by_local("l1").is_none());
        assert!(store.find_by_remote("r1").is_none());
    }

    fn library(tracks: &[(i64, &str)]) -> LocalLibrary {
        let tracks = tracks
            .iter()
            .map(|(id, path)| {
                let track_ref = OriginTrackRef {
                    id: TrackId::new(*id),
                    db_uuid: DbUuid::nil(),
                };
                LocalTrack {
                    key: LocalTrack::key(Some(path), None, &track_ref),
                    track_ref,
                    path: Some((*path).to_owned()),
                    title: None,
                    artist: None,
                    album: None,
                    remixer: None,
                    length: None,
                }
            })
            .collect();
        LocalLibrary::new(tracks)
    }

    #[test]
    fn update_local_tracks() {
        let mut store = MappingStore::default();
        store.ignore_local("../a.mp3");
        store.set_manual("../b.mp3", "rb");
        store.set_manual("../missing.mp3", "r");
        store.ignore_remote("ignored");
        let before = library(&[(1, "../a.mp3"), (2, "../b.mp3")]);
        store.update_local_tracks(&before);
        assert_eq!(store.mappings().len(), 4);
        store.modified = false;
        store.update_local_tracks(&before);
        assert!(!store.is_modified());

        // Relocated, even if another track now has the previous path.
        store.update_local_tracks(&library(&[
            (1, "../new/a.mp3"),
            (2, "../a.mp3"),
            (3, "../b.mp3"),
        ]));
        assert!(store.is_modified());
        assert_eq!(store.mappings().len(), 4);
        let status = |store: &MappingStore, local: &str| {
            store.find_by_local(local).map(|mapping| mapping.status)
        };
        let remote = |store: &MappingStore, local: &str| {
            store
                .find_by_local(local)
                .and_then(|mapping| mapping.remote.clone())
        };
        assert_eq!(status(&store, "../new/a.mp3"), Some(MappingStatus::Ignored));
        assert_eq!(remote(&store, "../a.mp3").as_deref(), Some("rb"));
        assert!(store.find_by_local("../b.mp3").is_none());

        // The relocated track has already been mapped again.
        store.set_manual("../c.mp3", "rc");
        store.update_local_tracks(&library(&[(1, "../new/a.mp3"), (2, "../c.mp3")]));
        assert_eq!(remote(&store, "../c.mp3").as_deref(), Some("rc"));
        assert!(store.find_by_remote("rb").is_none());

        // Ambiguous references are ignored.
        store.update_local_tracks(&library(&[(1, "../x.mp3"), (1, "../y.mp3")]));
        assert!(store.find_by_local("../new/a.mp3").is_some());
    }

    #[test]
    fn relocated_track_replaces_deleted_track() {
        for is_deleted_first in [true, false] {
            let mut store = MappingStore::default();
            let (deleted, relocated) = (("../a.mp3", "ra"), ("../b.mp3", "rb"));
            let (first, second) = if is_deleted_first {
                (deleted, relocated)
            } else {
                (relocated, deleted)
            };
            store.set_manual(first.0, first.1);
            store.set_manual(second.0, second.1);
            store.update_local_tracks(&library(&[(1, "../a.mp3"), (2, "../b.mp3")]));

            // The first track has been deleted before moving the file of the second track.
            store.update_local_tracks(&library(&[(2, "../a.mp3")]));
            assert_eq!(
                store
                    .mappings()
                    .iter()
                    .filter_map(Mapping::pair)
                    .collect::<Vec<_>>(),
                [PairKey {
                    local: "../a.mp3".into(),
                    remote: "rb".into()
                }]
            );

            // A track that has been imported again is still found by its path.
            store.update_local_tracks(&library(&[(3, "../a.mp3")]));
            let mapping = store.find_by_remote("rb").unwrap();
            assert_eq!(mapping.local.as_deref(), Some("../a.mp3"));
            store.update_local_tracks(&library(&[(3, "../c.mp3")]));
            let mapping = store.find_by_remote("rb").unwrap();
            assert_eq!(mapping.local.as_deref(), Some("../c.mp3"));
        }
    }

    #[test]
    fn save_and_load() {
        let dir = crate::test_dir::TestDir::new("state");
        let path = dir.join("nested").join("mappings.json");
        let mut store = MappingStore::default();
        store.insert_auto("l1", "r1", 0.9);
        store.ignore_remote("r2");
        store.save(&path).unwrap();
        assert!(!store.is_modified());
        let loaded = MappingStore::load(&path).unwrap();
        assert_eq!(loaded.mappings(), store.mappings());
        assert!(
            SyncState::load(&dir.join("missing.json"))
                .unwrap()
                .is_none()
        );
    }
}
