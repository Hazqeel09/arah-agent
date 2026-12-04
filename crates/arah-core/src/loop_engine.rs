//! Autonomous inner `AgentLoop`:
//! - Steering & follow-up queues
//! - Mid-stream TTSR interruption/retry
//! - Anti-defeatism goal continuation (blocks option-menu stalls during active goals)
//! - Optional `operations_only_chat` amino-acid redaction preventing hosted safety false aborts

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, LazyLock, RwLock};

use regex::Regex;
use serde::{Deserialize, Serialize};

use arah_config::Config;
use arah_tape::TapeStore;
use arah_types::{ArahError, Result, ToolExecutionResult};

use crate::context_mgr::ContextManager;
use crate::continual::ContinualHarness;
use crate::pipeline::ToolExecutionPipeline;
use crate::providers::LlmProvider;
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
}

/// Redacts long raw amino-acid sequences when `security.operations_only_chat = true`.
pub fn redact_operations_only(text: &str) -> String {
    LONG_AA_SEQ_RE
        .replace_all(text, "[REDACTED_PROTEIN_SEQ_HANDLE]")
        .into_owned()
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
        }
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
        let mut final_response = String::new();
        let max_turns = self.config.loop_cfg.max_turns.max(1);

        for turn in 1..=max_turns {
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

            let history = {
                let s = self
                    .session
                    .read()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.derive_messages(None)?
            };
            let live_drops = self
                .tape
                .read()
                .map(|t| t.live_drop_uids())
                .unwrap_or_default();
            let digest = self.continual.as_ref().and_then(|c| {
                c.read()
                    .ok()
                    .and_then(|g| g.render_digest(&prompt_clean, 6))
            });

            let ctx_res = self
                .context_mgr
                .build_context(&history, digest.as_deref(), &live_drops);
            if ctx_res.compacted {
                any_compacted = true;
            }

            let snapshot = self.pipeline.snapshot();
            let resp = self
                .provider
                .complete(&ctx_res.messages, &snapshot.specs())
                .await?;

            // Mid-stream TTSR scan over assistant content + tool call arguments
            if self.config.loop_cfg.enable_ttsr {
                let mut scan_blob = resp.content.clone();
                for tc in &resp.tool_calls {
                    scan_blob.push('\n');
                    scan_blob.push_str(&tc.name);
                    scan_blob.push(' ');
                    scan_blob.push_str(&tc.arguments.to_string());
                }
                let hits = self
                    .ttsr
                    .write()
                    .map(|mut t| t.scan(&scan_blob))
                    .unwrap_or_default();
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

            // Always persist the assistant message when content OR tool_calls is non-empty so
            // subsequent role="tool" messages match their preceding assistant.tool_calls on
            // OpenAI / DeepSeek / OpenRouter / Gemini / Ollama APIs.
            if !content_to_store.is_empty() || !limited_calls.is_empty() {
                let mut meta = BTreeMap::new();
                if !limited_calls.is_empty() {
                    meta.insert(
                        "tool_calls".to_string(),
                        serde_json::to_value(&limited_calls)?,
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
                let batch_results = self.pipeline.execute_batch(&snapshot, limited_calls).await;
                let mut conclude = false;
                {
                    let mut s = self
                        .session
                        .write()
                        .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                    for tr in &batch_results {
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
                    });
                }
                continue;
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
            });
        }

        Ok(LoopTurnOutcome {
            final_response,
            turns_executed: max_turns,
            tool_results: all_tool_results,
            ttsr_triggers: all_ttsr,
            anti_defeatism_nudges,
            compacted: any_compacted,
        })
    }
}
