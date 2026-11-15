use std::{collections::BTreeMap, ffi::OsStr, fs::{self, File, OpenOptions}, io, path::PathBuf};
use std::path::Path;

use log::warn;

use crate::{server::hold::KeyValue, snapshot::load_latest_snapshot, wal::{WalRecord}};

const TRIGGER: u8 = 5;

#[derive(Debug)]
pub struct Store {
    pub map: BTreeMap<Vec<u8>, Vec<u8>>,
    pub revision: u64,
    pub wal_fd: File,
    pub data_dir: PathBuf,
    writes_since_snap: u8,
}

impl Store {
    pub fn new(data_dir: &Path) -> io::Result<Self> {
        // Open the WAL file
        fs::create_dir_all(&data_dir)?;
        let wal_files = get_wal_files(data_dir)?;
        let current_wal = OpenOptions::new()
            .append(true)
            .create(true) 
            .open(&wal_files.last().unwrap())?;
        // Create the snapshot folder if it doesn't exist
        fs::create_dir_all(&data_dir.join("snap"))?;

        // Load latest snapshot if it exists
        let revision: u64;
        let map: BTreeMap<Vec<u8>, Vec<u8>>;
        match load_latest_snapshot(data_dir)? {
            Some(snapshot) => {
                revision = snapshot.revision;
                map = snapshot.entries;
            }
            None => {
                revision = 0;
                map = BTreeMap::new();
            }
        };

        let mut store = Self {
            map: map,
            revision: revision,
            wal_fd: current_wal,
            data_dir: data_dir.to_path_buf(),
            writes_since_snap: 0,
        };

        store.restore(wal_files)?;

        Ok(store)
    }

    pub fn get(&self, key: Vec<u8>) -> Option<KeyValue> {
        let value = self.map.get(&key);
        match value {
            Some(value) => Some(KeyValue {
                key: key,
                value: value.clone(),
            }),
            None => None
        } 
    }

    pub fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> io::Result<u64> {
        self.wal_log(WalRecord::Put { revision: self.revision+1, key: key.clone(), value: value.clone() })?;
        self.map.insert(key, value);

        self.writes_since_snap += 1;
        if let Err(e) = self.try_snapshot() {
            warn!("Failed to write snapshot: {}", e);
        }

        Ok(self.revision)
    }

    pub fn delete(&mut self, key: Vec<u8>) -> io::Result<u64> {
        self.wal_log(WalRecord::Delete { revision: self.revision+1, key: key.clone() })?;
        self.map.remove(&key);

        self.writes_since_snap += 1;
        if let Err(e) = self.try_snapshot() {
            warn!("Failed to write snapshot: {}", e);
        }

        Ok(self.revision)
    }

    pub fn range(&self, prefix: Vec<u8>) -> Vec<KeyValue> {
        self.map
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .map(|(k, v)| KeyValue {
                key: k.clone(),
                value: v.clone(),
            })
        .collect()
    }

    /// Checks if a snapshot should be triggered and triggers a snapshot if need be
    /// Resets trigger vars if one is triggered (e.g., writes_since_snap = 0)
    fn try_snapshot(&mut self) -> io::Result<()> {
        if self.writes_since_snap >= TRIGGER {
            self.take_snapshot()?;
            self.writes_since_snap = 0;

            self.rotate_wal()?;
        }
        Ok(())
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
        return Ok(vec![data_dir.join(format!("{:016}.wal", 1))]);
    } else {
        wal_files.sort_by(|a, b| a.file_name().expect("failed to get wal files").cmp(b.file_name().expect("failed to get wal files")));
        return Ok(wal_files);
    }
}


