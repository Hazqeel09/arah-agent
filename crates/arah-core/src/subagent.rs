//! Bounded-depth recursive `SubagentSupervisor` with isolated child `SessionStore`s,
//! shared `TapeStore` (`tape://`), cancel-safe concurrent collection, panic-safe monitoring,
//! live throttled progress streaming, guard transparency, and coalesced inbox.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use futures_util::future::{join_all, select_all};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use tokio::task::{AbortHandle, JoinHandle};
use uuid::Uuid;

use arah_config::{Config, resolve_harness_tier};
use arah_tape::TapeStore;
use arah_types::{ArahError, Result};

use crate::context_mgr::{ContextManager, MaskingPolicy};
use crate::continual::ContinualHarness;
use crate::loop_engine::{AgentLoop, LoopTurnOutcome};
use crate::pipeline::{ToolExecutionPipeline, ToolSpec};
use crate::providers::{
    AbortSignal, LlmProvider, ModelResponse, StreamEvent, StreamSink, lookup_model_pricing,
};
use crate::session::{ChatMessage, SessionStore};
use crate::ttsr::TtsrEngine;

const PROGRESS_THROTTLE_MS: u64 = 250;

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

impl SubagentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentGuardBlock {
    pub tool: String,
    pub guard_id: String,
    pub reason: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool: Option<String>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub tool_calls_executed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guard_blocks: Vec<SubagentGuardBlock>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub estimated_cost_usd: f64,
}

/// Full configuration options for spawning a task-local isolated subagent or swarm worker.
#[derive(Debug, Clone, Default)]
pub struct SubagentSpawnOptions {
    pub max_turns: Option<usize>,
    pub timeout_s: Option<f64>,
    pub workspace_override: Option<PathBuf>,
    pub swarm_actor: Option<crate::swarm::SwarmActorContext>,
    pub system_prefix_extra: Option<String>,
    pub read_only: bool,
}

#[derive(Default)]
struct LiveTelemetry {
    turns_executed: usize,
    active_tool: Option<String>,
    tool_calls_executed: usize,
    guard_blocks: Vec<SubagentGuardBlock>,
    last_progress_emit: Option<Instant>,
    estimated_cost_usd: f64,
}

/// Lightweight provider decorator that records real `estimated_cost_usd` into `LiveTelemetry`
/// after every completed LLM turn so `Failed`, `TimedOut`, and `Cancelled` subagents still
/// report accurate accumulated spend.
struct CostTrackingProvider {
    inner: Arc<dyn LlmProvider>,
    telemetry: Arc<std::sync::Mutex<LiveTelemetry>>,
}

#[async_trait::async_trait]
impl LlmProvider for CostTrackingProvider {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<ModelResponse> {
        let resp = self.inner.complete(messages, tools).await?;
        if resp.usage.estimated_cost_usd.is_finite()
            && resp.usage.estimated_cost_usd > 0.0
            && let Ok(mut t) = self.telemetry.lock()
        {
            t.estimated_cost_usd += resp.usage.estimated_cost_usd;
        }
        Ok(resp)
    }

    async fn complete_streaming(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        on_event: Option<StreamSink>,
        abort: Option<AbortSignal>,
    ) -> Result<ModelResponse> {
        let resp = self
            .inner
            .complete_streaming(messages, tools, on_event, abort)
            .await?;
        if resp.usage.estimated_cost_usd.is_finite()
            && resp.usage.estimated_cost_usd > 0.0
            && let Ok(mut t) = self.telemetry.lock()
        {
            t.estimated_cost_usd += resp.usage.estimated_cost_usd;
        }
        Ok(resp)
    }
}

struct AbortHandleGuard(Option<AbortHandle>);

