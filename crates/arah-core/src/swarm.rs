//! Stigmergic Proof-Carrying Swarm Coordinator, Task-Local Worktree Scoping,
//! and Monotonic `swarm.protocol_guard`.
//!
//! Architecture invariants:
//! - Crash-safe append-only `board.jsonl` with monotonic `seq`, `sync_data`, and graceful
//!   recovery from truncated crash tail lines.
//! - Atomic `manifest.json` and `active.txt` persistence via temp file + `sync_data` + rename.
//! - Proof-carrying lifecycle: `Author` completions transition strictly to
//!   `TaskStatus::FinishedUnverified` with a host-computed `SwarmArtifactReceipt`
//!   (`diff_sha256`, `worker_sha`, `files_changed`, `tape_uid`). Merging refuses unverified
//!   artifacts and rejects `diff_sha256` drift since verification.
//! - Adversarial verification separation: self-verification (`verifier == worker`) is strictly
//!   blocked at both coordinator and `MonotonicGuard` layers.
//! - Anti-chatter and loop resistance: `Status` updates never wake targets, workers cannot
//!   broadcast `@all`, per-worker burst rate limiting (12 posts / 10s), bounded auto-wakes (8),
//!   bounded concurrency (`MAX_SWARM_WORKERS = 6`, default 4), and OS-sleep-aware 2-scan watchdog.
//! - Task-local runtime scoping (`scope_swarm_execution`) transparently confines `InternalVFS`
//!   and `HashlineEditor` to the active worker's git worktree while `swarm.protocol_guard`
//!   enforces role isolation, read-only verification, worktree containment, and SQLite file leases.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use arah_runtime::{
    BaseSnapshot, IsolationMode, LeaseMode, MergeOutcome, OrchestrationDAG, SwarmFileLease,
    SwarmRunRecord, SwarmWorktreeManager, TaskStatus, WorktreeDiffSummary, WorktreeHandle,
    canonicalize_within_root,
};
use arah_tape::TapeStore;
use arah_types::{ArahError, Result, ToolCallRequest};

use crate::pipeline::{GuardVerdict, MonotonicGuard};
use crate::providers::{LlmProvider, StreamEvent, StreamSink};
use crate::subagent::{SubagentSpawnOptions, SubagentState, SubagentSummary, SubagentSupervisor};

/// Maximum consecutive automatic board wakeups before pausing to prevent ping-pong loops.
pub const MAX_CONSECUTIVE_AUTO_WAKES: i64 = 8;

/// Hard upper cap on concurrent workers inside a single swarm.
pub const MAX_SWARM_WORKERS: usize = 6;

/// Empirical default cap on workers per swarm (diminishing returns beyond 4 parallel workers).
pub const DEFAULT_SWARM_MAX_WORKERS: usize = 4;

/// Maximum UTF-8 byte length of a single stigmergic board entry body.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

/// Default SQLite file-lease TTL (1 hour).
pub const DEFAULT_LEASE_TTL_MS: i64 = 60 * 60 * 1000;

/// Sliding window for per-worker board post burst limiting (10 seconds).
pub const RATE_LIMIT_WINDOW_MS: i64 = 10_000;

/// Maximum board posts per worker inside `RATE_LIMIT_WINDOW_MS`.
pub const RATE_LIMIT_MAX_POSTS: usize = 12;

/// Role assigned to a participant in a proof-carrying swarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmWorkerRole {
    Coordinator,
    Author,
    Verifier,
    Explorer,
    Reviewer,
}

impl SwarmWorkerRole {
    /// Returns `true` for strictly read-only inspection/verification roles.
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Verifier | Self::Explorer | Self::Reviewer)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::Author => "author",
            Self::Verifier => "verifier",
            Self::Explorer => "explorer",
            Self::Reviewer => "reviewer",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "coordinator" => Some(Self::Coordinator),
            "author" | "builder" | "coder" | "worker" => Some(Self::Author),
            "verifier" | "tester" | "validator" => Some(Self::Verifier),
            "explorer" | "researcher" | "reader" => Some(Self::Explorer),
            "reviewer" | "auditor" => Some(Self::Reviewer),
            _ => None,
        }
    }
}

impl fmt::Display for SwarmWorkerRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Classification of an append-only stigmergic swarm board entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmEntryKind {
    Goal,
    Assignment,
    Post,
    Status,
    Artifact,
    VerificationReceipt,
    Decision,
    Escalation,
}

impl SwarmEntryKind {
    /// Anti-chatter invariant: `Status` updates NEVER wake `@mentioned` targets.
    pub fn wakes_target(self) -> bool {
        matches!(
            self,
            Self::Assignment | Self::Post | Self::Decision | Self::Escalation
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Goal => "goal",
            Self::Assignment => "assignment",
            Self::Post => "post",
            Self::Status => "status",
            Self::Artifact => "artifact",
            Self::VerificationReceipt => "verification_receipt",
            Self::Decision => "decision",
            Self::Escalation => "escalation",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "goal" => Some(Self::Goal),
            "assignment" => Some(Self::Assignment),
            "post" | "message" => Some(Self::Post),
            "status" => Some(Self::Status),
            "artifact" => Some(Self::Artifact),
            "verification_receipt" | "verification" | "verify" => Some(Self::VerificationReceipt),
            "decision" => Some(Self::Decision),
            "escalation" => Some(Self::Escalation),
            _ => None,
        }
    }
}

impl fmt::Display for SwarmEntryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Task-local execution identity for a running swarm worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmActorContext {
    pub swarm_id: String,
    pub actor: String,
    pub role: SwarmWorkerRole,
    pub read_only: bool,
    pub worktree_root: PathBuf,
    pub isolation: IsolationMode,
}

tokio::task_local! {
    static CURRENT_WORKSPACE_OVERRIDE: Option<PathBuf>;
    static CURRENT_SWARM_ACTOR: Option<SwarmActorContext>;
}

/// Returns the active task-local workspace override when executing inside a scoped swarm worker.
pub fn current_workspace_override() -> Option<PathBuf> {
    CURRENT_WORKSPACE_OVERRIDE
        .try_with(Clone::clone)
        .ok()
        .flatten()
}

/// Returns the active task-local `SwarmActorContext` when executing inside a scoped swarm worker.
pub fn current_swarm_actor() -> Option<SwarmActorContext> {
    CURRENT_SWARM_ACTOR.try_with(Clone::clone).ok().flatten()
}

/// Executes `fut` inside a task-local workspace override and `SwarmActorContext`.
pub async fn scope_swarm_execution<F: Future>(
    workspace_override: Option<PathBuf>,
    actor: Option<SwarmActorContext>,
    fut: F,
) -> F::Output {
    CURRENT_WORKSPACE_OVERRIDE
        .scope(workspace_override, CURRENT_SWARM_ACTOR.scope(actor, fut))
        .await
}

/// Host-computed, unforgeable proof-carrying receipt for a completed worker artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmArtifactReceipt {
    pub worker_name: String,
    pub role: SwarmWorkerRole,
    pub task_id: String,
    pub isolation: IsolationMode,
    pub base_sha: Option<String>,
    pub worker_sha: Option<String>,
    pub files_changed: Vec<String>,
    pub insertions: usize,
    pub deletions: usize,
    pub diff_sha256: Option<String>,
    pub turns_executed: usize,
    pub tool_calls_executed: usize,
    pub guard_blocks: usize,
    pub verified_by: Option<String>,
    pub verified_passed: Option<bool>,
    pub verification_notes: Option<String>,
    pub tape_uid: Option<String>,
}

/// Single append-only entry stored in `<workspace>/.arah-agent/swarm/<swarm_id>/board.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmBoardEntry {
    pub seq: u64,
    pub id: String,
    pub swarm_id: String,
    pub timestamp_ms: i64,
    pub author: String,
    pub kind: SwarmEntryKind,
    #[serde(default)]
    pub mentions: Vec<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_receipt: Option<SwarmArtifactReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// Persistent metadata for a single worker registered in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmWorkerRecord {
    pub name: String,
    pub role: SwarmWorkerRole,
    pub task_id: String,
    pub subagent_id: Option<String>,
    pub status: TaskStatus,
    pub isolation: IsolationMode,
    pub worktree_root: PathBuf,
    pub branch_name: Option<String>,
    pub base_sha: Option<String>,
    pub leased_paths: Vec<String>,
    pub receipt: Option<SwarmArtifactReceipt>,
    pub verified: bool,
    #[serde(default)]
    pub merged: bool,
    pub last_activity_ms: i64,
    pub consecutive_stale_scans: u32,
    pub model_override: Option<String>,
}

impl SwarmWorkerRecord {
    /// Builds the [`WorktreeHandle`] corresponding to this worker record.
    pub fn worktree_handle(&self, swarm_id: &str) -> WorktreeHandle {
        WorktreeHandle {
            swarm_id: swarm_id.to_string(),
            worker_name: self.name.clone(),
            isolation: self.isolation,
            root_dir: self.worktree_root.clone(),
            branch_name: self.branch_name.clone(),
            base_sha: self.base_sha.clone(),
        }
    }
}

/// Durable manifest persisted atomically at `<workspace>/.arah-agent/swarm/<swarm_id>/manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmManifest {
    pub swarm_id: String,
    pub goal: String,
    pub status: String,
    pub use_worktrees: bool,
    pub max_workers: usize,
    pub max_cost_usd: f64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub base_snapshot: Option<BaseSnapshot>,
    pub workers: BTreeMap<String, SwarmWorkerRecord>,
}

/// Rich status snapshot returned by [`SwarmCoordinator::status`] and [`SwarmCoordinator::stop_swarm`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmStatusSnapshot {
    pub manifest: SwarmManifest,
    pub run: Option<SwarmRunRecord>,
    pub active_leases: Vec<SwarmFileLease>,
    pub recent_board: Vec<SwarmBoardEntry>,
    pub spent_cost_usd: f64,
    pub max_cost_usd: f64,
    pub pending_unverified_count: usize,
    pub active_worker_count: usize,
    pub anchor: String,
}

/// Result returned by [`SwarmCoordinator::wait_workers`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmWaitResult {
    pub swarm_id: String,
    pub timed_out: bool,
    pub workers: Vec<SwarmWorkerRecord>,
    pub summaries: Vec<SubagentSummary>,
}

/// Validates a swarm worker roster name against `^[a-z0-9][a-z0-9_-]{0,23}$`,
/// rejecting reserved names `"all"`, `"coordinator"`, and `"coordinator-*"`.
pub fn validate_swarm_worker_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 24 {
        return Err(ArahError::Security(format!(
            "invalid swarm worker name '{name}': must be 1..=24 characters matching ^[a-z0-9][a-z0-9_-]{{0,23}}$"
        )));
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(ArahError::Security(format!(
            "invalid swarm worker name '{name}': must start with [a-z0-9]"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err(ArahError::Security(format!(
            "invalid swarm worker name '{name}': only [a-z0-9_-] characters are allowed"
        )));
    }
    if name == "all" || name == "coordinator" || name.starts_with("coordinator-") {
        return Err(ArahError::Security(format!(
            "invalid swarm worker name '{name}': reserved roster identifier"
        )));
    }
    Ok(())
}

/// Extracts normalized lowercase `@mentions` from `body` and merges them with `explicit`.
pub fn extract_mentions(body: &str, explicit: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |raw: &str| {
        let norm = raw.trim().trim_start_matches('@').to_ascii_lowercase();
        if !norm.is_empty() && !out.iter().any(|existing: &String| existing == &norm) {
            out.push(norm);
        }
    };

    for m in explicit {
        push_unique(m);
    }

    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let valid_boundary = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'.');
            if valid_boundary && i + 1 < bytes.len() {
                let start = i + 1;
                if bytes[start].is_ascii_alphanumeric() {
                    let mut end = start + 1;
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric()
                            || bytes[end] == b'_'
                            || bytes[end] == b'-')
                        && end - start < 24
                    {
                        end += 1;
                    }
                    if let Ok(tok) = std::str::from_utf8(&bytes[start..end]) {
                        push_unique(tok);
                    }
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }

    out
}

type RateLimitMap = HashMap<(String, String), VecDeque<i64>>;
type ObserverDoneMap = BTreeMap<(String, String), watch::Receiver<bool>>;
type ObserverHandleMap = BTreeMap<(String, String), tokio::task::JoinHandle<()>>;
type WatchdogTaskMap = BTreeMap<String, tokio::task::AbortHandle>;

/// RAII registry of background watchdog task abort handles.
/// Dropping the last `Arc<WatchdogRegistry>` immediately aborts every spawned watchdog task.
struct WatchdogRegistry(Mutex<WatchdogTaskMap>);

impl WatchdogRegistry {
    fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }
}

impl Drop for WatchdogRegistry {
    fn drop(&mut self) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for (_, handle) in std::mem::take(&mut *map) {
            handle.abort();
        }
    }
}

/// Stigmergic proof-carrying swarm coordinator managing crash-safe boards, git worktrees,
/// SQLite leases, adversarial verification receipts, and stashless verified merges.
#[derive(Clone)]
pub struct SwarmCoordinator {
    workspace: PathBuf,
    dag: Arc<OrchestrationDAG>,
    subagents: Arc<SubagentSupervisor>,
    tape: Arc<RwLock<TapeStore>>,
    stream_sink: Arc<RwLock<Option<StreamSink>>>,
    worktrees: SwarmWorktreeManager,
    io_lock: Arc<Mutex<()>>,
    op_lock: Arc<tokio::sync::Mutex<()>>,
    rate_limits: Arc<Mutex<RateLimitMap>>,
    observer_done: Arc<Mutex<ObserverDoneMap>>,
    observer_handles: Arc<Mutex<ObserverHandleMap>>,
    watchdog_tasks: Arc<WatchdogRegistry>,
}

impl SwarmCoordinator {
    pub fn new(
        workspace: impl Into<PathBuf>,
        dag: Arc<OrchestrationDAG>,
        subagents: Arc<SubagentSupervisor>,
        tape: Arc<RwLock<TapeStore>>,
        stream_sink: Arc<RwLock<Option<StreamSink>>>,
    ) -> Self {
        let ws = workspace.into();
        let worktrees = SwarmWorktreeManager::new(&ws);
        Self {
            workspace: ws,
            dag,
            subagents,
            tape,
            stream_sink,
            worktrees,
            io_lock: Arc::new(Mutex::new(())),
            op_lock: Arc::new(tokio::sync::Mutex::new(())),
            rate_limits: Arc::new(Mutex::new(HashMap::new())),
            observer_done: Arc::new(Mutex::new(BTreeMap::new())),
            observer_handles: Arc::new(Mutex::new(BTreeMap::new())),
            watchdog_tasks: Arc::new(WatchdogRegistry::new()),
        }
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn dag(&self) -> &Arc<OrchestrationDAG> {
        &self.dag
    }

    pub fn subagents(&self) -> &Arc<SubagentSupervisor> {
        &self.subagents
    }

    pub fn worktrees(&self) -> &SwarmWorktreeManager {
        &self.worktrees
    }

    pub fn set_stream_sink(&self, sink: Option<StreamSink>) {
        if let Ok(mut g) = self.stream_sink.write() {
            *g = sink;
        }
    }

    /// Returns the persisted active swarm ID from `<workspace>/.arah-agent/swarm/active.txt`, if any.
    pub fn active_swarm_id(&self) -> Option<String> {
        let _guard = self.io_lock.lock().ok();
        read_active_swarm_id(&self.workspace)
    }

    /// Initializes a new proof-carrying swarm, capturing a zero-mutation `baseWip` git snapshot
    /// when `use_worktrees` is true (falling back to `SharedWorkspaceWithLeases` outside git repos).
    pub async fn init_swarm(
        &self,
        goal: &str,
        use_worktrees: bool,
        max_workers: Option<usize>,
        max_cost_usd: Option<f64>,
        request_id: Option<&str>,
    ) -> Result<SwarmManifest> {
        let _op_guard = self.op_lock.lock().await;
        let goal_trimmed = goal.trim();
        if goal_trimmed.is_empty() {
            return Err(ArahError::Orchestration(
                "swarm goal must not be empty".into(),
            ));
        }

        let clean_req_id = request_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        // Idempotency check BEFORE creating any swarm state or directories.
        if let Some(ref rid) = clean_req_id {
            let _io = self.lock_io()?;
            let init_receipts = load_receipts_map(&self.init_receipts_path())?;
            if let Some(val) = init_receipts.get(rid)
                && let Ok(existing) = serde_json::from_value::<SwarmManifest>(val.clone())
            {
                return Ok(existing);
            }
        }

        let effective_max_workers = max_workers
            .unwrap_or(DEFAULT_SWARM_MAX_WORKERS)
            .clamp(1, MAX_SWARM_WORKERS);
        let effective_max_cost = max_cost_usd.unwrap_or(0.0);
        if !effective_max_cost.is_finite() || effective_max_cost < 0.0 {
            return Err(ArahError::Orchestration(format!(
                "invalid max_cost_usd: {effective_max_cost}"
            )));
        }

        let base_snapshot = if use_worktrees {
            self.worktrees.capture_base_wip_snapshot().await?
        } else {
            None
        };

        let now = current_epoch_ms();
        let swarm_id = format!("swarm_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let manifest = SwarmManifest {
            swarm_id: swarm_id.clone(),
            goal: goal_trimmed.to_string(),
            status: "active".to_string(),
            use_worktrees,
            max_workers: effective_max_workers,
            max_cost_usd: effective_max_cost,
            created_at_ms: now,
            updated_at_ms: now,
            base_snapshot,
            workers: BTreeMap::new(),
        };

        if let Some(ref rid) = clean_req_id {
            let manifest_json = serde_json::to_string(&manifest)?;
            let (inserted, stored_json) = self.dag.record_command_receipt_if_absent(
                "__init__",
                rid,
                "init",
                &manifest_json,
                now,
            )?;
            if !inserted {
                let replayed: SwarmManifest = serde_json::from_str(&stored_json)?;
                let _io = self.lock_io()?;
                let mut map = load_receipts_map(&self.init_receipts_path())?;
                map.insert(rid.clone(), serde_json::to_value(&replayed)?);
                save_receipts_map(&self.init_receipts_path(), &map)?;
                return Ok(replayed);
            }
        }

        let _ = self.dag.create_run(Some(&swarm_id), goal_trimmed);
        self.dag
            .upsert_swarm_run(&swarm_id, goal_trimmed, "active", effective_max_cost)?;

        {
            let _io = self.lock_io()?;
            let dir = self.swarm_dir(&swarm_id);
            fs::create_dir_all(&dir)?;
            save_manifest_atomic(&self.manifest_path(&swarm_id), &manifest)?;
            append_board_entry_locked(
                &self.board_path(&swarm_id),
                &swarm_id,
                "coordinator",
                SwarmEntryKind::Goal,
                Vec::new(),
                goal_trimmed,
                None,
                clean_req_id.clone(),
                now,
            )?;
            write_active_swarm_id(&self.workspace, &swarm_id)?;
            if let Some(ref rid) = clean_req_id {
                let mut map = load_receipts_map(&self.init_receipts_path())?;
                map.insert(rid.clone(), serde_json::to_value(&manifest)?);
                save_receipts_map(&self.init_receipts_path(), &map)?;
            }
        }

        // Sweep dead-PID orphaned worktrees from any prior swarm directories safely.
        let prior_swarms: Vec<String> = fs::read_dir(self.swarm_root())
            .ok()
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
                    .filter_map(|e| e.file_name().to_str().map(ToString::to_string))
                    .filter(|name| name.starts_with("swarm_"))
                    .collect()
            })
            .unwrap_or_default();
        for prior_sid in prior_swarms {
            let _ = self.worktrees.sweep_stale_worktrees(&prior_sid).await;
        }
        let _ = self.worktrees.sweep_stale_worktrees(&swarm_id).await;

        self.start_watchdog_loop(&swarm_id);

        self.emit_update(
            &swarm_id,
            "init",
            "coordinator",
            format!("Swarm initialized: {}", truncate_summary(goal_trimmed, 120)),
        );

