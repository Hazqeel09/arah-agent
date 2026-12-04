//! Multi-harness fleet registry (`FleetRegistry`, `StructuredAgentDefinition` / `AgentLaunchSpec`)
//! and persistent multi-harness session supervisor (`ManagedAgentSupervisor`).

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, broadcast, watch};
use tokio::task::{AbortHandle, JoinHandle};

use arah_types::{ArahError, Result};

use crate::harness_detect::{
    AgentLifecycleState, DetectionInput, DetectionSource, HarnessExplainReport,
    HarnessLifecycleArbiter, HarnessManifestRegistry, ManifestReloadReport, extract_osc_from_chunk,
    identify_harness_from_argv_with_registry, strip_ansi_escapes,
};

/// Maximum number of completed output lines retained per managed agent.
pub const MAX_OUTPUT_LINES: usize = 2000;
/// Maximum byte length of a single buffered output line.
const MAX_SINGLE_LINE_BYTES: usize = 8192;
/// Maximum number of stopped agent records retained in memory.
const MAX_RETAINED_STOPPED_AGENTS: usize = 128;
/// Maximum number of output lines retained after an agent is stopped.
const STOPPED_OUTPUT_TAIL_LINES: usize = 100;
/// Maximum trailing incomplete ANSI/OSC escape carryover bytes per stream.
const MAX_ESC_CARRY_BYTES: usize = 512;
/// Quiet-settle window when Phase 1 woke only on output without a lifecycle state change.
const QUIET_SETTLE_MS: u64 = 250;
/// Default Phase-1 activity/ack timeout for `prompt_agent(..., wait=true)` in milliseconds.
pub const DEFAULT_STALL_TIMEOUT_MS: u64 = 5_000;
/// Default total wait timeout in milliseconds.
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 60_000;

/// Declarative launch specification for a harness in [`FleetRegistry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredAgentDefinition {
    pub id: String,
    pub harness_kind: String,
    pub command: Vec<String>,
    pub capabilities: Vec<String>,
    pub supports_headless: bool,
}

/// Backward-compatible alias for [`StructuredAgentDefinition`].
pub type AgentLaunchSpec = StructuredAgentDefinition;

/// Static registry of configured multi-harness agent launch specs.
#[derive(Debug, Default)]
pub struct FleetRegistry {
    agents: BTreeMap<String, StructuredAgentDefinition>,
}

