//! `OneProducer` UID allocator and non-Markov `TapeStore` (`Drop != Discard`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use arah_types::{ArahError, Result};

/// Deterministic monotonic UID allocator for tape slots and terms.
#[derive(Debug)]
pub struct UidAllocator {
    namespace: String,
    counter: AtomicU64,
}

impl Default for UidAllocator {
    fn default() -> Self {
        Self::new("tape")
    }
}

impl UidAllocator {
    pub fn new(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            counter: AtomicU64::new(0),
        }
    }

    pub fn alloc(&self, prefix: &str) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let clean = if prefix.trim().is_empty() {
            "slot"
        } else {
            prefix.trim()
        };
        format!("{}:{}:{n:06}", self.namespace, clean)
    }
}

/// Metadata record for a slot stored in [`TapeStore`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TapeEntry {
    pub uid: String,
    pub producer_id: String,
    pub chain_id: String,
    pub value_type: String,
    pub sha256: String,
    pub byte_len: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spilled_path: Option<PathBuf>,
    #[serde(default)]
    pub is_binary: bool,
    #[serde(default)]
    pub dropped: bool,
    #[serde(default)]
    pub non_markov_protected: bool,
    #[serde(default)]
    pub live_consumers: BTreeSet<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// In-memory + disk-spill blob store enforcing `OneProducer` and non-Markov
/// `Drop != Discard` liveness semantics.
#[derive(Debug)]
pub struct TapeStore {
    allocator: UidAllocator,
    spill_dir: PathBuf,
    spill_threshold_bytes: usize,
    entries: BTreeMap<String, TapeEntry>,
    inline_values: BTreeMap<String, serde_json::Value>,
    inline_bytes: BTreeMap<String, Vec<u8>>,
}

impl TapeStore {
    pub fn new(spill_dir: impl AsRef<Path>, spill_threshold_bytes: usize) -> Self {
        Self {
            allocator: UidAllocator::new("tape"),
            spill_dir: spill_dir.as_ref().to_path_buf(),
            spill_threshold_bytes,
            entries: BTreeMap::new(),
            inline_values: BTreeMap::new(),
            inline_bytes: BTreeMap::new(),
        }
    }

    pub fn alloc_uid(&self, prefix: &str) -> String {
        self.allocator.alloc(prefix)
    }

    /// Store a JSON value under a unique `uid`. Enforces `OneProducer`: inserting
    /// an already-existing UID fails with [`ArahError::Tape`].
    pub fn put_value(
        &mut self,
        uid: Option<String>,
        producer_id: impl Into<String>,
        chain_id: impl Into<String>,
        value_type: impl Into<String>,
        value: serde_json::Value,
        non_markov_protected: bool,
    ) -> Result<TapeEntry> {
        let uid = uid.unwrap_or_else(|| self.allocator.alloc("val"));
        if self.entries.contains_key(&uid) {
            return Err(ArahError::Tape(format!(
                "OneProducer violation: tape UID '{uid}' already exists"
            )));
        }
        let encoded = serde_json::to_vec(&value)?;
        let sha = sha256_hex(&encoded);
        let byte_len = encoded.len();
        let spilled_path = if byte_len > self.spill_threshold_bytes {
            Some(self.write_spill_blob(&sha, &encoded)?)
        } else {
            self.inline_values.insert(uid.clone(), value);
            None
        };

        let entry = TapeEntry {
            uid: uid.clone(),
            producer_id: producer_id.into(),
            chain_id: chain_id.into(),
            value_type: value_type.into(),
            sha256: sha,
            byte_len,
            spilled_path,
            is_binary: false,
            dropped: false,
            non_markov_protected,
            live_consumers: BTreeSet::new(),
            metadata: BTreeMap::new(),
        };
        self.entries.insert(uid, entry.clone());
        Ok(entry)
    }

