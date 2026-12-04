//! `ArahAgentApp`: composition root wiring config, tape, spatiotemporal microkernel,
//! core engine, runtime, plugins (built-in + external JSON-RPC), and remote E2EE RPC.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use serde_json::{Value, json};

use arah_config::{Config, ConfigLoadResult, LoadOptions, ProviderConfig, load_config};
use arah_core::{
    AbortSignal, AgentLoop, ContextManager, ContinualHarness, HashlineEditor, InternalVFS,
    LlmProvider, LoopTurnOutcome, SessionStore, StreamSink, SubagentSupervisor,
    ToolExecutionPipeline, TtsrEngine, build_provider, resolve_api_key,
};
use arah_kernel::{InspectionReport, KernelContext, Plugin, PluginLoader};
use arah_plugins::{
    ArahPlugin, CoreBuiltinsPlugin, CoreServices, DemoticPlugin, SynergyPlugin,
    discover_external_plugins,
};
use arah_remote::{RpcHandler, RunningDaemon, start_daemon};
use arah_runtime::{ComputeWatchdog, FleetRegistry, MultiVenvKernelPool, OrchestrationDAG};
use arah_tape::{LeanVerifierBackend, TapeGraphIR, TapeStore, verify_tape_graph};
use arah_types::{ArahError, Result, ToolCallRequest, ToolExecutionResult};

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
        let cur_provider = self.current_provider();
        let provider: Arc<dyn LlmProvider> = match provider_override {
            Some(p) => p,
            None => build_provider(&cur_provider, None)?,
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
        agent.run_turn(prompt, goal).await
    }

    pub async fn start_remote_daemon(self: &Arc<Self>) -> Result<RunningDaemon> {
        let handler = Arc::new(AppRpcHandler {
            app: Arc::clone(self),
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
}

#[async_trait]
impl RpcHandler for AppRpcHandler {
    async fn handle_rpc(&self, method: &str, params: Value) -> Result<Value> {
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
                Ok(json!({
                    "gate_id": gate_id,
                    "won": won,
                    "winner": winner,
                    "actor": actor,
                }))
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
                let out = self.app.run_prompt(prompt, goal, None).await?;
                Ok(serde_json::to_value(out)?)
            }
            other => Err(ArahError::Remote(format!("unknown RPC method '{other}'"))),
        }
    }
}