impl FleetRegistry {
    pub fn with_defaults() -> Self {
        let mut reg = Self::default();
        for def in [
            StructuredAgentDefinition {
                id: "arah-agent".into(),
                harness_kind: "arah-agent".into(),
                command: vec!["arah-agent".into(), "run".into()],
                capabilities: vec![
                    "arah".into(),
                    "demotic".into(),
                    "tape".into(),
                    "lean4".into(),
                ],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "claude".into(),
                harness_kind: "claude-code".into(),
                command: vec!["claude".into(), "-p".into()],
                capabilities: vec!["coding".into(), "review".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "codex".into(),
                harness_kind: "codex".into(),
                command: vec!["codex".into(), "exec".into()],
                capabilities: vec!["coding".into(), "refactor".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "antigravity".into(),
                harness_kind: "antigravity".into(),
                command: vec!["agy".into(), "run".into()],
                capabilities: vec!["coding".into(), "research".into(), "planning".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "kimi".into(),
                harness_kind: "kimi".into(),
                command: vec!["kimi".into(), "--print".into()],
                capabilities: vec!["coding".into(), "reasoning".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "pi".into(),
                harness_kind: "pi".into(),
                command: vec!["pi".into(), "-p".into()],
                capabilities: vec!["coding".into(), "hashline".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "omp".into(),
                harness_kind: "oh-my-pi".into(),
                command: vec!["omp".into(), "-p".into()],
                capabilities: vec!["coding".into(), "hashline".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "opencode".into(),
                harness_kind: "opencode".into(),
                command: vec!["opencode".into(), "run".into()],
                capabilities: vec!["coding".into(), "refactor".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "gemini".into(),
                harness_kind: "gemini".into(),
                command: vec!["gemini".into(), "-p".into()],
                capabilities: vec!["coding".into(), "research".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "cursor".into(),
                harness_kind: "cursor".into(),
                command: vec!["cursor-agent".into(), "-p".into()],
                capabilities: vec!["coding".into(), "edit".into()],
                supports_headless: true,
            },
        ] {
            reg.register(def);
        }
        reg
    }

    pub fn register(&mut self, def: StructuredAgentDefinition) {
        self.agents.insert(def.id.clone(), def);
    }

    pub fn get(&self, id: &str) -> Option<&StructuredAgentDefinition> {
        self.agents.get(id)
    }

    pub fn list(&self) -> Vec<StructuredAgentDefinition> {
        self.agents.values().cloned().collect()
    }
}

/// Validates a managed agent name against `[a-z][a-z0-9_-]{0,31}`.
pub fn validate_agent_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return Err(ArahError::Orchestration(format!(
            "invalid agent name '{name}': must match [a-z][a-z0-9_-]{{0,31}}"
        )));
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err(ArahError::Orchestration(format!(
            "invalid agent name '{name}': must start with a lowercase ASCII letter"
        )));
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err(ArahError::Orchestration(format!(
            "invalid agent name '{name}': only [a-z0-9_-] allowed"
        )));
    }
    if let Some(rest) = name.strip_prefix("ag_")
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ArahError::Orchestration(format!(
            "invalid agent name '{name}': names matching ^ag_[0-9]+$ are reserved for opaque agent IDs"
        )));
    }
    Ok(())
}

/// Public snapshot of a supervised managed agent session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedAgentInfo {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub cwd: String,
    pub command: Vec<String>,
    pub dag_node_id: Option<String>,
    pub pid: Option<u32>,
    pub running: bool,
    pub stopped: bool,
    pub exit_code: Option<i32>,
    pub state: AgentLifecycleState,
    pub source: DetectionSource,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
    pub unseen_done: bool,
    pub hook_authoritative: bool,
    pub session_ref: Option<String>,
    pub injected_env: BTreeMap<String, String>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// Structured result returned by [`ManagedAgentSupervisor::prompt_agent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptAgentResult {
    pub agent: ManagedAgentInfo,
    pub waited: bool,
    pub settled: bool,
    pub pre_seq: u64,
    pub post_seq: u64,
    pub output_tail: Vec<String>,
}

/// Lifecycle transition event emitted whenever a managed agent starts, changes state, or stops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStateTransition {
    pub agent_id: String,
    pub name: String,
    pub kind: String,
    pub dag_node_id: Option<String>,
    pub previous_state: AgentLifecycleState,
    pub state: AgentLifecycleState,
    pub source: DetectionSource,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
    pub unseen_done: bool,
    pub session_ref: Option<String>,
    pub exit_code: Option<i32>,
    pub reason: String,
    pub timestamp_ms: u64,
}

/// Synchronous hook callback invoked immediately on every [`AgentStateTransition`].
pub type TransitionListener = Arc<dyn Fn(AgentStateTransition) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AgentWatchSnapshot {
    state: AgentLifecycleState,
    state_change_seq: u64,
    output_seq: u64,
    running: bool,
    stopped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamSource {
    Stdout,
    Stderr,
}

struct ManagedAgentRecord {
    order_seq: u64,
    id: String,
    name: String,
    kind: String,
    cwd: PathBuf,
    command: Vec<String>,
    dag_node_id: Option<String>,
    injected_env: BTreeMap<String, String>,
    pid: Option<u32>,
    running: bool,
    stopped: bool,
    stopped_seq: Option<u64>,
    exit_code: Option<i32>,
    output_lines: VecDeque<String>,
    stdout_partial: String,
    stdout_pending_cr: bool,
    stderr_partial: String,
    stderr_pending_cr: bool,
    output_seq: u64,
    osc_title: Option<String>,
    osc_progress: Option<String>,
    arbiter: HarnessLifecycleArbiter,
    created_ms: u64,
    updated_ms: u64,
    watch_tx: watch::Sender<AgentWatchSnapshot>,
    prompt_lock: Arc<AsyncMutex<()>>,
    stdin: Option<Arc<AsyncMutex<ChildStdin>>>,
    child_handle: Option<Arc<AsyncMutex<Option<Child>>>>,
    reader_tasks: Vec<AbortHandle>,
}

impl ManagedAgentRecord {
    fn snapshot_info(&self) -> ManagedAgentInfo {
        ManagedAgentInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind.clone(),
            cwd: self.cwd.display().to_string(),
            command: self.command.clone(),
            dag_node_id: self.dag_node_id.clone(),
            pid: self.pid,
            running: self.running,
            stopped: self.stopped,
            exit_code: self.exit_code,
            state: self.arbiter.state(),
            source: self.arbiter.source(),
            state_change_seq: self.arbiter.state_change_seq(),
            completion_seq: self.arbiter.completion_seq(),
            unseen_done: self.arbiter.unseen_done(),
            hook_authoritative: self.arbiter.hook_authoritative(),
            session_ref: self.arbiter.session_ref().map(ToString::to_string),
            injected_env: self.injected_env.clone(),
            created_ms: self.created_ms,
            updated_ms: self.updated_ms,
        }
    }

    fn watch_snapshot(&self) -> AgentWatchSnapshot {
        AgentWatchSnapshot {
            state: self.arbiter.state(),
            state_change_seq: self.arbiter.state_change_seq(),
            output_seq: self.output_seq,
            running: self.running,
            stopped: self.stopped,
        }
    }

    fn notify_watch(&self) {
        // `send_replace` updates the stored snapshot even when zero receivers are currently subscribed,
        // preventing late `agent.wait` callers from seeing a stale pre-transition state.
        let _ = self.watch_tx.send_replace(self.watch_snapshot());
    }

    fn recent_lines(&self, limit: usize) -> Vec<String> {
        let cap = limit.min(MAX_OUTPUT_LINES);
        if cap == 0 {
            return Vec::new();
        }
        let has_stdout = !self.stdout_partial.is_empty();
        let has_stderr = !self.stderr_partial.is_empty();
        let total = self.output_lines.len() + usize::from(has_stdout) + usize::from(has_stderr);
        let skip = total.saturating_sub(cap);

        let mut out = Vec::with_capacity(total.min(cap));
        let mut idx = 0usize;
        for line in &self.output_lines {
            if idx >= skip && out.len() < cap {
                out.push(line.clone());
            }
            idx += 1;
        }
        if has_stdout {
            if idx >= skip && out.len() < cap {
                out.push(self.stdout_partial.clone());
            }
            idx += 1;
        }
        if has_stderr && idx >= skip && out.len() < cap {
            out.push(self.stderr_partial.clone());
        }
        out
    }

    fn build_detection_input(&self) -> DetectionInput {
        let screen_text = self.recent_lines(200).join("\n");
        DetectionInput {
            screen_text,
            osc_title: self.osc_title.clone(),
            osc_progress: self.osc_progress.clone(),
            argv: self.command.clone(),
            process_exited: !self.running && self.pid.is_some(),
            exit_code: self.exit_code,
            now_ms: None,
        }
    }

    fn ingest_chunk_for(&mut self, stream: StreamSource, raw_chunk: &str) {
        let (title, prog) = extract_osc_from_chunk(raw_chunk);
        if let Some(t) = title {
            self.osc_title = if t.is_empty() { None } else { Some(t) };
        }
        if let Some(p) = prog {
            if p == "0" || p.starts_with("0;") {
                self.osc_progress = None;
            } else {
                self.osc_progress = Some(p);
            }
        }
        let cleaned = strip_ansi_escapes(raw_chunk);
        let (partial, pending_cr) = match stream {
            StreamSource::Stdout => (&mut self.stdout_partial, &mut self.stdout_pending_cr),
            StreamSource::Stderr => (&mut self.stderr_partial, &mut self.stderr_pending_cr),
        };
        for ch in cleaned.chars() {
            if ch == '\r' {
                *pending_cr = true;
            } else if ch == '\n' {
                *pending_cr = false;
                let line = std::mem::take(partial);
                if self.output_lines.len() >= MAX_OUTPUT_LINES {
                    self.output_lines.pop_front();
                }
                self.output_lines.push_back(line);
            } else {
                if *pending_cr {
                    partial.clear();
                    *pending_cr = false;
                }
                if partial.len() + ch.len_utf8() <= MAX_SINGLE_LINE_BYTES {
                    partial.push(ch);
                }
            }
        }
        self.output_seq = self.output_seq.saturating_add(1);
        self.updated_ms = now_ms();
    }

    fn flush_partial(&mut self, stream: StreamSource) -> bool {
        let (partial, pending_cr) = match stream {
            StreamSource::Stdout => (&mut self.stdout_partial, &mut self.stdout_pending_cr),
            StreamSource::Stderr => (&mut self.stderr_partial, &mut self.stderr_pending_cr),
        };
        *pending_cr = false;
        if partial.is_empty() {
            return false;
        }
        let line = std::mem::take(partial);
        if self.output_lines.len() >= MAX_OUTPUT_LINES {
            self.output_lines.pop_front();
        }
        self.output_lines.push_back(line);
        self.output_seq = self.output_seq.saturating_add(1);
        self.updated_ms = now_ms();
        true
    }

    fn evaluate_and_transition(
        &mut self,
        reg: &HarnessManifestRegistry,
        reason: &str,
    ) -> Option<AgentStateTransition> {
        let input = self.build_detection_input();
        let dec = self.arbiter.evaluate_with_registry(&input, reg);
        if dec.frozen_by_rule.is_none()
            && dec.source == DetectionSource::ScreenManifest
            && dec.winning_rule_id.is_some()
            && matches!(
                dec.state,
                AgentLifecycleState::Idle | AgentLifecycleState::Done
            )
        {
            self.osc_title = None;
            self.osc_progress = None;
        }
        self.notify_watch();
        if dec.changed {
            Some(self.make_transition(dec.previous_state, reason))
        } else {
            None
        }
    }

    fn compact_for_stopped(&mut self) {
        let _ = self.flush_partial(StreamSource::Stdout);
        let _ = self.flush_partial(StreamSource::Stderr);
        while self.output_lines.len() > STOPPED_OUTPUT_TAIL_LINES {
            self.output_lines.pop_front();
        }
        self.output_lines.shrink_to_fit();
    }

    fn make_transition(
        &self,
        previous_state: AgentLifecycleState,
        reason: impl Into<String>,
    ) -> AgentStateTransition {
        AgentStateTransition {
            agent_id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind.clone(),
            dag_node_id: self.dag_node_id.clone(),
            previous_state,
            state: self.arbiter.state(),
            source: self.arbiter.source(),
            state_change_seq: self.arbiter.state_change_seq(),
            completion_seq: self.arbiter.completion_seq(),
            unseen_done: self.arbiter.unseen_done(),
            session_ref: self.arbiter.session_ref().map(ToString::to_string),
            exit_code: self.exit_code,
            reason: reason.into(),
            timestamp_ms: now_ms(),
        }
    }
}

struct SupervisorInner {
    registry: Arc<HarnessManifestRegistry>,
    socket_path: Option<PathBuf>,
    agents: BTreeMap<String, ManagedAgentRecord>,
    /// Active (non-stopped) agent name -> opaque ID (`ag_N`).
    active_names: BTreeMap<String, String>,
    listener: Option<TransitionListener>,
}

impl SupervisorInner {
    fn prune_stopped_agents(&mut self, protect_id: Option<&str>) {
        let stopped_count = self.agents.values().filter(|r| r.stopped).count();
        if stopped_count <= MAX_RETAINED_STOPPED_AGENTS {
            return;
        }
        let excess = stopped_count - MAX_RETAINED_STOPPED_AGENTS;
        let mut stopped_ids: Vec<(u64, u64, String)> = self
            .agents
            .values()
            .filter(|r| r.stopped && protect_id != Some(r.id.as_str()))
            .map(|r| (r.stopped_seq.unwrap_or(u64::MAX), r.order_seq, r.id.clone()))
            .collect();
        stopped_ids.sort_by_key(|(stopped_seq, order_seq, _)| (*stopped_seq, *order_seq));
        for (_, _, id) in stopped_ids.into_iter().take(excess) {
            self.agents.remove(&id);
        }
    }
}

impl Drop for SupervisorInner {
    fn drop(&mut self) {
        for rec in self.agents.values_mut() {
            for h in rec.reader_tasks.drain(..) {
                h.abort();
            }
            rec.stdin.take();
            if let Some(child_mu) = rec.child_handle.take()
                && let Ok(mut child_guard) = child_mu.try_lock()
                && let Some(mut child) = child_guard.take()
            {
                let _ = child.start_kill();
            }
        }
    }
}

/// Thread-safe, async persistent multi-harness session supervisor.
pub struct ManagedAgentSupervisor {
    next_id: AtomicU64,
    next_stopped_seq: AtomicU64,
    inner: Arc<StdMutex<SupervisorInner>>,
    transitions_tx: broadcast::Sender<AgentStateTransition>,
}

impl Default for ManagedAgentSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl ManagedAgentSupervisor {
    pub fn new() -> Self {
        Self::with_registry(HarnessManifestRegistry::with_defaults())
    }

    pub fn with_registry(registry: HarnessManifestRegistry) -> Self {
        let (transitions_tx, _) = broadcast::channel(512);
        Self {
            next_id: AtomicU64::new(1),
            next_stopped_seq: AtomicU64::new(1),
            inner: Arc::new(StdMutex::new(SupervisorInner {
                registry: Arc::new(registry),
                socket_path: None,
                agents: BTreeMap::new(),
                active_names: BTreeMap::new(),
                listener: None,
            })),
            transitions_tx,
        }
    }

    /// Returns the number of active (non-stopped and running) managed agents.
    pub fn active_agent_count(&self) -> usize {
        let Ok(guard) = self.inner.lock() else {
            return 0;
        };
        guard
            .agents
            .values()
            .filter(|r| !r.stopped && r.running)
            .count()
    }

    /// Configures the daemon Unix socket path injected as `ARAH_SOCKET_PATH` into spawned agents.
    pub fn set_socket_path(&self, path: Option<PathBuf>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.socket_path = path;
        }
    }

    /// Installs a synchronous callback invoked immediately on every lifecycle transition.
    pub fn set_transition_listener(&self, listener: TransitionListener) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.listener = Some(listener);
        }
    }

    /// Subscribes to async broadcast notifications of all agent lifecycle transitions.
    pub fn subscribe_transitions(&self) -> broadcast::Receiver<AgentStateTransition> {
        self.transitions_tx.subscribe()
    }

    /// Hot-reloads TOML harness detection manifests (from `dir` or configured override dir)
    /// and updates every tracked managed agent's compiled manifest immediately.
    pub async fn reload_manifests(&self, dir: Option<&Path>) -> Result<ManifestReloadReport> {
        let target_dir = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            match dir {
                Some(d) => Some(d.to_path_buf()),
                None => guard.registry.override_dir().map(Path::to_path_buf),
            }
        };

        let mut fresh = HarnessManifestRegistry::with_builtins();
        fresh.set_override_dir(target_dir);
        let report = fresh.reload();
        let fresh_arc = Arc::new(fresh);

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
        guard.registry = Arc::clone(&fresh_arc);
        for rec in guard.agents.values_mut() {
            rec.arbiter.refresh_manifest(&fresh_arc);
        }
        Ok(report)
    }

    fn emit_transition(&self, listener: Option<TransitionListener>, ev: AgentStateTransition) {
        if let Some(cb) = listener {
            cb(ev.clone());
        }
        let _ = self.transitions_tx.send(ev);
    }

    fn resolve_id_locked(guard: &SupervisorInner, target: &str) -> Result<String> {
        let key = target.trim();
        if key.is_empty() {
            return Err(ArahError::Orchestration(
                "agent target must not be empty".into(),
            ));
        }
        if guard.agents.contains_key(key) {
            return Ok(key.to_string());
        }
        if let Some(id) = guard.active_names.get(key)
            && guard.agents.contains_key(id)
        {
            return Ok(id.clone());
        }
        // Fallback to most recent stopped agent matching `name`.
        if let Some(rec) = guard
            .agents
            .values()
            .filter(|r| r.name == key)
            .max_by_key(|r| r.order_seq)
        {
            return Ok(rec.id.clone());
        }
        Err(ArahError::Orchestration(format!(
            "agent_not_found: no managed agent matches '{key}'"
        )))
    }

    /// Starts a new supervised agent session (spawning `custom_cmd` if provided, or attaching a
    /// logical hook-driven session when `custom_cmd` is `None`).
    pub async fn start_agent(
        &self,
        name: impl Into<String>,
        kind: impl Into<String>,
        cwd: impl Into<PathBuf>,
        custom_cmd: Option<Vec<String>>,
        dag_node_id: Option<String>,
    ) -> Result<ManagedAgentInfo> {
        let name = name.into();
        validate_agent_name(&name)?;

        let mut cwd_path = cwd.into();
        if cwd_path.as_os_str().is_empty() {
            cwd_path = std::env::current_dir()?;
        }

        let cmd_vec: Vec<String> = custom_cmd
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();

        // Clone registry Arc under brief lock and resolve harness kind + arbiter OUTSIDE the mutex.
        let registry_arc = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            Arc::clone(&guard.registry)
        };

        let raw_kind = kind.into();
        let canonical_kind = if (raw_kind.trim().is_empty()
            || raw_kind.eq_ignore_ascii_case("auto"))
            && !cmd_vec.is_empty()
        {
            identify_harness_from_argv_with_registry(&cmd_vec, &registry_arc)
                .unwrap_or_else(|| "arah-agent".to_string())
        } else if let Some(id_match) = registry_arc.resolve_id(&raw_kind) {
            id_match.to_string()
        } else if !raw_kind.trim().is_empty() {
            raw_kind.trim().to_ascii_lowercase()
        } else {
            "arah-agent".to_string()
        };
        let mut arbiter = HarnessLifecycleArbiter::new(&canonical_kind, &registry_arc);

        // Reserve active name + allocate monotonic ID under brief sync lock.
        let (order_seq, id, socket_path) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            if guard.active_names.contains_key(&name) {
                return Err(ArahError::Orchestration(format!(
                    "agent_name_exists: active agent named '{name}' already exists"
                )));
            }
            if !Arc::ptr_eq(&guard.registry, &registry_arc) {
                arbiter.refresh_manifest(&guard.registry);
            }
            let order_seq = self.next_id.fetch_add(1, Ordering::Relaxed);
            let id = format!("ag_{order_seq}");
            let sock = guard.socket_path.clone();
            // Reserve name atomically before child spawn; rolled back on spawn error.
            guard.active_names.insert(name.clone(), id.clone());
            (order_seq, id, sock)
        };

        // Build deterministic caller env injection map.
        let mut injected_env = BTreeMap::new();
        injected_env.insert("ARAH_ENV".into(), "1".into());
        injected_env.insert("ARAH_AGENT_NAME".into(), name.clone());
        injected_env.insert("ARAH_AGENT_ID".into(), id.clone());
        if let Some(ref sock) = socket_path {
            injected_env.insert("ARAH_SOCKET_PATH".into(), sock.display().to_string());
        }
        if let Some(ref node) = dag_node_id
            && !node.trim().is_empty()
        {
            injected_env.insert("ARAH_DAG_NODE_ID".into(), node.clone());
        }

        // Spawn child if `custom_cmd` is provided; otherwise logical hook-driven session.
        let (pid, stdin_arc, child_arc, stdout_pipe, stderr_pipe) = if !cmd_vec.is_empty() {
            if !cwd_path.exists() {
                if let Ok(mut guard) = self.inner.lock() {
                    guard.active_names.remove(&name);
                }
                return Err(ArahError::Orchestration(format!(
                    "agent cwd '{}' does not exist",
                    cwd_path.display()
                )));
            }
            let mut command = Command::new(&cmd_vec[0]);
            command
                .args(&cmd_vec[1..])
                .current_dir(&cwd_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            for (k, v) in &injected_env {
                command.env(k, v);
            }
            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(err) => {
                    if let Ok(mut guard) = self.inner.lock() {
                        guard.active_names.remove(&name);
                    }
                    return Err(ArahError::Runtime(format!(
                        "failed to spawn agent '{name}' ({}): {err}",
                        cmd_vec[0]
                    )));
                }
            };
            let pid = child.id();
            let stdin = child.stdin.take().map(|s| Arc::new(AsyncMutex::new(s)));
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let child_arc = Some(Arc::new(AsyncMutex::new(Some(child))));
            (pid, stdin, child_arc, stdout, stderr)
        } else {
            (None, None, None, None, None)
        };

        let now = now_ms();
        let initial_watch = AgentWatchSnapshot {
            state: arbiter.state(),
            state_change_seq: arbiter.state_change_seq(),
            output_seq: 0,
            running: true,
            stopped: false,
        };
        let (watch_tx, _) = watch::channel(initial_watch);

        let record = ManagedAgentRecord {
            order_seq,
            id: id.clone(),
            name: name.clone(),
            kind: canonical_kind,
            cwd: cwd_path,
            command: cmd_vec,
            dag_node_id,
            injected_env,
            pid,
            running: true,
            stopped: false,
            stopped_seq: None,
            exit_code: None,
            output_lines: VecDeque::new(),
            stdout_partial: String::new(),
            stdout_pending_cr: false,
            stderr_partial: String::new(),
            stderr_pending_cr: false,
            output_seq: 0,
            osc_title: None,
            osc_progress: None,
            arbiter,
            created_ms: now,
            updated_ms: now,
            watch_tx,
            prompt_lock: Arc::new(AsyncMutex::new(())),
            stdin: stdin_arc,
            child_handle: child_arc.clone(),
            reader_tasks: Vec::new(),
        };

        let (info, transition, listener) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let info = record.snapshot_info();
            let tr = record.make_transition(AgentLifecycleState::Unknown, "started");
            let listener = guard.listener.clone();
            guard.agents.insert(id.clone(), record);
            (info, tr, listener)
        };

        // Emit `started` BEFORE spawning readers/exit reaper so listeners (e.g. DAG dispatch start)
        // ALWAYS observe `started` strictly before any fast `process_exited` or `screen_output`!
        self.emit_transition(listener, transition);

        // Spawn background stdout/stderr readers & exit reaper holding Weak<SupervisorInner>
        // so dropping ManagedAgentSupervisor immediately breaks cycles and reaps child processes.
        if let Some(child_mu) = child_arc {
            let mut abort_handles = Vec::with_capacity(3);
            let mut out_join: Option<JoinHandle<()>> = None;
            let mut err_join: Option<JoinHandle<()>> = None;

            if let Some(stdout) = stdout_pipe {
                let inner_w = Arc::downgrade(&self.inner);
                let tx_c = self.transitions_tx.clone();
                let id_c = id.clone();
                let handle = tokio::spawn(async move {
                    pump_stream(stdout, StreamSource::Stdout, inner_w, tx_c, id_c).await;
                });
                abort_handles.push(handle.abort_handle());
                out_join = Some(handle);
            }
            if let Some(stderr) = stderr_pipe {
                let inner_w = Arc::downgrade(&self.inner);
                let tx_c = self.transitions_tx.clone();
                let id_c = id.clone();
                let handle = tokio::spawn(async move {
                    pump_stream(stderr, StreamSource::Stderr, inner_w, tx_c, id_c).await;
                });
                abort_handles.push(handle.abort_handle());
                err_join = Some(handle);
            }

            let inner_exit = Arc::downgrade(&self.inner);
            let tx_exit = self.transitions_tx.clone();
            let id_exit = id.clone();
            let monitor = tokio::spawn(async move {
                if let Some(h) = out_join {
                    let _ = h.await;
                }
                if let Some(h) = err_join {
                    let _ = h.await;
                }
                if inner_exit.strong_count() == 0 {
                    if let Ok(mut child_guard) = child_mu.try_lock()
                        && let Some(mut child) = child_guard.take()
                    {
                        let _ = child.start_kill();
                    }
                    return;
                }
                let exit_code = {
                    let mut child_guard = child_mu.lock().await;
                    if let Some(mut child) = child_guard.take() {
                        child.wait().await.ok().and_then(|s| s.code())
                    } else {
                        return;
                    }
                };
                let Some(inner_strong) = inner_exit.upgrade() else {
                    return;
                };
                let (listener_opt, transition_opt) = {
                    let Ok(mut guard) = inner_strong.lock() else {
                        return;
                    };
                    let reg = Arc::clone(&guard.registry);
                    let listener_opt = guard.listener.clone();
                    let tr = if let Some(rec) = guard.agents.get_mut(&id_exit) {
                        if rec.stopped {
                            None
                        } else {
                            let was_running = rec.running;
                            rec.running = false;
                            rec.exit_code = exit_code;
                            rec.updated_ms = now_ms();
                            let mut input = rec.build_detection_input();
                            input.process_exited = true;
                            input.exit_code = exit_code;
                            let dec = rec.arbiter.evaluate_with_registry(&input, &reg);
                            rec.notify_watch();
                            if dec.changed || was_running {
                                Some(rec.make_transition(dec.previous_state, "process_exited"))
                            } else {
                                None
                            }
                        }
                    } else {
                        None
                    };
                    (listener_opt, tr)
                };
                if let Some(ev) = transition_opt {
                    if let Some(cb) = listener_opt {
                        cb(ev.clone());
                    }
                    let _ = tx_exit.send(ev);
                }
            });
            abort_handles.push(monitor.abort_handle());

            if let Ok(mut guard) = self.inner.lock()
                && let Some(rec) = guard.agents.get_mut(&id)
            {
                if rec.stopped {
                    for h in abort_handles {
                        h.abort();
                    }
                } else {
                    rec.reader_tasks = abort_handles;
                }
            } else {
                for h in abort_handles {
                    h.abort();
                }
            }
        }

        Ok(info)
    }

    /// Lists all tracked managed agents ordered by creation sequence.
    pub async fn list_agents(&self) -> Vec<ManagedAgentInfo> {
        let Ok(guard) = self.inner.lock() else {
            return Vec::new();
        };
        let mut records: Vec<&ManagedAgentRecord> = guard.agents.values().collect();
        records.sort_by_key(|r| r.order_seq);
        records
            .into_iter()
            .map(ManagedAgentRecord::snapshot_info)
            .collect()
    }

    /// Fetches a single managed agent by opaque ID (`ag_N`) or unique name.
    pub async fn get_agent(&self, target: &str) -> Result<ManagedAgentInfo> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
        let id = Self::resolve_id_locked(&guard, target)?;
        let rec = guard
            .agents
            .get(&id)
            .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
        Ok(rec.snapshot_info())
    }

    /// Layer 2 hook endpoint: reports agent lifecycle state with monotonic `seq` gating.
    pub async fn report_agent_state(
        &self,
        target: &str,
        seq: u64,
        state: AgentLifecycleState,
        session_ref: Option<String>,
    ) -> Result<ManagedAgentInfo> {
        let (info, listener, transition) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let id = Self::resolve_id_locked(&guard, target)?;
            let listener = guard.listener.clone();
            let rec = guard
                .agents
                .get_mut(&id)
                .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
            if rec.stopped {
                return Err(ArahError::Orchestration(format!(
                    "agent_stopped: agent '{}' ({}) is stopped",
                    rec.name, rec.id
                )));
            }
            let prev = rec.arbiter.state();
            let prev_seq = rec.arbiter.state_change_seq();
            let accepted = rec.arbiter.report_hook_state(seq, state, session_ref);
            let tr = if accepted {
                rec.updated_ms = now_ms();
                rec.notify_watch();
                if rec.arbiter.state_change_seq() != prev_seq {
                    Some(rec.make_transition(prev, "hook_report_state"))
                } else {
                    None
                }
            } else {
                None
            };
            (rec.snapshot_info(), listener, tr)
        };
        if let Some(ev) = transition {
            self.emit_transition(listener, ev);
        }
        Ok(info)
    }

    /// Transitions client-visible unseen `Done` -> seen `Idle`.
    pub async fn mark_seen(&self, target: &str) -> Result<ManagedAgentInfo> {
        let (info, listener, transition) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let id = Self::resolve_id_locked(&guard, target)?;
            let listener = guard.listener.clone();
            let rec = guard
                .agents
                .get_mut(&id)
                .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
            let prev = rec.arbiter.state();
            let changed = rec.arbiter.mark_seen();
            let tr = if changed {
                rec.updated_ms = now_ms();
                rec.notify_watch();
                Some(rec.make_transition(prev, "mark_seen"))
            } else {
                None
            };
            (rec.snapshot_info(), listener, tr)
        };
        if let Some(ev) = transition {
            self.emit_transition(listener, ev);
        }
        Ok(info)
    }

    /// Reads up to the last `lines` (default 200) screen/output lines WITHOUT marking seen.
    pub async fn read_output(&self, target: &str, lines: Option<usize>) -> Result<Vec<String>> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
        let id = Self::resolve_id_locked(&guard, target)?;
        let rec = guard
            .agents
            .get(&id)
            .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
        Ok(rec.recent_lines(lines.unwrap_or(200)))
    }

    /// Runs a side-effect-free rule evaluation trace (`explain --json`) on `target`.
    pub async fn explain_agent(&self, target: &str) -> Result<HarnessExplainReport> {
        let (arbiter, input, reg) = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let id = Self::resolve_id_locked(&guard, target)?;
            let rec = guard
                .agents
                .get(&id)
                .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
            (
                rec.arbiter.clone(),
                rec.build_detection_input(),
                Arc::clone(&guard.registry),
            )
        };
        Ok(arbiter.explain_with_registry(&input, &reg))
    }

    /// Feeds a chunk of screen/terminal output directly into `target` and runs the arbiter.
    pub async fn push_output_chunk(&self, target: &str, chunk: &str) -> Result<ManagedAgentInfo> {
        let (info, listener, transition) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let id = Self::resolve_id_locked(&guard, target)?;
            let reg = Arc::clone(&guard.registry);
            let listener = guard.listener.clone();
            let rec = guard
                .agents
                .get_mut(&id)
                .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
            if rec.stopped {
                return Err(ArahError::Orchestration(format!(
                    "agent_stopped: agent '{}' ({}) is stopped",
                    rec.name, rec.id
                )));
            }
            rec.ingest_chunk_for(StreamSource::Stdout, chunk);
            let tr = rec.evaluate_and_transition(&reg, "screen_output");
            (rec.snapshot_info(), listener, tr)
        };
        if let Some(ev) = transition {
            self.emit_transition(listener, ev);
        }
        Ok(info)
    }

    /// Sends a prompt line to `target`, enforcing a pre-flight `agent_blocked` guard BEFORE
    /// writing any bytes, and optionally runs 2-phase wait (Phase 1 stall guard + Phase 2 settle).
    pub async fn prompt_agent(
        &self,
        target: &str,
        text: &str,
        wait: bool,
        timeout_ms: Option<u64>,
    ) -> Result<PromptAgentResult> {
        self.prompt_agent_with_stall_timeout(target, text, wait, timeout_ms, None)
            .await
    }

    /// Variant of [`Self::prompt_agent`] allowing an explicit Phase-1 `stall_timeout_ms`.
    pub async fn prompt_agent_with_stall_timeout(
        &self,
        target: &str,
        text: &str,
        wait: bool,
        timeout_ms: Option<u64>,
        stall_timeout_ms: Option<u64>,
    ) -> Result<PromptAgentResult> {
        // Acquire per-agent prompt lock first so concurrent prompts never interleave.
        let (agent_id, prompt_lock) = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let id = Self::resolve_id_locked(&guard, target)?;
            let rec = guard
                .agents
                .get(&id)
                .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
            (rec.id.clone(), Arc::clone(&rec.prompt_lock))
        };
        let _prompt_guard = prompt_lock.lock().await;

        let (
            agent_name,
            pre_seq,
            pre_output_seq,
            mut watch_rx,
            stdin_opt,
            cleared_listener,
            cleared_tr,
        ) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let listener = guard.listener.clone();
            let rec = guard.agents.get_mut(&agent_id).ok_or_else(|| {
                ArahError::Orchestration(format!("agent_not_found: '{agent_id}'"))
            })?;

            // Pre-flight guard: reject immediately BEFORE writing a single byte to stdin!
            if rec.arbiter.state() == AgentLifecycleState::Blocked {
                return Err(ArahError::Orchestration(format!(
                    "agent_blocked: agent '{}' ({}) is blocked awaiting attention/approval",
                    rec.name, rec.id
                )));
            }
            if rec.stopped || !rec.running {
                return Err(ArahError::Orchestration(format!(
                    "agent_stopped: agent '{}' ({}) is not running",
                    rec.name, rec.id
                )));
            }

            // Clear stale unseen `Done` before sending a fresh prompt so Phase 2 never settles on it.
            let cleared_tr =
                if rec.arbiter.state() == AgentLifecycleState::Done && rec.arbiter.mark_seen() {
                    rec.updated_ms = now_ms();
                    rec.notify_watch();
                    Some(rec.make_transition(AgentLifecycleState::Done, "prompt_clear_done"))
                } else {
                    None
                };

            (
                rec.name.clone(),
                rec.arbiter.state_change_seq(),
                rec.output_seq,
                rec.watch_tx.subscribe(),
                rec.stdin.clone(),
                listener,
                cleared_tr,
            )
        };

        if let Some(ev) = cleared_tr {
            self.emit_transition(cleared_listener, ev);
        }

        // Write prompt line to child stdin (newline-delimited) without holding supervisor mutex.
        if let Some(stdin_mu) = stdin_opt {
            let mut stdin = stdin_mu.lock().await;
            let mut payload = String::with_capacity(text.len() + 1);
            payload.push_str(text);
            if !payload.ends_with('\n') {
                payload.push('\n');
            }
            stdin.write_all(payload.as_bytes()).await.map_err(|e| {
                ArahError::Runtime(format!(
                    "failed writing prompt to agent '{agent_name}' ({agent_id}): {e}"
                ))
            })?;
            stdin.flush().await.map_err(|e| {
                ArahError::Runtime(format!(
                    "failed flushing prompt to agent '{agent_name}' ({agent_id}): {e}"
                ))
            })?;
        }

        if !wait {
            let guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let rec = guard.agents.get(&agent_id).ok_or_else(|| {
                ArahError::Orchestration(format!("agent_not_found: '{agent_id}'"))
            })?;
            let info = rec.snapshot_info();
            return Ok(PromptAgentResult {
                post_seq: info.state_change_seq,
                output_tail: rec.recent_lines(40),
                agent: info,
                waited: false,
                settled: false,
                pre_seq,
            });
        }

        // 2-Phase Wait:
        // Phase 1: await state change or output activity within `stall_timeout`.
        let total_ms = timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS).max(50);
        let stall_ms = stall_timeout_ms
            .unwrap_or(DEFAULT_STALL_TIMEOUT_MS)
            .clamp(50, total_ms);
        let deadline = Instant::now() + Duration::from_millis(total_ms);

        let phase1 = tokio::time::timeout(Duration::from_millis(stall_ms), async {
            loop {
                let snap = *watch_rx.borrow();
                if snap.state_change_seq > pre_seq
                    || snap.output_seq > pre_output_seq
                    || snap.stopped
                    || !snap.running
                {
                    return Ok(snap);
                }
                if watch_rx.changed().await.is_err() {
                    return Err(ArahError::Orchestration(format!(
                        "agent_stopped: watch channel closed for '{agent_name}' ({agent_id})"
                    )));
                }
            }
        })
        .await;

        match phase1 {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(ArahError::Orchestration(format!(
                    "agent_prompt_stalled: agent '{agent_name}' ({agent_id}) showed no state or output activity within {stall_ms}ms"
                )));
            }
        }

        // Phase 2: await settled `Idle | Done | Blocked` (or process stop/exit) up to `deadline`.
        // Guard against premature settle when Phase 1 woke only on `output_seq > pre_output_seq`
        // with unchanged settled state: only enter the quiet-settle window when settled and
        // `state_change_seq == pre_seq`; otherwise await watch updates unconditionally so an
        // active `Working` agent or continuous output past `deadline` never settles prematurely.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let phase2 = tokio::time::timeout(remaining, async {
            loop {
                let snap = *watch_rx.borrow_and_update();
                if snap.stopped || !snap.running {
                    return;
                }
                if !snap.state.is_settled() {
                    if watch_rx.changed().await.is_err() {
                        return;
                    }
                    continue;
                }
                if snap.state_change_seq > pre_seq {
                    return;
                }

                // Settled state with unchanged `state_change_seq == pre_seq`: wait through a full
                // `QUIET_SETTLE_MS` window after output stops so early echo lines before `Working`
                // never prematurely satisfy Phase 2, and continuous output past `deadline` triggers
                // the outer `agent_wait_timeout`.
                match tokio::time::timeout(
                    Duration::from_millis(QUIET_SETTLE_MS),
                    watch_rx.changed(),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) | Err(_) => return,
                }
            }
        })
        .await;

        if phase2.is_err() {
            return Err(ArahError::Orchestration(format!(
                "agent_wait_timeout: agent '{agent_name}' ({agent_id}) did not settle within {total_ms}ms"
            )));
        }

        let guard = self
            .inner
            .lock()
            .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
        let rec = guard
            .agents
            .get(&agent_id)
            .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{agent_id}'")))?;
        let info = rec.snapshot_info();
        let settled = info.state.is_settled() || info.stopped || !info.running;
        Ok(PromptAgentResult {
            post_seq: info.state_change_seq,
            output_tail: rec.recent_lines(40),
            agent: info,
            waited: true,
            settled,
            pre_seq,
        })
    }

    /// Server-side non-polling wait via `tokio::sync::watch` until `target` enters one of
    /// `until_states` (defaulting to `[Idle, Done, Blocked]` when empty) or stops.
    pub async fn wait_agent(
        &self,
        target: &str,
        until_states: &[AgentLifecycleState],
        timeout_ms: Option<u64>,
    ) -> Result<ManagedAgentInfo> {
        let targets: Vec<AgentLifecycleState> = if until_states.is_empty() {
            vec![
                AgentLifecycleState::Idle,
                AgentLifecycleState::Done,
                AgentLifecycleState::Blocked,
            ]
        } else {
            until_states.to_vec()
        };

        let (agent_id, agent_name, mut watch_rx) = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let id = Self::resolve_id_locked(&guard, target)?;
            let rec = guard
                .agents
                .get(&id)
                .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
            (rec.id.clone(), rec.name.clone(), rec.watch_tx.subscribe())
        };

        let wait_ms = timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS).max(10);
        let res = tokio::time::timeout(Duration::from_millis(wait_ms), async {
            loop {
                let snap = *watch_rx.borrow();
                if targets.contains(&snap.state) || snap.stopped || !snap.running {
                    return;
                }
                if watch_rx.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;

        if res.is_err() {
            return Err(ArahError::Orchestration(format!(
                "agent_wait_timeout: agent '{agent_name}' ({agent_id}) did not reach {targets:?} within {wait_ms}ms"
            )));
        }

        self.get_agent(&agent_id).await
    }

    /// Cleanly terminates `target`'s child process (if any), stops background readers, and marks stopped.
    pub async fn stop_agent(&self, target: &str) -> Result<ManagedAgentInfo> {
        let (agent_id, child_handle, stdin_opt, reader_tasks, listener, transition) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let id = Self::resolve_id_locked(&guard, target)?;
            let listener = guard.listener.clone();
            let (name_to_release, child_handle, stdin_opt, reader_tasks, transition) = {
                let rec = guard
                    .agents
                    .get_mut(&id)
                    .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
                let was_active = !rec.stopped;
                let prev = rec.arbiter.state();
                rec.stopped = true;
                rec.running = false;
                if rec.stopped_seq.is_none() {
                    rec.stopped_seq = Some(self.next_stopped_seq.fetch_add(1, Ordering::Relaxed));
                }
                rec.updated_ms = now_ms();
                if matches!(
                    prev,
                    AgentLifecycleState::Working | AgentLifecycleState::Blocked
                ) {
                    rec.arbiter
                        .force_state(AgentLifecycleState::Idle, DetectionSource::ProcessProbe);
                }
                rec.compact_for_stopped();
                rec.notify_watch();
                let tr = if was_active {
                    Some(rec.make_transition(prev, "stopped"))
                } else {
                    None
                };
                (
                    rec.name.clone(),
                    rec.child_handle.take(),
                    rec.stdin.take(),
                    std::mem::take(&mut rec.reader_tasks),
                    tr,
                )
            };
            if guard.active_names.get(&name_to_release).map(String::as_str) == Some(id.as_str()) {
                guard.active_names.remove(&name_to_release);
            }
            (
                id,
                child_handle,
                stdin_opt,
                reader_tasks,
                listener,
                transition,
            )
        };

        drop(stdin_opt);
        for h in reader_tasks {
            h.abort();
        }
        let mut killed_exit_code: Option<i32> = None;
        let mut waited_child = false;
        if let Some(child_mu) = child_handle {
            let mut child_guard = child_mu.lock().await;
            if let Some(mut child) = child_guard.take() {
                let _ = child.start_kill();
                killed_exit_code = tokio::time::timeout(Duration::from_millis(500), child.wait())
                    .await
                    .ok()
                    .and_then(std::result::Result::ok)
                    .and_then(|s| s.code());
                waited_child = true;
            }
        }

        let info = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            if waited_child && let Some(rec) = guard.agents.get_mut(&agent_id) {
                rec.exit_code = killed_exit_code;
            }
            let info = guard
                .agents
                .get(&agent_id)
                .map(ManagedAgentRecord::snapshot_info)
                .ok_or_else(|| {
                    ArahError::Orchestration(format!("agent_not_found: '{agent_id}'"))
                })?;
            guard.prune_stopped_agents(Some(&agent_id));
            info
        };

        if let Some(ev) = transition {
            self.emit_transition(listener, ev);
        }
        Ok(info)
    }

    /// Cleanly terminates all active managed agents (invoked on daemon shutdown).
    pub async fn stop_all(&self) {
        let active_ids: Vec<String> = {
            let Ok(guard) = self.inner.lock() else {
                return;
            };
            guard
                .agents
                .values()
                .filter(|r| !r.stopped)
                .map(|r| r.id.clone())
                .collect()
        };
        for id in active_ids {
            let _ = self.stop_agent(&id).await;
        }
    }
}