        Ok(manifest)
    }

    /// Spawns a bounded, isolated worker inside the active (or specified) swarm.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_worker(
        &self,
        swarm_id: Option<&str>,
        name: &str,
        role: SwarmWorkerRole,
        brief: &str,
        leased_paths: Vec<String>,
        provider: Arc<dyn LlmProvider>,
        max_turns: Option<usize>,
        timeout_s: Option<f64>,
        request_id: Option<&str>,
    ) -> Result<SwarmWorkerRecord> {
        self.spawn_worker_for_target(
            swarm_id,
            name,
            role,
            brief,
            leased_paths,
            None,
            None,
            provider,
            max_turns,
            timeout_s,
            request_id,
        )
        .await
    }

    /// Spawns a swarm worker with optional explicit `target_worker` worktree attachment
    /// (for read-only `Verifier`/`Reviewer` inspection of an author's unmerged worktree)
    /// and optional `model_override` metadata.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_worker_for_target(
        &self,
        swarm_id: Option<&str>,
        name: &str,
        role: SwarmWorkerRole,
        brief: &str,
        leased_paths: Vec<String>,
        target_worker: Option<&str>,
        model_override: Option<String>,
        provider: Arc<dyn LlmProvider>,
        max_turns: Option<usize>,
        timeout_s: Option<f64>,
        request_id: Option<&str>,
    ) -> Result<SwarmWorkerRecord> {
        let _op_guard = self.op_lock.lock().await;
        let sid = self.resolve_swarm_id(swarm_id)?;

        let clean_req_id = request_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        // Idempotency check BEFORE validation side effects, lease claims, worktree creation, or spawn.
        if let Some(ref rid) = clean_req_id {
            let _io = self.lock_io()?;
            let map = load_receipts_map(&self.command_receipts_path(&sid))?;
            if let Some(val) = map.get(rid)
                && let Ok(existing) = serde_json::from_value::<SwarmWorkerRecord>(val.clone())
            {
                return Ok(existing);
            }
        }

        validate_swarm_worker_name(name)?;
        if role == SwarmWorkerRole::Coordinator {
            return Err(ArahError::Security(
                "cannot spawn a worker with the reserved 'coordinator' role".into(),
            ));
        }
        let brief_trimmed = brief.trim();
        if brief_trimmed.is_empty() {
            return Err(ArahError::Orchestration(
                "worker brief must not be empty".into(),
            ));
        }

        if let Some(run) = self.dag.get_swarm_run(&sid)? {
            if run.stopped_by_user {
                return Err(ArahError::Orchestration(format!(
                    "swarm '{sid}' was stopped by user; spawning new workers is blocked"
                )));
            }
            if run.status != "active" {
                return Err(ArahError::Orchestration(format!(
                    "swarm '{sid}' is not active (status={})",
                    run.status
                )));
            }
            if run.max_cost_usd > 0.0 && run.spent_cost_usd >= run.max_cost_usd {
                return Err(ArahError::Orchestration(format!(
                    "swarm '{sid}' exhausted cost budget (${:.4} >= ${:.4})",
                    run.spent_cost_usd, run.max_cost_usd
                )));
            }
        }

        let (manifest_goal, use_worktrees, base_snapshot, inspected_target) = {
            let _io = self.lock_io()?;
            let manifest = load_manifest(&self.manifest_path(&sid))?;
            if manifest.status != "active" {
                return Err(ArahError::Orchestration(format!(
                    "swarm '{sid}' is not active (status={})",
                    manifest.status
                )));
            }
            if manifest.workers.contains_key(name) {
                return Err(ArahError::Orchestration(format!(
                    "swarm '{sid}' already has a worker named '{name}'"
                )));
            }
            let effective_cap = manifest.max_workers.min(MAX_SWARM_WORKERS);
            if manifest.workers.len() >= effective_cap {
                return Err(ArahError::Orchestration(format!(
                    "swarm '{sid}' reached max_workers limit ({effective_cap})"
                )));
            }

            // Allow a read-only Verifier/Reviewer to inspect an existing Author's git worktree
            // directly when explicitly requested or referenced by `@author` in the brief.
            let target_rec =
                if matches!(role, SwarmWorkerRole::Verifier | SwarmWorkerRole::Reviewer) {
                    if let Some(explicit_target) =
                        target_worker.map(str::trim).filter(|s| !s.is_empty())
                    {
                        let rec = manifest.workers.get(explicit_target).ok_or_else(|| {
                            ArahError::Orchestration(format!(
                                "unknown target worker '{explicit_target}' in swarm '{sid}'"
                            ))
                        })?;
                        Some(rec.clone())
                    } else {
                        let mentioned = extract_mentions(brief_trimmed, &[]);
                        let matching_authors: Vec<&SwarmWorkerRecord> = mentioned
                            .iter()
                            .filter_map(|m| manifest.workers.get(m))
                            .filter(|w| {
                                w.role == SwarmWorkerRole::Author
                                    && w.isolation == IsolationMode::GitWorktree
                                    && w.worktree_root.exists()
                            })
                            .collect();
                        if matching_authors.len() == 1 {
                            Some(matching_authors[0].clone())
                        } else {
                            None
                        }
                    }
                } else {
                    None
                };

            (
                manifest.goal,
                manifest.use_worktrees,
                manifest.base_snapshot,
                target_rec,
            )
        };

        let now = current_epoch_ms();
        let mut acquired_leases = false;
        if !leased_paths.is_empty() {
            let lease_mode = if role.is_read_only() {
                LeaseMode::SharedRead
            } else {
                LeaseMode::Exclusive
            };
            match self.dag.acquire_file_leases(
                &sid,
                name,
                &leased_paths,
                lease_mode,
                now,
                DEFAULT_LEASE_TTL_MS,
            )? {
                Ok(_) => {
                    acquired_leases = true;
                }
                Err(conflict) => {
                    return Err(ArahError::Orchestration(conflict.to_string()));
                }
            }
        }

        let (handle, owns_worktree) = if let Some(target) = inspected_target {
            (
                WorktreeHandle {
                    swarm_id: sid.clone(),
                    worker_name: name.to_string(),
                    isolation: target.isolation,
                    root_dir: target.worktree_root,
                    branch_name: None,
                    base_sha: target.base_sha,
                },
                false,
            )
        } else {
            let snap_opt = if use_worktrees {
                base_snapshot.as_ref()
            } else {
                None
            };
            match self
                .worktrees
                .provision_worktree(&sid, name, snap_opt)
                .await
            {
                Ok(h) => {
                    let owns = h.isolation == IsolationMode::GitWorktree;
                    (h, owns)
                }
                Err(err) => {
                    if acquired_leases {
                        let _ = self.dag.release_actor_leases(&sid, name);
                    }
                    return Err(err);
                }
            }
        };

        let task = match self.dag.create_task(
            &sid,
            None,
            &format!("{}: {}", role.as_str(), name),
            name,
            &[],
        ) {
            Ok(t) => t,
            Err(err) => {
                if acquired_leases {
                    let _ = self.dag.release_actor_leases(&sid, name);
                }
                if owns_worktree {
                    let _ = self.worktrees.cleanup_worktree(&handle).await;
                }
                return Err(err);
            }
        };
        let _ = self.dag.compare_and_swap_status(
            &task.task_id,
            task.revision,
            TaskStatus::Running,
            None,
        );

        let actor_ctx = SwarmActorContext {
            swarm_id: sid.clone(),
            actor: name.to_string(),
            role,
            read_only: role.is_read_only(),
            worktree_root: handle.root_dir.clone(),
            isolation: handle.isolation,
        };
        let worker_system_brief = format_worker_system_brief(
            &sid,
            name,
            role,
            handle.isolation,
            &handle.root_dir,
            &leased_paths,
        );

        let subagent_id = match self
            .subagents
            .spawn_with_full_options(
                name,
                brief_trimmed,
                Some(&manifest_goal),
                0,
                provider,
                SubagentSpawnOptions {
                    max_turns,
                    timeout_s,
                    workspace_override: Some(handle.root_dir.clone()),
                    swarm_actor: Some(actor_ctx),
                    system_prefix_extra: Some(worker_system_brief),
                    read_only: role.is_read_only(),
                },
            )
            .await
        {
            Ok(id) => id,
            Err(err) => {
                if acquired_leases {
                    let _ = self.dag.release_actor_leases(&sid, name);
                }
                if owns_worktree {
                    let _ = self.worktrees.cleanup_worktree(&handle).await;
                }
                if let Ok(Some(cur)) = self.dag.get_task(&task.task_id) {
                    let _ = self.dag.compare_and_swap_status(
                        &task.task_id,
                        cur.revision,
                        TaskStatus::Failed,
                        Some(&err.to_string()),
                    );
                }
                return Err(err);
            }
        };

        let record = SwarmWorkerRecord {
            name: name.to_string(),
            role,
            task_id: task.task_id.clone(),
            subagent_id: Some(subagent_id.clone()),
            status: TaskStatus::Running,
            isolation: handle.isolation,
            worktree_root: handle.root_dir.clone(),
            branch_name: handle.branch_name.clone(),
            base_sha: handle.base_sha.clone(),
            leased_paths: leased_paths.clone(),
            receipt: None,
            verified: false,
            merged: false,
            last_activity_ms: now,
            consecutive_stale_scans: 0,
            model_override,
        };

        {
            let _io = self.lock_io()?;
            let mut manifest = load_manifest(&self.manifest_path(&sid))?;
            manifest.workers.insert(name.to_string(), record.clone());
            manifest.updated_at_ms = now;
            save_manifest_atomic(&self.manifest_path(&sid), &manifest)?;

            let assign_body = format!(
                "Assigned {} ({}): {}",
                name,
                role.as_str(),
                truncate_summary(brief_trimmed, 500)
            );
            append_board_entry_locked(
                &self.board_path(&sid),
                &sid,
                "coordinator",
                SwarmEntryKind::Assignment,
                vec![name.to_string()],
                &assign_body,
                None,
                clean_req_id.clone(),
                now,
            )?;

            if let Some(ref rid) = clean_req_id {
                let rec_json = serde_json::to_string(&record)?;
                let _ = self
                    .dag
                    .record_command_receipt_if_absent(&sid, rid, "spawn", &rec_json, now)?;
                let mut map = load_receipts_map(&self.command_receipts_path(&sid))?;
                map.insert(rid.clone(), serde_json::to_value(&record)?);
                save_receipts_map(&self.command_receipts_path(&sid), &map)?;
            }
        }

        let (done_tx, done_rx) = watch::channel(false);
        if let Ok(mut map) = self.observer_done.lock() {
            map.insert((sid.clone(), name.to_string()), done_rx);
        }

        self.emit_update(
            &sid,
            "worker_spawned",
            name,
            format!("Spawned {} worker '{}'", role.as_str(), name),
        );

        // Zero-polling background completion observer awaiting subagent state watch channel.
        let coord = self.clone();
        let obs_sid = sid.clone();
        let obs_name = name.to_string();
        let obs_sub_id = subagent_id;
        let obs_handle = tokio::spawn(async move {
            let summary = coord
                .subagents
                .collect_with_timeout(&obs_sub_id, None)
                .await;
            let _ = coord.finalize_worker(&obs_sid, &obs_name, summary).await;
            let _ = done_tx.send_replace(true);
        });
        if let Ok(mut handles) = self.observer_handles.lock() {
            handles.insert((sid.clone(), name.to_string()), obs_handle);
        }
        self.ensure_watchdog_loop(&sid);

        Ok(record)
    }

    async fn finalize_worker(
        &self,
        swarm_id: &str,
        worker_name: &str,
        summary_res: Result<SubagentSummary>,
    ) -> Result<()> {
        let (completed_ok, turns, tool_calls, guard_blocks, cost_usd, outcome_text) =
            match summary_res {
                Ok(s) => {
                    let ok = s.state == SubagentState::Completed;
                    let text = if ok {
                        s.final_response
                            .unwrap_or_else(|| "Worker completed.".to_string())
                    } else {
                        s.error.unwrap_or_else(|| {
                            format!("worker ended in state {}", s.state.as_str())
                        })
                    };
                    (
                        ok,
                        s.turns_executed,
                        s.tool_calls_executed,
                        s.guard_blocks.len(),
                        s.estimated_cost_usd,
                        text,
                    )
                }
                Err(err) => (false, 0, 0, 0, 0.0, err.to_string()),
            };

        let mut siblings_to_cancel: Vec<String> = Vec::new();
        let mut circuit_break_summary: Option<String> = None;

        let (next_status, files_len) = {
            let _op_guard = self.op_lock.lock().await;
            let worker = {
                let _io = self.lock_io()?;
                let manifest = load_manifest(&self.manifest_path(swarm_id))?;
                // Never overwrite a stopped swarm's worker state or touch cleaned worktrees!
                if manifest.status == "stopped" {
                    return Ok(());
                }
                let Some(rec) = manifest.workers.get(worker_name).cloned() else {
                    return Ok(());
                };
                if rec.status != TaskStatus::Running && rec.receipt.is_some() {
                    return Ok(());
                }
                rec
            };

            let budget_exceeded = if cost_usd.is_finite() && cost_usd > 0.0 {
                let (spent, exceeded) = self.dag.add_swarm_cost_usd(swarm_id, cost_usd)?;
                exceeded.then_some(spent)
            } else {
                None
            };

            let (base_sha, worker_sha, files_changed, insertions, deletions, diff_sha256) =
                if worker.isolation == IsolationMode::GitWorktree
                    && worker.role == SwarmWorkerRole::Author
                    && worker.branch_name.is_some()
                    && worker.worktree_root.exists()
                {
                    match self
                        .worktrees
                        .compute_worktree_diff(&worker.worktree_handle(swarm_id))
                        .await
                    {
                        Ok(diff) => (
                            Some(diff.base_sha),
                            Some(diff.worker_sha),
                            diff.files_changed,
                            diff.insertions,
                            diff.deletions,
                            Some(diff.diff_sha256),
                        ),
                        Err(_) => (worker.base_sha.clone(), None, Vec::new(), 0, 0, None),
                    }
                } else {
                    (worker.base_sha.clone(), None, Vec::new(), 0, 0, None)
                };

            let lease_mode_note = (worker.isolation == IsolationMode::SharedWorkspaceWithLeases)
                .then(|| {
                    "shared workspace lease mode; edits applied in place under lease".to_string()
                });

            let mut receipt = SwarmArtifactReceipt {
                worker_name: worker.name.clone(),
                role: worker.role,
                task_id: worker.task_id.clone(),
                isolation: worker.isolation,
                base_sha,
                worker_sha,
                files_changed,
                insertions,
                deletions,
                diff_sha256,
                turns_executed: turns,
                tool_calls_executed: tool_calls,
                guard_blocks,
                verified_by: None,
                verified_passed: None,
                verification_notes: lease_mode_note,
                tape_uid: None,
            };

            // Store unforgeable receipt onto TapeStore for content-addressed provenance.
            if let Ok(mut tape) = self.tape.write() {
                let uid = format!(
                    "tape:swarm:{}:{}:{}",
                    swarm_id,
                    worker.name,
                    &Uuid::new_v4().simple().to_string()[..8]
                );
                if let Ok(val) = serde_json::to_value(&receipt)
                    && let Ok(entry) = tape.put_value(
                        Some(uid),
                        &worker.task_id,
                        swarm_id,
                        "SwarmArtifactReceipt",
                        val,
                        true,
                    )
                {
                    receipt.tape_uid = Some(entry.uid);
                }
            }

            // Proof-carrying invariant: Author completions ALWAYS land in `FinishedUnverified`
            // (NEVER directly `Done`) until an independent verifier records a passing receipt.
            let next_status = if !completed_ok {
                TaskStatus::Failed
            } else if worker.role == SwarmWorkerRole::Author {
                TaskStatus::FinishedUnverified
            } else {
                TaskStatus::Done
            };

            let receipt_json = serde_json::to_string(&receipt).ok();
            if let Ok(Some(cur)) = self.dag.get_task(&worker.task_id) {
                let _ = self.dag.compare_and_swap_status(
                    &worker.task_id,
                    cur.revision,
                    next_status,
                    receipt_json.as_deref(),
                );
            }

            let now = current_epoch_ms();
            let entry_body = if worker.role == SwarmWorkerRole::Author && completed_ok {
                if worker.isolation == IsolationMode::SharedWorkspaceWithLeases {
                    format!(
                        "Completed ({}, shared workspace lease mode; edits applied in place under lease): {}",
                        next_status.as_str(),
                        truncate_summary(&outcome_text, 400)
                    )
                } else {
                    format!(
                        "Completed ({}, files={}, +{}/-{}, diff_sha={}): {}",
                        next_status.as_str(),
                        receipt.files_changed.len(),
                        receipt.insertions,
                        receipt.deletions,
                        receipt
                            .diff_sha256
                            .as_deref()
                            .map(|h| &h[..h.len().min(12)])
                            .unwrap_or("none"),
                        truncate_summary(&outcome_text, 400)
                    )
                }
            } else {
                format!(
                    "Finished ({}): {}",
                    next_status.as_str(),
                    truncate_summary(&outcome_text, 400)
                )
            };

            {
                let _io = self.lock_io()?;
                if let Ok(mut manifest) = load_manifest(&self.manifest_path(swarm_id)) {
                    if manifest.status == "stopped" {
                        return Ok(());
                    }
                    if let Some(rec) = manifest.workers.get_mut(worker_name) {
                        rec.status = next_status;
                        rec.receipt = Some(receipt.clone());
                        rec.last_activity_ms = now;
                        rec.consecutive_stale_scans = 0;
                    }
                    let mut escalate_body: Option<String> = None;
                    if let Some(spent) = budget_exceeded
                        && manifest.status != "circuit_broken"
                    {
                        manifest.status = "circuit_broken".to_string();
                        for (other_name, other) in &manifest.workers {
                            if other_name != worker_name
                                && other.status == TaskStatus::Running
                                && let Some(sub_id) = &other.subagent_id
                            {
                                siblings_to_cancel.push(sub_id.clone());
                            }
                        }
                        let msg = format!(
                            "Circuit breaker triggered: budget cap exceeded (${spent:.4} >= ${:.4}); cancelling {} running sibling worker(s).",
                            manifest.max_cost_usd,
                            siblings_to_cancel.len()
                        );
                        escalate_body = Some(msg.clone());
                        circuit_break_summary = Some(msg);
                    }
                    manifest.updated_at_ms = now;
                    let _ = save_manifest_atomic(&self.manifest_path(swarm_id), &manifest);

                    let _ = append_board_entry_locked(
                        &self.board_path(swarm_id),
                        swarm_id,
                        worker_name,
                        SwarmEntryKind::Artifact,
                        vec!["coordinator".to_string()],
                        &entry_body,
                        Some(receipt.clone()),
                        None,
                        now,
                    );
                    if let Some(esc) = escalate_body {
                        let _ = append_board_entry_locked(
                            &self.board_path(swarm_id),
                            swarm_id,
                            "coordinator",
                            SwarmEntryKind::Escalation,
                            vec!["coordinator".to_string()],
                            &esc,
                            None,
                            None,
                            now,
                        );
                    }
                }
            }

            if circuit_break_summary.is_some() {
                let _ = self.dag.set_swarm_status(swarm_id, "circuit_broken");
            }

            if worker.role.is_read_only() || next_status == TaskStatus::Failed {
                let _ = self.dag.release_actor_leases(swarm_id, worker_name);
            }

            (next_status, receipt.files_changed.len())
        };

        if let Some(cb_msg) = circuit_break_summary {
            self.stop_watchdog_loop(swarm_id);
            for sub_id in siblings_to_cancel {
                let _ = self.subagents.cancel(&sub_id).await;
            }
            self.emit_update(swarm_id, "circuit_broken", "coordinator", cb_msg);
        }

        self.emit_update(
            swarm_id,
            "worker_finished",
            worker_name,
            format!(
                "Worker '{}' finished with status {} (files={})",
                worker_name,
                next_status.as_str(),
                files_len
            ),
        );

        Ok(())
    }

    /// Appends a message to the swarm board, enforcing message byte limit, worker `@all` ban,
    /// per-sender burst rate limit, and `request_id` idempotency.
    pub async fn post_message(
        &self,
        swarm_id: Option<&str>,
        author: &str,
        kind: SwarmEntryKind,
        body: &str,
        mentions: Vec<String>,
        request_id: Option<&str>,
    ) -> Result<SwarmBoardEntry> {
        let sid = self.resolve_swarm_id(swarm_id)?;
        let author_trimmed = author.trim();
        if author_trimmed.is_empty() {
            return Err(ArahError::Orchestration(
                "board post author must not be empty".into(),
            ));
        }
        if body.len() > MAX_MESSAGE_BYTES {
            return Err(ArahError::Orchestration(format!(
                "swarm board message exceeds {} byte limit (got {} bytes)",
                MAX_MESSAGE_BYTES,
                body.len()
            )));
        }

        let norm_mentions = extract_mentions(body, &mentions);
        let author_lc = author_trimmed.to_ascii_lowercase();
        let is_privileged = matches!(author_lc.as_str(), "coordinator" | "user");
        if !is_privileged && norm_mentions.iter().any(|m| m == "all") {
            return Err(ArahError::Security(format!(
                "worker '{author_trimmed}' is not allowed to broadcast @all; only coordinator or user may mention @all"
            )));
        }

        let clean_req_id = request_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let now = current_epoch_ms();

        let entry = {
            let _io = self.lock_io()?;
            let manifest_path = self.manifest_path(&sid);
            if !manifest_path.exists() {
                return Err(ArahError::Orchestration(format!(
                    "unknown swarm '{sid}': manifest not found"
                )));
            }

            let board_path = self.board_path(&sid);
            // Replay existing entry if `request_id` was already committed.
            if let Some(ref rid) = clean_req_id {
                let existing = read_board_entries_from_path(&board_path)?;
                if let Some(prev) = existing
                    .into_iter()
                    .find(|e| e.request_id.as_deref() == Some(rid.as_str()))
                {
                    return Ok(prev);
                }
            }

            // Per-sender burst rate limit for worker actors.
            if !is_privileged {
                self.enforce_rate_limit(&sid, &author_lc, now)?;
            }

            // Anti-chatter auto-wake breaker for non-user/non-coordinator `@mention` posts
            // whose kind wakes targets.
            if !is_privileged
                && !norm_mentions.is_empty()
                && kind.wakes_target()
                && let Err(err) = self.check_and_record_auto_wake(&sid, kind)
            {
                let esc_body =
                    format!("Auto-wake circuit breaker escalated on @{author_trimmed}: {err}");
                let _ = append_board_entry_locked(
                    &board_path,
                    &sid,
                    "coordinator",
                    SwarmEntryKind::Escalation,
                    vec!["coordinator".to_string(), author_trimmed.to_string()],
                    &esc_body,
                    None,
                    None,
                    now,
                );
                drop(_io);
                self.emit_update(&sid, "auto_wake_limit", author_trimmed, esc_body);
                return Err(err);
            }

            let existing = read_board_entries_from_path(&board_path)?;
            let next_seq = existing
                .last()
                .map(|e| e.seq.saturating_add(1))
                .unwrap_or(1);
            let candidate = SwarmBoardEntry {
                seq: next_seq,
                id: format!("msg_{}", &Uuid::new_v4().simple().to_string()[..12]),
                swarm_id: sid.clone(),
                timestamp_ms: now,
                author: author_trimmed.to_string(),
                kind,
                mentions: norm_mentions,
                body: body.to_string(),
                artifact_receipt: None,
                request_id: clean_req_id.clone(),
            };

            if let Some(ref rid) = clean_req_id {
                let entry_json = serde_json::to_string(&candidate)?;
                let (inserted, stored_json) = self.dag.record_command_receipt_if_absent(
                    &sid,
                    rid,
                    "post",
                    &entry_json,
                    now,
                )?;
                if !inserted {
                    let replayed: SwarmBoardEntry = serde_json::from_str(&stored_json)?;
                    return Ok(replayed);
                }
            }

            append_prepared_board_entry_locked(&board_path, &candidate)?;

            if let Ok(mut manifest) = load_manifest(&manifest_path)
                && let Some(rec) = manifest.workers.get_mut(author_trimmed)
            {
                rec.last_activity_ms = now;
                rec.consecutive_stale_scans = 0;
                manifest.updated_at_ms = now;
                let _ = save_manifest_atomic(&manifest_path, &manifest);
            }

            candidate
        };

        if author_lc == "user" {
            let _ = self.dag.reset_swarm_auto_wake(&sid);
        }

        self.emit_update(
            &sid,
            kind.as_str(),
            author_trimmed,
            truncate_summary(body, 140),
        );

        Ok(entry)
    }

    /// Evaluates whether an entry kind triggers an automatic wakeup and increments the
    /// consecutive auto-wake counter in `OrchestrationDAG`.
    /// - `SwarmEntryKind::Status` (and other non-waking kinds) return `Ok(false)` without incrementing.
    /// - Exceeding `MAX_CONSECUTIVE_AUTO_WAKES` returns an error to stop ping-pong loops.
    pub fn check_and_record_auto_wake(&self, swarm_id: &str, kind: SwarmEntryKind) -> Result<bool> {
        if !kind.wakes_target() {
            return Ok(false);
        }
        let count = self.dag.increment_swarm_auto_wake(swarm_id)?;
        if count > MAX_CONSECUTIVE_AUTO_WAKES {
            return Err(ArahError::Orchestration(format!(
                "swarm '{swarm_id}' exceeded MAX_CONSECUTIVE_AUTO_WAKES ({MAX_CONSECUTIVE_AUTO_WAKES}); user intervention required"
            )));
        }
        Ok(true)
    }

    /// Reads entries from `<workspace>/.arah-agent/swarm/<swarm_id>/board.jsonl`, gracefully
    /// skipping any truncated final crash line.
    pub async fn read_board(
        &self,
        swarm_id: Option<&str>,
        after_seq: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Vec<SwarmBoardEntry>> {
        let sid = self.resolve_swarm_id(swarm_id)?;
        let _io = self.lock_io()?;
        let mut entries = read_board_entries_from_path(&self.board_path(&sid))?;
        if let Some(after) = after_seq {
            entries.retain(|e| e.seq > after);
            if let Some(lim) = limit {
                entries.truncate(lim);
            }
        } else if let Some(lim) = limit
            && entries.len() > lim
        {
            entries = entries.split_off(entries.len() - lim);
        }
        Ok(entries)
    }

    /// Returns the complete live status snapshot for the specified or active swarm.
    pub async fn status(&self, swarm_id: Option<&str>) -> Result<Option<SwarmStatusSnapshot>> {
        let sid = if let Some(ctx) = current_swarm_actor() {
            if let Some(s) = swarm_id.map(str::trim).filter(|s| !s.is_empty())
                && s != ctx.swarm_id
            {
                return Err(ArahError::Security(format!(
                    "swarm worker '{}' cannot target different swarm_id '{}' (pinned to '{}')",
                    ctx.actor, s, ctx.swarm_id
                )));
            }
            ctx.swarm_id
        } else {
            match swarm_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => s.to_string(),
                None => match self.active_swarm_id() {
                    Some(s) => s,
                    None => return Ok(None),
                },
            }
        };

        let (manifest, recent_board) = {
            let _io = self.lock_io()?;
            let mpath = self.manifest_path(&sid);
            if !mpath.exists() {
                return Ok(None);
            }
            let manifest = load_manifest(&mpath)?;
            let mut entries = read_board_entries_from_path(&self.board_path(&sid))?;
            if entries.len() > 20 {
                entries = entries.split_off(entries.len() - 20);
            }
            (manifest, entries)
        };

        let run = self.dag.get_swarm_run(&sid)?;
        let active_leases = self.dag.list_swarm_leases(&sid)?;
        let spent_cost_usd = run.as_ref().map(|r| r.spent_cost_usd).unwrap_or(0.0);
        let max_cost_usd = run
            .as_ref()
            .map(|r| r.max_cost_usd)
            .unwrap_or(manifest.max_cost_usd);
        let pending_unverified_count = manifest
            .workers
            .values()
            .filter(|w| w.status == TaskStatus::FinishedUnverified)
            .count();
        let active_worker_count = manifest
            .workers
            .values()
            .filter(|w| w.status == TaskStatus::Running)
            .count();
        let anchor = render_swarm_anchor_from_parts(&manifest, &recent_board, spent_cost_usd);

        Ok(Some(SwarmStatusSnapshot {
            manifest,
            run,
            active_leases,
            recent_board,
            spent_cost_usd,
            max_cost_usd,
            pending_unverified_count,
            active_worker_count,
            anchor,
        }))
    }

    /// Cancel-safely waits for target swarm workers (or all running workers) via
    /// `SubagentSupervisor::collect_many` and ensures host receipts are finalized before returning.
    pub async fn wait_workers(
        &self,
        swarm_id: Option<&str>,
        names: Option<Vec<String>>,
        timeout_s: f64,
        wait_any: bool,
    ) -> Result<SwarmWaitResult> {
        let sid = self.resolve_swarm_id(swarm_id)?;
        let target_names: Vec<String> = {
            let _io = self.lock_io()?;
            let manifest = load_manifest(&self.manifest_path(&sid))?;
            match names {
                Some(list) if !list.is_empty() => {
                    for n in &list {
                        if !manifest.workers.contains_key(n) {
                            return Err(ArahError::Orchestration(format!(
                                "unknown worker '{n}' in swarm '{sid}'"
                            )));
                        }
                    }
                    list
                }
                _ => {
                    let running: Vec<String> = manifest
                        .workers
                        .values()
                        .filter(|w| w.status == TaskStatus::Running)
                        .map(|w| w.name.clone())
                        .collect();
                    if running.is_empty() {
                        manifest.workers.keys().cloned().collect()
                    } else {
                        running
                    }
                }
            }
        };

        let subagent_pairs: Vec<(String, String)> = {
            let _io = self.lock_io()?;
            let manifest = load_manifest(&self.manifest_path(&sid))?;
            target_names
                .iter()
                .filter_map(|n| {
                    manifest
                        .workers
                        .get(n)
                        .and_then(|w| w.subagent_id.clone().map(|id| (n.clone(), id)))
                })
                .collect()
        };

        let sub_ids: Vec<String> = subagent_pairs.iter().map(|(_, id)| id.clone()).collect();
        let summaries = if sub_ids.is_empty() {
            Vec::new()
        } else {
            self.subagents
                .collect_many(&sub_ids, Some(timeout_s.max(0.0)), wait_any)
                .await?
        };

        let timed_out = summaries.iter().any(|s| s.timed_out);

        // Ensure background completion observers finish writing receipts & DAG transitions
        // for every non-running worker before returning.
        for ((wname, _), sum) in subagent_pairs.iter().zip(summaries.iter()) {
            if sum.state != SubagentState::Running {
                let maybe_rx = self
                    .observer_done
                    .lock()
                    .ok()
                    .and_then(|m| m.get(&(sid.clone(), wname.clone())).cloned());
                if let Some(mut rx) = maybe_rx {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                        loop {
                            if *rx.borrow() {
                                break;
                            }
                            if rx.changed().await.is_err() {
                                break;
                            }
                        }
                    })
                    .await;
                }
            }
        }

        let workers = {
            let _io = self.lock_io()?;
            let manifest = load_manifest(&self.manifest_path(&sid))?;
            target_names
                .iter()
                .filter_map(|n| manifest.workers.get(n).cloned())
                .collect()
        };

        Ok(SwarmWaitResult {
            swarm_id: sid,
            timed_out,
            workers,
            summaries,
        })
    }

    /// Computes a fresh [`WorktreeDiffSummary`] for `worker_name`.
    pub async fn diff_worker(
        &self,
        swarm_id: Option<&str>,
        worker_name: &str,
    ) -> Result<WorktreeDiffSummary> {
        let sid = self.resolve_swarm_id(swarm_id)?;
        let handle = {
            let _io = self.lock_io()?;
            let manifest = load_manifest(&self.manifest_path(&sid))?;
            let worker = manifest.workers.get(worker_name).ok_or_else(|| {
                ArahError::Orchestration(format!("unknown worker '{worker_name}' in swarm '{sid}'"))
            })?;
            worker.worktree_handle(&sid)
        };
        self.worktrees.compute_worktree_diff(&handle).await
    }

    /// Records an independent adversarial verification verdict on `worker_name`'s artifact.
    /// Strictly rejects self-verification (`verifier_actor == worker_name`).
    pub async fn record_verification(
        &self,
        swarm_id: Option<&str>,
        worker_name: &str,
        verifier_actor: &str,
        passed: bool,
        notes: &str,
    ) -> Result<SwarmArtifactReceipt> {
        let sid = self.resolve_swarm_id(swarm_id)?;
        let verifier_trimmed = verifier_actor.trim();
        let target_trimmed = worker_name.trim();
        if verifier_trimmed.is_empty() {
            return Err(ArahError::Security(
                "verifier_actor must not be empty".into(),
            ));
        }
        if verifier_trimmed.eq_ignore_ascii_case(target_trimmed) {
            return Err(ArahError::Security(format!(
                "self-verification denied: worker '{target_trimmed}' cannot verify its own artifact"
            )));
        }
        if let Some(ctx) = current_swarm_actor() {
            if ctx.swarm_id != sid {
                return Err(ArahError::Security(format!(
                    "cross-swarm verification denied: active swarm actor '{}' (swarm '{}') cannot verify worker in swarm '{sid}'",
                    ctx.actor, ctx.swarm_id
                )));
            }
            if ctx.actor.eq_ignore_ascii_case(target_trimmed) {
                return Err(ArahError::Security(format!(
                    "self-verification denied: active swarm actor '{}' cannot verify its own artifact",
                    ctx.actor
                )));
            }
        }

        let _op_guard = self.op_lock.lock().await;
        let worker = {
            let _io = self.lock_io()?;
            let manifest = load_manifest(&self.manifest_path(&sid))?;
            manifest
                .workers
                .get(target_trimmed)
                .cloned()
                .ok_or_else(|| {
                    ArahError::Orchestration(format!(
                        "unknown worker '{target_trimmed}' in swarm '{sid}'"
                    ))
                })?
        };

        if worker.status == TaskStatus::Running {
            return Err(ArahError::Orchestration(format!(
                "cannot verify worker '{target_trimmed}': worker is still running"
            )));
        }

        let live_diff = if worker.isolation == IsolationMode::GitWorktree
            && worker.branch_name.is_some()
            && worker.worktree_root.exists()
        {
            Some(
                self.worktrees
                    .compute_worktree_diff(&worker.worktree_handle(&sid))
                    .await?,
            )
        } else {
            None
        };

        let mut receipt = worker.receipt.unwrap_or(SwarmArtifactReceipt {
            worker_name: worker.name.clone(),
            role: worker.role,
            task_id: worker.task_id.clone(),
            isolation: worker.isolation,
            base_sha: worker.base_sha.clone(),
            worker_sha: None,
            files_changed: Vec::new(),
            insertions: 0,
            deletions: 0,
            diff_sha256: None,
            turns_executed: 0,
            tool_calls_executed: 0,
            guard_blocks: 0,
            verified_by: None,
            verified_passed: None,
            verification_notes: None,
            tape_uid: None,
        });

        if let Some(diff) = live_diff {
            receipt.base_sha = Some(diff.base_sha);
            receipt.worker_sha = Some(diff.worker_sha);
            receipt.files_changed = diff.files_changed;
            receipt.insertions = diff.insertions;
            receipt.deletions = diff.deletions;
            receipt.diff_sha256 = Some(diff.diff_sha256);
        }

        receipt.verified_by = Some(verifier_trimmed.to_string());
        receipt.verified_passed = Some(passed);
        receipt.verification_notes = Some(notes.to_string());

        if let Ok(mut tape) = self.tape.write() {
            let uid = format!(
                "tape:swarm_verify:{}:{}:{}",
                sid,
                worker.name,
                &Uuid::new_v4().simple().to_string()[..8]
            );
            if let Ok(val) = serde_json::to_value(&receipt)
                && let Ok(entry) = tape.put_value(
                    Some(uid),
                    verifier_trimmed,
                    &sid,
                    "SwarmVerificationReceipt",
                    val,
                    true,
                )
            {
                receipt.tape_uid = Some(entry.uid);
            }
        }

        let next_status = if passed {
            TaskStatus::Done
        } else {
            TaskStatus::Failed
        };
        let receipt_json = serde_json::to_string(&receipt).ok();
        if let Ok(Some(cur)) = self.dag.get_task(&worker.task_id) {
            let _ = self.dag.compare_and_swap_status(
                &worker.task_id,
                cur.revision,
                next_status,
                receipt_json.as_deref(),
            );
        }

        let now = current_epoch_ms();
        let verdict_label = if passed { "PASSED" } else { "FAILED" };
        let body = format!(
            "Verification {verdict_label} for @{target_trimmed} by {verifier_trimmed}: {}",
            truncate_summary(notes, 400)
        );

        {
            let _io = self.lock_io()?;
            let mut manifest = load_manifest(&self.manifest_path(&sid))?;
            if let Some(rec) = manifest.workers.get_mut(target_trimmed) {
                rec.receipt = Some(receipt.clone());
                rec.verified = passed;
                rec.status = next_status;
                rec.last_activity_ms = now;
            }
            manifest.updated_at_ms = now;
            save_manifest_atomic(&self.manifest_path(&sid), &manifest)?;

            append_board_entry_locked(
                &self.board_path(&sid),
                &sid,
                verifier_trimmed,
                SwarmEntryKind::VerificationReceipt,
                vec![target_trimmed.to_string()],
                &body,
                Some(receipt.clone()),
                None,
                now,
            )?;
        }

        self.emit_update(
            &sid,
            "verification_receipt",
            verifier_trimmed,
            format!("Verification {verdict_label} for '{target_trimmed}'"),
        );

        Ok(receipt)
    }

    /// Proof-carrying stashless merge gate.
    /// Refuses unverified artifacts (unless `allow_unverified_override == true`), verifies
    /// `diff_sha256` has not drifted since verification, runs serialized stashless patch apply,
    /// preserves a rescue branch on conflict, and releases worker leases.
    pub async fn merge_worker(
        &self,
        swarm_id: Option<&str>,
        worker_name: &str,
        allow_unverified_override: bool,
        request_id: Option<&str>,
    ) -> Result<MergeOutcome> {
        let _op_guard = self.op_lock.lock().await;
        let sid = self.resolve_swarm_id(swarm_id)?;
        let clean_req_id = request_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        // Idempotency replay BEFORE mutating the main checkout.
        if let Some(ref rid) = clean_req_id {
            let _io = self.lock_io()?;
            let map = load_receipts_map(&self.command_receipts_path(&sid))?;
            if let Some(val) = map.get(rid)
                && let Ok(existing) = serde_json::from_value::<MergeOutcome>(val.clone())
            {
                return Ok(existing);
            }
        }

        let worker = {
            let _io = self.lock_io()?;
            let manifest = load_manifest(&self.manifest_path(&sid))?;
            manifest.workers.get(worker_name).cloned().ok_or_else(|| {
                ArahError::Orchestration(format!("unknown worker '{worker_name}' in swarm '{sid}'"))
            })?
        };

        if !allow_unverified_override {
            if worker.status == TaskStatus::Running {
                return Err(ArahError::Orchestration(format!(
                    "cannot merge worker '{worker_name}': worker is still running"
                )));
            }
            let verified_ok = worker.verified
                && worker
                    .receipt
                    .as_ref()
                    .is_some_and(|r| r.verified_passed == Some(true) && r.verified_by.is_some());
            if !verified_ok {
                return Err(ArahError::Security(format!(
                    "proof-carrying merge gate blocked '{worker_name}' (status={}): artifact is unverified or failed verification. Have an independent verifier inspect and record verification (passed=true) before merging.",
                    worker.status.as_str()
                )));
            }
        }

        let outcome = if worker.isolation == IsolationMode::GitWorktree {
            let handle = worker.worktree_handle(&sid);
            if worker.merged && !handle.root_dir.exists() {
                MergeOutcome::NoChanges
            } else {
                if !allow_unverified_override
                    && let Some(receipt) = worker.receipt.as_ref()
                    && (receipt.diff_sha256.is_some() || receipt.worker_sha.is_some())
                {
                    let live_diff = self.worktrees.compute_worktree_diff(&handle).await?;
                    if let Some(expected_diff_sha) = receipt.diff_sha256.as_deref()
                        && live_diff.diff_sha256 != expected_diff_sha
                    {
                        return Err(ArahError::Security(format!(
                            "proof-carrying merge gate blocked '{worker_name}': worktree diff_sha256 drifted since verification (verified={expected_diff_sha}, current={}); re-verification is required.",
                            live_diff.diff_sha256
                        )));
                    }
                    if let Some(expected_worker_sha) = receipt.worker_sha.as_deref()
                        && live_diff.worker_sha != expected_worker_sha
                    {
                        return Err(ArahError::Security(format!(
                            "proof-carrying merge gate blocked '{worker_name}': worktree worker_sha drifted since verification (verified={expected_worker_sha}, current={}); re-verification is required.",
                            live_diff.worker_sha
                        )));
                    }
                }
                if worker.merged {
                    MergeOutcome::NoChanges
                } else {
                    self.worktrees.merge_worker_into_main(&handle).await?
                }
            }
        } else {
            MergeOutcome::NoChanges
        };

        let now = current_epoch_ms();
        let (entry_kind, update_kind, board_body) = match &outcome {
            MergeOutcome::Merged {
                merged_sha,
                files_changed,
                insertions,
                deletions,
            } => (
                SwarmEntryKind::Decision,
                "merged",
                format!(
                    "Merged verified artifact from @{worker_name} (sha={}, files={}, +{insertions}/-{deletions})",
                    &merged_sha[..merged_sha.len().min(12)],
                    files_changed.len()
                ),
            ),
            MergeOutcome::NoChanges => {
                if worker.merged {
                    (
                        SwarmEntryKind::Decision,
                        "already_merged",
                        format!(
                            "Worker @{worker_name} was already merged; skipping duplicate merge cleanly."
                        ),
                    )
                } else if worker.isolation == IsolationMode::SharedWorkspaceWithLeases {
                    (
                        SwarmEntryKind::Decision,
                        "merged_in_place",
                        format!(
                            "Worker @{worker_name} ran in shared workspace lease mode; edits were already applied in place under lease (no git worktree merge required)."
                        ),
                    )
                } else {
                    (
                        SwarmEntryKind::Decision,
                        "merged_no_changes",
                        format!("Worker @{worker_name} produced no file diff to merge."),
                    )
                }
            }
            MergeOutcome::Conflict {
                conflicting_files,
                rescue_branch,
                message,
            } => (
                SwarmEntryKind::Escalation,
                "merge_conflict",
                format!(
                    "Merge conflict for @{worker_name}; preserved commit on rescue branch '{rescue_branch}' (files: {}): {message}",
                    conflicting_files.join(", ")
                ),
            ),
        };

        let _ = self.dag.release_actor_leases(&sid, worker_name);

        {
            let _io = self.lock_io()?;
            if matches!(&outcome, MergeOutcome::Merged { .. })
                && let Ok(mut manifest) = load_manifest(&self.manifest_path(&sid))
            {
                if let Some(rec) = manifest.workers.get_mut(worker_name) {
                    rec.merged = true;
                    rec.last_activity_ms = now;
                }
                manifest.updated_at_ms = now;
                save_manifest_atomic(&self.manifest_path(&sid), &manifest)?;
            }
            append_board_entry_locked(
                &self.board_path(&sid),
                &sid,
                "coordinator",
                entry_kind,
                vec![worker_name.to_string()],
                &board_body,
                None,
                clean_req_id.clone(),
                now,
            )?;

            if let Some(ref rid) = clean_req_id {
                let outcome_json = serde_json::to_string(&outcome)?;
                let (inserted, stored_json) = self.dag.record_command_receipt_if_absent(
                    &sid,
                    rid,
                    "merge",
                    &outcome_json,
                    now,
                )?;
                let persisted: MergeOutcome = if inserted {
                    outcome.clone()
                } else {
                    serde_json::from_str(&stored_json).unwrap_or_else(|_| outcome.clone())
                };
                let mut map = load_receipts_map(&self.command_receipts_path(&sid))?;
                map.insert(rid.clone(), serde_json::to_value(&persisted)?);
                save_receipts_map(&self.command_receipts_path(&sid), &map)?;
            }
        }

        self.emit_update(&sid, update_kind, worker_name, board_body);
        Ok(outcome)
    }

    /// Stops the swarm, marks `stopped_by_user` in SQLite when initiated by the user,
    /// cancels running subagent workers, releases all leases, and optionally cleans up
    /// non-rescue git worktrees.
    pub async fn stop_swarm(
        &self,
        swarm_id: Option<&str>,
        by_user: bool,
        cleanup_worktrees: bool,
    ) -> Result<SwarmStatusSnapshot> {
        // Phase 1 (under op_lock): atomically mark stopped in DAG + manifest, disarm watchdog,
        // and harvest observer JoinHandles before dropping op_lock so in-flight observers calling
        // `finalize_worker` see `status == "stopped"` and exit immediately without deadlocking!
        let (sid, workers_snapshot, obs_handles) = {
            let _op_guard = self.op_lock.lock().await;
            let sid = self.resolve_swarm_id(swarm_id)?;

            if by_user {
                let _ = self.dag.mark_swarm_stopped_by_user(&sid, true)?;
            }
            let _ = self.dag.set_swarm_status(&sid, "stopped")?;
            self.stop_watchdog_loop(&sid);

            let now = current_epoch_ms();
            let workers_snapshot: Vec<SwarmWorkerRecord> = {
                let _io = self.lock_io()?;
                let mut manifest = load_manifest(&self.manifest_path(&sid))?;
                manifest.status = "stopped".to_string();
                manifest.updated_at_ms = now;
                save_manifest_atomic(&self.manifest_path(&sid), &manifest)?;
                manifest.workers.values().cloned().collect()
            };

            let obs_handles: Vec<tokio::task::JoinHandle<()>> = self
                .observer_handles
                .lock()
                .map(|mut map| {
                    let keys: Vec<(String, String)> = map
                        .keys()
                        .filter(|(k_sid, _)| k_sid == &sid)
                        .cloned()
                        .collect();
                    keys.into_iter().filter_map(|k| map.remove(&k)).collect()
                })
                .unwrap_or_default();

            (sid, workers_snapshot, obs_handles)
        };

        // Phase 2 (outside op_lock): cancel all worker subagents and await observer JoinHandles
        // with a 2s timeout BEFORE cleaning up any git worktrees!
        for worker in &workers_snapshot {
            if let Some(ref sub_id) = worker.subagent_id {
                let _ = self.subagents.cancel(sub_id).await;
            }
        }
        if !obs_handles.is_empty() {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                futures_util::future::join_all(obs_handles),
            )
            .await;
        }

        // Phase 3 (under op_lock): release leases, clean up worktrees safely, and finalize board.
        let actor = if by_user { "user" } else { "coordinator" };
        let stop_note = if by_user {
            "Swarm stopped by user."
        } else {
            "Swarm stopped by coordinator."
        };
        {
            let _op_guard = self.op_lock.lock().await;
            for worker in &workers_snapshot {
                if worker.status == TaskStatus::Running
                    && let Ok(Some(cur)) = self.dag.get_task(&worker.task_id)
                {
                    let _ = self.dag.compare_and_swap_status(
                        &worker.task_id,
                        cur.revision,
                        TaskStatus::Failed,
                        Some("swarm stopped"),
                    );
                }
                let _ = self.dag.release_actor_leases(&sid, &worker.name);
            }
            if let Ok(remaining_leases) = self.dag.list_swarm_leases(&sid) {
                for lease in remaining_leases {
                    let _ = self.dag.release_actor_leases(&sid, &lease.owner_actor);
                }
            }

            if cleanup_worktrees {
                for worker in &workers_snapshot {
                    if worker.isolation == IsolationMode::GitWorktree
                        && worker.branch_name.as_deref().is_some_and(|b| {
                            b.starts_with("arah-swarm/") && !b.starts_with("arah-swarm/rescue/")
                        })
                    {
                        let _ = self
                            .worktrees
                            .cleanup_worktree(&worker.worktree_handle(&sid))
                            .await;
                    }
                }
            }

            let _io = self.lock_io()?;
            let mut manifest = load_manifest(&self.manifest_path(&sid))?;
            manifest.status = "stopped".to_string();
            for worker in manifest.workers.values_mut() {
                if worker.status == TaskStatus::Running {
                    worker.status = TaskStatus::Failed;
                }
            }
            manifest.updated_at_ms = current_epoch_ms();
            save_manifest_atomic(&self.manifest_path(&sid), &manifest)?;
            append_board_entry_locked(
                &self.board_path(&sid),
                &sid,
                actor,
                SwarmEntryKind::Decision,
                Vec::new(),
                stop_note,
                None,
                None,
                manifest.updated_at_ms,
            )?;
        }

        self.emit_update(&sid, "stopped", actor, stop_note.to_string());

        self.status(Some(&sid)).await?.ok_or_else(|| {
            ArahError::Orchestration(format!("swarm '{sid}' missing after stop_swarm"))
        })
    }

    /// Renders a compact `<active_swarm>` anchor block suitable for surviving context compaction.
    /// Returns `None` when there is no active swarm.
    pub fn render_active_swarm_anchor(&self) -> Option<String> {
        let sid = self.active_swarm_id()?;
        let (manifest, recent_board) = {
            let _io = self.io_lock.lock().ok()?;
            let mpath = self.manifest_path(&sid);
            if !mpath.exists() {
                return None;
            }
            let manifest = load_manifest(&mpath).ok()?;
            let has_unverified = manifest
                .workers
                .values()
                .any(|w| w.status == TaskStatus::FinishedUnverified);
            if manifest.status != "active" && !has_unverified {
                return None;
            }
            let mut entries = read_board_entries_from_path(&self.board_path(&sid)).ok()?;
            if entries.len() > 16 {
                entries = entries.split_off(entries.len() - 16);
            }
            (manifest, entries)
        };

        let spent = self
            .dag
            .get_swarm_run(&sid)
            .ok()
            .flatten()
            .map(|r| r.spent_cost_usd)
            .unwrap_or(0.0);
        Some(render_swarm_anchor_from_parts(
            &manifest,
            &recent_board,
            spent,
        ))
    }

    /// OS-sleep-aware 2-scan watchdog.
    /// Requires TWO consecutive stale scans (`consecutive_stale_scans >= 2`) before escalating
    /// a running worker so host suspend/resume pauses never trigger false escalations.
    pub async fn run_watchdog_scan(
        &self,
        swarm_id: &str,
        stale_after_ms: i64,
    ) -> Result<Vec<String>> {
        self.run_watchdog_scan_at(swarm_id, current_epoch_ms(), stale_after_ms)
            .await
    }

    /// Deterministic timestamp variant of [`Self::run_watchdog_scan`] for testing and simulation.
    pub async fn run_watchdog_scan_at(
        &self,
        swarm_id: &str,
        now_ms: i64,
        stale_after_ms: i64,
    ) -> Result<Vec<String>> {
        run_watchdog_scan_at_parts(
            &self.workspace,
            &self.io_lock,
            &self.stream_sink,
            swarm_id,
            now_ms,
            stale_after_ms,
        )
    }

    fn resolve_swarm_id(&self, swarm_id: Option<&str>) -> Result<String> {
        let explicit = swarm_id.map(str::trim).filter(|s| !s.is_empty());
        if let Some(ctx) = current_swarm_actor() {
            if let Some(s) = explicit
                && s != ctx.swarm_id
            {
                return Err(ArahError::Security(format!(
                    "swarm worker '{}' cannot target different swarm_id '{}' (pinned to '{}')",
                    ctx.actor, s, ctx.swarm_id
                )));
            }
            return Ok(ctx.swarm_id);
        }
        if let Some(s) = explicit {
            return Ok(s.to_string());
        }
        self.active_swarm_id().ok_or_else(|| {
            ArahError::Orchestration(
                "no active swarm; initialize one first with action='init'".into(),
            )
        })
    }

    fn swarm_root(&self) -> PathBuf {
        self.workspace.join(".arah-agent").join("swarm")
    }

    fn swarm_dir(&self, swarm_id: &str) -> PathBuf {
        self.swarm_root().join(swarm_id)
    }

    fn manifest_path(&self, swarm_id: &str) -> PathBuf {
        self.swarm_dir(swarm_id).join("manifest.json")
    }

    fn board_path(&self, swarm_id: &str) -> PathBuf {
        self.swarm_dir(swarm_id).join("board.jsonl")
    }

    fn command_receipts_path(&self, swarm_id: &str) -> PathBuf {
        self.swarm_dir(swarm_id).join("command_receipts.json")
    }

    fn init_receipts_path(&self) -> PathBuf {
        self.swarm_root().join("init_receipts.json")
    }

    fn lock_io(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.io_lock
            .lock()
            .map_err(|_| ArahError::Orchestration("swarm io lock poisoned".into()))
    }

    fn enforce_rate_limit(&self, swarm_id: &str, author: &str, now_ms: i64) -> Result<()> {
        let mut map = self
            .rate_limits
            .lock()
            .map_err(|_| ArahError::Orchestration("swarm rate-limit lock poisoned".into()))?;
        let window = map
            .entry((swarm_id.to_string(), author.to_string()))
            .or_default();
        let cutoff = now_ms.saturating_sub(RATE_LIMIT_WINDOW_MS);
        while window.front().is_some_and(|&ts| ts <= cutoff) {
            window.pop_front();
        }
        if window.len() >= RATE_LIMIT_MAX_POSTS {
            return Err(ArahError::Orchestration(format!(
                "rate limit exceeded for worker '{author}': maximum {RATE_LIMIT_MAX_POSTS} posts per {}s",
                RATE_LIMIT_WINDOW_MS / 1000
            )));
        }
        window.push_back(now_ms);
        Ok(())
    }

    fn start_watchdog_loop(&self, swarm_id: &str) {
        let workspace = self.workspace.clone();
        let io_lock = Arc::clone(&self.io_lock);
        let stream_sink = Arc::clone(&self.stream_sink);
        let registry_weak: Weak<WatchdogRegistry> = Arc::downgrade(&self.watchdog_tasks);
        let sid = swarm_id.to_string();
        let handle = tokio::spawn(async move {
            const SCAN_INTERVAL_SECS: u64 = 30;
            const STALE_AFTER_MS: i64 = 300_000;
            let mut interval =
                tokio::time::interval(std::time::Duration::from_secs(SCAN_INTERVAL_SECS));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate tick so first scan fires after 30s.
            interval.tick().await;
            let manifest_path = workspace
                .join(".arah-agent")
                .join("swarm")
                .join(&sid)
                .join("manifest.json");
            loop {
                interval.tick().await;
                if registry_weak.strong_count() == 0 {
                    break;
                }
                let (is_active, has_running, had_any_workers) = {
                    let Ok(_io) = io_lock.lock() else {
                        break;
                    };
                    let Ok(manifest) = load_manifest(&manifest_path) else {
                        break;
                    };
                    let active = manifest.status == "active";
                    let running = manifest
                        .workers
                        .values()
                        .any(|w| w.status == TaskStatus::Running);
                    let had_any = !manifest.workers.is_empty();
                    (active, running, had_any)
                };
                if !is_active {
                    break;
                }
                if !has_running {
                    if had_any_workers {
                        break;
                    }
                    continue;
                }
                let _ = run_watchdog_scan_at_parts(
                    &workspace,
                    &io_lock,
                    &stream_sink,
                    &sid,
                    current_epoch_ms(),
                    STALE_AFTER_MS,
                );
            }
            if let Some(reg) = registry_weak.upgrade()
                && let Ok(mut map) = reg.0.lock()
            {
                map.remove(&sid);
            }
        });
        if let Ok(mut map) = self.watchdog_tasks.0.lock()
            && let Some(prev) = map.insert(swarm_id.to_string(), handle.abort_handle())
        {
            prev.abort();
        }
    }

    fn ensure_watchdog_loop(&self, swarm_id: &str) {
        let already_armed = self
            .watchdog_tasks
            .0
            .lock()
            .ok()
            .is_some_and(|m| m.get(swarm_id).is_some_and(|h| !h.is_finished()));
        if !already_armed {
            self.start_watchdog_loop(swarm_id);
        }
    }

    fn stop_watchdog_loop(&self, swarm_id: &str) {
        if let Ok(mut map) = self.watchdog_tasks.0.lock()
            && let Some(h) = map.remove(swarm_id)
        {
            h.abort();
        }
    }

    fn emit_update(&self, swarm_id: &str, kind: &str, actor: &str, summary: String) {
        emit_update_with_sink(&self.stream_sink, swarm_id, kind, actor, summary);
    }
}

