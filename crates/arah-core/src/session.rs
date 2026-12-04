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
pub const DEFAULT_BLOB_SPILL_BYTES: usize = 128 * 1024;

fn is_false(v: &bool) -> bool {
    !*v
}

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
    /// Preserved chain-of-thought (`reasoning_content` for DeepSeek-R1/V3.2 or `thinking` for Claude)
    /// across multi-turn tool-calling loops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Optional cryptographic thinking signature (Anthropic extended thinking).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    /// Marks transient per-turn harness injections (`[harness]` resource meter, dynamic digest)
    /// that must sit AFTER prompt-cache breakpoints so persistent prefixes stay 100% KV-cached.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ephemeral: bool,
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
            reasoning_content: None,
            thinking_signature: None,
            ephemeral: false,
        }
    }

    pub fn ephemeral_user(content: impl Into<String>) -> Self {
        let mut msg = Self::simple("user", content);
        msg.ephemeral = true;
        msg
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

/// Validates a session identifier against path traversal and control-character injection.
pub fn validate_session_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(ArahError::Security(format!(
            "invalid session_id '{raw}': must match [A-Za-z0-9_-]{{1,128}}"
        )));
    }
    Ok(trimmed.to_string())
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
        let sid = match session_id.filter(|s| !s.trim().is_empty()) {
            Some(raw) => validate_session_id(raw)?,
            None => format!("sess_{}", Uuid::new_v4().simple()),
        };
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

    /// Read-only opener for an existing session ID (never creates files on disk!).
    pub fn open_existing(dir: impl AsRef<Path>, session_id: &str) -> Result<Self> {
        let sid = validate_session_id(session_id)?;
        let dir = dir.as_ref();
        let path = dir.join(format!("{sid}.jsonl"));
        if !path.is_file() {
            return Err(ArahError::Runtime(format!("session '{sid}' not found")));
        }
        Self::load_existing(path, dir.join("blobs"), DEFAULT_BLOB_SPILL_BYTES)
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
        let raw_bytes = fs::read(&path)?;
        let mut first_nl = raw_bytes.iter().position(|&b| b == b'\n');
        if first_nl.is_none() && !raw_bytes.is_empty() {
            first_nl = Some(raw_bytes.len());
        }
        let Some(hdr_end) = first_nl else {
            return Err(ArahError::Runtime(format!(
                "session file '{}' is empty",
                path.display()
            )));
        };
        let hdr_str = std::str::from_utf8(&raw_bytes[..hdr_end])
            .map_err(|e| ArahError::Runtime(format!("corrupt session header UTF-8: {e}")))?;
        let header: SessionHeader = serde_json::from_str(hdr_str.trim())?;

        let mut entries = Vec::new();
        let mut index = HashMap::new();
        let mut head_id = None;
        let mut valid_byte_end = (hdr_end + 1).min(raw_bytes.len());
        let mut tail_is_torn = false;

        let mut pos = valid_byte_end;
        while pos < raw_bytes.len() {
            let line_end_rel = raw_bytes[pos..].iter().position(|&b| b == b'\n');
            let (slice, next_pos, is_final_unterminated) = match line_end_rel {
                Some(rel) => (&raw_bytes[pos..pos + rel], pos + rel + 1, false),
                None => (&raw_bytes[pos..], raw_bytes.len(), true),
            };
            let is_last_line = next_pos >= raw_bytes.len();
            match std::str::from_utf8(slice) {
                Ok(s) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        valid_byte_end = next_pos;
                        pos = next_pos;
                        continue;
                    }
                    match serde_json::from_str::<SessionEntry>(trimmed) {
                        Ok(entry) => {
                            let idx = entries.len();
                            head_id = Some(entry.id.clone());
                            index.insert(entry.id.clone(), idx);
                            entries.push(entry);
                            valid_byte_end = next_pos;
                        }
                        Err(e) if is_final_unterminated || (is_last_line && e.is_eof()) => {
                            // SIGKILL torn-tail recovery (inspired by prime-agent/pa-daemon/journal.rs)
                            tail_is_torn = true;
                            break;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(_) if is_final_unterminated || is_last_line => {
                    tail_is_torn = true;
                    break;
                }
                Err(e) => {
                    return Err(ArahError::Runtime(format!(
                        "mid-file corrupt UTF-8 in session '{}': {e}",
                        path.display()
                    )));
                }
            }
            pos = next_pos;
        }

        if tail_is_torn {
            let f = OpenOptions::new().write(true).open(&path)?;
            f.set_len(valid_byte_end as u64)?;
            f.sync_all()?;
        }

        let mut store = Self {
            session_id: header.session_id,
            path,
            blobs_dir,
            spill_threshold_bytes,
            entries,
            index,
            head_id,
            title: header.title,
            created_ms: header.created_ms,
        };
        let _ = store.repair_dangling_tool_calls();
        Ok(store)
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

    pub fn session_dir(&self) -> PathBuf {
        self.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Persists a Tape-safe compaction checkpoint entry so future `derive_model_messages` calls
    /// stop walking older ancestors at this boundary (keeping post-compaction KV cache 100% warm
    /// while preserving full immutable history on disk!).
    pub fn append_compaction_checkpoint(
        &mut self,
        summary: impl Into<String>,
        live_drop_uids: &[String],
    ) -> Result<SessionEntry> {
        let mut meta = BTreeMap::new();
        meta.insert("is_checkpoint".to_string(), serde_json::Value::Bool(true));
        if !live_drop_uids.is_empty() {
            meta.insert(
                "preserved_tape_uids".to_string(),
                serde_json::to_value(live_drop_uids)?,
            );
        }
        self.append("compaction_summary", "user", summary, None, meta)
    }

    /// Persists a Tape-safe compaction checkpoint AND re-appends the verbatim recent tail
    /// messages (never splitting an `assistant(tool_calls) -> tool` group and never dropping
    /// recent work) so future `derive_model_messages()` calls permanently shrink history to
    /// `[checkpoint_summary, ...recent_tail]` and older pre-compaction turns can never resurrect.
    pub fn append_compaction_checkpoint_preserving_tail(
        &mut self,
        summary: &str,
        live_drop_uids: &[String],
        tail_messages: &[ChatMessage],
    ) -> Result<SessionEntry> {
        let non_ephemeral: Vec<ChatMessage> = tail_messages
            .iter()
            .filter(|m| !m.ephemeral)
            .cloned()
            .collect();
        let sanitized_tail = sanitize_model_messages(non_ephemeral);

        let checkpoint = self.append_compaction_checkpoint(summary, live_drop_uids)?;
        for msg in sanitized_tail {
            let mut meta = msg
                .entry_id
                .as_deref()
                .and_then(|eid| self.index.get(eid))
                .map(|&idx| self.entries[idx].metadata.clone())
                .unwrap_or_default();
            meta.remove("is_checkpoint");
            meta.insert(
                "compaction_preserved_tail".to_string(),
                serde_json::Value::Bool(true),
            );
            if msg.tool_calls.is_empty() {
                meta.remove("tool_calls");
            } else {
                meta.insert(
                    "tool_calls".to_string(),
                    serde_json::to_value(&msg.tool_calls)?,
                );
            }
            match &msg.tool_call_id {
                Some(id) => {
                    meta.insert(
                        "tool_call_id".to_string(),
                        serde_json::Value::String(id.clone()),
                    );
                }
                None => {
                    meta.remove("tool_call_id");
                }
            }
            match &msg.tool_name {
                Some(name) => {
                    meta.insert(
                        "tool_name".to_string(),
                        serde_json::Value::String(name.clone()),
                    );
                }
                None => {
                    meta.remove("tool_name");
                }
            }
            match &msg.reasoning_content {
                Some(rc) => {
                    meta.insert(
                        "reasoning_content".to_string(),
                        serde_json::Value::String(rc.clone()),
                    );
                }
                None => {
                    meta.remove("reasoning_content");
                }
            }
            match &msg.thinking_signature {
                Some(sig) => {
                    meta.insert(
                        "thinking_signature".to_string(),
                        serde_json::Value::String(sig.clone()),
                    );
                }
                None => {
                    meta.remove("thinking_signature");
                }
            }
            self.append("message", msg.role, msg.content, None, meta)?;
        }
        Ok(checkpoint)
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

    /// Moves the active branch head to an earlier entry ID (non-destructive tree branching)
    /// and repairs any dangling tool calls at the fork point.
    pub fn branch_from(&mut self, entry_id: &str) -> Result<()> {
        if !self.index.contains_key(entry_id) {
            return Err(ArahError::Runtime(format!(
                "unknown session entry '{entry_id}' for branching"
            )));
        }
        self.head_id = Some(entry_id.to_string());
        let _ = self.repair_dangling_tool_calls()?;
        Ok(())
    }

    /// Repairs unclosed `assistant(tool_calls)` directly at the active tail of the current
    /// branch by appending deterministic synthetic `role = "tool"` closers (`TOOL_OUTCOME_UNKNOWN`).
    /// If a non-tool message (e.g., a user/steering message) already intervened after an earlier
    /// unclosed `assistant`, this does NOT append an orphaned `role = "tool"` after that message;
    /// instead, `derive_model_messages` strips dangling `tool_calls` lacking adjacent tool results.
    pub fn repair_dangling_tool_calls(&mut self) -> Result<usize> {
        let msgs = self.derive_raw_branch(None, false)?;
        let mut tail_closed_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut pending: Vec<(String, String)> = Vec::new();
        for m in msgs.iter().rev() {
            if m.role == "tool" {
                if let Some(cid) = &m.tool_call_id {
                    tail_closed_ids.insert(cid.clone());
                }
                continue;
            }
            if m.role == "assistant" && !m.tool_calls.is_empty() {
                let mut seen_pending: std::collections::HashSet<&str> =
                    std::collections::HashSet::new();
                for tc in &m.tool_calls {
                    if !tail_closed_ids.contains(&tc.call_id)
                        && seen_pending.insert(tc.call_id.as_str())
                    {
                        pending.push((tc.call_id.clone(), tc.name.clone()));
                    }
                }
            }
            break;
        }
        let mut repaired = 0;
        for (call_id, tool_name) in pending {
            let mut meta = BTreeMap::new();
            meta.insert(
                "tool_call_id".to_string(),
                serde_json::Value::String(call_id),
            );
            meta.insert(
                "tool_name".to_string(),
                serde_json::Value::String(tool_name),
            );
            meta.insert(
                "synthetic_repair".to_string(),
                serde_json::Value::Bool(true),
            );
            let body = serde_json::json!({
                "ok": false,
                "error": "TOOL_OUTCOME_UNKNOWN: session crashed or branched before this tool call returned; inspect workspace state before retrying."
            })
            .to_string();
            self.append("message", "tool", body, None, meta)?;
            repaired += 1;
        }
        Ok(repaired)
    }

    /// Reads a content-addressed spilled session blob by 64-hex SHA-256 digest and verifies
    /// its cryptographic SHA-256 integrity on every read!
    pub fn read_blob(&self, sha256: &str) -> Result<String> {
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ArahError::Security(format!(
                "invalid session blob digest '{sha256}'"
            )));
        }
        let path = self.blobs_dir.join(format!("{sha256}.blob"));
        if !path.is_file() {
            return Err(ArahError::Runtime(format!(
                "session blob '{sha256}' not found"
            )));
        }
        let raw = fs::read(&path)?;
        let actual = sha256_hex(&raw);
        if actual != sha256 {
            return Err(ArahError::Security(format!(
                "session blob integrity mismatch for '{sha256}': actual sha256 {actual}"
            )));
        }
        String::from_utf8(raw)
            .map_err(|e| ArahError::Runtime(format!("session blob '{sha256}' invalid UTF-8: {e}")))
    }

    /// Updates the session title in O(1) by overwriting ONLY the fixed 256-byte header slot,
    /// after verifying line 1 is genuinely 256 bytes so line 2 can never be corrupted.
    pub fn set_title_o1(&mut self, new_title: &str) -> Result<()> {
        let mut file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        let mut first_slot = [0u8; HEADER_SLOT_BYTES];
        use std::io::Read;
        file.read_exact(&mut first_slot)?;
        if first_slot[HEADER_SLOT_BYTES - 1] != b'\n' {
            return Err(ArahError::Runtime(format!(
                "session '{}' header slot is not {HEADER_SLOT_BYTES}-byte aligned",
                self.session_id
            )));
        }
        let slot = encode_header_slot(&self.session_id, new_title, self.created_ms)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&slot)?;
        file.sync_data()?;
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
            let valid_existing =
                blob_path.is_file() && fs::read(&blob_path).is_ok_and(|b| sha256_hex(&b) == sha);
            if !valid_existing {
                let tmp_path = self
                    .blobs_dir
                    .join(format!(".{sha}.{}.tmp", Uuid::new_v4().simple()));
                let mut bf = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&tmp_path)?;
                bf.write_all(raw_content.as_bytes())?;
                bf.sync_all()?;
                drop(bf);
                if let Err(e) = fs::rename(&tmp_path, &blob_path) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(e.into());
                }
            }
            let head_preview: String = raw_content.chars().take(1200).collect();
            let char_count = raw_content.chars().count();
            let tail_preview: String = if char_count > 1600 {
                raw_content
                    .chars()
                    .skip(char_count.saturating_sub(400))
                    .collect()
            } else {
                String::new()
            };
            let stub = if tail_preview.is_empty() {
                format!(
                    "[spilled blob uri:session://blob/{sha} bytes:{}] {head_preview}",
                    raw_content.len()
                )
            } else {
                format!(
                    "[spilled blob uri:session://blob/{sha} bytes:{} - call vfs_read on URI for full content]\n{head_preview}\n[... omitted {} chars ...]\n{tail_preview}",
                    raw_content.len(),
                    char_count.saturating_sub(1600)
                )
            };
            (stub, Some(sha))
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
        f.sync_data()?;

        let idx = self.entries.len();
        self.index.insert(entry.id.clone(), idx);
        self.head_id = Some(entry.id.clone());
        self.entries.push(entry.clone());
        Ok(entry)
    }

    /// Reads the original full content of an entry, transparently re-hydrating and SHA-256
    /// verifying any spilled blob.
    pub fn resolve_content(&self, entry: &SessionEntry) -> Result<String> {
        if let Some(sha) = &entry.blob_ref {
            return self.read_blob(sha);
        }
        Ok(entry.content.clone())
    }

    /// Pure projection walking parent links from `leaf_id` (or `head_id`) back to root,
    /// returning chronological chat messages with full blob hydration (for audit/export).
    pub fn derive_messages(&self, leaf_id: Option<&str>) -> Result<Vec<ChatMessage>> {
        self.derive_messages_inner(leaf_id, true)
    }

    /// Context-budgeted projection for LLM prompts: preserves spilled head+tail stubs with
    /// `session://blob/<sha256>` recovery URIs instead of re-hydrating multi-MB blobs inline.
    pub fn derive_model_messages(&self, leaf_id: Option<&str>) -> Result<Vec<ChatMessage>> {
        self.derive_messages_inner(leaf_id, false)
    }

    fn derive_raw_branch(
        &self,
        leaf_id: Option<&str>,
        hydrate_blobs: bool,
    ) -> Result<Vec<ChatMessage>> {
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
            let is_compaction = entry.kind == "compaction_summary" || entry.kind == "compaction";
            if entry.kind == "message" || is_compaction {
                let content = if hydrate_blobs {
                    self.resolve_content(entry)?
                } else {
                    entry.content.clone()
                };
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
                let reasoning_content = entry
                    .metadata
                    .get("reasoning_content")
                    .and_then(serde_json::Value::as_str)
                    .map(ToString::to_string);
                let thinking_signature = entry
                    .metadata
                    .get("thinking_signature")
                    .and_then(serde_json::Value::as_str)
                    .map(ToString::to_string);
                chain.push(ChatMessage {
                    role: if is_compaction && entry.role == "system" {
                        "user".to_string()
                    } else {
                        entry.role.clone()
                    },
                    content,
                    entry_id: Some(entry.id.clone()),
                    tool_calls,
                    tool_call_id,
                    tool_name,
                    reasoning_content,
                    thinking_signature,
                    ephemeral: false,
                });
                // In budgeted model projections (`!hydrate_blobs`), stop walking older ancestors
                // at a persisted compaction checkpoint so `/compact` and model-initiated compactions
                // genuinely cut context AND keep the post-compaction prefix byte-stable for KV cache!
                if !hydrate_blobs
                    && is_compaction
                    && entry
                        .metadata
                        .get("is_checkpoint")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(entry.kind == "compaction")
                {
                    break;
                }
            }
            cur = entry.parent_id.clone();
        }
        chain.reverse();
        Ok(chain)
    }

    fn derive_messages_inner(
        &self,
        leaf_id: Option<&str>,
        hydrate_blobs: bool,
    ) -> Result<Vec<ChatMessage>> {
        let chain = self.derive_raw_branch(leaf_id, hydrate_blobs)?;
        if !hydrate_blobs {
            return Ok(sanitize_model_messages(chain));
        }
        Ok(chain)
    }
}