impl AbortHandleGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortHandleGuard {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

struct LiveSubagent {
    summary: SubagentSummary,
    started_at: Instant,
    telemetry: Arc<std::sync::Mutex<LiveTelemetry>>,
    state_tx: watch::Sender<SubagentState>,
    state_rx: watch::Receiver<SubagentState>,
    finished_rx: watch::Receiver<bool>,
    abort_tx: watch::Sender<bool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for LiveSubagent {
    fn drop(&mut self) {
        let _ = self.abort_tx.send_replace(true);
        if let Some(jh) = self.handle.take() {
            jh.abort();
        }
    }
}

fn snapshot_live_summary(entry: &LiveSubagent, timed_out_wait: bool) -> SubagentSummary {
    let mut s = entry.summary.clone();
    if s.state == SubagentState::Running {
        s.elapsed_ms = entry.started_at.elapsed().as_millis() as u64;
        if let Ok(t) = entry.telemetry.lock() {
            s.turns_executed = t.turns_executed;
            s.active_tool = t.active_tool.clone();
            s.tool_calls_executed = t.tool_calls_executed;
            s.guard_blocks = t.guard_blocks.clone();
            if t.estimated_cost_usd.is_finite() && t.estimated_cost_usd > 0.0 {
                s.estimated_cost_usd = s.estimated_cost_usd.max(t.estimated_cost_usd);
            }
        }
        if timed_out_wait {
            s.timed_out = true;
        }
    }
    s
}

async fn wait_for_subagent_terminal(
    mut state_rx: watch::Receiver<SubagentState>,
    mut fin_rx: watch::Receiver<bool>,
) {
    loop {
        if *state_rx.borrow() != SubagentState::Running || *fin_rx.borrow() {
            break;
        }
        tokio::select! {
            res = state_rx.changed() => {
                if res.is_err() || *state_rx.borrow() != SubagentState::Running {
                    break;
                }
            }
            res = fin_rx.changed() => {
                if res.is_err() || *fin_rx.borrow() {
                    break;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_parent_progress(
    parent_sink: &Arc<RwLock<Option<StreamSink>>>,
    subagent_id: &str,
    role: &str,
    state: SubagentState,
    turn: usize,
    active_tool: Option<String>,
    elapsed_ms: u64,
    guard_blocks: usize,
) {
    let sink = parent_sink.read().ok().and_then(|g| g.clone());
    if let Some(ui) = sink {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ui(StreamEvent::SubagentProgress {
                subagent_id: subagent_id.to_string(),
                role: role.to_string(),
                state: state.as_str().to_string(),
                turn,
                active_tool,
                elapsed_ms,
                guard_blocks,
            });
        }));
    }
}

fn format_join_error(err: tokio::task::JoinError) -> String {
    if err.is_panic() {
        let payload = err.into_panic();
        if let Some(s) = payload.downcast_ref::<&str>() {
            format!("subagent panicked: {s}")
        } else if let Some(s) = payload.downcast_ref::<String>() {
            format!("subagent panicked: {s}")
        } else {
            "subagent panicked".to_string()
        }
    } else if err.is_cancelled() {
        "subagent task aborted".to_string()
    } else {
        format!("subagent join error: {err}")
    }
}

fn format_guard_block_lines(blocks: &[SubagentGuardBlock]) -> String {
    if blocks.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for b in blocks {
        out.push_str(&format!(
            "\n[GUARD BLOCKED: {} by {}: {}]",
            b.tool, b.guard_id, b.reason
        ));
    }
    out
}

/// Manages concurrent recursive subagents sharing `TapeStore` while isolating each child's
/// session file and enforcing `config.loop_cfg.max_subagent_depth`.
pub struct SubagentSupervisor {
    config: Config,
    live_provider: Option<Arc<RwLock<arah_config::ProviderConfig>>>,
    sessions_dir: PathBuf,
    workspace: PathBuf,
    pipeline: Arc<ToolExecutionPipeline>,
    tape: Arc<RwLock<TapeStore>>,
    ttsr: Arc<RwLock<TtsrEngine>>,
    continual: Option<Arc<RwLock<ContinualHarness>>>,
    parent_stream_sink: Arc<RwLock<Option<StreamSink>>>,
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
            live_provider: None,
            sessions_dir,
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            pipeline,
            tape,
            ttsr,
            continual,
            parent_stream_sink: Arc::new(RwLock::new(None)),
            children: Arc::new(Mutex::new(BTreeMap::new())),
            inbox: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn with_workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = workspace.into();
        self
    }

    /// Attaches a shared live `ProviderConfig` slot so `/login` and `/model` changes propagate
    /// immediately to newly spawned child subagents and swarm workers.
    pub fn with_live_provider(
        mut self,
        live_provider: Arc<RwLock<arah_config::ProviderConfig>>,
    ) -> Self {
        self.live_provider = Some(live_provider);
        self
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Configures or clears the parent stream sink that receives live throttled
    /// `StreamEvent::SubagentProgress` notifications for all active children.
    pub fn set_parent_stream_sink(&self, sink: Option<StreamSink>) {
        if let Ok(mut g) = self.parent_stream_sink.write() {
            *g = sink;
        }
    }

    pub async fn spawn(
        &self,
        role: impl Into<String>,
        prompt: impl Into<String>,
        goal: Option<String>,
        parent_depth: usize,
        provider: Arc<dyn LlmProvider>,
    ) -> Result<SubagentSummary> {
        self.spawn_with_options(role, prompt, goal, parent_depth, provider, None, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_with_options(
        &self,
        role: impl Into<String>,
        prompt: impl Into<String>,
        goal: Option<String>,
        parent_depth: usize,
        provider: Arc<dyn LlmProvider>,
        max_turns: Option<usize>,
        timeout_s: Option<f64>,
    ) -> Result<SubagentSummary> {
        self.spawn_inner(
            role.into(),
            prompt.into(),
            goal,
            parent_depth,
            provider,
            SubagentSpawnOptions {
                max_turns,
                timeout_s,
                ..Default::default()
            },
        )
        .await
    }

    /// Spawns a child subagent or swarm worker with optional task-local worktree scoping,
    /// `SwarmActorContext`, read-only contract guidance, and extra system prefix instructions.
    /// Returns the spawned child's `subagent_id`.
    pub async fn spawn_with_full_options(
        &self,
        role: &str,
        prompt: &str,
        goal: Option<&str>,
        depth: usize,
        provider: Arc<dyn LlmProvider>,
        opts: SubagentSpawnOptions,
    ) -> Result<String> {
        let summary = self
            .spawn_inner(
                role.to_string(),
                prompt.to_string(),
                goal.map(ToString::to_string),
                depth,
                provider,
                opts,
            )
            .await?;
        Ok(summary.subagent_id)
    }

    async fn spawn_inner(
        &self,
        role_str: String,
        prompt_str: String,
        goal: Option<String>,
        parent_depth: usize,
        provider: Arc<dyn LlmProvider>,
        mut opts: SubagentSpawnOptions,
    ) -> Result<SubagentSummary> {
        // Defense-in-depth (Auditor 3 P0-1): if called from inside a scoped swarm worker,
        // never allow a child subagent to drop its parent's swarm actor, worktree, or read-only
        // isolation constraints!
        if opts.swarm_actor.is_none()
            && let Some(parent_ctx) = crate::swarm::current_swarm_actor()
        {
            opts.workspace_override = Some(parent_ctx.worktree_root.clone());
            opts.read_only = opts.read_only || parent_ctx.read_only;
            opts.swarm_actor = Some(parent_ctx);
        }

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
            active_tool: None,
            elapsed_ms: 0,
            tool_calls_executed: 0,
            guard_blocks: Vec::new(),
            timed_out: false,
            estimated_cost_usd: 0.0,
        };

        let mut cfg = self.config.clone();
        if let Some(ref lp) = self.live_provider
            && let Ok(guard) = lp.read()
        {
            cfg.provider = guard.clone();
        }
        cfg.loop_cfg.auto_refine_turn_verification = false;
        let capped_turns = cfg
            .loop_cfg
            .max_turns
            .min(cfg.loop_cfg.subagent_default_max_turns);
        let default_child_max_turns = capped_turns.max(1);
        cfg.loop_cfg.max_turns = opts
            .max_turns
            .map(|m| m.clamp(1, 200))
            .unwrap_or(default_child_max_turns);
        let timeout_s = opts.timeout_s;

        // Clone TTSR rules into a fresh per-child TtsrEngine (zero shared mutable trigger_counts!)
        let child_ttsr = {
            let mut fresh = TtsrEngine::new();
            if let Ok(parent_ttsr) = self.ttsr.read() {
                for rule in parent_ttsr.list_rules() {
                    let _ = fresh.register_rule(rule);
                }
            }
            Arc::new(RwLock::new(fresh))
        };

        let workspace_override = opts.workspace_override.clone();
        let swarm_actor = opts.swarm_actor.clone();
        let system_prefix_extra = opts.system_prefix_extra.clone();
        let read_only = opts.read_only;
        let workspace = workspace_override
            .clone()
            .unwrap_or_else(|| self.workspace.clone());
        let allow_shell = self.config.security.allow_shell_tool;
        let blocked_patterns = self.config.security.blocked_shell_patterns.clone();
        let pipe = Arc::clone(&self.pipeline);
        let tape = Arc::clone(&self.tape);
        let cont = self.continual.clone();
        let children = Arc::clone(&self.children);
        let inbox = Arc::clone(&self.inbox);
        let parent_sink = Arc::clone(&self.parent_stream_sink);
        let sid_clone = subagent_id.clone();
        let role_clone = role_str.clone();
        let started_at = Instant::now();
        let telemetry = Arc::new(std::sync::Mutex::new(LiveTelemetry::default()));
        let telemetry_child = Arc::clone(&telemetry);

        let (state_tx, state_rx) = watch::channel(SubagentState::Running);
        let (finished_tx, finished_rx) = watch::channel(false);
        let (abort_tx, abort_rx) = watch::channel(false);
        let state_tx_entry = state_tx.clone();
        let abort_tx_monitor = abort_tx.clone();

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
                    started_at,
                    telemetry: Arc::clone(&telemetry),
                    state_tx: state_tx_entry,
                    state_rx,
                    finished_rx,
                    abort_tx,
                    handle: None,
                },
            );

            let handle = tokio::spawn(async move {
                let guard_ids = pipe.guard_ids();
                let guard_clause = if guard_ids.is_empty() {
                    String::new()
                } else {
                    format!(" Active monotonic guards: [{}].", guard_ids.join(", "))
                };
                let mut prefix = format!(
                    "You are subagent '{role_clone}' (depth {child_depth}) under arah-agent profile '{}'. Store large outputs onto TapeStore and return concise verified findings.{guard_clause} If a monotonic guard blocks a tool call, NEVER obfuscate or work around it; report the exact guard_id and reason in your final summary.",
                    cfg.profile.name
                );
                if read_only {
                    prefix.push_str(
                        "\nRead-only verifier/explorer contract: Do NOT modify files or run mutating shell commands; inspect code, run read-only verification checks, and report factual findings.",
                    );
                }
                if let Some(extra) = system_prefix_extra
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    prefix.push_str("\n\n");
                    prefix.push_str(extra);
                }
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
                .with_auto_compact(!is_frontier || cfg.loop_cfg.auto_compact_in_frontier)
                .with_auto_compact_cap(cfg.loop_cfg.auto_compact_cap_tokens);
                if cfg.provider.enable_prompt_cache {
                    ctx_mgr = ctx_mgr
                        .with_masking_policy(MaskingPolicy::CheckpointOnly)
                        .with_cache_stable_tail(true);
                }

                let sink_telemetry = Arc::clone(&telemetry_child);
                let sink_parent = Arc::clone(&parent_sink);
                let sink_sid = sid_clone.clone();
                let sink_role = role_clone.clone();
                let child_sink: StreamSink = Arc::new(move |ev: StreamEvent| {
                    let mut should_emit = false;
                    let mut snap: Option<(usize, Option<String>, usize)> = None;
                    if let Ok(mut t) = sink_telemetry.lock() {
                        match &ev {
                            StreamEvent::TurnStart { turn } => {
                                t.turns_executed = *turn;
                                t.active_tool = None;
                                should_emit = true;
                            }
                            StreamEvent::ToolStart { name, .. } => {
                                t.active_tool = Some(name.clone());
                                should_emit = true;
                            }
                            StreamEvent::ToolEnd {
                                name,
                                blocked_by,
                                summary,
                                ..
                            } => {
                                t.active_tool = None;
                                t.tool_calls_executed = t.tool_calls_executed.saturating_add(1);
                                if let Some(guard_id) = blocked_by {
                                    t.guard_blocks.push(SubagentGuardBlock {
                                        tool: name.clone(),
                                        guard_id: guard_id.clone(),
                                        reason: summary.clone(),
                                    });
                                }
                                should_emit = true;
                            }
                            _ => {
                                let elapsed_ok = t.last_progress_emit.is_none_or(|prev| {
                                    prev.elapsed() >= Duration::from_millis(PROGRESS_THROTTLE_MS)
                                });
                                if elapsed_ok {
                                    should_emit = true;
                                }
                            }
                        }
                        if should_emit {
                            t.last_progress_emit = Some(Instant::now());
                            snap = Some((
                                t.turns_executed,
                                t.active_tool.clone(),
                                t.guard_blocks.len(),
                            ));
                        }
                    }
                    if let Some((turn, active_tool, guard_blocks)) = snap {
                        emit_parent_progress(
                            &sink_parent,
                            &sink_sid,
                            &sink_role,
                            SubagentState::Running,
                            turn,
                            active_tool,
                            started_at.elapsed().as_millis() as u64,
                            guard_blocks,
                        );
                    }
                });

                let tracked_provider: Arc<dyn LlmProvider> = Arc::new(CostTrackingProvider {
                    inner: provider,
                    telemetry: Arc::clone(&telemetry_child),
                });

                let mut agent = AgentLoop::new(
                    cfg,
                    tracked_provider,
                    pipe,
                    child_session,
                    tape,
                    ctx_mgr,
                    child_ttsr,
                    cont,
                )
                .with_auto_refine_env(workspace, allow_shell, blocked_patterns)
                .with_abort_signal(abort_rx)
                .with_stream_sink(child_sink);

                let mut worker = tokio::spawn(async move {
                    CURRENT_SUBAGENT_DEPTH
                        .scope(
                            child_depth,
                            crate::swarm::scope_swarm_execution(
                                workspace_override,
                                swarm_actor,
                                agent.run_turn(&prompt_str, goal.as_deref()),
                            ),
                        )
                        .await
                });
                let mut worker_guard = AbortHandleGuard(Some(worker.abort_handle()));

                enum WorkerOutcome {
                    Finished(
                        Box<std::result::Result<Result<LoopTurnOutcome>, tokio::task::JoinError>>,
                    ),
                    TimedOut(f64),
                }

                let outcome = if let Some(secs) = timeout_s.filter(|s| s.is_finite() && *s > 0.0) {
                    match tokio::time::timeout(Duration::from_secs_f64(secs), &mut worker).await {
                        Ok(join_res) => {
                            worker_guard.disarm();
                            WorkerOutcome::Finished(Box::new(join_res))
                        }
                        Err(_) => {
                            let _ = abort_tx_monitor.send_replace(true);
                            if tokio::time::timeout(Duration::from_secs(1), &mut worker)
                                .await
                                .is_err()
                            {
                                worker.abort();
                            }
                            worker_guard.disarm();
                            WorkerOutcome::TimedOut(secs)
                        }
                    }
                } else {
                    let join_res = worker.await;
                    worker_guard.disarm();
                    WorkerOutcome::Finished(Box::new(join_res))
                };

                let elapsed_ms = started_at.elapsed().as_millis() as u64;
                let (live_turns, live_tool_calls, mut collected_blocks, live_cost_usd) =
                    telemetry_child
                        .lock()
                        .map(|t| {
                            (
                                t.turns_executed,
                                t.tool_calls_executed,
                                t.guard_blocks.clone(),
                                if t.estimated_cost_usd.is_finite() && t.estimated_cost_usd > 0.0 {
                                    t.estimated_cost_usd
                                } else {
                                    0.0
                                },
                            )
                        })
                        .unwrap_or_else(|_| (0, 0, Vec::new(), 0.0));

                let mut final_state = SubagentState::Failed;
                let mut final_turns = live_turns;
                let mut final_guard_count = collected_blocks.len();
                let mut inbox_msg: Option<String> = None;

                {
                    let mut map = children.lock().await;
                    if let Some(entry) = map.get_mut(&sid_clone) {
                        if entry.summary.state == SubagentState::Cancelled {
                            entry.summary.active_tool = None;
                            entry.summary.elapsed_ms = elapsed_ms;
                            entry.summary.turns_executed =
                                entry.summary.turns_executed.max(live_turns);
                            entry.summary.tool_calls_executed =
                                entry.summary.tool_calls_executed.max(live_tool_calls);
                            entry.summary.guard_blocks = collected_blocks;
                            entry.summary.estimated_cost_usd =
                                entry.summary.estimated_cost_usd.max(live_cost_usd);
                            final_state = SubagentState::Cancelled;
                            final_turns = entry.summary.turns_executed;
                            final_guard_count = entry.summary.guard_blocks.len();
                        } else {
                            match outcome {
                                WorkerOutcome::TimedOut(secs) => {
                                    let err_msg = format!("subagent timed out after {secs:.1}s");
                                    entry.summary.state = SubagentState::Failed;
                                    entry.summary.error = Some(err_msg.clone());
                                    entry.summary.timed_out = true;
                                    entry.summary.active_tool = None;
                                    entry.summary.elapsed_ms = elapsed_ms;
                                    entry.summary.turns_executed = live_turns;
                                    entry.summary.tool_calls_executed = live_tool_calls;
                                    entry.summary.guard_blocks = collected_blocks.clone();
                                    entry.summary.estimated_cost_usd =
                                        entry.summary.estimated_cost_usd.max(live_cost_usd);
                                    final_state = SubagentState::Failed;
                                    final_turns = live_turns;
                                    final_guard_count = collected_blocks.len();
                                    let gb = format_guard_block_lines(&collected_blocks);
                                    inbox_msg = Some(format!(
                                        "[subagent:{sid_clone} ({role_clone}) FAILED] {err_msg}{gb}"
                                    ));
                                }
                                WorkerOutcome::Finished(res) => match *res {
                                    Ok(Ok(out)) => {
                                        for tr in &out.tool_results {
                                            if let Some(guard_id) = &tr.blocked_by {
                                                let reason =
                                                    tr.error.clone().unwrap_or_else(|| {
                                                        "blocked by guard".to_string()
                                                    });
                                                let already = collected_blocks.iter().any(|b| {
                                                    b.tool == tr.name
                                                        && b.guard_id == *guard_id
                                                        && b.reason == reason
                                                });
                                                if !already {
                                                    collected_blocks.push(SubagentGuardBlock {
                                                        tool: tr.name.clone(),
                                                        guard_id: guard_id.clone(),
                                                        reason,
                                                    });
                                                }
                                            }
                                        }
                                        entry.summary.state = SubagentState::Completed;
                                        entry.summary.turns_executed = out.turns_executed;
                                        entry.summary.final_response =
                                            Some(out.final_response.clone());
                                        entry.summary.active_tool = None;
                                        entry.summary.elapsed_ms = elapsed_ms;
                                        entry.summary.tool_calls_executed =
                                            live_tool_calls.max(out.tool_results.len());
                                        entry.summary.guard_blocks = collected_blocks.clone();
                                        let out_cost = if out.usage.estimated_cost_usd.is_finite()
                                            && out.usage.estimated_cost_usd > 0.0
                                        {
                                            out.usage.estimated_cost_usd
                                        } else {
                                            0.0
                                        };
                                        entry.summary.estimated_cost_usd =
                                            live_cost_usd.max(out_cost);
                                        final_state = SubagentState::Completed;
                                        final_turns = out.turns_executed;
                                        final_guard_count = collected_blocks.len();
                                        let gb = format_guard_block_lines(&collected_blocks);
                                        inbox_msg = Some(format!(
                                            "[subagent:{sid_clone} ({role_clone}) COMPLETED] {}{gb}",
                                            out.final_response
                                        ));
                                    }
                                    Ok(Err(err)) => {
                                        let err_msg = err.to_string();
                                        entry.summary.state = SubagentState::Failed;
                                        entry.summary.error = Some(err_msg.clone());
                                        entry.summary.active_tool = None;
                                        entry.summary.elapsed_ms = elapsed_ms;
                                        entry.summary.turns_executed = live_turns;
                                        entry.summary.tool_calls_executed = live_tool_calls;
                                        entry.summary.guard_blocks = collected_blocks.clone();
                                        entry.summary.estimated_cost_usd =
                                            entry.summary.estimated_cost_usd.max(live_cost_usd);
                                        final_state = SubagentState::Failed;
                                        final_turns = live_turns;
                                        final_guard_count = collected_blocks.len();
                                        let gb = format_guard_block_lines(&collected_blocks);
                                        inbox_msg = Some(format!(
                                            "[subagent:{sid_clone} ({role_clone}) FAILED] {err_msg}{gb}"
                                        ));
                                    }
                                    Err(join_err) => {
                                        let err_msg = format_join_error(join_err);
                                        entry.summary.state = SubagentState::Failed;
                                        entry.summary.error = Some(err_msg.clone());
                                        entry.summary.active_tool = None;
                                        entry.summary.elapsed_ms = elapsed_ms;
                                        entry.summary.turns_executed = live_turns;
                                        entry.summary.tool_calls_executed = live_tool_calls;
                                        entry.summary.guard_blocks = collected_blocks.clone();
                                        entry.summary.estimated_cost_usd =
                                            entry.summary.estimated_cost_usd.max(live_cost_usd);
                                        final_state = SubagentState::Failed;
                                        final_turns = live_turns;
                                        final_guard_count = collected_blocks.len();
                                        let gb = format_guard_block_lines(&collected_blocks);
                                        inbox_msg = Some(format!(
                                            "[subagent:{sid_clone} ({role_clone}) FAILED] {err_msg}{gb}"
                                        ));
                                    }
                                },
                            }
                        }
                    }
                }

                // Release `children` lock BEFORE acquiring `inbox` lock to prevent lock-order inversions.
                if let Some(msg) = inbox_msg {
                    inbox.lock().await.push(msg);
                }

                // Notify state & finished channels BEFORE invoking the UI callback so even a
                // panicking stream sink can never hang `collect()` or `cancel()`.
                let _ = state_tx.send_replace(final_state);
                let _ = finished_tx.send_replace(true);
                emit_parent_progress(
                    &parent_sink,
                    &sid_clone,
                    &role_clone,
                    final_state,
                    final_turns,
                    None,
                    elapsed_ms,
                    final_guard_count,
                );
            });
            if let Some(entry) = map.get_mut(&subagent_id) {
                entry.handle = Some(handle);
            }
        }
        Ok(initial)
    }

