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

    /// Resumes a paused/blocked/completed goal back to `Active`, resetting `stall_count = 0`.
    pub fn resume(&mut self) -> Result<Option<GoalRecord>> {
        let Some(mut next) = self.current.clone() else {
            return Ok(None);
        };
        next.status = GoalStatus::Active;
        next.stall_count = 0;
        next.blocker_reason = None;
        next.completion_summary = None;
        next.updated_ms = now_ms();
        persist_goal_atomic(&self.path, &next)?;
        self.current = Some(next.clone());
        Ok(Some(next))
    }

    /// Clears the active goal from memory and removes `<workspace>/.arah-agent/goal.json`.
    pub fn clear(&mut self) -> Result<()> {
        self.current = None;
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// Records one completed continuation round, updating `rounds_used` and `stall_count` based on
    /// whether new verifiable tool activity occurred, persists atomically, and returns
    /// `(rounds_used, stall_count)`.
    pub fn record_round_activity(&mut self, activity_digest: &str) -> Result<(usize, usize)> {
        let mut next = self
            .current
            .clone()
            .ok_or_else(|| ArahError::Runtime("no goal set; set an objective first".into()))?;
        next.rounds_used = next.rounds_used.saturating_add(1);
        let digest = activity_digest.trim();
        if digest.is_empty() || next.last_activity_digest.as_deref() == Some(digest) {
            next.stall_count = next.stall_count.saturating_add(1);
        } else {
            next.stall_count = 0;
            next.last_activity_digest = Some(digest.to_string());
        }
        next.updated_ms = now_ms();
        persist_goal_atomic(&self.path, &next)?;
        let out = (next.rounds_used, next.stall_count);
        self.current = Some(next);
        Ok(out)
    }

    /// Renders a concise objective, status, and checklist summary for system/continuation prompts.
    pub fn render_goal_brief(&self) -> Option<String> {
        let rec = self.current.as_ref()?;
        let mut lines = vec![
            format!(
                "[GOAL {} | status={} | rounds={}/{}]",
                rec.id,
                rec.status.as_str(),
                rec.rounds_used,
                rec.max_rounds
            ),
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
