use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::path::Path;
use sha2::{Sha256, Digest};
use serde::{Serialize, Deserialize};
use crate::storage::Record;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Block {
    pub index: u64,
    pub timestamp: u64,
    pub previous_hash: Vec<u8>,
    pub merkle_root: Vec<u8>,
    pub records: Vec<Record>,
    pub hash: Vec<u8>,
    pub nonce: u64,
}

impl Block {
    pub fn new(index: u64, previous_hash: Vec<u8>, records: Vec<Record>) -> Self {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        
        let merkle_root = Self::calculate_merkle_root(&records);
        let mut block = Block {
            index,
            timestamp,
            previous_hash,
            merkle_root,
            records,
            hash: Vec::new(),
            nonce: 0,
        };
        
        block.hash = block.calculate_hash();
        block
    }

    fn calculate_hash(&self) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(self.index.to_be_bytes());
        hasher.update(self.timestamp.to_be_bytes());
        hasher.update(&self.previous_hash);
        hasher.update(&self.merkle_root);
        hasher.update(self.nonce.to_be_bytes());
        
        for record in &self.records {
            hasher.update(&record.hash);
        }
        
        hasher.finalize().to_vec()
    }

    fn calculate_merkle_root(records: &[Record]) -> Vec<u8> {
        if records.is_empty() {
            return vec![0u8; 32];
        }
        
        let mut hashes: Vec<Vec<u8>> = records.iter().map(|r| r.hash.clone()).collect();
        
        while hashes.len() > 1 {
            let mut next_level = Vec::new();
            
            for chunk in hashes.chunks(2) {
                let mut hasher = Sha256::new();
                hasher.update(&chunk[0]);
                if chunk.len() > 1 {
                    hasher.update(&chunk[1]);
                } else {
                    hasher.update(&chunk[0]);
                }
                next_level.push(hasher.finalize().to_vec());
            }
            
            hashes = next_level;
        }
        
        hashes.into_iter().next().unwrap_or_else(|| vec![0u8; 32])
    }

    pub fn verify_integrity(&self) -> bool {
        let calculated_hash = self.calculate_hash();
        let calculated_merkle = Self::calculate_merkle_root(&self.records);
        
        self.hash == calculated_hash && self.merkle_root == calculated_merkle
    }
}

#[derive(Debug, Clone)]
struct BlockHeader {
    hash: Vec<u8>,
    file_offset: u64,
    frame_len: u32,
}

#[derive(Debug)]
pub struct BlockChain {
    /// Lightweight per-block headers kept in RAM (full block payloads stay on disk in
    /// `blockchain.dat` so memory usage is bounded instead of pinning the entire DB).
    headers: Vec<BlockHeader>,
    pending_records: VecDeque<Record>,
    batch_size: usize,
    file_path: String,
}

impl BlockChain {
    pub fn new(data_dir: &str) -> Result<Self, Box<dyn std::error::Error>> {
        Self::with_batch_size(data_dir, 1000)
    }

