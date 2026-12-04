//! `ArahAgentApp`: composition root wiring config, tape, spatiotemporal microkernel,
//! core engine, runtime, plugins (built-in + external JSON-RPC), and remote E2EE RPC.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

use arah_config::{Config, ConfigLoadResult, LoadOptions, ProviderConfig, load_config};
use arah_core::{
    AbortSignal, AcpSubscriptionProvider, AgentLoop, AutoRefineTriggerState, ByosKind,
    ClaudeCliProvider, CodexAppServerProvider, ContextManager, ContinualHarness, HashlineEditor,
    InternalVFS, LlmProvider, LoopTurnOutcome, SessionStore, StreamEvent, StreamSink,
    SubagentSupervisor, ToolExecutionPipeline, TtsrEngine, build_provider,
    default_arah_mcp_injection_for, is_byos_provider_name, probe_all_byos_clis, resolve_api_key,
};
use arah_kernel::{InspectionReport, KernelContext, Plugin, PluginLoader};
use arah_plugins::{
    ArahPlugin, CoreBuiltinsPlugin, CoreServices, DemoticPlugin, SynergyPlugin,
    discover_external_plugins,
};
use arah_remote::{
    DaemonSecurityPolicy, EventStreamRing, RpcHandler, RunningDaemon,
    resolve_default_unix_socket_path, start_daemon_with_options, unix_socket_staging_fits,
};
use arah_runtime::{ComputeWatchdog, FleetRegistry, MultiVenvKernelPool, OrchestrationDAG};
use arah_tape::{
    LeanVerifierBackend, ProofCarryingBundle, TapeGraphIR, TapeStore, verify_tape_graph,
};
use arah_tui::is_currency_amount_query;
use arah_types::{ArahError, Result, ToolCallRequest, ToolExecutionResult};

/// Shared `(steering_queue, followup_queue)` pair for live mid-turn interactive steering.
pub type LiveQueuePair = (Arc<Mutex<VecDeque<String>>>, Arc<Mutex<VecDeque<String>>>);

pub struct ArahAgentApp {
    pub config: Config,
    pub active_provider: RwLock<ProviderConfig>,
    pub active_tier: RwLock<(String, String)>,
    pub auto_refine_state: Arc<RwLock<AutoRefineTriggerState>>,
    pub auto_refine_runtime: RwLock<(bool, usize, Vec<String>)>,
    pub load_result: ConfigLoadResult,
    pub workspace: PathBuf,
    pub services: Arc<CoreServices>,
    pub loader: tokio::sync::Mutex<PluginLoader>,
    pub session: Arc<RwLock<SessionStore>>,
    pub fleet: FleetRegistry,
}

impl ArahAgentApp {
    pub async fn boot(workspace: impl AsRef<Path>, opts: LoadOptions) -> Result<Self> {
        Self::boot_with_session(workspace, opts, None).await
    }

    pub async fn boot_with_session(
        workspace: impl AsRef<Path>,
        opts: LoadOptions,
        resume_session_id: Option<&str>,
    ) -> Result<Self> {
        let ws = std::fs::canonicalize(workspace.as_ref())
            .unwrap_or_else(|_| workspace.as_ref().to_path_buf());
        let mut load_opts = opts;
        if load_opts.workspace.is_none() {
            load_opts.workspace = Some(ws.clone());
        }
        let load_result = load_config(&load_opts);
        for d in &load_result.diagnostics {
            eprintln!("{}", d.format_line());
        }
        let config = load_result.config.clone();

        let state_dir = ws.join(".arah-agent");
        std::fs::create_dir_all(&state_dir)?;
        let sessions_dir = state_dir.join("sessions");

        let tape = Arc::new(RwLock::new(TapeStore::load_or_new(
            state_dir.join("tape_blobs"),
            64 * 1024,
        )?));
        let vfs = Arc::new(InternalVFS::new(&ws, Arc::clone(&tape)));
        let session = Arc::new(RwLock::new(SessionStore::open_or_create(
            &sessions_dir,
            resume_session_id,
            &format!("arah-agent ({})", config.profile.name),
        )?));
        vfs.attach_session(Arc::clone(&session));

        let root_ctx = KernelContext::new_root();
        // Wire the live shared EventBus into ToolExecutionPipeline so plugins can run
        // pre/post waterfalls (`tool.before`, `tool.after`) with transformation & veto!
        let pipeline = Arc::new(ToolExecutionPipeline::new(Some(root_ctx.events_arc())));
        let ttsr = Arc::new(RwLock::new(TtsrEngine::new()));
        let editor = Arc::new(Mutex::new(HashlineEditor::new(&ws)?));
        let workers = Arc::new(MultiVenvKernelPool::new(&ws));
        let dag = Arc::new(OrchestrationDAG::open(
            state_dir.join("orchestration.sqlite"),
        )?);
        let _ = dag.reconcile_orphaned_dispatches();
        let continual = Arc::new(RwLock::new(ContinualHarness::open(&state_dir)?));
        let subagents = Arc::new(
            SubagentSupervisor::new(
                config.clone(),
                sessions_dir,
                Arc::clone(&pipeline),
                Arc::clone(&tape),
                Arc::clone(&ttsr),
                Some(Arc::clone(&continual)),
            )
            .with_workspace(ws.clone()),
        );

        let services = Arc::new(CoreServices {
            workspace: ws.clone(),
            pipeline,
            vfs,
            tape,
            ttsr,
            editor,
            workers,
            dag,
            continual,
            subagents,
        });
        root_ctx.provide("core.services", Arc::clone(&services))?;

        let mut loader = PluginLoader::new(root_ctx);
        loader.register(Arc::new(CoreBuiltinsPlugin))?;
        loader.register(Arc::new(ArahPlugin))?;
        loader.register(Arc::new(DemoticPlugin))?;
        loader.register(Arc::new(SynergyPlugin))?;

        // Auto-discover external JSON-RPC plugins in `.arah-agent/plugins/` + `profile.plugin_dirs`
        let external_plugins = discover_external_plugins(&ws, &config.profile.plugin_dirs);
        let mut selected: Vec<String> = config
            .profile
            .plugins
            .iter()
            .filter(|id| !config.profile.disabled_plugins.contains(*id))
            .cloned()
            .collect();

        for ext in external_plugins {
            let ext_id = ext.manifest().id;
            if config.profile.disabled_plugins.contains(&ext_id) {
                continue;
            }
            loader.register(Arc::new(ext))?;
            if !selected.contains(&ext_id) {
                selected.push(ext_id);
            }
        }

        loader.load_selected(&selected, &config).await?;

        let active_provider = RwLock::new(config.provider.clone());
        let active_tier = RwLock::new((
            config.loop_cfg.mode.clone(),
            config.loop_cfg.harness_tier.clone(),
        ));
        let auto_refine_state = Arc::new(RwLock::new(AutoRefineTriggerState::new()));
        let auto_refine_runtime = RwLock::new((
            config.loop_cfg.auto_refine_turn_verification,
            config.loop_cfg.auto_refine_max_passes.clamp(1, 6),
            config.loop_cfg.auto_refine_verifier_commands.clone(),
        ));
        Ok(Self {
            config,
            active_provider,
            active_tier,
            auto_refine_state,
            auto_refine_runtime,
            load_result,
            workspace: ws,
            services,
            loader: tokio::sync::Mutex::new(loader),
            session,
            fleet: FleetRegistry::with_defaults(),
        })
    }

