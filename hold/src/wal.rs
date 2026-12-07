use std::{fs::{self, File, OpenOptions}, io::{self, ErrorKind, Write}, path::{PathBuf}};

use crate::kv::{Store, WriteOperation};

use serde::{Serialize, Deserialize};



#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub enum WalRecord {
    Put {revision: u64, key: Vec<u8>, value: Vec<u8>},
    Delete {revision: u64, key: Vec<u8>}
}

impl Store {
    pub fn wal_log(&mut self, data: WalRecord) -> io::Result<()> {
        let payload: Vec<u8> = bincode::serialize(&data).map_err(io::Error::other)?;
        let len: u32 = payload.len() as u32;
        let checksum: u32 = crc32fast::hash(&payload);
        let mut frame = Vec::with_capacity(4 + 4 + payload.len());
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(&checksum.to_le_bytes());
        frame.extend_from_slice(&payload);

        let log_len = self.wal_fd.metadata()?.len();
        if let Err(e) = self.wal_fd.write_all(&frame) {
            self.wal_fd.set_len(log_len).expect(&format!("a write to the WAL failed and the file could not be truncated: {}", e));
            return Err(e);
        }
        if let Err(e) = self.wal_fd.sync_data() {
            self.wal_fd.set_len(log_len).expect(&format!("sync_data after a WAL write failed and the file could not be truncated: {}", e));
            return Err(e);
        }

        Ok(())
    }

    pub fn restore(&mut self, paths: Vec<PathBuf>) -> io::Result<()> {
        let mut offset: usize = 0;
        let mut corrupt: bool;
        assert!(!paths.is_empty());
        for (i, p) in paths.iter().enumerate() {
            (offset, corrupt) = self.restore_file(p)?;
            if corrupt && i != paths.len()-1 {
                return Err(io::Error::new(ErrorKind::InvalidData, "A previous WAL file is corrupt"));
            }
        }
        // Truncate any torn data after a break
        self.wal_fd.set_len(offset as u64)?;

        Ok(())
    }

    pub fn restore_file(&mut self, p: &PathBuf) -> io::Result<(usize, bool)> {
        let mut offset = 0;
        let bytes = fs::read(p)?;
        let mut corrupt = false;

        while offset < bytes.len() {
            let Some(header) = bytes.get(offset..offset + 8) else {
                corrupt = true;
                break
            }; // break on torn header, cant

            let length = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
            let checksum = u32::from_le_bytes(header[4..8].try_into().unwrap());

            let Some(payload) = bytes.get(offset + 8..offset + 8 + length) else {
                corrupt = true;
                break
            }; // break on torn payload, cant
            if crc32fast::hash(payload) != checksum {
                corrupt = true;
                break
            } // corrupt

            let Ok(record) = bincode::deserialize::<WalRecord>(payload) else {
                corrupt = true;
                break
            };

            // add to map
            match record {
                WalRecord::Put { revision, key, value } => {
                    // skip revisions already in the map (loaded from snapshot)
                    if revision > self.revision {
                        self.apply(revision, WriteOperation::Put(value), key);
                        self.revision = revision;
                    }
                },
                WalRecord::Delete { revision, key } => {
                    // skip revisions already in the map (loaded from snapshot)
                    if revision > self.revision {
                        self.apply(revision, WriteOperation::Delete, key);
                        self.revision = revision;
                    }
                }
            }

            offset += 8 + length;
        }

        Ok((offset, corrupt))
    }

    /// Makes a new wal file named after the first revision it will contain
    pub fn rotate_wal(&mut self) -> io::Result<()> {
        let name = format!("{:016}.wal", self.revision+1);
        let path = self.data_dir.join(name);
        let f = OpenOptions::new()
            .append(true)
            .create(true) 
            .open(&path)?;
        File::open(&self.data_dir)?.sync_all()?;

        self.wal_fd = f;

        Ok(())
    }
}




