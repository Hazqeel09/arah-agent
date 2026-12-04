//! Cache-stable prompt prefix, non-compactable `ImmutableDirectiveSlot`,
//! non-destructive Tape-safe context compaction honoring `TapeStore::live_drop_uids()`,
//! and FreeHand-inspired cryptographically guarded self-editable `WorkingContextBridge`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use arah_types::{ArahError, Result};

use crate::session::ChatMessage;

/// Controls when Phase-1 observation masking runs:
/// - `Rolling`: masks bulky tool messages outside `keep_recent_messages` immediately (lowest token peak).
/// - `CheckpointOnly`: preserves 100% byte-for-byte historical KV-cache prefix stability until context
///   reaches threshold or explicit compaction (Manus / FreeHand principle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaskingPolicy {
    Rolling,
    CheckpointOnly,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextBuildResult {
    pub messages: Vec<ChatMessage>,
    pub estimated_tokens: usize,
    pub compacted: bool,
    pub masked_observations: usize,
    pub preserved_tape_uids: Vec<String>,
}

/// Manages prompt assembly with an immutable `StablePrefix` (maximizing KV-cache hits),
/// non-compactable directives, and non-destructive compaction that preserves live Tape UIDs.
#[derive(Debug, Clone)]
pub struct ContextManager {
    stable_prefix: String,
    immutable_directives: Vec<String>,
    token_budget: usize,
    compaction_trigger_ratio: f64,
    keep_recent_messages: usize,
    masking_policy: MaskingPolicy,
    cache_stable_tail_injection: bool,
    auto_compact: bool,
}

impl ContextManager {
    pub fn new(
        stable_prefix: impl Into<String>,
        token_budget: usize,
        compaction_trigger_ratio: f64,
    ) -> Self {
        Self {
            stable_prefix: stable_prefix.into(),
            immutable_directives: Vec::new(),
            token_budget: token_budget.max(256),
            compaction_trigger_ratio: compaction_trigger_ratio.clamp(0.1, 0.99),
            keep_recent_messages: 6,
            masking_policy: MaskingPolicy::Rolling,
            cache_stable_tail_injection: false,
            auto_compact: true,
        }
    }

    pub fn with_masking_policy(mut self, policy: MaskingPolicy) -> Self {
        self.masking_policy = policy;
        self
    }

    /// When enabled, dynamic `[harness-digest]` and late directives are appended cleanly at the
    /// tail of the prompt rather than index 0/1 so leading KV-cache prefixes never invalidate.
    pub fn with_cache_stable_tail(mut self, enabled: bool) -> Self {
        self.cache_stable_tail_injection = enabled;
        self
    }

    /// Controls automatic threshold compaction (FreeHand recommends `false` for frontier models
    /// so they self-manage context unless HTTP 413 forces recovery compaction).
    pub fn with_auto_compact(mut self, enabled: bool) -> Self {
        self.auto_compact = enabled;
        self
    }

    pub fn stable_prefix(&self) -> &str {
        &self.stable_prefix
    }

    pub fn token_budget(&self) -> usize {
        self.token_budget
    }

    pub fn add_immutable_directive(&mut self, directive: impl Into<String>) {
        let d = directive.into();
        if !d.trim().is_empty() && !self.immutable_directives.contains(&d) {
            self.immutable_directives.push(d);
        }
    }

    pub fn immutable_directives(&self) -> &[String] {
        &self.immutable_directives
    }

    pub fn estimate_tokens(text: &str) -> usize {
        // Fast conservative heuristic (~4 chars/token)
        text.len().div_ceil(4)
    }

    /// Accurate per-message token estimate including `tool_calls` JSON args & `reasoning_content`.
    pub fn estimate_message_tokens(m: &ChatMessage) -> usize {
        let mut bytes = m.content.len();
        if let Some(rc) = &m.reasoning_content {
            bytes = bytes.saturating_add(rc.len());
        }
        for tc in &m.tool_calls {
            bytes = bytes
                .saturating_add(tc.name.len())
                .saturating_add(tc.arguments.to_string().len())
                .saturating_add(24);
        }
        bytes.div_ceil(4).saturating_add(4)
    }

