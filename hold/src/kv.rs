use std::{cmp::Ordering, collections::{BTreeMap}, ffi::OsStr, fs::{self, File, OpenOptions}, io, path::PathBuf};
use std::path::Path;

use log::warn;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("Provided revision does not have a history entry")]
    NoHistoryEntry,

    #[error("Revision was not marked as a tombstone(version: 0) but it's history entry contained value: None")]
    ErrUnmarkedTombstone,

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

use crate::{DEFAULT_SNAPSHOT_TRIGGER, server::hold::KeyValue, snapshot::{SNAPSHOT_FOLDER, load_latest_snapshot}, wal::WalRecord};

#[derive(Debug)]
pub enum WriteOperation {
    Put(Vec<u8>),
    Delete,
}

#[derive(Debug, Serialize, PartialEq, Deserialize)]
pub struct Entry {
    // Look up mod_revision in history_map
    // INVARIANT: Compaction must not delete history entries that are the
    // most recent version of keys(not deleted)
    created_revision: u64,
    mod_revision: u64,
    version: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct HistoryEntry {
    key: Vec<u8>,
    value: Option<Vec<u8>>,
    prev_rev: Option<u64>,
}

#[derive(Debug)]
pub struct Store {
    // Key -> Current Value, Metadata
    pub map: BTreeMap<Vec<u8>, Entry>,

    // Revision -> Key, Value/None(if deleted)
    /* Right now put/delete are the only write OPs and they can only
     * affect 1 key. So each revision can map to exactly one Entry.
     * If I want transactions/OPs that can effect multiple keys history
     * will have to store a list or something.
     */
    pub history_map: BTreeMap<u64, HistoryEntry>,
    pub revision: u64,
    pub wal_fd: File,
    pub data_dir: PathBuf,
    writes_since_snap: u32,
}

impl Store {
    pub fn new(data_dir: &Path) -> io::Result<Self> {
        // Open the WAL file
        fs::create_dir_all(data_dir)?;
        let wal_files = get_wal_files(data_dir)?;
        let current_wal = OpenOptions::new()
            .append(true)
            .create(true) 
            .open(wal_files.last().unwrap())?;
        // Create the snapshot folder if it doesn't exist
        fs::create_dir_all(data_dir.join("snap"))?;

        // Load latest snapshot if it exists
        let revision: u64;
        let map: BTreeMap<Vec<u8>, Entry>;
        let history_map: BTreeMap<u64, HistoryEntry>;
        match load_latest_snapshot(data_dir)? {
            Some(snapshot) => {
                revision = snapshot.revision;
                map = snapshot.map;
                history_map = snapshot.history_map;
            }
            None => {
                revision = 0;
                map = BTreeMap::new();
                history_map = BTreeMap::new();
            }
        };

        let mut store = Self {
            map,
            history_map,
            revision,
            wal_fd: current_wal,
            data_dir: data_dir.to_path_buf(),
            writes_since_snap: 0,
        };

        store.restore(wal_files)?;

        Ok(store)
    }

    pub fn get(&self, key: Vec<u8>) -> Result<Option<KeyValue>, StoreError> {
        match self.map.get(&key) {
            Some(entry) => {
                if entry.is_tombstone() {
                    Ok(None)
                } else {
                    let Some(value) = self.get_latest(entry.mod_revision)? else {
                        return Err(StoreError::ErrUnmarkedTombstone);
                    };
                    Ok(Some(KeyValue {
                        key,
                        value,
                        created_revision: entry.created_revision,
                        modified_revision: entry.mod_revision,
                        version: entry.version,
                    }))
                }
            },
            None => Ok(None)
        } 
    }

    pub fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<u64, StoreError> {
        let next_revision = self.revision+1;
        self.wal_log(WalRecord::Put { revision: next_revision, key: key.clone(), value: value.clone() })?;
        self.apply(next_revision, WriteOperation::Put(value), key);
        self.revision = next_revision;

        self.writes_since_snap += 1;
        if let Err(e) = self.try_snapshot() {
            warn!("Failed to write snapshot: {}", e);
        }

        Ok(self.revision)
    }