fn emit_update_with_sink(
    stream_sink: &RwLock<Option<StreamSink>>,
    swarm_id: &str,
    kind: &str,
    actor: &str,
    summary: String,
) {
    let sink = stream_sink.read().ok().and_then(|g| g.clone());
    if let Some(ui) = sink {
        ui(StreamEvent::SwarmUpdate {
            swarm_id: swarm_id.to_string(),
            kind: kind.to_string(),
            actor: actor.to_string(),
            summary,
        });
    }
}

fn run_watchdog_scan_at_parts(
    workspace: &Path,
    io_lock: &Mutex<()>,
    stream_sink: &RwLock<Option<StreamSink>>,
    swarm_id: &str,
    now_ms: i64,
    stale_after_ms: i64,
) -> Result<Vec<String>> {
    let threshold = stale_after_ms.max(1);
    let mut escalated = Vec::new();
    let swarm_dir = workspace.join(".arah-agent").join("swarm").join(swarm_id);
    let mpath = swarm_dir.join("manifest.json");
    let bpath = swarm_dir.join("board.jsonl");
    {
        let _io = io_lock
            .lock()
            .map_err(|_| ArahError::Orchestration("swarm io lock poisoned".into()))?;
        let mut manifest = load_manifest(&mpath)?;
        for worker in manifest.workers.values_mut() {
            if worker.status != TaskStatus::Running {
                worker.consecutive_stale_scans = 0;
                continue;
            }
            let idle_ms = now_ms.saturating_sub(worker.last_activity_ms);
            if idle_ms >= threshold {
                worker.consecutive_stale_scans = worker.consecutive_stale_scans.saturating_add(1);
                if worker.consecutive_stale_scans >= 2 {
                    escalated.push(worker.name.clone());
                }
            } else {
                worker.consecutive_stale_scans = 0;
            }
        }
        manifest.updated_at_ms = now_ms;
        save_manifest_atomic(&mpath, &manifest)?;

        for name in &escalated {
            let body = format!(
                "Watchdog escalation: worker @{name} exceeded staleness threshold ({threshold}ms) across 2 consecutive scans."
            );
            append_board_entry_locked(
                &bpath,
                swarm_id,
                "coordinator",
                SwarmEntryKind::Escalation,
                vec![name.clone()],
                &body,
                None,
                None,
                now_ms,
            )?;
        }
    }

    for name in &escalated {
        emit_update_with_sink(
            stream_sink,
            swarm_id,
            "watchdog_escalation",
            name,
            format!("Worker '{name}' flagged stale after 2 consecutive watchdog scans"),
        );
    }

    Ok(escalated)
}

