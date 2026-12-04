//! Cache-stable prompt prefix, non-compactable `ImmutableDirectiveSlot`, and
//! non-destructive Tape-safe context compaction honoring `TapeStore::live_drop_uids()`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::session::ChatMessage;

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
        }
    }

    pub fn stable_prefix(&self) -> &str {
        &self.stable_prefix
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

    /// Assembles model input messages without mutating `stable_prefix`.
    /// Phase 1 (Observation Masking — JetBrains Research *The Complexity Trap* / DeepSeek-Harness
    /// `ToolResultPruner`): deterministically masks older bulky `role == "tool"` observations
    /// outside the recent window while NEVER touching messages referencing `live_drop_uids`.
    /// Phase 2 (Non-Destructive Compaction): if still above threshold (or `force_compact`),
    /// condenses older history while preserving `stable_prefix`, `immutable_directives`,
    /// `live_drop_uids`, and `assistant(tool_calls) -> tool` pairing boundaries.
    pub fn build_context(
        &self,
        history: &[ChatMessage],
        harness_digest: Option<&str>,
        live_drop_uids: &BTreeSet<String>,
    ) -> ContextBuildResult {
        self.build_context_with_options(history, harness_digest, live_drop_uids, false)
    }

    /// Forces Tape-safe compaction immediately (used for HTTP 413 / context-overflow retry).
    pub fn build_context_forced_compact(
        &self,
        history: &[ChatMessage],
        harness_digest: Option<&str>,
        live_drop_uids: &BTreeSet<String>,
    ) -> ContextBuildResult {
        self.build_context_with_options(history, harness_digest, live_drop_uids, true)
    }

    fn build_context_with_options(
        &self,
        history: &[ChatMessage],
        harness_digest: Option<&str>,
        live_drop_uids: &BTreeSet<String>,
        force_compact: bool,
    ) -> ContextBuildResult {
        let mut prefix_msgs = vec![ChatMessage::simple("system", self.stable_prefix.clone())];
        if !self.immutable_directives.is_empty() {
            prefix_msgs.push(ChatMessage::simple(
                "system",
                format!(
                    "[IMMUTABLE DIRECTIVES — DO NOT DROP]\n{}",
                    self.immutable_directives.join("\n")
                ),
            ));
        }
        if let Some(digest) = harness_digest.filter(|s| !s.trim().is_empty()) {
            prefix_msgs.push(ChatMessage::simple("user", digest.to_string()));
        }

        // Phase 1: Deterministic Observation Masking on older bulky tool results
        let mut masked_observations = 0usize;
        let recent_start = history.len().saturating_sub(self.keep_recent_messages);
        let working_history: Vec<ChatMessage> = history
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
            .collect();

        let total_tokens: usize = prefix_msgs
            .iter()
            .chain(working_history.iter())
            .map(|m| Self::estimate_tokens(&m.content) + 4)
            .sum();
        let trigger = ((self.token_budget as f64) * self.compaction_trigger_ratio) as usize;

        if (!force_compact && total_tokens <= trigger)
            || working_history.len() <= self.keep_recent_messages
        {
            let mut messages = prefix_msgs;
            messages.extend(working_history);
            return ContextBuildResult {
                messages,
                estimated_tokens: total_tokens,
                compacted: false,
                masked_observations,
                preserved_tape_uids: live_drop_uids.iter().cloned().collect(),
            };
        }

        // Never split `recent` on a `role == "tool"` message — doing so would orphan tool
        // responses from their preceding `assistant(tool_calls)` message and trigger HTTP 400
        // on OpenAI/DeepSeek/OpenRouter/Anthropic APIs!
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
        let mut pinned_uids = BTreeSet::new();

        for msg in older {
            let mut matched_uid = false;
            for uid in live_drop_uids {
                if msg.content.contains(uid) {
                    matched_uid = true;
                    pinned_uids.insert(uid.clone());
                }
            }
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
            "[NON-DESTRUCTIVE COMPACTION SUMMARY — {} older messages condensed]",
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

        let final_tokens = messages
            .iter()
            .map(|m| Self::estimate_tokens(&m.content) + 4)
            .sum();

        ContextBuildResult {
            messages,
            estimated_tokens: final_tokens,
            compacted: true,
            masked_observations,
            preserved_tape_uids: live_drop_uids.iter().cloned().collect(),
        }
    }
}
