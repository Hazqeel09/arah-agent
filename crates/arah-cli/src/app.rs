//! `ArahAgentApp`: composition root wiring config, tape, spatiotemporal microkernel,
//! core engine, runtime, plugins (built-in + external JSON-RPC), and remote E2EE RPC.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use serde_json::{Value, json};

use arah_config::{Config, ConfigLoadResult, LoadOptions, load_config};
use arah_core::{
    AgentLoop, ContextManager, ContinualHarness, HashlineEditor, InternalVFS, LlmProvider,
    LoopTurnOutcome, MockProvider, OpenAICompatibleProvider, SessionStore, ToolExecutionPipeline,
    TtsrEngine,
};
use arah_kernel::{InspectionReport, KernelContext, Plugin, PluginLoader};
use arah_plugins::{
    ArahPlugin, CoreBuiltinsPlugin, CoreServices, DemoticPlugin, SynergyPlugin,
    discover_external_plugins,
};
use arah_remote::{RpcHandler, RunningDaemon, start_daemon};
use arah_runtime::{FleetRegistry, MultiVenvKernelPool, OrchestrationDAG};
use arah_tape::TapeStore;
use arah_types::{ArahError, Result, ToolCallRequest, ToolExecutionResult};

pub struct ArahAgentApp {
    pub config: Config,
    pub load_result: ConfigLoadResult,
    pub workspace: PathBuf,
    pub services: Arc<CoreServices>,
    pub loader: tokio::sync::Mutex<PluginLoader>,
    pub session: Arc<RwLock<SessionStore>>,
    pub fleet: FleetRegistry,
}

impl ArahAgentApp {
    pub async fn boot(workspace: impl AsRef<Path>, opts: LoadOptions) -> Result<Self> {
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

        let tape = Arc::new(RwLock::new(TapeStore::new(
            state_dir.join("tape_blobs"),
            64 * 1024,
        )));
        let vfs = Arc::new(InternalVFS::new(&ws, Arc::clone(&tape)));
        let session = Arc::new(RwLock::new(SessionStore::open_or_create(
            state_dir.join("sessions"),
            None,
            &format!("arah-agent ({})", config.profile.name),
        )?));
        vfs.attach_session(Arc::clone(&session));

        let root_ctx = KernelContext::new_root();
        let pipeline = Arc::new(ToolExecutionPipeline::new(None));
        let ttsr = Arc::new(RwLock::new(TtsrEngine::new()));
        let editor = Arc::new(Mutex::new(HashlineEditor::new(&ws)?));
        let workers = Arc::new(MultiVenvKernelPool::new(&ws));
        let dag = Arc::new(OrchestrationDAG::open(
            state_dir.join("orchestration.sqlite"),
        )?);
        let continual = Arc::new(RwLock::new(ContinualHarness::open(&state_dir)?));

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

        Ok(Self {
            config,
            load_result,
            workspace: ws,
            services,
            loader: tokio::sync::Mutex::new(loader),
            session,
            fleet: FleetRegistry::with_defaults(),
        })
    }

    pub async fn inspect(&self) -> InspectionReport {
        self.loader.lock().await.inspect()
    }

    pub async fn loaded_plugins(&self) -> Vec<String> {
        self.loader.lock().await.loaded_plugins()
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
        json!({
            "profile": self.config.profile.name,
            "workspace": self.workspace.display().to_string(),
            "provider": {
                "name": self.config.provider.name,
                "model": self.config.provider.model,
                "api_base": self.config.provider.api_base,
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
        let provider: Arc<dyn LlmProvider> = match provider_override {
            Some(p) => p,
            None => match self.config.provider.name.as_str() {
                "mock" => Arc::new(MockProvider::new(vec![])),
                _ => Arc::new(OpenAICompatibleProvider::new(self.config.provider.clone())?),
            },
        };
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
            self.config.clone(),
            provider,
            Arc::clone(&self.services.pipeline),
            Arc::clone(&self.session),
            Arc::clone(&self.services.tape),
            ctx_mgr,
            Arc::clone(&self.services.ttsr),
            Some(Arc::clone(&self.services.continual)),
        );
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
            })),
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
