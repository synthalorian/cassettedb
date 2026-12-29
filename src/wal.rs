//! Write-Ahead Log (WAL) for ACID transactions.
//!
//! Each transaction appends a batch of records to the WAL file (`*.wal`).
//! On commit, a commit marker is written. On rollback / crash, uncommitted
//! records are ignored during recovery.

use crate::error::{CassetteError, Result};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use crc32fast::Hasher as Crc32;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Types of WAL records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub enum WalOp {
    Insert = 1,
    Update = 2,
    Delete = 3,
    TxEntry = 4,
}

/// A single WAL record.
#[derive(Debug, Clone, PartialEq)]
pub struct WalRecord {
    pub op: WalOp,
    pub doc_id: String,
    pub payload: Vec<u8>, // JSON bytes
}

/// WAL entry for transaction-based logging.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum WalEntry {
    Begin {
        tx_id: u64,
    },
    Insert {
        tx_id: u64,
        collection: String,
        doc: serde_json::Value,
    },
    Update {
        tx_id: u64,
        collection: String,
        id: String,
        doc: serde_json::Value,
    },
    Delete {
        tx_id: u64,
        collection: String,
        id: String,
    },
    Commit {
        tx_id: u64,
    },
    Abort {
        tx_id: u64,
    },
}

/// WAL file header.
const WAL_MAGIC: &[u8; 4] = b"CWL1";
const WAL_VERSION: u16 = 1;

/// Write-ahead log.
pub struct Wal {
    file: File,
    path: std::path::PathBuf,
    tx_counter: u64,
}

impl Wal {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;

        let meta = file.metadata()?;
        let tx_counter = 0;
        if meta.len() == 0 {
            // Initialize new WAL file.
            let mut writer = BufWriter::new(&file);
            writer.write_all(WAL_MAGIC)?;
            writer.write_u16::<LittleEndian>(WAL_VERSION)?;
            writer.flush()?;
        } else {
            // Validate header.
            let mut magic = [0u8; 4];
            file.read_exact(&mut magic)?;
            if &magic != WAL_MAGIC {
                return Err(CassetteError::Wal("Invalid WAL magic".into()));
            }
            let version = file.read_u16::<LittleEndian>()?;
            if version != WAL_VERSION {
                return Err(CassetteError::Wal(format!(
                    "Unsupported WAL version {}",
                    version
                )));
            }
        }