    pub fn build_context(
        &self,
        history: &[ChatMessage],
        harness_digest: Option<&str>,
        live_drop_uids: &BTreeSet<String>,
    ) -> ContextBuildResult {
        self.build_context_full(history, harness_digest, live_drop_uids, 0, None, false)
    }

    pub fn build_context_forced_compact(
        &self,
        history: &[ChatMessage],
        harness_digest: Option<&str>,
        live_drop_uids: &BTreeSet<String>,
    ) -> ContextBuildResult {
        self.build_context_full(history, harness_digest, live_drop_uids, 0, None, true)
    }

    /// Full cache-aware prompt builder accounting for `tool_schema_tokens` and optional trailing
    /// FreeHand resource meter (placed at tail so leading KV-cache prefix stays byte-identical!).
    pub fn build_context_full(
        &self,
        history: &[ChatMessage],
        harness_digest: Option<&str>,
        live_drop_uids: &BTreeSet<String>,
        tool_schema_tokens: usize,
        tail_meter: Option<&str>,
        force_compact: bool,
    ) -> ContextBuildResult {
        let mut prefix_msgs = vec![ChatMessage::simple("system", self.stable_prefix.clone())];
        let mut tail_notes: Vec<String> = Vec::new();

        if !self.immutable_directives.is_empty() {
            let block = format!(
                "[IMMUTABLE DIRECTIVES - DO NOT DROP]\n{}",
                self.immutable_directives.join("\n")
            );
            if self.cache_stable_tail_injection {
                tail_notes.push(block);
            } else {
                prefix_msgs.push(ChatMessage::simple("system", block));
            }
        }
        if let Some(digest) = harness_digest.filter(|s| !s.trim().is_empty()) {
            if self.cache_stable_tail_injection {
                tail_notes.push(digest.to_string());
            } else {
                prefix_msgs.push(ChatMessage::simple("user", digest.to_string()));
            }
        }
        if let Some(meter) = tail_meter.filter(|s| !s.trim().is_empty()) {
            tail_notes.push(meter.to_string());
        }

        let trigger = ((self.token_budget as f64) * self.compaction_trigger_ratio) as usize;
        let raw_tokens: usize = tool_schema_tokens
            + prefix_msgs
                .iter()
                .chain(history.iter())
                .map(Self::estimate_message_tokens)
                .sum::<usize>()
            + tail_notes
                .iter()
                .map(|t| Self::estimate_tokens(t) + 4)
                .sum::<usize>();

        // Phase 1: Observation Masking
        // Under `CheckpointOnly`, NEVER mutate historical turns while comfortably under threshold
        // so KV-cache prefixes stay 100% byte-identical across turns!
        let should_mask = match self.masking_policy {
            MaskingPolicy::Rolling => true,
            MaskingPolicy::CheckpointOnly => {
                force_compact || raw_tokens > ((trigger as f64) * 0.80) as usize
            }
        };

        let mut masked_observations = 0usize;
        let recent_start = history.len().saturating_sub(self.keep_recent_messages);
        let working_history: Vec<ChatMessage> = if should_mask {
            history
                .iter()
                .enumerate()
                .map(|(idx, m)| {
                    let touches_live_uid = live_drop_uids.iter().any(|u| m.content.contains(u));
                    if idx < recent_start
                        && m.role == "tool"
                        && !touches_live_uid
                        && m.content.chars().count() > 1200
                    {
                        masked_observations += 1;
                        let total_chars = m.content.chars().count();
                        let head: String = m.content.chars().take(360).collect();
                        let tail: String = m
                            .content
                            .chars()
                            .skip(total_chars.saturating_sub(180))
                            .collect();
                        let mut masked = m.clone();
                        masked.content = format!(
                            "[Observation masked ({} -> ~540 chars; saved {} chars)]\n{head}\n[...]\n{tail}",
                            total_chars,
                            total_chars.saturating_sub(540)
                        );
                        masked
                    } else {
                        m.clone()
                    }
                })
                .collect()
        } else {
            history.to_vec()
        };

        let total_tokens: usize = tool_schema_tokens
            + prefix_msgs
                .iter()
                .chain(working_history.iter())
                .map(Self::estimate_message_tokens)
                .sum::<usize>()
            + tail_notes
                .iter()
                .map(|t| Self::estimate_tokens(t) + 4)
                .sum::<usize>();

        let allow_compact = force_compact || (self.auto_compact && total_tokens > trigger);
        if !allow_compact || working_history.len() <= self.keep_recent_messages {
            let mut messages = prefix_msgs;
            messages.extend(working_history);
            if !tail_notes.is_empty() {
                messages.push(ChatMessage::simple("user", tail_notes.join("\n")));
            }
            return ContextBuildResult {
                messages,
                estimated_tokens: total_tokens,
                compacted: false,
                masked_observations,
                preserved_tape_uids: live_drop_uids.iter().cloned().collect(),
            };
        }

        // Phase 2: Non-Destructive Tape-safe compaction never splitting assistant(tool_calls)->tool
        let mut split_idx = working_history
            .len()
            .saturating_sub(self.keep_recent_messages);
        while split_idx > 0 && working_history[split_idx].role == "tool" {
            split_idx -= 1;
        }
        let older = &working_history[..split_idx];
        let recent = &working_history[split_idx..];

        let mut preserved_uid_msgs = Vec::new();
        let mut summary_bullets = Vec::new();

        for msg in older {
            let matched_uid = live_drop_uids.iter().any(|u| msg.content.contains(u));
            if matched_uid && msg.role != "tool" && msg.tool_calls.is_empty() {
                preserved_uid_msgs.push(msg.clone());
            } else {
                let snippet: String = msg
                    .content
                    .replace('\n', " ")
                    .chars()
                    .take(if matched_uid { 240 } else { 120 })
                    .collect();
                summary_bullets.push(format!("- [{}] {}", msg.role, snippet));
            }
        }

        let mut summary_text = format!(
            "[NON-DESTRUCTIVE COMPACTION SUMMARY - {} older messages condensed]",
            older.len().saturating_sub(preserved_uid_msgs.len())
        );
        if !live_drop_uids.is_empty() {
            let uid_list: Vec<&str> = live_drop_uids.iter().map(String::as_str).collect();
            summary_text.push_str(&format!(
                "\nLive non-Markov tape UIDs: {}",
                uid_list.join(", ")
            ));
        }
        if !summary_bullets.is_empty() {
            summary_text.push('\n');
            summary_text.push_str(&summary_bullets.join("\n"));
        }

        let mut messages = prefix_msgs;
        messages.push(ChatMessage::simple("system", summary_text));
        messages.extend(preserved_uid_msgs);
        messages.extend(recent.iter().cloned());
        if !tail_notes.is_empty() {
            messages.push(ChatMessage::simple("user", tail_notes.join("\n")));
        }

        let final_tokens = tool_schema_tokens
            + messages
                .iter()
                .map(Self::estimate_message_tokens)
                .sum::<usize>();

        ContextBuildResult {
            messages,
            estimated_tokens: final_tokens,
            compacted: true,
            masked_observations,
            preserved_tape_uids: live_drop_uids.iter().cloned().collect(),
        }
    }
}

