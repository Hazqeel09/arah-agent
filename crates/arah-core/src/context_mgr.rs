//! Cache-stable prompt prefix, non-compactable `ImmutableDirectiveSlot`,
//! non-destructive Tape-safe context compaction honoring `TapeStore::live_drop_uids()`,
//! and FreeHand-inspired cryptographically guarded self-editable `WorkingContextBridge`.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchoredTokenHint {
    pub prompt_tokens: usize,
    pub history_len: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextBuildResult {
    pub messages: Vec<ChatMessage>,
    pub estimated_tokens: usize,
    pub compacted: bool,
    pub masked_observations: usize,
    pub preserved_tape_uids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacted_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compacted_tail: Vec<ChatMessage>,
}

/// Manages prompt assembly with an immutable `StablePrefix` (maximizing KV-cache hits),
/// non-compactable directives, and non-destructive compaction that preserves live Tape UIDs.
#[derive(Debug, Clone)]
pub struct ContextManager {
    stable_prefix: String,
    immutable_directives: Vec<String>,
    token_budget: usize,
    auto_compact_cap_tokens: Option<usize>,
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
            auto_compact_cap_tokens: None,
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

    /// Controls automatic threshold compaction.
    pub fn with_auto_compact(mut self, enabled: bool) -> Self {
        self.auto_compact = enabled;
        self
    }

    /// Caps the proactive auto-compaction trigger window (useful on 1M-context models so
    /// compaction fires cleanly around e.g. 160k tokens rather than waiting until 800k tokens).
    pub fn with_auto_compact_cap(mut self, cap_tokens: usize) -> Self {
        self.auto_compact_cap_tokens = Some(cap_tokens.max(256));
        self
    }

    /// Applies `cap_tokens` only when no explicit auto-compact cap was already configured.
    pub fn with_default_auto_compact_cap(mut self, cap_tokens: usize) -> Self {
        if self.auto_compact_cap_tokens.is_none() {
            self.auto_compact_cap_tokens = Some(cap_tokens.max(256));
        }
        self
    }

    pub fn stable_prefix(&self) -> &str {
        &self.stable_prefix
    }

    pub fn token_budget(&self) -> usize {
        self.token_budget
    }

