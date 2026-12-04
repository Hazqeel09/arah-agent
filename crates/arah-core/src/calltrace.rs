//! Out-of-band lossless content-addressed `CallTrace` (inspired by FreeHand `calltrace.py`).
//!
//! Stored OUTSIDE the active workspace (under `~/.arah-agent/traces/<session_id>/` or an
//! explicit trace directory) so the model can never grep pruned context back from disk, while
//! preserving 100% SHA-256-verifiable request provenance for scientific reproducibility and
//! `arah-pce-v1` proof bundles.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use arah_types::{ArahError, Result};

use crate::pipeline::ToolSpec;
use crate::providers::TokenUsage;
use crate::session::ChatMessage;

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn open_append_private(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

fn compute_frame_sha256(
    provider: &str,
    model: &str,
    harness_tier: &str,
    tool_count: usize,
    tools_digest: Option<&str>,
    message_hashes: &[String],
) -> String {
    let frame_input = match tools_digest {
        Some(td) => format!(
            "{provider}\n{model}\n{harness_tier}\n{tool_count}\n{td}\n{}",
            message_hashes.join(",")
        ),
        None => format!(
            "{provider}\n{model}\n{harness_tier}\n{tool_count}\n{}",
            message_hashes.join(",")
        ),
    };
    sha256_hex(frame_input.as_bytes())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallTraceBlob {
    pub sha256: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallTraceRecord {
    pub seq: u64,
    pub turn: usize,
    pub timestamp_ms: u64,
    pub provider: String,
    pub model: String,
    pub harness_tier: String,
    pub tool_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_digest: Option<String>,
    pub message_hashes: Vec<String>,
    pub frame_sha256: String,
    pub context_edited_by_model: bool,
    pub compacted: bool,
    pub usage: TokenUsage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallTraceVerifyReport {
    pub ok: bool,
    pub total_records: usize,
    pub total_blobs: usize,
    pub missing_blobs: Vec<String>,
    pub corrupted_blobs: Vec<String>,
    pub mismatched_frames: Vec<u64>,
}

/// Out-of-band content-addressed trace log (`blobs.jsonl` + `requests.jsonl`).
#[derive(Debug)]
pub struct CallTrace {
    dir: PathBuf,
    blobs_path: PathBuf,
    requests_path: PathBuf,
    known_blobs: BTreeSet<String>,
    next_seq: u64,
}

impl CallTrace {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        let blobs_path = dir.join("blobs.jsonl");
        let requests_path = dir.join("requests.jsonl");

        let mut known_blobs = BTreeSet::new();
        if blobs_path.is_file() {
            let f = fs::File::open(&blobs_path)?;
            for line in BufReader::new(f).lines().map_while(|r| r.ok()) {
                if let Ok(b) = serde_json::from_str::<CallTraceBlob>(&line)
                    && let Ok(canon) = serde_json::to_string(&b.payload)
                    && sha256_hex(canon.as_bytes()) == b.sha256
                {
                    known_blobs.insert(b.sha256);
                }
            }
        }
        let mut next_seq = 1u64;
        if requests_path.is_file() {
            let f = fs::File::open(&requests_path)?;
            for line in BufReader::new(f).lines().map_while(|r| r.ok()) {
                if let Ok(rec) = serde_json::from_str::<CallTraceRecord>(&line) {
                    next_seq = next_seq.max(rec.seq.saturating_add(1));
                }
            }
        }

        Ok(Self {
            dir,
            blobs_path,
            requests_path,
            known_blobs,
            next_seq,
        })
    }

    /// Resolves the default out-of-band trace directory under `~/.arah-agent/traces/<session_id>`.
    pub fn default_dir_for_session(session_id: &str) -> PathBuf {
        let safe_id: String = session_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .collect();
        let safe_id = if safe_id.is_empty() {
            "default".to_string()
        } else {
            safe_id
        };
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join(".arah-agent")
                .join("traces")
                .join(safe_id);
        }
        std::env::temp_dir().join("arah-agent-traces").join(safe_id)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn put_blob(&mut self, payload: serde_json::Value) -> Result<String> {
        let canonical = serde_json::to_string(&payload)?;
        let sha = sha256_hex(canonical.as_bytes());
        if self.known_blobs.contains(&sha) {
            return Ok(sha);
        }
        let rec = CallTraceBlob {
            sha256: sha.clone(),
            payload,
        };
        let mut line = serde_json::to_string(&rec)?;
        line.push('\n');
        let mut f = open_append_private(&self.blobs_path)?;
        f.write_all(line.as_bytes())?;
        f.sync_data()?;
        self.known_blobs.insert(sha.clone());
        Ok(sha)
    }

    /// Computes a deterministic SHA-256 digest of the serialized active tool catalog.
    pub fn compute_tools_digest(tools: &[ToolSpec]) -> Result<String> {
        let serialized = serde_json::to_string(tools)?;
        Ok(sha256_hex(serialized.as_bytes()))
    }

    /// Records one exact LLM request frame and deduplicates message payloads via SHA-256.
    #[allow(clippy::too_many_arguments)]
    pub fn record_request(
        &mut self,
        turn: usize,
        provider: &str,
        model: &str,
        harness_tier: &str,
        tool_count: usize,
        messages: &[ChatMessage],
        context_edited_by_model: bool,
        compacted: bool,
        usage: &TokenUsage,
    ) -> Result<CallTraceRecord> {
        self.record_request_inner(
            turn,
            provider,
            model,
            harness_tier,
            tool_count,
            None,
            messages,
            context_edited_by_model,
            compacted,
            usage,
        )
    }

    /// Records one exact LLM request frame including the cryptographic `tools_digest` of
    /// the serialized `ToolSpec` catalog inside `frame_sha256`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_request_with_tools(
        &mut self,
        turn: usize,
        provider: &str,
        model: &str,
        harness_tier: &str,
        tools: &[ToolSpec],
        messages: &[ChatMessage],
        context_edited_by_model: bool,
        compacted: bool,
        usage: &TokenUsage,
    ) -> Result<CallTraceRecord> {
        let digest = Self::compute_tools_digest(tools)?;
        self.record_request_inner(
            turn,
            provider,
            model,
            harness_tier,
            tools.len(),
            Some(digest),
            messages,
            context_edited_by_model,
            compacted,
            usage,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_request_inner(
        &mut self,
        turn: usize,
        provider: &str,
        model: &str,
        harness_tier: &str,
        tool_count: usize,
        tools_digest: Option<String>,
        messages: &[ChatMessage],
        context_edited_by_model: bool,
        compacted: bool,
        usage: &TokenUsage,
    ) -> Result<CallTraceRecord> {
        let mut msg_hashes = Vec::with_capacity(messages.len());
        for m in messages {
            let val = serde_json::to_value(m)?;
            msg_hashes.push(self.put_blob(val)?);
        }
        let frame_sha256 = compute_frame_sha256(
            provider,
            model,
            harness_tier,
            tool_count,
            tools_digest.as_deref(),
            &msg_hashes,
        );
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let record = CallTraceRecord {
            seq: self.next_seq,
            turn,
            timestamp_ms: ts,
            provider: provider.to_string(),
            model: model.to_string(),
            harness_tier: harness_tier.to_string(),
            tool_count,
            tools_digest,
            message_hashes: msg_hashes,
            frame_sha256,
            context_edited_by_model,
            compacted,
            usage: usage.clone(),
        };
        self.next_seq = self.next_seq.saturating_add(1);
        let mut line = serde_json::to_string(&record)?;
        line.push('\n');
        let mut f = open_append_private(&self.requests_path)?;
        f.write_all(line.as_bytes())?;
        f.sync_data()?;
        Ok(record)
    }

    /// Verifies cryptographic integrity of every stored blob and every request frame hash.
    pub fn verify(dir: impl AsRef<Path>) -> Result<CallTraceVerifyReport> {
        let dir = dir.as_ref();
        let blobs_path = dir.join("blobs.jsonl");
        let requests_path = dir.join("requests.jsonl");
        let mut blob_set = BTreeSet::new();
        let mut corrupted_blobs = Vec::new();
        if blobs_path.is_file() {
            let f = fs::File::open(&blobs_path)?;
            for line in BufReader::new(f).lines() {
                let line = line.map_err(ArahError::Io)?;
                if line.trim().is_empty() {
                    continue;
                }
                let b: CallTraceBlob = serde_json::from_str(&line)?;
                let canon = serde_json::to_string(&b.payload)?;
                let actual = sha256_hex(canon.as_bytes());
                if actual != b.sha256 {
                    corrupted_blobs.push(b.sha256);
                } else {
                    blob_set.insert(b.sha256);
                }
            }
        }
        let mut total_records = 0usize;
        let mut missing_blobs = Vec::new();
        let mut mismatched_frames = Vec::new();
        if requests_path.is_file() {
            let f = fs::File::open(&requests_path)?;
            for line in BufReader::new(f).lines() {
                let line = line.map_err(ArahError::Io)?;
                if line.trim().is_empty() {
                    continue;
                }
                let rec: CallTraceRecord = serde_json::from_str(&line)?;
                total_records += 1;
                for h in &rec.message_hashes {
                    if !blob_set.contains(h) && !missing_blobs.contains(h) {
                        missing_blobs.push(h.clone());
                    }
                }
                let expected = compute_frame_sha256(
                    &rec.provider,
                    &rec.model,
                    &rec.harness_tier,
                    rec.tool_count,
                    rec.tools_digest.as_deref(),
                    &rec.message_hashes,
                );
                if expected != rec.frame_sha256 {
                    mismatched_frames.push(rec.seq);
                }
            }
        }
        let ok =
            missing_blobs.is_empty() && corrupted_blobs.is_empty() && mismatched_frames.is_empty();
        Ok(CallTraceVerifyReport {
            ok,
            total_records,
            total_blobs: blob_set.len(),
            missing_blobs,
            corrupted_blobs,
            mismatched_frames,
        })
    }
}
