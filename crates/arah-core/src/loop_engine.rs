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

use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use arah_config::Config;
use arah_tape::{TapeStore, arah_canonical_dumps};
use arah_types::{ArahError, Result, ToolCallRequest, ToolExecutionResult};

use crate::context_mgr::ContextManager;
use crate::continual::{ContinualHarness, EntryKind, EntryScope};
use crate::pipeline::ToolExecutionPipeline;
use crate::providers::{
    AbortSignal, LlmProvider, StreamEvent, StreamSink, TokenUsage, is_context_overflow_error,
};
use crate::session::SessionStore;
use crate::ttsr::{TtsrEngine, TtsrMatch, TtsrSeverity};

static DEFEATIST_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(would you like me to|which option would you prefer|please choose how to proceed|option\s*[a1]\s*[:.)-].*option\s*[b2]\s*[:.)-])")
        .expect("valid regex")
});

static LONG_AA_SEQ_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[ACDEFGHIKLMNPQRSTVWY]{25,}\b").expect("valid regex"));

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

        for turn in 1..=max_turns {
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
            let history = {
                let s = self
                    .session
                    .read()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.derive_model_messages(None)?
            };
            let live_drops = self
                .tape
                .read()
                .map(|t| t.live_drop_uids())
                .unwrap_or_default();
            let digest = if self.config.loop_cfg.enable_continual_refine {
                self.continual.as_ref().and_then(|c| {
                    c.read()
                        .ok()
                        .and_then(|g| g.render_digest(&prompt_clean, 6))
                })
            } else {
                None
            };

            let mut ctx_res =
                self.context_mgr
                    .build_context(&history, digest.as_deref(), &live_drops);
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

            let snapshot = self.pipeline.snapshot();
            let specs = snapshot.specs();

            // True mid-stream TTSR interceptor + cooperative AbortSignal!
            let mut overflow_retried = false;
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
                        if !overflow_retried && is_context_overflow_error(&err.to_string()) {
                            overflow_retried = true;
                            overflow_recoveries += 1;
                            any_compacted = true;
                            ctx_res = self.context_mgr.build_context_forced_compact(
                                &history,
                                digest.as_deref(),
                                &live_drops,
                            );
                            continue;
                        }
                        return Err(err);
                    }
                }
            };

            total_usage.accumulate(&resp.usage);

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
                    "[AUTONOMOUS CONTINUATION] An active goal is in progress. Do not stop to present option menus — execute the best next verified step directly.",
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
            if loop_guard.record_and_check(&limited_calls, 3) && turn < max_turns {
                loop_guard_breaks += 1;
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append(
                    "message",
                    "user",
                    "[LOOP GUARD] You have repeated the exact same tool call 3 consecutive times. Change strategy, inspect diagnostics, or conclude with verified findings.",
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
                        s.append("message", "tool", tr.to_json_text(), None, meta)?;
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
        })
    }
}