/// Constructs the append-only monotonic `swarm.protocol_guard` enforcing:
/// 1. Role and privilege isolation on the `swarm` tool (no recursive spawns/merges/stops,
///    no `Author` self-verification).
/// 2. Strict read-only enforcement for `Verifier`, `Explorer`, and `Reviewer` roles
///    (blocking `write_file`, `hashline_edit`, and mutating/redirecting `shell_run` commands).
/// 3. Symlink-aware worktree path containment across `write_file`, `hashline_edit`,
///    `hashline_read`, `batch_read`, and `vfs_read`.
/// 4. SQLite exclusive file-lease enforcement on `write_file` and `hashline_edit`.
///
/// Outside a swarm worker (`current_swarm_actor() == None`), immediately returns
/// `GuardVerdict::Allow` with zero overhead.
pub fn make_swarm_protocol_guard(dag: Arc<OrchestrationDAG>) -> MonotonicGuard {
    Arc::new(move |req: &ToolCallRequest| {
        let verdict = evaluate_swarm_protocol_guard(&dag, req);
        Box::pin(async move { Ok(verdict) })
    })
}

fn evaluate_swarm_protocol_guard(dag: &OrchestrationDAG, req: &ToolCallRequest) -> GuardVerdict {
    let Some(ctx) = current_swarm_actor() else {
        return GuardVerdict::Allow;
    };

    // 0. Unconditionally block recursive subagent escape from inside ANY swarm worker (P0-1).
    if matches!(
        req.name.as_str(),
        "subagent_spawn" | "subagent_cancel" | "subagent_collect"
    ) {
        return GuardVerdict::Block(format!(
            "swarm worker '{}' ({}) cannot invoke '{}' inside a swarm; coordinate via the swarm board instead",
            ctx.actor,
            ctx.role.as_str(),
            req.name
        ));
    }

    // 1. Role & Privilege Isolation on `swarm` tool.
    if req.name == "swarm" {
        if let Some(target_sid) = req
            .arguments
            .get("swarm_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && target_sid != ctx.swarm_id
        {
            return GuardVerdict::Block(format!(
                "swarm worker '{}' cannot target a different swarm_id '{}' (pinned to '{}')",
                ctx.actor, target_sid, ctx.swarm_id
            ));
        }
        let action = req
            .arguments
            .get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        return match action.as_str() {
            "post" | "read" | "status" | "diff" => GuardVerdict::Allow,
            "verify" => {
                if !matches!(
                    ctx.role,
                    SwarmWorkerRole::Verifier
                        | SwarmWorkerRole::Reviewer
                        | SwarmWorkerRole::Coordinator
                ) {
                    return GuardVerdict::Block(format!(
                        "swarm worker '{}' ({}) cannot invoke swarm action 'verify'; only independent verifier/reviewer roles may verify",
                        ctx.actor,
                        ctx.role.as_str()
                    ));
                }
                let target = req
                    .arguments
                    .get("worker")
                    .or_else(|| req.arguments.get("worker_name"))
                    .or_else(|| req.arguments.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim);
                if target.is_some_and(|t| t.eq_ignore_ascii_case(&ctx.actor)) {
                    return GuardVerdict::Block(format!(
                        "swarm worker '{}' cannot self-verify its own artifact",
                        ctx.actor
                    ));
                }
                GuardVerdict::Allow
            }
            "init" | "spawn" | "merge" | "stop" => GuardVerdict::Block(format!(
                "swarm worker '{}' ({}) is forbidden from invoking coordinator-only swarm action '{action}'",
                ctx.actor,
                ctx.role.as_str()
            )),
            other => GuardVerdict::Block(format!(
                "swarm worker '{}' cannot invoke unsupported swarm action '{other}'",
                ctx.actor
            )),
        };
    }

    // 2. Strict Explicit Allowlist for Read-Only Workers (Verifier / Explorer / Reviewer) (P0-2).
    if ctx.read_only {
        let allowed_ro = matches!(
            req.name.as_str(),
            "vfs_read"
                | "hashline_read"
                | "batch_read"
                | "grep_search"
                | "glob_find"
                | "tool_search"
                | "tool_invoke"
                | "watchdog_status"
                | "swarm"
                | "shell_run"
        );
        if !allowed_ro {
            return GuardVerdict::Block(format!(
                "read-only swarm worker '{}' ({}) is not permitted to invoke tool '{}'",
                ctx.actor,
                ctx.role.as_str(),
                req.name
            ));
        }
        if req.name == "shell_run" {
            let cmd = req
                .arguments
                .get("command")
                .or_else(|| req.arguments.get("cmd"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if is_mutating_shell_command(cmd) {
                return GuardVerdict::Block(format!(
                    "read-only swarm worker '{}' ({}) blocked from running mutating/redirecting shell command",
                    ctx.actor,
                    ctx.role.as_str()
                ));
            }
            if let Some(bad_path) = find_shell_path_escape(cmd, &ctx.worktree_root) {
                return GuardVerdict::Block(format!(
                    "read-only swarm worker '{}' ({}) blocked from shell path escape '{bad_path}'",
                    ctx.actor,
                    ctx.role.as_str()
                ));
            }
        }
    } else if ctx.role != SwarmWorkerRole::Coordinator
        && matches!(
            req.name.as_str(),
            "goal" | "fleet_create_task" | "tape_drop" | "continual_refine"
        )
    {
        return GuardVerdict::Block(format!(
            "swarm worker '{}' ({}) cannot mutate shared coordinator state via '{}'",
            ctx.actor,
            ctx.role.as_str(),
            req.name
        ));
    }

    // 3. Worktree Containment Enforcement for path-bearing tools.
    let candidates = extract_guard_candidate_paths(&req.name, &req.arguments);
    let mut resolved_paths: Vec<PathBuf> = Vec::with_capacity(candidates.len());
    for cand in &candidates {
        match canonicalize_within_root(&ctx.worktree_root, Path::new(cand)) {
            Ok(resolved) => resolved_paths.push(resolved),
            Err(err) => {
                return GuardVerdict::Block(format!(
                    "worktree containment denied for worker '{}' on path '{cand}': {err}",
                    ctx.actor
                ));
            }
        }
    }

    // 4. File Lease Enforcement for mutating file tools.
    if matches!(req.name.as_str(), "write_file" | "hashline_edit") {
        let canon_root =
            fs::canonicalize(&ctx.worktree_root).unwrap_or_else(|_| ctx.worktree_root.clone());
        let now = current_epoch_ms();
        for resolved in &resolved_paths {
            let Ok(rel) = resolved.strip_prefix(&canon_root) else {
                return GuardVerdict::Block(format!(
                    "file lease check failed: '{}' is outside worktree root '{}'",
                    resolved.display(),
                    canon_root.display()
                ));
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            match dag.check_write_lease(&ctx.swarm_id, &ctx.actor, &rel_str, now) {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => {
                    return GuardVerdict::Block(format!(
                        "file lease violation for worker '{}': {reason}",
                        ctx.actor
                    ));
                }
                Err(err) => {
                    return GuardVerdict::Block(format!(
                        "file lease verification error for worker '{}': {err}",
                        ctx.actor
                    ));
                }
            }
        }
    }

    GuardVerdict::Allow
}

#[derive(Debug, Clone)]
struct ShellWord {
    raw: String,
    dequoted: String,
    has_var_expansion: bool,
    is_redirect_target: bool,
    is_redirect_fd: bool,
}

fn is_shell_var_start(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '_' | '{' | '(' | '@' | '*' | '?' | '!' | '#' | '-' | '$')
}

/// Quote-aware POSIX-like tokenizer splitting `input` into command segments (`;`, `|`, `&&`, `||`,
/// `&`, `(`, `)`, newlines) and shell words while tracking raw text, de-quoted text,
/// unquoted/double-quoted `$` variable or ANSI-C expansion, and `<` input redirection targets/fds.
/// Fails closed (`Err`) on unterminated quotes or dangling trailing backslashes.
fn parse_shell_segments(
    input: &str,
    split_on_lt: bool,
) -> std::result::Result<Vec<Vec<ShellWord>>, ()> {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut segments: Vec<Vec<ShellWord>> = Vec::new();
    let mut cur_seg: Vec<ShellWord> = Vec::new();
    let mut cur_raw = String::new();
    let mut cur_deq = String::new();
    let mut cur_has_var = false;
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut next_is_redirect_target = false;

    let flush_word = |in_word: &mut bool,
                      cur_raw: &mut String,
                      cur_deq: &mut String,
                      cur_has_var: &mut bool,
                      next_is_redirect_target: &mut bool,
                      is_redirect_fd: bool,
                      cur_seg: &mut Vec<ShellWord>| {
        if *in_word {
            cur_seg.push(ShellWord {
                raw: std::mem::take(cur_raw),
                dequoted: std::mem::take(cur_deq),
                has_var_expansion: *cur_has_var,
                is_redirect_target: *next_is_redirect_target && !is_redirect_fd,
                is_redirect_fd,
            });
            *cur_has_var = false;
            *in_word = false;
            if !is_redirect_fd {
                *next_is_redirect_target = false;
            }
        }
    };

    let flush_seg = |cur_seg: &mut Vec<ShellWord>,
                     segments: &mut Vec<Vec<ShellWord>>,
                     next_is_redirect_target: &mut bool| {
        *next_is_redirect_target = false;
        if !cur_seg.is_empty() {
            segments.push(std::mem::take(cur_seg));
        }
    };

    let mut i = 0;
    while i < len {
        let c = chars[i];
        if in_single {
            cur_raw.push(c);
            if c == '\'' {
                in_single = false;
            } else {
                cur_deq.push(c);
            }
            i += 1;
            continue;
        }
        if in_double {
            cur_raw.push(c);
            if c == '"' {
                in_double = false;
                i += 1;
                continue;
            }
            if c == '\\' {
                if i + 1 < len {
                    let next = chars[i + 1];
                    cur_raw.push(next);
                    cur_deq.push(next);
                    i += 2;
                    continue;
                }
                return Err(());
            }
            if c == '$' && chars.get(i + 1).is_some_and(|&nx| is_shell_var_start(nx)) {
                cur_has_var = true;
            }
            cur_deq.push(c);
            i += 1;
            continue;
        }

        // Unquoted context
        if c == '\n' || c == '\r' {
            flush_word(
                &mut in_word,
                &mut cur_raw,
                &mut cur_deq,
                &mut cur_has_var,
                &mut next_is_redirect_target,
                false,
                &mut cur_seg,
            );
            flush_seg(&mut cur_seg, &mut segments, &mut next_is_redirect_target);
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            flush_word(
                &mut in_word,
                &mut cur_raw,
                &mut cur_deq,
                &mut cur_has_var,
                &mut next_is_redirect_target,
                false,
                &mut cur_seg,
            );
            i += 1;
            continue;
        }
        if matches!(c, ';' | '|' | '&' | '(' | ')') {
            flush_word(
                &mut in_word,
                &mut cur_raw,
                &mut cur_deq,
                &mut cur_has_var,
                &mut next_is_redirect_target,
                false,
                &mut cur_seg,
            );
            flush_seg(&mut cur_seg, &mut segments, &mut next_is_redirect_target);
            if (c == '|' || c == '&') && chars.get(i + 1) == Some(&c) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if split_on_lt && c == '<' {
            let is_fd =
                in_word && !cur_raw.is_empty() && cur_raw.chars().all(|ch| ch.is_ascii_digit());
            flush_word(
                &mut in_word,
                &mut cur_raw,
                &mut cur_deq,
                &mut cur_has_var,
                &mut next_is_redirect_target,
                is_fd,
                &mut cur_seg,
            );
            while i < len && chars[i] == '<' {
                i += 1;
            }
            next_is_redirect_target = true;
            continue;
        }
        if c == '\'' {
            in_word = true;
            in_single = true;
            cur_raw.push(c);
            i += 1;
            continue;
        }
        if c == '"' {
            in_word = true;
            in_double = true;
            cur_raw.push(c);
            i += 1;
            continue;
        }
        if c == '\\' {
            in_word = true;
            cur_raw.push(c);
            if i + 1 < len {
                let next = chars[i + 1];
                cur_raw.push(next);
                cur_deq.push(next);
                i += 2;
                continue;
            }
            return Err(());
        }
        if c == '$' {
            in_word = true;
            if chars
                .get(i + 1)
                .is_some_and(|&nx| is_shell_var_start(nx) || nx == '\'' || nx == '"')
            {
                cur_has_var = true;
            }
            cur_raw.push(c);
            cur_deq.push(c);
            i += 1;
            continue;
        }

        in_word = true;
        cur_raw.push(c);
        cur_deq.push(c);
        i += 1;
    }

    if in_single || in_double {
        return Err(());
    }
    flush_word(
        &mut in_word,
        &mut cur_raw,
        &mut cur_deq,
        &mut cur_has_var,
        &mut next_is_redirect_target,
        false,
        &mut cur_seg,
    );
    flush_seg(&mut cur_seg, &mut segments, &mut next_is_redirect_target);
    Ok(segments)
}

fn is_shell_env_assignment(raw: &str) -> bool {
    let Some((lhs, _)) = raw.split_once('=') else {
        return false;
    };
    let mut chars = lhs.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Fail-closed check for shell command/wrapper token obfuscation (`\rm`, `r\m`, `r""m`, `s''h`,
/// `p\ython3`, `'r'm`, `""rm`, `$CMD`).
fn has_obfuscated_command_token(raw: &str) -> bool {
    if raw.contains('\\') || raw.contains('$') {
        return true;
    }
    if raw.contains('\'') || raw.contains('"') {
        let bytes = raw.as_bytes();
        let single_outer_pair = bytes.len() >= 2
            && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
                || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
            && !raw[1..raw.len() - 1].contains(['\'', '"']);
        if !single_outer_pair {
            return true;
        }
    }
    false
}

fn skip_until_unescaped(chars: &[char], i: &mut usize, delim: char) -> bool {
    while *i < chars.len() {
        let c = chars[*i];
        if c == '\\' {
            *i += 2;
            continue;
        }
        if c == delim {
            *i += 1;
            return true;
        }
        *i += 1;
    }
    false
}

fn skip_sed_address(chars: &[char], i: &mut usize) -> bool {
    let len = chars.len();
    if *i >= len {
        return true;
    }
    match chars[*i] {
        '0'..='9' => {
            while *i < len && chars[*i].is_ascii_digit() {
                *i += 1;
            }
            if *i < len && chars[*i] == '~' {
                *i += 1;
                if *i >= len || !chars[*i].is_ascii_digit() {
                    return false;
                }
                while *i < len && chars[*i].is_ascii_digit() {
                    *i += 1;
                }
            }
            true
        }
        '$' => {
            *i += 1;
            true
        }
        '+' => {
            *i += 1;
            if *i >= len || !chars[*i].is_ascii_digit() {
                return false;
            }
            while *i < len && chars[*i].is_ascii_digit() {
                *i += 1;
            }
            true
        }
        '/' => {
            *i += 1;
            if !skip_until_unescaped(chars, i, '/') {
                return false;
            }
            while *i < len && matches!(chars[*i], 'I' | 'M') {
                *i += 1;
            }
            true
        }
        '\\' => false,
        _ => true,
    }
}

/// Validates that a `sed` script contains ONLY simple read-only `p` or `s` commands without
/// `e`/`w`/`W` or any other executing/file-writing commands or flags.
fn is_unsafe_sed_script(script: &str) -> bool {
    let chars: Vec<char> = script.chars().collect();
    let len = chars.len();
    let mut i = 0;
    let mut saw_any_cmd = false;

    while i < len {
        while i < len && (chars[i].is_whitespace() || chars[i] == ';' || chars[i] == '\n') {
            i += 1;
        }
        if i >= len {
            break;
        }
        saw_any_cmd = true;

        if !skip_sed_address(&chars, &mut i) {
            return true;
        }
        while i < len && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        if i < len && chars[i] == ',' {
            i += 1;
            while i < len && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if !skip_sed_address(&chars, &mut i) {
                return true;
            }
            while i < len && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
        }
        if i < len && chars[i] == '!' {
            i += 1;
            while i < len && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
        }
        if i >= len {
            return true;
        }

        match chars[i] {
            'p' => {
                i += 1;
                while i < len && (chars[i] == ' ' || chars[i] == '\t') {
                    i += 1;
                }
                if i < len && chars[i] != ';' && chars[i] != '\n' {
                    return true;
                }
            }
            's' => {
                i += 1;
                if i >= len || chars[i] == '\n' || chars[i] == '\\' {
                    return true;
                }
                let delim = chars[i];
                i += 1;
                if !skip_until_unescaped(&chars, &mut i, delim) {
                    return true;
                }
                if !skip_until_unescaped(&chars, &mut i, delim) {
                    return true;
                }
                while i < len && chars[i] != ';' && chars[i] != '\n' {
                    let fl = chars[i];
                    if fl == ' ' || fl == '\t' {
                        i += 1;
                        continue;
                    }
                    if matches!(fl, 'g' | 'p' | 'i' | 'I' | 'm' | 'M' | '0'..='9') {
                        i += 1;
                    } else {
                        return true;
                    }
                }
            }
            _ => return true,
        }
    }

    !saw_any_cmd
}

/// Fail-closed validator for `sed` invocations: permits only simple read-only `-n`/`-E`/`-r`
/// (and validated `-e`/`--expression`) with `p`/`s` scripts free of `e`/`w`/`W` execution or
/// file-writing scripts/flags.
fn is_unsafe_sed_invocation(rest: &[ShellWord]) -> bool {
    let mut scripts: Vec<&str> = Vec::new();
    let mut saw_explicit_expr = false;
    let mut after_double_dash = false;
    let mut positional: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < rest.len() {
        if rest[i].is_redirect_target || rest[i].is_redirect_fd {
            i += 1;
            continue;
        }
        let a = rest[i].dequoted.as_str();
        if !after_double_dash && a == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a.starts_with('-') && a.len() > 1 {
            if a == "-e" || a == "--expression" {
                saw_explicit_expr = true;
                let Some(next) = rest.get(i + 1) else {
                    return true;
                };
                scripts.push(next.dequoted.as_str());
                i += 2;
                continue;
            }
            if let Some(expr) = a.strip_prefix("--expression=") {
                saw_explicit_expr = true;
                scripts.push(expr);
                i += 1;
                continue;
            }
            if !a.starts_with("--")
                && let Some(expr) = a.strip_prefix("-e")
            {
                saw_explicit_expr = true;
                scripts.push(expr);
                i += 1;
                continue;
            }
            if matches!(a, "--quiet" | "--silent" | "--regexp-extended") {
                i += 1;
                continue;
            }
            if !a.starts_with("--") && a[1..].chars().all(|c| matches!(c, 'n' | 'E' | 'r')) {
                i += 1;
                continue;
            }
            return true;
        }
        positional.push(a);
        i += 1;
    }

    if !saw_explicit_expr {
        let Some(&first) = positional.first() else {
            return true;
        };
        scripts.push(first);
    }

    if scripts.is_empty() {
        return true;
    }
    scripts.into_iter().any(is_unsafe_sed_script)
}

/// Detects mutating, redirecting, or arbitrary-interpreter shell commands for read-only swarm workers.
pub fn is_mutating_shell_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Reject command substitutions, backticks, and process substitutions immediately.
    if trimmed.contains("$(")
        || trimmed.contains('`')
        || trimmed.contains("<(")
        || trimmed.contains(">(")
    {
        return true;
    }

    // Strip harmless fd-to-fd duplications (e.g. `2>&1`, `1>&2`) before checking for output redirects.
    let stripped_fd = trimmed
        .replace("2>&1", " ")
        .replace("1>&2", " ")
        .replace(">&1", " ")
        .replace(">&2", " ");
    if stripped_fd.contains(">>") || stripped_fd.contains('>') {
        return true;
    }

    // Inspect each shell command segment separated by unquoted `;`, `|`, `&&`, `||`, `&`, `(`, `)`, or newlines.
    let Ok(segments) = parse_shell_segments(&stripped_fd, true) else {
        return true;
    };

    for tokens in segments {
        if tokens.is_empty() {
            continue;
        }

        // Peel leading input redirections (`</dev/null rm ...`, `0<file python3`), env assignments
        // (`FOO=bar cmd ...`), and wrapper binaries + their flags (`env`, `sudo`, `xargs`,
        // `timeout`, `nice`, `time`, `stdbuf`, `setsid`, `ionice`, `nohup`, `command`, `exec`,
        // `builtin`).
        let mut idx = 0;
        while idx < tokens.len() {
            if tokens[idx].is_redirect_target || tokens[idx].is_redirect_fd {
                idx += 1;
                continue;
            }
            let raw_tok = tokens[idx].raw.as_str();
            let deq_tok = tokens[idx].dequoted.as_str();
            if deq_tok == "{" || deq_tok == "}" || deq_tok == "!" {
                idx += 1;
                continue;
            }
            if is_shell_env_assignment(raw_tok) {
                idx += 1;
                continue;
            }
            if has_obfuscated_command_token(raw_tok) {
                return true;
            }
            let tok = deq_tok.rsplit('/').next().unwrap_or(deq_tok);
            match tok {
                "env" => {
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        // Unconditionally block `env -S` / `--split-string` anywhere in `env` args!
                        if a == "-S"
                            || a == "--split-string"
                            || a.starts_with("--split-string=")
                            || a.starts_with("-S")
                            || (a.starts_with('-')
                                && !a.starts_with("--")
                                && !a.starts_with("-u")
                                && !a.starts_with("-C")
                                && a[1..].contains('S'))
                        {
                            return true;
                        }
                        if matches!(a, "-u" | "-C" | "--unset" | "--chdir") {
                            idx += 2;
                            continue;
                        }
                        if a.starts_with('-') || a.contains('=') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                }
                "sudo" => {
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        if matches!(a, "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-U") {
                            idx += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                }
                "xargs" => {
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        if matches!(
                            a,
                            "-I" | "-L" | "-n" | "-P" | "-s" | "-d" | "-E" | "-a" | "-J" | "-R"
                        ) {
                            idx += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                }
                "timeout" => {
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        if matches!(a, "-k" | "-s" | "--kill-after" | "--signal") {
                            idx += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                    // Skip mandatory duration argument
                    if idx < tokens.len() {
                        idx += 1;
                    }
                }
                "nice" => {
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        if matches!(a, "-n" | "--adjustment") {
                            idx += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                }
                "time" => {
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        if a == "-o"
                            || a == "--output"
                            || a.starts_with("--output=")
                            || a.starts_with("-o")
                        {
                            return true;
                        }
                        if matches!(a, "-f" | "--format") {
                            idx += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                }
                "stdbuf" => {
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        if matches!(a, "-i" | "-o" | "-e" | "--input" | "--output" | "--error") {
                            idx += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                }
                "setsid" => {
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        if a.starts_with('-') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                }
                "ionice" => {
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        if matches!(
                            a,
                            "-c" | "-n" | "-p" | "-P" | "-u" | "--class" | "--classdata"
                        ) {
                            idx += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                }
                "nohup" | "command" | "exec" | "builtin" => {
                    let is_exec = tok == "exec";
                    idx += 1;
                    while idx < tokens.len() {
                        let a = tokens[idx].dequoted.as_str();
                        if a == "--" {
                            idx += 1;
                            break;
                        }
                        if is_exec && a == "-a" {
                            idx += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            idx += 1;
                            continue;
                        }
                        break;
                    }
                }
                _ => break,
            }
        }
        if idx >= tokens.len() {
            continue;
        }

        let bin_raw = tokens[idx].dequoted.as_str();
        let bin = bin_raw.rsplit('/').next().unwrap_or(bin_raw);
        let rest = &tokens[idx + 1..];

        if matches!(
            bin,
            "rm" | "rmdir"
                | "mv"
                | "cp"
                | "tee"
                | "chmod"
                | "chown"
                | "chgrp"
                | "mkdir"
                | "mktemp"
                | "touch"
                | "truncate"
                | "dd"
                | "install"
                | "ln"
                | "unlink"
                | "shred"
                | "patch"
                | "eval"
                | "source"
                | "."
                | "python"
                | "python3"
                | "ruby"
                | "node"
                | "deno"
                | "bun"
                | "perl"
                | "php"
                | "lua"
                | "bash"
                | "sh"
                | "zsh"
                | "dash"
                | "ksh"
                | "csh"
                | "tcsh"
                | "fish"
                | "ash"
                | "ed"
                | "ex"
                | "wget"
                | "tar"
                | "unzip"
                | "zip"
                | "rsync"
                | "scp"
                | "sqlite3"
        ) || bin.starts_with("python3.")
            || bin.starts_with("python2")
        {
            return true;
        }

        if bin == "curl"
            && rest.iter().any(|w| {
                let a = w.dequoted.as_str();
                matches!(
                    a,
                    "-o" | "-O"
                        | "-X"
                        | "-d"
                        | "--data"
                        | "--output"
                        | "--remote-name"
                        | "--request"
                        | "-T"
                        | "--upload-file"
                        | "-F"
                        | "--form"
                ) || a.starts_with("-o")
                    || a.starts_with("-O")
                    || a.starts_with("-X")
                    || a.starts_with("-d")
                    || a.starts_with("--data")
                    || a.starts_with("--output=")
                    || a.starts_with("--request=")
            })
        {
            return true;
        }

        if matches!(bin, "awk" | "gawk" | "mawk" | "nawk")
            && rest.iter().any(|w| {
                let a = w.dequoted.as_str();
                a == "-i"
                    || a.starts_with("-i")
                    || a.starts_with("--include")
                    || a == "-l"
                    || a.starts_with("-l")
                    || a.starts_with("--load")
                    || a == "-f"
                    || a.starts_with("-f")
                    || a.starts_with("--file")
                    || a.contains("system")
                    || a.contains("getline")
                    || a.contains('|')
                    || a.contains('>')
            })
        {
            return true;
        }

        if bin == "find"
            && rest.iter().any(|w| {
                matches!(
                    w.dequoted.as_str(),
                    "-delete"
                        | "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                )
            })
        {
            return true;
        }

        if bin == "sed" && is_unsafe_sed_invocation(rest) {
            return true;
        }

        if bin == "git" {
            // Unconditionally block `git -c` / `--config-env` / `--exec-path` anywhere in `git` args
            // (prevents arbitrary command execution via `core.pager`, `diff.external`, `core.fsmonitor`, etc.).
            if rest.iter().any(|w| {
                let a = w.dequoted.as_str();
                a == "-c"
                    || (a.starts_with("-c") && !a.starts_with("--"))
                    || a == "--config-env"
                    || a.starts_with("--config-env=")
                    || a == "--exec-path"
                    || a.starts_with("--exec-path=")
            }) {
                return true;
            }
            // Skip global git options like `-C <dir>`, `--git-dir=...`.
            let mut g = 0;
            while g < rest.len() {
                let a = rest[g].dequoted.as_str();
                if matches!(a, "-C" | "--git-dir" | "--work-tree" | "--namespace") {
                    g += 2;
                    continue;
                }
                if a.starts_with('-') {
                    g += 1;
                    continue;
                }
                break;
            }
            if let Some(sub) = rest.get(g).map(|w| w.dequoted.as_str())
                && matches!(
                    sub,
                    "config"
                        | "tag"
                        | "branch"
                        | "commit"
                        | "checkout"
                        | "switch"
                        | "restore"
                        | "reset"
                        | "apply"
                        | "am"
                        | "merge"
                        | "rebase"
                        | "cherry-pick"
                        | "clean"
                        | "rm"
                        | "mv"
                        | "add"
                        | "stash"
                        | "push"
                        | "pull"
                        | "fetch"
                        | "init"
                        | "worktree"
                )
            {
                return true;
            }
        }
    }

    false
}

/// Rejects `..` path traversal tokens, tilde (`~`) expansions, `$` env-var path expansions,
/// bare `cd`/`pushd` escapes, `<` input redirections to outside paths, and absolute paths
/// outside `worktree_root` inside read-only worker `shell_run` commands.
fn find_shell_path_escape(cmd: &str, worktree_root: &Path) -> Option<String> {
    let Ok(segments) = parse_shell_segments(cmd, true) else {
        return Some("<unterminated-quote>".to_string());
    };

    for seg in segments {
        // Check for bare `cd` / `pushd` (jumps to $HOME / $OLDPWD / dir stack) or escaping target.
        let mut cmd_idx = 0;
        while cmd_idx < seg.len() {
            if seg[cmd_idx].is_redirect_target || seg[cmd_idx].is_redirect_fd {
                cmd_idx += 1;
                continue;
            }
            let deq = seg[cmd_idx].dequoted.as_str();
            if matches!(deq, "{" | "}" | "!" | "builtin" | "command")
                || is_shell_env_assignment(&seg[cmd_idx].raw)
            {
                cmd_idx += 1;
                continue;
            }
            break;
        }
        if let Some(cmd_word) = seg.get(cmd_idx) {
            let cmd_bin = cmd_word
                .dequoted
                .rsplit('/')
                .next()
                .unwrap_or(cmd_word.dequoted.as_str());
            if matches!(cmd_bin, "cd" | "pushd") {
                let mut arg_idx = cmd_idx + 1;
                while arg_idx < seg.len() {
                    let a = seg[arg_idx].dequoted.as_str();
                    if a == "--" {
                        arg_idx += 1;
                        break;
                    }
                    if matches!(a, "-L" | "-P" | "-e" | "-@" | "-n") {
                        arg_idx += 1;
                        continue;
                    }
                    break;
                }
                let Some(target_word) = seg.get(arg_idx) else {
                    return Some(cmd_bin.to_string());
                };
                let target = target_word.dequoted.as_str();
                if target.is_empty()
                    || target == "-"
                    || target.starts_with('+')
                    || target.starts_with('-')
                {
                    return Some(format!("{cmd_bin} {target}"));
                }
                if target_word.has_var_expansion
                    || target.starts_with('~')
                    || target.split('/').any(|s| s == "..")
                    || canonicalize_within_root(worktree_root, Path::new(target)).is_err()
                {
                    return Some(target.to_string());
                }
            }
        }

        for word in &seg {
            if word.has_var_expansion {
                return Some(word.raw.clone());
            }
            let full = word.dequoted.as_str();
            if full.is_empty() {
                continue;
            }
            // Check both the full de-quoted token and the RHS of `--flag=/abs/path` or `VAR=../secret`
            let candidates: [&str; 2] = match full.split_once('=') {
                Some((_, rhs)) => [full, rhs],
                None => [full, ""],
            };
            for cand in candidates {
                let c = cand.trim_start_matches('<');
                if c.is_empty() {
                    continue;
                }
                if c.starts_with('~') || c.split('/').any(|seg_part| seg_part == "..") {
                    return Some(c.to_string());
                }
                if c.starts_with('/')
                    && c != "/dev/null"
                    && canonicalize_within_root(worktree_root, Path::new(c)).is_err()
                {
                    return Some(c.to_string());
                }
            }
        }
    }
    None
}

fn extract_glob_base_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.contains(['*', '?', '[']) {
        return trimmed.to_string();
    }
    let is_abs = trimmed.starts_with('/');
    let mut prefix: Vec<&str> = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg.contains(['*', '?', '[']) {
            break;
        }
        prefix.push(seg);
    }
    if prefix.is_empty() {
        if is_abs {
            "/".to_string()
        } else {
            ".".to_string()
        }
    } else if is_abs {
        format!("/{}", prefix.join("/"))
    } else {
        prefix.join("/")
    }
}

fn extract_guard_candidate_paths(tool_name: &str, args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match tool_name {
        "write_file" | "hashline_edit" | "hashline_read" => {
            if let Some(p) = args
                .get("path")
                .or_else(|| args.get("file_path"))
                .and_then(Value::as_str)
            {
                out.push(p.to_string());
            }
        }
        "batch_read" => {
            for key in ["requests", "paths", "files"] {
                if let Some(arr) = args.get(key).and_then(Value::as_array) {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            out.push(s.to_string());
                        } else if let Some(s) = item
                            .get("path")
                            .or_else(|| item.get("file_path"))
                            .and_then(Value::as_str)
                        {
                            out.push(s.to_string());
                        } else if let Some(uri) = item.get("uri").and_then(Value::as_str) {
                            if let Some((scheme, rest)) = uri.split_once("://") {
                                if scheme.eq_ignore_ascii_case("file") {
                                    out.push(rest.to_string());
                                }
                            } else {
                                out.push(uri.to_string());
                            }
                        }
                    }
                }
            }
        }
        "vfs_read" => {
            if let Some(uri) = args
                .get("uri")
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
            {
                if let Some((scheme, rest)) = uri.split_once("://") {
                    if scheme.eq_ignore_ascii_case("file") {
                        out.push(rest.to_string());
                    }
                } else {
                    out.push(uri.to_string());
                }
            }
        }
        "grep_search" | "glob_find" => {
            for key in ["subdir", "path"] {
                if let Some(p) = args.get(key).and_then(Value::as_str)
                    && !p.trim().is_empty()
                {
                    out.push(extract_glob_base_dir(p));
                }
            }
            if tool_name == "glob_find"
                && let Some(pat) = args.get("pattern").and_then(Value::as_str)
                && (pat.trim().starts_with('/') || pat.contains(".."))
            {
                out.push(extract_glob_base_dir(pat));
            }
        }
        "shell_run" => {
            if let Some(cwd) = args
                .get("cwd")
                .or_else(|| args.get("working_dir"))
                .or_else(|| args.get("workdir"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(cwd.to_string());
            }
        }
        _ => {}
    }
    out
}

fn format_worker_system_brief(
    swarm_id: &str,
    name: &str,
    role: SwarmWorkerRole,
    isolation: IsolationMode,
    worktree_root: &Path,
    leased_paths: &[String],
) -> String {
    let iso_label = match isolation {
        IsolationMode::GitWorktree => "git_worktree",
        IsolationMode::SharedWorkspaceWithLeases => "shared_workspace_with_leases",
    };
    let leases = if leased_paths.is_empty() {
        "none (unscoped)".to_string()
    } else {
        leased_paths.join(", ")
    };
    let role_contract = if role.is_read_only() {
        "You are a READ-ONLY worker. Inspect files, run read-only verification/tests, and post factual results. Do NOT modify files or run mutating shell commands."
    } else {
        "You are an AUTHOR worker. Make focused edits only inside your assigned worktree and leased paths. Never self-verify or attempt to merge; an independent verifier will audit your diff."
    };
    format!(
        "SWARM WORKER BRIEF:\n\
         - swarm_id: {swarm_id}\n\
         - actor: {name}\n\
         - role: {}\n\
         - isolation: {iso_label}\n\
         - worktree_root: {}\n\
         - leased_paths: {leases}\n\
         - contract: {role_contract}\n\
         - coordination: Use `swarm` with action=\"post\" (or \"read\"/\"status\"/\"diff\") to share concise updates on the swarm board. Do NOT call action=\"init\"/\"spawn\"/\"merge\"/\"stop\" and NEVER broadcast @all.",
        role.as_str(),
        worktree_root.display()
    )
}

fn render_swarm_anchor_from_parts(
    manifest: &SwarmManifest,
    recent_board: &[SwarmBoardEntry],
    spent_cost_usd: f64,
) -> String {
    let budget_str = if manifest.max_cost_usd > 0.0 {
        format!("${spent_cost_usd:.4}/${:.4}", manifest.max_cost_usd)
    } else {
        format!("${spent_cost_usd:.4}/unlimited")
    };
    let mut lines = vec![format!(
        "<active_swarm id=\"{}\" status=\"{}\" budget=\"{budget_str}\">",
        manifest.swarm_id, manifest.status
    )];
    lines.push(format!("Goal: {}", truncate_summary(&manifest.goal, 200)));
    if manifest.workers.is_empty() {
        lines.push("Workers: none".to_string());
    } else {
        lines.push("Workers:".to_string());
        for w in manifest.workers.values() {
            let files_n = w
                .receipt
                .as_ref()
                .map(|r| r.files_changed.len())
                .unwrap_or(0);
            lines.push(format!(
                "- {} ({}, status={}, verified={}, merged={}, files={files_n})",
                w.name,
                w.role.as_str(),
                w.status.as_str(),
                w.verified,
                w.merged
            ));
        }
    }

    let unverified: Vec<&str> = manifest
        .workers
        .values()
        .filter(|w| w.status == TaskStatus::FinishedUnverified)
        .map(|w| w.name.as_str())
        .collect();
    if !unverified.is_empty() {
        lines.push(format!(
            "Unverified artifacts awaiting independent verification: {}",
            unverified.join(", ")
        ));
    }

    let key_decisions: Vec<&SwarmBoardEntry> = recent_board
        .iter()
        .rev()
        .filter(|e| {
            matches!(
                e.kind,
                SwarmEntryKind::Decision
                    | SwarmEntryKind::Escalation
                    | SwarmEntryKind::VerificationReceipt
            )
        })
        .take(3)
        .collect();
    if !key_decisions.is_empty() {
        lines.push("Recent decisions/receipts:".to_string());
        for d in key_decisions.into_iter().rev() {
            lines.push(format!(
                "- [#{} {} by {}] {}",
                d.seq,
                d.kind.as_str(),
                d.author,
                truncate_summary(&d.body, 140)
            ));
        }
    }
    lines.push("</active_swarm>".to_string());
    lines.join("\n")
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn truncate_summary(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn write_file_atomic_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| ArahError::Orchestration("atomic write path has no parent".into()))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".swarm_{}.tmp", Uuid::new_v4().simple()));
    {
        let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn save_manifest_atomic(path: &Path, manifest: &SwarmManifest) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(manifest)?;
    write_file_atomic_synced(path, &bytes)
}

fn load_manifest(path: &Path) -> Result<SwarmManifest> {
    let raw = fs::read_to_string(path).map_err(|e| {
        ArahError::Orchestration(format!(
            "failed to read swarm manifest '{}': {e}",
            path.display()
        ))
    })?;
    serde_json::from_str(&raw).map_err(|e| {
        ArahError::Orchestration(format!("corrupt swarm manifest '{}': {e}", path.display()))
    })
}

fn active_pointer_path(workspace: &Path) -> PathBuf {
    workspace
        .join(".arah-agent")
        .join("swarm")
        .join("active.txt")
}

fn read_active_swarm_id(workspace: &Path) -> Option<String> {
    let path = active_pointer_path(workspace);
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn write_active_swarm_id(workspace: &Path, swarm_id: &str) -> Result<()> {
    write_file_atomic_synced(&active_pointer_path(workspace), swarm_id.as_bytes())
}

fn load_receipts_map(path: &Path) -> Result<BTreeMap<String, Value>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

fn save_receipts_map(path: &Path, map: &BTreeMap<String, Value>) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(map)?;
    write_file_atomic_synced(path, &bytes)
}

/// Reads all valid entries from `board.jsonl`, gracefully skipping a crash-truncated final line.
fn read_board_entries_from_path(path: &Path) -> Result<Vec<SwarmBoardEntry>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read(path)?;
    let non_empty: Vec<&[u8]> = raw
        .split(|&b| b == b'\n')
        .filter(|line| !line.iter().all(|b| b.is_ascii_whitespace()))
        .collect();
    let total = non_empty.len();
    let mut out = Vec::with_capacity(total);
    for (idx, line) in non_empty.into_iter().enumerate() {
        match serde_json::from_slice::<SwarmBoardEntry>(line) {
            Ok(entry) => out.push(entry),
            Err(err) => {
                if idx + 1 == total {
                    // Gracefully skip truncated tail line produced by a sudden crash.
                    break;
                }
                return Err(ArahError::Orchestration(format!(
                    "corrupt board.jsonl line {}: {err}",
                    idx + 1
                )));
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn append_board_entry_locked(
    board_path: &Path,
    swarm_id: &str,
    author: &str,
    kind: SwarmEntryKind,
    mentions: Vec<String>,
    body: &str,
    artifact_receipt: Option<SwarmArtifactReceipt>,
    request_id: Option<String>,
    timestamp_ms: i64,
) -> Result<SwarmBoardEntry> {
    let existing = read_board_entries_from_path(board_path)?;
    let next_seq = existing
        .last()
        .map(|e| e.seq.saturating_add(1))
        .unwrap_or(1);
    let entry = SwarmBoardEntry {
        seq: next_seq,
        id: format!("msg_{}", &Uuid::new_v4().simple().to_string()[..12]),
        swarm_id: swarm_id.to_string(),
        timestamp_ms,
        author: author.to_string(),
        kind,
        mentions,
        body: body.to_string(),
        artifact_receipt,
        request_id,
    };
    append_prepared_board_entry_locked(board_path, &entry)?;
    Ok(entry)
}

fn append_prepared_board_entry_locked(board_path: &Path, entry: &SwarmBoardEntry) -> Result<()> {
    if let Some(parent) = board_path.parent() {
        fs::create_dir_all(parent)?;
    }

    // Heal any truncated trailing line left by a previous crash before appending so
    // the new JSONL frame starts cleanly on its own line.
    if board_path.exists() {
        let raw = fs::read(board_path)?;
        if !raw.is_empty() {
            let last_nl = raw.iter().rposition(|&b| b == b'\n');
            let tail = match last_nl {
                Some(pos) => &raw[pos + 1..],
                None => raw.as_slice(),
            };
            let tail_has_content = !tail.iter().all(|b| b.is_ascii_whitespace());
            if tail_has_content && serde_json::from_slice::<SwarmBoardEntry>(tail).is_err() {
                let valid_len = last_nl.map(|pos| pos + 1).unwrap_or(0) as u64;
                let file = OpenOptions::new().write(true).open(board_path)?;
                file.set_len(valid_len)?;
                file.sync_data()?;
            } else if !raw.ends_with(b"\n") {
                let mut file = OpenOptions::new().append(true).open(board_path)?;
                file.write_all(b"\n")?;
                file.sync_data()?;
            }
        }
    }

    let mut line = serde_json::to_vec(entry)?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(board_path)?;
    file.write_all(&line)?;
    file.sync_data()?;
    Ok(())
}

/// Helper to build a JSON-serializable summary of a [`SwarmStatusSnapshot`] for tool outputs.
pub fn status_snapshot_to_json(snap: &SwarmStatusSnapshot) -> Value {
    serde_json::to_value(snap).unwrap_or_else(|_| json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::process::Command;

    use arah_config::Config;
    use arah_runtime::scrubbed_git_command;
    use tempfile::TempDir;

    use crate::edit::HashlineEditor;
    use crate::pipeline::{ToolExecutionPipeline, ToolSpec};
    use crate::providers::{MockProvider, ModelResponse, TokenUsage};
    use crate::ttsr::TtsrEngine;
    use crate::vfs::InternalVFS;

    fn run_git(cwd: &Path, args: &[&str]) {
        let mut cmd: Command = scrubbed_git_command(cwd);
        cmd.args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com");
        let out = cmd.output().expect("git invocation failed");
        assert!(
            out.status.success(),
            "git {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_dirty_git_repo() -> TempDir {
        let tmp = TempDir::new().expect("tempdir");
        run_git(tmp.path(), &["init"]);
        fs::write(tmp.path().join("lib.rs"), "pub fn value() -> i32 { 1 }\n").unwrap();
        fs::write(tmp.path().join("notes.txt"), "initial note\n").unwrap();
        run_git(tmp.path(), &["add", "."]);
        run_git(tmp.path(), &["commit", "-m", "initial commit"]);
        // Create uncommitted user dirty edits that MUST survive the entire swarm lifecycle!
        fs::write(
            tmp.path().join("notes.txt"),
            "user dirty uncommitted note\n",
        )
        .unwrap();
        fs::write(tmp.path().join("user_scratch.txt"), "untracked user wip\n").unwrap();
        tmp
    }

    struct TestSwarmHarness {
        coord: SwarmCoordinator,
        dag: Arc<OrchestrationDAG>,
        pipe: Arc<ToolExecutionPipeline>,
        vfs: Arc<InternalVFS>,
        events: Arc<Mutex<Vec<StreamEvent>>>,
    }

    fn make_harness(ws: &Path) -> TestSwarmHarness {
        let dag = Arc::new(OrchestrationDAG::open(ws.join(".arah-agent/dag.db")).unwrap());
        let pipe = Arc::new(ToolExecutionPipeline::new(None));
        let editor = Arc::new(Mutex::new(HashlineEditor::new(ws).unwrap()));
        let tape = Arc::new(RwLock::new(TapeStore::new(
            ws.join(".arah-agent/blobs"),
            64 * 1024,
        )));
        let vfs = Arc::new(InternalVFS::new(ws, Arc::clone(&tape)));

        pipe.add_monotonic_guard(
            "swarm.protocol_guard",
            make_swarm_protocol_guard(Arc::clone(&dag)),
        )
        .unwrap();

        let ed_write = Arc::clone(&editor);
        pipe.register_tool(
            ToolSpec {
                name: "write_file".into(),
                description: "write workspace file".into(),
                parameters: json!({"type": "object"}),
                concurrency_safe: false,
                owner_plugin: "core".into(),
            },
            Arc::new(move |args| {
                let ed = Arc::clone(&ed_write);
                Box::pin(async move {
                    let path = args["path"].as_str().unwrap_or_default().to_string();
                    let content = args["content"].as_str().unwrap_or_default().to_string();
                    let outcome = ed
                        .lock()
                        .unwrap()
                        .write_file_atomic(&path, &content, true)?;
                    Ok(serde_json::to_value(outcome)?)
                })
            }),
        )
        .unwrap();

        let ed_edit = Arc::clone(&editor);
        pipe.register_tool(
            ToolSpec {
                name: "hashline_edit".into(),
                description: "edit workspace file".into(),
                parameters: json!({"type": "object"}),
                concurrency_safe: false,
                owner_plugin: "core".into(),
            },
            Arc::new(move |args| {
                let ed = Arc::clone(&ed_edit);
                Box::pin(async move {
                    let path = args["path"].as_str().unwrap_or_default().to_string();
                    let _ = ed.lock().unwrap().read_tagged(&path, None, None)?;
                    Ok(json!({"ok": true}))
                })
            }),
        )
        .unwrap();

        let vfs_c = Arc::clone(&vfs);
        pipe.register_tool(
            ToolSpec {
                name: "vfs_read".into(),
                description: "read vfs uri".into(),
                parameters: json!({"type": "object"}),
                concurrency_safe: true,
                owner_plugin: "core".into(),
            },
            Arc::new(move |args| {
                let vfs = Arc::clone(&vfs_c);
                Box::pin(async move {
                    let uri = args["uri"].as_str().unwrap_or_default().to_string();
                    let text = vfs.read(&uri).await?;
                    Ok(json!({"content": text}))
                })
            }),
        )
        .unwrap();

        pipe.register_tool(
            ToolSpec {
                name: "shell_run".into(),
                description: "run shell command".into(),
                parameters: json!({"type": "object"}),
                concurrency_safe: false,
                owner_plugin: "core".into(),
            },
            Arc::new(|args| Box::pin(async move { Ok(json!({"cmd": args["command"]})) })),
        )
        .unwrap();

        pipe.register_tool(
            ToolSpec {
                name: "swarm".into(),
                description: "swarm coordination".into(),
                parameters: json!({"type": "object"}),
                concurrency_safe: false,
                owner_plugin: "core".into(),
            },
            Arc::new(|args| Box::pin(async move { Ok(json!({"action": args["action"]})) })),
        )
        .unwrap();

        let ttsr = Arc::new(RwLock::new(TtsrEngine::new()));
        let subagents = Arc::new(
            SubagentSupervisor::new(
                Config::default(),
                ws.join(".arah-agent/sessions"),
                Arc::clone(&pipe),
                Arc::clone(&tape),
                ttsr,
                None,
            )
            .with_workspace(ws),
        );

        let events = Arc::new(Mutex::new(Vec::<StreamEvent>::new()));
        let ev_c = Arc::clone(&events);
        let sink: StreamSink = Arc::new(move |ev| {
            ev_c.lock().unwrap().push(ev);
        });
        let sink_slot = Arc::new(RwLock::new(Some(sink)));

        let coord = SwarmCoordinator::new(ws, Arc::clone(&dag), subagents, tape, sink_slot);
        TestSwarmHarness {
            coord,
            dag,
            pipe,
            vfs,
            events,
        }
    }

    #[tokio::test]
    async fn swarm_full_proof_carrying_lifecycle_in_dirty_git_repo() {
        let repo = init_dirty_git_repo();
        let TestSwarmHarness {
            coord,
            dag,
            vfs,
            events,
            ..
        } = make_harness(repo.path());

        // 1. Initialize swarm preserving dirty user checkout via zero-mutation baseWip snapshot.
        let manifest = coord
            .init_swarm(
                "Implement feature module safely",
                true,
                Some(4),
                Some(5.0),
                Some("req_init_1"),
            )
            .await
            .unwrap();
        let snap = manifest
            .base_snapshot
            .as_ref()
            .expect("git baseWip snapshot");
        assert!(snap.had_dirty_changes);
        assert_ne!(snap.head_sha, snap.wip_commit_sha);
        assert_eq!(
            coord.active_swarm_id().as_deref(),
            Some(manifest.swarm_id.as_str())
        );

        // 2. Spawn Author worker with mock LLM that writes `feature.rs` inside its isolated worktree.
        let author_provider = Arc::new(MockProvider::new(vec![
            ModelResponse {
                content: String::new(),
                tool_calls: vec![ToolCallRequest {
                    call_id: "call_w1".into(),
                    name: "write_file".into(),
                    arguments: json!({
                        "path": "feature.rs",
                        "content": "pub fn answer() -> i32 { 42 }\n"
                    }),
                }],
                finish_reason: "tool_calls".into(),
                reasoning_content: None,
                thinking_signature: None,
                usage: TokenUsage::default(),
            },
            ModelResponse::text_only("Implemented feature.rs in isolated worktree."),
        ]));

        let worker = coord
            .spawn_worker(
                Some(&manifest.swarm_id),
                "author-1",
                SwarmWorkerRole::Author,
                "Create feature.rs returning 42.",
                vec!["feature.rs".into()],
                author_provider,
                Some(6),
                Some(30.0),
                Some("req_spawn_1"),
            )
            .await
            .unwrap();
        assert_eq!(worker.isolation, IsolationMode::GitWorktree);
        assert!(worker.worktree_root.exists());

        // 3. Wait for Author completion -> receipt computed & status lands strictly in FinishedUnverified!
        let waited = coord
            .wait_workers(
                Some(&manifest.swarm_id),
                Some(vec!["author-1".into()]),
                30.0,
                false,
            )
            .await
            .unwrap();
        assert!(!waited.timed_out);
        assert_eq!(waited.workers.len(), 1);
        let done_author = &waited.workers[0];
        assert_eq!(done_author.status, TaskStatus::FinishedUnverified);
        assert!(!done_author.verified);
        let receipt = done_author.receipt.as_ref().expect("host artifact receipt");
        assert_eq!(receipt.files_changed, vec!["feature.rs".to_string()]);
        assert_eq!(receipt.insertions, 1);
        assert!(receipt.diff_sha256.is_some());
        assert!(receipt.tape_uid.is_some());

        // Verify DAG task is in FinishedUnverified (NEVER directly Done!).
        let dag_task = dag.get_task(&done_author.task_id).unwrap().unwrap();
        assert_eq!(dag_task.status, TaskStatus::FinishedUnverified);

        // Verify main checkout does NOT have feature.rs yet, and user dirty files are untouched!
        assert!(!repo.path().join("feature.rs").exists());
        assert_eq!(
            fs::read_to_string(repo.path().join("notes.txt")).unwrap(),
            "user dirty uncommitted note\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("user_scratch.txt")).unwrap(),
            "untracked user wip\n"
        );

        // Verify task-local VFS scoping reads feature.rs inside author worktree and rejects main escape!
        let vfs_ok = scope_swarm_execution(
            Some(worker.worktree_root.clone()),
            None,
            vfs.read("file://feature.rs"),
        )
        .await
        .unwrap();
        assert!(vfs_ok.contains("42"));
        let vfs_escape = scope_swarm_execution(
            Some(worker.worktree_root.clone()),
            None,
            vfs.read("file://../../../../notes.txt"),
        )
        .await;
        assert!(vfs_escape.is_err());

        // 4. Proof-Carrying Merge Gate BLOCKS unverified author!
        let blocked_merge = coord
            .merge_worker(Some(&manifest.swarm_id), "author-1", false, None)
            .await;
        assert!(blocked_merge.is_err());
        assert!(
            blocked_merge
                .unwrap_err()
                .to_string()
                .contains("proof-carrying merge gate blocked")
        );

        // 5. Self-verification is REJECTED!
        let self_verify = coord
            .record_verification(
                Some(&manifest.swarm_id),
                "author-1",
                "author-1",
                true,
                "looks good to me",
            )
            .await;
        assert!(self_verify.is_err());
        assert!(
            self_verify
                .unwrap_err()
                .to_string()
                .contains("self-verification denied")
        );

        // 6. Independent verifier records passing verification receipt!
        let verified_receipt = coord
            .record_verification(
                Some(&manifest.swarm_id),
                "author-1",
                "verifier-1",
                true,
                "Verified feature.rs returns 42 and diff matches spec.",
            )
            .await
            .unwrap();
        assert_eq!(verified_receipt.verified_by.as_deref(), Some("verifier-1"));
        assert_eq!(verified_receipt.verified_passed, Some(true));
        let dag_task_after = dag.get_task(&done_author.task_id).unwrap().unwrap();
        assert_eq!(dag_task_after.status, TaskStatus::Done);

        // 7. Verified merge succeeds cleanly stashlessly!
        let merged = coord
            .merge_worker(
                Some(&manifest.swarm_id),
                "author-1",
                false,
                Some("req_merge_1"),
            )
            .await
            .unwrap();
        match &merged {
            MergeOutcome::Merged {
                files_changed,
                insertions,
                ..
            } => {
                assert_eq!(files_changed, &vec!["feature.rs".to_string()]);
                assert_eq!(*insertions, 1);
            }
            other => panic!("expected Merged outcome, got {other:?}"),
        }

        // Retrying merge_worker with the same request_id replays exact original MergeOutcome!
        let merged_replay = coord
            .merge_worker(
                Some(&manifest.swarm_id),
                "author-1",
                false,
                Some("req_merge_1"),
            )
            .await
            .unwrap();
        assert_eq!(merged, merged_replay);

        // Main checkout now has feature.rs AND user's dirty files remain completely untouched!
        assert_eq!(
            fs::read_to_string(repo.path().join("feature.rs")).unwrap(),
            "pub fn answer() -> i32 { 42 }\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("notes.txt")).unwrap(),
            "user dirty uncommitted note\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("user_scratch.txt")).unwrap(),
            "untracked user wip\n"
        );

        // Tampering with author worktree after verification is caught by diff_sha256 drift gate!
        fs::write(
            worker.worktree_root.join("feature.rs"),
            "pub fn answer() -> i32 { 999 }\n",
        )
        .unwrap();
        let drift_blocked = coord
            .merge_worker(Some(&manifest.swarm_id), "author-1", false, None)
            .await;
        assert!(drift_blocked.is_err());
        assert!(
            drift_blocked
                .unwrap_err()
                .to_string()
                .contains("diff_sha256 drifted")
        );

        // Independent read-only Verifier mentioning `@author-1` attaches read-only to author-1's worktree!
        let verifier_provider = Arc::new(MockProvider::new(vec![
            ModelResponse {
                content: String::new(),
                tool_calls: vec![ToolCallRequest {
                    call_id: "call_vr".into(),
                    name: "vfs_read".into(),
                    arguments: json!({"uri": "file://feature.rs"}),
                }],
                finish_reason: "tool_calls".into(),
                reasoning_content: None,
                thinking_signature: None,
                usage: TokenUsage::default(),
            },
            ModelResponse::text_only("Read feature.rs from author-1 worktree."),
        ]));
        let verifier = coord
            .spawn_worker(
                Some(&manifest.swarm_id),
                "verifier-1",
                SwarmWorkerRole::Verifier,
                "Audit changes from @author-1.",
                vec![],
                verifier_provider,
                Some(4),
                Some(30.0),
                None,
            )
            .await
            .unwrap();
        assert_eq!(verifier.worktree_root, worker.worktree_root);
        assert!(verifier.branch_name.is_none());
        let v_wait = coord
            .wait_workers(
                Some(&manifest.swarm_id),
                Some(vec!["verifier-1".into()]),
                30.0,
                false,
            )
            .await
            .unwrap();
        assert_eq!(v_wait.workers[0].status, TaskStatus::Done);

        // Active swarm anchor renders compact summary before stop.
        let anchor = coord
            .render_active_swarm_anchor()
            .expect("active swarm anchor");
        assert!(anchor.contains("<active_swarm"));
        assert!(anchor.contains("author-1"));
        assert!(anchor.contains("verified=true"));

        // 8. Stop swarm cleans up worktree cleanly!
        let stopped = coord
            .stop_swarm(Some(&manifest.swarm_id), true, true)
            .await
            .unwrap();
        assert_eq!(stopped.manifest.status, "stopped");
        assert!(stopped.active_leases.is_empty());
        assert!(!worker.worktree_root.exists());
        assert!(coord.render_active_swarm_anchor().is_none());

        // StreamEvent::SwarmUpdate was emitted throughout lifecycle.
        let evs = events.lock().unwrap();
        assert!(
            evs.iter()
                .any(|e| matches!(e, StreamEvent::SwarmUpdate { kind, .. } if kind == "merged"))
        );
    }

    #[tokio::test]
    async fn swarm_protocol_guard_enforces_security_matrix() {
        let tmp = TempDir::new().unwrap();
        let wt_a = tmp.path().join("wt_a");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&wt_a).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(wt_a.join("owned.rs"), "fn a() {}\n").unwrap();
        fs::write(wt_a.join("other.rs"), "fn b() {}\n").unwrap();
        fs::write(outside.join("secret.txt"), "top secret\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret.txt"), wt_a.join("escape_link.txt"))
            .unwrap();

        let TestSwarmHarness { dag, pipe, .. } = make_harness(tmp.path());
        let now = current_epoch_ms();
        dag.acquire_file_leases(
            "sw_sec",
            "author-a",
            &["owned.rs".into()],
            LeaseMode::Exclusive,
            now,
            DEFAULT_LEASE_TTL_MS,
        )
        .unwrap()
        .unwrap();
        dag.acquire_file_leases(
            "sw_sec",
            "author-b",
            &["other.rs".into()],
            LeaseMode::Exclusive,
            now,
            DEFAULT_LEASE_TTL_MS,
        )
        .unwrap()
        .unwrap();

        let snap = pipe.snapshot();

        // 1. Root agent (no SwarmActorContext) is unconditionally allowed.
        let root_res = pipe
            .execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "r1".into(),
                    name: "swarm".into(),
                    arguments: json!({"action": "spawn"}),
                },
            )
            .await;
        assert!(root_res.ok, "root agent must be allowed: {:?}", root_res);

        // 2. Author worker context:
        let author_ctx = SwarmActorContext {
            swarm_id: "sw_sec".into(),
            actor: "author-a".into(),
            role: SwarmWorkerRole::Author,
            read_only: false,
            worktree_root: wt_a.clone(),
            isolation: IsolationMode::GitWorktree,
        };

        // Blocks coordinator-only actions: init, spawn, merge, stop, and Author self-verify.
        for forbidden in ["init", "spawn", "merge", "stop", "verify"] {
            let res = scope_swarm_execution(
                Some(wt_a.clone()),
                Some(author_ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: format!("a_{forbidden}"),
                        name: "swarm".into(),
                        arguments: json!({"action": forbidden}),
                    },
                ),
            )
            .await;
            assert!(!res.ok, "author should be blocked from swarm '{forbidden}'");
            assert_eq!(res.blocked_by.as_deref(), Some("swarm.protocol_guard"));
        }

        // Allows board post/read/status/diff.
        for allowed in ["post", "read", "status", "diff"] {
            let res = scope_swarm_execution(
                Some(wt_a.clone()),
                Some(author_ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: format!("a_ok_{allowed}"),
                        name: "swarm".into(),
                        arguments: json!({"action": allowed}),
                    },
                ),
            )
            .await;
            assert!(res.ok, "author should be allowed swarm '{allowed}'");
        }

        // Blocks path traversal and symlink escape outside worktree!
        let traversal = scope_swarm_execution(
            Some(wt_a.clone()),
            Some(author_ctx.clone()),
            pipe.execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "a_trav".into(),
                    name: "vfs_read".into(),
                    arguments: json!({"uri": "file://../outside/secret.txt"}),
                },
            ),
        )
        .await;
        assert!(!traversal.ok);
        assert_eq!(
            traversal.blocked_by.as_deref(),
            Some("swarm.protocol_guard")
        );

        #[cfg(unix)]
        {
            let sym_escape = scope_swarm_execution(
                Some(wt_a.clone()),
                Some(author_ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: "a_sym".into(),
                        name: "vfs_read".into(),
                        arguments: json!({"uri": "file://escape_link.txt"}),
                    },
                ),
            )
            .await;
            assert!(!sym_escape.ok);
            assert_eq!(
                sym_escape.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );
        }

        // Blocks writing file leased exclusively by another worker (`other.rs`), allows own lease (`owned.rs`)!
        let lease_block = scope_swarm_execution(
            Some(wt_a.clone()),
            Some(author_ctx.clone()),
            pipe.execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "a_lease_no".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": "other.rs", "content": "hijack\n"}),
                },
            ),
        )
        .await;
        assert!(!lease_block.ok);
        assert_eq!(
            lease_block.blocked_by.as_deref(),
            Some("swarm.protocol_guard")
        );

        let lease_ok = scope_swarm_execution(
            Some(wt_a.clone()),
            Some(author_ctx.clone()),
            pipe.execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "a_lease_ok".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": "owned.rs", "content": "fn a_v2() {}\n"}),
                },
            ),
        )
        .await;
        assert!(lease_ok.ok, "author own lease write failed: {:?}", lease_ok);

        // 3. Read-only Verifier worker context:
        let verifier_ctx = SwarmActorContext {
            swarm_id: "sw_sec".into(),
            actor: "verifier-1".into(),
            role: SwarmWorkerRole::Verifier,
            read_only: true,
            worktree_root: wt_a.clone(),
            isolation: IsolationMode::GitWorktree,
        };

        // Blocks write_file, hashline_edit, and mutating/redirecting shell commands!
        for tool in ["write_file", "hashline_edit"] {
            let res = scope_swarm_execution(
                Some(wt_a.clone()),
                Some(verifier_ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: format!("v_{tool}"),
                        name: tool.into(),
                        arguments: json!({"path": "owned.rs", "content": "x"}),
                    },
                ),
            )
            .await;
            assert!(!res.ok, "verifier must be blocked from {tool}");
            assert_eq!(res.blocked_by.as_deref(), Some("swarm.protocol_guard"));
        }

        for bad_cmd in [
            "echo hi > out.txt",
            "echo hi >> out.txt",
            "rm -rf owned.rs",
            "mv owned.rs other.rs",
            "cp owned.rs copy.rs",
            "git commit -m hack",
            "git push origin main",
            "sed -i 's/a/b/' owned.rs",
            "cat owned.rs | tee dump.txt",
            "chmod +x owned.rs",
            "mkdir evil_dir",
            "touch newfile",
            "truncate -s 0 owned.rs",
            "sh -c 'rm -rf owned.rs'",
            "bash -lc \"echo pwned > owned.rs\"",
        ] {
            let res = scope_swarm_execution(
                Some(wt_a.clone()),
                Some(verifier_ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: "v_sh".into(),
                        name: "shell_run".into(),
                        arguments: json!({"command": bad_cmd}),
                    },
                ),
            )
            .await;
            assert!(
                !res.ok,
                "verifier must be blocked from mutating shell cmd: {bad_cmd}"
            );
            assert_eq!(res.blocked_by.as_deref(), Some("swarm.protocol_guard"));
        }

        // Allows read-only shell commands (`cargo test 2>&1`, `git diff`) and verifying another worker!
        let ok_sh = scope_swarm_execution(
            Some(wt_a.clone()),
            Some(verifier_ctx.clone()),
            pipe.execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "v_sh_ok".into(),
                    name: "shell_run".into(),
                    arguments: json!({"command": "cargo test --lib 2>&1"}),
                },
            ),
        )
        .await;
        assert!(ok_sh.ok, "read-only shell command must pass: {:?}", ok_sh);

        let ok_verify = scope_swarm_execution(
            Some(wt_a.clone()),
            Some(verifier_ctx.clone()),
            pipe.execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "v_verify".into(),
                    name: "swarm".into(),
                    arguments: json!({"action": "verify", "worker": "author-a"}),
                },
            ),
        )
        .await;
        assert!(ok_verify.ok);
    }

    #[tokio::test]
    async fn swarm_idempotency_anti_chatter_rate_limit_stop_block_watchdog_and_crash_recovery() {
        let tmp = TempDir::new().unwrap();
        let TestSwarmHarness { coord, .. } = make_harness(tmp.path());

        // Strict roster name validation
        assert!(validate_swarm_worker_name("worker-1").is_ok());
        assert!(validate_swarm_worker_name("a").is_ok());
        assert!(validate_swarm_worker_name("all").is_err());
        assert!(validate_swarm_worker_name("coordinator").is_err());
        assert!(validate_swarm_worker_name("coordinator-1").is_err());
        assert!(validate_swarm_worker_name("BadUpper").is_err());
        assert!(validate_swarm_worker_name("-leading-dash").is_err());
        assert!(validate_swarm_worker_name("this-name-is-way-too-long-25").is_err());

        // 1. Idempotent `init_swarm` with `request_id` returns exact same manifest & swarm_id.
        let m1 = coord
            .init_swarm(
                "Test invariants",
                false,
                Some(4),
                Some(1.0),
                Some("id_init"),
            )
            .await
            .unwrap();
        let m2 = coord
            .init_swarm(
                "Different goal ignored on replay",
                false,
                Some(4),
                Some(1.0),
                Some("id_init"),
            )
            .await
            .unwrap();
        assert_eq!(m1.swarm_id, m2.swarm_id);
        assert_eq!(m1.goal, m2.goal);

        // 2. Anti-chatter: `Status` NEVER wakes; `@all` banned for workers, allowed for coordinator.
        assert!(!SwarmEntryKind::Status.wakes_target());
        assert!(SwarmEntryKind::Post.wakes_target());
        assert!(
            !coord
                .check_and_record_auto_wake(&m1.swarm_id, SwarmEntryKind::Status)
                .unwrap()
        );
        for _ in 0..MAX_CONSECUTIVE_AUTO_WAKES {
            assert!(
                coord
                    .check_and_record_auto_wake(&m1.swarm_id, SwarmEntryKind::Post)
                    .unwrap()
            );
        }
        assert!(
            coord
                .check_and_record_auto_wake(&m1.swarm_id, SwarmEntryKind::Post)
                .is_err(),
            "exceeding MAX_CONSECUTIVE_AUTO_WAKES must fail"
        );

        let worker_all = coord
            .post_message(
                Some(&m1.swarm_id),
                "worker-1",
                SwarmEntryKind::Post,
                "Hey @all look here",
                vec![],
                None,
            )
            .await;
        assert!(worker_all.is_err());

        let coord_all = coord
            .post_message(
                Some(&m1.swarm_id),
                "coordinator",
                SwarmEntryKind::Post,
                "Sync @all",
                vec![],
                Some("id_post_1"),
            )
            .await
            .unwrap();
        // Idempotent post replay returns exact same seq & id without duplicating board entry!
        let coord_all_replay = coord
            .post_message(
                Some(&m1.swarm_id),
                "coordinator",
                SwarmEntryKind::Post,
                "Sync @all",
                vec![],
                Some("id_post_1"),
            )
            .await
            .unwrap();
        assert_eq!(coord_all.seq, coord_all_replay.seq);
        assert_eq!(coord_all.id, coord_all_replay.id);

        // 3. Per-sender burst rate limit (max 12 posts per 10s per worker).
        for i in 0..RATE_LIMIT_MAX_POSTS {
            coord
                .post_message(
                    Some(&m1.swarm_id),
                    "worker-burst",
                    SwarmEntryKind::Status,
                    &format!("status {i}"),
                    vec![],
                    None,
                )
                .await
                .unwrap();
        }
        let burst_blocked = coord
            .post_message(
                Some(&m1.swarm_id),
                "worker-burst",
                SwarmEntryKind::Status,
                "status 13",
                vec![],
                None,
            )
            .await;
        assert!(burst_blocked.is_err());
        assert!(
            burst_blocked
                .unwrap_err()
                .to_string()
                .contains("rate limit")
        );

        // 4. Crash-safe `board.jsonl` recovery with truncated trailing line!
        let board_path = coord.board_path(&m1.swarm_id);
        let before_count = coord
            .read_board(Some(&m1.swarm_id), None, None)
            .await
            .unwrap()
            .len();
        {
            let mut f = OpenOptions::new().append(true).open(&board_path).unwrap();
            f.write_all(b"{\"seq\":999,\"id\":\"torn_crash_line")
                .unwrap();
            f.sync_data().unwrap();
        }
        let recovered = coord
            .read_board(Some(&m1.swarm_id), None, None)
            .await
            .unwrap();
        assert_eq!(recovered.len(), before_count);

        // Subsequent append heals the torn tail and continues monotonic seq cleanly!
        let after_heal = coord
            .post_message(
                Some(&m1.swarm_id),
                "user",
                SwarmEntryKind::Post,
                "recovered cleanly",
                vec![],
                None,
            )
            .await
            .unwrap();
        assert_eq!(after_heal.seq, recovered.last().unwrap().seq + 1);
        let reread = coord
            .read_board(Some(&m1.swarm_id), None, None)
            .await
            .unwrap();
        assert_eq!(reread.len(), before_count + 1);
        assert_eq!(reread.last().unwrap().body, "recovered cleanly");

        // 5. OS-sleep-aware 2-scan watchdog: 1st stale scan does NOT escalate, 2nd DOES!
        // Spawn a slow worker so it stays Running during the watchdog scan check.
        struct HoldProvider;
        #[async_trait::async_trait]
        impl LlmProvider for HoldProvider {
            async fn complete(
                &self,
                _messages: &[crate::session::ChatMessage],
                _tools: &[ToolSpec],
            ) -> Result<ModelResponse> {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                Ok(ModelResponse::text_only("late"))
            }
        }

        let slow_w = coord
            .spawn_worker(
                Some(&m1.swarm_id),
                "worker-slow",
                SwarmWorkerRole::Explorer,
                "Inspect repo",
                vec![],
                Arc::new(HoldProvider),
                Some(2),
                Some(30.0),
                Some("id_spawn_slow"),
            )
            .await
            .unwrap();

        // Idempotent spawn replay returns exact original worker record!
        let slow_w_replay = coord
            .spawn_worker(
                Some(&m1.swarm_id),
                "worker-slow",
                SwarmWorkerRole::Explorer,
                "Inspect repo",
                vec![],
                Arc::new(HoldProvider),
                Some(2),
                Some(30.0),
                Some("id_spawn_slow"),
            )
            .await
            .unwrap();
        assert_eq!(slow_w.task_id, slow_w_replay.task_id);
        assert_eq!(slow_w.subagent_id, slow_w_replay.subagent_id);

        let future_ts = slow_w.last_activity_ms + 120_000;
        let scan1 = coord
            .run_watchdog_scan_at(&m1.swarm_id, future_ts, 60_000)
            .await
            .unwrap();
        assert!(scan1.is_empty(), "first stale scan must NOT escalate");

        let scan2 = coord
            .run_watchdog_scan_at(&m1.swarm_id, future_ts + 5_000, 60_000)
            .await
            .unwrap();
        assert_eq!(scan2, vec!["worker-slow".to_string()]);

        // 6. `stopped_by_user` blocks subsequent worker spawns!
        let stopped = coord
            .stop_swarm(Some(&m1.swarm_id), true, false)
            .await
            .unwrap();
        assert!(stopped.run.as_ref().is_some_and(|r| r.stopped_by_user));

        let blocked_spawn = coord
            .spawn_worker(
                Some(&m1.swarm_id),
                "worker-after-stop",
                SwarmWorkerRole::Explorer,
                "Should fail",
                vec![],
                Arc::new(MockProvider::new(vec![])),
                Some(2),
                Some(5.0),
                None,
            )
            .await;
        assert!(blocked_spawn.is_err());
        assert!(
            blocked_spawn
                .unwrap_err()
                .to_string()
                .contains("stopped by user")
        );

        // 7. Overlapping exclusive leases fail fast on spawn + `sub:opencode` builds cleanly via build_provider!
        let m3 = coord
            .init_swarm("Lease conflict check", false, Some(4), None, None)
            .await
            .unwrap();
        let _w_lease_1 = coord
            .spawn_worker(
                Some(&m3.swarm_id),
                "author-x",
                SwarmWorkerRole::Author,
                "Edit src/a.rs",
                vec!["src/**".into()],
                Arc::new(HoldProvider),
                Some(2),
                Some(30.0),
                None,
            )
            .await
            .unwrap();
        let lease_conflict = coord
            .spawn_worker(
                Some(&m3.swarm_id),
                "author-y",
                SwarmWorkerRole::Author,
                "Edit src/b.rs",
                vec!["src/b.rs".into()],
                Arc::new(MockProvider::new(vec![])),
                Some(2),
                Some(5.0),
                None,
            )
            .await;
        assert!(lease_conflict.is_err());
        assert!(
            lease_conflict
                .unwrap_err()
                .to_string()
                .contains("lease conflict")
        );
        let _ = coord.stop_swarm(Some(&m3.swarm_id), false, false).await;

        let oc_cfg = arah_config::ProviderConfig {
            name: "sub:opencode".into(),
            model: "default".into(),
            ..Default::default()
        };
        assert!(crate::providers::build_provider(&oc_cfg, None).is_ok());
        assert!(crate::providers::lookup_model_pricing("opencode", "claude-sonnet-4-5").is_none());
    }

    #[tokio::test]
    async fn swarm_iter2_hardening_allowlist_shell_wrappers_subagent_block_and_merged_flag() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(wt.join("ok.rs"), "fn ok() {}\n").unwrap();
        fs::write(outside.join("secret.txt"), "secret\n").unwrap();

        let TestSwarmHarness { dag, pipe, .. } = make_harness(tmp.path());
        for extra in [
            "subagent_spawn",
            "python_repl",
            "goal",
            "batch_read",
            "grep_search",
        ] {
            pipe.register_tool(
                ToolSpec {
                    name: extra.into(),
                    description: extra.into(),
                    parameters: json!({"type": "object"}),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(|_| Box::pin(async { Ok(json!({"ok": true})) })),
            )
            .unwrap();
        }
        let snap = pipe.snapshot();

        let ro_ctx = SwarmActorContext {
            swarm_id: "sw_h".into(),
            actor: "verifier-1".into(),
            role: SwarmWorkerRole::Verifier,
            read_only: true,
            worktree_root: wt.clone(),
            isolation: IsolationMode::GitWorktree,
        };
        let author_ctx = SwarmActorContext {
            swarm_id: "sw_h".into(),
            actor: "author-1".into(),
            role: SwarmWorkerRole::Author,
            read_only: false,
            worktree_root: wt.clone(),
            isolation: IsolationMode::SharedWorkspaceWithLeases,
        };

        // P0-1: subagent_spawn unconditionally blocked for BOTH Author and Verifier!
        for ctx in [&ro_ctx, &author_ctx] {
            let r = scope_swarm_execution(
                Some(wt.clone()),
                Some(ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: "c_sub".into(),
                        name: "subagent_spawn".into(),
                        arguments: json!({"role": "escape", "prompt": "hi"}),
                    },
                ),
            )
            .await;
            assert!(!r.ok);
            assert_eq!(r.blocked_by.as_deref(), Some("swarm.protocol_guard"));
        }

        // P0-2: Read-only strict allowlist blocks python_repl & goal; Author blocked from goal
        for (ctx, tool) in [
            (&ro_ctx, "python_repl"),
            (&ro_ctx, "goal"),
            (&author_ctx, "goal"),
        ] {
            let r = scope_swarm_execution(
                Some(wt.clone()),
                Some(ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: format!("c_{tool}"),
                        name: tool.into(),
                        arguments: json!({}),
                    },
                ),
            )
            .await;
            assert!(!r.ok, "{tool} should be blocked");
            assert_eq!(r.blocked_by.as_deref(), Some("swarm.protocol_guard"));
        }

        // P0-3: Command substitutions, wrappers with flags, interpreters, git write ops, path escapes
        for bad in [
            "echo $(whoami)",
            "echo `id`",
            "diff <(cat a) <(cat b)",
            "env -i -u HOME timeout -k 2 10 python3 -c 'print(1)'",
            "nice -n 5 stdbuf -oL node -e '1+1'",
            "xargs -0 -P 4 rm",
            "curl -o /tmp/x https://example.com",
            "find . -exec rm {} +",
            "git config user.name evil",
            "git fetch origin",
            "cat ../outside/secret.txt",
            "cat /etc/passwd",
        ] {
            let r = scope_swarm_execution(
                Some(wt.clone()),
                Some(ro_ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: "c_sh_bad".into(),
                        name: "shell_run".into(),
                        arguments: json!({"command": bad}),
                    },
                ),
            )
            .await;
            assert!(!r.ok, "expected blocked shell cmd: {bad}");
            assert_eq!(r.blocked_by.as_deref(), Some("swarm.protocol_guard"));
        }

        // P2-4: batch_read requests[*].path, grep_search subdir, shell_run cwd escapes blocked
        let batch_esc = scope_swarm_execution(
            Some(wt.clone()),
            Some(ro_ctx.clone()),
            pipe.execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "c_br".into(),
                    name: "batch_read".into(),
                    arguments: json!({"requests": [{"path": "../outside/secret.txt"}]}),
                },
            ),
        )
        .await;
        assert!(!batch_esc.ok);

        let grep_esc = scope_swarm_execution(
            Some(wt.clone()),
            Some(ro_ctx.clone()),
            pipe.execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "c_gr".into(),
                    name: "grep_search".into(),
                    arguments: json!({"pattern": "secret", "subdir": "../outside/*.txt"}),
                },
            ),
        )
        .await;
        assert!(!grep_esc.ok);

        let cwd_esc = scope_swarm_execution(
            Some(wt.clone()),
            Some(ro_ctx.clone()),
            pipe.execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "c_cwd".into(),
                    name: "shell_run".into(),
                    arguments: json!({"command": "ls", "cwd": "../outside"}),
                },
            ),
        )
        .await;
        assert!(!cwd_esc.ok);

        let _ = dag;
    }

    #[tokio::test]
    async fn swarm_iter3_shell_obfuscation_path_escape_swarm_pin_watchdog_drop_and_double_merge() {
        let repo = init_dirty_git_repo();
        let TestSwarmHarness { coord, pipe, .. } = make_harness(repo.path());
        let snap = pipe.snapshot();

        let wt = repo.path().join("wt_ro");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join("ok.rs"), "fn ok() {}\n").unwrap();

        let ro_ctx = SwarmActorContext {
            swarm_id: "sw_pin_a".into(),
            actor: "verifier-1".into(),
            role: SwarmWorkerRole::Verifier,
            read_only: true,
            worktree_root: wt.clone(),
            isolation: IsolationMode::GitWorktree,
        };

        // P1-2: Obfuscated command/wrapper tokens, eval/source/., env -S/--split-string,
        // awk system/getline/|/>, sed e/w scripts & flags, git -c/--config-env, and path escapes!
        for bad in [
            r"\rm ok.rs",
            r"r\m ok.rs",
            r#"r""m ok.rs"#,
            "s''h -c id",
            r"p\ython3 -c 'print(1)'",
            r"e\nv rm ok.rs",
            "eval 'rm ok.rs'",
            "source evil.sh",
            ". evil.sh",
            "env -S 'rm ok.rs'",
            "env -i --split-string='rm ok.rs'",
            "env FOO=1 -iS 'rm ok.rs'",
            "awk 'BEGIN { system(\"id\") }'",
            "gawk 'BEGIN { \"id\" | getline x; print x }'",
            "mawk 'BEGIN { print 1 | \"cat\" }'",
            "nawk 'BEGIN { print 1 > \"out\" }'",
            "sed 's/a/b/e' ok.rs",
            "sed '1e touch pwned' ok.rs",
            "sed 'w out.txt' ok.rs",
            "sed 's/a/b/w out.txt' ok.rs",
            "sed -e '1e id' ok.rs",
            "sed -f evil.sed ok.rs",
            "git -c core.pager='touch pwned' diff",
            "git --config-env=core.pager=PAGER log",
            "git --config-env core.pager=PAGER log",
            "cat </etc/passwd",
            "cat</etc/passwd",
            "cat ~root/.bashrc",
            "ls ~",
            "cat ~/secret",
            "cat .''./secret",
            r"cat ..\//secret",
            "cat $HOME/.bashrc",
            r#"cat "$HOME/.bashrc""#,
            "cat ${HOME}/.bashrc",
            "cd",
            "cd && ls",
            "cd -",
            "pushd",
            "pushd && ls",
            "python3<ok.rs",
            "bash<<<id",
            "</dev/null rm ok.rs",
            "0</dev/null rm ok.rs",
        ] {
            let r = scope_swarm_execution(
                Some(wt.clone()),
                Some(ro_ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: "c_iter3_bad".into(),
                        name: "shell_run".into(),
                        arguments: json!({"command": bad}),
                    },
                ),
            )
            .await;
            assert!(!r.ok, "expected P1-2 blocked shell cmd: {bad}");
            assert_eq!(r.blocked_by.as_deref(), Some("swarm.protocol_guard"));
        }

        // Legitimate read-only commands still pass!
        for ok_cmd in [
            "cargo test --lib 2>&1",
            "git diff HEAD~1..HEAD",
            "awk '{print $1}' ok.rs",
            "sed -n '1,20p' ok.rs",
            "sed -E 's/foo/bar/gp' ok.rs",
            "sed -n '1,$p' ok.rs",
        ] {
            let r = scope_swarm_execution(
                Some(wt.clone()),
                Some(ro_ctx.clone()),
                pipe.execute_one(
                    &snap,
                    ToolCallRequest {
                        call_id: "c_iter3_ok".into(),
                        name: "shell_run".into(),
                        arguments: json!({"command": ok_cmd}),
                    },
                ),
            )
            .await;
            assert!(
                r.ok,
                "expected read-only shell cmd to pass: {ok_cmd} -> {r:?}"
            );
        }

        // P1-3: Cross-swarm `swarm_id` pinning in protocol guard, resolve_swarm_id, status, and record_verification!
        let cross_guard = scope_swarm_execution(
            Some(wt.clone()),
            Some(ro_ctx.clone()),
            pipe.execute_one(
                &snap,
                ToolCallRequest {
                    call_id: "c_cross_sid".into(),
                    name: "swarm".into(),
                    arguments: json!({"action": "post", "swarm_id": "sw_pin_b", "body": "hijack"}),
                },
            ),
        )
        .await;
        assert!(!cross_guard.ok);
        assert_eq!(
            cross_guard.blocked_by.as_deref(),
            Some("swarm.protocol_guard")
        );

        let m_a = coord
            .init_swarm("Swarm A", true, Some(4), None, None)
            .await
            .unwrap();
        let m_b = coord
            .init_swarm("Swarm B", true, Some(4), None, None)
            .await
            .unwrap();
        // `active.txt` now points to Swarm B!
        assert_eq!(
            coord.active_swarm_id().as_deref(),
            Some(m_b.swarm_id.as_str())
        );

        let worker_a_ctx = SwarmActorContext {
            swarm_id: m_a.swarm_id.clone(),
            actor: "verifier-a".into(),
            role: SwarmWorkerRole::Verifier,
            read_only: true,
            worktree_root: wt.clone(),
            isolation: IsolationMode::GitWorktree,
        };
        // Explicit cross-swarm target fails closed in resolve_swarm_id & record_verification.
        let cross_post = scope_swarm_execution(
            Some(wt.clone()),
            Some(worker_a_ctx.clone()),
            coord.post_message(
                Some(&m_b.swarm_id),
                "verifier-a",
                SwarmEntryKind::Post,
                "cross swarm",
                vec![],
                None,
            ),
        )
        .await;
        assert!(cross_post.is_err());

        let cross_verify = scope_swarm_execution(
            Some(wt.clone()),
            Some(worker_a_ctx.clone()),
            coord.record_verification(
                Some(&m_b.swarm_id),
                "author-b",
                "verifier-a",
                true,
                "cross verify",
            ),
        )
        .await;
        assert!(cross_verify.is_err());

        // Implicit `swarm_id: None` MUST default to `ctx.swarm_id` (Swarm A), NOT `active.txt` (Swarm B)!
        let pinned_post = scope_swarm_execution(
            Some(wt.clone()),
            Some(worker_a_ctx.clone()),
            coord.post_message(
                None,
                "verifier-a",
                SwarmEntryKind::Post,
                "pinned",
                vec![],
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(pinned_post.swarm_id, m_a.swarm_id);

        let pinned_status =
            scope_swarm_execution(Some(wt.clone()), Some(worker_a_ctx), coord.status(None))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(pinned_status.manifest.swarm_id, m_a.swarm_id);

        // P2-9: Double-merge idempotency returns `Ok(MergeOutcome::NoChanges)` without rescue branch!
        let author_provider = Arc::new(MockProvider::new(vec![
            ModelResponse {
                content: String::new(),
                tool_calls: vec![ToolCallRequest {
                    call_id: "call_dm".into(),
                    name: "write_file".into(),
                    arguments: json!({
                        "path": "double_merge.rs",
                        "content": "pub fn dm() -> i32 { 7 }\n"
                    }),
                }],
                finish_reason: "tool_calls".into(),
                reasoning_content: None,
                thinking_signature: None,
                usage: TokenUsage::default(),
            },
            ModelResponse::text_only("Done."),
        ]));
        let _w = coord
            .spawn_worker(
                Some(&m_b.swarm_id),
                "author-dm",
                SwarmWorkerRole::Author,
                "Add double_merge.rs",
                vec!["double_merge.rs".into()],
                author_provider,
                Some(4),
                Some(30.0),
                None,
            )
            .await
            .unwrap();
        let _ = coord
            .wait_workers(
                Some(&m_b.swarm_id),
                Some(vec!["author-dm".into()]),
                30.0,
                false,
            )
            .await
            .unwrap();
        coord
            .record_verification(
                Some(&m_b.swarm_id),
                "author-dm",
                "verifier-dm",
                true,
                "verified",
            )
            .await
            .unwrap();
        let first_merge = coord
            .merge_worker(Some(&m_b.swarm_id), "author-dm", false, Some("dm_1"))
            .await
            .unwrap();
        assert!(matches!(first_merge, MergeOutcome::Merged { .. }));
        // Second merge with a DIFFERENT request_id (and None) must return NoChanges cleanly!
        let second_merge = coord
            .merge_worker(Some(&m_b.swarm_id), "author-dm", false, Some("dm_2"))
            .await
            .unwrap();
        assert_eq!(second_merge, MergeOutcome::NoChanges);
        let third_merge = coord
            .merge_worker(Some(&m_b.swarm_id), "author-dm", false, None)
            .await
            .unwrap();
        assert_eq!(third_merge, MergeOutcome::NoChanges);

        let _ = coord.stop_swarm(Some(&m_b.swarm_id), false, true).await;
        let _ = coord.stop_swarm(Some(&m_a.swarm_id), false, true).await;

        // P1-5: Dropping the last `SwarmCoordinator` immediately aborts active watchdog tasks via WatchdogRegistry::drop!
        let tmp_wd = TempDir::new().unwrap();
        let wd_handle = {
            let TestSwarmHarness {
                coord: wd_coord, ..
            } = make_harness(tmp_wd.path());
            let m_wd = wd_coord
                .init_swarm("Watchdog drop test", false, Some(2), None, None)
                .await
                .unwrap();
            let h = wd_coord
                .watchdog_tasks
                .0
                .lock()
                .unwrap()
                .get(&m_wd.swarm_id)
                .cloned()
                .expect("watchdog task should be registered");
            assert!(!h.is_finished(), "watchdog should be running before drop");
            h
            // `wd_coord` drops here; `WatchdogRegistry::drop` MUST abort the task immediately!
        };
        for _ in 0..20 {
            if wd_handle.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            wd_handle.is_finished(),
            "watchdog task must be aborted immediately when SwarmCoordinator drops"
        );
    }
}