fn decode_utf8_with_carryover(carry: &mut Vec<u8>, incoming: &[u8]) -> String {
    let mut combined = std::mem::take(carry);
    combined.extend_from_slice(incoming);
    let mut out = String::with_capacity(combined.len());
    let mut pos = 0usize;

    while pos < combined.len() {
        match std::str::from_utf8(&combined[pos..]) {
            Ok(valid) => {
                out.push_str(valid);
                pos = combined.len();
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0
                    && let Ok(valid) = std::str::from_utf8(&combined[pos..pos + valid_len])
                {
                    out.push_str(valid);
                }
                pos += valid_len;
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        pos += bad_len;
                    }
                    None => {
                        // Incomplete multi-byte UTF-8 tail (1..=3 bytes) carried to next chunk.
                        let rem = &combined[pos..];
                        if rem.len() <= 3 {
                            carry.extend_from_slice(rem);
                        } else {
                            out.push_str(&String::from_utf8_lossy(rem));
                        }
                        break;
                    }
                }
            }
        }
    }
    out
}

fn find_incomplete_escape_tail(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        let seq_start = i;
        if i + 1 >= bytes.len() {
            return Some(seq_start);
        }
        match bytes[i + 1] {
            b'[' => {
                i += 2;
                while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                    i += 1;
                }
                if i >= bytes.len() {
                    return (bytes.len() - seq_start <= MAX_ESC_CARRY_BYTES).then_some(seq_start);
                }
                if (0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
            }
            b']' => {
                i += 2;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        closed = true;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return (bytes.len() - seq_start <= MAX_ESC_CARRY_BYTES).then_some(seq_start);
                }
            }
            b'P' | b'_' | b'^' | b'X' => {
                i += 2;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return (bytes.len() - seq_start <= MAX_ESC_CARRY_BYTES).then_some(seq_start);
                }
            }
            b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/' => {
                if i + 2 >= bytes.len() {
                    return Some(seq_start);
                }
                if bytes[i + 2] < 0x80 {
                    i += 3;
                } else {
                    i += 2;
                }
            }
            b if b < 0x80 => {
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }
    None
}

