//! SQLite WAL `OrchestrationDAG` (Orca-inspired):
//! - `Run` & `Task` diamond DAG promotion (`Pending -> Ready -> Running -> Done | Failed`)
//! - `Dispatch` proven-exit states: `Running`, `Settled`, `Ended`, `Destroyed`, `AbandonedUnverified`
//! - Coalesced agent inbox messages
//! - Atomic first-write-wins `DecisionGate`

use std::collections::BTreeSet;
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
    Done,
    Failed,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "ready" => Self::Ready,
            "running" => Self::Running,
            "done" => Self::Done,
            "failed" => Self::Failed,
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
                output_summary TEXT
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
            ",
        )
        .map_err(|e| ArahError::Orchestration(format!("sqlite schema init failed: {e}")))?;
        // Forward-compatible migration for pre-existing DBs lacking `expires_at_ms`
        let _ = conn.execute(
            "ALTER TABLE decision_gates ADD COLUMN expires_at_ms INTEGER",
            [],
        );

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
            "INSERT INTO tasks (task_id, run_id, title, agent_id, depends_on, status, output_summary) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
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
        })
    }

    pub fn list_tasks(&self, run_id: Option<&str>) -> Result<Vec<TaskRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ArahError::Orchestration("sqlite lock poisoned".into()))?;
        let mut out = Vec::new();
        let sql = if run_id.is_some() {
            "SELECT task_id, run_id, title, agent_id, depends_on, status, output_summary FROM tasks WHERE run_id = ?1 ORDER BY rowid ASC"
        } else {
            "SELECT task_id, run_id, title, agent_id, depends_on, status, output_summary FROM tasks ORDER BY rowid ASC"
        };
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| ArahError::Orchestration(format!("list_tasks prepare failed: {e}")))?;

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<TaskRecord> {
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
            })
        };

        if let Some(rid) = run_id {
            let rows = stmt
                .query_map(params![rid], map_row)
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| ArahError::Orchestration(e.to_string()))?);
            }
        } else {
            let rows = stmt
                .query_map([], map_row)
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| ArahError::Orchestration(e.to_string()))?);
            }
        }
        Ok(out)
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
                    "UPDATE tasks SET status = 'running' WHERE task_id = ?1 AND status = 'ready'",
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
                "UPDATE tasks SET status = 'ready' WHERE task_id IN (SELECT task_id FROM dispatches WHERE status = 'running')",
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
            "UPDATE tasks SET status = ?1, output_summary = ?2 WHERE task_id = ?3",
            params![new_task_status.as_str(), proof_note, task_id],
        )
        .map_err(|e| ArahError::Orchestration(e.to_string()))?;

        // Promote any pending tasks whose dependencies are ALL Done!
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
                    "UPDATE tasks SET status = 'ready' WHERE task_id = ?1",
                    params![tid],
                )
                .map_err(|e| ArahError::Orchestration(e.to_string()))?;
                promoted.push(tid);
            }
        }
        Ok(promoted)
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
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
