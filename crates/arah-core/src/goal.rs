//! Durable crash-safe `/goal` state machine stored atomically at `<workspace>/.arah-agent/goal.json`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use arah_types::{ArahError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Paused,
    Completed,
    Blocked,
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalCriterion {
    pub id: String,
    pub description: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalRecord {
    pub id: String,
    pub objective: String,
    #[serde(default)]
    pub checklist: Vec<GoalCriterion>,
    pub status: GoalStatus,
    #[serde(default)]
    pub rounds_used: usize,
    pub max_rounds: usize,
    #[serde(default)]
    pub stall_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_activity_digests: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_reason: Option<String>,
    #[serde(default)]
    pub updated_ms: u64,
}

/// Crash-safe persistent store for durable `/goal` runs at `<workspace>/.arah-agent/goal.json`.
#[derive(Debug, Clone)]
pub struct GoalStore {
    path: PathBuf,
    current: Option<GoalRecord>,
}

impl GoalStore {
    /// Opens `<workspace>/.arah-agent/goal.json` if present, gracefully recovering to empty state
    /// if the file is missing or corrupted.
    pub fn open(workspace: &Path) -> Self {
        let path = workspace.join(".arah-agent").join("goal.json");
        let current = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<GoalRecord>(&raw).ok());
        Self { path, current }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reloads the goal record from `<workspace>/.arah-agent/goal.json` so writes from
    /// out-of-process MCP subprocesses (e.g. `arah-agent mcp`) are immediately visible.
    pub fn reload_from_disk(&mut self) {
        match fs::read_to_string(&self.path) {
            Ok(raw) => {
                if let Ok(rec) = serde_json::from_str::<GoalRecord>(&raw) {
                    self.current = Some(rec);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.current = None;
            }
            Err(_) => {}
        }
    }

    pub fn current(&self) -> Option<&GoalRecord> {
        self.current.as_ref()
    }

    /// Returns `Some(&objective)` if and only if a goal is set and `status == GoalStatus::Active`.
    pub fn active_objective(&self) -> Option<&str> {
        self.current
            .as_ref()
            .filter(|rec| rec.status == GoalStatus::Active)
            .map(|rec| rec.objective.as_str())
    }

    /// Creates a fresh `Active` goal record, resets round & stall counters, and persists atomically.
    pub fn set_objective(
        &mut self,
        objective: impl Into<String>,
        max_rounds: usize,
    ) -> Result<GoalRecord> {
        let objective_str = objective.into().trim().to_string();
        if objective_str.is_empty() {
            return Err(ArahError::Runtime("goal objective cannot be empty".into()));
        }
        let rec = GoalRecord {
            id: format!("goal_{}", Uuid::new_v4().simple()),
            objective: objective_str,
            checklist: Vec::new(),
            status: GoalStatus::Active,
            rounds_used: 0,
            max_rounds: max_rounds.clamp(1, 100),
            stall_count: 0,
            last_activity_digest: None,
            recent_activity_digests: Vec::new(),
            completion_summary: None,
            blocker_reason: None,
            updated_ms: now_ms(),
        };
        persist_goal_atomic(&self.path, &rec)?;
        self.current = Some(rec.clone());
        Ok(rec)
    }

    /// Replaces the current goal's acceptance checklist and persists atomically.
    pub fn update_checklist(&mut self, checklist: Vec<GoalCriterion>) -> Result<GoalRecord> {
        self.reload_from_disk();
        let mut next = self
            .current
            .clone()
            .ok_or_else(|| ArahError::Runtime("no goal set; set an objective first".into()))?;
        next.checklist = checklist;
        next.updated_ms = now_ms();
        persist_goal_atomic(&self.path, &next)?;
        self.current = Some(next.clone());
        Ok(next)
    }

    /// Transitions the current goal to `Completed` with a verified summary and persists atomically.
    pub fn mark_completed(&mut self, summary: impl Into<String>) -> Result<GoalRecord> {
        self.reload_from_disk();
        let mut next = self
            .current
            .clone()
            .ok_or_else(|| ArahError::Runtime("no goal set; set an objective first".into()))?;
        next.status = GoalStatus::Completed;
        next.completion_summary = Some(summary.into().trim().to_string());
        next.blocker_reason = None;
        next.updated_ms = now_ms();
        persist_goal_atomic(&self.path, &next)?;
        self.current = Some(next.clone());
        Ok(next)
    }

    /// Transitions the current goal to `Blocked` with a concrete blocker reason and persists atomically.
    pub fn mark_blocked(&mut self, reason: impl Into<String>) -> Result<GoalRecord> {
        self.reload_from_disk();
        let mut next = self
            .current
            .clone()
            .ok_or_else(|| ArahError::Runtime("no goal set; set an objective first".into()))?;
        next.status = GoalStatus::Blocked;
        next.blocker_reason = Some(reason.into().trim().to_string());
        next.updated_ms = now_ms();
        persist_goal_atomic(&self.path, &next)?;
        self.current = Some(next.clone());
        Ok(next)
    }

    /// Pauses an active goal (returns `Ok(None)` if no goal exists).
    pub fn pause(&mut self) -> Result<Option<GoalRecord>> {
        self.reload_from_disk();
        let Some(mut next) = self.current.clone() else {
            return Ok(None);
        };
        if next.status == GoalStatus::Active {
            next.status = GoalStatus::Paused;
            next.updated_ms = now_ms();
            persist_goal_atomic(&self.path, &next)?;
            self.current = Some(next.clone());
        }
        Ok(Some(next))
    }

    /// Resumes a paused/blocked/completed goal back to `Active`, resetting `stall_count = 0`,
    /// clearing oscillation history, and extending `max_rounds` when previous rounds were exhausted.
    pub fn resume(&mut self) -> Result<Option<GoalRecord>> {
        self.reload_from_disk();
        let Some(mut next) = self.current.clone() else {
            return Ok(None);
        };
        if next.rounds_used >= next.max_rounds {
            let fresh_window = next.max_rounds.clamp(5, 20);
            next.max_rounds = next.rounds_used.saturating_add(fresh_window);
        }
        next.status = GoalStatus::Active;
        next.stall_count = 0;
        next.last_activity_digest = None;
        next.recent_activity_digests.clear();
        next.blocker_reason = None;
        next.completion_summary = None;
        next.updated_ms = now_ms();
        persist_goal_atomic(&self.path, &next)?;
        self.current = Some(next.clone());
        Ok(Some(next))
    }

    /// Removes `<workspace>/.arah-agent/goal.json` BEFORE clearing in-memory state so a disk
    /// failure never leaves memory and disk diverged.
    pub fn clear(&mut self) -> Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        self.current = None;
        Ok(())
    }

    /// Records one completed continuation round, updating `rounds_used` and `stall_count` based on
    /// whether new verifiable tool/workspace activity occurred (catching both identical repeats
    /// and 2-step `A -> B -> A -> B` oscillations via a bounded 4-entry digest ring), persists
    /// atomically, and returns `(rounds_used, stall_count)`.
    pub fn record_round_activity(&mut self, activity_digest: &str) -> Result<(usize, usize)> {
        self.reload_from_disk();
        let mut next = self
            .current
            .clone()
            .ok_or_else(|| ArahError::Runtime("no goal set; set an objective first".into()))?;
        next.rounds_used = next.rounds_used.saturating_add(1);
        let digest = activity_digest.trim();
        let repeated = !digest.is_empty()
            && (next.last_activity_digest.as_deref() == Some(digest)
                || next.recent_activity_digests.iter().any(|d| d == digest));
        if digest.is_empty() || repeated {
            next.stall_count = next.stall_count.saturating_add(1);
        } else {
            next.stall_count = 0;
            next.last_activity_digest = Some(digest.to_string());
            next.recent_activity_digests.push(digest.to_string());
            if next.recent_activity_digests.len() > 4 {
                let excess = next.recent_activity_digests.len() - 4;
                next.recent_activity_digests.drain(0..excess);
            }
        }
        next.updated_ms = now_ms();
        persist_goal_atomic(&self.path, &next)?;
        let out = (next.rounds_used, next.stall_count);
        self.current = Some(next);
        Ok(out)
    }

    /// Renders a concise objective, status, and checklist summary for system/continuation prompts
    /// without leaking round-budget denominators (`/{max_rounds}`).
    pub fn render_goal_brief(&self) -> Option<String> {
        let fresh_disk = match fs::read_to_string(&self.path) {
            Ok(raw) => serde_json::from_str::<GoalRecord>(&raw).ok(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => None,
        };
        let rec = fresh_disk.as_ref().or(self.current.as_ref())?;
        let mut lines = vec![
            format!("[GOAL {} | status={}]", rec.id, rec.status.as_str()),
            format!("Objective: {}", rec.objective),
        ];
        if !rec.checklist.is_empty() {
            let done_cnt = rec.checklist.iter().filter(|c| c.done).count();
            lines.push(format!("Checklist ({done_cnt}/{}):", rec.checklist.len()));
            for item in &rec.checklist {
                let box_mark = if item.done { "x" } else { " " };
                if let Some(ev) = item.evidence.as_deref().filter(|s| !s.trim().is_empty()) {
                    lines.push(format!(
                        "- [{box_mark}] {}: {} (evidence: {})",
                        item.id, item.description, ev
                    ));
                } else {
                    lines.push(format!("- [{box_mark}] {}: {}", item.id, item.description));
                }
            }
        }
        if let Some(summary) = rec
            .completion_summary
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            lines.push(format!("Completion summary: {summary}"));
        }
        if let Some(reason) = rec
            .blocker_reason
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            lines.push(format!("Blocker reason: {reason}"));
        }
        Some(lines.join("\n"))
    }
}

