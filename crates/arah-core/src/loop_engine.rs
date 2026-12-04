//! Autonomous inner `AgentLoop`:
//! - Steering & follow-up queues
//! - **TRUE mid-stream TTSR interruption** via `complete_streaming` + cooperative `AbortSignal`
//! - **Context-overflow one-shot compact-and-retry** (HTTP 413 / cross-provider overflow)
//! - **Cross-turn `ToolCallLoopGuard`** breaking identical repeated tool-call spin loops
//! - **DeepSeek/Claude `reasoning_content` + `thinking_signature` preservation** across tool turns
//! - Anti-defeatism goal continuation & post-compaction `auto_refine_after_compaction` distillation
//! - Optional `operations_only_chat` amino-acid redaction preventing hosted safety false aborts

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Instant;

use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use arah_config::{Config, resolve_harness_tier};
use arah_tape::{TapeStore, arah_canonical_dumps};
use arah_types::{ArahError, Result, ToolCallRequest, ToolExecutionResult};

use crate::calltrace::CallTrace;
use crate::context_mgr::{ContextEditOutcome, ContextManager, WorkingContextBridge};
use crate::continual::{ContinualHarness, EntryKind, EntryScope};
use crate::pipeline::{ToolExecutionPipeline, ToolStepSnapshot};
use crate::providers::{
    AbortSignal, LlmProvider, StreamEvent, StreamSink, TokenUsage, is_context_overflow_error,
    lookup_model_pricing,
};
use crate::session::SessionStore;
use crate::ttsr::{TtsrEngine, TtsrMatch, TtsrSeverity};

static DEFEATIST_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(would you like me to|which option would you prefer|please choose how to proceed|option\s*[a1]\s*[:.)-].*option\s*[b2]\s*[:.)-])")
        .expect("valid regex")
});

static LONG_AA_SEQ_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[ACDEFGHIKLMNPQRSTVWY]{25,}\b").expect("valid regex"));

static TAPE_UID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"tape:[A-Za-z0-9_.:-]+").expect("valid regex"));

tokio::task_local! {
    /// Active task-local `SessionStore` for the currently executing `AgentLoop` (parent or child
    /// subagent), preventing subagents from mutating the parent's session via `context_manage`.
    pub static CURRENT_SESSION: Arc<RwLock<SessionStore>>;
}