    pub async fn collect(&self, subagent_id: &str) -> Result<SubagentSummary> {
        self.collect_with_timeout(subagent_id, None).await
    }

    /// Cancel-safe collection with optional timeout in seconds. On timeout while the child is still
    /// running, returns `Ok(summary)` with `timed_out: true` and live telemetry WITHOUT detaching
    /// or killing the child task, so later `collect` calls can keep awaiting the same child.
    pub async fn collect_with_timeout(
        &self,
        subagent_id: &str,
        timeout_s: Option<f64>,
    ) -> Result<SubagentSummary> {
        let (state_rx, fin_rx) = {
            let map = self.children.lock().await;
            let entry = map
                .get(subagent_id)
                .ok_or_else(|| ArahError::Runtime(format!("unknown subagent '{subagent_id}'")))?;
            if entry.summary.state != SubagentState::Running {
                return Ok(snapshot_live_summary(entry, false));
            }
            (entry.state_rx.clone(), entry.finished_rx.clone())
        };

        let wait_fut = wait_for_subagent_terminal(state_rx, fin_rx);

        let did_timeout = if let Some(secs) = timeout_s.filter(|s| s.is_finite() && *s >= 0.0) {
            tokio::time::timeout(Duration::from_secs_f64(secs), wait_fut)
                .await
                .is_err()
        } else {
            wait_fut.await;
            false
        };

        let mut map = self.children.lock().await;
        let entry = map
            .get_mut(subagent_id)
            .ok_or_else(|| ArahError::Runtime(format!("unknown subagent '{subagent_id}'")))?;
        if !did_timeout
            && entry.summary.state == SubagentState::Running
            && (entry.handle.as_ref().is_some_and(JoinHandle::is_finished)
                || entry.finished_rx.has_changed().is_err())
        {
            let mut snap = snapshot_live_summary(entry, false);
            snap.state = SubagentState::Failed;
            snap.active_tool = None;
            snap.error = Some("subagent monitor terminated unexpectedly".to_string());
            entry.summary = snap.clone();
            let _ = entry.state_tx.send_replace(SubagentState::Failed);
            return Ok(snap);
        }
        Ok(snapshot_live_summary(entry, did_timeout))
    }