    pub fn current_harness_tier(&self) -> (String, String) {
        self.active_tier
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| {
                (
                    self.config.loop_cfg.mode.clone(),
                    self.config.loop_cfg.harness_tier.clone(),
                )
            })
    }

    pub fn set_harness_tier(&self, tier: &str) {
        let norm = tier.trim().to_ascii_lowercase();
        let mode = match norm.as_str() {
            "frontier" | "freehand" => "freehand".to_string(),
            "guided" | "structured" => "guided".to_string(),
            _ => "hybrid".to_string(),
        };
        let tier_val = match norm.as_str() {
            "frontier" | "freehand" => "frontier".to_string(),
            "guided" | "structured" => "guided".to_string(),
            _ => "auto".to_string(),
        };
        if let Ok(mut g) = self.active_tier.write() {
            *g = (mode, tier_val);
        }
    }

    /// Reads the live active provider config (kept in sync across `/login`, `/model`, `/doctor`, `/daemon`).
    pub fn current_provider(&self) -> ProviderConfig {
        self.active_provider
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.config.provider.clone())
    }

    /// Updates the live active provider config across all app surfaces (`/doctor`, `/inspect`, `/daemon`).
    pub fn set_active_provider(&self, cfg: ProviderConfig) {
        if let Ok(mut g) = self.active_provider.write() {
            *g = cfg;
        }
    }

    pub fn auto_refine_enabled(&self) -> bool {
        self.auto_refine_runtime
            .read()
            .map(|g| g.0)
            .unwrap_or(self.config.loop_cfg.auto_refine_turn_verification)
    }

    pub fn set_auto_refine_enabled(&self, enabled: bool) {
        if let Ok(mut g) = self.auto_refine_runtime.write() {
            g.0 = enabled;
        }
    }

    pub fn auto_refine_max_passes(&self) -> usize {
        self.auto_refine_runtime
            .read()
            .map(|g| g.1)
            .unwrap_or(self.config.loop_cfg.auto_refine_max_passes)
    }

    pub fn set_auto_refine_max_passes(&self, passes: usize) {
        if let Ok(mut g) = self.auto_refine_runtime.write() {
            g.1 = passes.clamp(1, 6);
        }
    }

    pub fn auto_refine_verifiers(&self) -> Vec<String> {
        self.auto_refine_runtime
            .read()
            .map(|g| g.2.clone())
            .unwrap_or_else(|_| self.config.loop_cfg.auto_refine_verifier_commands.clone())
    }

    pub fn set_auto_refine_verifiers(&self, cmds: Vec<String>) {
        let cleaned: Vec<String> = cmds
            .into_iter()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        if let Ok(mut g) = self.auto_refine_runtime.write() {
            g.2 = cleaned;
        }
    }

    pub fn auto_refine_status_json(&self) -> Value {
        let (turn_verification, max_passes, verifier_commands) = self
            .auto_refine_runtime
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| {
                (
                    self.config.loop_cfg.auto_refine_turn_verification,
                    self.config.loop_cfg.auto_refine_max_passes,
                    self.config.loop_cfg.auto_refine_verifier_commands.clone(),
                )
            });
        let (settled_turns, branch_version) = self
            .auto_refine_state
            .read()
            .map(|s| (s.settled_turns, s.branch_version))
            .unwrap_or((0, 0));
        let revision_count = self
            .services
            .continual
            .read()
            .map(|c| c.list_revisions().len())
            .unwrap_or(0);
        let mode = if verifier_commands.is_empty() {
            "self_review"
        } else {
            "verifier_commands"
        };
        json!({
            "enabled": turn_verification,
            "turn_verification": turn_verification,
            "mode": mode,
            "max_passes": max_passes,
            "max_iterations": max_passes,
            "verifier_commands": verifier_commands,
            "enable_continual_refine": self.config.loop_cfg.enable_continual_refine,
            "auto_refine_after_compaction": self.config.loop_cfg.auto_refine_after_compaction,
            "turn_interval": self.config.loop_cfg.auto_refine_turn_interval,
            "cooldown_ms": self.config.loop_cfg.auto_refine_cooldown_ms,
            "settled_turns": settled_turns,
            "branch_version": branch_version,
            "revision_count": revision_count,
        })
    }

    pub fn bump_auto_refine_branch(&self) {
        if let Ok(mut g) = self.auto_refine_state.write() {
            g.bump_branch_version();
        }
    }

    /// Hot-switches the active JSONL session store in-place and re-attaches it to InternalVFS.
    pub fn switch_session(&self, session_id: Option<&str>) -> Result<String> {
        let opened = SessionStore::open_or_create(
            self.sessions_dir(),
            session_id,
            &format!("arah-agent ({})", self.config.profile.name),
        )?;
        let new_id = opened.session_id().to_string();
        {
            let mut guard = self
                .session
                .write()
                .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
            *guard = opened;
        }
        self.services.vfs.attach_session(Arc::clone(&self.session));
        self.bump_auto_refine_branch();
        Ok(new_id)
    }

    pub async fn inspect(&self) -> InspectionReport {
        self.loader.lock().await.inspect()
    }

    pub async fn loaded_plugins(&self) -> Vec<String> {
        self.loader.lock().await.loaded_plugins()
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.workspace.join(".arah-agent").join("sessions")
    }

    /// Comprehensive health & readiness report (`arah-agent doctor`, `/doctor`, and E2EE RPC `doctor`).
    pub async fn doctor_report(&self) -> Value {
        let summary = self.inspect_summary().await;
        let lean_pin = if self.config.arah.lean_toolchain.trim().is_empty() {
            None
        } else {
            Some(self.config.arah.lean_toolchain.clone())
        };
        let lean_info = LeanVerifierBackend::new(lean_pin).resolve_toolchain();
        let watchdog_snap = ComputeWatchdog::sample_host();
        let mut wd = ComputeWatchdog::new(self.config.watchdog.clone());
        let watchdog_verdict = wd.evaluate(&watchdog_snap, false);
        let sessions = SessionStore::list_sessions(self.sessions_dir()).unwrap_or_default();
        let active_session_id = self
            .session
            .read()
            .map(|s| s.session_id().to_string())
            .unwrap_or_default();
        let dag_tasks = self.services.dag.list_tasks(None);
        let unresolved_gates = self.services.dag.unresolved_gate_count().unwrap_or(0);
        let subagents = self.services.subagents.list().await;
        let cur_provider = self.current_provider();
        let cred_configured = if let Some(kind) = ByosKind::from_provider_name(&cur_provider.name) {
            if !cur_provider.cli_binary.trim().is_empty() {
                let parts = arah_core::split_cli_command(&cur_provider.cli_binary);
                parts
                    .first()
                    .and_then(|bin| arah_core::find_executable_in_path(bin))
                    .is_some()
            } else {
                arah_core::probe_byos_cli(kind).installed
            }
        } else if cur_provider.name == "mock"
            || cur_provider.name == "ollama"
            || cur_provider.api_key_env.trim().is_empty()
        {
            true
        } else {
            resolve_api_key(&cur_provider.api_key_env, None).is_some()
        };
        let config_diags: Vec<String> = self
            .load_result
            .diagnostics
            .iter()
            .map(|d| d.format_line())
            .collect();
        let arah_venv_exists = summary["detected_venvs"]["arah"]
            .as_str()
            .is_some_and(|p| Path::new(p).exists());
        let demotic_venv_exists = summary["detected_venvs"]["demotic"]
            .as_str()
            .is_some_and(|p| Path::new(p).exists());

        json!({
            "ok": self.load_result.ok() && dag_tasks.is_ok(),
            "version": env!("CARGO_PKG_VERSION"),
            "profile": self.config.profile.name,
            "workspace": self.workspace.display().to_string(),
            "config_valid": self.load_result.ok(),
            "config_diagnostics": config_diags,
            "provider": {
                "name": cur_provider.name,
                "model": cur_provider.model,
                "api_base": cur_provider.api_base,
                "reasoning_effort": cur_provider.reasoning_effort,
                "is_byos_subscription": is_byos_provider_name(&cur_provider.name),
                "credentials_present": cred_configured,
            },
            "loaded_plugins": summary["loaded_plugins"],
            "tool_count": self.services.pipeline.list_specs().len(),
            "monotonic_guards": summary["monotonic_guards"],
            "venvs": {
                "arah": {
                    "path": summary["detected_venvs"]["arah"],
                    "exists": arah_venv_exists,
                },
                "demotic": {
                    "path": summary["detected_venvs"]["demotic"],
                    "exists": demotic_venv_exists,
                },
            },
            "lean4": lean_info.map(|tc| json!({
                "available": true,
                "toolchain": tc.version_label,
                "lean_bin": tc.lean_bin.display().to_string(),
            })).unwrap_or_else(|| json!({"available": false})),
            "sqlite_dag": {
                "ok": dag_tasks.is_ok(),
                "task_count": dag_tasks.as_ref().map(Vec::len).unwrap_or(0),
                "unresolved_gates": unresolved_gates,
            },
            "sessions": {
                "active_session_id": active_session_id,
                "total_sessions": sessions.len(),
            },
            "subagents": {
                "count": subagents.len(),
            },
            "watchdog": {
                "snapshot": watchdog_snap,
                "verdict": watchdog_verdict,
            },
            "auto_refine": self.auto_refine_status_json(),
        })
    }

    pub async fn inspect_summary(&self) -> Value {
        let report = self.inspect().await;
        let tools: Vec<String> = self
            .services
            .pipeline
            .list_specs()
            .into_iter()
            .map(|t| t.name)
            .collect();
        let arah_python = {
            let guard = self.loader.lock().await;
            guard
                .root()
                .require::<arah_plugins::ArahServiceHandle>("arah.service", false)
                .ok()
                .map(|h| h.python_executable.display().to_string())
        };
        let demotic_python = {
            let guard = self.loader.lock().await;
            guard
                .root()
                .require::<arah_plugins::DemoticServiceHandle>("demotic.service", false)
                .ok()
                .map(|h| h.python_executable.display().to_string())
        };
        let cur_provider = self.current_provider();
        json!({
            "profile": self.config.profile.name,
            "workspace": self.workspace.display().to_string(),
            "provider": {
                "name": cur_provider.name,
                "model": cur_provider.model,
                "api_base": cur_provider.api_base,
            },
            "loaded_plugins": report.loaded_plugins.iter().map(|p| &p.id).collect::<Vec<_>>(),
            "chains": report.chains,
            "tools": tools,
            "vfs_schemes": self.services.vfs.list_schemes(),
            "monotonic_guards": self.services.pipeline.guard_ids(),
            "detected_venvs": {
                "arah": arah_python,
                "demotic": demotic_python,
            },
            "auto_refine": self.auto_refine_status_json(),
        })
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> ToolExecutionResult {
        let snap = self.services.pipeline.snapshot();
        self.services
            .pipeline
            .execute_one(
                &snap,
                ToolCallRequest {
                    call_id: format!("cli_{}", Uuid::new_v4().simple()),
                    name: name.to_string(),
                    arguments,
                },
            )
            .await
    }

    pub async fn run_prompt(
        &self,
        prompt: &str,
        goal: Option<&str>,
        provider_override: Option<Arc<dyn LlmProvider>>,
    ) -> Result<LoopTurnOutcome> {
        self.run_prompt_streaming(prompt, goal, provider_override, None)
            .await
    }

    pub async fn run_prompt_streaming(
        &self,
        prompt: &str,
        goal: Option<&str>,
        provider_override: Option<Arc<dyn LlmProvider>>,
        stream_sink: Option<StreamSink>,
    ) -> Result<LoopTurnOutcome> {
        self.run_prompt_streaming_abortable(prompt, goal, provider_override, stream_sink, None)
            .await
    }

    pub async fn run_prompt_streaming_abortable(
        &self,
        prompt: &str,
        goal: Option<&str>,
        provider_override: Option<Arc<dyn LlmProvider>>,
        stream_sink: Option<StreamSink>,
        abort_signal: Option<AbortSignal>,
    ) -> Result<LoopTurnOutcome> {
        self.run_prompt_streaming_full(
            prompt,
            goal,
            provider_override,
            stream_sink,
            abort_signal,
            None,
        )
        .await
    }

    pub async fn run_prompt_streaming_full(
        &self,
        prompt: &str,
        goal: Option<&str>,
        provider_override: Option<Arc<dyn LlmProvider>>,
        stream_sink: Option<StreamSink>,
        abort_signal: Option<AbortSignal>,
        live_queues: Option<LiveQueuePair>,
    ) -> Result<LoopTurnOutcome> {
        let cur_provider = self.current_provider();
        let provider: Arc<dyn LlmProvider> = match provider_override {
            Some(p) => p,
            None => self.build_provider_for_workspace(&cur_provider)?,
        };
        let mut loop_cfg = self.config.clone();
        loop_cfg.provider = cur_provider;
        let (active_mode, active_tier) = self.current_harness_tier();
        loop_cfg.loop_cfg.mode = active_mode;
        loop_cfg.loop_cfg.harness_tier = active_tier;
        let (ar_enabled, ar_max_passes, ar_verifiers) = self
            .auto_refine_runtime
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| {
                (
                    self.config.loop_cfg.auto_refine_turn_verification,
                    self.config.loop_cfg.auto_refine_max_passes,
                    self.config.loop_cfg.auto_refine_verifier_commands.clone(),
                )
            });
        loop_cfg.loop_cfg.auto_refine_turn_verification = ar_enabled;
        loop_cfg.loop_cfg.auto_refine_max_passes = ar_max_passes;
        loop_cfg.loop_cfg.auto_refine_verifier_commands = ar_verifiers;
        let effective_tier = arah_config::resolve_harness_tier(
            &loop_cfg.loop_cfg.mode,
            &loop_cfg.loop_cfg.harness_tier,
            &loop_cfg.provider.name,
            &loop_cfg.provider.model,
        );
        let is_frontier = effective_tier == "frontier";
        let prefix = if is_frontier {
            // FreeHand-inspired (~180 words) lean, zero-micromanagement frontier environment prompt:
            // Freedom for the Author, ironclad cryptographic/sandbox verification outside the prompt!
            let plugins = self.config.profile.plugins.join(", ");
            let mut body = format!(
                "You are arah-agent running profile '{}' (plugins: {plugins}) in workspace '{}'.\n\
                You run inside a high-efficiency verified loop. How you plan, explore, and solve the task is yours to decide; work directly and efficiently.\n",
                self.config.profile.name,
                self.workspace.display()
            );
            if loop_cfg.loop_cfg.progressive_tool_disclosure {
                body.push_str(
                    "Core tools are attached directly (`shell_run`, `hashline_read`/`edit`, `write_file`, `grep_search`, `glob_find`, `vfs_read`, `python_repl`, `context_manage`). \
                    Specialized domain tools (Arah v1.2.0, Demotic v0.15.0, Synergy, external plugins) are loaded on demand via `tool_search` and executed via `tool_invoke` so your prompt cache stays compact.\n",
                );
            }
            if loop_cfg.loop_cfg.enable_self_editable_context {
                body.push_str(
                    "Manage context proactively with `context_manage` (or edit your session's `working_context.json`); live non-Markov Tape UIDs and monotonic security guards are enforced deterministically outside the prompt. ",
                );
            } else {
                body.push_str(
                    "Live non-Markov Tape UIDs and monotonic security guards are enforced deterministically outside the prompt. ",
                );
            }
            if loop_cfg.loop_cfg.emit_resource_meter {
                body.push_str(
                    "After each tool turn, a compact `[harness]` meter reports context usage, cache hit ratio, cost, elapsed time, and live Tape UIDs. ",
                );
            }
            body.push_str(
                "Reply without tool calls when finished and cite verified receipts/paths.",
            );
            body
        } else {
            format!(
                "You are arah-agent running profile '{}' ({}). Follow all verified tool receipts, stale-anchor Hashline edits, and monotonic guards. Use `tool_search`/`tool_invoke` or registered domain tools for Arah/Demotic verification before reporting claims.",
                self.config.profile.name, self.config.profile.description
            )
        };
        let effective_budget = if self.config.loop_cfg.context_token_budget == 128_000 {
            arah_core::lookup_model_pricing(&loop_cfg.provider.name, &loop_cfg.provider.model)
                .map(|p| p.context_window)
                .unwrap_or(self.config.loop_cfg.context_token_budget)
        } else {
            self.config.loop_cfg.context_token_budget
        };
        let mut ctx_mgr = ContextManager::new(
            prefix,
            effective_budget,
            self.config.loop_cfg.compaction_trigger_ratio,
        )
        .with_auto_compact(!is_frontier || loop_cfg.loop_cfg.auto_compact_in_frontier);
        if loop_cfg.provider.enable_prompt_cache {
            ctx_mgr = ctx_mgr
                .with_masking_policy(arah_core::MaskingPolicy::CheckpointOnly)
                .with_cache_stable_tail(true);
        }
        let mut agent = AgentLoop::new(
            loop_cfg,
            provider,
            Arc::clone(&self.services.pipeline),
            Arc::clone(&self.session),
            Arc::clone(&self.services.tape),
            ctx_mgr,
            Arc::clone(&self.services.ttsr),
            Some(Arc::clone(&self.services.continual)),
        )
        .with_auto_refine_env(
            &self.workspace,
            self.config.security.allow_shell_tool,
            self.config.security.blocked_shell_patterns.clone(),
        )
        .with_auto_refine_state(Arc::clone(&self.auto_refine_state));
        if let Some(sink) = stream_sink {
            agent = agent.with_stream_sink(sink);
        }
        if let Some(sig) = abort_signal {
            agent = agent.with_abort_signal(sig);
        }
        if let Some((steer, follow)) = live_queues {
            agent = agent.with_live_queues(steer, follow);
        }
        agent.run_turn(prompt, goal).await
    }

    /// Builds the active `LlmProvider` pinned to this app's canonical `workspace` and `profile`.
    pub fn build_provider_for_workspace(
        &self,
        cfg: &ProviderConfig,
    ) -> Result<Arc<dyn LlmProvider>> {
        if let Some(kind) = ByosKind::from_provider_name(&cfg.name) {
            let mcp_inj = default_arah_mcp_injection_for(
                Some(&self.config.profile.name),
                Some(&self.workspace),
            );
            return match kind {
                ByosKind::Antigravity | ByosKind::Kimi | ByosKind::CustomAcp => Ok(Arc::new(
                    AcpSubscriptionProvider::new(kind, cfg.clone())
                        .with_workspace(self.workspace.clone())
                        .with_mcp_injection(mcp_inj),
                )),
                ByosKind::Codex => Ok(Arc::new(
                    CodexAppServerProvider::new(cfg.clone())
                        .with_workspace(self.workspace.clone())
                        .with_mcp_injection(mcp_inj),
                )),
                ByosKind::Claude => Ok(Arc::new(
                    ClaudeCliProvider::new(cfg.clone())
                        .with_workspace(self.workspace.clone())
                        .with_mcp_injection(mcp_inj),
                )),
            };
        }
        if matches!(
            cfg.name.trim().to_ascii_lowercase().as_str(),
            "openai" | "deepseek" | "openrouter" | "gemini" | "kimi" | "ollama" | "custom"
        ) {
            let sid = self
                .session
                .read()
                .ok()
                .map(|s| s.session_id().to_string())
                .unwrap_or_else(|| self.config.profile.name.clone());
            return Ok(Arc::new(
                arah_core::OpenAICompatibleProvider::new(cfg.clone())?
                    .with_prompt_cache_key(format!("arah-{sid}")),
            ));
        }
        build_provider(cfg, None)
    }

    /// Lists workspace-relative files (excluding VCS / build dirs) for `@file` autocomplete.
    pub fn list_workspace_files(&self, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![self.workspace.clone()];
        let cap = limit.clamp(1, 2000);
        while let Some(dir) = stack.pop() {
            if out.len() >= cap {
                break;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for p in entries {
                if out.len() >= cap {
                    break;
                }
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or_default();
                if matches!(
                    name,
                    ".git"
                        | "target"
                        | "node_modules"
                        | ".arah-agent"
                        | "__pycache__"
                        | ".venv"
                        | "venv"
                        | "dist"
                        | "build"
                ) {
                    continue;
                }
                if p.is_dir() {
                    stack.push(p);
                } else if let Ok(rel) = p.strip_prefix(&self.workspace) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        out.sort();
        out
    }

    /// Expands `@file`, `$skill`, and `#anchor` mentions cleanly for TUI, REPL, and Web Console.
    /// Respects path/currency guards (never expands emails, `/usr/bin`, `..`, or `$100`).
    pub async fn expand_prompt_mentions(&self, prompt: &str) -> String {
        self.expand_prompt_mentions_with_meta(prompt).await.0
    }

    /// Single canonical mention expander returning `(expanded_prompt, attached_files)` so TUI
    /// attachment banners and prompt content are ALWAYS 100% in sync!
    pub async fn expand_prompt_mentions_with_meta(
        &self,
        prompt: &str,
    ) -> (String, Vec<(String, usize)>) {
        let mut attached_sections: Vec<String> = Vec::new();
        let mut attached_files: Vec<(String, usize)> = Vec::new();
        let mut seen_files: BTreeSet<String> = BTreeSet::new();
        let mut seen_skills: BTreeSet<String> = BTreeSet::new();
        let mut seen_anchors: BTreeSet<String> = BTreeSet::new();

        for raw_tok in prompt.split_whitespace() {
            let tok = raw_tok
                .trim_start_matches(['(', '[', '{', '"', '\''])
                .trim_end_matches([')', ']', '}', ',', '.', ';', ':', '!', '?', '"', '\'']);
            if tok.len() < 2 {
                continue;
            }
            if let Some(rel) = tok.strip_prefix('@') {
                if rel.is_empty()
                    || rel.contains('@')
                    || rel.starts_with('/')
                    || rel.contains("..")
                    || seen_files.len() >= 4
                    || !seen_files.insert(rel.to_string())
                {
                    continue;
                }
                if let Ok(content) = self.services.vfs.read(&format!("file://{rel}")).await {
                    let line_count = content.lines().count();
                    attached_files.push((rel.to_string(), line_count));
                    let snippet: String = content.chars().take(12_000).collect();
                    let truncated = if content.chars().count() > 12_000 {
                        "\n... [truncated]"
                    } else {
                        ""
                    };
                    attached_sections.push(format!(
                        "[Attached File: {rel}]\n```\n{snippet}{truncated}\n```"
                    ));
                }
            } else if let Some(skill_raw) = tok.strip_prefix('$') {
                if skill_raw.is_empty()
                    || is_currency_amount_query(skill_raw)
                    || seen_skills.len() >= 3
                {
                    continue;
                }
                let skill = skill_raw.to_ascii_lowercase();
                if !seen_skills.insert(skill.clone()) {
                    continue;
                }
                if let Some(text) = self.resolve_skill_body(&skill) {
                    attached_sections.push(format!("[Active Skill: ${skill}]\n{text}"));
                }
            } else if let Some(anchor) = tok.strip_prefix('#') {
                if anchor.is_empty() || seen_anchors.len() >= 3 {
                    continue;
                }
                if !seen_anchors.insert(anchor.to_string()) {
                    continue;
                }
                if let Some(body) = self.resolve_anchor_body(anchor).await {
                    attached_sections.push(format!("[Attached Anchor: #{anchor}]\n{body}"));
                }
            }
        }

        let expanded = if attached_sections.is_empty() {
            prompt.to_string()
        } else {
            format!("{prompt}\n\n{}", attached_sections.join("\n\n"))
        };
        (expanded, attached_files)
    }

    fn resolve_skill_body(&self, skill: &str) -> Option<String> {
        let builtin = match skill {
            "arah-director" | "director-rank" => Some(
                "Invoke the Arah v1.2.0 Director (`arah_director_rank`, 24 built-in recipes & guardrails) and preserve OS-isolated Author/Verifier execution; score candidates strictly on verified objective receipts rather than heuristics.",
            ),
            "arah-training-free" | "arah-paradigm" | "arah" => Some(
                "Operate strictly under the Arah v1.2.0 training-free paradigm: use `arah_zero_sgd_solve` & `arah_director_rank`, consult `arah_plan_experiment` (`PredictionCache` + VoI) before launching correlated compute, verify kernels with `arah_kernel_verify`, never vendor donors or fall back to ad-hoc SGD, and seal claims with `arah_verifier_render_report` and `arah-pce-v1` proof bundles.",
            ),
            "arah-kernel-verify" => Some(
                "Run formal tensor-kernel readiness verification (`arah_kernel_verify` / `arah_audit_arch_kernel_readiness`) covering exact index arithmetic, IEEE/MXFP numerics, tile memory footprints, and pipeline DRF/DLF counterexample proofs before deploying custom kernels.",
            ),
            "arah-zero-sgd" => Some(
                "Prefer Arah v1.2.0 closed-form zero-SGD statistical & domain-shift solvers (`arah_zero_sgd_solve`: `ledoit_wolf`, `james_stein`, `prior_anchored_map`, `conditional_logit`, `confounder_center`, `rlda_ledoit_wolf`) instead of iterative SGD/Adam.",
            ),
            "arah-experiment-plan" => Some(
                "Before launching correlated or remote GPU sweeps, check `arah_prediction_cache` and run `arah_plan_experiment` (orthogonal residual projection, GLS variance reduction, VoI ROI gate, Chernoff-Stein/Fano-LeCam sample floors, and fingerprinted pre-registration).",
            ),
            "arah-taped-pebble" => Some(
                "Use `arah_taped_pebble_and_circuits` to compute taped-category pebbling memory bounds, cut-and-glue surgery certificates, POCS convergence proofs, and Markov mixing spectral-gap diagnostics.",
            ),
            "demotic-preflight" | "demotic-paradigm" | "demotic" => Some(
                "Operate strictly under Demotic v0.15.0 verification discipline: start with `demotic_openbox_brief` (98 tools, 56 Lean-4 proofs, 14 SHA-256 oracles); enforce unit discipline (REU vs kcal/mol), PoseBusters chemical-vs-RMSD separation, pre-registered condition parity (`demotic_preregistered_eval`), minted figures (`demotic_mint_figure`), and claim-drift auditing (`demotic_audit_claims`).",
            ),
            "demotic-virtual-cell" => Some(
                "Run `demotic_virtual_cell_codesign` for closed-loop CellGemma virtual-cell-to-structure co-design: check healthy vital-organ Trojan-horse toxicity, solve the Antigen-Sensitization vs. BSB transport paradox (`TuringFisher.lean`), and design pre-emptive bispecific escape interception.",
            ),
            "demotic-rerank" => Some(
                "Use `demotic_rerank_multimodel` to rerank multi-model structure candidates with orthogonal all-atom physics, hard G4 feasibility gates, and neural-physics decorrelation certificates.",
            ),
            "demotic-preregister" => Some(
                "Lock MSA mode, sample count, recycles, and exposure hygiene with `demotic_preregistered_eval` (`evaluate_preregistered_comparison`) before reporting any benchmark comparison.",
            ),
            "demotic-mintfig" => Some(
                "Generate publication figures exclusively through `demotic_mint_figure` (`mint_publication_figure` + `verify_minted_figure` SHA-256 sidecar) and run `demotic_audit_claims` on all final prose tables and metrics.",
            ),
            "proof-bundle" | "audit-proof" => Some(
                "Require and audit offline-verifiable `arah-pce-v1` cryptographic proof bundles; distinguish `structural` vs `certified` verification receipts honestly.",
            ),
            "continual-refine" => Some(
                "Capture verified failure learnings and domain invariants into `ContinualHarness` via `continual_refine` only after deterministic verification passes.",
            ),
            "verify-tape" => Some(
                "Verify TapeGraphIR topology, acyclicity, pebbling memory floor, and drop integrity via `tape_verify_graph` before executing or certifying results.",
            ),
            "watchdog-check" => Some(
                "Inspect live GPU/RAM/CPU telemetry via `watchdog_status` before launching heavy compute or multi-venv experiments.",
            ),
            _ => None,
        };
        if let Some(b) = builtin {
            return Some(b.to_string());
        }
        // Check workspace `.agents/skills/<skill>/SKILL.md`, sibling Arah/Demotic repos, then `~/.agents/skills/<skill>/SKILL.md`
        let safe_name: String = skill
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if safe_name.is_empty() {
            return None;
        }
        let mut candidates = vec![
            self.workspace
                .join(".agents")
                .join("skills")
                .join(&safe_name)
                .join("SKILL.md"),
        ];
        if let Some(parent) = self.workspace.parent() {
            for sibling in ["arah", "demotic", "openrose"] {
                candidates.push(
                    parent
                        .join(sibling)
                        .join("skills")
                        .join(&safe_name)
                        .join("SKILL.md"),
                );
            }
        }
        if let Some(home) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
        {
            candidates.push(
                home.join(".agents")
                    .join("skills")
                    .join(&safe_name)
                    .join("SKILL.md"),
            );
        }
        for path in candidates {
            if path.is_file()
                && let Ok(txt) = std::fs::read_to_string(&path)
            {
                return Some(txt.chars().take(6000).collect());
            }
        }
        if let Ok(cont) = self.services.continual.read()
            && let Some(digest) = cont.render_digest(&safe_name, 3)
            && !digest.trim().is_empty()
        {
            return Some(digest);
        }
        None
    }

    async fn resolve_anchor_body(&self, anchor: &str) -> Option<String> {
        let lower = anchor.to_ascii_lowercase();
        if lower == "guards" {
            let guards = self.services.pipeline.guard_ids();
            return Some(format!(
                "Active monotonic guards ({}): {}",
                guards.len(),
                guards.join(", ")
            ));
        }
        if lower == "proof" || lower == "proofs" || lower == "bundles" {
            let bundles = self.list_proof_bundles();
            return Some(format!(
                "Sealed proof bundles ({}): {}",
                bundles.len(),
                if bundles.is_empty() {
                    "(none)".to_string()
                } else {
                    bundles.join(", ")
                }
            ));
        }
        if lower == "session://head" || lower == "session" {
            if let Ok(s) = self.session.read() {
                let sid = s.session_id();
                let title = s.title();
                let count = s.entries().len();
                return Some(format!(
                    "Active session `{sid}` ({title}), entries: {count}"
                ));
            }
            return None;
        }
        if (lower.starts_with("tape://")
            || lower.starts_with("arah://")
            || lower.starts_with("session://")
            || lower.starts_with("demotic://"))
            && let Ok(txt) = self.services.vfs.read(anchor).await
        {
            return Some(txt.chars().take(6000).collect());
        }
        None
    }

    /// Runs `git diff` safely inside the workspace (no shell interpolation, 100% argument-safe).
    pub fn workspace_git_diff(&self, path: Option<&str>) -> String {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C")
            .arg(&self.workspace)
            .arg("diff")
            .arg("--no-color");
        if let Some(p) = path.map(str::trim).filter(|s| !s.is_empty()) {
            cmd.arg("--").arg(p);
        }
        match cmd.output() {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).to_string(),
            Ok(out) => String::from_utf8_lossy(&out.stderr).to_string(),
            Err(_) => String::new(),
        }
    }

    /// Lists sealed `arah-pce-v1` proof bundles in `.arah-agent/proof_bundles/`.
    pub fn list_proof_bundles(&self) -> Vec<String> {
        let dir = self.workspace.join(".arah-agent").join("proof_bundles");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut files: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("json") {
                    Some(
                        p.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string(),
                    )
                } else {
                    None
                }
            })
            .collect();
        files.sort();
        files.reverse();
        files
    }

    pub async fn start_remote_daemon(self: &Arc<Self>) -> Result<RunningDaemon> {
        let handler = Arc::new(AppRpcHandler {
            app: Arc::clone(self),
            turn_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_turn_abort: Arc::new(Mutex::new(None)),
            active_turn_queues: Arc::new(Mutex::new(None)),
        });
        let mut remote_cfg = self.config.remote.clone();
        let trimmed_sock = remote_cfg.unix_socket.trim();
        if trimmed_sock.eq_ignore_ascii_case("none") || trimmed_sock.eq_ignore_ascii_case("off") {
            remote_cfg.unix_socket.clear();
        } else if trimmed_sock.is_empty() {
            #[cfg(unix)]
            {
                remote_cfg.unix_socket = resolve_default_unix_socket_path(&self.workspace)
                    .display()
                    .to_string();
            }
        } else {
            let explicit_path = PathBuf::from(trimmed_sock);
            if !unix_socket_staging_fits(&explicit_path) {
                let default_candidate = self.workspace.join(".arah-agent").join("arah.sock");
                if explicit_path == default_candidate {
                    remote_cfg.unix_socket = resolve_default_unix_socket_path(&self.workspace)
                        .display()
                        .to_string();
                } else {
                    tracing::warn!(
                        unix_socket = %explicit_path.display(),
                        "configured remote.unix_socket exceeds the 104-byte Unix sun_path staging limit"
                    );
                }
            }
        }
        let security_policy = DaemonSecurityPolicy {
            allow_shell_tool: self.config.security.allow_shell_tool,
            blocked_shell_patterns: self.config.security.blocked_shell_patterns.clone(),
            workspace_root: Some(self.workspace.clone()),
            allow_remote_custom_cmd: false,
        };
        start_daemon_with_options(
            remote_cfg,
            self.config.profile.name.clone(),
            handler,
            security_policy,
            Some(Arc::clone(&self.services.dag)),
        )
        .await
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.loader.lock().await.shutdown_all().await?;
        self.services.workers.shutdown_all().await?;
        Ok(())
    }
}