/// Returns the task-local active `SessionStore`, if executing inside `AgentLoop::run_turn`.
pub fn current_session() -> Option<Arc<RwLock<SessionStore>>> {
    CURRENT_SESSION.try_with(Arc::clone).ok()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoopTurnOutcome {
    pub final_response: String,
    pub turns_executed: usize,
    pub tool_results: Vec<ToolExecutionResult>,
    pub ttsr_triggers: Vec<TtsrMatch>,
    pub anti_defeatism_nudges: usize,
    pub compacted: bool,
    #[serde(default)]
    pub overflow_recoveries: usize,
    #[serde(default)]
    pub loop_guard_breaks: usize,
    #[serde(default)]
    pub usage: TokenUsage,
    #[serde(default)]
    pub final_context_tokens: usize,
}

/// Redacts long raw amino-acid sequences when `security.operations_only_chat = true`.
pub fn redact_operations_only(text: &str) -> String {
    LONG_AA_SEQ_RE
        .replace_all(text, "[REDACTED_PROTEIN_SEQ_HANDLE]")
        .into_owned()
}

/// Cross-turn repeated-tool-call loop detector (from `oh-my-pi/packages/ai/src/utils/tool-call-loop-guard.ts`).
#[derive(Debug, Default)]
struct ToolCallLoopGuard {
    last_sig: Option<String>,
    consecutive_repeats: usize,
}

impl ToolCallLoopGuard {
    fn signature(calls: &[ToolCallRequest]) -> String {
        calls
            .iter()
            .map(|c| {
                let canon =
                    arah_canonical_dumps(&c.arguments).unwrap_or_else(|_| c.arguments.to_string());
                format!("{}({canon})", c.name)
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    /// Records the current turn's tool calls and returns `true` when the exact same call
    /// signature has repeated >= `threshold` consecutive turns.
    fn record_and_check(&mut self, calls: &[ToolCallRequest], threshold: usize) -> bool {
        if calls.is_empty() {
            self.last_sig = None;
            self.consecutive_repeats = 0;
            return false;
        }
        let sig = Self::signature(calls);
        if self.last_sig.as_deref() == Some(sig.as_str()) {
            self.consecutive_repeats += 1;
        } else {
            self.last_sig = Some(sig);
            self.consecutive_repeats = 1;
        }
        self.consecutive_repeats >= threshold
    }
}

pub struct AgentLoop {
    config: Config,
    provider: Arc<dyn LlmProvider>,
    pipeline: Arc<ToolExecutionPipeline>,
    session: Arc<RwLock<SessionStore>>,
    tape: Arc<RwLock<TapeStore>>,
    context_mgr: ContextManager,
    ttsr: Arc<RwLock<TtsrEngine>>,
    continual: Option<Arc<RwLock<ContinualHarness>>>,
    steering_queue: VecDeque<String>,
    followup_queue: VecDeque<String>,
    live_steering: Option<Arc<Mutex<VecDeque<String>>>>,
    live_followup: Option<Arc<Mutex<VecDeque<String>>>>,
    stream_sink: Option<StreamSink>,
    external_abort: Option<AbortSignal>,
}

impl AgentLoop {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        provider: Arc<dyn LlmProvider>,
        pipeline: Arc<ToolExecutionPipeline>,
        session: Arc<RwLock<SessionStore>>,
        tape: Arc<RwLock<TapeStore>>,
        context_mgr: ContextManager,
        ttsr: Arc<RwLock<TtsrEngine>>,
        continual: Option<Arc<RwLock<ContinualHarness>>>,
    ) -> Self {
        Self {
            config,
            provider,
            pipeline,
            session,
            tape,
            context_mgr,
            ttsr,
            continual,
            steering_queue: VecDeque::new(),
            followup_queue: VecDeque::new(),
            live_steering: None,
            live_followup: None,
            stream_sink: None,
            external_abort: None,
        }
    }

    /// Attaches shared mid-turn steering & follow-up queues so an interactive TUI or
    /// remote Web Console can steer/queue messages live while a turn is running.
    pub fn with_live_queues(
        mut self,
        steering: Arc<Mutex<VecDeque<String>>>,
        followup: Arc<Mutex<VecDeque<String>>>,
    ) -> Self {
        self.live_steering = Some(steering);
        self.live_followup = Some(followup);
        self
    }

    /// Attaches an optional downstream UI stream callback for live token, thinking & tool lifecycle rendering.
    pub fn with_stream_sink(mut self, sink: StreamSink) -> Self {
        self.stream_sink = Some(sink);
        self
    }

    /// Attaches an external cooperative cancellation signal (`Esc`/`Ctrl+C`) that cleanly
    /// aborts in-flight HTTP/SSE streams & tool execution and repairs dangling tool calls.
    pub fn with_abort_signal(mut self, sig: AbortSignal) -> Self {
        self.external_abort = Some(sig);
        self
    }

    fn is_externally_aborted(&self) -> bool {
        self.external_abort.as_ref().is_some_and(|rx| *rx.borrow())
    }

    pub fn push_steering(&mut self, msg: impl Into<String>) {
        self.steering_queue.push_back(msg.into());
    }

    pub fn push_followup(&mut self, msg: impl Into<String>) {
        self.followup_queue.push_back(msg.into());
    }

    pub fn context_manager_mut(&mut self) -> &mut ContextManager {
        &mut self.context_mgr
    }

    pub async fn run_turn(
        &mut self,
        user_prompt: &str,
        active_goal: Option<&str>,
    ) -> Result<LoopTurnOutcome> {
        let session_arc = Arc::clone(&self.session);
        CURRENT_SESSION
            .scope(session_arc, self.run_turn_inner(user_prompt, active_goal))
            .await
    }

    async fn run_turn_inner(
        &mut self,
        user_prompt: &str,
        active_goal: Option<&str>,
    ) -> Result<LoopTurnOutcome> {
        let prompt_clean = if self.config.security.operations_only_chat {
            redact_operations_only(user_prompt)
        } else {
            user_prompt.to_string()
        };

        if let Some(goal) = active_goal {
            self.context_mgr
                .add_immutable_directive(format!("ACTIVE GOAL: {goal}"));
        }

        {
            let mut s = self
                .session
                .write()
                .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
            s.append("message", "user", &prompt_clean, None, BTreeMap::new())?;
        }

        let mut all_tool_results = Vec::new();
        let mut all_ttsr = Vec::new();
        let mut anti_defeatism_nudges = 0;
        let mut any_compacted = false;
        let mut overflow_recoveries = 0;
        let mut loop_guard_breaks = 0;
        let mut auto_refined_once = false;
        let mut total_usage = TokenUsage::default();
        let mut final_response = String::new();
        let mut loop_guard = ToolCallLoopGuard::default();
        let max_turns = self.config.loop_cfg.max_turns.max(1);
        let run_started = Instant::now();

        let effective_tier = resolve_harness_tier(
            &self.config.loop_cfg.mode,
            &self.config.loop_cfg.harness_tier,
            &self.config.provider.name,
            &self.config.provider.model,
        );
        let is_frontier = effective_tier == "frontier";
        let use_progressive_tools = is_frontier && self.config.loop_cfg.progressive_tool_disclosure;

        // FreeHand-inspired cryptographically guarded working context projection + out-of-band CallTrace
        let (sess_dir, sess_id) = {
            let s = self
                .session
                .read()
                .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
            (s.session_dir(), s.session_id().to_string())
        };
        let mut working_ctx = if self.config.loop_cfg.enable_self_editable_context {
            Some(WorkingContextBridge::new(&sess_dir, &sess_id))
        } else {
            None
        };
        let mut call_trace = if self.config.loop_cfg.enable_call_trace {
            CallTrace::open(CallTrace::default_dir_for_session(&sess_id)).ok()
        } else {
            None
        };
        let mut edited_history_override: Option<Vec<crate::session::ChatMessage>> = None;
        let mut base_cursor: usize = 0;
        let mut last_context_tokens: usize = 0;
        let pricing_opt =
            lookup_model_pricing(&self.config.provider.name, &self.config.provider.model);

        for turn in 1..=max_turns {
            // Hard spend cap guard (`loop.max_cost_usd`)
            if self.config.loop_cfg.max_cost_usd.is_finite()
                && self.config.loop_cfg.max_cost_usd > 0.0
                && total_usage.estimated_cost_usd >= self.config.loop_cfg.max_cost_usd
            {
                let note = format!(
                    "[harness] stopped: reached max_cost_usd cap (${:.2} / ${:.2})",
                    total_usage.estimated_cost_usd, self.config.loop_cfg.max_cost_usd
                );
                if final_response.is_empty() {
                    final_response = note;
                }
                return Ok(LoopTurnOutcome {
                    final_response,
                    turns_executed: turn.saturating_sub(1),
                    tool_results: all_tool_results,
                    ttsr_triggers: all_ttsr,
                    anti_defeatism_nudges,
                    compacted: any_compacted,
                    overflow_recoveries,
                    loop_guard_breaks,
                    usage: total_usage,
                    final_context_tokens: last_context_tokens,
                });
            }
            if self.is_externally_aborted() {
                if let Ok(mut s) = self.session.write() {
                    let _ = s.repair_dangling_tool_calls();
                }
                return Err(ArahError::Runtime("turn cancelled by user".into()));
            }
            if let Some(ls) = &self.live_steering
                && let Ok(mut q) = ls.lock()
            {
                while let Some(m) = q.pop_front() {
                    self.steering_queue.push_back(m);
                }
            }
            if let Some(lf) = &self.live_followup
                && let Ok(mut q) = lf.lock()
            {
                while let Some(m) = q.pop_front() {
                    self.followup_queue.push_back(m);
                }
            }
            if let Some(ui) = &self.stream_sink {
                ui(StreamEvent::TurnStart { turn });
            }
            // Drain mid-turn steering messages
            while let Some(steer) = self.steering_queue.pop_front() {
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append(
                    "message",
                    "user",
                    format!("[STEERING] {steer}"),
                    None,
                    BTreeMap::new(),
                )?;
            }

            // Use budgeted model projection (`derive_model_messages`) so spilled multi-MB blobs
            // stay as compact head+tail stubs with `session://blob/<sha256>` recovery URIs!
            let base_history = {
                let s = self
                    .session
                    .read()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.derive_model_messages(None)?
            };
            let base_history_len = base_history.len();
            let live_drops = self
                .tape
                .read()
                .map(|t| t.live_drop_uids())
                .unwrap_or_default();

            // Detect model edits to `working_context.json` (SHA-256) and enforce 4 invariants!
            // Track `base_cursor` across turns so newly appended `[assistant, tool]` entries in
            // `SessionStore` are ALWAYS merged as `new_tail = &base_history[base_cursor..]` onto
            // `edited_history_override` (never dropping new tool results AND never reverting prunes!).
            let mut context_edited_by_model = false;
            let mut working_edit_note: Option<String> = None;
            let mut had_prior_override = false;
            let mut history = if let Some(ref mut wc) = working_ctx {
                let current_logical = if let Some(mut ov) = edited_history_override.take() {
                    if base_cursor <= base_history_len {
                        had_prior_override = true;
                        ov.extend_from_slice(&base_history[base_cursor..]);
                        ov
                    } else {
                        base_history.clone()
                    }
                } else {
                    base_history.clone()
                };
                base_cursor = base_history_len;

                let (next_hist, outcome) = wc.load_if_edited(&current_logical, &live_drops);
                match outcome {
                    ContextEditOutcome::Unchanged => {
                        if had_prior_override {
                            edited_history_override = Some(current_logical.clone());
                        }
                        let _ = wc.save_snapshot(&current_logical, turn == 1);
                        current_logical
                    }
                    ContextEditOutcome::Applied {
                        before_len,
                        after_len,
                        repinned_uids,
                        repaired_pairs,
                    } => {
                        context_edited_by_model = true;
                        let mut note = format!(
                            "[harness] applied working_context.json edit ({before_len} -> {after_len} msgs"
                        );
                        if !repinned_uids.is_empty() {
                            note.push_str(&format!(
                                "; re-pinned {} live tape UID(s)",
                                repinned_uids.len()
                            ));
                        }
                        if repaired_pairs > 0 {
                            note.push_str(&format!("; repaired {repaired_pairs} tool pair(s)"));
                        }
                        note.push(')');
                        working_edit_note = Some(note);
                        edited_history_override = Some(next_hist.clone());
                        next_hist
                    }
                    ContextEditOutcome::Malformed(err_msg) => {
                        working_edit_note = Some(format!(
                            "[harness] working_context.json ignored ({err_msg}); keeping previous context"
                        ));
                        if had_prior_override {
                            edited_history_override = Some(current_logical.clone());
                        }
                        let _ = wc.save_snapshot(&current_logical, false);
                        current_logical
                    }
                }
            } else {
                base_cursor = base_history_len;
                base_history
            };

            let digest = if self.config.loop_cfg.enable_continual_refine {
                self.continual.as_ref().and_then(|c| {
                    c.read()
                        .ok()
                        .and_then(|g| g.render_digest(&prompt_clean, 6))
                })
            } else {
                None
            };

            let snapshot = self.pipeline.snapshot();
            let specs = snapshot.active_specs(use_progressive_tools);
            let tool_schema_tokens = ToolStepSnapshot::estimate_schema_tokens(&specs);

            // FreeHand per-turn trailing resource/cache/cost/tape meter (emitted from turn 2+ at tail)
            let tail_meter: Option<String> = if self.config.loop_cfg.emit_resource_meter
                && (turn > 1 || working_edit_note.is_some())
            {
                let mut lines = Vec::new();
                if let Some(n) = working_edit_note.take() {
                    lines.push(n);
                }
                if turn > 1 {
                    let ctx_win = pricing_opt
                        .map(|p| p.context_window)
                        .unwrap_or(self.context_mgr.token_budget());
                    let pct = last_context_tokens
                        .saturating_mul(100)
                        .checked_div(ctx_win)
                        .unwrap_or(0);
                    let total_in = total_usage.effective_prompt_tokens();
                    let cache_pct = total_usage.cache_hit_pct();
                    let cost_seg = if pricing_opt.is_some() || total_usage.estimated_cost_usd > 0.0
                    {
                        format!(" | ${:.3}", total_usage.estimated_cost_usd)
                    } else {
                        String::new()
                    };
                    let hidden_tools = snapshot.specs().len().saturating_sub(specs.len());
                    let disc_seg = if hidden_tools > 0 {
                        format!(" | tools={}(+{hidden_tools} via tool_search)", specs.len())
                    } else {
                        String::new()
                    };
                    lines.push(format!(
                        "[harness] turn {turn}/{max_turns} | ctx ~{last_context_tokens}/{ctx_win} ({pct}%) | in {total_in} (cached {}, {cache_pct}%) out {}{cost_seg} | {:.1}s | tape {} | tier={effective_tier}{disc_seg}",
                        total_usage.cache_read_tokens,
                        total_usage.output_tokens,
                        run_started.elapsed().as_secs_f64(),
                        live_drops.len()
                    ));
                }
                if lines.is_empty() {
                    None
                } else {
                    Some(lines.join("\n"))
                }
            } else {
                None
            };

            let mut ctx_res = self.context_mgr.build_context_full(
                &history,
                digest.as_deref(),
                &live_drops,
                tool_schema_tokens,
                tail_meter.as_deref(),
                false,
            );
            last_context_tokens = ctx_res.estimated_tokens;
            if ctx_res.compacted {
                any_compacted = true;
                // Wire `loop.auto_refine_after_compaction` cleanly: distill verified live tape/goal anchor once
                if self.config.loop_cfg.enable_continual_refine
                    && self.config.loop_cfg.auto_refine_after_compaction
                    && !auto_refined_once
                    && let Some(cont) = &self.continual
                {
                    auto_refined_once = true;
                    let note = format!(
                        "auto-distilled after compaction (preserved {} tape UID(s))",
                        ctx_res.preserved_tape_uids.len()
                    );
                    if let Ok(mut g) = cont.write() {
                        let summary_val = format!(
                            "Active context compacted at turn {turn}; preserve tape UIDs {:?} and verify claims before concluding.",
                            ctx_res.preserved_tape_uids
                        );
                        let _ = g.refine_typed(
                            "session.compaction_anchor",
                            summary_val,
                            EntryKind::Memory,
                            EntryScope::Local,
                            true,
                            note,
                        );
                    }
                }
            }

            // True mid-stream TTSR interceptor + cooperative AbortSignal!
            let mut overflow_retried = false;
            let mut edit_rollback_retried = false;
            let (resp, stream_ttsr_hits) = loop {
                let (abort_tx, abort_rx) = watch::channel(self.is_externally_aborted());
                // Forward external UI cancel signal into this turn's provider abort channel!
                let ext_bridge = self.external_abort.clone().map(|mut ext_rx| {
                    let tx_fwd = abort_tx.clone();
                    tokio::spawn(async move {
                        loop {
                            if *ext_rx.borrow() {
                                let _ = tx_fwd.send(true);
                                break;
                            }
                            if ext_rx.changed().await.is_err() {
                                break;
                            }
                        }
                    })
                });
                let stream_buf = Arc::new(Mutex::new(String::new()));
                let stream_hits: Arc<Mutex<Vec<TtsrMatch>>> = Arc::new(Mutex::new(Vec::new()));

                let sink: Option<StreamSink> = if self.config.loop_cfg.enable_ttsr
                    || self.stream_sink.is_some()
                {
                    let ttsr_c = Arc::clone(&self.ttsr);
                    let enable_ttsr = self.config.loop_cfg.enable_ttsr;
                    let buf_c = Arc::clone(&stream_buf);
                    let hits_c = Arc::clone(&stream_hits);
                    let ui_sink = self.stream_sink.clone();
                    let tx_c = abort_tx.clone();
                    Some(Arc::new(move |ev: StreamEvent| {
                        if let Some(ui) = &ui_sink {
                            ui(ev.clone());
                        }
                        if !enable_ttsr {
                            return;
                        }
                        let piece = match &ev {
                            StreamEvent::TextDelta(t) | StreamEvent::ThinkingDelta(t) => t.as_str(),
                            StreamEvent::ToolCallDelta { args_delta, .. } => args_delta.as_str(),
                            StreamEvent::TurnStart { .. }
                            | StreamEvent::ToolStart { .. }
                            | StreamEvent::ToolEnd { .. } => "",
                        };
                        if piece.is_empty() {
                            return;
                        }
                        if let Ok(mut b) = buf_c.lock() {
                            b.push_str(piece);
                            if let Ok(mut engine) = ttsr_c.write() {
                                let matched = engine.scan(&b);
                                if !matched.is_empty() {
                                    let interrupt = matched
                                        .iter()
                                        .any(|m| m.severity == TtsrSeverity::Interrupt);
                                    if let Ok(mut h) = hits_c.lock() {
                                        h.extend(matched);
                                    }
                                    if interrupt {
                                        let _ = tx_c.send(true);
                                    }
                                }
                            }
                        }
                    }))
                } else {
                    None
                };

                let stream_res = self
                    .provider
                    .complete_streaming(&ctx_res.messages, &specs, sink, Some(abort_rx))
                    .await;
                if let Some(h) = ext_bridge {
                    h.abort();
                }
                match stream_res {
                    Ok(r) => {
                        if let Some(ref mut wc) = working_ctx {
                            let _ = wc.mark_api_accepted(&history);
                        }
                        let hits = stream_hits.lock().map(|g| g.clone()).unwrap_or_default();
                        break (r, hits);
                    }
                    Err(err) => {
                        if self.is_externally_aborted() {
                            if let Ok(mut s) = self.session.write() {
                                let _ = s.repair_dangling_tool_calls();
                            }
                            return Err(ArahError::Runtime("turn cancelled by user".into()));
                        }
                        let hits = stream_hits.lock().map(|g| g.clone()).unwrap_or_default();
                        if !hits.is_empty() {
                            // Aborted mid-stream specifically by a TTSR Interrupt rule!
                            break (crate::providers::ModelResponse::text_only(""), hits);
                        }
                        let err_s = err.to_string();
                        // FreeHand safety net: if model edited working_context.json and provider
                        // rejected with HTTP 400/422/unpaired, automatically roll back to `.last_good`!
                        if !edit_rollback_retried
                            && working_ctx.as_ref().is_some_and(|w| w.is_edited_pending())
                            && (err_s.contains("400")
                                || err_s.contains("422")
                                || err_s.to_ascii_lowercase().contains("tool_call")
                                || err_s.to_ascii_lowercase().contains("tool_use"))
                            && let Some(ref mut wc) = working_ctx
                            && let Ok(Some(rolled)) = wc.rollback_to_last_good()
                        {
                            edit_rollback_retried = true;
                            history = rolled;
                            context_edited_by_model = false;
                            edited_history_override = if had_prior_override {
                                Some(history.clone())
                            } else {
                                None
                            };
                            base_cursor = base_history_len;
                            let rb_note = format!(
                                "[harness] working_context.json edit rejected by provider ({}); rolled back to last good snapshot.",
                                err_s.chars().take(240).collect::<String>()
                            );
                            ctx_res = self.context_mgr.build_context_full(
                                &history,
                                digest.as_deref(),
                                &live_drops,
                                tool_schema_tokens,
                                Some(&rb_note),
                                false,
                            );
                            continue;
                        }
                        if !overflow_retried && is_context_overflow_error(&err_s) {
                            overflow_retried = true;
                            overflow_recoveries += 1;
                            any_compacted = true;
                            ctx_res = self.context_mgr.build_context_full(
                                &history,
                                digest.as_deref(),
                                &live_drops,
                                tool_schema_tokens,
                                tail_meter.as_deref(),
                                true,
                            );
                            continue;
                        }
                        return Err(err);
                    }
                }
            };

            total_usage.accumulate(&resp.usage);
            let prompt_toks = resp.usage.effective_prompt_tokens();
            if prompt_toks > 0 {
                last_context_tokens = prompt_toks as usize;
            }
            if let Some(ref mut ct) = call_trace {
                let _ = ct.record_request_with_tools(
                    turn,
                    &self.config.provider.name,
                    &self.config.provider.model,
                    effective_tier,
                    &specs,
                    &ctx_res.messages,
                    context_edited_by_model,
                    ctx_res.compacted,
                    &resp.usage,
                );
            }

            // Combine mid-stream TTSR hits + post-response scan over finalized tool calls
            let mut hits = stream_ttsr_hits;
            if self.config.loop_cfg.enable_ttsr
                && (!resp.content.is_empty() || !resp.tool_calls.is_empty())
            {
                let mut scan_blob = resp.content.clone();
                for tc in &resp.tool_calls {
                    scan_blob.push('\n');
                    scan_blob.push_str(&tc.name);
                    scan_blob.push(' ');
                    scan_blob.push_str(&tc.arguments.to_string());
                }
                let post_hits = self
                    .ttsr
                    .write()
                    .map(|mut t| t.scan(&scan_blob))
                    .unwrap_or_default();
                for h in post_hits {
                    if !hits.iter().any(|e| e.rule_id == h.rule_id) {
                        hits.push(h);
                    }
                }
            }

            if !hits.is_empty() {
                let has_interrupt = hits.iter().any(|h| h.severity == TtsrSeverity::Interrupt);
                let reminder_block: String = hits
                    .iter()
                    .map(|h| format!("[TTSR:{}] {}", h.rule_id, h.reminder))
                    .collect::<Vec<_>>()
                    .join("\n");
                all_ttsr.extend(hits);
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append("message", "system", reminder_block, None, BTreeMap::new())?;
                if has_interrupt && turn < max_turns {
                    continue;
                }
            }

            // Anti-defeatism check when an active goal is present and model stalls with no tool calls
            if active_goal.is_some()
                && self.config.loop_cfg.anti_defeatism_goal_mode
                && resp.tool_calls.is_empty()
                && DEFEATIST_RE.is_match(&resp.content)
                && anti_defeatism_nudges < 2
                && turn < max_turns
            {
                anti_defeatism_nudges += 1;
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append(
                    "message",
                    "user",
                    "[AUTONOMOUS CONTINUATION] An active goal is in progress. Do not stop to present option menus: execute the best next verified step directly.",
                    None,
                    BTreeMap::new(),
                )?;
                continue;
            }

            let content_to_store = if self.config.security.operations_only_chat {
                redact_operations_only(&resp.content)
            } else {
                resp.content.clone()
            };

            let limited_calls: Vec<_> = resp
                .tool_calls
                .into_iter()
                .take(self.config.loop_cfg.max_tool_calls_per_turn)
                .collect();

            // Cross-turn ToolCallLoopGuard: break identical repeated tool loops cleanly!
            // Give read-only polling tools a looser threshold (5) vs mutating tools (3) so frontier
            // models polling background compute/subagents aren't caged prematurely.
            let all_read_only = !limited_calls.is_empty()
                && limited_calls.iter().all(|c| {
                    snapshot
                        .get_spec(&c.name)
                        .is_some_and(|s| s.concurrency_safe)
                });
            let repeat_threshold = if is_frontier && all_read_only { 5 } else { 3 };
            if loop_guard.record_and_check(&limited_calls, repeat_threshold) && turn < max_turns {
                loop_guard_breaks += 1;
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append(
                    "message",
                    "user",
                    format!("[LOOP GUARD] You have repeated the exact same tool call {repeat_threshold} consecutive times. Change strategy, inspect diagnostics, or conclude with verified findings."),
                    None,
                    BTreeMap::new(),
                )?;
                continue;
            }

            // Persist assistant message including tool_calls + DeepSeek/Claude reasoning metadata
            if !content_to_store.is_empty() || !limited_calls.is_empty() {
                let mut meta = BTreeMap::new();
                if !limited_calls.is_empty() {
                    meta.insert(
                        "tool_calls".to_string(),
                        serde_json::to_value(&limited_calls)?,
                    );
                }
                if let Some(rc) = &resp.reasoning_content {
                    meta.insert(
                        "reasoning_content".to_string(),
                        serde_json::Value::String(rc.clone()),
                    );
                }
                if let Some(sig) = &resp.thinking_signature {
                    meta.insert(
                        "thinking_signature".to_string(),
                        serde_json::Value::String(sig.clone()),
                    );
                }
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append("message", "assistant", &content_to_store, None, meta)?;
                if !content_to_store.is_empty() {
                    final_response = content_to_store;
                }
            }

            if !limited_calls.is_empty() {
                if let Some(ui) = &self.stream_sink {
                    for c in &limited_calls {
                        let raw_args = c.arguments.to_string();
                        let args_preview = if raw_args == "{}" || raw_args == "null" {
                            String::new()
                        } else if raw_args.chars().count() > 80 {
                            let trunc: String = raw_args.chars().take(77).collect();
                            format!("{trunc}...")
                        } else {
                            raw_args
                        };
                        ui(StreamEvent::ToolStart {
                            call_id: c.call_id.clone(),
                            name: c.name.clone(),
                            args_preview,
                        });
                    }
                }
                let batch_results = if let Some(mut ext_rx) = self.external_abort.clone() {
                    let exec_fut = self.pipeline.execute_batch(&snapshot, limited_calls);
                    tokio::select! {
                        res = exec_fut => res,
                        _ = async {
                            loop {
                                if *ext_rx.borrow() {
                                    break;
                                }
                                if ext_rx.changed().await.is_err() {
                                    std::future::pending::<()>().await;
                                }
                            }
                        } => {
                            // Repair unclosed tool_calls immediately so the next turn never gets HTTP 400!
                            if let Ok(mut s) = self.session.write() {
                                let _ = s.repair_dangling_tool_calls();
                            }
                            return Err(ArahError::Runtime("turn cancelled during tool execution".into()));
                        }
                    }
                } else {
                    self.pipeline.execute_batch(&snapshot, limited_calls).await
                };
                let post_batch_live_drops: Vec<String> = self
                    .tape
                    .read()
                    .map(|t| t.live_drop_uids().into_iter().collect())
                    .unwrap_or_default();
                let mut conclude = false;
                {
                    let mut s = self
                        .session
                        .write()
                        .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                    for tr in &batch_results {
                        if let Some(ui) = &self.stream_sink {
                            let diff = tr
                                .output
                                .get("diff")
                                .and_then(serde_json::Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(ToString::to_string);
                            let out_str = tr.output.to_string();
                            let output_preview = if out_str == "null" || out_str == "{}" {
                                None
                            } else if out_str.chars().count() > 240 {
                                let trunc: String = out_str.chars().take(237).collect();
                                Some(format!("{trunc}..."))
                            } else {
                                Some(out_str)
                            };
                            ui(StreamEvent::ToolEnd {
                                call_id: tr.call_id.clone(),
                                name: tr.name.clone(),
                                ok: tr.ok,
                                blocked_by: tr.blocked_by.clone(),
                                elapsed_ms: tr.elapsed_ms,
                                summary: tr.error.clone().unwrap_or_else(|| {
                                    if tr.ok { "ok".into() } else { "error".into() }
                                }),
                                diff,
                                output_preview,
                            });
                        }
                        if tr.conclude_turn {
                            conclude = true;
                        }
                        let mut meta = BTreeMap::new();
                        meta.insert(
                            "tool_call_id".to_string(),
                            serde_json::Value::String(tr.call_id.clone()),
                        );
                        meta.insert(
                            "tool_name".to_string(),
                            serde_json::Value::String(tr.name.clone()),
                        );
                        // Store compact model-facing JSON (saves ~15-25% tokens on every tool turn!)
                        s.append("message", "tool", tr.to_compact_model_text(), None, meta)?;
                    }
                    // Deferred `context_manage(compact_now)` checkpoint commit: append strictly
                    // AFTER all `role == "tool"` messages of this batch have closed the tool turn!
                    for tr in &batch_results {
                        if tr.ok
                            && (tr.name == "context_manage" || tr.name == "tool_invoke")
                            && tr
                                .output
                                .get("deferred_compaction")
                                .and_then(serde_json::Value::as_bool)
                                == Some(true)
                            && let Some(summary) =
                                tr.output.get("summary").and_then(serde_json::Value::as_str)
                        {
                            let mut uids: Vec<String> = tr
                                .output
                                .get("preserved_tape_uids")
                                .and_then(serde_json::Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(serde_json::Value::as_str)
                                        .map(ToString::to_string)
                                        .collect()
                                })
                                .unwrap_or_default();
                            // Include any live non-Markov Tape UIDs dropped by sibling tools
                            // that executed alongside or after `context_manage(compact_now)`.
                            for live_uid in &post_batch_live_drops {
                                if !uids.contains(live_uid) {
                                    uids.push(live_uid.clone());
                                }
                            }
                            let mut merged_summary = summary.to_string();
                            if batch_results.len() > 1 {
                                let mut sibling_lines = Vec::new();
                                for sib in &batch_results {
                                    if sib.call_id == tr.call_id {
                                        continue;
                                    }
                                    let compact_out = sib.to_compact_model_text();
                                    for m in TAPE_UID_RE.find_iter(&compact_out) {
                                        let cleaned = m.as_str().trim_end_matches(['.', ':']);
                                        if cleaned.len() > "tape:".len()
                                            && !uids.iter().any(|u| u == cleaned)
                                        {
                                            uids.push(cleaned.to_string());
                                        }
                                    }
                                    let compact_single = compact_out.replace(['\r', '\n'], " ");
                                    let status = if sib.ok { "ok" } else { "err" };
                                    let preview = if compact_single.chars().count() > 400 {
                                        let head: String =
                                            compact_single.chars().take(397).collect();
                                        format!("{head}...")
                                    } else {
                                        compact_single
                                    };
                                    sibling_lines
                                        .push(format!("- {} [{}]: {}", sib.name, status, preview));
                                }
                                if !sibling_lines.is_empty() {
                                    merged_summary
                                        .push_str("\n\n[Same-turn tool results preserved]\n");
                                    merged_summary.push_str(&sibling_lines.join("\n"));
                                }
                            }
                            let missing_uids: Vec<&str> = uids
                                .iter()
                                .map(String::as_str)
                                .filter(|u| !merged_summary.contains(*u))
                                .collect();
                            if !missing_uids.is_empty() {
                                merged_summary.push_str(&format!(
                                    "\nLive non-Markov tape UIDs: {}",
                                    missing_uids.join(", ")
                                ));
                            }
                            s.append_compaction_checkpoint(&merged_summary, &uids)?;
                            any_compacted = true;
                            edited_history_override = None;
                            base_cursor = 0;
                        }
                    }
                }
                all_tool_results.extend(batch_results);
                if conclude {
                    return Ok(LoopTurnOutcome {
                        final_response,
                        turns_executed: turn,
                        tool_results: all_tool_results,
                        ttsr_triggers: all_ttsr,
                        anti_defeatism_nudges,
                        compacted: any_compacted,
                        overflow_recoveries,
                        loop_guard_breaks,
                        usage: total_usage,
                        final_context_tokens: last_context_tokens,
                    });
                }
                continue;
            }

            // P1-2 Fix: Drain live mid-turn steering BEFORE concluding direct-text / BYOS turns
            // so user steering notes queued during streaming are NEVER silently dropped!
            if let Some(ls) = &self.live_steering
                && let Ok(mut q) = ls.lock()
            {
                while let Some(m) = q.pop_front() {
                    self.steering_queue.push_back(m);
                }
            }
            if !self.steering_queue.is_empty() {
                continue;
            }

            if let Some(lf) = &self.live_followup
                && let Ok(mut q) = lf.lock()
            {
                while let Some(m) = q.pop_front() {
                    self.followup_queue.push_back(m);
                }
            }
            if let Some(followup) = self.followup_queue.pop_front() {
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append("message", "user", followup, None, BTreeMap::new())?;
                continue;
            }

            return Ok(LoopTurnOutcome {
                final_response,
                turns_executed: turn,
                tool_results: all_tool_results,
                ttsr_triggers: all_ttsr,
                anti_defeatism_nudges,
                compacted: any_compacted,
                overflow_recoveries,
                loop_guard_breaks,
                usage: total_usage,
                final_context_tokens: last_context_tokens,
            });
        }

        Ok(LoopTurnOutcome {
            final_response,
            turns_executed: max_turns,
            tool_results: all_tool_results,
            ttsr_triggers: all_ttsr,
            anti_defeatism_nudges,
            compacted: any_compacted,
            overflow_recoveries,
            loop_guard_breaks,
            usage: total_usage,
            final_context_tokens: last_context_tokens,
        })
    }
}