fn persist_goal_atomic(dest: &Path, rec: &GoalRecord) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(rec)?;
    let tmp = dest.with_file_name(format!(".goal.{}.tmp", Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_data()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn goal_store_oscillation_ring_resume_extension_reload_and_brief() {
        let tmp = TempDir::new().unwrap();
        let mut gs = GoalStore::open(tmp.path());
        gs.set_objective("Verify end-to-end invariants", 2).unwrap();

        // Brief must NOT leak `/{max_rounds}` budget denominator
        let brief = gs.render_goal_brief().unwrap();
        assert!(brief.contains("Verify end-to-end invariants"));
        assert!(!brief.contains("/2"));
        assert!(!brief.contains("rounds="));

        // 2-step oscillation A -> B -> A -> B triggers stalls on the repeat
        assert_eq!(gs.record_round_activity("digest_A").unwrap(), (1, 0));
        assert_eq!(gs.record_round_activity("digest_B").unwrap(), (2, 0));
        assert_eq!(gs.record_round_activity("digest_A").unwrap(), (3, 1));
        assert_eq!(gs.record_round_activity("digest_B").unwrap(), (4, 2));

        // resume() extends max_rounds when rounds_used >= max_rounds and clears stall/oscillation ring
        let resumed = gs.resume().unwrap().unwrap();
        assert_eq!(resumed.status, GoalStatus::Active);
        assert!(resumed.max_rounds > resumed.rounds_used);
        assert_eq!(resumed.stall_count, 0);
        assert!(resumed.recent_activity_digests.is_empty());

        // Out-of-process write is picked up immediately by reload_from_disk()
        let mut other_proc = GoalStore::open(tmp.path());
        other_proc.mark_completed("verified by mcp").unwrap();
        gs.reload_from_disk();
        assert_eq!(gs.current().unwrap().status, GoalStatus::Completed);
        assert_eq!(
            gs.current().unwrap().completion_summary.as_deref(),
            Some("verified by mcp")
        );

        // clear() removes disk file and in-memory state cleanly
        gs.clear().unwrap();
        assert!(!gs.path().exists());
        assert!(gs.current().is_none());
    }
}