fn split_trailing_incomplete_escape(esc_carry: &mut String, text: &str) -> String {
    let mut combined = std::mem::take(esc_carry);
    combined.push_str(text);
    if let Some(split_at) = find_incomplete_escape_tail(&combined) {
        esc_carry.push_str(&combined[split_at..]);
        combined.truncate(split_at);
    }
    combined
}

async fn pump_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: StreamSource,
    inner: Weak<StdMutex<SupervisorInner>>,
    transitions_tx: broadcast::Sender<AgentStateTransition>,
    agent_id: String,
) {
    let mut buf = [0u8; 4096];
    let mut utf8_carry: Vec<u8> = Vec::with_capacity(4);
    let mut esc_carry = String::new();

    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let decoded = decode_utf8_with_carryover(&mut utf8_carry, &buf[..n]);
        let chunk = split_trailing_incomplete_escape(&mut esc_carry, &decoded);
        if chunk.is_empty() {
            continue;
        }
        let Some(inner_strong) = inner.upgrade() else {
            return;
        };
        let (listener, transition) = {
            let Ok(mut guard) = inner_strong.lock() else {
                break;
            };
            let reg = Arc::clone(&guard.registry);
            let listener = guard.listener.clone();
            let tr = if let Some(rec) = guard.agents.get_mut(&agent_id) {
                if rec.stopped {
                    break;
                }
                rec.ingest_chunk_for(stream, &chunk);
                rec.evaluate_and_transition(&reg, "screen_output")
            } else {
                break;
            };
            (listener, tr)
        };
        if let Some(ev) = transition {
            if let Some(cb) = listener {
                cb(ev.clone());
            }
            let _ = transitions_tx.send(ev);
        }
    }

    // Flush any remaining UTF-8 / escape carryover and partial line on EOF.
    let Some(inner_strong) = inner.upgrade() else {
        return;
    };
    let mut trailing = std::mem::take(&mut esc_carry);
    if !utf8_carry.is_empty() {
        trailing.push_str(&String::from_utf8_lossy(&utf8_carry));
    }
    let (listener, transition) = {
        let Ok(mut guard) = inner_strong.lock() else {
            return;
        };
        let reg = Arc::clone(&guard.registry);
        let listener = guard.listener.clone();
        let tr = if let Some(rec) = guard.agents.get_mut(&agent_id) {
            if rec.stopped {
                None
            } else {
                let mut touched = false;
                if !trailing.is_empty() {
                    rec.ingest_chunk_for(stream, &trailing);
                    touched = true;
                }
                if rec.flush_partial(stream) {
                    touched = true;
                }
                if touched {
                    rec.evaluate_and_transition(&reg, "screen_eof")
                } else {
                    None
                }
            }
        } else {
            None
        };
        (listener, tr)
    };
    if let Some(ev) = transition {
        if let Some(cb) = listener {
            cb(ev.clone());
        }
        let _ = transitions_tx.send(ev);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn fleet_registry_includes_all_default_harnesses_and_validates_names() {
        let reg = FleetRegistry::with_defaults();
        for expected in [
            "arah-agent",
            "claude",
            "codex",
            "antigravity",
            "kimi",
            "pi",
            "omp",
            "opencode",
            "gemini",
            "cursor",
        ] {
            assert!(
                reg.get(expected).is_some(),
                "missing fleet spec '{expected}'"
            );
        }
        assert!(validate_agent_name("worker_1").is_ok());
        assert!(validate_agent_name("codex-alpha").is_ok());
        assert!(validate_agent_name("").is_err());
        assert!(validate_agent_name("1worker").is_err());
        assert!(validate_agent_name("BadCase").is_err());
        assert!(validate_agent_name("a".repeat(33).as_str()).is_err());
        // Reserved opaque ID namespace rejected
        assert!(validate_agent_name("ag_1").is_err());
        assert!(validate_agent_name("ag_42").is_err());
        assert!(validate_agent_name("ag_worker").is_ok());
    }

    #[tokio::test]
    async fn supervisor_opaque_ids_hook_lifecycle_blocked_guard_and_wait_work() {
        let tmp = TempDir::new().unwrap();
        let sup = ManagedAgentSupervisor::new();
        sup.set_socket_path(Some(tmp.path().join("arah.sock")));

        let a1 = sup
            .start_agent(
                "research_1",
                "claude",
                tmp.path(),
                None,
                Some("dag_node_42".into()),
            )
            .await
            .unwrap();
        assert_eq!(a1.id, "ag_1");
        assert_eq!(a1.dag_node_id.as_deref(), Some("dag_node_42"));
        assert_eq!(
            a1.injected_env.get("ARAH_ENV").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            a1.injected_env.get("ARAH_AGENT_ID").map(String::as_str),
            Some("ag_1")
        );
        assert_eq!(
            a1.injected_env.get("ARAH_DAG_NODE_ID").map(String::as_str),
            Some("dag_node_42")
        );

        // Duplicate active name rejected
        assert!(
            sup.start_agent("research_1", "claude", tmp.path(), None, None)
                .await
                .is_err()
        );

        // Hook transitions Idle -> Working -> Blocked
        let w = sup
            .report_agent_state(
                "research_1",
                1,
                AgentLifecycleState::Working,
                Some("s1".into()),
            )
            .await
            .unwrap();
        assert_eq!(w.state, AgentLifecycleState::Working);
        assert!(w.hook_authoritative);

        let b = sup
            .report_agent_state("ag_1", 2, AgentLifecycleState::Blocked, None)
            .await
            .unwrap();
        assert_eq!(b.state, AgentLifecycleState::Blocked);

        // Pre-flight guard rejects prompt_agent IMMEDIATELY with `agent_blocked`
        let err = sup
            .prompt_agent("research_1", "hello", false, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("agent_blocked"));

        // Non-polling wait_agent resolves when hook moves Blocked -> Working -> Done
        sup.report_agent_state("ag_1", 3, AgentLifecycleState::Working, None)
            .await
            .unwrap();
        let sup_clone_inner = Arc::clone(&sup.inner);
        let tx_clone = sup.transitions_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let mut g = sup_clone_inner.lock().unwrap();
            let rec = g.agents.get_mut("ag_1").unwrap();
            let prev = rec.arbiter.state();
            rec.arbiter
                .report_hook_state(4, AgentLifecycleState::Done, None);
            rec.notify_watch();
            let _ = tx_clone.send(rec.make_transition(prev, "hook_report_state"));
        });
        let settled = sup
            .wait_agent("research_1", &[AgentLifecycleState::Done], Some(2_000))
            .await
            .unwrap();
        assert_eq!(settled.state, AgentLifecycleState::Done);
        assert!(settled.unseen_done);

        // read_output does NOT clear unseen_done
        let _ = sup.read_output("research_1", Some(10)).await.unwrap();
        assert!(sup.get_agent("ag_1").await.unwrap().unseen_done);

        // mark_seen transitions Done -> Idle
        let seen = sup.mark_seen("research_1").await.unwrap();
        assert_eq!(seen.state, AgentLifecycleState::Idle);
        assert!(!seen.unseen_done);

        // Opaque IDs are NEVER reused after stop
        let stopped = sup.stop_agent("research_1").await.unwrap();
        assert!(stopped.stopped);
        let a2 = sup
            .start_agent("research_1", "codex", tmp.path(), None, None)
            .await
            .unwrap();
        assert_eq!(a2.id, "ag_2");
        sup.stop_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supervisor_spawns_live_child_and_runs_two_phase_prompt_wait_and_stall_detection() {
        let tmp = TempDir::new().unwrap();
        let sup = ManagedAgentSupervisor::new();

        // Live child prints Working spinner then explicit visible_idle prompt on each input line
        let script = r#"while IFS= read -r line; do echo "Working (1s) esc to interrupt"; sleep 0.15; echo "DONE:$line"; echo "› "; done"#;
        let ag = sup
            .start_agent(
                "live_codex",
                "codex",
                tmp.path(),
                Some(vec!["sh".into(), "-c".into(), script.into()]),
                None,
            )
            .await
            .unwrap();
        assert!(ag.pid.is_some());

        let res = sup
            .prompt_agent("live_codex", "fix_bug", true, Some(5_000))
            .await
            .unwrap();
        assert!(res.waited);
        assert!(res.settled);
        assert_eq!(res.agent.state, AgentLifecycleState::Done);
        assert!(res.output_tail.iter().any(|l| l.contains("DONE:fix_bug")));

        let exp = sup.explain_agent("live_codex").await.unwrap();
        assert_eq!(exp.harness_id, "codex");
        assert!(!exp.rule_traces.is_empty());

        // Silent child triggers Phase-1 `agent_prompt_stalled`
        let silent = sup
            .start_agent(
                "silent_worker",
                "codex",
                tmp.path(),
                Some(vec!["sh".into(), "-c".into(), "cat > /dev/null".into()]),
                None,
            )
            .await
            .unwrap();
        assert_eq!(silent.id, "ag_2");
        let stall_err = sup
            .prompt_agent_with_stall_timeout("silent_worker", "hello", true, Some(2_000), Some(150))
            .await
            .unwrap_err();
        assert!(stall_err.to_string().contains("agent_prompt_stalled"));

        sup.stop_all().await;
    }

    #[test]
    fn iter2_utf8_and_osc_carryover_and_cr_reset_helpers_work() {
        // 3-byte spinner `⠋` (E2 A0 8B) split across reads
        let mut utf8_carry = Vec::new();
        let p1 = decode_utf8_with_carryover(&mut utf8_carry, &[b'a', 0xE2, 0xA0]);
        assert_eq!(p1, "a");
        assert_eq!(utf8_carry, vec![0xE2, 0xA0]);
        let p2 = decode_utf8_with_carryover(&mut utf8_carry, &[0x8B, b'b']);
        assert_eq!(p2, "⠋b");
        assert!(utf8_carry.is_empty());

        // Split ST-terminated OSC sequence across chunks
        let mut esc_carry = String::new();
        let e1 = split_trailing_incomplete_escape(&mut esc_carry, "hi\x1b]0;build\x1b");
        assert_eq!(e1, "hi");
        assert_eq!(esc_carry, "\x1b]0;build\x1b");
        let e2 = split_trailing_incomplete_escape(&mut esc_carry, "\\done");
        assert_eq!(e2, "\x1b]0;build\x1b\\done");
        assert!(esc_carry.is_empty());
        assert_eq!(extract_osc_from_chunk(&e2), (Some("build".into()), None));
    }

    #[tokio::test]
    async fn iter2_stopped_guards_compaction_retention_cap_and_weak_drop() {
        let tmp = TempDir::new().unwrap();
        let sup = ManagedAgentSupervisor::new();

        let a = sup
            .start_agent("compact_test", "codex", tmp.path(), None, None)
            .await
            .unwrap();
        // Push 150 lines with `\r` spinner reset and `\r\n` endings
        let mut bulk = String::new();
        for i in 0..150 {
            bulk.push_str(&format!("⠋ spinner\rline_{i}\r\n"));
        }
        sup.push_output_chunk(&a.id, &bulk).await.unwrap();
        let stopped = sup.stop_agent(&a.id).await.unwrap();
        assert!(stopped.stopped);

        // Stopped agent output compacted to last 100 lines with `\r` spinner cleared
        let tail = sup.read_output(&a.id, Some(200)).await.unwrap();
        assert_eq!(tail.len(), STOPPED_OUTPUT_TAIL_LINES);
        assert_eq!(tail[0], "line_50");
        assert_eq!(tail[99], "line_149");

        // Stopped agent rejects report_agent_state and push_output_chunk
        assert!(
            sup.report_agent_state(&a.id, 1, AgentLifecycleState::Working, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("agent_stopped")
        );
        assert!(
            sup.push_output_chunk(&a.id, "late chunk")
                .await
                .unwrap_err()
                .to_string()
                .contains("agent_stopped")
        );

        // Weak cycle regression check: dropping supervisor frees SupervisorInner immediately
        let weak_inner = Arc::downgrade(&sup.inner);
        drop(sup);
        assert_eq!(weak_inner.strong_count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn iter2_prompt_clears_stale_done_and_waits_past_initial_echo_before_working() {
        let tmp = TempDir::new().unwrap();
        let sup = ManagedAgentSupervisor::new();

        // Child echoes first (unchanged Idle), sleeps 60ms, then prints Working, sleeps 120ms, then Done prompt
        let script = r#"while IFS= read -r line; do echo "ACK:$line"; sleep 0.06; echo "Working (1s) esc to interrupt"; sleep 0.12; echo "FINAL:$line"; echo "› "; done"#;
        let ag = sup
            .start_agent(
                "echo_then_work",
                "codex",
                tmp.path(),
                Some(vec!["sh".into(), "-c".into(), script.into()]),
                None,
            )
            .await
            .unwrap();
        assert!(ag.pid.is_some());

        let r1 = sup
            .prompt_agent("echo_then_work", "first", true, Some(5_000))
            .await
            .unwrap();
        assert_eq!(r1.agent.state, AgentLifecycleState::Done);
        assert!(r1.agent.unseen_done);
        assert!(r1.output_tail.iter().any(|l| l.contains("FINAL:first")));

        // Second prompt while agent is still in stale Done clears unseen_done and waits for FINAL:second
        let r2 = sup
            .prompt_agent("echo_then_work", "second", true, Some(5_000))
            .await
            .unwrap();
        assert_eq!(r2.agent.state, AgentLifecycleState::Done);
        assert!(r2.output_tail.iter().any(|l| l.contains("FINAL:second")));

        sup.stop_all().await;
    }

    #[tokio::test]
    async fn iter3_stop_agent_evicts_oldest_stopped_and_never_evicts_self() {
        let tmp = TempDir::new().unwrap();
        let sup = ManagedAgentSupervisor::new();

        // Start ag_1 first and keep it running while > MAX_RETAINED_STOPPED_AGENTS others stop.
        let oldest = sup
            .start_agent("long_lived", "claude", tmp.path(), None, None)
            .await
            .unwrap();
        assert_eq!(oldest.id, "ag_1");

        let mut stopped_ids = Vec::new();
        for i in 0..(MAX_RETAINED_STOPPED_AGENTS + 5) {
            let a = sup
                .start_agent(format!("ephemeral_{i}"), "claude", tmp.path(), None, None)
                .await
                .unwrap();
            let s = sup.stop_agent(&a.id).await.unwrap();
            assert!(s.stopped);
            stopped_ids.push(a.id);
        }

        // Stopping `ag_1` must succeed (never evicting itself!) and evict oldest-stopped entries.
        let stopped_oldest = sup.stop_agent(&oldest.id).await.unwrap();
        assert_eq!(stopped_oldest.id, "ag_1");
        assert!(stopped_oldest.stopped);
        assert!(sup.get_agent(&oldest.id).await.is_ok());

        // Earliest stopped ephemeral agents must have been pruned, keeping stopped count capped.
        assert!(sup.get_agent(&stopped_ids[0]).await.is_err());
        let all = sup.list_agents().await;
        assert_eq!(
            all.iter().filter(|a| a.stopped).count(),
            MAX_RETAINED_STOPPED_AGENTS
        );
    }

    #[tokio::test]
    async fn iter3_prompt_phase2_waits_for_working_and_times_out_on_continuous_idle_output() {
        let tmp = TempDir::new().unwrap();
        let sup = Arc::new(ManagedAgentSupervisor::new());

        // Case (a): Already Working agent emits output without changing state_change_seq;
        // Phase 2 must NOT settle via the 250ms quiet shortcut and must wait until Done.
        let w = sup
            .start_agent("busy_agent", "claude", tmp.path(), None, None)
            .await
            .unwrap();
        sup.report_agent_state(&w.id, 1, AgentLifecycleState::Working, None)
            .await
            .unwrap();

        let sup_bg = Arc::clone(&sup);
        let wid = w.id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = sup_bg.push_output_chunk(&wid, "still working...\n").await;
            // Stay silent > QUIET_SETTLE_MS (250ms) while still Working before finishing!
            tokio::time::sleep(Duration::from_millis(360)).await;
            let _ = sup_bg
                .report_agent_state(&wid, 2, AgentLifecycleState::Done, None)
                .await;
        });

        let res = sup
            .prompt_agent_with_stall_timeout(&w.id, "status", true, Some(2_000), Some(500))
            .await
            .unwrap();
        assert_eq!(res.agent.state, AgentLifecycleState::Done);
        assert!(res.settled);

        // Case (b): Continuous output while Idle past total_ms MUST return agent_wait_timeout.
        let chatty = sup
            .start_agent("chatty_idle", "generic", tmp.path(), None, None)
            .await
            .unwrap();
        let sup_chatty = Arc::clone(&sup);
        let cid = chatty.id.clone();
        let emitter = tokio::spawn(async move {
            for i in 0..20 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                if sup_chatty
                    .push_output_chunk(&cid, &format!("tick {i}\n"))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let timeout_err = sup
            .prompt_agent_with_stall_timeout(&chatty.id, "go", true, Some(300), Some(200))
            .await
            .unwrap_err();
        assert!(
            timeout_err.to_string().contains("agent_wait_timeout"),
            "expected agent_wait_timeout, got: {timeout_err}"
        );
        emitter.abort();
        sup.stop_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn iter3_fast_child_exit_from_idle_emits_process_exited_with_exit_code() {
        let tmp = TempDir::new().unwrap();
        let sup = ManagedAgentSupervisor::new();
        let mut rx = sup.subscribe_transitions();

        let fast_ok = sup
            .start_agent(
                "fast_ok",
                "generic",
                tmp.path(),
                Some(vec!["sh".into(), "-c".into(), "exit 0".into()]),
                Some("node_ok".into()),
            )
            .await
            .unwrap();

        let mut saw_ok_exit = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(rem, rx.recv()).await {
                Ok(Ok(tr)) if tr.agent_id == fast_ok.id && tr.reason == "process_exited" => {
                    assert_eq!(tr.exit_code, Some(0));
                    saw_ok_exit = true;
                    break;
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(saw_ok_exit, "missing process_exited transition for fast_ok");

        let fast_fail = sup
            .start_agent(
                "fast_fail",
                "generic",
                tmp.path(),
                Some(vec!["sh".into(), "-c".into(), "exit 7".into()]),
                Some("node_fail".into()),
            )
            .await
            .unwrap();

        let mut saw_fail_exit = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(rem, rx.recv()).await {
                Ok(Ok(tr)) if tr.agent_id == fast_fail.id && tr.reason == "process_exited" => {
                    assert_eq!(tr.exit_code, Some(7));
                    saw_fail_exit = true;
                    break;
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(
            saw_fail_exit,
            "missing process_exited transition for fast_fail"
        );
        sup.stop_all().await;
    }
}
