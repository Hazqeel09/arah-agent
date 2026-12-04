//! Append-only tree JSONL session store with an exact 256-byte O(1) mutable title header
//! slot, automatic SHA-256 blob spill, and pure branch-aware `derive_messages()`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use arah_tape::sha256_hex;
use arah_types::{ArahError, Result, ToolCallRequest};

pub const HEADER_SLOT_BYTES: usize = 256;
pub const DEFAULT_BLOB_SPILL_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHeader {
    pub _header: bool,
    pub session_id: String,
    pub title: String,
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub kind: String,
    pub role: String,
    pub content: String,
    pub timestamp_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_ref: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl ChatMessage {
    pub fn simple(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            entry_id: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }
}

/// Tree-structured JSONL session file backed by an O(1) 256-byte title header and blob store.
#[derive(Debug)]
pub struct SessionStore {
    session_id: String,
    path: PathBuf,
    blobs_dir: PathBuf,
    spill_threshold_bytes: usize,
    entries: Vec<SessionEntry>,
    index: HashMap<String, usize>,
    head_id: Option<String>,
    title: String,
    created_ms: u64,
}

impl SessionStore {
    pub fn open_or_create(
        dir: impl AsRef<Path>,
        session_id: Option<&str>,
        initial_title: &str,
    ) -> Result<Self> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)?;
        let blobs_dir = dir.join("blobs");
        let sid = session_id
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("sess_{}", Uuid::new_v4().simple()));
        let path = dir.join(format!("{sid}.jsonl"));

        if path.exists() {
            Self::load_existing(path, blobs_dir, DEFAULT_BLOB_SPILL_BYTES)
        } else {
            let created_ms = now_ms();
            let header_line = encode_header_slot(&sid, initial_title, created_ms)?;
            let mut f = File::create(&path)?;
            f.write_all(&header_line)?;
            f.flush()?;
            Ok(Self {
                session_id: sid,
                path,
                blobs_dir,
                spill_threshold_bytes: DEFAULT_BLOB_SPILL_BYTES,
                entries: Vec::new(),
                index: HashMap::new(),
                head_id: None,
                title: sanitize_title(initial_title),
                created_ms,
            })
        }
    }

    pub fn with_spill_threshold(mut self, bytes: usize) -> Self {
        self.spill_threshold_bytes = bytes;
        self
    }

    fn load_existing(
        path: PathBuf,
        blobs_dir: PathBuf,
        spill_threshold_bytes: usize,
    ) -> Result<Self> {
        let file = File::open(&path)?;
        let mut reader = BufReader::new(file);
        let mut first_line = String::new();
        reader.read_line(&mut first_line)?;
        let header: SessionHeader = serde_json::from_str(first_line.trim())?;

        let mut entries = Vec::new();
        let mut index = HashMap::new();
        let mut head_id = None;
        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: SessionEntry = serde_json::from_str(trimmed)?;
            let idx = entries.len();
            head_id = Some(entry.id.clone());
            index.insert(entry.id.clone(), idx);
            entries.push(entry);
        }

        Ok(Self {
            session_id: header.session_id,
            path,
            blobs_dir,
            spill_threshold_bytes,
            entries,
            index,
            head_id,
            title: header.title,
            created_ms: header.created_ms,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn head_id(&self) -> Option<&str> {
        self.head_id.as_deref()
    }

    pub fn entries(&self) -> &[SessionEntry] {
        &self.entries
    }

    /// Lists all sessions in `dir` in O(sessions) by reading ONLY the first 256-byte header line.
    pub fn list_sessions(dir: impl AsRef<Path>) -> Result<Vec<SessionHeader>> {
        let mut headers = Vec::new();
        let Ok(entries) = fs::read_dir(dir.as_ref()) else {
            return Ok(headers);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            if let Ok(file) = File::open(&path) {
                let mut reader = BufReader::new(file);
                let mut first_line = String::new();
                if reader.read_line(&mut first_line).is_ok()
                    && let Ok(hdr) = serde_json::from_str::<SessionHeader>(first_line.trim())
                {
                    headers.push(hdr);
                }
            }
        }
        headers.sort_by_key(|a| std::cmp::Reverse(a.created_ms));
        Ok(headers)
    }

    /// Moves the active branch head to an earlier entry ID (non-destructive tree branching).
    pub fn branch_from(&mut self, entry_id: &str) -> Result<()> {
        if !self.index.contains_key(entry_id) {
            return Err(ArahError::Runtime(format!(
                "unknown session entry '{entry_id}' for branching"
            )));
        }
        self.head_id = Some(entry_id.to_string());
        Ok(())
    }

    /// Updates the session title in O(1) by overwriting ONLY the fixed 256-byte header slot.
    pub fn set_title_o1(&mut self, new_title: &str) -> Result<()> {
        let slot = encode_header_slot(&self.session_id, new_title, self.created_ms)?;
        let mut file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&slot)?;
        file.flush()?;
        let parsed: SessionHeader = serde_json::from_slice(&slot)?;
        self.title = parsed.title;
        Ok(())
    }

    /// Appends a new node under `parent_id` (defaults to current `head_id`), spilling
    /// oversized contents to `blobs/<sha256>.blob` transparently.
    pub fn append(
        &mut self,
        kind: impl Into<String>,
        role: impl Into<String>,
        content: impl Into<String>,
        parent_id: Option<String>,
        metadata: BTreeMap<String, serde_json::Value>,
    ) -> Result<SessionEntry> {
        let raw_content = content.into();
        let (stored_content, blob_ref) = if raw_content.len() > self.spill_threshold_bytes {
            let sha = sha256_hex(raw_content.as_bytes());
            fs::create_dir_all(&self.blobs_dir)?;
            let blob_path = self.blobs_dir.join(format!("{sha}.blob"));
            if !blob_path.exists() {
                fs::write(&blob_path, raw_content.as_bytes())?;
            }
            let preview: String = raw_content.chars().take(200).collect();
            (
                format!(
                    "[spilled blob sha256:{sha} bytes:{}] {preview}",
                    raw_content.len()
                ),
                Some(sha),
            )
        } else {
            (raw_content, None)
        };

        let entry = SessionEntry {
            id: format!("e_{}", Uuid::new_v4().simple()),
            parent_id: parent_id.or_else(|| self.head_id.clone()),
            kind: kind.into(),
            role: role.into(),
            content: stored_content,
            timestamp_ms: now_ms(),
            blob_ref,
            metadata,
        };

        let mut line = serde_json::to_string(&entry)?;
        line.push('\n');
        let mut f = OpenOptions::new().append(true).open(&self.path)?;
        f.write_all(line.as_bytes())?;
        f.flush()?;

        let idx = self.entries.len();
        self.index.insert(entry.id.clone(), idx);
        self.head_id = Some(entry.id.clone());
        self.entries.push(entry.clone());
        Ok(entry)
    }

    /// Reads the original full content of an entry, transparently re-hydrating spilled blobs.
    pub fn resolve_content(&self, entry: &SessionEntry) -> Result<String> {
        if let Some(sha) = &entry.blob_ref {
            let path = self.blobs_dir.join(format!("{sha}.blob"));
            return Ok(fs::read_to_string(path)?);
        }
        Ok(entry.content.clone())
    }

    /// Pure projection walking parent links from `leaf_id` (or `head_id`) back to root,
    /// returning chronological chat messages for that branch.
    pub fn derive_messages(&self, leaf_id: Option<&str>) -> Result<Vec<ChatMessage>> {
        let Some(start) = leaf_id.or(self.head_id.as_deref()) else {
            return Ok(Vec::new());
        };
        let mut chain = Vec::new();
        let mut cur = Some(start.to_string());
        let mut steps = 0;
        while let Some(id) = cur {
            steps += 1;
            if steps > self.entries.len() + 1 {
                return Err(ArahError::Runtime(format!(
                    "cycle detected in session tree at '{id}'"
                )));
            }
            let Some(&idx) = self.index.get(&id) else {
                break;
            };
            let entry = &self.entries[idx];
            if entry.kind == "message" || entry.kind == "compaction_summary" {
                let full = self.resolve_content(entry)?;
                let tool_calls: Vec<ToolCallRequest> = entry
                    .metadata
                    .get("tool_calls")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let tool_call_id = entry
                    .metadata
                    .get("tool_call_id")
                    .and_then(serde_json::Value::as_str)
                    .map(ToString::to_string);
                let tool_name = entry
                    .metadata
                    .get("tool_name")
                    .and_then(serde_json::Value::as_str)
                    .map(ToString::to_string);
                chain.push(ChatMessage {
                    role: entry.role.clone(),
                    content: full,
                    entry_id: Some(entry.id.clone()),
                    tool_calls,
                    tool_call_id,
                    tool_name,
                });
            }
            cur = entry.parent_id.clone();
        }
        chain.reverse();
        Ok(chain)
    }
}

fn sanitize_title(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ").trim().to_string()
}

/// Encodes the session header into EXACTLY 256 bytes (255 payload/space bytes + `\n`),
/// truncating UTF-8 titles cleanly on char boundaries so multi-byte characters never split.
fn encode_header_slot(
    session_id: &str,
    raw_title: &str,
    created_ms: u64,
) -> Result<[u8; HEADER_SLOT_BYTES]> {
    let mut title = sanitize_title(raw_title);
    loop {
        let header = SessionHeader {
            _header: true,
            session_id: session_id.to_string(),
            title: title.clone(),
            created_ms,
        };
        let json = serde_json::to_string(&header)?;
        if json.len() < HEADER_SLOT_BYTES {
            let mut buf = [b' '; HEADER_SLOT_BYTES];
            buf[..json.len()].copy_from_slice(json.as_bytes());
            buf[HEADER_SLOT_BYTES - 1] = b'\n';
            return Ok(buf);
        }
        if title.is_empty() {
            return Err(ArahError::Runtime(format!(
                "session_id '{session_id}' too long to fit in {HEADER_SLOT_BYTES}-byte header slot"
            )));
        }
        // Drop one Unicode scalar value from the end and retry
        title.pop();
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
