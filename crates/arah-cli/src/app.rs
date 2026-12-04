//! `ArahAgentApp`: composition root wiring config, tape, spatiotemporal microkernel,
//! core engine, runtime, plugins (built-in + external JSON-RPC), and remote E2EE RPC.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use serde_json::{Value, json};

use arah_config::{Config, ConfigLoadResult, LoadOptions, ProviderConfig, load_config};
use arah_core::{
    AbortSignal, AcpSubscriptionProvider, AgentLoop, ByosKind, ClaudeCliProvider,
    CodexAppServerProvider, ContextManager, ContinualHarness, HashlineEditor, InternalVFS,
    LlmProvider, LoopTurnOutcome, SessionStore, StreamEvent, StreamSink, SubagentSupervisor,
    ToolExecutionPipeline, TtsrEngine, build_provider, is_byos_provider_name, probe_all_byos_clis,
    resolve_api_key,
};
use arah_kernel::{InspectionReport, KernelContext, Plugin, PluginLoader};
use arah_plugins::{
    ArahPlugin, CoreBuiltinsPlugin, CoreServices, DemoticPlugin, SynergyPlugin,
    discover_external_plugins,
};
use arah_remote::{EventStreamRing, RpcHandler, RunningDaemon, start_daemon};
use arah_runtime::{ComputeWatchdog, FleetRegistry, MultiVenvKernelPool, OrchestrationDAG};
use arah_tape::{
    LeanVerifierBackend, ProofCarryingBundle, TapeGraphIR, TapeStore, verify_tape_graph,
};
use arah_types::{ArahError, Result, ToolCallRequest, ToolExecutionResult};

/// Shared `(steering_queue, followup_queue)` pair for live mid-turn interactive steering.
pub type LiveQueuePair = (Arc<Mutex<VecDeque<String>>>, Arc<Mutex<VecDeque<String>>>);

pub struct ArahAgentApp {
    pub config: Config,
    pub active_provider: RwLock<ProviderConfig>,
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
        let subagents = Arc::new(SubagentSupervisor::new(
            config.clone(),
            sessions_dir,
            Arc::clone(&pipeline),
            Arc::clone(&tape),
            Arc::clone(&ttsr),
            Some(Arc::clone(&continual)),
        ));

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
        Ok(Self {
            config,
            active_provider,
            load_result,
            workspace: ws,
            services,
            loader: tokio::sync::Mutex::new(loader),
            session,
            fleet: FleetRegistry::with_defaults(),
        })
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

    /// Hot-switches the active JSONL session store in-place (preserving shared VFS & pipeline locks).
    pub fn switch_session(&self, session_id: Option<&str>) -> Result<String> {
        let opened = SessionStore::open_or_create(
            self.sessions_dir(),
            session_id,
            &format!("arah-agent ({})", self.config.profile.name),
        )?;
        let new_id = opened.session_id().to_string();
        let mut guard = self
            .session
            .write()
            .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
        *guard = opened;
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
        let cred_configured = if cur_provider.name == "mock"
            || cur_provider.name == "ollama"
            || cur_provider.api_key_env.trim().is_empty()
        {
            true
        } else if let Some(kind) = ByosKind::from_provider_name(&cur_provider.name) {
            arah_core::probe_byos_cli(kind).installed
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
            }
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
        })
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> ToolExecutionResult {
        let snap = self.services.pipeline.snapshot();
        self.services
            .pipeline
            .execute_one(
                &snap,
                ToolCallRequest {
                    call_id: format!("cli_{}", std::process::id()),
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
        let prefix = format!(
            "You are arah-agent running profile '{}' ({}). Follow all verified tool receipts and monotonic guards.",
            self.config.profile.name, self.config.profile.description
        );
        let ctx_mgr = ContextManager::new(
            prefix,
            self.config.loop_cfg.context_token_budget,
            self.config.loop_cfg.compaction_trigger_ratio,
        );
        let mut agent = AgentLoop::new(
            loop_cfg,
            provider,
            Arc::clone(&self.services.pipeline),
            Arc::clone(&self.session),
            Arc::clone(&self.services.tape),
            ctx_mgr,
            Arc::clone(&self.services.ttsr),
            Some(Arc::clone(&self.services.continual)),
        );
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

    /// Builds the active `LlmProvider` pinned to this app's canonical `workspace`.
    pub fn build_provider_for_workspace(
        &self,
        cfg: &ProviderConfig,
    ) -> Result<Arc<dyn LlmProvider>> {
        if let Some(kind) = ByosKind::from_provider_name(&cfg.name) {
            return match kind {
                ByosKind::Antigravity | ByosKind::Kimi | ByosKind::CustomAcp => Ok(Arc::new(
                    AcpSubscriptionProvider::new(kind, cfg.clone())
                        .with_workspace(self.workspace.clone()),
                )),
                ByosKind::Codex => Ok(Arc::new(
                    CodexAppServerProvider::new(cfg.clone()).with_workspace(self.workspace.clone()),
                )),
                ByosKind::Claude => Ok(Arc::new(
                    ClaudeCliProvider::new(cfg.clone()).with_workspace(self.workspace.clone()),
                )),
            };
        }
        build_provider(cfg, None)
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
            active_turn_abort: Mutex::new(None),
        });
        start_daemon(
            self.config.remote.clone(),
            self.config.profile.name.clone(),
            handler,
        )
        .await
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.loader.lock().await.shutdown_all().await?;
        self.services.workers.shutdown_all().await?;
        Ok(())
    }
}

struct AppRpcHandler {
    app: Arc<ArahAgentApp>,
    active_turn_abort: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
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
                    let st = SessionStore::open_or_create(
                        self.app.sessions_dir(),
                        Some(sid),
                        &format!("arah-agent ({})", self.app.config.profile.name),
                    )?;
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
                let mut g = self
                    .app
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                g.branch_from(eid)?;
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
                // Restrict strictly to files inside `.arah-agent/proof_bundles/` (blocks path traversal!)
                let fname = Path::new(raw_name)
                    .file_name()
                    .ok_or_else(|| ArahError::Security("invalid proof bundle filename".into()))?;
                let full = self
                    .app
                    .workspace
                    .join(".arah-agent")
                    .join("proof_bundles")
                    .join(fname);
                let text = std::fs::read_to_string(&full)?;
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
                let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
                if let Ok(mut g) = self.active_turn_abort.lock() {
                    *g = Some(abort_tx);
                }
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
                            elapsed_ms,
                            summary,
                            ..
                        } => {
                            ev_ring.publish(
                                "tool.end",
                                json!({"call_id": call_id, "name": name, "ok": ok, "elapsed_ms": elapsed_ms, "summary": summary}),
                            );
                        }
                        _ => {}
                    }) as StreamSink
                });
                let res = self
                    .app
                    .run_prompt_streaming_abortable(prompt, goal, None, sink, Some(abort_rx))
                    .await;
                if let Ok(mut g) = self.active_turn_abort.lock() {
                    *g = None;
                }
                if let Some(ev) = &events {
                    ev.publish("turn.completed", json!({"ok": res.is_ok()}));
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
