//! Multi-harness fleet registry (`FleetRegistry`, `StructuredAgentDefinition` / `AgentLaunchSpec`)
//! and persistent multi-harness session supervisor (`ManagedAgentSupervisor`).

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, broadcast, watch};
use tokio::task::JoinHandle;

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
    exit_code: Option<i32>,
    output_lines: VecDeque<String>,
    partial_line: String,
    output_seq: u64,
    osc_title: Option<String>,
    osc_progress: Option<String>,
    arbiter: HarnessLifecycleArbiter,
    created_ms: u64,
    updated_ms: u64,
    watch_tx: watch::Sender<AgentWatchSnapshot>,
    stdin: Option<Arc<AsyncMutex<ChildStdin>>>,
    child_handle: Option<Arc<AsyncMutex<Option<Child>>>>,
    reader_tasks: Vec<JoinHandle<()>>,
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
        let _ = self.watch_tx.send(self.watch_snapshot());
    }

    fn recent_lines(&self, limit: usize) -> Vec<String> {
        let cap = limit.min(MAX_OUTPUT_LINES);
        if cap == 0 {
            return Vec::new();
        }
        let has_partial = !self.partial_line.is_empty();
        let total = self.output_lines.len() + usize::from(has_partial);
        let skip = total.saturating_sub(cap);

        let mut out = Vec::with_capacity(total.min(cap));
        if skip < self.output_lines.len() {
            for line in self.output_lines.iter().skip(skip) {
                out.push(line.clone());
            }
        }
        if has_partial && out.len() < cap {
            out.push(self.partial_line.clone());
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

    fn ingest_chunk(&mut self, raw_chunk: &str) {
        let (title, prog) = extract_osc_from_chunk(raw_chunk);
        if let Some(t) = title {
            self.osc_title = Some(t);
        }
        if let Some(p) = prog {
            self.osc_progress = Some(p);
        }
        let cleaned = strip_ansi_escapes(raw_chunk);
        for ch in cleaned.chars() {
            if ch == '\n' {
                let line = std::mem::take(&mut self.partial_line);
                if self.output_lines.len() >= MAX_OUTPUT_LINES {
                    self.output_lines.pop_front();
                }
                self.output_lines.push_back(line);
            } else if self.partial_line.len() < MAX_SINGLE_LINE_BYTES {
                self.partial_line.push(ch);
            }
        }
        self.output_seq = self.output_seq.saturating_add(1);
        self.updated_ms = now_ms();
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
            reason: reason.into(),
            timestamp_ms: now_ms(),
        }
    }
}

struct SupervisorInner {
    registry: HarnessManifestRegistry,
    socket_path: Option<PathBuf>,
    agents: BTreeMap<String, ManagedAgentRecord>,
    /// Active (non-stopped) agent name -> opaque ID (`ag_N`).
    active_names: BTreeMap<String, String>,
    listener: Option<TransitionListener>,
}