    pub fn effective_compact_cap(&self) -> usize {
        self.auto_compact_cap_tokens
            .unwrap_or(self.token_budget)
            .min(self.token_budget)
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

    /// Accurate per-message token estimate including `tool_calls` JSON args and optional
    /// `reasoning_content`.
    pub fn estimate_message_tokens_with_reasoning(
        m: &ChatMessage,
        include_reasoning: bool,
    ) -> usize {
        let mut bytes = m.content.len();
        if include_reasoning && let Some(rc) = &m.reasoning_content {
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

    /// Accurate per-message token estimate including `tool_calls` JSON args & `reasoning_content`.
    pub fn estimate_message_tokens(m: &ChatMessage) -> usize {
        Self::estimate_message_tokens_with_reasoning(m, true)
    }

    /// Estimates tokens over a message sequence, counting `reasoning_content` ONLY for messages
    /// after the last non-ephemeral `user` message (matching `OpenAICompatibleProvider` wire stripping).
    pub fn estimate_history_tokens(messages: &[ChatMessage]) -> usize {
        let last_user_idx = messages
            .iter()
            .rposition(|m| m.role == "user" && !m.ephemeral);
        messages
            .iter()
            .enumerate()
            .map(|(idx, m)| {
                let keep_reasoning = last_user_idx.is_none_or(|lu| idx > lu);
                Self::estimate_message_tokens_with_reasoning(m, keep_reasoning)
            })
            .sum()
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
    /// operational meter (placed at tail so leading KV-cache prefix stays byte-identical).
    pub fn build_context_full(
        &self,
        history: &[ChatMessage],
        harness_digest: Option<&str>,
        live_drop_uids: &BTreeSet<String>,
        tool_schema_tokens: usize,
        tail_meter: Option<&str>,
        force_compact: bool,
    ) -> ContextBuildResult {
        let tail_notes: Vec<String> = tail_meter
            .filter(|s| !s.trim().is_empty())
            .map(|s| vec![s.to_string()])
            .unwrap_or_default();
        self.build_context_with_anchor(
            history,
            harness_digest,
            live_drop_uids,
            tool_schema_tokens,
            force_compact,
            &tail_notes,
            None,
        )
    }

    /// Usage-anchored prompt builder that combines the last real provider `prompt_tokens` reading
    /// with incremental heuristic deltas on newly appended messages so dense JSON/code transcripts
    /// trigger proactive compaction right on schedule instead of hitting a late cliff.
    #[allow(clippy::too_many_arguments)]
    pub fn build_context_with_anchor(
        &self,
        history: &[ChatMessage],
        continual_digest: Option<&str>,
        live_drop_uids: &BTreeSet<String>,
        tool_schema_tokens: usize,
        force_compact: bool,
        tail_notes: &[String],
        anchor: Option<AnchoredTokenHint>,
    ) -> ContextBuildResult {
        self.build_context_impl(
            history,
            continual_digest,
            live_drop_uids,
            tool_schema_tokens,
            tail_notes,
            force_compact,
            anchor,
        )
    }

    fn mask_bulky_tool_message(
        m: &ChatMessage,
        live_drop_uids: &BTreeSet<String>,
    ) -> (ChatMessage, bool) {
        if m.role != "tool" || m.content.starts_with("[Observation masked") {
            return (m.clone(), false);
        }
        let total_chars = m.content.chars().count();
        if total_chars <= 1200 {
            return (m.clone(), false);
        }
        let matched_uids: Vec<&str> = live_drop_uids
            .iter()
            .filter(|u| m.content.contains(u.as_str()))
            .map(String::as_str)
            .collect();
        let head: String = m.content.chars().take(360).collect();
        let tail: String = m
            .content
            .chars()
            .skip(total_chars.saturating_sub(180))
            .collect();
        let mut masked = m.clone();
        let uid_banner = if matched_uids.is_empty() {
            String::new()
        } else {
            format!("\n[Preserved tape UIDs: {}]", matched_uids.join(", "))
        };
        masked.content = format!(
            "[Observation masked ({} -> ~540 chars; saved {} chars)]{uid_banner}\n{head}\n[...]\n{tail}",
            total_chars,
            total_chars.saturating_sub(540)
        );
        (masked, true)
    }

    fn shrink_recent_slice(
        slice: &[ChatMessage],
        live_drop_uids: &BTreeSet<String>,
        mask_tools: bool,
        overflow_shrink: bool,
        masked_observations: &mut usize,
    ) -> Vec<ChatMessage> {
        slice
            .iter()
            .map(|m| {
                let cur = if mask_tools {
                    let (masked, did_mask) = Self::mask_bulky_tool_message(m, live_drop_uids);
                    if did_mask {
                        *masked_observations += 1;
                    }
                    masked
                } else {
                    m.clone()
                };
                if overflow_shrink {
                    let char_count = cur.content.chars().count();
                    if char_count > 2400 {
                        let matched_uids: Vec<&str> = live_drop_uids
                            .iter()
                            .filter(|u| cur.content.contains(u.as_str()))
                            .map(String::as_str)
                            .collect();
                        let head: String = cur.content.chars().take(800).collect();
                        let tail: String = cur
                            .content
                            .chars()
                            .skip(char_count.saturating_sub(400))
                            .collect();
                        let uid_note = if matched_uids.is_empty() {
                            String::new()
                        } else {
                            format!("\n[Preserved tape UIDs: {}]", matched_uids.join(", "))
                        };
                        let mut shrunk = cur;
                        shrunk.content = format!(
                            "[Overflow-compacted message ({} -> ~1200 chars)]{uid_note}\n{head}\n[...]\n{tail}",
                            char_count
                        );
                        return shrunk;
                    }
                }
                cur
            })
            .collect()
    }

    fn find_narrow_tail_start(msgs: &[ChatMessage]) -> usize {
        let mut idx = msgs.len().saturating_sub(2);
        while idx > 0 && msgs[idx].role == "tool" {
            idx -= 1;
        }
        idx
    }

    #[allow(clippy::too_many_arguments)]
    fn build_context_impl(
        &self,
        history: &[ChatMessage],
        continual_digest: Option<&str>,
        live_drop_uids: &BTreeSet<String>,
        tool_schema_tokens: usize,
        extra_tail_notes: &[String],
        force_compact: bool,
        anchor: Option<AnchoredTokenHint>,
    ) -> ContextBuildResult {
        let mut prefix_msgs = vec![ChatMessage::simple("system", self.stable_prefix.clone())];
        let mut tail_notes: Vec<String> = Vec::new();

        if !self.immutable_directives.is_empty() {
            let block = format!(
                "[IMMUTABLE DIRECTIVES - DO NOT DROP]\n{}",
                self.immutable_directives.join("\n")
            );
            // Always keep constant `immutable_directives` (e.g. ACTIVE GOAL) in the stable
            // leading slot so KV-cache breakpoints cover it cleanly across turns!
            prefix_msgs.push(ChatMessage::simple("system", block));
        }
        if let Some(digest) = continual_digest.filter(|s| !s.trim().is_empty()) {
            if self.cache_stable_tail_injection {
                tail_notes.push(digest.to_string());
            } else {
                prefix_msgs.push(ChatMessage::simple("user", digest.to_string()));
            }
        }
        for note in extra_tail_notes {
            if !note.trim().is_empty() {
                tail_notes.push(note.clone());
            }
        }

        let cap = self.effective_compact_cap();
        let trigger = ((cap as f64) * self.compaction_trigger_ratio) as usize;
        // Ignore stale anchor whenever history shrank (branch switch or external compaction).
        let valid_anchor = anchor.filter(|a| a.history_len <= history.len());
        let hist_last_user_idx = history
            .iter()
            .rposition(|m| m.role == "user" && !m.ephemeral);
        let anchored_est = valid_anchor.map_or(0, |a| {
            let delta: usize = history[a.history_len..]
                .iter()
                .enumerate()
                .map(|(offset, m)| {
                    let idx = a.history_len + offset;
                    let keep_reasoning = hist_last_user_idx.is_none_or(|lu| idx > lu);
                    Self::estimate_message_tokens_with_reasoning(m, keep_reasoning)
                })
                .sum();
            a.prompt_tokens.saturating_add(delta)
        });
        let prefix_tokens: usize = prefix_msgs
            .iter()
            .map(|m| Self::estimate_message_tokens_with_reasoning(m, false))
            .sum();
        let tail_note_tokens: usize = tail_notes
            .iter()
            .map(|t| Self::estimate_tokens(t) + 4)
            .sum();
        let raw_history_tokens = Self::estimate_history_tokens(history);
        let raw_tokens = tool_schema_tokens
            .saturating_add(prefix_tokens)
            .saturating_add(raw_history_tokens)
            .saturating_add(tail_note_tokens);
        let raw_effective_tokens = raw_tokens.max(anchored_est);

        // Phase 1: Observation Masking
        // Under `CheckpointOnly`, NEVER mutate historical turns while comfortably under threshold
        // so KV-cache prefixes stay 100% byte-identical across turns!
        let should_mask = match self.masking_policy {
            MaskingPolicy::Rolling => true,
            MaskingPolicy::CheckpointOnly => {
                force_compact || raw_effective_tokens > ((trigger as f64) * 0.80) as usize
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
                    let mask_eligible = if force_compact {
                        // Under HTTP 413 recovery (`force_compact`), mask bulky tool outputs even
                        // inside the recent window (and keep any live UIDs pinned in the header!).
                        m.role == "tool"
                    } else {
                        idx < recent_start && m.role == "tool" && !touches_live_uid
                    };
                    if mask_eligible {
                        let (masked, did_mask) = Self::mask_bulky_tool_message(m, live_drop_uids);
                        if did_mask {
                            masked_observations += 1;
                        }
                        masked
                    } else {
                        m.clone()
                    }
                })
                .collect()
        } else {
            history.to_vec()
        };

        let working_history_tokens = Self::estimate_history_tokens(&working_history);
        let phase1_saved_tokens = raw_history_tokens.saturating_sub(working_history_tokens);
        let total_tokens = tool_schema_tokens
            .saturating_add(prefix_tokens)
            .saturating_add(working_history_tokens)
            .saturating_add(tail_note_tokens);
        let effective_tokens = total_tokens.max(anchored_est.saturating_sub(phase1_saved_tokens));

        let allow_compact = force_compact || (self.auto_compact && effective_tokens > trigger);
        if !allow_compact || (!force_compact && working_history.len() <= 2) {
            let mut messages = prefix_msgs;
            messages.extend(working_history);
            if !tail_notes.is_empty() {
                messages.push(ChatMessage::ephemeral_user(tail_notes.join("\n")));
            }
            return ContextBuildResult {
                messages,
                estimated_tokens: effective_tokens,
                compacted: false,
                masked_observations,
                preserved_tape_uids: live_drop_uids.iter().cloned().collect(),
                compacted_summary: None,
                compacted_tail: Vec::new(),
            };
        }

        // Phase 2: Non-Destructive Tape-safe compaction never splitting assistant(tool_calls)->tool.
        // Narrow the kept tail and mask bulky recent tool bodies when recent_slice alone crowds
        // the trigger window so compaction always achieves real token reduction without thrashing.
        let keep_window = if working_history.len() <= self.keep_recent_messages {
            working_history.len().min(2)
        } else {
            self.keep_recent_messages
        };
        let mut split_idx = working_history.len().saturating_sub(keep_window);
        while split_idx > 0 && working_history[split_idx].role == "tool" {
            split_idx -= 1;
        }

        let mask_recent_threshold = (trigger.saturating_mul(75)) / 100;
        let narrow_recent_threshold = (trigger.saturating_mul(80)) / 100;

        let initial_recent_tokens = Self::estimate_history_tokens(&working_history[split_idx..]);
        let need_recent_mask = force_compact || initial_recent_tokens > mask_recent_threshold;
        let mut recent = Self::shrink_recent_slice(
            &working_history[split_idx..],
            live_drop_uids,
            need_recent_mask,
            force_compact,
            &mut masked_observations,
        );

        let masked_recent_tokens = Self::estimate_history_tokens(&recent);
        if masked_recent_tokens > narrow_recent_threshold {
            let narrowed_idx = Self::find_narrow_tail_start(&working_history);
            if narrowed_idx > split_idx {
                split_idx = narrowed_idx;
                recent = Self::shrink_recent_slice(
                    &working_history[split_idx..],
                    live_drop_uids,
                    true,
                    force_compact,
                    &mut masked_observations,
                );
            }
        }

        if !force_compact && split_idx == 0 {
            let mut messages = prefix_msgs;
            messages.extend(recent);
            if !tail_notes.is_empty() {
                messages.push(ChatMessage::ephemeral_user(tail_notes.join("\n")));
            }
            let est = tool_schema_tokens.saturating_add(Self::estimate_history_tokens(&messages));
            return ContextBuildResult {
                messages,
                estimated_tokens: est,
                compacted: false,
                masked_observations,
                preserved_tape_uids: live_drop_uids.iter().cloned().collect(),
                compacted_summary: None,
                compacted_tail: Vec::new(),
            };
        }

        // Clear stale `reasoning_content` / `thinking_signature` on compacted historical messages
        // (preserving active mid-turn `assistant(tool_calls)` reasoning after the last user msg).
        let recent_last_user = recent
            .iter()
            .rposition(|m| m.role == "user" && !m.ephemeral);
        for (idx, m) in recent.iter_mut().enumerate() {
            if recent_last_user.is_some_and(|lu| idx <= lu)
                || (m.role == "assistant" && m.tool_calls.is_empty())
            {
                m.reasoning_content = None;
                m.thinking_signature = None;
            }
        }

        let older = &working_history[..split_idx];

        let mut uid_bullets = Vec::new();
        let mut regular_bullets = Vec::new();

        // Condense ALL older messages (including Tape-UID-bearing ones) into structured bullets
        // inside `summary_text` (NEVER copying raw unbounded `preserved_uid_msgs` into
        // `compacted_tail`, preventing both unbounded JSONL growth and adjacent assistant/assistant
        // HTTP 400 wire errors).
        for msg in older {
            let matched_uids: Vec<&str> = live_drop_uids
                .iter()
                .filter(|u| msg.content.contains(u.as_str()))
                .map(String::as_str)
                .collect();
            if !matched_uids.is_empty() {
                let snippet: String = msg
                    .content
                    .replace(['\r', '\n'], " ")
                    .chars()
                    .take(240)
                    .collect();
                uid_bullets.push(format!(
                    "- [{} | uids: {}] {}",
                    msg.role,
                    matched_uids.join(", "),
                    snippet
                ));
            } else {
                let snippet: String = msg
                    .content
                    .replace(['\r', '\n'], " ")
                    .chars()
                    .take(120)
                    .collect();
                regular_bullets.push(format!("- [{}] {}", msg.role, snippet));
            }
        }

        const MAX_UID_BULLETS: usize = 40;
        if uid_bullets.len() > MAX_UID_BULLETS {
            let drop_n = uid_bullets.len() - MAX_UID_BULLETS;
            uid_bullets.drain(0..drop_n);
        }

        const MAX_REGULAR_BULLETS: usize = 60;
        let omitted_bullets = regular_bullets.len().saturating_sub(MAX_REGULAR_BULLETS);
        let kept_regular: Vec<String> = if omitted_bullets > 0 {
            regular_bullets.split_off(omitted_bullets)
        } else {
            regular_bullets
        };

        let mut messages = prefix_msgs;
        let mut compacted_summary = None;
        let mut compacted_tail = Vec::new();

        if !older.is_empty() {
            let mut summary_text = format!(
                "[NON-DESTRUCTIVE COMPACTION SUMMARY - {} older messages condensed]",
                older.len()
            );
            if !live_drop_uids.is_empty() {
                let uid_list: Vec<&str> = live_drop_uids.iter().map(String::as_str).collect();
                summary_text.push_str(&format!(
                    "\nLive non-Markov tape UIDs: {}",
                    uid_list.join(", ")
                ));
            }
            if !uid_bullets.is_empty() {
                summary_text.push('\n');
                summary_text.push_str(&uid_bullets.join("\n"));
            }
            if omitted_bullets > 0 {
                summary_text.push_str(&format!(
                    "\n- [note] {omitted_bullets} earlier history entries condensed prior to recent summary window"
                ));
            }
            if !kept_regular.is_empty() {
                summary_text.push('\n');
                summary_text.push_str(&kept_regular.join("\n"));
            }
            compacted_summary = Some(summary_text.clone());
            messages.push(ChatMessage::simple("user", summary_text));
        } else if force_compact {
            let mut summary_text =
                "[NON-DESTRUCTIVE COMPACTION SUMMARY - oversized recent messages condensed]"
                    .to_string();
            if !live_drop_uids.is_empty() {
                let uid_list: Vec<&str> = live_drop_uids.iter().map(String::as_str).collect();
                summary_text.push_str(&format!(
                    "\nLive non-Markov tape UIDs: {}",
                    uid_list.join(", ")
                ));
            }
            compacted_summary = Some(summary_text.clone());
            messages.push(ChatMessage::simple("user", summary_text));
        }

        compacted_tail.extend(recent.iter().cloned());
        messages.extend(recent);
        if !tail_notes.is_empty() {
            messages.push(ChatMessage::ephemeral_user(tail_notes.join("\n")));
        }

        let final_tokens =
            tool_schema_tokens.saturating_add(Self::estimate_history_tokens(&messages));

        ContextBuildResult {
            messages,
            estimated_tokens: final_tokens,
            compacted: true,
            masked_observations,
            preserved_tape_uids: live_drop_uids.iter().cloned().collect(),
            compacted_summary,
            compacted_tail,
        }
    }
}

/// Cryptographically guarded self-editable working context projection (surpassing FreeHand's
/// `transcript.json` by enforcing 4 hard invariants on every model edit):
/// 1. `StablePrefix` and `ImmutableDirectiveSlot` live OUTSIDE the editable file; roles are
///    strictly whitelisted to `user | assistant | tool`.
/// 2. Every live UID in `TapeStore::live_drop_uids()` is re-pinned if pruned (`Drop != Discard`).
/// 3. Full 33-key Verifier/raw-gate holdout markers are scrubbed across all fields & JSON args.
/// 4. Strict adjacent `assistant(tool_calls) <-> tool` pairing is repaired, with out-of-band
///    `~/.arah-agent/working_context_state/*.last_good.json` + in-memory rollback if the upstream
///    provider rejects a model-edited transcript with HTTP 400/422.
#[derive(Debug, Clone)]
pub struct WorkingContextBridge {
    path: PathBuf,
    last_good_path: PathBuf,
    last_good_items: Option<Vec<ChatMessage>>,
    pre_edit_snapshot: Option<Vec<ChatMessage>>,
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

/// Complete 33-key Verifier secret, holdout & Arah v1.2.0 raw-gate leak list (parity with `actor_sandbox.rs`).
const FORBIDDEN_CONTEXT_LEAKS: &[&str] = &[
    // Verifier secret & holdout keys
    "sealing_token",
    "_seal",
    "_secret_token",
    "holdout_score",
    "holdout_scores",
    "holdout_logits",
    "holdout_predictions",
    "holdout_labels",
    "holdout_split",
    "raw_holdout",
    // Arah v1.2.0 `_FORBIDDEN_RAW_GATE_KEYS`
    "gate_raw",
    "raw_gate",
    "raw_gate_score",
    "raw_gate_scores",
    "raw_gate_delta",
    "raw_gate_deltas",
    "raw_gate_mean",
    "raw_score",
    "gate_score",
    "gate_scores",
    "gate_delta",
    "gate_deltas",
    "mean_gate_score",
    "edit_gate_scores",
    "baseline_gate_scores",
    "item_scores",
    "per_item_scores",
    "per_item_gate_scores",
    "per_item_gate_deltas",
    "control_mean_gains",
    "mean_gain_over_baseline",
    "marginal_gain_over_inference_only",
    "marginal_gain_over_mechanical",
];

fn is_invisible_or_control(ch: char) -> bool {
    (ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
        || matches!(
            ch,
            '\u{00AD}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

fn find_char_subslice_ranges(
    haystack: &[char],
    spans: &[(usize, usize)],
    needle: &[char],
    out_ranges: &mut Vec<(usize, usize)>,
) {
    if needle.is_empty() || haystack.len() < needle.len() {
        return;
    }
    let mut i = 0;
    while i + needle.len() <= haystack.len() {
        if haystack[i..i + needle.len()] == *needle {
            let start_b = spans[i].0;
            let end_b = spans[i + needle.len() - 1].1;
            out_ranges.push((start_b, end_b));
            i += needle.len();
        } else {
            i += 1;
        }
    }
}

/// Scrubs all 33 Verifier/holdout/raw-gate markers using case-insensitive + invisible-Unicode +
/// separator/compact normalization while preserving benign prose like `"is_sealed"`.
fn scrub_forbidden_text(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut clean_chars: Vec<char> = Vec::with_capacity(raw.len());
    let mut clean_spans: Vec<(usize, usize)> = Vec::with_capacity(raw.len());
    let mut norm_chars: Vec<char> = Vec::with_capacity(raw.len());
    let mut norm_spans: Vec<(usize, usize)> = Vec::with_capacity(raw.len());
    let mut compact_chars: Vec<char> = Vec::with_capacity(raw.len());
    let mut compact_spans: Vec<(usize, usize)> = Vec::with_capacity(raw.len());
    let mut prev_sep = false;

    for (byte_idx, ch) in raw.char_indices() {
        let char_end = byte_idx + ch.len_utf8();
        if is_invisible_or_control(ch) {
            continue;
        }
        let lc = ch.to_ascii_lowercase();
        clean_chars.push(lc);
        clean_spans.push((byte_idx, char_end));

        if lc.is_whitespace() || matches!(lc, '-' | '.' | '/' | '_') {
            if !prev_sep {
                norm_chars.push('_');
                norm_spans.push((byte_idx, char_end));
                prev_sep = true;
            } else if lc == '_'
                && let Some(last) = norm_spans.last_mut()
            {
                *last = (byte_idx, char_end);
            }
        } else {
            norm_chars.push(lc);
            norm_spans.push((byte_idx, char_end));
            compact_chars.push(lc);
            compact_spans.push((byte_idx, char_end));
            prev_sep = false;
        }
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();

    // Special boundary-checked `_seal` match (preserves `"is_sealed"`, `"unsealed"`, etc.)
    let seal_needle: [char; 5] = ['_', 's', 'e', 'a', 'l'];
    if clean_chars.len() >= seal_needle.len() {
        let mut i = 0;
        while i + seal_needle.len() <= clean_chars.len() {
            if clean_chars[i..i + seal_needle.len()] == seal_needle {
                let prev_alnum = i > 0 && clean_chars[i - 1].is_ascii_alphanumeric();
                let next_alnum = i + seal_needle.len() < clean_chars.len()
                    && clean_chars[i + seal_needle.len()].is_ascii_alphanumeric();
                if !prev_alnum && !next_alnum {
                    ranges.push((clean_spans[i].0, clean_spans[i + seal_needle.len() - 1].1));
                    i += seal_needle.len();
                    continue;
                }
            }
            i += 1;
        }
    }

    for &key in FORBIDDEN_CONTEXT_LEAKS {
        if key == "_seal" {
            continue;
        }
        let key_chars: Vec<char> = key.chars().collect();
        find_char_subslice_ranges(&norm_chars, &norm_spans, &key_chars, &mut ranges);
        let compact_key: Vec<char> = key.chars().filter(|&c| c != '_').collect();
        find_char_subslice_ranges(&compact_chars, &compact_spans, &compact_key, &mut ranges);
    }

    if ranges.is_empty() {
        return raw.to_string();
    }

    ranges.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }

    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    for (s, e) in merged {
        if s > cursor {
            out.push_str(&raw[cursor..s]);
        }
        out.push_str("[REDACTED_VERIFIER_KEY]");
        cursor = e;
    }
    if cursor < raw.len() {
        out.push_str(&raw[cursor..]);
    }
    out
}

fn is_forbidden_json_key(key: &str) -> bool {
    let scrubbed = scrub_forbidden_text(key);
    scrubbed.contains("[REDACTED_VERIFIER_KEY]")
}

fn scrub_json_value(val: &mut Value) {
    match val {
        Value::Object(map) => {
            let old = std::mem::take(map);
            for (k, mut v) in old {
                if is_forbidden_json_key(&k) {
                    map.insert(
                        "[REDACTED_VERIFIER_KEY]".to_string(),
                        Value::String("[REDACTED_VERIFIER_VALUE]".to_string()),
                    );
                } else {
                    scrub_json_value(&mut v);
                    map.insert(k, v);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_json_value(item);
            }
        }
        Value::String(s) => {
            *s = scrub_forbidden_text(s);
        }
        _ => {}
    }
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn out_of_band_working_context_state_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".arah-agent")
            .join("working_context_state");
    }
    std::env::temp_dir().join("arah-agent-working-context-state")
}

fn atomic_write_bytes(dest: &Path, bytes: &[u8], private_0600: bool) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        if private_0600 {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let fname = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("context");
    let tmp = dest.with_file_name(format!(".{fname}.{}.tmp", Uuid::new_v4().simple()));
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    if private_0600 {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    #[cfg(unix)]
    if private_0600 {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dest, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

impl WorkingContextBridge {
    pub fn new(session_dir: impl AsRef<Path>, session_id: &str) -> Self {
        let session_dir = session_dir.as_ref();
        let base = session_dir.join("working_context");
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
        let dir_hash = &sha256_hex_bytes(session_dir.to_string_lossy().as_bytes())[..12];
        let last_good_path = out_of_band_working_context_state_dir()
            .join(format!("{dir_hash}_{safe_id}.last_good.json"));
        Self {
            path,
            last_good_path,
            last_good_items: None,
            pre_edit_snapshot: None,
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

    /// Clears pending unverified model-edit state after authoritative harness compaction replaces
    /// the active history baseline.
    pub fn clear_edited_pending(&mut self) {
        self.edited_pending = false;
        self.pre_edit_snapshot = None;
    }

    /// Captures the current verified logical history as the rollback baseline before applying
    /// a newly detected unverified model edit. No-op while an unverified edit is already pending
    /// so consecutive unverified edits cannot clobber the verified baseline.
    pub fn capture_pre_edit_baseline(&mut self, current_history: &[ChatMessage]) {
        if self.edited_pending || current_history.is_empty() {
            return;
        }
        self.pre_edit_snapshot = Some(current_history.to_vec());
        let doc = WorkingContextDoc {
            items: current_history.to_vec(),
        };
        if let Ok(raw) = serde_json::to_vec_pretty(&doc) {
            let _ = atomic_write_bytes(&self.last_good_path, &raw, true);
        }
    }

    pub fn mark_api_accepted(&mut self, items: &[ChatMessage]) -> Result<()> {
        self.edited_pending = false;
        self.pre_edit_snapshot = None;
        self.save_snapshot(items, true)
    }

    /// Atomically projects active history to `working_context.json` (and updates out-of-band
    /// `.last_good.json` + in-memory backup only when `good == true && !self.edited_pending`).
    pub fn save_snapshot(&mut self, items: &[ChatMessage], good: bool) -> Result<()> {
        let doc = WorkingContextDoc {
            items: items.to_vec(),
        };
        let raw = serde_json::to_vec_pretty(&doc)?;
        let sha = sha256_hex_bytes(&raw);
        atomic_write_bytes(&self.path, &raw, false)?;
        self.last_written_sha = Some(sha);
        self.saved_len = items.len();
        if good && !self.edited_pending {
            self.last_good_items = Some(items.to_vec());
            let _ = atomic_write_bytes(&self.last_good_path, &raw, true);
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
        if !self.edited_pending && self.pre_edit_snapshot.is_none() {
            self.capture_pre_edit_baseline(current_history);
        }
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

    /// Rolls back to the pre-edit snapshot (or in-memory / out-of-band `.last_good.json` snapshot)
    /// if an upstream API rejects a model-edited transcript (HTTP 400 / 422 / unpaired tool call).
    pub fn rollback_to_last_good(&mut self) -> Result<Option<Vec<ChatMessage>>> {
        self.edited_pending = false;
        let items = if let Some(pre) = self.pre_edit_snapshot.take() {
            self.last_good_items = Some(pre.clone());
            pre
        } else if let Some(mem) = self.last_good_items.clone() {
            mem
        } else if self.last_good_path.is_file() {
            let raw = fs::read(&self.last_good_path)?;
            let doc: WorkingContextDoc = serde_json::from_slice(&raw)
                .map_err(|e| ArahError::Runtime(format!("corrupt last_good snapshot: {e}")))?;
            self.last_good_items = Some(doc.items.clone());
            doc.items
        } else {
            return Ok(None);
        };
        self.save_snapshot(&items, false)?;
        Ok(Some(items))
    }

    /// Enforces invariants:
    /// (1) Strict role whitelisting (`user | assistant | tool`), non-empty & valid starting role,
    /// (2) Tape `live_drop_uids` re-pinning (`Drop != Discard`),
    /// (3) Full 33-key Verifier/raw-gate leak scrubbing across all fields & JSON args,
    /// (4) Strictly adjacent `assistant(tool_calls) <-> tool` pairing.
    pub fn validate_and_seal_edit(
        mut items: Vec<ChatMessage>,
        live_drop_uids: &BTreeSet<String>,
    ) -> (Vec<ChatMessage>, Vec<String>, usize) {
        let mut repaired_pairs = 0usize;

        // Invariant 3 & Invariant 1: Scrub forbidden Verifier/raw-gate leaks across all fields
        // and strictly whitelist roles to `user | assistant | tool`.
        for m in &mut items {
            m.content = scrub_forbidden_text(&m.content);
            if let Some(rc) = &mut m.reasoning_content {
                *rc = scrub_forbidden_text(rc);
            }
            if let Some(tn) = &mut m.tool_name {
                *tn = scrub_forbidden_text(tn);
            }
            for tc in &mut m.tool_calls {
                tc.name = scrub_forbidden_text(&tc.name);
                scrub_json_value(&mut tc.arguments);
            }
            m.ephemeral = false;

            if !matches!(m.role.as_str(), "user" | "assistant" | "tool") {
                m.role = "user".to_string();
                m.content = format!("[context-note] {}", m.content);
                m.tool_calls.clear();
                m.tool_call_id = None;
                m.tool_name = None;
                repaired_pairs += 1;
            } else if m.role == "user" && (!m.tool_calls.is_empty() || m.tool_call_id.is_some()) {
                m.tool_calls.clear();
                m.tool_call_id = None;
                m.tool_name = None;
                repaired_pairs += 1;
            }
        }

        // Invariant 4: Enforce strictly adjacent `assistant(tool_calls) <-> tool` pairing,
        // dropping orphaned/misplaced/duplicate `tool` replies and closing unclosed `tool_calls`.
        let mut final_items = Vec::with_capacity(items.len());
        let mut expected_tools: Vec<(String, String)> = Vec::new();

        let flush_missing = |expected: &mut Vec<(String, String)>,
                             out: &mut Vec<ChatMessage>,
                             repairs: &mut usize| {
            for (cid, name) in expected.drain(..) {
                *repairs += 1;
                out.push(ChatMessage {
                    role: "tool".into(),
                    content: "{\"ok\":false,\"note\":\"pruned_by_context_edit\"}".into(),
                    entry_id: None,
                    tool_calls: Vec::new(),
                    tool_call_id: Some(cid),
                    tool_name: Some(name),
                    reasoning_content: None,
                    thinking_signature: None,
                    ephemeral: false,
                });
            }
        };

        for m in items {
            if m.role == "tool" {
                if let Some(cid) = &m.tool_call_id
                    && let Some(pos) = expected_tools.iter().position(|(id, _)| id == cid)
                {
                    expected_tools.remove(pos);
                    final_items.push(m);
                } else {
                    repaired_pairs += 1;
                }
            } else {
                flush_missing(&mut expected_tools, &mut final_items, &mut repaired_pairs);
                if m.role == "assistant" && !m.tool_calls.is_empty() {
                    for tc in &m.tool_calls {
                        if !expected_tools.iter().any(|(id, _)| id == &tc.call_id) {
                            expected_tools.push((tc.call_id.clone(), tc.name.clone()));
                        }
                    }
                }
                final_items.push(m);
            }
        }
        flush_missing(&mut expected_tools, &mut final_items, &mut repaired_pairs);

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

        // Invariant 1 (cont.): Ensure `final_items` is non-empty and starts with `"user"`
        // (never `"assistant"` or `"tool"`).
        if final_items.is_empty() {
            final_items.push(ChatMessage::simple(
                "user",
                "[context-note] Working context cleared by edit; continue from active goal and live tape state.",
            ));
            repaired_pairs += 1;
        } else if final_items[0].role != "user" {
            final_items.insert(
                0,
                ChatMessage::simple(
                    "user",
                    "[context-note] Continuing conversation from edited working context.",
                ),
            );
            repaired_pairs += 1;
        }

        (final_items, repinned, repaired_pairs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_mgr_phase1_savings_stale_anchor_uid_bullets_and_reasoning_estimation() {
        let cm = ContextManager::new("Stable prefix.", 1000, 0.80);

        // 1. Stale anchor (history_len > history.len()) is ignored cleanly
        let short_hist = vec![ChatMessage::simple("user", "hello")];
        let res_stale = cm.build_context_with_anchor(
            &short_hist,
            None,
            &BTreeSet::new(),
            0,
            false,
            &[],
            Some(AnchoredTokenHint {
                prompt_tokens: 99_999,
                history_len: 10,
            }),
        );
        assert!(!res_stale.compacted);
        assert!(res_stale.estimated_tokens < 200);

        // 2. Reasoning content is ONLY counted after the last non-ephemeral user message
        let mut old_asst = ChatMessage::simple("assistant", "done");
        old_asst.reasoning_content = Some("x".repeat(4000));
        let mut latest_asst = ChatMessage::simple("assistant", "thinking");
        latest_asst.reasoning_content = Some("y".repeat(400));
        let hist_reason = vec![
            ChatMessage::simple("user", "turn 1"),
            old_asst,
            ChatMessage::simple("user", "turn 2"),
            latest_asst,
        ];
        let est = ContextManager::estimate_history_tokens(&hist_reason);
        // Should include ~100 tokens for latest_asst reasoning, NOT ~1000 tokens for old_asst reasoning
        assert!(
            est < 300,
            "old reasoning_content leaked into estimate: {est}"
        );

        // 3. Tape-UID-bearing older assistant messages condense into summary bullets (NEVER
        //    raw assistant messages adjacent to recent assistant messages!).
        let mut live_uids = BTreeSet::new();
        live_uids.insert("tape:exp:42".to_string());
        let mut long_hist = Vec::new();
        for i in 0..8 {
            long_hist.push(ChatMessage::simple(
                "user",
                format!("step {i} {}", "u".repeat(160)),
            ));
            let mut a = ChatMessage::simple(
                "assistant",
                format!("step {i} refs tape:exp:42 {}", "a".repeat(240)),
            );
            a.reasoning_content = Some("r".repeat(200));
            long_hist.push(a);
        }
        let comp = cm.build_context_with_anchor(&long_hist, None, &live_uids, 0, false, &[], None);
        assert!(comp.compacted);
        let summary = comp.compacted_summary.as_deref().unwrap();
        assert!(summary.contains("tape:exp:42"));
        // Zero adjacent assistant/assistant messages!
        for pair in comp.messages.windows(2) {
            assert!(
                !(pair[0].role == "assistant" && pair[1].role == "assistant"),
                "adjacent assistant/assistant produced by compaction!"
            );
        }
        // Compacted non-tool-call recent assistant messages have reasoning_content cleared
        for m in &comp.compacted_tail {
            if m.role == "assistant" && m.tool_calls.is_empty() {
                assert!(m.reasoning_content.is_none());
            }
        }
    }
}
