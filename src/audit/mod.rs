//! Tamper-evident security audit log.
//!
//! Compliance regimes (GDPR, SOC 2, ISO 27001) require an auditable trail of
//! security-relevant events: authentications, permission changes, membership changes,
//! and data erasures. This log appends one JSON record per event to a file, and each
//! record is hash-chained to the previous one (`hash = SHA-256(prev_hash || canonical
//! event)`), so any insertion, deletion or modification of a past record breaks the
//! chain and is detectable by `verify`.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::BlockDBError;

/// Outcome of an audited action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Success,
    Failure,
}

/// A single audited security event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub timestamp_ms: u64,
    /// Who performed the action (user id / node id), if known.
    pub actor: Option<String>,
    /// What was done, e.g. "auth.login", "permission.grant", "cluster.add_node",
    /// "gdpr.erase".
    pub action: String,
    /// What the action was performed on (target user, node, subject), if applicable.
    pub target: Option<String>,
    pub outcome: Outcome,
    /// Free-form detail (reason, permission name, address, ...).
    pub detail: Option<String>,
}

impl AuditEvent {
    fn canonical(&self) -> Vec<u8> {
        // Length-prefixed, Option-tagged encoding: immune to NUL-byte delimiter
        // collisions and distinguishes None from Some("").
        fn push_str(buf: &mut Vec<u8>, s: &str) {
            buf.extend_from_slice(&(s.len() as u32).to_be_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
        fn push_opt(buf: &mut Vec<u8>, opt: Option<&str>) {
            match opt {
                None => buf.push(0),
                Some(s) => {
                    buf.push(1);
                    push_str(buf, s);
                }
            }
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(&self.timestamp_ms.to_be_bytes());
        push_opt(&mut buf, self.actor.as_deref());
        push_str(&mut buf, &self.action);
        push_opt(&mut buf, self.target.as_deref());
        buf.push(match self.outcome {
            Outcome::Success => 1,
            Outcome::Failure => 0,
        });
        push_opt(&mut buf, self.detail.as_deref());
        buf
    }
}

/// One line of the audit file: the event plus the hash-chain link.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AuditRecord {
    event: AuditEvent,
    prev_hash: String,
    hash: String,
}

fn chain_hash(prev_hash: &str, event: &AuditEvent) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(event.canonical());
    let digest = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Append-only, hash-chained audit log backed by a file.
#[derive(Debug)]
pub struct AuditLog {
    path: PathBuf,
    inner: Mutex<AuditState>,
}

#[derive(Debug)]
struct AuditState {
    file: File,
    last_hash: String,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl AuditLog {
    /// Open (or create) the audit log at `dir/audit.log`, verifying the existing chain
    /// and truncating any crash-truncated final line before resuming.
    pub fn open(dir: &Path) -> Result<Self, BlockDBError> {
        std::fs::create_dir_all(dir)
            .map_err(|e| BlockDBError::StorageError(format!("create audit dir: {}", e)))?;
        let path = dir.join("audit.log");

        // Recover and verify existing records; truncate a crash-torn final line if present.
        let (records, valid_len, file_len) = Self::read_and_check_tail(&path)?;
        if valid_len < file_len {
            let f = OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|e| BlockDBError::StorageError(format!("truncate audit log: {}", e)))?;
            f.set_len(valid_len)
                .and_then(|_| f.sync_all())
                .map_err(|e| BlockDBError::StorageError(format!("truncate audit log: {}", e)))?;
        }

        // Verify chain integrity on open so new entries never chain onto a tampered log.
        let mut prev = GENESIS_HASH.to_string();
        for (i, rec) in records.iter().enumerate() {
            if rec.prev_hash != prev || chain_hash(&rec.prev_hash, &rec.event) != rec.hash {
                return Err(BlockDBError::BlockchainError(format!(
                    "audit chain broken at record {} on open",
                    i
                )));
            }
            prev = rec.hash.clone();
        }
        let last_hash = prev;

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| BlockDBError::StorageError(format!("open audit log: {}", e)))?;

        Ok(AuditLog {
            path,
            inner: Mutex::new(AuditState { file, last_hash }),
        })
    }

    fn read_and_check_tail(path: &Path) -> Result<(Vec<AuditRecord>, u64, u64), BlockDBError> {
        if !path.exists() {
            return Ok((Vec::new(), 0, 0));
        }
        let file =
            File::open(path).map_err(|e| BlockDBError::StorageError(format!("read audit: {}", e)))?;
        let file_len = file
            .metadata()
            .map_err(|e| BlockDBError::StorageError(format!("stat audit: {}", e)))?
            .len();
        let mut reader = BufReader::new(file);
        let mut records = Vec::new();
        let mut pos: u64 = 0;
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| BlockDBError::StorageError(format!("read audit: {}", e)))?;
            if n == 0 {
                break;
            }
            let next_pos = pos + n as u64;
            if line.trim().is_empty() {
                pos = next_pos;
                continue;
            }
            match serde_json::from_str::<AuditRecord>(&line) {
                Ok(rec) => {
                    records.push(rec);
                    pos = next_pos;
                }
                Err(e) => {
                    // Only tolerate an incomplete final line (no trailing newline at EOF).
                    if next_pos == file_len && !line.ends_with('\n') {
                        break;
                    }
                    return Err(BlockDBError::InvalidData(format!("corrupt audit record: {}", e)));
                }
            }
        }
        Ok((records, pos, file_len))
    }

    fn read_all(path: &Path) -> Result<Vec<AuditRecord>, BlockDBError> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let file =
            File::open(path).map_err(|e| BlockDBError::StorageError(format!("read audit: {}", e)))?;
        let mut records = Vec::new();
        for line in BufReader::new(file).lines() {
            let line = line.map_err(|e| BlockDBError::StorageError(format!("read audit: {}", e)))?;
            if line.trim().is_empty() {
                continue;
            }
            let rec: AuditRecord = serde_json::from_str(&line)
                .map_err(|e| BlockDBError::InvalidData(format!("corrupt audit record: {}", e)))?;
            records.push(rec);
        }
        Ok(records)
    }

    /// Append an event, linking it into the hash chain, and fsync it.
    pub fn record(&self, event: AuditEvent) -> Result<(), BlockDBError> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let prev_hash = st.last_hash.clone();
        let hash = chain_hash(&prev_hash, &event);
        let record = AuditRecord { event, prev_hash, hash: hash.clone() };
        let line = serde_json::to_string(&record)
            .map_err(|e| BlockDBError::InvalidData(format!("serialize audit record: {}", e)))?;
        st.file
            .write_all(line.as_bytes())
            .and_then(|_| st.file.write_all(b"\n"))
            .and_then(|_| st.file.sync_all())
            .map_err(|e| BlockDBError::StorageError(format!("write audit: {}", e)))?;
        st.last_hash = hash;
        Ok(())
    }

    /// Convenience constructor + record for common events.
    pub fn log(
        &self,
        action: &str,
        actor: Option<&str>,
        target: Option<&str>,
        outcome: Outcome,
        detail: Option<&str>,
    ) {
        let event = AuditEvent {
            timestamp_ms: now_ms(),
            actor: actor.map(|s| s.to_string()),
            action: action.to_string(),
            target: target.map(|s| s.to_string()),
            outcome,
            detail: detail.map(|s| s.to_string()),
        };
        if let Err(e) = self.record(event) {
            tracing::error!(error = %e, action, "failed to write audit record");
        }
    }

    /// Verify the hash chain over the whole log: every record must link to its
    /// predecessor and recompute to its stored hash. Returns the number of records
    /// verified, or an error at the first broken link.
    pub fn verify(&self) -> Result<usize, BlockDBError> {
        let records = Self::read_all(&self.path)?;
        let mut prev = GENESIS_HASH.to_string();
        for (i, rec) in records.iter().enumerate() {
            if rec.prev_hash != prev {
                return Err(BlockDBError::BlockchainError(format!(
                    "audit chain broken at record {}: prev_hash mismatch",
                    i
                )));
            }
            let expect = chain_hash(&rec.prev_hash, &rec.event);
            if expect != rec.hash {
                return Err(BlockDBError::BlockchainError(format!(
                    "audit chain broken at record {}: hash mismatch (tampered)",
                    i
                )));
            }
            prev = rec.hash.clone();
        }
        Ok(records.len())
    }

    /// Read back all events (for export / inspection).
    pub fn events(&self) -> Result<Vec<AuditEvent>, BlockDBError> {
        Ok(Self::read_all(&self.path)?.into_iter().map(|r| r.event).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn records_chain_and_verify() {
        let dir = TempDir::new().unwrap();
        let log = AuditLog::open(dir.path()).unwrap();
        log.log("auth.login", Some("alice"), None, Outcome::Success, None);
        log.log("auth.login", Some("mallory"), None, Outcome::Failure, Some("bad password"));
        log.log("permission.grant", Some("admin"), Some("bob"), Outcome::Success, Some("Write"));
        assert_eq!(log.verify().unwrap(), 3);
        assert_eq!(log.events().unwrap().len(), 3);
    }

    #[test]
    fn chain_resumes_across_reopen() {
        let dir = TempDir::new().unwrap();
        {
            let log = AuditLog::open(dir.path()).unwrap();
            log.log("a", None, None, Outcome::Success, None);
        }
        let log2 = AuditLog::open(dir.path()).unwrap();
        log2.log("b", None, None, Outcome::Success, None);
        assert_eq!(log2.verify().unwrap(), 2);
    }

    #[test]
    fn tampering_is_detected() {
        let dir = TempDir::new().unwrap();
        {
            let log = AuditLog::open(dir.path()).unwrap();
            log.log("auth.login", Some("alice"), None, Outcome::Success, None);
            log.log("gdpr.erase", Some("admin"), Some("alice"), Outcome::Success, None);
        }
        // Tamper: rewrite the file flipping an outcome in the first record.
        let path = dir.path().join("audit.log");
        let content = std::fs::read_to_string(&path).unwrap();
        let tampered = content.replacen("\"success\"", "\"failure\"", 1);
        assert_ne!(content, tampered);
        std::fs::write(&path, tampered).unwrap();

        // Fail-fast: opening a tampered audit log is rejected immediately.
        assert!(
            AuditLog::open(dir.path()).is_err(),
            "tampering must be detected on open"
        );
    }
}
