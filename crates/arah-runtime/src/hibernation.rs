//! 8-invariant `HibernationController` for idle compute/daemon hibernation without data loss.

use serde::{Deserialize, Serialize};

use arah_types::{ArahError, Result};

use crate::dag::OrchestrationDAG;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HibernationState {
    Active,
    Hibernating,
    Hibernated,
    Waking,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HibernationSnapshot {
    pub idle_minutes: u64,
    pub active_dispatches: usize,
    pub unresolved_gates: usize,
    pub active_tmux_or_gpu_jobs: usize,
    pub wal_checkpointed: bool,
    pub tape_metadata_saved: bool,
    pub pairing_state_preserved: bool,
}

#[derive(Debug)]
pub struct HibernationController {
    min_idle_minutes: u64,
    state: HibernationState,
    audit_log: Vec<String>,
}

impl HibernationController {
    pub fn new(min_idle_minutes: u64) -> Self {
        Self {
            min_idle_minutes,
            state: HibernationState::Active,
            audit_log: Vec::new(),
        }
    }

    pub fn state(&self) -> HibernationState {
        self.state
    }

    pub fn audit_log(&self) -> &[String] {
        &self.audit_log
    }

    /// Verifies all 8 hibernation invariants and transitions `Active -> Hibernating -> Hibernated`.
    pub fn try_hibernate(
        &mut self,
        dag: &OrchestrationDAG,
        mut snap: HibernationSnapshot,
    ) -> Result<HibernationState> {
        // Invariant 1: No active dispatches
        let live_dispatches = dag.active_dispatch_count()?.max(snap.active_dispatches);
        if live_dispatches > 0 {
            return Err(ArahError::Orchestration(format!(
                "hibernation invariant #1 blocked: {live_dispatches} dispatch(es) still running"
            )));
        }
        // Invariant 2: No unresolved decision gates
        let open_gates = dag.unresolved_gate_count()?.max(snap.unresolved_gates);
        if open_gates > 0 {
            return Err(ArahError::Orchestration(format!(
                "hibernation invariant #2 blocked: {open_gates} unresolved decision gate(s)"
            )));
        }
        // Invariant 3: No active tmux or GPU jobs
        if snap.active_tmux_or_gpu_jobs > 0 {
            return Err(ArahError::Orchestration(format!(
                "hibernation invariant #3 blocked: {} active tmux/GPU job(s)",
                snap.active_tmux_or_gpu_jobs
            )));
        }
        // Invariant 4: Minimum idle threshold reached
        if snap.idle_minutes < self.min_idle_minutes {
            return Err(ArahError::Orchestration(format!(
                "hibernation invariant #4 blocked: idle {}m < threshold {}m",
                snap.idle_minutes, self.min_idle_minutes
            )));
        }
        // Invariant 5: Checkpoint SQLite WAL cleanly
        dag.checkpoint_wal()?;
        snap.wal_checkpointed = true;
        // Invariant 6: Tape metadata must be snapshotted
        if !snap.tape_metadata_saved {
            return Err(ArahError::Orchestration(
                "hibernation invariant #6 blocked: TapeStore metadata not snapshotted".into(),
            ));
        }
        // Invariant 7: Pairing/session state preserved
        if !snap.pairing_state_preserved {
            return Err(ArahError::Orchestration(
                "hibernation invariant #7 blocked: remote pairing state not preserved".into(),
            ));
        }
        // Invariant 8: Explicit audited state transitions
        self.state = HibernationState::Hibernating;
        self.audit_log.push("transition:Active->Hibernating".into());
        self.state = HibernationState::Hibernated;
        self.audit_log
            .push("transition:Hibernating->Hibernated".into());
        Ok(self.state)
    }

    pub fn wake(&mut self) -> HibernationState {
        if self.state == HibernationState::Hibernated {
            self.state = HibernationState::Waking;
            self.audit_log.push("transition:Hibernated->Waking".into());
            self.state = HibernationState::Active;
            self.audit_log.push("transition:Waking->Active".into());
        }
        self.state
    }
}