    /// Store raw bytes (e.g., large tensors, binary models, PDB coordinates) under a UID.
    pub fn put_bytes(
        &mut self,
        uid: Option<String>,
        producer_id: impl Into<String>,
        chain_id: impl Into<String>,
        value_type: impl Into<String>,
        bytes: Vec<u8>,
        non_markov_protected: bool,
    ) -> Result<TapeEntry> {
        let uid = uid.unwrap_or_else(|| self.allocator.alloc("blob"));
        if self.entries.contains_key(&uid) {
            return Err(ArahError::Tape(format!(
                "OneProducer violation: tape UID '{uid}' already exists"
            )));
        }
        let sha = sha256_hex(&bytes);
        let byte_len = bytes.len();
        let spilled_path = if byte_len > self.spill_threshold_bytes {
            Some(self.write_spill_blob(&sha, &bytes)?)
        } else {
            self.inline_bytes.insert(uid.clone(), bytes);
            None
        };

        let entry = TapeEntry {
            uid: uid.clone(),
            producer_id: producer_id.into(),
            chain_id: chain_id.into(),
            value_type: value_type.into(),
            sha256: sha,
            byte_len,
            spilled_path,
            is_binary: true,
            dropped: false,
            non_markov_protected,
            live_consumers: BTreeSet::new(),
            metadata: BTreeMap::new(),
        };
        self.entries.insert(uid, entry.clone());
        Ok(entry)
    }

    fn write_spill_blob(&self, sha: &str, bytes: &[u8]) -> Result<PathBuf> {
        fs::create_dir_all(&self.spill_dir)?;
        let path = self.spill_dir.join(format!("{sha}.blob"));
        if path.is_file()
            && let Ok(existing) = fs::read(&path)
            && sha256_hex(&existing) == sha
        {
            return Ok(path);
        }
        // Atomic temp-file write + fsync + rename so SIGKILL can never leave a torn blob
        let tmp_name = format!(
            ".{sha}.{}.tmp",
            self.allocator.counter.fetch_add(1, Ordering::Relaxed)
        );
        let tmp_path = self.spill_dir.join(tmp_name);
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if let Err(e) = fs::rename(&tmp_path, &path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        Ok(path)
    }

    fn read_verified_blob(&self, path: &Path, expected_sha: &str, uid: &str) -> Result<Vec<u8>> {
        let raw = fs::read(path)?;
        let actual = sha256_hex(&raw);
        if actual != expected_sha {
            return Err(ArahError::Security(format!(
                "TapeStore blob integrity mismatch for UID '{uid}': expected sha256 {expected_sha}, actual {actual}"
            )));
        }
        Ok(raw)
    }

    /// Atomically persists the TapeStore entry manifest (and inline values) to disk for
    /// restart / hibernation recovery.
    pub fn save_manifest(&self) -> Result<PathBuf> {
        fs::create_dir_all(&self.spill_dir)?;
        let manifest_path = self.spill_dir.join("tape_manifest.json");
        let tmp_path = self.spill_dir.join(".tape_manifest.json.tmp");
        let payload = serde_json::json!({
            "entries": self.entries,
            "inline_values": self.inline_values,
        });
        let raw = serde_json::to_vec_pretty(&payload)?;
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(&raw)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, &manifest_path)?;
        Ok(manifest_path)
    }

    /// Loads an existing `TapeStore` manifest from `spill_dir` if present.
    pub fn load_or_new(spill_dir: impl AsRef<Path>, spill_threshold_bytes: usize) -> Result<Self> {
        let dir = spill_dir.as_ref();
        let manifest_path = dir.join("tape_manifest.json");
        let mut store = Self::new(dir, spill_threshold_bytes);
        if manifest_path.is_file() {
            let raw = fs::read_to_string(&manifest_path)?;
            let parsed: serde_json::Value = serde_json::from_str(&raw)?;
            if let Some(entries_v) = parsed.get("entries") {
                store.entries = serde_json::from_value(entries_v.clone())?;
            }
            if let Some(inline_v) = parsed.get("inline_values") {
                store.inline_values = serde_json::from_value(inline_v.clone())?;
            }
        }
        Ok(store)
    }

    /// Register a consumer grabbing a tape slot.
    pub fn grab(&mut self, uid: &str, consumer_id: impl Into<String>) -> Result<TapeEntry> {
        let entry = self
            .entries
            .get_mut(uid)
            .ok_or_else(|| ArahError::Tape(format!("unknown tape UID '{uid}'")))?;
        entry.live_consumers.insert(consumer_id.into());
        Ok(entry.clone())
    }

