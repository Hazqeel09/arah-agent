//! Bounded-depth recursive `SubagentSupervisor` with isolated child `SessionStore`s,
//! shared `TapeStore` (`tape://`), parallel execution, cancellation, and coalesced inbox.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use uuid::Uuid;

use arah_config::{Config, resolve_harness_tier};
use arah_tape::TapeStore;
use arah_types::{ArahError, Result};

use crate::context_mgr::{ContextManager, MaskingPolicy};
use crate::continual::ContinualHarness;
use crate::loop_engine::{AgentLoop, LoopTurnOutcome};
use crate::pipeline::ToolExecutionPipeline;
use crate::providers::{LlmProvider, lookup_model_pricing};
use crate::session::SessionStore;
use crate::ttsr::TtsrEngine;

tokio::task_local! {
    static CURRENT_SUBAGENT_DEPTH: usize;
}

/// Returns the true task-local recursion depth of the currently executing subagent (0 at root).
/// Enforced by the runtime so an LLM cannot bypass `max_subagent_depth` via tool arguments!
pub fn current_subagent_depth() -> usize {
    CURRENT_SUBAGENT_DEPTH.try_with(|d| *d).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentSummary {
    pub subagent_id: String,
    pub role: String,
    pub depth: usize,
    pub state: SubagentState,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_response: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub turns_executed: usize,
}

struct LiveSubagent {
    summary: SubagentSummary,
    handle: Option<JoinHandle<()>>,
}

/// Manages concurrent recursive subagents sharing `TapeStore` while isolating each child's
/// session file and enforcing `config.loop_cfg.max_subagent_depth`.
pub struct SubagentSupervisor {
    config: Config,
    sessions_dir: PathBuf,
    workspace: PathBuf,
    pipeline: Arc<ToolExecutionPipeline>,
    tape: Arc<RwLock<TapeStore>>,
    ttsr: Arc<RwLock<TtsrEngine>>,
    continual: Option<Arc<RwLock<ContinualHarness>>>,
    children: Arc<Mutex<BTreeMap<String, LiveSubagent>>>,
    inbox: Arc<Mutex<Vec<String>>>,
}

impl SubagentSupervisor {
    pub fn new(
        config: Config,
        sessions_dir: PathBuf,
        pipeline: Arc<ToolExecutionPipeline>,
        tape: Arc<RwLock<TapeStore>>,
        ttsr: Arc<RwLock<TtsrEngine>>,
        continual: Option<Arc<RwLock<ContinualHarness>>>,
    ) -> Self {
        Self {
            config,
            sessions_dir,
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            pipeline,
            tape,
            ttsr,
            continual,
            children: Arc::new(Mutex::new(BTreeMap::new())),
            inbox: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn with_workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = workspace.into();
        self
    }

    pub async fn spawn(
        &self,
        role: impl Into<String>,
        prompt: impl Into<String>,
        goal: Option<String>,
        parent_depth: usize,
        provider: Arc<dyn LlmProvider>,
    ) -> Result<SubagentSummary> {
        // Always take max(caller_supplied, true_task_local_depth) so an LLM cannot spoof depth=0!
        let effective_parent = parent_depth.max(current_subagent_depth());
        let child_depth = effective_parent + 1;
        if child_depth > self.config.loop_cfg.max_subagent_depth {
            return Err(ArahError::Security(format!(
                "max_subagent_depth ({}) exceeded at depth {child_depth}",
                self.config.loop_cfg.max_subagent_depth
            )));
        }

        let subagent_id = format!("sub_{}", Uuid::new_v4().simple());
        let role_str = role.into();
        let prompt_str = prompt.into();
        let sub_dir = self.sessions_dir.join("subagents");
        let child_session = Arc::new(RwLock::new(SessionStore::open_or_create(
            &sub_dir,
            Some(&subagent_id),
            &format!("subagent: {role_str}"),
        )?));

        let initial = SubagentSummary {
            subagent_id: subagent_id.clone(),
            role: role_str.clone(),
            depth: child_depth,
            state: SubagentState::Running,
            session_id: subagent_id.clone(),
            final_response: None,
            error: None,
            turns_executed: 0,
        };

        let mut cfg = self.config.clone();
        cfg.loop_cfg.auto_refine_turn_verification = false;
        let workspace = self.workspace.clone();
        let allow_shell = self.config.security.allow_shell_tool;
        let blocked_patterns = self.config.security.blocked_shell_patterns.clone();
        let pipe = Arc::clone(&self.pipeline);
        let tape = Arc::clone(&self.tape);
        let ttsr = Arc::clone(&self.ttsr);
        let cont = self.continual.clone();
        let children = Arc::clone(&self.children);
        let inbox = Arc::clone(&self.inbox);
        let sid_clone = subagent_id.clone();
        let role_clone = role_str.clone();

        // Insert the child entry BEFORE calling `tokio::spawn` while holding `self.children`
        // (across synchronous `tokio::spawn`, zero `.await`) so fast-completing children can
        // never race ahead of insertion and concurrent `collect`/`cancel` always observe a
        // consistent handle.
        {
            let mut map = self.children.lock().await;
            map.insert(
                subagent_id.clone(),
                LiveSubagent {
                    summary: initial.clone(),
                    handle: None,
                },
            );
            let handle = tokio::spawn(async move {
                let prefix = format!(
                    "You are subagent '{role_clone}' (depth {child_depth}) under arah-agent profile '{}'. Store large outputs onto TapeStore and return concise verified findings.",
                    cfg.profile.name
                );
                let effective_tier = resolve_harness_tier(
                    &cfg.loop_cfg.mode,
                    &cfg.loop_cfg.harness_tier,
                    &cfg.provider.name,
                    &cfg.provider.model,
                );
                let is_frontier = effective_tier == "frontier";
                let effective_budget = if cfg.loop_cfg.context_token_budget == 128_000 {
                    lookup_model_pricing(&cfg.provider.name, &cfg.provider.model)
                        .map(|p| p.context_window)
                        .unwrap_or(cfg.loop_cfg.context_token_budget)
                } else {
                    cfg.loop_cfg.context_token_budget
                };
                let mut ctx_mgr = ContextManager::new(
                    prefix,
                    effective_budget,
                    cfg.loop_cfg.compaction_trigger_ratio,
                )
                .with_auto_compact(!is_frontier || cfg.loop_cfg.auto_compact_in_frontier);
                if cfg.provider.enable_prompt_cache {
                    ctx_mgr = ctx_mgr
                        .with_masking_policy(MaskingPolicy::CheckpointOnly)
                        .with_cache_stable_tail(true);
                }
                let mut agent = AgentLoop::new(
                    cfg,
                    provider,
                    pipe,
                    child_session,
                    tape,
                    ctx_mgr,
                    ttsr,
                    cont,
                )
                .with_auto_refine_env(workspace, allow_shell, blocked_patterns);
                let result: Result<LoopTurnOutcome> = CURRENT_SUBAGENT_DEPTH
                    .scope(child_depth, agent.run_turn(&prompt_str, goal.as_deref()))
                    .await;

                let mut map = children.lock().await;
                if let Some(entry) = map.get_mut(&sid_clone) {
                    if entry.summary.state == SubagentState::Cancelled {
                        return;
                    }
                    match result {
                        Ok(out) => {
                            entry.summary.state = SubagentState::Completed;
                            entry.summary.turns_executed = out.turns_executed;
                            entry.summary.final_response = Some(out.final_response.clone());
                            inbox.lock().await.push(format!(
                                "[subagent:{sid_clone} ({role_clone}) COMPLETED] {}",
                                out.final_response
                            ));
                        }
                        Err(err) => {
                            entry.summary.state = SubagentState::Failed;
                            entry.summary.error = Some(err.to_string());
                            inbox.lock().await.push(format!(
                                "[subagent:{sid_clone} ({role_clone}) FAILED] {err}"
                            ));
                        }
                    }
                }
            });
            if let Some(entry) = map.get_mut(&subagent_id) {
                entry.handle = Some(handle);
            }
        }
        Ok(initial)
    }

    pub async fn collect(&self, subagent_id: &str) -> Result<SubagentSummary> {
        let handle = {
            let mut map = self.children.lock().await;
            let entry = map
                .get_mut(subagent_id)
                .ok_or_else(|| ArahError::Runtime(format!("unknown subagent '{subagent_id}'")))?;
            entry.handle.take()
        };
        if let Some(jh) = handle {
            let _ = jh.await;
        }
        let map = self.children.lock().await;
        let entry = map
            .get(subagent_id)
            .ok_or_else(|| ArahError::Runtime(format!("unknown subagent '{subagent_id}'")))?;
        Ok(entry.summary.clone())
    }

    pub async fn cancel(&self, subagent_id: &str) -> Result<SubagentSummary> {
        let mut map = self.children.lock().await;
        let entry = map
            .get_mut(subagent_id)
            .ok_or_else(|| ArahError::Runtime(format!("unknown subagent '{subagent_id}'")))?;
        if let Some(jh) = entry.handle.take() {
            jh.abort();
        }
        entry.summary.state = SubagentState::Cancelled;
        Ok(entry.summary.clone())
    }

    pub async fn list(&self) -> Vec<SubagentSummary> {
        self.children
            .lock()
            .await
            .values()
            .map(|c| c.summary.clone())
            .collect()
    }

    pub async fn drain_coalesced_inbox(&self) -> Option<String> {
        let mut q = self.inbox.lock().await;
        if q.is_empty() {
            return None;
        }
        let items = std::mem::take(&mut *q);
        Some(items.join("\n"))
    }
}