/// Thread-safe, async persistent multi-harness session supervisor.
pub struct ManagedAgentSupervisor {
    next_id: AtomicU64,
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
            inner: Arc::new(StdMutex::new(SupervisorInner {
                registry,
                socket_path: None,
                agents: BTreeMap::new(),
                active_names: BTreeMap::new(),
                listener: None,
            })),
            transitions_tx,
        }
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
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
        let report = match dir {
            Some(d) => {
                guard.registry.set_override_dir(Some(d.to_path_buf()));
                guard.registry.reload()
            }
            None => guard.registry.reload(),
        };
        let reg_snapshot = guard.registry.clone();
        for rec in guard.agents.values_mut() {
            rec.arbiter.refresh_manifest(&reg_snapshot);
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

        // Reserve active name + allocate monotonic ID + resolve manifest/socket under brief sync lock.
        let (order_seq, id, canonical_kind, socket_path, arbiter) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            if guard.active_names.contains_key(&name) {
                return Err(ArahError::Orchestration(format!(
                    "agent_name_exists: active agent named '{name}' already exists"
                )));
            }
            let order_seq = self.next_id.fetch_add(1, Ordering::Relaxed);
            let id = format!("ag_{order_seq}");
            let raw_kind = kind.into();
            let resolved_kind = if (raw_kind.trim().is_empty()
                || raw_kind.eq_ignore_ascii_case("auto"))
                && !cmd_vec.is_empty()
            {
                identify_harness_from_argv_with_registry(&cmd_vec, &guard.registry)
                    .unwrap_or_else(|| "arah-agent".to_string())
            } else if let Some(id_match) = guard.registry.resolve_id(&raw_kind) {
                id_match.to_string()
            } else if !raw_kind.trim().is_empty() {
                raw_kind.trim().to_ascii_lowercase()
            } else {
                "arah-agent".to_string()
            };

            let arbiter = HarnessLifecycleArbiter::new(&resolved_kind, &guard.registry);
            let sock = guard.socket_path.clone();
            // Reserve name atomically before child spawn; rolled back on spawn error.
            guard.active_names.insert(name.clone(), id.clone());
            (order_seq, id, resolved_kind, sock, arbiter)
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
            exit_code: None,
            output_lines: VecDeque::new(),
            partial_line: String::new(),
            output_seq: 0,
            osc_title: None,
            osc_progress: None,
            arbiter,
            created_ms: now,
            updated_ms: now,
            watch_tx,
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

        // Spawn background stdout/stderr readers & exit reaper for live child processes.
        if let Some(child_mu) = child_arc {
            let mut tasks = Vec::new();
            let mut out_join: Option<JoinHandle<()>> = None;
            let mut err_join: Option<JoinHandle<()>> = None;

            if let Some(stdout) = stdout_pipe {
                let inner_c = Arc::clone(&self.inner);
                let tx_c = self.transitions_tx.clone();
                let id_c = id.clone();
                out_join = Some(tokio::spawn(async move {
                    pump_stream(stdout, inner_c, tx_c, id_c).await;
                }));
            }
            if let Some(stderr) = stderr_pipe {
                let inner_c = Arc::clone(&self.inner);
                let tx_c = self.transitions_tx.clone();
                let id_c = id.clone();
                err_join = Some(tokio::spawn(async move {
                    pump_stream(stderr, inner_c, tx_c, id_c).await;
                }));
            }

            let inner_exit = Arc::clone(&self.inner);
            let tx_exit = self.transitions_tx.clone();
            let id_exit = id.clone();
            let monitor = tokio::spawn(async move {
                if let Some(h) = out_join {
                    let _ = h.await;
                }
                if let Some(h) = err_join {
                    let _ = h.await;
                }
                let exit_code = {
                    let mut child_guard = child_mu.lock().await;
                    if let Some(mut child) = child_guard.take() {
                        child.wait().await.ok().and_then(|s| s.code())
                    } else {
                        return;
                    }
                };
                let (listener_opt, transition_opt) = {
                    let Ok(mut guard) = inner_exit.lock() else {
                        return;
                    };
                    let reg = guard.registry.clone();
                    let listener_opt = guard.listener.clone();
                    let tr = if let Some(rec) = guard.agents.get_mut(&id_exit) {
                        rec.running = false;
                        rec.exit_code = exit_code;
                        rec.updated_ms = now_ms();
                        let mut input = rec.build_detection_input();
                        input.process_exited = true;
                        input.exit_code = exit_code;
                        let dec = rec.arbiter.evaluate_with_registry(&input, &reg);
                        rec.notify_watch();
                        if dec.changed {
                            Some(rec.make_transition(dec.previous_state, "process_exited"))
                        } else {
                            None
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
            tasks.push(monitor);

            if let Ok(mut guard) = self.inner.lock()
                && let Some(rec) = guard.agents.get_mut(&id)
            {
                rec.reader_tasks = tasks;
            }
        }

        self.emit_transition(listener, transition);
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
        let guard = self
            .inner
            .lock()
            .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
        let id = Self::resolve_id_locked(&guard, target)?;
        let rec = guard
            .agents
            .get(&id)
            .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
        let input = rec.build_detection_input();
        Ok(rec.arbiter.explain_with_registry(&input, &guard.registry))
    }

    /// Feeds a chunk of screen/terminal output directly into `target` and runs the arbiter.
    pub async fn push_output_chunk(&self, target: &str, chunk: &str) -> Result<ManagedAgentInfo> {
        let (info, listener, transition) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let id = Self::resolve_id_locked(&guard, target)?;
            let reg = guard.registry.clone();
            let listener = guard.listener.clone();
            let rec = guard
                .agents
                .get_mut(&id)
                .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;
            rec.ingest_chunk(chunk);
            let input = rec.build_detection_input();
            let dec = rec.arbiter.evaluate_with_registry(&input, &reg);
            rec.notify_watch();
            let tr = if dec.changed {
                Some(rec.make_transition(dec.previous_state, "screen_output"))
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
        let (agent_id, agent_name, pre_seq, pre_output_seq, mut watch_rx, stdin_opt) = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| ArahError::Runtime("managed agent supervisor lock poisoned".into()))?;
            let id = Self::resolve_id_locked(&guard, target)?;
            let rec = guard
                .agents
                .get(&id)
                .ok_or_else(|| ArahError::Orchestration(format!("agent_not_found: '{id}'")))?;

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
            (
                rec.id.clone(),
                rec.name.clone(),
                rec.arbiter.state_change_seq(),
                rec.output_seq,
                rec.watch_tx.subscribe(),
                rec.stdin.clone(),
            )
        };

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
        let remaining = deadline.saturating_duration_since(Instant::now());
        let phase2 = tokio::time::timeout(remaining, async {
            loop {
                let snap = *watch_rx.borrow();
                if snap.state.is_settled() || snap.stopped || !snap.running {
                    return;
                }
                if watch_rx.changed().await.is_err() {
                    return;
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
                rec.updated_ms = now_ms();
                if matches!(
                    prev,
                    AgentLifecycleState::Working | AgentLifecycleState::Blocked
                ) {
                    rec.arbiter
                        .force_state(AgentLifecycleState::Idle, DetectionSource::ProcessProbe);
                }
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
        if let Some(child_mu) = child_handle {
            let mut child_guard = child_mu.lock().await;
            if let Some(mut child) = child_guard.take() {
                let _ = child.start_kill();
                let code = tokio::time::timeout(Duration::from_millis(500), child.wait())
                    .await
                    .ok()
                    .and_then(std::result::Result::ok)
                    .and_then(|s| s.code());
                if let Ok(mut guard) = self.inner.lock()
                    && let Some(rec) = guard.agents.get_mut(&agent_id)
                {
                    rec.exit_code = code;
                }
            }
        }

        if let Some(ev) = transition {
            self.emit_transition(listener, ev);
        }
        self.get_agent(&agent_id).await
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

async fn pump_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    inner: Arc<StdMutex<SupervisorInner>>,
    transitions_tx: broadcast::Sender<AgentStateTransition>,
    agent_id: String,
) {
    let mut buf = [0u8; 4096];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
        let (listener, transition) = {
            let Ok(mut guard) = inner.lock() else {
                break;
            };
            let reg = guard.registry.clone();
            let listener = guard.listener.clone();
            let tr = if let Some(rec) = guard.agents.get_mut(&agent_id) {
                rec.ingest_chunk(&chunk);
                let input = rec.build_detection_input();
                let dec = rec.arbiter.evaluate_with_registry(&input, &reg);
                rec.notify_watch();
                if dec.changed {
                    Some(rec.make_transition(dec.previous_state, "screen_output"))
                } else {
                    None
                }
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
}