    /// Release a consumer once it has finished reading the slot.
    pub fn release_consumer(&mut self, uid: &str, consumer_id: &str) -> Result<()> {
        let entry = self
            .entries
            .get_mut(uid)
            .ok_or_else(|| ArahError::Tape(format!("unknown tape UID '{uid}'")))?;
        entry.live_consumers.remove(consumer_id);
        Ok(())
    }

    /// Non-Markov `Drop`: marks the slot as dropped onto the tape (`Drop != Discard`).
    /// Its value stays preserved so downstream consumers or non-Markov readers can still
    /// read it, and context compaction MUST keep it referenced via [`Self::live_drop_uids`].
    pub fn drop_slot(&mut self, uid: &str) -> Result<TapeEntry> {
        let entry = self
            .entries
            .get_mut(uid)
            .ok_or_else(|| ArahError::Tape(format!("unknown tape UID '{uid}'")))?;
        entry.dropped = true;
        entry.non_markov_protected = true;
        Ok(entry.clone())
    }

    /// Destructive `Discard`: removes the slot's payload ONLY if no live consumers or
    /// non-Markov drop protections remain. Fails closed otherwise.
    pub fn discard_slot(&mut self, uid: &str, force: bool) -> Result<()> {
        let entry = self
            .entries
            .get(uid)
            .ok_or_else(|| ArahError::Tape(format!("unknown tape UID '{uid}'")))?;
        if !force && (!entry.live_consumers.is_empty() || entry.non_markov_protected) {
            return Err(ArahError::Tape(format!(
                "cannot discard live/non-Markov-protected tape UID '{uid}' (consumers={:?}, protected={})",
                entry.live_consumers, entry.non_markov_protected
            )));
        }
        self.entries.remove(uid);
        self.inline_values.remove(uid);
        self.inline_bytes.remove(uid);
        Ok(())
    }

    /// Returns UIDs that are non-Markov protected or still have active consumers.
    /// Context compaction uses this set so dropped tape handles are never pruned.
    pub fn live_drop_uids(&self) -> BTreeSet<String> {
        self.entries
            .values()
            .filter(|e| e.dropped || e.non_markov_protected || !e.live_consumers.is_empty())
            .map(|e| e.uid.clone())
            .collect()
    }

    pub fn get_entry(&self, uid: &str) -> Option<&TapeEntry> {
        self.entries.get(uid)
    }

    pub fn list_entries(&self) -> Vec<TapeEntry> {
        self.entries.values().cloned().collect()
    }

    pub fn get_value(&self, uid: &str) -> Result<serde_json::Value> {
        let entry = self
            .entries
            .get(uid)
            .ok_or_else(|| ArahError::Tape(format!("unknown tape UID '{uid}'")))?;
        if let Some(v) = self.inline_values.get(uid) {
            return Ok(v.clone());
        }
        if let Some(path) = &entry.spilled_path {
            let raw = self.read_verified_blob(path, &entry.sha256, uid)?;
            if entry.is_binary {
                return Ok(serde_json::json!({
                    "uid": uid,
                    "sha256": entry.sha256,
                    "byte_len": raw.len(),
                    "value_type": entry.value_type,
                }));
            }
            let parsed: serde_json::Value = serde_json::from_slice(&raw)?;
            return Ok(parsed);
        }
        if let Some(bytes) = self.inline_bytes.get(uid) {
            return Ok(serde_json::json!({
                "uid": uid,
                "sha256": entry.sha256,
                "byte_len": bytes.len(),
                "value_type": entry.value_type,
            }));
        }
        Err(ArahError::Tape(format!(
            "tape UID '{uid}' has no readable JSON payload"
        )))
    }

    pub fn get_bytes(&self, uid: &str) -> Result<Vec<u8>> {
        let entry = self
            .entries
            .get(uid)
            .ok_or_else(|| ArahError::Tape(format!("unknown tape UID '{uid}'")))?;
        if let Some(b) = self.inline_bytes.get(uid) {
            return Ok(b.clone());
        }
        if let Some(v) = self.inline_values.get(uid) {
            return Ok(serde_json::to_vec(v)?);
        }
        if let Some(path) = &entry.spilled_path {
            return self.read_verified_blob(path, &entry.sha256, uid);
        }
        Err(ArahError::Tape(format!(
            "tape UID '{uid}' has no readable byte payload"
        )))
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}
