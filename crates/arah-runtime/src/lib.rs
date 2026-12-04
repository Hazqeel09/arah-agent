//! `arah-runtime`: Hardened multi-venv NDJSON Python worker pool, OS-isolated
//! Author/Verifier `ActorSandbox`, `ComputeWatchdog`, Local/RunPod/Recipe compute drivers,
//! SQLite WAL `OrchestrationDAG`, `FleetRegistry`, `ManagedAgentSupervisor`,
//! declarative 5-state `HarnessLifecycleArbiter`, and 8-invariant `HibernationController`.

pub mod actor_sandbox;
pub mod compute;
pub mod dag;
pub mod fleet;
pub mod harness_detect;
pub mod hibernation;
pub mod swarm_worktree;
pub mod watchdog;
pub mod worker_pool;

pub use actor_sandbox::{ActorSandbox, FORBIDDEN_AUTHOR_KEYS, assert_leak_free_for_author};
pub use compute::{
    CommandOutcome, ComputeDriver, LocalComputeDriver, RunPodComputeDriver, ShellRecipeDriver,
    ShellRecipeSpec,
};
pub use dag::{
    DecisionGateRecord, DispatchRecord, DispatchStatus, LeaseConflict, LeaseMode, OrchestrationDAG,
    SwarmFileLease, SwarmRunRecord, TaskRecord, TaskStatus,
};
pub use fleet::{
    AgentLaunchSpec, AgentStateTransition, DEFAULT_STALL_TIMEOUT_MS, DEFAULT_WAIT_TIMEOUT_MS,
    FleetRegistry, MAX_OUTPUT_LINES, ManagedAgentInfo, ManagedAgentSupervisor, PromptAgentResult,
    StructuredAgentDefinition, TransitionListener, validate_agent_name,
};
pub use harness_detect::{
    AgentLifecycleState, ArbiterDecision, CompiledHarnessManifest, DetectionInput, DetectionRule,
    DetectionSource, HYSTERESIS_CONFIRM_CHECKS, HYSTERESIS_WINDOW_MS, HarnessExplainReport,
    HarnessLifecycleArbiter, HarnessManifest, HarnessManifestRegistry, MAX_GATE_DEPTH,
    MAX_MATCHER_CHARS, MAX_MATCHERS, MAX_RULES, ManifestReloadReport, PendingIdleConfirmation,
    RuleEvaluationTrace, RuleGate, RuleMatcher, ScreenRegion, extract_osc_from_chunk,
    extract_region, identify_harness_from_argv, identify_harness_from_argv_with_registry,
    strip_ansi_escapes,
};
pub use hibernation::{HibernationController, HibernationSnapshot, HibernationState};
pub use swarm_worktree::{
    BaseSnapshot, IsolationMode, MAX_UNIFIED_DIFF_BYTES, MergeOutcome, SwarmWorktreeManager,
    WorktreeDiffSummary, WorktreeHandle, WorktreeOwnerMarker, canonicalize_within_root,
    capture_base_wip_snapshot, is_owner_process_alive, process_start_ticks, scrubbed_git_command,
};
pub use watchdog::{ComputeWatchdog, ResourceSnapshot, WatchdogVerdict};
pub use worker_pool::{
    BUNDLED_WORKER_PY, MultiVenvKernelPool, WorkerExecResult, WorkerKernel, WorkerLifecycle,
    default_python_executable, detect_sibling_venv_python,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use arah_config::{ComputeConfig, WatchdogConfig};
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn worker_kernel_isolates_fd1_persists_state_and_auto_recovers_crash_and_timeout() {
        let tmp = TempDir::new().unwrap();
        let py = default_python_executable();
        let kernel = WorkerKernel::new("test_worker", &py, tmp.path(), BTreeMap::new()).unwrap();

        // Raw os.write(1, ...) MUST be captured without corrupting protocol framing!
        let r1 = kernel
            .exec(
                "import os; os.write(1, b'RAW_FD1_BYTES\\n'); x = 41; x + 1",
                10.0,
            )
            .await
            .unwrap();
        assert!(r1.ok);
        assert_eq!(r1.value, serde_json::json!(42));
        assert!(r1.stdout.contains("RAW_FD1_BYTES"));
        let pid1 = r1.worker_pid;

        // Persistent variable survives across cells
        let r2 = kernel.exec("x * 2", 10.0).await.unwrap();
        assert_eq!(r2.value, serde_json::json!(82));
        assert_eq!(r2.worker_pid, pid1);

        // Crash via os._exit(1) -> error reported, next call auto-recovers with NEW PID!
        let crash = kernel.exec("import os; os._exit(1)", 5.0).await;
        assert!(crash.is_err());
        let recovered = kernel.exec("100 + 23", 10.0).await.unwrap();
        assert!(recovered.ok);
        assert_eq!(recovered.value, serde_json::json!(123));
        assert_ne!(recovered.worker_pid, pid1);

        // Timeout -> killed & auto-recovered cleanly
        let timed = kernel.exec("import time; time.sleep(5)", 0.6).await;
        assert!(timed.is_err());
        let after_to = kernel
            .exec("'recovered_after_timeout'", 10.0)
            .await
            .unwrap();
        assert_eq!(after_to.value, serde_json::json!("recovered_after_timeout"));

        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn actor_sandbox_enforces_distinct_os_pids_and_blocks_sealed_key_leaks() {
        let tmp = TempDir::new().unwrap();
        let py = default_python_executable();
        let sb = ActorSandbox::new(&py, tmp.path()).unwrap();
        let (a_pid, v_pid) = sb.verify_distinct_pids().await.unwrap();
        assert_ne!(a_pid, v_pid);

        // Clean summary crosses cleanly
        let ok = sb
            .exec_verifier_sanitized("{'verdict': 'accept', 'claim_id': 'c1'}", 10.0)
            .await
            .unwrap();
        assert_eq!(ok.value["verdict"], serde_json::json!("accept"));

        // Nested raw gate / holdout leak MUST be blocked fail-closed!
        let leak = sb
            .exec_verifier_sanitized("{'nested': [{'Gate_Raw': [0.1, 0.2]}]}", 10.0)
            .await;
        assert!(leak.unwrap_err().to_string().contains("leak blocked"));

        sb.shutdown().await.unwrap();
    }

    #[test]
    fn watchdog_detects_stall_cpu_fallback_and_resets_timer_on_recovery() {
        let cfg = WatchdogConfig {
            zero_gpu_stall_timeout_s: 10.0,
            ..Default::default()
        };
        let mut wd = ComputeWatchdog::new(cfg);

        let t0 = ResourceSnapshot {
            cpu_load_pct: 80.0,
            ram_used_pct: 40.0,
            free_ram_gb: 16.0,
            gpu_present: true,
            gpu_util_pct: 0.0,
            gpu_mem_used_mb: 1000.0,
            gpu_mem_total_mb: 24000.0,
            timestamp_ms: 1_000,
        };
        let v0 = wd.evaluate(&t0, true);
        assert!(v0.silent_cpu_fallback);

        let t1 = ResourceSnapshot {
            timestamp_ms: 12_500,
            ..t0.clone()
        };
        let v1 = wd.evaluate(&t1, true);
        assert!(!v1.healthy);
        assert!(v1.zero_gpu_stall_s >= 11.0);
        assert!(
            v1.interventions
                .iter()
                .any(|i| i.contains("restart_stalled_gpu_worker"))
        );

        // GPU recovers -> stall timer resets to 0
        let t2 = ResourceSnapshot {
            cpu_load_pct: 20.0,
            gpu_util_pct: 85.0,
            timestamp_ms: 14_000,
            ..t0
        };
        let v2 = wd.evaluate(&t2, true);
        assert!(v2.healthy);
        assert_eq!(v2.zero_gpu_stall_s, 0.0);
    }

    #[test]
    fn runpod_driver_enforces_moosefs_rsync_budget_and_tmux_guard() {
        let tmp = TempDir::new().unwrap();
        let cfg = ComputeConfig {
            ssh_host: "1.2.3.4".into(),
            ssh_user: "root".into(),
            runpod_max_usd_budget: 25.0,
            ..Default::default()
        };
        let drv = RunPodComputeDriver::new(cfg);

        let args = drv.build_rsync_args(tmp.path(), "proj").unwrap();
        assert!(args.contains(&"--no-o".to_string()));
        assert!(args.contains(&"--no-g".to_string()));
        assert!(args.contains(&"--no-p".to_string()));

        assert!(drv.check_budget(10.0, 14.0).is_ok());
        assert!(drv.check_budget(10.0, 20.0).is_err());

        assert!(
            drv.authorize_teardown(&["train_run".into()], false)
                .is_err()
        );
        assert!(drv.authorize_teardown(&[], false).is_ok());
    }

    #[test]
    fn sqlite_dag_diamond_promotion_first_write_wins_gate_and_8_invariant_hibernation() {
        let tmp = TempDir::new().unwrap();
        let dag = OrchestrationDAG::open(tmp.path().join("dag.sqlite")).unwrap();
        let run_id = dag.create_run(Some("r1"), "diamond test").unwrap();

        dag.create_task(&run_id, Some("t_a"), "A", "arah-agent", &[])
            .unwrap();
        dag.create_task(&run_id, Some("t_b"), "B", "arah-agent", &["t_a".into()])
            .unwrap();
        dag.create_task(&run_id, Some("t_c"), "C", "arah-agent", &["t_a".into()])
            .unwrap();
        dag.create_task(
            &run_id,
            Some("t_d"),
            "D",
            "arah-agent",
            &["t_b".into(), "t_c".into()],
        )
        .unwrap();

        let da = dag.start_dispatch("t_a", "w1").unwrap();
        // Hibernation blocked while dispatch is running
        let mut hib = HibernationController::new(30);
        assert!(
            hib.try_hibernate(
                &dag,
                HibernationSnapshot {
                    idle_minutes: 60,
                    active_dispatches: 0,
                    unresolved_gates: 0,
                    active_tmux_or_gpu_jobs: 0,
                    wal_checkpointed: false,
                    tape_metadata_saved: true,
                    pairing_state_preserved: true,
                }
            )
            .is_err()
        );

        let promoted = dag
            .settle_dispatch(
                &da.dispatch_id,
                DispatchStatus::Settled,
                Some(0),
                Some("ok"),
            )
            .unwrap();
        assert_eq!(promoted.len(), 2);

        let db = dag.start_dispatch("t_b", "w2").unwrap();
        let dc = dag.start_dispatch("t_c", "w3").unwrap();
        assert!(
            dag.settle_dispatch(
                &db.dispatch_id,
                DispatchStatus::Settled,
                Some(0),
                Some("ok")
            )
            .unwrap()
            .is_empty()
        );
        let p_final = dag
            .settle_dispatch(
                &dc.dispatch_id,
                DispatchStatus::Settled,
                Some(0),
                Some("ok"),
            )
            .unwrap();
        assert_eq!(p_final, vec!["t_d"]);

        // First-write-wins DecisionGate
        dag.open_decision_gate(&run_id, "g1", "Approve deploy?")
            .unwrap();
        let (won1, val1) = dag.decide_gate("g1", "approve", "alice").unwrap();
        let (won2, val2) = dag.decide_gate("g1", "reject", "bob").unwrap();
        assert!(won1 && !won2);
        assert_eq!(val1, "approve");
        assert_eq!(val2, "approve");

        // Coalesced inbox
        dag.post_inbox("coord", "w1", "step 1 done").unwrap();
        dag.post_inbox("coord", "w2", "step 2 done").unwrap();
        let drained = dag.drain_coalesced_inbox("coord").unwrap().unwrap();
        assert!(drained.contains("step 1 done") && drained.contains("step 2 done"));
        assert!(dag.drain_coalesced_inbox("coord").unwrap().is_none());

        // Now all 8 hibernation invariants pass!
        let st = hib
            .try_hibernate(
                &dag,
                HibernationSnapshot {
                    idle_minutes: 45,
                    active_dispatches: 0,
                    unresolved_gates: 0,
                    active_tmux_or_gpu_jobs: 0,
                    wal_checkpointed: false,
                    tape_metadata_saved: true,
                    pairing_state_preserved: true,
                },
            )
            .unwrap();
        assert_eq!(st, HibernationState::Hibernated);
        assert_eq!(hib.wake(), HibernationState::Active);
    }
}
