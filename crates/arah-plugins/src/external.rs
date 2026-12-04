//! Language-agnostic external JSON-RPC plugin bridge (`ExternalPlugin` + discovery).
//! Lets third-party authors write plugins in Python, TypeScript/Bun, or Rust using
//! `plugin.toml` + NDJSON stdio RPC (`manifest`, `call_tool`, `read_vfs`, `shutdown`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use uuid::Uuid;

use arah_config::Config;
use arah_core::ToolSpec;
use arah_kernel::{KernelContext, Plugin};
use arah_types::{ArahError, PluginManifest, Result};

use crate::core_builtins::CoreServices;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalPluginConfig {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_proto")]
    pub protocol: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
}

fn default_proto() -> String {
    "arah-plugin-jsonrpc-v1".to_string()
}

struct ExternalProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

struct ExternalRpcClient {
    plugin_dir: PathBuf,
    cfg: ExternalPluginConfig,
    proc: Mutex<Option<ExternalProcess>>,
}

impl ExternalRpcClient {
    fn new(plugin_dir: PathBuf, cfg: ExternalPluginConfig) -> Self {
        Self {
            plugin_dir,
            cfg,
            proc: Mutex::new(None),
        }
    }

    async fn ensure_started(&self, slot: &mut Option<ExternalProcess>) -> Result<()> {
        if let Some(p) = slot.as_mut() {
            if p.child.try_wait()?.is_none() {
                return Ok(());
            }
            *slot = None;
        }
        let mut cmd = Command::new(&self.cfg.command);
        cmd.args(&self.cfg.args)
            .current_dir(&self.plugin_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            ArahError::Runtime(format!(
                "failed to spawn external plugin '{}' ({} {:?}): {e}",
                self.cfg.id, self.cfg.command, self.cfg.args
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ArahError::Runtime("external plugin stdin unavailable".into()))?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| ArahError::Runtime("external plugin stdout unavailable".into()))?,
        );
        *slot = Some(ExternalProcess {
            child,
            stdin,
            stdout,
        });
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let mut guard = self.proc.lock().await;
        self.ensure_started(&mut guard).await?;
        let req = json!({
            "id": format!("ext_{}", Uuid::new_v4().simple()),
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');

        let proc = guard
            .as_mut()
            .ok_or_else(|| ArahError::Runtime("external plugin not running".into()))?;
        proc.stdin.write_all(line.as_bytes()).await?;
        proc.stdin.flush().await?;

        let mut resp_line = String::new();
        let n = tokio::time::timeout(
            Duration::from_secs(20),
            proc.stdout.read_line(&mut resp_line),
        )
        .await
        .map_err(|_| {
            ArahError::Runtime(format!(
                "external plugin '{}' timed out on '{method}'",
                self.cfg.id
            ))
        })??;
        if n == 0 {
            *guard = None;
            return Err(ArahError::Runtime(format!(
                "external plugin '{}' exited unexpectedly during '{method}'",
                self.cfg.id
            )));
        }
        let parsed: Value = serde_json::from_str(resp_line.trim())?;
        if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
        } else {
            let err = parsed
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("external plugin error");
            Err(ArahError::Runtime(format!(
                "external plugin '{}' error: {err}",
                self.cfg.id
            )))
        }
    }

    async fn shutdown(&self) {
        let mut guard = self.proc.lock().await;
        if let Some(mut p) = guard.take() {
            let stop = "{\"id\":\"shutdown\",\"method\":\"shutdown\",\"params\":{}}\n";
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                let _ = p.stdin.write_all(stop.as_bytes()).await;
                let _ = p.stdin.flush().await;
                let _ = p.child.wait().await;
            })
            .await;
            let _ = p.child.kill().await;
        }
    }
}

/// Wraps any external JSON-RPC plugin directory (`plugin.toml` + script/binary) as a first-class [`Plugin`].
pub struct ExternalPlugin {
    cfg: ExternalPluginConfig,
    client: Arc<ExternalRpcClient>,
}

impl ExternalPlugin {
    pub fn from_dir(plugin_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = plugin_dir.as_ref().to_path_buf();
        let raw = fs::read_to_string(dir.join("plugin.toml"))?;
        let cfg: ExternalPluginConfig = toml::from_str(&raw).map_err(|e| {
            ArahError::Config(format!("invalid plugin.toml in '{}': {e}", dir.display()))
        })?;
        let client = Arc::new(ExternalRpcClient::new(dir, cfg.clone()));
        Ok(Self { cfg, client })
    }
}