    /// Cancel-safe collection over multiple subagent IDs (waiting for ALL when `wait_any == false`,
    /// or returning as soon as ANY child finishes when `wait_any == true`), with optional timeout.
    pub async fn collect_many(
        &self,
        subagent_ids: &[String],
        timeout_s: Option<f64>,
        wait_any: bool,
    ) -> Result<Vec<SubagentSummary>> {
        if subagent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let receivers: Vec<(watch::Receiver<SubagentState>, watch::Receiver<bool>)> = {
            let map = self.children.lock().await;
            let mut rxs = Vec::with_capacity(subagent_ids.len());
            for id in subagent_ids {
                let entry = map
                    .get(id)
                    .ok_or_else(|| ArahError::Runtime(format!("unknown subagent '{id}'")))?;
                rxs.push((entry.state_rx.clone(), entry.finished_rx.clone()));
            }
            rxs
        };

        let wait_fut = async move {
            let futs: Vec<_> = receivers
                .into_iter()
                .map(|(state_rx, fin_rx)| Box::pin(wait_for_subagent_terminal(state_rx, fin_rx)))
                .collect();
            if wait_any {
                let _ = select_all(futs).await;
            } else {
                join_all(futs).await;
            }
        };

        let did_timeout = if let Some(secs) = timeout_s.filter(|s| s.is_finite() && *s >= 0.0) {
            tokio::time::timeout(Duration::from_secs_f64(secs), wait_fut)
                .await
                .is_err()
        } else {
            wait_fut.await;
            false
        };

        let mut map = self.children.lock().await;
        let mut out = Vec::with_capacity(subagent_ids.len());
        for id in subagent_ids {
            let entry = map
                .get_mut(id)
                .ok_or_else(|| ArahError::Runtime(format!("unknown subagent '{id}'")))?;
            if entry.summary.state == SubagentState::Running
                && (entry.handle.as_ref().is_some_and(JoinHandle::is_finished)
                    || entry.finished_rx.has_changed().is_err())
            {
                let mut snap = snapshot_live_summary(entry, false);
                snap.state = SubagentState::Failed;
                snap.active_tool = None;
                snap.error = Some("subagent monitor terminated unexpectedly".to_string());
                entry.summary = snap.clone();
                let _ = entry.state_tx.send_replace(SubagentState::Failed);
                out.push(snap);
            } else {
                out.push(snapshot_live_summary(entry, did_timeout));
            }
        }
        Ok(out)
    }

