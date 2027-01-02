use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::Path;
use serde::{Serialize, Deserialize};
use crate::storage::{Record, memtable::MemTable};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexEntry {
    pub key: Vec<u8>,
    pub offset: u64,
    pub size: u32,
}

#[derive(Debug)]
pub struct SSTable {
    path: String,
    index: BTreeMap<Vec<u8>, IndexEntry>,
    file: File,
    file_size: u64,
}

impl SSTable {
    pub fn create_from_memtable(path: &str, memtable: &MemTable) -> Result<Self, Box<dyn std::error::Error>> {
        let tmp_path = format!("{}.tmp", path);
        let mut index = BTreeMap::new();
        let file_size: u64;

        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_path)?;

            let mut offset = 0u64;

            for (key, record) in memtable.iter() {
                let serialized = bincode::serialize(record)?;
                let size = serialized.len() as u32;

                file.write_all(&size.to_be_bytes())?;
                file.write_all(&serialized)?;

                index.insert(key.clone(), IndexEntry {
                    key: key.clone(),
                    offset,
                    size,
                });

                offset += 4 + serialized.len() as u64;
            }

            let index_offset = offset;
            let index_data = bincode::serialize(&index)?;
            file.write_all(&index_data)?;
            file.write_all(&index_offset.to_be_bytes())?;
            file.write_all(&(index_data.len() as u64).to_be_bytes())?;

            file.flush()?;
            // Durably persist the SSTable temp file before renaming into place.
            file.sync_all()?;
            file_size = index_offset + index_data.len() as u64 + 16;
        }

        std::fs::rename(&tmp_path, path)?;
        if let Some(parent) = Path::new(path).parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }

        let file = File::open(path)?;

        Ok(SSTable {
            path: path.to_string(),
            index,
            file,
            file_size,
        })
    }

    pub fn open(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let mut file = File::open(path)?;
        let file_size = file.metadata()?.len();
        if file_size < 16 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("corrupt SSTable '{}': file too small ({} bytes)", path, file_size),
            )
            .into());
        }

        file.seek(SeekFrom::End(-16))?;
        let mut footer = [0u8; 16];
        file.read_exact(&mut footer)?;

        let index_offset = u64::from_be_bytes([footer[0], footer[1], footer[2], footer[3], footer[4], footer[5], footer[6], footer[7]]);
        let index_size = u64::from_be_bytes([footer[8], footer[9], footer[10], footer[11], footer[12], footer[13], footer[14], footer[15]]);

        // Bounds-check footer before allocating so a corrupt SSTable can never OOM the node.
        let index_end = index_offset
            .checked_add(index_size)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "SSTable index overflow"))?;
        if index_end + 16 != file_size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "corrupt SSTable '{}': index [{}, {}) does not match file size {}",
                    path, index_offset, index_end, file_size
                ),
            )
            .into());
        }

        file.seek(SeekFrom::Start(index_offset))?;
        let mut index_data = vec![0u8; index_size as usize];
        file.read_exact(&mut index_data)?;

        let index: BTreeMap<Vec<u8>, IndexEntry> = bincode::deserialize(&index_data)?;

        file.seek(SeekFrom::Start(0))?;

        Ok(SSTable {
            path: path.to_string(),
            index,
            file,
            file_size,
        })
    }

    fn read_record_at(&self, offset: u64) -> Result<Record, Box<dyn std::error::Error>> {
        if offset.checked_add(4).is_none_or(|end| end > self.file_size) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "corrupt SSTable: record offset out of bounds",
            )
            .into());
        }
        let mut size_buf = [0u8; 4];
        #[cfg(unix)]
        self.file.read_exact_at(&mut size_buf, offset)?;
        #[cfg(not(unix))]
        {
            let mut f = self.file.try_clone()?;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(&mut size_buf)?;
        }
        let size = u32::from_be_bytes(size_buf) as u64;
        if offset
            .checked_add(4)
            .and_then(|p| p.checked_add(size))
            .is_none_or(|end| end > self.file_size)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "corrupt SSTable: record length out of bounds",
            )
            .into());
        }

        let mut record_buf = vec![0u8; size as usize];
        #[cfg(unix)]
        self.file.read_exact_at(&mut record_buf, offset + 4)?;
        #[cfg(not(unix))]
        {
            let mut f = self.file.try_clone()?;
            f.seek(SeekFrom::Start(offset + 4))?;
            f.read_exact(&mut record_buf)?;
        }

        let record: Record = bincode::deserialize(&record_buf)?;
        Ok(record)
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Record>, Box<dyn std::error::Error>> {
        if let Some(entry) = self.index.get(key) {
            Ok(Some(self.read_record_at(entry.offset)?))
        } else {
            Ok(None)
        }
    }

    pub fn scan_range(&self, start: &[u8], end: &[u8]) -> Result<Vec<Record>, Box<dyn std::error::Error>> {
        let mut results = Vec::new();

        for (_key, entry) in self.index.range(start.to_vec()..end.to_vec()) {
            results.push(self.read_record_at(entry.offset)?);
        }

        Ok(results)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Vec<u8>> {
        self.index.keys()
    }

    pub fn size(&self) -> usize {
        self.index.len()
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn contains_key(&self, key: &[u8]) -> bool {
        self.index.contains_key(key)
    }

    pub fn first_key(&self) -> Option<&Vec<u8>> {
        self.index.keys().next()
    }

    pub fn last_key(&self) -> Option<&Vec<u8>> {
        self.index.keys().last()
    }
}