    pub fn delete(&mut self, key: Vec<u8>) -> Result<(u64, Option<KeyValue>), StoreError> {
        // If key does not exist return early
        // IMPORTANT: if something calls apply to delete something and doesn't go through
        // this function it will miss this check and increment the revision
        let Some(kv) = self.get(key.clone())? else {
            return Ok((self.revision, None));
        };

        let next_revision = self.revision+1;
        self.wal_log(WalRecord::Delete { revision: next_revision, key: key.clone() })?;
        self.apply(next_revision, WriteOperation::Delete, key);
        self.revision = next_revision;

        self.writes_since_snap += 1;
        if let Err(e) = self.try_snapshot() {
            warn!("Failed to write snapshot: {}", e);
        }

        Ok((self.revision, Some(kv)))
    }

    /// Do a write operation on the in memory map.
    pub fn apply(&mut self, rev: u64, op: WriteOperation, key: Vec<u8>) {
        match op {
            WriteOperation::Put(value) => {
                let created_revision: u64;
                let version: u64;
                if let Some(v) = self.map.get(&key) && !v.is_tombstone() {
                    created_revision = v.created_revision;
                    version = v.version + 1;
                } else {
                    created_revision = rev;
                    version = 1;
                }

                self.history_map.insert(rev, HistoryEntry { key: key.clone(), value: Some(value), prev_rev: {
                    /* Check if this is a new obj or not
                    *
                    * prev_rev creates a walkable chain of history entries. 
                    * With this the chain will connect through tombstones as well
                    *
                    * API responses that report what the previous version of an
                    * entry was will have to check if the previous version is
                    * actually a tombstone
                    */
                    self.map.get(&key).map(|entry| entry.mod_revision)
                } });

                self.map.insert(key, Entry { 
                    created_revision, 
                    mod_revision: rev, 
                    version,
                });
            },
            WriteOperation::Delete => {
                let Some(prev_entry) = self.map.get(&key) else {
                    return;
                };

                self.history_map.insert(rev, HistoryEntry { key: key.clone(), value: None, prev_rev: Some(prev_entry.mod_revision)});

                self.map.insert(key, Entry { 
                    created_revision: 0, 
                    mod_revision: rev, 
                    version: 0 
                });
            }
        }
    }

    pub fn range(&self, prefix: Vec<u8>) -> Result<(u64, Vec<KeyValue>), StoreError> {
        let results = self.map
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .filter(|(_, v)| !v.is_tombstone())
            .map(|(k, v)| -> Result<KeyValue, StoreError> {
                let value = self.get_latest(v.mod_revision)?.ok_or(StoreError::ErrUnmarkedTombstone)?;
                Ok(KeyValue {
                    key: k.clone(),
                    value,
                    created_revision: v.created_revision,
                    modified_revision: v.mod_revision,
                    version: v.version,
                })
            })
        .collect::<Result<Vec<_>, _>>()?;
        // This stops and returns on the first error it finds while collecting

        Ok((self.revision, results))
    }

    /// Checks if a snapshot should be triggered and triggers a snapshot if need be
    /// Resets trigger vars if one is triggered (e.g., writes_since_snap = 0)
    /// Rotates the WAL
    /// Cleans up old wal/snapshot files
    fn try_snapshot(&mut self) -> io::Result<()> {
        if self.writes_since_snap >= DEFAULT_SNAPSHOT_TRIGGER {
            self.take_snapshot()?;
            self.writes_since_snap = 0;

            self.rotate_wal()?;
            if let Err(e) = self.cleanup() {
                warn!("Failed to cleanup old wal/snapshot files: {}", e);
            }
        }
        Ok(())
    }

    /// Cleans up old wal/snapshot files
    /// Keeps the 2 latest snapshots; removes all redundent WAL files
    fn cleanup(&self) -> io::Result<()> {
        let snap_entries = fs::read_dir(self.data_dir.join(SNAPSHOT_FOLDER))?;
        let mut snap_paths: Vec<PathBuf> = snap_entries
            .filter_map(|res| res.ok())
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .filter(|path| path.extension() == Some(OsStr::new("snap")))
            .collect();
        let wal_entries = fs::read_dir(&self.data_dir)?;
        let wal_paths: Vec<PathBuf> = wal_entries
            .filter_map(|res| res.ok())
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .filter(|path| path.extension() == Some(OsStr::new("wal")))
            .collect();

        // Clean up snapshots
        snap_paths.sort_by(|a, b| a.file_name().expect("failed to get snap files").cmp(b.file_name().expect("failed to get snap files")));
        // Remove the two most recent snapshots from the Vec
        // Unwrap here because this should never panic right?
        let newest = snap_paths.pop().unwrap();
        let fallback = snap_paths.pop();

        for p in snap_paths {
            fs::remove_file(p)?;
        }

        // Clean up wal files
        let safe_revision = match fallback {
            Some(p) => {
                p.file_stem().unwrap().to_owned()
            },
            None => {
                newest.file_stem().unwrap().to_owned()
            }
        };

        for p in wal_paths {
            let stem = p.file_stem().unwrap();
            if stem.cmp(&safe_revision) == Ordering::Equal
                || stem.cmp(&safe_revision) == Ordering::Less {
                    fs::remove_file(p)?;
            }
        }

        Ok(())
    }