/// Cryptographically guarded self-editable working context projection (surpassing FreeHand's
/// `transcript.json` by enforcing 4 hard invariants on every model edit):
/// 1. `StablePrefix` and `ImmutableDirectiveSlot` live OUTSIDE the editable file.
/// 2. Every live UID in `TapeStore::live_drop_uids()` is re-pinned if pruned (`Drop != Discard`).
/// 3. Forbidden Verifier/holdout keys are stripped before re-injection.
/// 4. Orphaned `tool` / `tool_calls` pairs are repaired, with `.state/working_context.last_good.json`
///    rollback if the upstream provider rejects a model-edited transcript with HTTP 400/422.
#[derive(Debug, Clone)]
pub struct WorkingContextBridge {
    path: PathBuf,
    last_good_path: PathBuf,
    last_written_sha: Option<String>,
    saved_len: usize,
    edited_pending: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkingContextDoc {
    items: Vec<ChatMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextEditOutcome {
    Unchanged,
    Applied {
        before_len: usize,
        after_len: usize,
        repinned_uids: Vec<String>,
        repaired_pairs: usize,
    },
    Malformed(String),
}

const FORBIDDEN_CONTEXT_LEAKS: &[&str] = &[
    "sealing_token",
    "_seal",
    "_secret_token",
    "holdout_logits",
    "holdout_predictions",
    "holdout_labels",
    "raw_holdout",
    "raw_gate_scores",
    "per_item_gate_scores",
];

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

impl WorkingContextBridge {
    pub fn new(session_dir: impl AsRef<Path>, session_id: &str) -> Self {
        let base = session_dir.as_ref().join("working_context");
        let safe_id: String = session_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .collect();
        let safe_id = if safe_id.is_empty() {
            "active".to_string()
        } else {
            safe_id
        };
        let path = base.join(format!("{safe_id}.json"));
        let last_good_path = base
            .join(".state")
            .join(format!("{safe_id}.last_good.json"));
        Self {
            path,
            last_good_path,
            last_written_sha: None,
            saved_len: 0,
            edited_pending: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_edited_pending(&self) -> bool {
        self.edited_pending
    }

    pub fn mark_api_accepted(&mut self, items: &[ChatMessage]) -> Result<()> {
        self.edited_pending = false;
        self.save_snapshot(items, true)
    }

    /// Atomically projects active history to `working_context.json` (and updates `.last_good.json`
    /// only when `good == true && !self.edited_pending`).
    pub fn save_snapshot(&mut self, items: &[ChatMessage], good: bool) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let doc = WorkingContextDoc {
            items: items.to_vec(),
        };
        let raw = serde_json::to_vec_pretty(&doc)?;
        let sha = sha256_hex_bytes(&raw);
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, &raw)?;
        fs::rename(&tmp, &self.path)?;
        self.last_written_sha = Some(sha);
        self.saved_len = items.len();
        if good && !self.edited_pending {
            if let Some(parent) = self.last_good_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let tmp_g = self.last_good_path.with_extension("json.tmp");
            fs::write(&tmp_g, &raw)?;
            fs::rename(&tmp_g, &self.last_good_path)?;
        }
        Ok(())
    }

    /// Checks whether the model edited `working_context.json` on disk (via SHA-256 comparison).
    /// Preserves any mid-turn tail (`current_history[saved_len..]`) and enforces all 4 invariants.
    pub fn load_if_edited(
        &mut self,
        current_history: &[ChatMessage],
        live_drop_uids: &BTreeSet<String>,
    ) -> (Vec<ChatMessage>, ContextEditOutcome) {
        let Some(prev_sha) = &self.last_written_sha else {
            return (current_history.to_vec(), ContextEditOutcome::Unchanged);
        };
        let Ok(raw) = fs::read(&self.path) else {
            return (current_history.to_vec(), ContextEditOutcome::Unchanged);
        };
        let sha = sha256_hex_bytes(&raw);
        if &sha == prev_sha {
            return (current_history.to_vec(), ContextEditOutcome::Unchanged);
        }
        let doc: WorkingContextDoc = match serde_json::from_slice(&raw) {
            Ok(d) => d,
            Err(e) => {
                return (
                    current_history.to_vec(),
                    ContextEditOutcome::Malformed(format!(
                        "working_context.json invalid JSON: {e}"
                    )),
                );
            }
        };
        let tail = if self.saved_len <= current_history.len() {
            &current_history[self.saved_len..]
        } else {
            &[]
        };
        let mut combined = doc.items;
        combined.extend_from_slice(tail);
        let (sealed, repinned_uids, repaired_pairs) =
            Self::validate_and_seal_edit(combined, live_drop_uids);
        let before_len = current_history.len();
        let after_len = sealed.len();
        self.last_written_sha = Some(sha);
        self.edited_pending = true;
        (
            sealed,
            ContextEditOutcome::Applied {
                before_len,
                after_len,
                repinned_uids,
                repaired_pairs,
            },
        )
    }

    /// Rolls back to `.state/<id>.last_good.json` if an upstream API rejects a model-edited
    /// transcript (HTTP 400 / 422 / unpaired tool call).
    pub fn rollback_to_last_good(&mut self) -> Result<Option<Vec<ChatMessage>>> {
        self.edited_pending = false;
        if !self.last_good_path.is_file() {
            return Ok(None);
        }
        let raw = fs::read(&self.last_good_path)?;
        let doc: WorkingContextDoc = serde_json::from_slice(&raw)
            .map_err(|e| ArahError::Runtime(format!("corrupt last_good snapshot: {e}")))?;
        self.save_snapshot(&doc.items, false)?;
        Ok(Some(doc.items))
    }

    /// Enforces invariants (2) Tape `live_drop_uids`, (3) forbidden Verifier key redaction,
    /// and (4) valid `assistant(tool_calls) <-> tool` pairing.
    pub fn validate_and_seal_edit(
        mut items: Vec<ChatMessage>,
        live_drop_uids: &BTreeSet<String>,
    ) -> (Vec<ChatMessage>, Vec<String>, usize) {
        // Invariant 3: Scrub any forbidden Verifier/holdout keys accidentally written into context
        for m in &mut items {
            let lower = m.content.to_ascii_lowercase();
            if FORBIDDEN_CONTEXT_LEAKS.iter().any(|k| lower.contains(k)) {
                let mut scrubbed = m.content.clone();
                for k in FORBIDDEN_CONTEXT_LEAKS {
                    if scrubbed.to_ascii_lowercase().contains(k) {
                        scrubbed = scrubbed.replace(k, "[REDACTED_VERIFIER_KEY]");
                    }
                }
                m.content = scrubbed;
            }
        }

        // Invariant 4: Drop orphaned `role == "tool"` messages lacking a matching preceding call_id
        let mut seen_call_ids = BTreeSet::new();
        let mut cleaned = Vec::with_capacity(items.len());
        let mut repaired_pairs = 0usize;
        for m in items {
            if m.role == "assistant" {
                for tc in &m.tool_calls {
                    seen_call_ids.insert(tc.call_id.clone());
                }
                cleaned.push(m);
            } else if m.role == "tool" {
                if let Some(cid) = &m.tool_call_id
                    && seen_call_ids.contains(cid)
                {
                    cleaned.push(m);
                } else {
                    repaired_pairs += 1;
                }
            } else {
                cleaned.push(m);
            }
        }

        // Close any assistant tool_calls that no longer have a matching tool response
        let responded_ids: BTreeSet<String> = cleaned
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.tool_call_id.clone())
            .collect();
        let mut final_items = Vec::with_capacity(cleaned.len());
        for m in cleaned {
            let missing: Vec<(String, String)> = if m.role == "assistant" {
                m.tool_calls
                    .iter()
                    .filter(|tc| !responded_ids.contains(&tc.call_id))
                    .map(|tc| (tc.call_id.clone(), tc.name.clone()))
                    .collect()
            } else {
                Vec::new()
            };
            final_items.push(m);
            for (cid, name) in missing {
                repaired_pairs += 1;
                final_items.push(ChatMessage {
                    role: "tool".into(),
                    content: "{\"ok\":false,\"note\":\"pruned_by_context_edit\"}".into(),
                    entry_id: None,
                    tool_calls: Vec::new(),
                    tool_call_id: Some(cid),
                    tool_name: Some(name),
                    reasoning_content: None,
                    thinking_signature: None,
                });
            }
        }

        // Invariant 2: Re-pin any live non-Markov Tape UID deleted by the model (`Drop != Discard`)
        let mut repinned = Vec::new();
        for uid in live_drop_uids {
            if !final_items.iter().any(|m| m.content.contains(uid)) {
                repinned.push(uid.clone());
            }
        }
        if !repinned.is_empty() {
            final_items.push(ChatMessage::simple(
                "user",
                format!(
                    "[TAPE PINNED - Drop != Discard] Restored live non-Markov tape UIDs: {}",
                    repinned.join(", ")
                ),
            ));
        }

        (final_items, repinned, repaired_pairs)
    }
}