        Ok(Wal {
            file,
            path: path.to_path_buf(),
            tx_counter,
        })
    }

    /// Append a low-level record to the WAL. Returns the file offset of the record.
    pub fn append_record(&mut self, op: WalOp, doc_id: &str, payload: &[u8]) -> Result<u64> {
        let offset = self.file.seek(SeekFrom::End(0))?;

        let mut hasher = Crc32::new();
        hasher.update(payload);
        let checksum = hasher.finalize();

        let mut writer = BufWriter::new(&self.file);
        writer.write_u8(op as u8)?;
        writer.write_u32::<LittleEndian>(doc_id.len() as u32)?;
        writer.write_all(doc_id.as_bytes())?;
        writer.write_u32::<LittleEndian>(payload.len() as u32)?;
        writer.write_all(payload)?;
        writer.write_u32::<LittleEndian>(checksum)?;
        writer.write_u8(0u8)?; // commit flag = 0 (uncommitted)
        writer.flush()?;

        Ok(offset)
    }

    /// Append a WAL entry (transaction log record).
    pub fn append(&mut self, entry: &WalEntry) -> Result<()> {
        let payload = serde_json::to_vec(entry)?;
        let _offset = self.append_record(WalOp::TxEntry, "tx", &payload)?;
        Ok(())
    }

    /// Begin a new transaction. Returns a transaction ID.
    pub fn begin(&mut self) -> Result<u64> {
        self.tx_counter += 1;
        let tx_id = self.tx_counter;
        self.append(&WalEntry::Begin { tx_id })?;
        Ok(tx_id)
    }

    /// Commit a transaction by writing a commit marker.
    pub fn commit(&mut self, tx_id: u64) -> Result<()> {
        self.append(&WalEntry::Commit { tx_id })
    }

    /// Abort a transaction by writing an abort marker.
    pub fn abort(&mut self, tx_id: u64) -> Result<()> {
        self.append(&WalEntry::Abort { tx_id })
    }

    /// Truncate the WAL (e.g., after compaction).
    pub fn truncate(&mut self) -> Result<()> {
        self.reset()
    }

    /// Replay committed WAL entries via the provided callback.
    pub fn replay<F>(&mut self, mut f: F) -> Result<()>
    where
        F: FnMut(&WalEntry) -> Result<()>,
    {
        self.file.seek(SeekFrom::Start(6))?; // after header
        let mut reader = BufReader::new(&self.file);

        let mut pending: HashMap<u64, Vec<WalEntry>> = HashMap::new();

        loop {
            let op = match reader.read_u8() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e.into()),
            };

            let id_len = reader.read_u32::<LittleEndian>()? as usize;
            let mut id_buf = vec![0u8; id_len];
            if let Err(e) = reader.read_exact(&mut id_buf) {
                return Err(e.into());
            }

            let payload_len = reader.read_u32::<LittleEndian>()? as usize;
            let mut payload = vec![0u8; payload_len];
            if let Err(e) = reader.read_exact(&mut payload) {
                return Err(e.into());
            }

            let checksum = reader.read_u32::<LittleEndian>()?;
            let mut hasher = Crc32::new();
            hasher.update(&payload);
            if hasher.finalize() != checksum {
                return Err(CassetteError::Wal("Checksum mismatch".into()));
            }

            let _commit_flag = reader.read_u8()?;

            if op == WalOp::TxEntry as u8 {
                let entry: WalEntry = match serde_json::from_slice(&payload) {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                match &entry {
                    WalEntry::Begin { tx_id } => {
                        pending.insert(*tx_id, Vec::new());
                    }
                    WalEntry::Commit { tx_id } => {
                        if let Some(entries) = pending.remove(tx_id) {
                            for e in &entries {
                                f(e)?;
                            }
                        }
                    }
                    WalEntry::Abort { tx_id } => {
                        pending.remove(tx_id);
                    }
                    WalEntry::Insert { tx_id, .. }
                    | WalEntry::Update { tx_id, .. }
                    | WalEntry::Delete { tx_id, .. } => {
                        if let Some(entries) = pending.get_mut(tx_id) {
                            entries.push(entry.clone());
                        } else {
                            f(&entry)?;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Mark a previously written record (by offset) as committed.
    pub fn commit_record(&mut self, offset: u64) -> Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        // Skip op, doc_id_len, doc_id, payload_len, payload, checksum
        let mut buf = [0u8; 1];
        self.file.read_exact(&mut buf)?; // op
        let id_len = self.file.read_u32::<LittleEndian>()? as u64;
        self.file.seek(SeekFrom::Current(id_len as i64))?;
        let payload_len = self.file.read_u32::<LittleEndian>()? as u64;
        self.file.seek(SeekFrom::Current(payload_len as i64))?;
        self.file.seek(SeekFrom::Current(4))?; // checksum
        self.file.write_all(&[1u8])?; // commit flag = 1
        self.file.flush()?;
        Ok(())
    }

    /// Iterate over committed records only.
    pub fn iter_committed(&mut self) -> Result<impl Iterator<Item = Result<WalRecord>> + '_> {
        self.file.seek(SeekFrom::Start(6))?; // after header
        let reader = BufReader::new(&self.file);
        Ok(WalIter { reader })
    }

    /// Truncate the WAL (e.g., after compaction).
    pub fn reset(&mut self) -> Result<()> {
        self.file.set_len(6)?;
        self.file.seek(SeekFrom::Start(6))?;
        self.file.sync_all()?;
        Ok(())
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

struct WalIter<R: Read> {
    reader: BufReader<R>,
}

impl<R: Read> Iterator for WalIter<R> {
    type Item = Result<WalRecord>;

    fn next(&mut self) -> Option<Result<WalRecord>> {
        let op = match self.reader.read_u8() {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return None,
            Err(e) => return Some(Err(e.into())),
        };

        let id_len = match self.reader.read_u32::<LittleEndian>() {
            Ok(v) => v as usize,
            Err(e) => return Some(Err(e.into())),
        };
        let mut id_buf = vec![0u8; id_len];
        if let Err(e) = self.reader.read_exact(&mut id_buf) {
            return Some(Err(e.into()));
        }
        let doc_id = String::from_utf8_lossy(&id_buf).into_owned();

        let payload_len = match self.reader.read_u32::<LittleEndian>() {
            Ok(v) => v as usize,
            Err(e) => return Some(Err(e.into())),
        };
        let mut payload = vec![0u8; payload_len];
        if let Err(e) = self.reader.read_exact(&mut payload) {
            return Some(Err(e.into()));
        }

        let checksum = match self.reader.read_u32::<LittleEndian>() {
            Ok(v) => v,
            Err(e) => return Some(Err(e.into())),
        };
        let mut hasher = Crc32::new();
        hasher.update(&payload);
        if hasher.finalize() != checksum {
            return Some(Err(CassetteError::Wal("Checksum mismatch".into())));
        }

        let commit_flag = match self.reader.read_u8() {
            Ok(v) => v,
            Err(e) => return Some(Err(e.into())),
        };

        if commit_flag == 0 {
            // Skip uncommitted records.
            return self.next();
        }

        let op = match op {
            1 => WalOp::Insert,
            2 => WalOp::Update,
            3 => WalOp::Delete,
            4 => {
                // TxEntry records are skipped by the old iterator.
                return self.next();
            }
            _ => return Some(Err(CassetteError::Wal("Unknown op".into()))),
        };

        Some(Ok(WalRecord {
            op,
            doc_id,
            payload,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn overwrite_first_payload_byte(wal: &mut Wal, offset: u64, doc_id: &str) {
        let payload_offset = offset + 1 + 4 + doc_id.len() as u64 + 4;
        wal.file.seek(SeekFrom::Start(payload_offset)).unwrap();
        wal.file.write_all(&[b'X']).unwrap();
        wal.file.flush().unwrap();
    }

    #[test]
    fn committed_records_validate_checksum() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.wal");
        let mut wal = Wal::open(&path).unwrap();
        let offset = wal.append_record(WalOp::Insert, "doc", b"payload").unwrap();
        wal.commit_record(offset).unwrap();
        overwrite_first_payload_byte(&mut wal, offset, "doc");

        let mut records = wal.iter_committed().unwrap();
        assert!(matches!(records.next(), Some(Err(CassetteError::Wal(_)))));
    }

    #[test]
    fn replay_preserves_interleaved_transactions() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.wal");
        let mut wal = Wal::open(&path).unwrap();
        let first = wal.begin().unwrap();
        wal.append(&WalEntry::Insert {
            tx_id: first,
            collection: "docs".to_string(),
            doc: json!({"id": "first"}),
        })
        .unwrap();
        let second = wal.begin().unwrap();
        wal.append(&WalEntry::Insert {
            tx_id: second,
            collection: "docs".to_string(),
            doc: json!({"id": "second"}),
        })
        .unwrap();
        wal.commit(first).unwrap();
        wal.commit(second).unwrap();

        let mut replayed = Vec::new();
        wal.replay(|entry| {
            if let WalEntry::Insert { tx_id, .. } = entry {
                replayed.push(*tx_id);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(replayed, vec![first, second]);
    }

    #[test]
    fn replay_validates_checksum() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.wal");
        let mut wal = Wal::open(&path).unwrap();
        wal.append(&WalEntry::Begin { tx_id: 1 }).unwrap();
        let entry = WalEntry::Insert {
            tx_id: 1,
            collection: "docs".to_string(),
            doc: json!({"id": "doc"}),
        };
        let payload = serde_json::to_vec(&entry).unwrap();
        let offset = wal.append_record(WalOp::TxEntry, "tx", &payload).unwrap();
        overwrite_first_payload_byte(&mut wal, offset, "tx");
        wal.append(&WalEntry::Commit { tx_id: 1 }).unwrap();

        assert!(matches!(wal.replay(|_| Ok(())), Err(CassetteError::Wal(_))));
    }
}