#[async_trait]
impl Plugin for ExternalPlugin {
    fn manifest(&self) -> PluginManifest {
        let mut reqs = vec!["core.services".to_string(), "core".to_string()];
        for r in &self.cfg.requires {
            if !reqs.contains(r) {
                reqs.push(r.clone());
            }
        }
        PluginManifest {
            id: self.cfg.id.clone(),
            name: self.cfg.name.clone(),
            version: self.cfg.version.clone(),
            description: self.cfg.description.clone(),
            requires: reqs,
            optional_requires: vec![],
            provides: vec![format!("external.{}", self.cfg.id)],
            chains: vec![],
            isolated_services: vec![],
        }
    }

    async fn mount(&self, ctx: &KernelContext, _config: &Config) -> Result<()> {
        let svc = ctx.require::<CoreServices>("core.services", true)?;
        let manifest_val = self.client.request("manifest", json!({})).await?;

        // Register all tools announced by the external plugin
        if let Some(tools) = manifest_val.get("tools").and_then(Value::as_array) {
            for t in tools {
                let tname = t
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if tname.is_empty() {
                    continue;
                }
                let tdesc = t
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("External plugin tool")
                    .to_string();
                let params = t
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"}));
                let safe = t
                    .get("concurrency_safe")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                let cli = Arc::clone(&self.client);
                let call_name = tname.clone();
                svc.pipeline.register_tool(
                    ToolSpec {
                        name: tname,
                        description: tdesc,
                        parameters: params,
                        concurrency_safe: safe,
                        owner_plugin: self.cfg.id.clone(),
                    },
                    Arc::new(move |args| {
                        let cli = Arc::clone(&cli);
                        let call_name = call_name.clone();
                        Box::pin(async move {
                            cli.request(
                                "call_tool",
                                json!({ "name": call_name, "arguments": args }),
                            )
                            .await
                        })
                    }),
                )?;
            }
        }

        // Register all VFS schemes announced by the external plugin
        let mut registered_schemes = Vec::new();
        if let Some(schemes) = manifest_val.get("vfs_schemes").and_then(Value::as_array) {
            for s in schemes.iter().filter_map(Value::as_str) {
                let cli = Arc::clone(&self.client);
                svc.vfs.register_scheme(
                    s,
                    Arc::new(move |uri| {
                        let cli = Arc::clone(&cli);
                        Box::pin(async move {
                            let res = cli.request("read_vfs", json!({ "uri": uri })).await?;
                            if let Some(text) = res.get("content").and_then(Value::as_str) {
                                Ok(text.to_string())
                            } else {
                                Ok(serde_json::to_string_pretty(&res)?)
                            }
                        })
                    }),
                )?;
                registered_schemes.push(s.to_string());
            }
        }

        ctx.provide(format!("external.{}", self.cfg.id), Arc::new(true))?;

        let pipe_clean = Arc::clone(&svc.pipeline);
        let vfs_clean = Arc::clone(&svc.vfs);
        let cli_clean = Arc::clone(&self.client);
        let pid = self.cfg.id.clone();
        ctx.on_dispose(Arc::new(move || {
            let pipe_clean = Arc::clone(&pipe_clean);
            let vfs_clean = Arc::clone(&vfs_clean);
            let cli_clean = Arc::clone(&cli_clean);
            let pid = pid.clone();
            let schemes = registered_schemes.clone();
            Box::pin(async move {
                pipe_clean.unregister_owner(&pid);
                for s in &schemes {
                    vfs_clean.unregister_scheme(s);
                }
                cli_clean.shutdown().await;
                Ok(())
            })
        }))?;
        Ok(())
    }
}

/// Discovers external plugin directories containing `plugin.toml` under `<workspace>/.arah-agent/plugins/`
/// and any extra configured `plugin_dirs`.
pub fn discover_external_plugins(workspace: &Path, extra_dirs: &[String]) -> Vec<ExternalPlugin> {
    let mut search_roots = vec![workspace.join(".arah-agent").join("plugins")];
    for d in extra_dirs {
        let p = PathBuf::from(d);
        if p.is_absolute() {
            search_roots.push(p);
        } else {
            search_roots.push(workspace.join(p));
        }
    }
    let mut found = Vec::new();
    for root in search_roots {
        if root.join("plugin.toml").is_file() {
            if let Ok(p) = ExternalPlugin::from_dir(&root) {
                found.push(p);
            }
            continue;
        }
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir()
                && p.join("plugin.toml").is_file()
                && let Ok(ext) = ExternalPlugin::from_dir(&p)
            {
                found.push(ext);
            }
        }
    }
    found
}