    pub fn with_batch_size(data_dir: &str, batch_size: usize) -> Result<Self, Box<dyn std::error::Error>> {
        let file_path = format!("{}/blockchain.dat", data_dir);
        let mut blockchain = BlockChain {
            headers: Vec::new(),
            pending_records: VecDeque::new(),
            batch_size: batch_size.max(1),
            file_path,
        };

        blockchain.load_from_disk()?;

        if blockchain.headers.is_empty() {
            let genesis_block = Block::new(0, vec![0u8; 32], Vec::new());
            blockchain.init_genesis_on_disk(&genesis_block)?;
        } else if !blockchain.verify_chain()? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("blockchain integrity check failed on startup for '{}'", blockchain.file_path),
            )
            .into());
        }

        Ok(blockchain)
    }

    pub fn add_record(&mut self, record: Record) -> Result<(), Box<dyn std::error::Error>> {
        self.pending_records.push_back(record);

        if self.pending_records.len() >= self.batch_size {
            self.create_block()?;
        }

        Ok(())
    }

    fn create_block(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.pending_records.is_empty() {
            return Ok(());
        }

        let records: Vec<Record> = self.pending_records.drain(..).collect();
        let previous_hash = self
            .headers
            .last()
            .map(|h| h.hash.clone())
            .unwrap_or_else(|| vec![0u8; 32]);
        let index = self.headers.len() as u64;

        let block = Block::new(index, previous_hash, records);
        // Append-only: write just this new block's frame to disk and keep only its header in RAM.
        let (file_offset, frame_len) = self.append_block_to_disk(&block)?;
        self.headers.push(BlockHeader {
            hash: block.hash,
            file_offset,
            frame_len,
        });

        Ok(())
    }

    /// Stream-verify every block in `blockchain.dat` (including genesis block 0) in O(1) RAM.
    pub fn verify_chain(&self) -> Result<bool, Box<dyn std::error::Error>> {
        if self.headers.is_empty() {
            return Ok(true);
        }
        if !Path::new(&self.file_path).exists() {
            return Ok(false);
        }

        let file = File::open(&self.file_path)?;
        let file_len = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        let mut pos: u64 = 0;
        let mut prev_hash: Option<Vec<u8>> = None;

        for (expected_index, header) in (0_u64..).zip(self.headers.iter()) {
            if pos + 4 > file_len {
                return Ok(false);
            }
            let mut len_buf = [0u8; 4];
            if reader.read_exact(&mut len_buf).is_err() {
                return Ok(false);
            }
            let len = u32::from_be_bytes(len_buf) as u64;
            if pos + 4 + len > file_len {
                return Ok(false);
            }
            let mut payload = vec![0u8; len as usize];
            if reader.read_exact(&mut payload).is_err() {
                return Ok(false);
            }
            let block: Block = match bincode::deserialize(&payload) {
                Ok(b) => b,
                Err(_) => return Ok(false),
            };

            if !block.verify_integrity() {
                return Ok(false);
            }
            if block.index != expected_index || block.hash != header.hash {
                return Ok(false);
            }
            if let Some(ref prev) = prev_hash {
                if block.previous_hash != *prev {
                    return Ok(false);
                }
            } else if block.previous_hash != vec![0u8; 32] {
                return Ok(false);
            }

            prev_hash = Some(block.hash);
            pos += 4 + len;
        }

        Ok(true)
    }

    fn read_block_by_header(&self, header: &BlockHeader) -> Option<Block> {
        let mut file = File::open(&self.file_path).ok()?;
        file.seek(std::io::SeekFrom::Start(header.file_offset + 4)).ok()?;
        let mut payload = vec![0u8; header.frame_len as usize];
        file.read_exact(&mut payload).ok()?;
        bincode::deserialize::<Block>(&payload).ok()
    }

    pub fn get_block(&self, index: u64) -> Option<Block> {
        let header = self.headers.get(index as usize)?;
        self.read_block_by_header(header)
    }

    pub fn get_latest_block(&self) -> Option<Block> {
        let header = self.headers.last()?;
        self.read_block_by_header(header)
    }

    pub fn get_chain_length(&self) -> usize {
        self.headers.len()
    }

    pub fn force_create_block(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.create_block()
    }

    /// Atomically initialize `blockchain.dat` with the genesis block via temp file + fsync + rename.
    fn init_genesis_on_disk(&mut self, genesis: &Block) -> Result<(), Box<dyn std::error::Error>> {
        let tmp_path = format!("{}.tmp", self.file_path);
        let payload = bincode::serialize(genesis)?;
        let frame_len = payload.len() as u32;
        {
            let mut file = BufWriter::new(
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&tmp_path)?,
            );
            file.write_all(&frame_len.to_be_bytes())?;
            file.write_all(&payload)?;
            file.flush()?;
            file.get_ref().sync_all()?;
        }
        std::fs::rename(&tmp_path, &self.file_path)?;
        if let Some(parent) = Path::new(&self.file_path).parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        self.headers.clear();
        self.headers.push(BlockHeader {
            hash: genesis.hash.clone(),
            file_offset: 0,
            frame_len,
        });
        Ok(())
    }

    /// Append a single block frame to the end of the file (append-only, no rewrite).
    fn append_block_to_disk(&self, block: &Block) -> Result<(u64, u32), Box<dyn std::error::Error>> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.file_path)?;
        let offset = file.seek(std::io::SeekFrom::End(0))?;
        let payload = bincode::serialize(block)?;
        let frame_len = payload.len() as u32;
        file.write_all(&frame_len.to_be_bytes())?;
        file.write_all(&payload)?;
        file.flush()?;
        file.sync_all()?;
        Ok((offset, frame_len))
    }

    fn load_from_disk(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if !Path::new(&self.file_path).exists() {
            return Ok(());
        }

        let file = File::open(&self.file_path)?;
        let file_len = file.metadata()?.len();
        if file_len == 0 {
            return Ok(());
        }
        let mut reader = BufReader::new(file);
        let mut headers = Vec::new();
        let mut pos: u64 = 0;

        loop {
            if pos + 4 > file_len {
                break;
            }
            let mut len_buf = [0u8; 4];
            if reader.read_exact(&mut len_buf).is_err() {
                break;
            }
            let len = u32::from_be_bytes(len_buf) as u64;
            if pos + 4 + len > file_len {
                break; // torn tail frame
            }
            let mut payload = vec![0u8; len as usize];
            if reader.read_exact(&mut payload).is_err() {
                break;
            }
            match bincode::deserialize::<Block>(&payload) {
                Ok(block) => headers.push(BlockHeader {
                    hash: block.hash,
                    file_offset: pos,
                    frame_len: len as u32,
                }),
                Err(_) => break, // corrupt tail
            }
            pos += 4 + len;
        }

        if headers.is_empty() {
            // Non-empty blockchain.dat failed to deserialize even block 0: refuse to
            // silently overwrite history with a fresh genesis block.
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("corrupt blockchain genesis block in '{}'", self.file_path),
            )
            .into());
        }

        // Truncate any torn tail bytes so future appends land cleanly at `pos`.
        if pos < file_len {
            let f = OpenOptions::new().write(true).open(&self.file_path)?;
            f.set_len(pos)?;
            f.sync_all()?;
        }

        self.headers = headers;
        Ok(())
    }

    pub fn get_record_proof(&self, record_hash: &[u8]) -> Option<Vec<Vec<u8>>> {
        for header in &self.headers {
            if let Some(block) = self.read_block_by_header(header) {
                if let Some(index) = block.records.iter().position(|r| r.hash == record_hash) {
                    return Some(self.generate_merkle_proof(&block.records, index));
                }
            }
        }
        None
    }

    fn generate_merkle_proof(&self, records: &[Record], target_index: usize) -> Vec<Vec<u8>> {
        let mut proof = Vec::new();
        let mut hashes: Vec<Vec<u8>> = records.iter().map(|r| r.hash.clone()).collect();
        let mut index = target_index;

        while hashes.len() > 1 {
            if index.is_multiple_of(2) && index + 1 < hashes.len() {
                proof.push(hashes[index + 1].clone());
            } else if index % 2 == 1 {
                proof.push(hashes[index - 1].clone());
            }

            let mut next_level = Vec::new();
            for chunk in hashes.chunks(2) {
                let mut hasher = Sha256::new();
                hasher.update(&chunk[0]);
                if chunk.len() > 1 {
                    hasher.update(&chunk[1]);
                } else {
                    hasher.update(&chunk[0]);
                }
                next_level.push(hasher.finalize().to_vec());
            }

            hashes = next_level;
            index /= 2;
        }

        proof
    }

    /// Clear all blockchain data and reset to genesis block
    pub fn clear(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.headers.clear();
        self.pending_records.clear();

        let genesis_block = Block::new(0, vec![0u8; 32], Vec::new());
        self.init_genesis_on_disk(&genesis_block)?;

        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Record;
    use tempfile::TempDir;

    fn rec(seq: u64) -> Record {
        Record {
            key: format!("key{}", seq).into_bytes(),
            value: format!("val{}", seq).into_bytes(),
            timestamp: seq,
            sequence_number: seq,
            hash: vec![seq as u8; 32],
        }
    }

    #[test]
    fn many_blocks_append_and_reload() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().to_string_lossy().to_string();

        {
            let mut chain = BlockChain::new(&path).unwrap();
            for i in 0..50 {
                chain.add_record(rec(i)).unwrap();
                chain.force_create_block().unwrap();
            }
            // genesis + 50 blocks
            assert_eq!(chain.get_chain_length(), 51);
            assert!(chain.verify_chain().unwrap());
        }

        // Reload from the append-only file: every block must come back intact.
        let chain = BlockChain::new(&path).unwrap();
        assert_eq!(chain.get_chain_length(), 51);
        assert!(chain.verify_chain().unwrap());
        assert_eq!(chain.get_block(50).unwrap().index, 50);
    }

    #[test]
    fn torn_tail_frame_is_dropped_on_load() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let file_path = {
            let mut chain = BlockChain::new(&path).unwrap();
            chain.add_record(rec(1)).unwrap();
            chain.force_create_block().unwrap();
            chain.file_path.clone()
        };

        // Append a torn frame: claims 9999 bytes, writes only a few.
        let mut f = OpenOptions::new().append(true).open(&file_path).unwrap();
        f.write_all(&9999u32.to_be_bytes()).unwrap();
        f.write_all(b"partial").unwrap();
        f.sync_all().unwrap();

        // The intact blocks (genesis + 1) survive; the torn frame is ignored.
        let chain = BlockChain::new(&path).unwrap();
        assert_eq!(chain.get_chain_length(), 2);
        assert!(chain.verify_chain().unwrap());
    }
}