const MAX_EVENT_TEXT_BYTES: usize = 32 * 1024;

fn cap_event_text(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    const MARKER: &str = "\n...[truncated]...";
    if max_bytes <= MARKER.len() {
        let mut end = max_bytes.min(s.len());
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_string();
    }
    let budget = max_bytes - MARKER.len();
    let mut end = budget.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&s[..end]);
    out.push_str(MARKER);
    out
}

struct ActiveTurnGuard {
    abort_slot: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    queues_slot: Arc<Mutex<Option<LiveQueuePair>>>,
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.abort_slot.lock() {
            *g = None;
        }
        if let Ok(mut g) = self.queues_slot.lock() {
            *g = None;
        }
    }
}

struct AppRpcHandler {
    app: Arc<ArahAgentApp>,
    turn_lock: Arc<tokio::sync::Mutex<()>>,
    active_turn_abort: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    active_turn_queues: Arc<Mutex<Option<LiveQueuePair>>>,
}

impl AppRpcHandler {
    async fn dispatch_rpc(
        &self,
        method: &str,
        params: Value,
        events: Option<Arc<EventStreamRing>>,
    ) -> Result<Value> {
        match method {
            "ping" => Ok(json!({"pong": true, "profile": self.app.config.profile.name})),
            "status" => Ok(json!({
                "status": "ok",
                "profile": self.app.config.profile.name,
                "plugins": self.app.loaded_plugins().await,
                "tool_count": self.app.services.pipeline.list_specs().len(),
                "unresolved_gates": self.app.services.dag.unresolved_gate_count().unwrap_or(0),
                "auto_refine": self.app.auto_refine_status_json(),
            })),
            "doctor" => Ok(self.app.doctor_report().await),
            "inspect" => Ok(serde_json::to_value(self.app.inspect().await)?),
            "byos_status" => Ok(serde_json::to_value(probe_all_byos_clis())?),
            "list_tools" => Ok(serde_json::to_value(
                self.app.services.pipeline.list_specs(),
            )?),
            "call_tool" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ArahError::Remote("call_tool requires 'name'".into()))?;
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let res = self.app.call_tool(name, args).await;
                Ok(serde_json::to_value(res)?)
            }
            "vfs_read" => {
                let uri = params
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ArahError::Remote("vfs_read requires 'uri'".into()))?;
                let content = self.app.services.vfs.read(uri).await?;
                Ok(json!({"uri": uri, "content": content}))
            }
            "list_sessions" => {
                let sessions = SessionStore::list_sessions(self.app.sessions_dir())?;
                Ok(serde_json::to_value(sessions)?)
            }
            "get_session_entries" => {
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(80)
                    .clamp(1, 500);
                let requested_id = params.get("session_id").and_then(Value::as_str);
                let entries: Vec<Value> = if let Some(sid) = requested_id {
                    // Strictly read-only: NEVER creates phantom session files!
                    let st = SessionStore::open_existing(self.app.sessions_dir(), sid)?;
                    let all = st.entries();
                    let start = all.len().saturating_sub(limit);
                    all[start..]
                        .iter()
                        .map(|e| {
                            let content =
                                st.resolve_content(e).unwrap_or_else(|_| e.content.clone());
                            json!({
                                "id": e.id,
                                "kind": e.kind,
                                "role": e.role,
                                "content": content,
                                "timestamp_ms": e.timestamp_ms,
                                "meta": e.metadata,
                            })
                        })
                        .collect()
                } else {
                    let g = self
                        .app
                        .session
                        .read()
                        .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                    let all = g.entries();
                    let start = all.len().saturating_sub(limit);
                    all[start..]
                        .iter()
                        .map(|e| {
                            let content =
                                g.resolve_content(e).unwrap_or_else(|_| e.content.clone());
                            json!({
                                "id": e.id,
                                "kind": e.kind,
                                "role": e.role,
                                "content": content,
                                "timestamp_ms": e.timestamp_ms,
                                "meta": e.metadata,
                            })
                        })
                        .collect()
                };
                Ok(json!({"entries": entries}))
            }
            "create_session" => {
                let new_id = self.app.switch_session(None)?;
                if let Some(ev) = &events {
                    ev.publish("session.updated", json!({"session_id": new_id}));
                }
                Ok(json!({"session_id": new_id}))
            }
            "switch_session" => {
                let sid = params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ArahError::Remote("switch_session requires 'session_id'".into())
                    })?;
                let active_id = self.app.switch_session(Some(sid))?;
                if let Some(ev) = &events {
                    ev.publish("session.updated", json!({"session_id": active_id}));
                }
                Ok(json!({"session_id": active_id}))
            }
            "branch_session" => {
                let eid = params
                    .get("entry_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ArahError::Remote("branch_session requires 'entry_id'".into())
                    })?;
                {
                    let mut g = self
                        .app
                        .session
                        .write()
                        .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                    g.branch_from(eid)?;
                }
                self.app.bump_auto_refine_branch();
                if let Some(ev) = &events {
                    ev.publish("session.updated", json!({"branched_to": eid}));
                }
                Ok(json!({"ok": true, "head": eid}))
            }
            "set_effort" => {
                let eff = params
                    .get("effort")
                    .and_then(Value::as_str)
                    .unwrap_or("off")
                    .trim()
                    .to_ascii_lowercase();
                if !matches!(eff.as_str(), "" | "off" | "low" | "medium" | "high" | "max") {
                    return Err(ArahError::Remote(format!(
                        "invalid reasoning effort '{eff}'"
                    )));
                }
                let mut p = self.app.current_provider();
                p.reasoning_effort = if eff == "off" {
                    String::new()
                } else {
                    eff.clone()
                };
                self.app.set_active_provider(p);
                Ok(json!({"ok": true, "reasoning_effort": eff}))
            }
            "workspace_diff" => {
                let path = params.get("path").and_then(Value::as_str);
                let diff = self.app.workspace_git_diff(path);
                Ok(json!({"diff": diff}))
            }
            "list_proof_bundles" => {
                let bundles = self.app.list_proof_bundles();
                Ok(json!({"bundles": bundles}))
            }
            "verify_proof_bundle" => {
                let raw_name = params.get("path").and_then(Value::as_str).ok_or_else(|| {
                    ArahError::Remote("verify_proof_bundle requires 'path'".into())
                })?;
                // Restrict strictly to canonicalized files inside `.arah-agent/proof_bundles/`
                let fname = Path::new(raw_name)
                    .file_name()
                    .ok_or_else(|| ArahError::Security("invalid proof bundle filename".into()))?;
                let proof_dir = self.app.workspace.join(".arah-agent").join("proof_bundles");
                let canon_dir = std::fs::canonicalize(&proof_dir).map_err(|_| {
                    ArahError::Security("proof_bundles directory does not exist".into())
                })?;
                let full = canon_dir.join(fname);
                let canon_file = std::fs::canonicalize(&full).map_err(|e| {
                    ArahError::Remote(format!(
                        "proof bundle '{}' not found: {e}",
                        fname.to_string_lossy()
                    ))
                })?;
                if !canon_file.starts_with(&canon_dir) || !canon_file.is_file() {
                    return Err(ArahError::Security(
                        "proof bundle path escapes proof_bundles directory".into(),
                    ));
                }
                let text = std::fs::read_to_string(&canon_file)?;
                let bundle: ProofCarryingBundle = serde_json::from_str(&text)?;
                let tape_guard = self.app.services.tape.read().ok();
                let report = bundle.verify_offline(tape_guard.as_deref());
                Ok(json!({
                    "path": fname.to_string_lossy(),
                    "ok": report.valid,
                    "verified_links": report.verified_links,
                    "violations": report.violations,
                    "schema_version": bundle.schema_version,
                    "links": bundle.links.len(),
                }))
            }
            "list_files" => {
                let prefix = params
                    .get("prefix")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(60)
                    .clamp(1, 200);
                let files: Vec<String> = self
                    .app
                    .list_workspace_files(800)
                    .into_iter()
                    .filter(|f| prefix.is_empty() || f.to_ascii_lowercase().contains(&prefix))
                    .take(limit)
                    .collect();
                Ok(json!({"files": files}))
            }
            "list_models" => {
                let cur = self.app.current_provider();
                let mut models: Vec<String> = crate::auth::PROVIDER_PRESETS
                    .iter()
                    .find(|p| p.id == cur.name)
                    .map(|p| p.curated_models.iter().map(|s| (*s).to_string()).collect())
                    .unwrap_or_default();
                if !cur.model.trim().is_empty() && !models.contains(&cur.model) {
                    models.insert(0, cur.model.clone());
                }
                if models.is_empty() {
                    models.push("default".to_string());
                }
                Ok(json!({
                    "provider": cur.name,
                    "active_model": cur.model,
                    "models": models,
                }))
            }
            "set_model" => {
                let model = params
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ArahError::Remote("set_model requires non-empty 'model'".into())
                    })?;
                let mut cur = self.app.current_provider();
                cur.model = model.to_string();
                self.app.set_active_provider(cur.clone());
                if let Some(ev) = &events {
                    ev.publish(
                        "provider.updated",
                        json!({"provider": cur.name, "model": cur.model}),
                    );
                }
                Ok(json!({"ok": true, "provider": cur.name, "model": cur.model}))
            }
            "steer_turn" => {
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ArahError::Remote("steer_turn requires non-empty 'text'".into())
                    })?;
                let has_active = self
                    .active_turn_queues
                    .lock()
                    .ok()
                    .is_some_and(|g| g.is_some());
                let (expanded, attached_files) = if has_active {
                    self.app.expand_prompt_mentions_with_meta(text).await
                } else {
                    (text.to_string(), Vec::new())
                };
                let queued = if let Ok(g) = self.active_turn_queues.lock()
                    && let Some((steer_q, _)) = g.as_ref()
                    && let Ok(mut q) = steer_q.lock()
                {
                    q.push_back(expanded);
                    true
                } else {
                    false
                };
                let attached_paths: Vec<&str> =
                    attached_files.iter().map(|(p, _)| p.as_str()).collect();
                if queued && let Some(ev) = &events {
                    ev.publish(
                        "turn.steered",
                        json!({"text": text, "attached_files": attached_paths}),
                    );
                }
                Ok(json!({"ok": queued, "attached_files": attached_paths}))
            }
            "queue_followup" => {
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ArahError::Remote("queue_followup requires non-empty 'text'".into())
                    })?;
                let has_active = self
                    .active_turn_queues
                    .lock()
                    .ok()
                    .is_some_and(|g| g.is_some());
                let (expanded, attached_files) = if has_active {
                    self.app.expand_prompt_mentions_with_meta(text).await
                } else {
                    (text.to_string(), Vec::new())
                };
                let queued = if let Ok(g) = self.active_turn_queues.lock()
                    && let Some((_, follow_q)) = g.as_ref()
                    && let Ok(mut q) = follow_q.lock()
                {
                    q.push_back(expanded);
                    true
                } else {
                    false
                };
                let attached_paths: Vec<&str> =
                    attached_files.iter().map(|(p, _)| p.as_str()).collect();
                if queued && let Some(ev) = &events {
                    ev.publish(
                        "turn.queued",
                        json!({"text": text, "attached_files": attached_paths}),
                    );
                }
                Ok(json!({"ok": queued, "attached_files": attached_paths}))
            }
            "refine.status" => Ok(self.app.auto_refine_status_json()),
            "refine.configure" => {
                let parsed_enabled = if let Some(val) = params
                    .get("turn_verification")
                    .or_else(|| params.get("enabled"))
                    && !val.is_null()
                {
                    let enabled = val.as_bool().ok_or_else(|| {
                        ArahError::Remote(
                            "refine.configure 'turn_verification' must be a boolean".into(),
                        )
                    })?;
                    Some(enabled)
                } else {
                    None
                };
                let parsed_max_passes = if let Some(val) = params
                    .get("max_passes")
                    .or_else(|| params.get("max_iterations"))
                    && !val.is_null()
                {
                    let passes_i64 = val
                        .as_i64()
                        .or_else(|| val.as_u64().map(|u| i64::try_from(u).unwrap_or(i64::MAX)))
                        .ok_or_else(|| {
                            ArahError::Remote(
                                "refine.configure 'max_passes' must be a positive integer".into(),
                            )
                        })?;
                    if !(1..=6).contains(&passes_i64) {
                        return Err(ArahError::Config(
                            "refine.configure max_passes must be between 1 and 6".into(),
                        ));
                    }
                    Some(passes_i64 as usize)
                } else {
                    None
                };
                let parsed_verifiers = if let Some(val) = params.get("verifier_commands")
                    && !val.is_null()
                {
                    let arr = val.as_array().ok_or_else(|| {
                        ArahError::Remote(
                            "refine.configure 'verifier_commands' must be an array of strings"
                                .into(),
                        )
                    })?;
                    let mut cmds = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| {
                            ArahError::Remote(
                                "refine.configure 'verifier_commands' entries must be strings"
                                    .into(),
                            )
                        })?;
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            cmds.push(trimmed.to_string());
                        }
                    }
                    if !cmds.is_empty() {
                        if !self.app.config.security.allow_shell_tool {
                            return Err(ArahError::Security(
                                "refine.configure verifier_commands rejected: allow_shell_tool=false"
                                    .into(),
                            ));
                        }
                        for cmd in &cmds {
                            let cmd_lower = cmd.to_ascii_lowercase();
                            for pat in &self.app.config.security.blocked_shell_patterns {
                                let pat_trimmed = pat.trim();
                                if !pat_trimmed.is_empty()
                                    && cmd_lower.contains(&pat_trimmed.to_ascii_lowercase())
                                {
                                    return Err(ArahError::Security(format!(
                                        "refine.configure verifier command matches blocked shell pattern '{pat_trimmed}'"
                                    )));
                                }
                            }
                        }
                    }
                    Some(cmds)
                } else {
                    None
                };
                if let Some(enabled) = parsed_enabled {
                    self.app.set_auto_refine_enabled(enabled);
                }
                if let Some(passes) = parsed_max_passes {
                    self.app.set_auto_refine_max_passes(passes);
                }
                if let Some(cmds) = parsed_verifiers {
                    self.app.set_auto_refine_verifiers(cmds);
                }
                Ok(self.app.auto_refine_status_json())
            }
            "refine.list" => {
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok());
                let c = self
                    .app
                    .services
                    .continual
                    .read()
                    .map_err(|_| ArahError::Runtime("continual lock poisoned".into()))?;
                let all = c.list_revisions();
                let start = match limit {
                    Some(lim) => all.len().saturating_sub(lim.clamp(1, 500)),
                    None => 0,
                };
                let revisions: Vec<Value> = all[start..]
                    .iter()
                    .map(|rev| {
                        json!({
                            "revision_id": rev.revision_id,
                            "key": rev.key,
                            "kind": rev.kind,
                            "scope": rev.scope,
                            "verifier_passed": !rev.rolled_back,
                            "rolled_back": rev.rolled_back,
                            "verifier_note": rev.verifier_note,
                            "diff": ContinualHarness::render_revision_diff(rev),
                        })
                    })
                    .collect();
                Ok(json!({
                    "count": revisions.len(),
                    "revisions": revisions,
                }))
            }
            "refine.rollback" => {
                let rev_id = params
                    .get("revision_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ArahError::Remote("refine.rollback requires non-empty 'revision_id'".into())
                    })?;
                let mut c = self
                    .app
                    .services
                    .continual
                    .write()
                    .map_err(|_| ArahError::Runtime("continual lock poisoned".into()))?;
                let rollback_rev = c.rollback(rev_id)?;
                drop(c);
                let diff = ContinualHarness::render_revision_diff(&rollback_rev);
                Ok(json!({
                    "ok": true,
                    "rolled_back_revision_id": rev_id,
                    "revision_id": rollback_rev.revision_id,
                    "key": rollback_rev.key,
                    "kind": rollback_rev.kind,
                    "scope": rollback_rev.scope,
                    "diff": diff,
                }))
            }
            "cancel_turn" => {
                let cancelled = if let Ok(g) = self.active_turn_abort.lock()
                    && let Some(tx) = g.as_ref()
                {
                    let _ = tx.send(true);
                    true
                } else {
                    false
                };
                Ok(json!({"cancelled": cancelled}))
            }
            "list_subagents" => {
                let list = self.app.services.subagents.list().await;
                Ok(serde_json::to_value(list)?)
            }
            "list_tasks" => {
                let run_id = params.get("run_id").and_then(Value::as_str);
                let tasks = self.app.services.dag.list_tasks(run_id)?;
                Ok(serde_json::to_value(tasks)?)
            }
            "create_task" => {
                let run_id = params
                    .get("run_id")
                    .and_then(Value::as_str)
                    .unwrap_or("remote_run");
                let title = params
                    .get("title")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ArahError::Remote("create_task requires 'title'".into()))?;
                let agent_id = params
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("arah-agent");
                let deps: Vec<String> = params
                    .get("depends_on")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let task = self
                    .app
                    .services
                    .dag
                    .create_task(run_id, None, title, agent_id, &deps)?;
                Ok(serde_json::to_value(task)?)
            }
            "open_gate" => {
                let run_id = params
                    .get("run_id")
                    .and_then(Value::as_str)
                    .unwrap_or("remote_run");
                let gate_id = params
                    .get("gate_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ArahError::Remote("open_gate requires 'gate_id'".into()))?;
                let prompt = params
                    .get("prompt")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ArahError::Remote("open_gate requires 'prompt'".into()))?;
                let ttl_ms = params.get("ttl_ms").and_then(Value::as_i64);
                let rec = self
                    .app
                    .services
                    .dag
                    .open_decision_gate_with_ttl(run_id, gate_id, prompt, ttl_ms)?;
                if let Some(ev) = &events {
                    ev.publish(
                        "gate.opened",
                        serde_json::to_value(&rec).unwrap_or_default(),
                    );
                }
                Ok(serde_json::to_value(rec)?)
            }
            "expire_gates" => {
                let expired = self.app.services.dag.expire_stale_gates()?;
                Ok(json!({"expired_count": expired}))
            }
            "list_gates" => {
                let run_id = params.get("run_id").and_then(Value::as_str);
                let gates = self.app.services.dag.list_gates(run_id)?;
                Ok(serde_json::to_value(gates)?)
            }
            "list_guards" => Ok(json!({
                "guards": self.app.services.pipeline.guard_ids(),
                "profile": self.app.config.profile.name,
            })),
            "decide_gate" => {
                let gate_id = params
                    .get("gate_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ArahError::Remote("decide_gate requires 'gate_id'".into()))?;
                let decision = params
                    .get("decision")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ArahError::Remote("decide_gate requires 'decision'".into()))?;
                let actor = params
                    .get("decider")
                    .or_else(|| params.get("actor"))
                    .and_then(Value::as_str)
                    .unwrap_or("remote_peer");
                let (won, winner) = self
                    .app
                    .services
                    .dag
                    .decide_gate(gate_id, decision, actor)?;
                let payload = json!({
                    "gate_id": gate_id,
                    "won": won,
                    "winner": winner,
                    "actor": actor,
                });
                if let Some(ev) = &events {
                    ev.publish("gate.decided", payload.clone());
                }
                Ok(payload)
            }
            "tape_verify" => {
                let gval = params
                    .get("graph")
                    .ok_or_else(|| ArahError::Remote("tape_verify requires 'graph'".into()))?;
                let ir: TapeGraphIR = serde_json::from_value(gval.clone())?;
                let receipt = verify_tape_graph(&ir);
                Ok(serde_json::to_value(receipt)?)
            }
            "run_prompt" => {
                let prompt = params
                    .get("prompt")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ArahError::Remote("run_prompt requires 'prompt'".into()))?;
                let goal = params.get("goal").and_then(Value::as_str);
                let Ok(_turn_guard) = self.turn_lock.try_lock() else {
                    return Err(ArahError::Remote(
                        "a turn is already running; use steer_turn, queue_followup, or cancel_turn"
                            .into(),
                    ));
                };
                let expanded_prompt = self.app.expand_prompt_mentions(prompt).await;
                let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
                let steer_q = Arc::new(Mutex::new(VecDeque::new()));
                let follow_q = Arc::new(Mutex::new(VecDeque::new()));
                if let Ok(mut g) = self.active_turn_abort.lock() {
                    *g = Some(abort_tx);
                }
                if let Ok(mut g) = self.active_turn_queues.lock() {
                    *g = Some((Arc::clone(&steer_q), Arc::clone(&follow_q)));
                }
                let _cleanup = ActiveTurnGuard {
                    abort_slot: Arc::clone(&self.active_turn_abort),
                    queues_slot: Arc::clone(&self.active_turn_queues),
                };
                let sink: Option<StreamSink> = events.clone().map(|ev_ring| {
                    Arc::new(move |se: StreamEvent| match se {
                        StreamEvent::TextDelta(t) => {
                            ev_ring.publish("turn.delta", json!({"text": t}));
                        }
                        StreamEvent::ThinkingDelta(t) => {
                            ev_ring.publish("turn.thinking", json!({"text": t}));
                        }
                        StreamEvent::ToolStart {
                            call_id,
                            name,
                            args_preview,
                        } => {
                            ev_ring.publish(
                                "tool.start",
                                json!({"call_id": call_id, "name": name, "args_preview": args_preview}),
                            );
                        }
                        StreamEvent::ToolEnd {
                            call_id,
                            name,
                            ok,
                            blocked_by,
                            elapsed_ms,
                            summary,
                            diff,
                            output_preview,
                            output_full,
                            output_lines,
                        } => {
                            let capped_diff = diff
                                .as_deref()
                                .map(|d| cap_event_text(d, MAX_EVENT_TEXT_BYTES));
                            let capped_preview = output_preview
                                .as_deref()
                                .map(|p| cap_event_text(p, MAX_EVENT_TEXT_BYTES));
                            let capped_output_full = output_full
                                .as_deref()
                                .map(|o| cap_event_text(o, MAX_EVENT_TEXT_BYTES));
                            ev_ring.publish(
                                "tool.end",
                                json!({
                                    "call_id": call_id,
                                    "name": name,
                                    "ok": ok,
                                    "blocked_by": blocked_by,
                                    "elapsed_ms": elapsed_ms,
                                    "summary": summary,
                                    "diff": capped_diff,
                                    "output_preview": capped_preview,
                                    "output_full": capped_output_full,
                                    "output_lines": output_lines,
                                }),
                            );
                        }
                        StreamEvent::AutoRefine {
                            phase,
                            pass,
                            max_passes,
                            verifier_passed,
                            summary,
                            revision_id,
                            details,
                        } => {
                            let output_lines =
                                details.as_deref().map_or(0, |d| d.lines().count());
                            let ok_flag = match phase.as_str() {
                                "passed" | "distilled" => Some(true),
                                "stopped" | "failed" => Some(false),
                                _ => None,
                            };
                            let looks_like_diff = details.as_deref().is_some_and(|d| {
                                d.contains("\n+++ ")
                                    || d.contains("\n@@ ")
                                    || d.starts_with("--- ")
                            });
                            let capped_details = details
                                .as_deref()
                                .map(|d| cap_event_text(d, MAX_EVENT_TEXT_BYTES));
                            let (diff, output_full) = if looks_like_diff {
                                (capped_details, None)
                            } else {
                                (None, capped_details)
                            };
                            let refine_id = revision_id
                                .clone()
                                .unwrap_or_else(|| format!("pass_{pass}"));
                            ev_ring.publish(
                                "turn.auto_refine",
                                json!({
                                    "type": "auto_refine",
                                    "phase": &phase,
                                    "pass": pass,
                                    "max_passes": max_passes,
                                    "verifier_passed": verifier_passed,
                                    "summary": &summary,
                                    "revision_id": &revision_id,
                                    "iteration": pass,
                                    "max_iterations": max_passes,
                                    "refine_id": refine_id,
                                    "ok": ok_flag,
                                    "output_full": output_full,
                                    "diff": diff,
                                    "output_lines": output_lines,
                                }),
                            );
                        }
                        _ => {}
                    }) as StreamSink
                });
                let res = self
                    .app
                    .run_prompt_streaming_full(
                        &expanded_prompt,
                        goal,
                        None,
                        sink,
                        Some(abort_rx),
                        Some((steer_q, follow_q)),
                    )
                    .await;
                drop(_cleanup);
                if let Some(ev) = &events {
                    let (auto_refine_passes, auto_refine_events) = match &res {
                        Ok(out) => (out.auto_refine_passes, out.auto_refine_events.len()),
                        Err(_) => (0, 0),
                    };
                    ev.publish(
                        "turn.completed",
                        json!({
                            "ok": res.is_ok(),
                            "auto_refine_passes": auto_refine_passes,
                            "auto_refine_events": auto_refine_events,
                        }),
                    );
                }
                Ok(serde_json::to_value(res?)?)
            }
            other => Err(ArahError::Remote(format!("unknown RPC method '{other}'"))),
        }
    }
}

#[async_trait]
impl RpcHandler for AppRpcHandler {
    async fn handle_rpc(&self, method: &str, params: Value) -> Result<Value> {
        self.dispatch_rpc(method, params, None).await
    }

    async fn handle_rpc_with_events(
        &self,
        method: &str,
        params: Value,
        events: Arc<EventStreamRing>,
    ) -> Result<Value> {
        self.dispatch_rpc(method, params, Some(events)).await
    }
}