/// Defense-in-depth sanitizer for LLM prompt projections: enforces strictly adjacent
/// `assistant(tool_calls) <-> tool` pairing by stripping dangling `tool_calls` that lack
/// adjacent `role == "tool"` results (e.g., when a steering/user message intervened before a
/// crash) and dropping any orphaned/duplicate `role == "tool"` entries.
fn sanitize_model_messages(chain: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut sanitized = Vec::with_capacity(chain.len());
    let mut iter = chain.into_iter().peekable();
    while let Some(mut msg) = iter.next() {
        if msg.role == "assistant" && !msg.tool_calls.is_empty() {
            let declared_ids: std::collections::HashSet<String> =
                msg.tool_calls.iter().map(|tc| tc.call_id.clone()).collect();
            let mut matched_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut adjacent_tools: Vec<ChatMessage> = Vec::new();
            while iter.peek().is_some_and(|next| next.role == "tool") {
                if let Some(tool_msg) = iter.next()
                    && let Some(cid) = &tool_msg.tool_call_id
                    && declared_ids.contains(cid)
                    && matched_ids.insert(cid.clone())
                {
                    adjacent_tools.push(tool_msg);
                }
            }
            let original_tc_count = msg.tool_calls.len();
            let mut kept_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            msg.tool_calls.retain(|tc| {
                matched_ids.contains(&tc.call_id) && kept_ids.insert(tc.call_id.clone())
            });
            let stripped_any = msg.tool_calls.len() < original_tc_count;
            if !(stripped_any && msg.tool_calls.is_empty() && msg.content.trim().is_empty()) {
                sanitized.push(msg);
                sanitized.extend(adjacent_tools);
            }
        } else if msg.role != "tool" {
            // Non-tool messages pass through; orphaned `role == "tool"` entries lacking an
            // immediately preceding `assistant(tool_calls)` are dropped.
            sanitized.push(msg);
        }
    }
    sanitized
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