    fn get_latest(&self, mod_rev: u64) -> Result<Option<Vec<u8>>, StoreError> {
        match self.history_map.get(&mod_rev) {
            Some(entry) => Ok(entry.value.clone()),
            None => Err(StoreError::NoHistoryEntry)
        }
    }

}

impl Entry {
    fn is_tombstone(&self) -> bool {
        self.version == 0
    }
}

/// Returns a Vec of wal file paths sorted in ascending order
fn get_wal_files(data_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = fs::read_dir(data_dir)?;
    let mut wal_files: Vec<PathBuf> = entries
        .filter_map(|res| res.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| path.extension() == Some(OsStr::new("wal")))
        .collect();

    if wal_files.is_empty() {
        Ok(vec![data_dir.join(format!("{:016}.wal", 1))])
    } else {
        wal_files.sort_by(|a, b| a.file_name().expect("failed to get wal files").cmp(b.file_name().expect("failed to get wal files")));
        Ok(wal_files)
    }
}


/* ====== Tests ====== */
#[cfg(test)] pub mod tests {
    use tempfile::TempDir;
    use super::*;

    /* INVARIANTS
     * 
     * 1. Every map Entry has a corresponding HistoryEntry
     * 2. Every tombstone's Entry has version: 0
     * 3. No revision in map or history is ever > store.revision
     * 4. Every prev_rev points to a lower revision
     *
     */
    pub fn check_invariants(s: &Store) {
        for (_, v) in &s.map {
            // 1
            assert!(s.history_map.get(&v.mod_revision).is_some());

            // 2
            if v.version > 0 {
                assert!(s.history_map.get(&v.mod_revision).unwrap().value.is_some());
            } else if v.version == 0 {
                assert!(s.history_map.get(&v.mod_revision).unwrap().value.is_none());
            } else {
                panic!("version should never be 0");
            }

            // 3
            assert!(v.mod_revision <= s.revision);
        }

        for (k, v) in &s.history_map {
            assert!(*k <= s.revision);

            // 4
            if let Some(pr) = v.prev_rev {
                assert!(pr < *k)
            }
        }


    }

    fn make_test_store() -> Store {
        let data_dir = TempDir::new().unwrap();
        let store = Store::new(data_dir.path()).unwrap();
        check_invariants(&store);
        store
    }

    #[test]
    fn test_store_new() {
        let data_dir = TempDir::new().unwrap();
        let store = Store::new(data_dir.path()).unwrap();
        check_invariants(&store);
    }

    #[test]
    fn test_store_put() {
        let mut store = make_test_store();

        let test_key = b"testkey".to_vec();
        let test_value = b"testvalue".to_vec();
        let new_rev = store.put(test_key.clone(), test_value).unwrap();
        check_invariants(&store);

        assert_eq!(new_rev, store.revision);

        let kv = store.get(test_key).unwrap();
        check_invariants(&store);
        assert_eq!(kv.unwrap().created_revision, new_rev);
    }

    #[test]
    fn test_store_delete() {
        let mut store = make_test_store();

        let test_key = b"testkey".to_vec();
        let test_value = b"testvalue".to_vec();
        let _ = store.put(test_key.clone(), test_value.clone()).unwrap();
        check_invariants(&store);

        let (_, res) = store.delete(test_key.clone()).unwrap();
        check_invariants(&store);

        let kv = res.unwrap();
        let del_key = kv.key;
        let del_value = kv.value;
        assert_eq!(del_key, test_key);
        assert_eq!(del_value, test_value);

        assert!(store.get(test_key.clone()).unwrap().is_none());
        check_invariants(&store);
    }

    // revision should not increase when you try to delete a key that
    // is not present
    #[test]
    fn test_store_delete_absent_key() {
        let mut store = make_test_store();

        let old_rev = store.revision;

        let (new_rev, kv) = store.delete(b"testkey".to_vec()).unwrap();

        assert_eq!(new_rev, store.revision);
        assert_eq!(new_rev, old_rev);

        assert!(kv.is_none());

        check_invariants(&store);
    }
}

