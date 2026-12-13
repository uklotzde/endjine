// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Persistent mappings between local and remote tracks and the state
//! of a synchronized playlist.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Identifies a paired track by both its local and remote key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PairKey {
    pub local: String,
    pub remote: String,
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

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,

    pub status: MappingStatus,

    /// Score of an automatic match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

impl Mapping {
    /// The pair of a non-ignored mapping.
    #[must_use]
    pub fn pair(&self) -> Option<PairKey> {
        if self.status == MappingStatus::Ignored {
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
struct MappingStoreFile {
    version: u32,
    mappings: Vec<Mapping>,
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
        let Some(file) = read_json_file::<MappingStoreFile>(path)? else {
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
            mappings: self.mappings.clone(),
        };
        write_json_file(path, &file)?;
        self.modified = false;
        Ok(())
    }

    #[must_use]
    pub const fn is_modified(&self) -> bool {
        self.modified
    }

    #[must_use]
    pub fn mappings(&self) -> &[Mapping] {
        &self.mappings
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

    /// Adds an automatic mapping if neither key is mapped yet.
    ///
    /// Returns `false` if one of the keys is already mapped.
    pub fn insert_auto(&mut self, local: &str, remote: &str, score: f64) -> bool {
        if self.by_local.contains_key(local) || self.by_remote.contains_key(remote) {
            return false;
        }
        self.insert(Mapping {
            local: Some(local.to_owned()),
            remote: Some(remote.to_owned()),
            status: MappingStatus::Auto,
            score: Some(score),
        });
        true
    }

    /// Maps two tracks manually.
    ///
    /// Replaces all existing mappings of both keys.
    pub fn set_manual(&mut self, local: &str, remote: &str) {
        self.remove_local(local);
        self.remove_remote(remote);
        self.insert(Mapping {
            local: Some(local.to_owned()),
            remote: Some(remote.to_owned()),
            status: MappingStatus::Manual,
            score: None,
        });
    }

    /// Ignores a local track.
    ///
    /// Replaces an existing mapping.
    pub fn ignore_local(&mut self, local: &str) {
        self.remove_local(local);
        self.insert(Mapping {
            local: Some(local.to_owned()),
            remote: None,
            status: MappingStatus::Ignored,
            score: None,
        });
    }

    /// Ignores a remote track.
    ///
    /// Replaces an existing mapping.
    pub fn ignore_remote(&mut self, remote: &str) {
        self.remove_remote(remote);
        self.insert(Mapping {
            local: None,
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
        self.mappings.remove(index);
        self.rebuild_index();
        self.modified = true;
    }

    fn rebuild_index(&mut self) {
        self.by_local.clear();
        self.by_remote.clear();
        for (index, mapping) in self.mappings.iter().enumerate() {
            if let Some(local) = &mapping.local {
                self.by_local.insert(local.clone(), index);
            }
            if let Some(remote) = &mapping.remote {
                self.by_remote.insert(remote.clone(), index);
            }
        }
    }
}

const SYNC_STATE_VERSION: u32 = 1;

/// State of a synchronized playlist after the last successful synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    pub version: u32,

    /// Identifies the local playlist.
    pub local_playlist: String,

    /// Identifies the remote playlist.
    pub remote_playlist: String,

    /// Version of the remote playlist, if supported by the remote service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_version: Option<String>,

    /// The common sequence of paired tracks.
    pub base: Vec<PairKey>,
}

impl SyncState {
    #[must_use]
    pub const fn new(
        local_playlist: String,
        remote_playlist: String,
        remote_version: Option<String>,
        base: Vec<PairKey>,
    ) -> Self {
        Self {
            version: SYNC_STATE_VERSION,
            local_playlist,
            remote_playlist,
            remote_version,
            base,
        }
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

    /// Saves the state atomically into a file.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_json_file(path, self)
    }
}

/// Reads a JSON file.
///
/// Returns `Ok(None)` if the file doesn't exist.
pub(crate) fn read_json_file<T: DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("read file \"{}\"", path.display()));
        }
    };
    serde_json::from_slice(&contents)
        .map(Some)
        .with_context(|| format!("parse file \"{}\"", path.display()))
}

/// Writes a JSON file atomically by replacing it with a temporary file.
///
/// Creates missing parent directories.
pub(crate) fn write_json_file<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    write_file_atomically(path, &serde_json::to_vec_pretty(value)?)
}

/// Writes a file atomically by replacing it with a temporary file.
///
/// Creates missing parent directories.
pub(crate) fn write_file_atomically(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create directory \"{}\"", parent.display()))?;
    }
    let mut temp_path = PathBuf::from(path).into_os_string();
    temp_path.push(".tmp");
    let temp_path = PathBuf::from(temp_path);
    fs::write(&temp_path, contents)
        .with_context(|| format!("write file \"{}\"", temp_path.display()))?;
    fs::rename(&temp_path, path).with_context(|| format!("replace file \"{}\"", path.display()))
}

#[cfg(test)]
mod tests {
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
    fn save_and_load() {
        let dir = std::env::temp_dir().join(format!("endjine-test-{}", std::process::id()));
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
        fs::remove_dir_all(dir).unwrap();
    }
}