    /// Cooperatively cancels a running subagent: copies live telemetry into summary, signals
    /// `abort_tx`, waits up to 2 seconds for clean teardown (repairing dangling tool calls),
    /// and aborts the task handle if still active.
    pub async fn cancel(&self, subagent_id: &str) -> Result<SubagentSummary> {
        let mut fin_rx = {
            let mut map = self.children.lock().await;
            let entry = map
                .get_mut(subagent_id)
                .ok_or_else(|| ArahError::Runtime(format!("unknown subagent '{subagent_id}'")))?;
            if entry.summary.state != SubagentState::Running {
                return Ok(snapshot_live_summary(entry, false));
            }
            if let Ok(t) = entry.telemetry.lock() {
                entry.summary.turns_executed = t.turns_executed;
                entry.summary.tool_calls_executed = t.tool_calls_executed;
                entry.summary.guard_blocks = t.guard_blocks.clone();
                if t.estimated_cost_usd.is_finite() && t.estimated_cost_usd > 0.0 {
                    entry.summary.estimated_cost_usd =
                        entry.summary.estimated_cost_usd.max(t.estimated_cost_usd);
                }
            }
            entry.summary.elapsed_ms = entry.started_at.elapsed().as_millis() as u64;
            entry.summary.active_tool = None;
            entry.summary.state = SubagentState::Cancelled;
            let _ = entry.abort_tx.send_replace(true);
            let _ = entry.state_tx.send_replace(SubagentState::Cancelled);
            entry.finished_rx.clone()
        };

        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if *fin_rx.borrow() {
                    break;
                }
                if fin_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;

        let mut map = self.children.lock().await;
        let entry = map
            .get_mut(subagent_id)
            .ok_or_else(|| ArahError::Runtime(format!("unknown subagent '{subagent_id}'")))?;
        if !*entry.finished_rx.borrow()
            && let Some(jh) = entry.handle.take()
        {
            jh.abort();
        }
        if let Ok(t) = entry.telemetry.lock() {
            entry.summary.turns_executed = entry.summary.turns_executed.max(t.turns_executed);
            entry.summary.tool_calls_executed =
                entry.summary.tool_calls_executed.max(t.tool_calls_executed);
            if t.guard_blocks.len() > entry.summary.guard_blocks.len() {
                entry.summary.guard_blocks = t.guard_blocks.clone();
            }
            if t.estimated_cost_usd.is_finite() && t.estimated_cost_usd > 0.0 {
                entry.summary.estimated_cost_usd =
                    entry.summary.estimated_cost_usd.max(t.estimated_cost_usd);
            }
        }
        entry.summary.state = SubagentState::Cancelled;
        entry.summary.active_tool = None;
        entry.summary.elapsed_ms = entry.started_at.elapsed().as_millis() as u64;
        let _ = entry.state_tx.send_replace(SubagentState::Cancelled);
        Ok(snapshot_live_summary(entry, false))
    }

    pub async fn list(&self) -> Vec<SubagentSummary> {
        self.children
            .lock()
            .await
            .values()
            .map(|c| snapshot_live_summary(c, false))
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
