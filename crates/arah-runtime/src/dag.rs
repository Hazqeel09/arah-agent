//! SQLite WAL `OrchestrationDAG` (Orca-inspired):
//! - `Run` & `Task` diamond DAG promotion (`Pending -> Ready -> Running -> FinishedUnverified | Done | Failed | CircuitBroken`)
//! - Optimistic CAS task transitions (`revision` + `compare_and_swap_status`)
//! - `Dispatch` proven-exit states: `Running`, `Settled`, `Ended`, `Destroyed`, `AbandonedUnverified`
//! - Swarm run persistence, cost budgets, exclusive/shared file leases, and idempotent command receipts
//! - Coalesced agent inbox messages
//! - Atomic first-write-wins `DecisionGate`

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use arah_types::{ArahError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Ready,
    Running,
    FinishedUnverified,
    Done,
    Failed,
    CircuitBroken,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::FinishedUnverified => "finished_unverified",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::CircuitBroken => "circuit_broken",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "ready" => Self::Ready,
            "running" => Self::Running,
            "finished_unverified" => Self::FinishedUnverified,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "circuit_broken" => Self::CircuitBroken,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    Running,
    Settled,
    Ended,
    Destroyed,
    AbandonedUnverified,
}

impl DispatchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Settled => "settled",
            Self::Ended => "ended",
            Self::Destroyed => "destroyed",
            Self::AbandonedUnverified => "abandoned_unverified",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "settled" => Self::Settled,
            "ended" => Self::Ended,
            "destroyed" => Self::Destroyed,
            "abandoned_unverified" => Self::AbandonedUnverified,
            _ => Self::Running,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub run_id: String,
    pub title: String,
    pub agent_id: String,
    pub depends_on: Vec<String>,
    pub status: TaskStatus,
    pub output_summary: Option<String>,
    #[serde(default)]
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchRecord {
    pub dispatch_id: String,
    pub task_id: String,
    pub worker_ref: String,
    pub status: DispatchStatus,
    pub exit_code: Option<i32>,
    pub proof_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionGateRecord {
    pub gate_id: String,
    pub run_id: String,
    pub prompt: String,
    pub winner: Option<String>,
    pub decided_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmRunRecord {
    pub swarm_id: String,
    pub goal: String,
    pub status: String,
    pub max_cost_usd: f64,
    pub spent_cost_usd: f64,
    pub stopped_by_user: bool,
    pub auto_wake_count: i64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseMode {
    Exclusive,
    SharedRead,
}

impl LeaseMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exclusive => "exclusive",
            Self::SharedRead => "shared_read",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "shared_read" => Self::SharedRead,
            _ => Self::Exclusive,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmFileLease {
    pub swarm_id: String,
    pub path_pattern: String,
    pub owner_actor: String,
    pub mode: LeaseMode,
    pub acquired_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseConflict {
    pub requested_pattern: String,
    pub conflicting_pattern: String,
    pub held_by: String,
    pub held_mode: LeaseMode,
}

impl fmt::Display for LeaseConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "lease conflict: requested '{}' overlaps {} lease '{}' held by '{}'",
            self.requested_pattern,
            self.held_mode.as_str(),
            self.conflicting_pattern,
            self.held_by
        )
    }
}

pub struct OrchestrationDAG {
    conn: Mutex<Connection>,
}

impl OrchestrationDAG {
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self> {
        if let Some(parent) = db_path.as_ref().parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path.as_ref())
            .map_err(|e| ArahError::Orchestration(format!("sqlite open failed: {e}")))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS runs (
                run_id TEXT PRIMARY KEY,
                goal TEXT NOT NULL,
                created_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS tasks (
                task_id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL REFERENCES runs(run_id),
                title TEXT NOT NULL,
                agent_id TEXT NOT NULL,
                depends_on TEXT NOT NULL,
                status TEXT NOT NULL,
                output_summary TEXT,
                revision INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS dispatches (
                dispatch_id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL REFERENCES tasks(task_id),
                worker_ref TEXT NOT NULL,
                status TEXT NOT NULL,
                exit_code INTEGER,
                proof_note TEXT,
                updated_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS inbox_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                recipient TEXT NOT NULL,
                sender TEXT NOT NULL,
                body TEXT NOT NULL,
                delivered INTEGER NOT NULL DEFAULT 0,
                created_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS decision_gates (
                gate_id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL REFERENCES runs(run_id),
                prompt TEXT NOT NULL,
                winner TEXT,
                decided_by TEXT,
                decided_ms INTEGER,
                expires_at_ms INTEGER
            );

            CREATE TABLE IF NOT EXISTS swarm_runs (
                swarm_id TEXT PRIMARY KEY,
                goal TEXT NOT NULL,
                status TEXT NOT NULL,
                max_cost_usd REAL NOT NULL DEFAULT 0.0,
                spent_cost_usd REAL NOT NULL DEFAULT 0.0,
                stopped_by_user INTEGER NOT NULL DEFAULT 0,
                auto_wake_count INTEGER NOT NULL DEFAULT 0,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS swarm_file_leases (
                swarm_id TEXT NOT NULL,
                path_pattern TEXT NOT NULL,
                owner_actor TEXT NOT NULL,
                mode TEXT NOT NULL,
                acquired_at_ms INTEGER NOT NULL,
                expires_at_ms INTEGER NOT NULL,
                PRIMARY KEY (swarm_id, path_pattern, owner_actor)
            );

            CREATE INDEX IF NOT EXISTS idx_swarm_file_leases_swarm
                ON swarm_file_leases (swarm_id);

            CREATE TABLE IF NOT EXISTS swarm_command_receipts (
                swarm_id TEXT NOT NULL,
                request_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                result_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                PRIMARY KEY (swarm_id, request_id)
            );
            ",
        )
        .map_err(|e| ArahError::Orchestration(format!("sqlite schema init failed: {e}")))?;
        // Forward-compatible migration for pre-existing DBs lacking `expires_at_ms`
        if !table_has_column(&conn, "decision_gates", "expires_at_ms")? {
            conn.execute(
                "ALTER TABLE decision_gates ADD COLUMN expires_at_ms INTEGER",
                [],
            )
            .map_err(|e| {
                ArahError::Orchestration(format!(
                    "migrate decision_gates.expires_at_ms failed: {e}"
                ))
            })?;
        }
        // Forward-compatible migration for pre-existing DBs lacking `tasks.revision`
        if !table_has_column(&conn, "tasks", "revision")? {
            conn.execute(
                "ALTER TABLE tasks ADD COLUMN revision INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .map_err(|e| ArahError::Orchestration(format!("migrate tasks.revision failed: {e}")))?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn create_run(&self, run_id: Option<&str>, goal: &str) -> Result<String> {
        let rid = run_id
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("run_{}", Uuid::new_v4().simple()));
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute(
            "INSERT INTO runs (run_id, goal, created_ms) VALUES (?1, ?2, ?3)",
            params![rid, goal, now_ms()],
        )
        .map_err(|e| ArahError::Orchestration(format!("create_run failed: {e}")))?;
        Ok(rid)
    }

    pub fn create_task(
        &self,
        run_id: &str,
        task_id: Option<&str>,
        title: &str,
        agent_id: &str,
        depends_on: &[String],
    ) -> Result<TaskRecord> {
        let tid = task_id
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("task_{}", Uuid::new_v4().simple()));
        let status = if depends_on.is_empty() {
            TaskStatus::Ready
        } else {
            TaskStatus::Pending
        };
        let deps_json = serde_json::to_string(depends_on)?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute(
            "INSERT OR IGNORE INTO runs (run_id, goal, created_ms) VALUES (?1, '', ?2)",
            params![run_id, now_ms()],
        )
        .map_err(|e| ArahError::Orchestration(format!("ensure_run failed: {e}")))?;
        conn.execute(
            "INSERT INTO tasks (task_id, run_id, title, agent_id, depends_on, status, output_summary, revision) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0)",
            params![tid, run_id, title, agent_id, deps_json, status.as_str()],
        )
        .map_err(|e| ArahError::Orchestration(format!("create_task failed: {e}")))?;
        Ok(TaskRecord {
            task_id: tid,
            run_id: run_id.to_string(),
            title: title.to_string(),
            agent_id: agent_id.to_string(),
            depends_on: depends_on.to_vec(),
            status,
            output_summary: None,
            revision: 0,
        })
    }

    pub fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.query_row(
            "SELECT task_id, run_id, title, agent_id, depends_on, status, output_summary, revision FROM tasks WHERE task_id = ?1",
            params![task_id],
            map_task_row,
        )
        .optional()
        .map_err(|e| ArahError::Orchestration(format!("get_task failed: {e}")))
    }

    pub fn list_tasks(&self, run_id: Option<&str>) -> Result<Vec<TaskRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let mut out = Vec::new();
        let sql = if run_id.is_some() {
            "SELECT task_id, run_id, title, agent_id, depends_on, status, output_summary, revision FROM tasks WHERE run_id = ?1 ORDER BY rowid ASC"
        } else {
            "SELECT task_id, run_id, title, agent_id, depends_on, status, output_summary, revision FROM tasks ORDER BY rowid ASC"
        };
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| ArahError::Orchestration(format!("list_tasks prepare failed: {e}")))?;

        if let Some(rid) = run_id {
            let rows = stmt
                .query_map(params![rid], map_task_row)
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| ArahError::Orchestration(e.to_string()))?);
            }
        } else {
            let rows = stmt
                .query_map([], map_task_row)
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| ArahError::Orchestration(e.to_string()))?);
            }
        }
        Ok(out)
    }

    /// Optimistic compare-and-swap transition for a task's status and optional result payload.
    /// Returns `Ok(Some(new_revision))` on success, or `Ok(None)` if `expected_revision` did not
    /// match (concurrent update or unknown task). When transitioning to [`TaskStatus::Done`],
    /// newly unblocked downstream pending tasks are promoted to [`TaskStatus::Ready`] atomically.
    pub fn compare_and_swap_status(
        &self,
        task_id: &str,
        expected_revision: i64,
        new_status: TaskStatus,
        result_json: Option<&str>,
    ) -> Result<Option<i64>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let res = (|| -> Result<Option<i64>> {
            let changed = match result_json {
                Some(payload) => conn
                    .execute(
                        "UPDATE tasks SET status = ?1, output_summary = ?2, revision = revision + 1 WHERE task_id = ?3 AND revision = ?4",
                        params![new_status.as_str(), payload, task_id, expected_revision],
                    )
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?,
                None => conn
                    .execute(
                        "UPDATE tasks SET status = ?1, revision = revision + 1 WHERE task_id = ?2 AND revision = ?3",
                        params![new_status.as_str(), task_id, expected_revision],
                    )
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?,
            };
            if changed == 0 {
                return Ok(None);
            }
            if new_status == TaskStatus::Done {
                let _ = promote_ready_tasks(&conn)?;
            }
            Ok(Some(expected_revision.saturating_add(1)))
        })();
        match res {
            Ok(rev) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                Ok(rev)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    /// Starts a dispatch for a task atomically ONLY if it is currently `ready` (preventing
    /// premature dispatch of pending tasks or double-dispatch races).
    pub fn start_dispatch(&self, task_id: &str, worker_ref: &str) -> Result<DispatchRecord> {
        let did = format!("disp_{}", Uuid::new_v4().simple());
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let res = (|| -> Result<DispatchRecord> {
            let changed = conn
                .execute(
                    "UPDATE tasks SET status = 'running', revision = revision + 1 WHERE task_id = ?1 AND status = 'ready'",
                    params![task_id],
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            if changed == 0 {
                return Err(ArahError::Orchestration(format!(
                    "cannot dispatch task '{task_id}': task does not exist or is not in 'ready' status"
                )));
            }
            conn.execute(
                "INSERT INTO dispatches (dispatch_id, task_id, worker_ref, status, exit_code, proof_note, updated_ms) VALUES (?1, ?2, ?3, 'running', NULL, NULL, ?4)",
                params![did, task_id, worker_ref, now_ms()],
            )
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            Ok(DispatchRecord {
                dispatch_id: did.clone(),
                task_id: task_id.to_string(),
                worker_ref: worker_ref.to_string(),
                status: DispatchStatus::Running,
                exit_code: None,
                proof_note: None,
            })
        })();
        match res {
            Ok(rec) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                Ok(rec)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    /// Transitions any orphaned `running` dispatches left by a dead process to
    /// `abandoned_unverified` and resets their tasks to `ready` for safe crash recovery.
    pub fn reconcile_orphaned_dispatches(&self) -> Result<usize> {
        let now = now_ms();
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let res = (|| -> Result<usize> {
            conn.execute(
                "UPDATE tasks SET status = 'ready', revision = revision + 1 WHERE task_id IN (SELECT task_id FROM dispatches WHERE status = 'running')",
                [],
            )
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            let n = conn
                .execute(
                    "UPDATE dispatches SET status = 'abandoned_unverified', proof_note = 'crash_recovery', updated_ms = ?1 WHERE status = 'running'",
                    params![now],
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            Ok(n)
        })();
        match res {
            Ok(n) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                Ok(n)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    /// Settles a dispatch with proven exit semantics and promotes newly unblocked diamond DAG tasks.
    pub fn settle_dispatch(
        &self,
        dispatch_id: &str,
        status: DispatchStatus,
        exit_code: Option<i32>,
        proof_note: Option<&str>,
    ) -> Result<Vec<String>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let task_id: String = conn
            .query_row(
                "SELECT task_id FROM dispatches WHERE dispatch_id = ?1",
                params![dispatch_id],
                |r| r.get(0),
            )
            .map_err(|e| {
                ArahError::Orchestration(format!("unknown dispatch '{dispatch_id}': {e}"))
            })?;

        conn.execute(
            "UPDATE dispatches SET status = ?1, exit_code = ?2, proof_note = ?3, updated_ms = ?4 WHERE dispatch_id = ?5",
            params![status.as_str(), exit_code, proof_note, now_ms(), dispatch_id],
        )
        .map_err(|e| ArahError::Orchestration(e.to_string()))?;

        let new_task_status = match status {
            DispatchStatus::Settled => TaskStatus::Done,
            DispatchStatus::Ended
            | DispatchStatus::Destroyed
            | DispatchStatus::AbandonedUnverified => TaskStatus::Failed,
            DispatchStatus::Running => TaskStatus::Running,
        };
        conn.execute(
            "UPDATE tasks SET status = ?1, output_summary = ?2, revision = revision + 1 WHERE task_id = ?3",
            params![new_task_status.as_str(), proof_note, task_id],
        )
        .map_err(|e| ArahError::Orchestration(e.to_string()))?;

        // Promote any pending tasks whose dependencies are ALL Done!
        promote_ready_tasks(&conn)
    }

    pub fn active_dispatch_count(&self) -> Result<usize> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dispatches WHERE status = 'running'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    pub fn open_decision_gate(
        &self,
        run_id: &str,
        gate_id: &str,
        prompt: &str,
    ) -> Result<DecisionGateRecord> {
        self.open_decision_gate_with_ttl(run_id, gate_id, prompt, None)
    }

    pub fn open_decision_gate_with_ttl(
        &self,
        run_id: &str,
        gate_id: &str,
        prompt: &str,
        ttl_ms: Option<i64>,
    ) -> Result<DecisionGateRecord> {
        let now = now_ms();
        let expires_at = ttl_ms.map(|d| now.saturating_add(d.max(1)));
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute(
            "INSERT OR IGNORE INTO runs (run_id, goal, created_ms) VALUES (?1, '', ?2)",
            params![run_id, now],
        )
        .map_err(|e| ArahError::Orchestration(format!("ensure_run failed: {e}")))?;
        conn.execute(
            "INSERT INTO decision_gates (gate_id, run_id, prompt, winner, decided_by, decided_ms, expires_at_ms) VALUES (?1, ?2, ?3, NULL, NULL, NULL, ?4)",
            params![gate_id, run_id, prompt, expires_at],
        )
        .map_err(|e| ArahError::Orchestration(format!("open_decision_gate failed: {e}")))?;
        Ok(DecisionGateRecord {
            gate_id: gate_id.to_string(),
            run_id: run_id.to_string(),
            prompt: prompt.to_string(),
            winner: None,
            decided_by: None,
        })
    }

    /// Atomically expires all unresolved decision gates whose `expires_at_ms <= now_ms()`,
    /// returning the number of gates transitioned to `winner = "expired"`.
    pub fn expire_stale_gates(&self) -> Result<usize> {
        let now = now_ms();
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let changed = conn
            .execute(
                "UPDATE decision_gates SET winner = 'expired', decided_by = 'ttl_watchdog', decided_ms = ?1 WHERE winner IS NULL AND expires_at_ms IS NOT NULL AND expires_at_ms <= ?1",
                params![now],
            )
            .map_err(|e| ArahError::Orchestration(format!("expire_stale_gates failed: {e}")))?;
        Ok(changed)
    }

    /// Lists all decision gates (optionally filtered by `run_id`), expiring stale gates first.
    pub fn list_gates(&self, run_id: Option<&str>) -> Result<Vec<DecisionGateRecord>> {
        let _ = self.expire_stale_gates();
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let mut out = Vec::new();
        if let Some(rid) = run_id {
            let mut stmt = conn
                .prepare("SELECT gate_id, run_id, prompt, winner, decided_by FROM decision_gates WHERE run_id = ?1 ORDER BY rowid DESC")
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            let rows = stmt
                .query_map(params![rid], |r| {
                    Ok(DecisionGateRecord {
                        gate_id: r.get(0)?,
                        run_id: r.get(1)?,
                        prompt: r.get(2)?,
                        winner: r.get(3)?,
                        decided_by: r.get(4)?,
                    })
                })
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            for row in rows {
                out.push(row.map_err(|e| ArahError::Orchestration(e.to_string()))?);
            }
        } else {
            let mut stmt = conn
                .prepare("SELECT gate_id, run_id, prompt, winner, decided_by FROM decision_gates ORDER BY rowid DESC")
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(DecisionGateRecord {
                        gate_id: r.get(0)?,
                        run_id: r.get(1)?,
                        prompt: r.get(2)?,
                        winner: r.get(3)?,
                        decided_by: r.get(4)?,
                    })
                })
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            for row in rows {
                out.push(row.map_err(|e| ArahError::Orchestration(e.to_string()))?);
            }
        }
        Ok(out)
    }

    /// Atomic first-write-wins `DecisionGate` with single-transaction TTL expiry (zero TOCTOU):
    /// returns `(won, current_winner)`.
    pub fn decide_gate(
        &self,
        gate_id: &str,
        decision: &str,
        actor: &str,
    ) -> Result<(bool, String)> {
        let now = now_ms();
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let res = (|| -> Result<(bool, String)> {
            conn.execute(
                "UPDATE decision_gates SET winner = 'expired', decided_by = 'ttl_watchdog', decided_ms = ?1 WHERE winner IS NULL AND expires_at_ms IS NOT NULL AND expires_at_ms <= ?1",
                params![now],
            )
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            let changed = conn
                .execute(
                    "UPDATE decision_gates SET winner = ?1, decided_by = ?2, decided_ms = ?3 WHERE gate_id = ?4 AND winner IS NULL AND (expires_at_ms IS NULL OR expires_at_ms > ?3)",
                    params![decision, actor, now, gate_id],
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            let current: Option<String> = conn
                .query_row(
                    "SELECT winner FROM decision_gates WHERE gate_id = ?1",
                    params![gate_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| ArahError::Orchestration(e.to_string()))?
                .flatten();
            let winner = current.ok_or_else(|| {
                ArahError::Orchestration(format!("unknown decision gate '{gate_id}'"))
            })?;
            Ok((changed == 1, winner))
        })();
        match res {
            Ok(pair) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                Ok(pair)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    pub fn unresolved_gate_count(&self) -> Result<usize> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM decision_gates WHERE winner IS NULL",
                [],
                |r| r.get(0),
            )
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    pub fn post_inbox(&self, recipient: &str, sender: &str, body: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute(
            "INSERT INTO inbox_messages (recipient, sender, body, delivered, created_ms) VALUES (?1, ?2, ?3, 0, ?4)",
            params![recipient, sender, body, now_ms()],
        )
        .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        Ok(())
    }

    /// Atomically drains and coalesces all undelivered inbox messages for `recipient`.
    pub fn drain_coalesced_inbox(&self, recipient: &str) -> Result<Option<String>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let mut msgs: Vec<(i64, String, String)> = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT id, sender, body FROM inbox_messages WHERE recipient = ?1 AND delivered = 0 ORDER BY id ASC")
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            let rows = stmt
                .query_map(params![recipient], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            for r in rows {
                msgs.push(r.map_err(|e| ArahError::Orchestration(e.to_string()))?);
            }
        }
        if msgs.is_empty() {
            return Ok(None);
        }
        for (id, _, _) in &msgs {
            conn.execute(
                "UPDATE inbox_messages SET delivered = 1 WHERE id = ?1",
                params![id],
            )
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        }
        let combined: Vec<String> = msgs
            .into_iter()
            .map(|(_, sender, body)| format!("[from {sender}] {body}"))
            .collect();
        Ok(Some(combined.join("\n")))
    }

    pub fn checkpoint_wal(&self) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|e| ArahError::Orchestration(format!("WAL checkpoint failed: {e}")))?;
        Ok(())
    }

    pub fn get_dispatch(&self, dispatch_id: &str) -> Result<DispatchRecord> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.query_row(
            "SELECT dispatch_id, task_id, worker_ref, status, exit_code, proof_note FROM dispatches WHERE dispatch_id = ?1",
            params![dispatch_id],
            |r| {
                let st: String = r.get(3)?;
                Ok(DispatchRecord {
                    dispatch_id: r.get(0)?,
                    task_id: r.get(1)?,
                    worker_ref: r.get(2)?,
                    status: DispatchStatus::parse(&st),
                    exit_code: r.get(4)?,
                    proof_note: r.get(5)?,
                })
            },
        )
        .map_err(|e| ArahError::Orchestration(format!("get_dispatch failed: {e}")))
    }

    // -------------------------------------------------------------------------
    // Swarm runs, cost budgets, file leases, and idempotent command receipts
    // -------------------------------------------------------------------------

    pub fn upsert_swarm_run(
        &self,
        swarm_id: &str,
        goal: &str,
        status: &str,
        max_cost_usd: f64,
    ) -> Result<SwarmRunRecord> {
        let sid = swarm_id.trim();
        if sid.is_empty() {
            return Err(ArahError::Orchestration(
                "swarm_id must not be empty".into(),
            ));
        }
        if !max_cost_usd.is_finite() || max_cost_usd < 0.0 {
            return Err(ArahError::Orchestration(format!(
                "invalid max_cost_usd: {max_cost_usd}"
            )));
        }
        let now = now_ms();
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute(
            "INSERT INTO swarm_runs (swarm_id, goal, status, max_cost_usd, spent_cost_usd, stopped_by_user, auto_wake_count, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, 0.0, 0, 0, ?5, ?5)
             ON CONFLICT(swarm_id) DO UPDATE SET
                goal = excluded.goal,
                status = excluded.status,
                max_cost_usd = excluded.max_cost_usd,
                updated_at_ms = excluded.updated_at_ms",
            params![sid, goal, status, max_cost_usd, now],
        )
        .map_err(|e| ArahError::Orchestration(format!("upsert_swarm_run failed: {e}")))?;
        query_swarm_run(&conn, sid)?.ok_or_else(|| {
            ArahError::Orchestration(format!("swarm_run '{sid}' missing after upsert"))
        })
    }

    pub fn get_swarm_run(&self, swarm_id: &str) -> Result<Option<SwarmRunRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        query_swarm_run(&conn, swarm_id)
    }

    pub fn set_swarm_status(&self, swarm_id: &str, status: &str) -> Result<bool> {
        let now = now_ms();
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let changed = conn
            .execute(
                "UPDATE swarm_runs SET status = ?1, updated_at_ms = ?2 WHERE swarm_id = ?3",
                params![status, now, swarm_id],
            )
            .map_err(|e| ArahError::Orchestration(format!("set_swarm_status failed: {e}")))?;
        Ok(changed > 0)
    }

    pub fn mark_swarm_stopped_by_user(&self, swarm_id: &str, stopped: bool) -> Result<bool> {
        let now = now_ms();
        let flag = i64::from(stopped);
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let changed = conn
            .execute(
                "UPDATE swarm_runs
                 SET stopped_by_user = ?1,
                     status = CASE WHEN ?1 = 1 THEN 'stopped' ELSE status END,
                     updated_at_ms = ?2
                 WHERE swarm_id = ?3",
                params![flag, now, swarm_id],
            )
            .map_err(|e| {
                ArahError::Orchestration(format!("mark_swarm_stopped_by_user failed: {e}"))
            })?;
        Ok(changed > 0)
    }

    pub fn increment_swarm_auto_wake(&self, swarm_id: &str) -> Result<i64> {
        let now = now_ms();
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let res = (|| -> Result<i64> {
            let changed = conn
                .execute(
                    "UPDATE swarm_runs SET auto_wake_count = auto_wake_count + 1, updated_at_ms = ?1 WHERE swarm_id = ?2",
                    params![now, swarm_id],
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            if changed == 0 {
                return Err(ArahError::Orchestration(format!(
                    "unknown swarm_id '{swarm_id}'"
                )));
            }
            let count: i64 = conn
                .query_row(
                    "SELECT auto_wake_count FROM swarm_runs WHERE swarm_id = ?1",
                    params![swarm_id],
                    |r| r.get(0),
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            Ok(count)
        })();
        match res {
            Ok(count) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                Ok(count)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    pub fn reset_swarm_auto_wake(&self, swarm_id: &str) -> Result<bool> {
        let now = now_ms();
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let changed = conn
            .execute(
                "UPDATE swarm_runs SET auto_wake_count = 0, updated_at_ms = ?1 WHERE swarm_id = ?2",
                params![now, swarm_id],
            )
            .map_err(|e| ArahError::Orchestration(format!("reset_swarm_auto_wake failed: {e}")))?;
        Ok(changed > 0)
    }

    /// Atomically adds `delta_usd` to `spent_cost_usd` and returns `(spent_usd, budget_exceeded)`.
    /// `budget_exceeded` is `true` when `max_cost_usd > 0.0` and `spent_usd >= max_cost_usd`.
    pub fn add_swarm_cost_usd(&self, swarm_id: &str, delta_usd: f64) -> Result<(f64, bool)> {
        if !delta_usd.is_finite() || delta_usd < 0.0 {
            return Err(ArahError::Orchestration(format!(
                "invalid delta_usd: {delta_usd}"
            )));
        }
        let now = now_ms();
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let res = (|| -> Result<(f64, bool)> {
            let changed = conn
                .execute(
                    "UPDATE swarm_runs SET spent_cost_usd = spent_cost_usd + ?1, updated_at_ms = ?2 WHERE swarm_id = ?3",
                    params![delta_usd, now, swarm_id],
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            if changed == 0 {
                return Err(ArahError::Orchestration(format!(
                    "unknown swarm_id '{swarm_id}'"
                )));
            }
            let (spent, max_cost): (f64, f64) = conn
                .query_row(
                    "SELECT spent_cost_usd, max_cost_usd FROM swarm_runs WHERE swarm_id = ?1",
                    params![swarm_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            let exceeded = max_cost > 0.0 && spent >= max_cost;
            Ok((spent, exceeded))
        })();
        match res {
            Ok(pair) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                Ok(pair)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    /// Acquires file path/glob leases for `owner_actor` inside `swarm_id`.
    /// Rejects patterns with `..` traversal, absolute paths, or NUL bytes.
    /// Rejects with `Ok(Err(LeaseConflict))` if any requested [`LeaseMode::Exclusive`] pattern
    /// overlaps an active [`LeaseMode::Exclusive`] lease held by a different actor.
    pub fn acquire_file_leases(
        &self,
        swarm_id: &str,
        owner_actor: &str,
        patterns: &[String],
        mode: LeaseMode,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<std::result::Result<Vec<SwarmFileLease>, LeaseConflict>> {
        let sid = swarm_id.trim();
        let actor = owner_actor.trim();
        if sid.is_empty() || actor.is_empty() {
            return Err(ArahError::Orchestration(
                "swarm_id and owner_actor must not be empty".into(),
            ));
        }

        let mut normalized = Vec::with_capacity(patterns.len());
        let mut seen = BTreeSet::new();
        for raw in patterns {
            let norm = normalize_lease_pattern(raw)?;
            if seen.insert(norm.clone()) {
                normalized.push(norm);
            }
        }
        if normalized.is_empty() {
            return Ok(Ok(Vec::new()));
        }

        let expires_at_ms = if ttl_ms <= 0 {
            0
        } else {
            now_ms.saturating_add(ttl_ms)
        };

        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let res = (|| -> Result<std::result::Result<Vec<SwarmFileLease>, LeaseConflict>> {
            // Prune expired leases first so stale TTLs never block new claims.
            conn.execute(
                "DELETE FROM swarm_file_leases WHERE swarm_id = ?1 AND expires_at_ms > 0 AND expires_at_ms <= ?2",
                params![sid, now_ms],
            )
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;

            if mode == LeaseMode::Exclusive {
                let mut existing_other: Vec<(String, String, LeaseMode)> = Vec::new();
                {
                    let mut stmt = conn
                        .prepare(
                            "SELECT path_pattern, owner_actor, mode
                             FROM swarm_file_leases
                             WHERE swarm_id = ?1 AND owner_actor != ?2 AND mode = 'exclusive'",
                        )
                        .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![sid, actor], |r| {
                            let pat: String = r.get(0)?;
                            let owner: String = r.get(1)?;
                            let mode_str: String = r.get(2)?;
                            Ok((pat, owner, LeaseMode::parse(&mode_str)))
                        })
                        .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                    for row in rows {
                        existing_other
                            .push(row.map_err(|e| ArahError::Orchestration(e.to_string()))?);
                    }
                }

                for req_pat in &normalized {
                    for (held_pat, held_by, held_mode) in &existing_other {
                        if patterns_overlap(req_pat, held_pat) {
                            return Ok(Err(LeaseConflict {
                                requested_pattern: req_pat.clone(),
                                conflicting_pattern: held_pat.clone(),
                                held_by: held_by.clone(),
                                held_mode: *held_mode,
                            }));
                        }
                    }
                }
            }

            let mut acquired = Vec::with_capacity(normalized.len());
            for pat in normalized {
                conn.execute(
                    "INSERT OR REPLACE INTO swarm_file_leases
                     (swarm_id, path_pattern, owner_actor, mode, acquired_at_ms, expires_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![sid, pat, actor, mode.as_str(), now_ms, expires_at_ms],
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                acquired.push(SwarmFileLease {
                    swarm_id: sid.to_string(),
                    path_pattern: pat,
                    owner_actor: actor.to_string(),
                    mode,
                    acquired_at_ms: now_ms,
                    expires_at_ms,
                });
            }
            Ok(Ok(acquired))
        })();

        match res {
            Ok(Ok(leases)) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                Ok(Ok(leases))
            }
            Ok(Err(conflict)) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Ok(Err(conflict))
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    pub fn release_actor_leases(&self, swarm_id: &str, owner_actor: &str) -> Result<usize> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let deleted = conn
            .execute(
                "DELETE FROM swarm_file_leases WHERE swarm_id = ?1 AND owner_actor = ?2",
                params![swarm_id, owner_actor],
            )
            .map_err(|e| ArahError::Orchestration(format!("release_actor_leases failed: {e}")))?;
        Ok(deleted)
    }

    pub fn list_swarm_leases(&self, swarm_id: &str) -> Result<Vec<SwarmFileLease>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                "SELECT swarm_id, path_pattern, owner_actor, mode, acquired_at_ms, expires_at_ms
                 FROM swarm_file_leases
                 WHERE swarm_id = ?1
                 ORDER BY owner_actor ASC, path_pattern ASC",
            )
            .map_err(|e| ArahError::Orchestration(format!("list_swarm_leases failed: {e}")))?;
        let rows = stmt
            .query_map(params![swarm_id], |r| {
                let mode_str: String = r.get(3)?;
                Ok(SwarmFileLease {
                    swarm_id: r.get(0)?,
                    path_pattern: r.get(1)?,
                    owner_actor: r.get(2)?,
                    mode: LeaseMode::parse(&mode_str),
                    acquired_at_ms: r.get(4)?,
                    expires_at_ms: r.get(5)?,
                })
            })
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| ArahError::Orchestration(e.to_string()))?);
        }
        Ok(out)
    }

    /// Enforces write-lease isolation for `actor` writing `rel_path` in `swarm_id`:
    /// - Rejects `..` traversal, absolute paths, NUL bytes, and empty paths.
    /// - If no active leases exist for `swarm_id`, allows (unscoped single-actor fallback).
    /// - Always denies if another actor holds an active `Exclusive` lease matching `rel_path`.
    /// - If `actor` holds one or more active `Exclusive` leases in `swarm_id`, `rel_path` MUST
    ///   match at least one of `actor`'s own `Exclusive` lease patterns.
    pub fn check_write_lease(
        &self,
        swarm_id: &str,
        actor: &str,
        rel_path: &str,
        now_ms: i64,
    ) -> Result<std::result::Result<(), String>> {
        let norm_path = match normalize_rel_file_path(rel_path) {
            Ok(p) => p,
            Err(reason) => return Ok(Err(reason)),
        };

        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let mut active: Vec<SwarmFileLease> = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT swarm_id, path_pattern, owner_actor, mode, acquired_at_ms, expires_at_ms
                     FROM swarm_file_leases
                     WHERE swarm_id = ?1 AND (expires_at_ms = 0 OR expires_at_ms > ?2)
                     ORDER BY owner_actor ASC, path_pattern ASC",
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            let rows = stmt
                .query_map(params![swarm_id, now_ms], |r| {
                    let mode_str: String = r.get(3)?;
                    Ok(SwarmFileLease {
                        swarm_id: r.get(0)?,
                        path_pattern: r.get(1)?,
                        owner_actor: r.get(2)?,
                        mode: LeaseMode::parse(&mode_str),
                        acquired_at_ms: r.get(4)?,
                        expires_at_ms: r.get(5)?,
                    })
                })
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            for r in rows {
                active.push(r.map_err(|e| ArahError::Orchestration(e.to_string()))?);
            }
        }

        if active.is_empty() {
            return Ok(Ok(()));
        }

        for lease in &active {
            if lease.mode == LeaseMode::Exclusive
                && lease.owner_actor != actor
                && pattern_matches_path(&lease.path_pattern, &norm_path)
            {
                return Ok(Err(format!(
                    "write to '{norm_path}' blocked: exclusive lease '{}' is held by '{}'",
                    lease.path_pattern, lease.owner_actor
                )));
            }
        }

        let own_exclusive: Vec<&str> = active
            .iter()
            .filter(|l| l.mode == LeaseMode::Exclusive && l.owner_actor == actor)
            .map(|l| l.path_pattern.as_str())
            .collect();

        if !own_exclusive.is_empty()
            && !own_exclusive
                .iter()
                .any(|pat| pattern_matches_path(pat, &norm_path))
        {
            return Ok(Err(format!(
                "write to '{norm_path}' blocked: outside actor '{actor}' exclusive lease scope ({})",
                own_exclusive.join(", ")
            )));
        }

        Ok(Ok(()))
    }

    /// Atomically inserts a command receipt if `(swarm_id, request_id)` is absent.
    /// Returns `(true, result_json)` when newly inserted, or `(false, stored_result_json)`
    /// when a duplicate `request_id` replays the original stored receipt.
    pub fn record_command_receipt_if_absent(
        &self,
        swarm_id: &str,
        request_id: &str,
        kind: &str,
        result_json: &str,
        now_ms: i64,
    ) -> Result<(bool, String)> {
        let sid = swarm_id.trim();
        let rid = request_id.trim();
        if sid.is_empty() || rid.is_empty() {
            return Err(ArahError::Orchestration(
                "swarm_id and request_id must not be empty".into(),
            ));
        }
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let res = (|| -> Result<(bool, String)> {
            let changed = conn
                .execute(
                    "INSERT OR IGNORE INTO swarm_command_receipts
                     (swarm_id, request_id, kind, result_json, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![sid, rid, kind, result_json, now_ms],
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            if changed == 1 {
                return Ok((true, result_json.to_string()));
            }
            let stored: String = conn
                .query_row(
                    "SELECT result_json FROM swarm_command_receipts WHERE swarm_id = ?1 AND request_id = ?2",
                    params![sid, rid],
                    |r| r.get(0),
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            Ok((false, stored))
        })();
        match res {
            Ok(pair) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                Ok(pair)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn
        .prepare(&pragma)
        .map_err(|e| ArahError::Orchestration(format!("table_info({table}) failed: {e}")))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| ArahError::Orchestration(e.to_string()))?;
    for r in rows {
        if r.map_err(|e| ArahError::Orchestration(e.to_string()))? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn map_task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    let deps_raw: String = row.get(4)?;
    let status_raw: String = row.get(5)?;
    Ok(TaskRecord {
        task_id: row.get(0)?,
        run_id: row.get(1)?,
        title: row.get(2)?,
        agent_id: row.get(3)?,
        depends_on: serde_json::from_str(&deps_raw).unwrap_or_default(),
        status: TaskStatus::parse(&status_raw),
        output_summary: row.get(6)?,
        revision: row.get(7)?,
    })
}

fn query_swarm_run(conn: &Connection, swarm_id: &str) -> Result<Option<SwarmRunRecord>> {
    conn.query_row(
        "SELECT swarm_id, goal, status, max_cost_usd, spent_cost_usd, stopped_by_user, auto_wake_count, created_at_ms, updated_at_ms
         FROM swarm_runs
         WHERE swarm_id = ?1",
        params![swarm_id],
        |r| {
            let stopped_int: i64 = r.get(5)?;
            Ok(SwarmRunRecord {
                swarm_id: r.get(0)?,
                goal: r.get(1)?,
                status: r.get(2)?,
                max_cost_usd: r.get(3)?,
                spent_cost_usd: r.get(4)?,
                stopped_by_user: stopped_int != 0,
                auto_wake_count: r.get(6)?,
                created_at_ms: r.get(7)?,
                updated_at_ms: r.get(8)?,
            })
        },
    )
    .optional()
    .map_err(|e| ArahError::Orchestration(format!("get_swarm_run failed: {e}")))
}

fn promote_ready_tasks(conn: &Connection) -> Result<Vec<String>> {
    let mut done_set = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT task_id FROM tasks WHERE status = 'done'")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        for r in rows {
            done_set.insert(r.map_err(|e| ArahError::Orchestration(e.to_string()))?);
        }
    }

    let mut pending: Vec<(String, Vec<String>)> = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT task_id, depends_on FROM tasks WHERE status = 'pending'")
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                let tid: String = r.get(0)?;
                let raw: String = r.get(1)?;
                Ok((
                    tid,
                    serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default(),
                ))
            })
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
        for r in rows {
            pending.push(r.map_err(|e| ArahError::Orchestration(e.to_string()))?);
        }
    }

    let mut promoted = Vec::new();
    for (tid, deps) in pending {
        if deps.iter().all(|d| done_set.contains(d)) {
            conn.execute(
                "UPDATE tasks SET status = 'ready', revision = revision + 1 WHERE task_id = ?1",
                params![tid],
            )
            .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            promoted.push(tid);
        }
    }
    Ok(promoted)
}

fn normalize_common_rel(raw: &str, allow_wildcards: bool) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".into());
    }
    if trimmed.contains('\0') {
        return Err("path must not contain NUL bytes".into());
    }
    let slashed = trimmed.replace('\\', "/");
    if slashed.starts_with('/') {
        return Err(format!(
            "absolute path '{raw}' is not allowed in swarm leases"
        ));
    }
    if slashed.len() >= 2
        && slashed.as_bytes()[0].is_ascii_alphabetic()
        && slashed.as_bytes()[1] == b':'
    {
        return Err(format!(
            "drive-qualified path '{raw}' is not allowed in swarm leases"
        ));
    }
    let trailing_slash = slashed.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in slashed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("parent traversal '..' is forbidden in '{raw}'"));
        }
        if !allow_wildcards && (seg.contains('*') || seg.contains('?')) {
            return Err(format!(
                "wildcard characters are not allowed in file path '{raw}'"
            ));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(format!("path '{raw}' normalizes to empty"));
    }
    if allow_wildcards && trailing_slash && parts.last().copied() != Some("**") {
        parts.push("**");
    }
    Ok(parts.join("/"))
}

fn normalize_lease_pattern(raw: &str) -> Result<String> {
    normalize_common_rel(raw, true).map_err(ArahError::Security)
}

fn normalize_rel_file_path(raw: &str) -> std::result::Result<String, String> {
    normalize_common_rel(raw, false)
}

fn pattern_has_wildcards(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

fn expanded_pattern_segments(pattern: &str) -> Vec<&str> {
    let mut segs: Vec<&str> = pattern.split('/').collect();
    // A wildcard-free path prefix (e.g. `crates/arah-tui`) covers both itself and descendants.
    if !pattern_has_wildcards(pattern) {
        segs.push("**");
    }
    segs
}

fn seg_matches_literal(pat: &str, lit: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = lit.chars().collect();
    let mut dp = vec![vec![false; s.len() + 1]; p.len() + 1];
    dp[p.len()][s.len()] = true;
    for i in (0..p.len()).rev() {
        if p[i] == '*' {
            dp[i][s.len()] = dp[i + 1][s.len()];
        }
    }
    for i in (0..p.len()).rev() {
        for j in (0..s.len()).rev() {
            dp[i][j] = match p[i] {
                '*' => dp[i + 1][j] || dp[i][j + 1],
                '?' => dp[i + 1][j + 1],
                c => c == s[j] && dp[i + 1][j + 1],
            };
        }
    }
    dp[0][0]
}

fn seg_globs_overlap(a: &str, b: &str) -> bool {
    let ca: Vec<char> = a.chars().collect();
    let cb: Vec<char> = b.chars().collect();
    let mut dp = vec![vec![false; cb.len() + 1]; ca.len() + 1];
    dp[ca.len()][cb.len()] = true;
    for i in (0..ca.len()).rev() {
        if ca[i] == '*' {
            dp[i][cb.len()] = dp[i + 1][cb.len()];
        }
    }
    for j in (0..cb.len()).rev() {
        if cb[j] == '*' {
            dp[ca.len()][j] = dp[ca.len()][j + 1];
        }
    }
    for i in (0..ca.len()).rev() {
        for j in (0..cb.len()).rev() {
            dp[i][j] = if ca[i] == '*' || cb[j] == '*' {
                dp[i + 1][j] || dp[i][j + 1]
            } else if ca[i] == '?' || cb[j] == '?' || ca[i] == cb[j] {
                dp[i + 1][j + 1]
            } else {
                false
            };
        }
    }
    dp[0][0]
}

fn pattern_matches_path(pattern: &str, norm_rel_path: &str) -> bool {
    let psegs = expanded_pattern_segments(pattern);
    let tsegs: Vec<&str> = norm_rel_path.split('/').collect();
    let mut dp = vec![vec![false; tsegs.len() + 1]; psegs.len() + 1];
    dp[psegs.len()][tsegs.len()] = true;
    for i in (0..psegs.len()).rev() {
        if psegs[i] == "**" {
            dp[i][tsegs.len()] = dp[i + 1][tsegs.len()];
        }
    }
    for i in (0..psegs.len()).rev() {
        for j in (0..tsegs.len()).rev() {
            dp[i][j] = if psegs[i] == "**" {
                dp[i + 1][j] || dp[i][j + 1]
            } else {
                seg_matches_literal(psegs[i], tsegs[j]) && dp[i + 1][j + 1]
            };
        }
    }
    dp[0][0]
}

fn patterns_overlap(pat_a: &str, pat_b: &str) -> bool {
    let sa = expanded_pattern_segments(pat_a);
    let sb = expanded_pattern_segments(pat_b);
    let mut dp = vec![vec![false; sb.len() + 1]; sa.len() + 1];
    dp[sa.len()][sb.len()] = true;
    for i in (0..sa.len()).rev() {
        if sa[i] == "**" {
            dp[i][sb.len()] = dp[i + 1][sb.len()];
        }
    }
    for j in (0..sb.len()).rev() {
        if sb[j] == "**" {
            dp[sa.len()][j] = dp[sa.len()][j + 1];
        }
    }
    for i in (0..sa.len()).rev() {
        for j in (0..sb.len()).rev() {
            dp[i][j] = if sa[i] == "**" || sb[j] == "**" {
                dp[i + 1][j] || dp[i][j + 1]
            } else {
                seg_globs_overlap(sa[i], sb[j]) && dp[i + 1][j + 1]
            };
        }
    }
    dp[0][0]
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn task_status_new_variants_serialize_as_expected() {
        assert_eq!(
            serde_json::to_string(&TaskStatus::FinishedUnverified).unwrap(),
            "\"finished_unverified\""
        );
        assert_eq!(
            serde_json::to_string(&TaskStatus::CircuitBroken).unwrap(),
            "\"circuit_broken\""
        );
        assert_eq!(
            serde_json::from_str::<TaskStatus>("\"finished_unverified\"").unwrap(),
            TaskStatus::FinishedUnverified
        );
        assert_eq!(
            serde_json::from_str::<TaskStatus>("\"circuit_broken\"").unwrap(),
            TaskStatus::CircuitBroken
        );
    }

    #[test]
    fn cas_status_tracks_revision_detects_conflict_and_promotes_dependents() {
        let tmp = TempDir::new().unwrap();
        let dag = OrchestrationDAG::open(tmp.path().join("dag.sqlite")).unwrap();
        let run_id = dag.create_run(Some("run_cas"), "cas test").unwrap();

        let t1 = dag
            .create_task(&run_id, Some("t1"), "Author step", "author", &[])
            .unwrap();
        assert_eq!(t1.revision, 0);
        assert_eq!(t1.status, TaskStatus::Ready);

        let t2 = dag
            .create_task(&run_id, Some("t2"), "Downstream", "author", &["t1".into()])
            .unwrap();
        assert_eq!(t2.status, TaskStatus::Pending);

        // Move t1 Ready -> Running (rev 0 -> 1)
        let rev1 = dag
            .compare_and_swap_status("t1", 0, TaskStatus::Running, None)
            .unwrap();
        assert_eq!(rev1, Some(1));

        // Stale CAS with expected_revision = 0 MUST fail with Ok(None)
        let stale = dag
            .compare_and_swap_status("t1", 0, TaskStatus::Failed, Some("{\"err\":true}"))
            .unwrap();
        assert_eq!(stale, None);

        // Author completes -> FinishedUnverified with receipt (rev 1 -> 2)
        let rev2 = dag
            .compare_and_swap_status(
                "t1",
                1,
                TaskStatus::FinishedUnverified,
                Some("{\"receipt\":\"sha256:abc\"}"),
            )
            .unwrap();
        assert_eq!(rev2, Some(2));

        // Downstream t2 must STILL be Pending while t1 is FinishedUnverified!
        assert_eq!(
            dag.get_task("t2").unwrap().unwrap().status,
            TaskStatus::Pending
        );

        // Verifier certifies -> Done (rev 2 -> 3), promoting t2 to Ready!
        let rev3 = dag
            .compare_and_swap_status("t1", 2, TaskStatus::Done, None)
            .unwrap();
        assert_eq!(rev3, Some(3));
        let t1_final = dag.get_task("t1").unwrap().unwrap();
        assert_eq!(t1_final.status, TaskStatus::Done);
        assert_eq!(t1_final.revision, 3);
        assert_eq!(
            t1_final.output_summary.as_deref(),
            Some("{\"receipt\":\"sha256:abc\"}")
        );
        assert_eq!(
            dag.get_task("t2").unwrap().unwrap().status,
            TaskStatus::Ready
        );

        // CircuitBroken transition works too
        let t2_rev = dag.get_task("t2").unwrap().unwrap().revision;
        let rev_cb = dag
            .compare_and_swap_status(
                "t2",
                t2_rev,
                TaskStatus::CircuitBroken,
                Some("{\"reason\":\"budget_exhausted\"}"),
            )
            .unwrap();
        assert_eq!(rev_cb, Some(t2_rev + 1));
        assert_eq!(
            dag.get_task("t2").unwrap().unwrap().status,
            TaskStatus::CircuitBroken
        );
    }

    #[test]
    fn legacy_database_without_revision_column_migrates_cleanly() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("legacy.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE runs (
                    run_id TEXT PRIMARY KEY,
                    goal TEXT NOT NULL,
                    created_ms INTEGER NOT NULL
                );
                CREATE TABLE tasks (
                    task_id TEXT PRIMARY KEY,
                    run_id TEXT NOT NULL REFERENCES runs(run_id),
                    title TEXT NOT NULL,
                    agent_id TEXT NOT NULL,
                    depends_on TEXT NOT NULL,
                    status TEXT NOT NULL,
                    output_summary TEXT
                );
                CREATE TABLE decision_gates (
                    gate_id TEXT PRIMARY KEY,
                    run_id TEXT NOT NULL REFERENCES runs(run_id),
                    prompt TEXT NOT NULL,
                    winner TEXT,
                    decided_by TEXT,
                    decided_ms INTEGER
                );
                INSERT INTO runs (run_id, goal, created_ms) VALUES ('r_old', 'legacy', 100);
                INSERT INTO tasks (task_id, run_id, title, agent_id, depends_on, status, output_summary)
                    VALUES ('t_old', 'r_old', 'Old Task', 'agent', '[]', 'ready', NULL);
                ",
            )
            .unwrap();
        }

        let dag = OrchestrationDAG::open(&db_path).unwrap();
        let old = dag.get_task("t_old").unwrap().unwrap();
        assert_eq!(old.revision, 0);
        assert_eq!(old.status, TaskStatus::Ready);
        let new_rev = dag
            .compare_and_swap_status("t_old", 0, TaskStatus::Done, Some("migrated"))
            .unwrap();
        assert_eq!(new_rev, Some(1));
    }

    #[test]
    fn file_leases_enforce_overlap_scope_ttl_and_reject_traversal() {
        let tmp = TempDir::new().unwrap();
        let dag = OrchestrationDAG::open(tmp.path().join("leases.sqlite")).unwrap();

        // Unscoped fallback when no leases exist for swarm
        assert!(
            dag.check_write_lease("sw1", "w1", "crates/arah-core/src/lib.rs", 1000)
                .unwrap()
                .is_ok()
        );

        // Reject `..` traversal in lease pattern acquisition
        assert!(
            dag.acquire_file_leases(
                "sw1",
                "w1",
                &["../secrets.txt".into()],
                LeaseMode::Exclusive,
                1000,
                0,
            )
            .is_err()
        );
        assert!(
            dag.acquire_file_leases(
                "sw1",
                "w1",
                &["crates/../../etc/passwd".into()],
                LeaseMode::Exclusive,
                1000,
                0,
            )
            .is_err()
        );
        assert!(
            dag.acquire_file_leases(
                "sw1",
                "w1",
                &["/etc/passwd".into()],
                LeaseMode::Exclusive,
                1000,
                0,
            )
            .is_err()
        );

        // Acquire disjoint exclusive leases
        let w1_leases = dag
            .acquire_file_leases(
                "sw1",
                "w1",
                &[
                    "./crates/arah-runtime/src/dag.rs".into(),
                    "crates/arah-tui/**".into(),
                ],
                LeaseMode::Exclusive,
                1000,
                0,
            )
            .unwrap()
            .unwrap();
        assert_eq!(w1_leases.len(), 2);
        assert_eq!(w1_leases[0].path_pattern, "crates/arah-runtime/src/dag.rs");

        // Non-overlapping exclusive lease for w2 succeeds
        let w2_ok = dag
            .acquire_file_leases(
                "sw1",
                "w2",
                &[
                    "crates/arah-runtime/src/swarm_worktree.rs".into(),
                    "crates/arah-tui-extra/**".into(),
                ],
                LeaseMode::Exclusive,
                1000,
                0,
            )
            .unwrap();
        assert!(w2_ok.is_ok());

        // Overlapping exclusive lease for w3 against glob/prefix fails with LeaseConflict
        let conflict = dag
            .acquire_file_leases(
                "sw1",
                "w3",
                &["crates/arah-tui/src/app.rs".into()],
                LeaseMode::Exclusive,
                1000,
                0,
            )
            .unwrap()
            .unwrap_err();
        assert_eq!(conflict.held_by, "w1");
        assert_eq!(conflict.conflicting_pattern, "crates/arah-tui/**");

        // Glob overlap tests: *.rs vs *.toml disjoint, *_test.rs vs dag_*.rs overlap
        assert!(!patterns_overlap(
            "crates/arah-core/src/*.rs",
            "crates/arah-core/src/*.toml"
        ));
        assert!(patterns_overlap(
            "crates/arah-core/src/*_test.rs",
            "crates/arah-core/src/dag_*.rs"
        ));

        // SharedRead does not conflict with Exclusive
        assert!(
            dag.acquire_file_leases(
                "sw1",
                "verifier",
                &["crates/arah-tui/**".into()],
                LeaseMode::SharedRead,
                1000,
                0,
            )
            .unwrap()
            .is_ok()
        );

        // Write enforcement:
        // w1 can write inside own scope (with ./ prefix normalized)
        assert!(
            dag.check_write_lease("sw1", "w1", "./crates/arah-runtime/src/dag.rs", 1000)
                .unwrap()
                .is_ok()
        );
        assert!(
            dag.check_write_lease("sw1", "w1", "crates/arah-tui/src/pane.rs", 1000)
                .unwrap()
                .is_ok()
        );
        // w1 cannot write outside own scope (even to unleased file)
        let outside = dag
            .check_write_lease("sw1", "w1", "README.md", 1000)
            .unwrap();
        assert!(outside.is_err());
        // w1 cannot write to w2's leased file
        let stolen = dag
            .check_write_lease(
                "sw1",
                "w1",
                "crates/arah-runtime/src/swarm_worktree.rs",
                1000,
            )
            .unwrap();
        assert!(stolen.is_err());
        // Unleased actor w3 cannot write to w1's leased file
        let blocked_other = dag
            .check_write_lease("sw1", "w3", "crates/arah-tui/src/pane.rs", 1000)
            .unwrap();
        assert!(blocked_other.is_err());
        // `..` traversal in check_write_lease is rejected
        assert!(
            dag.check_write_lease("sw1", "w1", "crates/arah-tui/../../Cargo.toml", 1000)
                .unwrap()
                .is_err()
        );

        // TTL expiry allows another actor to claim after expiration
        dag.acquire_file_leases(
            "sw2",
            "w1",
            &["docs/**".into()],
            LeaseMode::Exclusive,
            1000,
            500,
        )
        .unwrap()
        .unwrap();
        assert!(
            dag.acquire_file_leases(
                "sw2",
                "w2",
                &["docs/guide.md".into()],
                LeaseMode::Exclusive,
                1400,
                500,
            )
            .unwrap()
            .is_err()
        );
        assert!(
            dag.acquire_file_leases(
                "sw2",
                "w2",
                &["docs/guide.md".into()],
                LeaseMode::Exclusive,
                1500,
                500,
            )
            .unwrap()
            .is_ok()
        );

        // Release frees leases cleanly
        assert_eq!(dag.release_actor_leases("sw1", "w1").unwrap(), 2);
        let remaining = dag.list_swarm_leases("sw1").unwrap();
        assert!(remaining.iter().all(|l| l.owner_actor != "w1"));
    }

    #[test]
    fn swarm_run_cost_budget_auto_wake_and_idempotent_receipts() {
        let tmp = TempDir::new().unwrap();
        let dag = OrchestrationDAG::open(tmp.path().join("swarm.sqlite")).unwrap();

        let rec = dag
            .upsert_swarm_run("sw_budget", "Implement v0.5.2", "active", 2.0)
            .unwrap();
        assert_eq!(rec.status, "active");
        assert_eq!(rec.max_cost_usd, 2.0);
        assert_eq!(rec.spent_cost_usd, 0.0);
        assert!(!rec.stopped_by_user);
        assert_eq!(rec.auto_wake_count, 0);

        let (spent1, over1) = dag.add_swarm_cost_usd("sw_budget", 0.75).unwrap();
        assert!((spent1 - 0.75).abs() < 1e-9);
        assert!(!over1);

        let (spent2, over2) = dag.add_swarm_cost_usd("sw_budget", 1.30).unwrap();
        assert!((spent2 - 2.05).abs() < 1e-9);
        assert!(over2);

        // Unbounded budget (max_cost_usd == 0.0) never trips budget_exceeded
        dag.upsert_swarm_run("sw_unbounded", "Unlimited", "active", 0.0)
            .unwrap();
        let (spent_u, over_u) = dag.add_swarm_cost_usd("sw_unbounded", 999.0).unwrap();
        assert!((spent_u - 999.0).abs() < 1e-9);
        assert!(!over_u);

        // Auto-wake counters and stop flag
        assert_eq!(dag.increment_swarm_auto_wake("sw_budget").unwrap(), 1);
        assert_eq!(dag.increment_swarm_auto_wake("sw_budget").unwrap(), 2);
        assert!(dag.reset_swarm_auto_wake("sw_budget").unwrap());
        assert_eq!(
            dag.get_swarm_run("sw_budget")
                .unwrap()
                .unwrap()
                .auto_wake_count,
            0
        );
        assert!(dag.mark_swarm_stopped_by_user("sw_budget", true).unwrap());
        let stopped = dag.get_swarm_run("sw_budget").unwrap().unwrap();
        assert!(stopped.stopped_by_user);
        assert_eq!(stopped.status, "stopped");
        assert!(dag.set_swarm_status("sw_budget", "completed").unwrap());
        assert_eq!(
            dag.get_swarm_run("sw_budget").unwrap().unwrap().status,
            "completed"
        );

        // Idempotent command receipts
        let (ins1, body1) = dag
            .record_command_receipt_if_absent(
                "sw_budget",
                "req_001",
                "spawn_worker",
                "{\"worker\":\"builder-1\"}",
                5000,
            )
            .unwrap();
        assert!(ins1);
        assert_eq!(body1, "{\"worker\":\"builder-1\"}");

        // Duplicate request_id returns original stored receipt without overwriting!
        let (ins2, body2) = dag
            .record_command_receipt_if_absent(
                "sw_budget",
                "req_001",
                "spawn_worker",
                "{\"worker\":\"builder-2-duplicate\"}",
                6000,
            )
            .unwrap();
        assert!(!ins2);
        assert_eq!(body2, "{\"worker\":\"builder-1\"}");
    }
}
