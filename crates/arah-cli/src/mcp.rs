//! Official MCP 2025-03-26 JSON-RPC 2.0 `stdio` Server (`arah-agent mcp`) and
//! one-command subscription bridge installer (`arah-agent setup-mcp <antigravity|claude|codex|kimi|opencode>`).
//!
//! Lets Google Antigravity (`agy` / Antigravity App / IDE), Claude Code, Codex CLI, Kimi Code, and
//! OpenCode run on YOUR existing subscription while executing all Arah + Demotic tools, monotonic
//! guards, VFS, SQLite WAL Decision Gates, and Proof-Carrying Tape verification through `arah-agent`.
//! Also exposes an official Antigravity MCP App (`ui://arah-agent/console.html`,
//! `io.modelcontextprotocol/ui` + `com.google.antigravity/ui` `aux_pane` & `global` entrypoints).

use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use uuid::Uuid;

use arah_remote::MCP_APP_HTML;

use crate::app::ArahAgentApp;

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
pub const MCP_APP_RESOURCE_URI: &str = "ui://arah-agent/console.html";
pub const MCP_APP_MIME_TYPE: &str = "text/html;profile=mcp-app";
pub const OPENCODE_SCHEMA_URL: &str = "https://opencode.ai/config.json";
pub const SUPPORTED_MCP_TARGETS: &[&str] = &["antigravity", "claude", "codex", "kimi", "opencode"];

fn is_valid_jsonrpc_id(v: &Value) -> bool {
    v.is_string() || v.is_i64() || v.is_u64()
}

/// Handles a single MCP JSON-RPC 2.0 request object against `app`.
/// Returns `None` for notifications (valid objects with no `id` field).
pub async fn handle_mcp_request(app: &ArahAgentApp, msg: &Value) -> Option<Value> {
    if !msg.is_object() {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32600, "message": "invalid request: expected JSON object" }
        }));
    }
    let id_field = msg.get("id");
    let jsonrpc_ok = msg.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
    let method_opt = msg.get("method").and_then(Value::as_str);

    // Only silence valid JSON-RPC 2.0 notifications (`jsonrpc == "2.0"` & non-empty `method`, no `id`);
    // malformed objects with no `id` (e.g. `{"foo":"bar"}`) MUST return `-32600`!
    let req_id = match id_field {
        None => {
            if jsonrpc_ok && method_opt.is_some_and(|m| !m.is_empty()) {
                return None;
            }
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "invalid request: expected jsonrpc '2.0' and non-empty 'method'" }
            }));
        }
        Some(v) if is_valid_jsonrpc_id(v) => v.clone(),
        Some(_) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "invalid request: 'id' must be a string or integer" }
            }));
        }
    };

    if !jsonrpc_ok {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": -32600, "message": "invalid request: 'jsonrpc' must be '2.0'" }
        }));
    }
    let Some(method) = method_opt.filter(|m| !m.is_empty()) else {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": -32600, "message": "invalid request: missing 'method'" }
        }));
    };
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let result: Result<Value, (i64, String)> = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "serverInfo": {
                "name": "arah-agent",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {
                "tools": { "listChanged": false },
                "resources": { "subscribe": false, "listChanged": false },
                "prompts": { "listChanged": false },
                "extensions": {
                    "io.modelcontextprotocol/ui": {}
                }
            },
            "instructions": format!(
                "arah-agent ({}) exposes verification-first Arah & Demotic tools, locked monotonic guards, internal VFS, and Proof-Carrying Execution bundles.",
                app.config.profile.name
            )
        })),
        "ping" => Ok(json!({})),
        "tools/list" => {
            let mut tools: Vec<Value> = app
                .services
                .pipeline
                .list_specs()
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": if t.parameters.is_object() {
                            t.parameters
                        } else {
                            json!({"type": "object", "properties": {}})
                        }
                    })
                })
                .collect();
            // Register the interactive MCP App surface for Antigravity App (v2.34+)
            tools.push(json!({
                "name": "arah_console",
                "description": "Open the interactive arah-agent verification, Compute Watchdog, Decision Gate, and Tape inspection panel (plain-text summary on non-UI clients).",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "_meta": {
                    "ui": {
                        "resourceUri": MCP_APP_RESOURCE_URI
                    },
                    "com.google.antigravity/ui": {
                        "entrypoints": [
                            { "type": "aux_pane", "title": "arah-agent Console" },
                            { "type": "global", "title": "arah-agent Console" }
                        ]
                    }
                }
            }));
            Ok(json!({ "tools": tools }))
        }
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args_val = params.get("arguments");
            if name.is_empty() {
                Err((-32602, "tools/call requires non-empty 'name'".into()))
            } else if let Some(av) = args_val
                && !av.is_object()
                && !av.is_null()
            {
                Err((
                    -32602,
                    "tools/call 'arguments' must be a JSON object".into(),
                ))
            } else if name == "arah_console" {
                let doc = app.doctor_report().await;
                let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
                Ok(json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": doc,
                    "isError": false
                }))
            } else if !app
                .services
                .pipeline
                .list_specs()
                .iter()
                .any(|t| t.name == name)
            {
                Err((-32602, format!("unknown tool '{name}'")))
            } else {
                let args = args_val
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let res = app.call_tool(name, args).await;
                let text = if res.ok {
                    serde_json::to_string_pretty(&res.output).unwrap_or_else(|_| "ok".into())
                } else {
                    res.error
                        .clone()
                        .unwrap_or_else(|| format!("tool '{name}' failed"))
                };
                Ok(json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": {
                        "ok": res.ok,
                        "blocked_by": res.blocked_by,
                        "elapsed_ms": res.elapsed_ms,
                        "output": res.output,
                        "error": res.error,
                    },
                    "isError": !res.ok
                }))
            }
        }
        "resources/list" => {
            let mut resources = vec![
                json!({
                    "uri": MCP_APP_RESOURCE_URI,
                    "name": "arah-agent Interactive Console",
                    "description": "MCP App HTML surface for Antigravity App side-panel & full-page verification console",
                    "mimeType": MCP_APP_MIME_TYPE
                }),
                json!({
                    "uri": "tape://list",
                    "name": "Live TapeStore Drops",
                    "description": "All verified structural Tape drops in the current workspace",
                    "mimeType": "application/json"
                }),
            ];
            let schemes = app.services.vfs.list_schemes();
            if schemes.iter().any(|s| s == "arah") {
                resources.push(json!({
                    "uri": "arah://bundles",
                    "name": "Sealed arah-pce-v1 Proof Bundles",
                    "description": "Offline-auditable Proof-Carrying Execution bundles",
                    "mimeType": "application/json"
                }));
                resources.push(json!({
                    "uri": "arah://procedures",
                    "name": "Arah v1.2.0 ProcedureLibrary & Guardrails",
                    "description": "All 24 built-in repair recipes & negative guardrails",
                    "mimeType": "application/json"
                }));
                resources.push(json!({
                    "uri": "arah://prediction_cache",
                    "name": "Arah v1.2.0 PredictionCache Stats",
                    "description": "Cached prediction streams and saved USD/compute seconds",
                    "mimeType": "application/json"
                }));
            }
            if schemes.iter().any(|s| s == "demotic") {
                resources.push(json!({
                    "uri": "demotic://capabilities",
                    "name": "Demotic v0.15.0 Capability Manifest",
                    "description": "SHA-256 manifest of 98 tools, 14 oracles, and 56 Lean-4 proofs",
                    "mimeType": "application/json"
                }));
                resources.push(json!({
                    "uri": "demotic://workspace/poses",
                    "name": "Demotic Live Workspace Poses",
                    "description": "Currently loaded molecular structures in AgentWorkspace",
                    "mimeType": "application/json"
                }));
                resources.push(json!({
                    "uri": "demotic://workspace/ledger",
                    "name": "Demotic Provenance Ledger",
                    "description": "SHA-256 provenance DAG of Demotic workspace operations",
                    "mimeType": "application/json"
                }));
                resources.push(json!({
                    "uri": "demotic://theorems",
                    "name": "Demotic 56 Formal Lean-4 Theorems",
                    "description": "Complete Demotic v0.15.0 formal theorem & certifier registry",
                    "mimeType": "application/json"
                }));
            }
            Ok(json!({ "resources": resources }))
        }
        "resources/templates/list" => {
            let mut templates = vec![
                json!({
                    "uriTemplate": "tape://{uid}",
                    "name": "TapeStore Drop",
                    "description": "Read a specific verified Tape drop by UID",
                    "mimeType": "application/json"
                }),
                json!({
                    "uriTemplate": "file://{path}",
                    "name": "Workspace File",
                    "description": "Read a workspace-scoped file safely via InternalVFS",
                    "mimeType": "text/plain"
                }),
            ];
            let schemes = app.services.vfs.list_schemes();
            if schemes.iter().any(|s| s == "arah") {
                templates.push(json!({
                    "uriTemplate": "arah://{resource}",
                    "name": "Arah Verification Artifact",
                    "description": "Read Arah v1.2.0 Director, prediction_cache, procedures, or proof bundles",
                    "mimeType": "application/json"
                }));
            }
            if schemes.iter().any(|s| s == "demotic") {
                templates.push(json!({
                    "uriTemplate": "demotic://{resource}",
                    "name": "Demotic v0.15.0 Resource",
                    "description": "Read Demotic capabilities, workspace/poses, workspace/ledger, theorems, oracles, or donors",
                    "mimeType": "application/json"
                }));
            }
            Ok(json!({ "resourceTemplates": templates }))
        }
        "resources/read" => {
            let uri = params
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if uri == MCP_APP_RESOURCE_URI {
                Ok(json!({
                    "contents": [{
                        "uri": MCP_APP_RESOURCE_URI,
                        "mimeType": MCP_APP_MIME_TYPE,
                        "text": MCP_APP_HTML
                    }]
                }))
            } else if !uri.is_empty() {
                match app.services.vfs.read(uri).await {
                    Ok(content) => {
                        let mime = if uri == "arah://journal" {
                            "application/x-ndjson"
                        } else if uri.starts_with("tape://")
                            || uri.starts_with("arah://")
                            || uri.starts_with("demotic://")
                            || uri.ends_with(".json")
                        {
                            "application/json"
                        } else {
                            "text/plain"
                        };
                        Ok(json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": mime,
                                "text": content
                            }]
                        }))
                    }
                    Err(e) => Err((-32002, format!("resource read failed for '{uri}': {e}"))),
                }
            } else {
                Err((-32602, "resources/read requires 'uri'".into()))
            }
        }
        "prompts/list" => Ok(json!({
            "prompts": [
                {
                    "name": "arah-paradigm",
                    "description": "Steer the model away from generic training/ML habits into Arah's training-free, OS-isolated Author/Verifier & Director paradigm.",
                    "arguments": []
                },
                {
                    "name": "demotic-paradigm",
                    "description": "Enforce Demotic preflight unit discipline, multi-draw confirmation, and SHA-256 oracle verification.",
                    "arguments": []
                }
            ]
        })),
        "prompts/get" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match name {
                "arah-paradigm" => Ok(json!({
                    "description": "Arah v1.2.0 verification-first paradigm prompt",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": "Operate strictly under the Arah v1.2.0 paradigm via the connected arah-agent MCP server: (1) never fall back to conventional fine-tuning or donor vendoring; use zero-SGD closed-form solvers (`arah_zero_sgd_solve`: Ledoit-Wolf, James-Stein, prior-anchored MAP, conditional logit, confounder centering, RLDA) where applicable; (2) consult `arah_director_rank` and `arah_plan_experiment` (with `PredictionCache`) before launching correlated compute; (3) run `arah_kernel_verify` before deploying custom tensor kernels; (4) preserve OS-isolated Author/Verifier boundaries, inspect `arah_taped_pebble_and_circuits` / `arah_eval_audit`, and seal claims through `arah_verifier_render_report` and `arah-pce-v1` proof bundles."
                        }
                    }]
                })),
                "demotic-paradigm" => Ok(json!({
                    "description": "Demotic v0.15.0 scientific verification prompt",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": "Operate strictly under Demotic v0.15.0 verification discipline via arah-agent MCP: start with `demotic_openbox_brief` (or `plan_design_campaign` + `proof_carrying_audit`); leverage the 98-tool toolbox, 14 SHA-256 oracles, and 56 Lean-4 proofs; enforce condition-parity (`demotic_preregistered_eval`), separate PoseBusters chemical validity from `rmsd_le_2A`, check CellGemma off-tumor vital-organ & BSB penetration (`demotic_virtual_cell_codesign`), rerank multi-model ensembles with orthogonal all-atom physics (`demotic_rerank_multimodel`), mint figures via `demotic_mint_figure`, and audit all manuscript numbers via `demotic_audit_claims`."
                        }
                    }]
                })),
                other => Err((-32602, format!("unknown prompt '{other}'"))),
            }
        }
        other => Err((-32601, format!("method not found: '{other}'"))),
    };

    let response = match result {
        Ok(res) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": res
        }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": code, "message": message }
        }),
    };
    Some(response)
}

/// Handles either a single JSON-RPC 2.0 request object or a JSON-RPC 2.0 batch array.
pub async fn handle_mcp_payload(app: &ArahAgentApp, payload: &Value) -> Option<Value> {
    match payload {
        Value::Array(items) => {
            if items.is_empty() {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32600, "message": "invalid request: empty batch" }
                }));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if let Some(resp) = handle_mcp_request(app, item).await {
                    out.push(resp);
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(Value::Array(out))
            }
        }
        other => handle_mcp_request(app, other).await,
    }
}

/// Runs the official MCP 2025-03-26 NDJSON JSON-RPC 2.0 server over `stdin`/`stdout`.
/// Dispatches concurrent requests bounded by a semaphore through a single serialized stdout writer.
pub async fn run_mcp_stdio_server(app: Arc<ArahAgentApp>) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(128);
    let writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(bytes) = out_rx.recv().await {
            if stdout.write_all(&bytes).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let sem = Arc::new(Semaphore::new(16));
    let mut in_flight: JoinSet<()> = JoinSet::new();

    loop {
        // Reap finished request tasks so long-running MCP stdio sessions never leak JoinSet handles!
        while in_flight.try_join_next().is_some() {}
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                let mut bytes = serde_json::to_vec(&err_resp)?;
                bytes.push(b'\n');
                let _ = out_tx.send(bytes).await;
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
            break;
        };
        let app_c = Arc::clone(&app);
        let tx_c = out_tx.clone();
        in_flight.spawn(async move {
            let _p = permit;
            if let Some(resp) = handle_mcp_payload(&app_c, &msg).await
                && let Ok(mut bytes) = serde_json::to_vec(&resp)
            {
                bytes.push(b'\n');
                let _ = tx_c.send(bytes).await;
            }
        });
    }

    while in_flight.join_next().await.is_some() {}
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct McpSetupOutcome {
    pub target: String,
    pub config_path: PathBuf,
    pub skill_path: Option<PathBuf>,
    pub next_step: String,
}

fn atomic_write_file(path: &Path, content: &str, private_0600: bool) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("cannot write file without parent: {}", path.display()))?;
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    let existing_mode = fs::metadata(path).ok().map(|m| {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode()
    });
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config");
    let tmp = parent.join(format!(
        ".{fname}.arah.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let write_res = (|| -> Result<()> {
        let mut f = File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = existing_mode.unwrap_or(if private_0600 { 0o600 } else { 0o644 });
            let _ = f.set_permissions(fs::Permissions::from_mode(mode & 0o777));
        }
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

fn merge_json_mcp_server(
    path: &Path,
    server_key: &str,
    entry: Value,
    private_0600: bool,
) -> Result<()> {
    let mut root: Value = if path.exists() {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw).with_context(|| {
                format!(
                    "refusing to overwrite malformed JSON in {} (fix syntax first)",
                    path.display()
                )
            })?
        }
    } else {
        json!({})
    };
    let Some(obj) = root.as_object_mut() else {
        bail!(
            "refusing to overwrite {}: root JSON value must be an object",
            path.display()
        );
    };
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(servers_map) = servers.as_object_mut() else {
        bail!(
            "refusing to overwrite {}: 'mcpServers' must be a JSON object",
            path.display()
        );
    };
    servers_map.insert(server_key.to_string(), entry);
    let formatted = serde_json::to_string_pretty(&root)? + "\n";
    atomic_write_file(path, &formatted, private_0600)
}

fn resolve_opencode_global_config_dir(
    opencode_config_dir: Option<&Path>,
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = opencode_config_dir.filter(|p| !p.as_os_str().is_empty()) {
        return Some(dir.to_path_buf());
    }
    if let Some(xdg) = xdg_config_home.filter(|p| !p.as_os_str().is_empty()) {
        return Some(xdg.join("opencode"));
    }
    home.filter(|p| !p.as_os_str().is_empty())
        .map(|h| h.join(".config").join("opencode"))
}

fn is_direct_legacy_opencode_mcp_entry(val: &Value) -> bool {
    val.as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| matches!(t, "local" | "remote"))
}

/// Atomically merges an OpenCode v2 local MCP server entry into `opencode.json` under
/// `mcp.servers.<server_key>` (`{ "type": "local", "command": [...] }`), preserving all
/// unrelated keys and `$schema` if already present, and refusing to overwrite malformed JSON.
fn merge_opencode_mcp_server(
    path: &Path,
    server_key: &str,
    command: Vec<String>,
    private_0600: bool,
) -> Result<()> {
    let mut root: Value = if path.exists() {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw).with_context(|| {
                format!(
                    "refusing to overwrite malformed JSON in {} (fix syntax first)",
                    path.display()
                )
            })?
        }
    } else {
        json!({})
    };
    let Some(obj) = root.as_object_mut() else {
        bail!(
            "refusing to overwrite {}: root JSON value must be an object",
            path.display()
        );
    };
    if !obj.contains_key("$schema") {
        obj.insert(
            "$schema".to_string(),
            Value::String(OPENCODE_SCHEMA_URL.to_string()),
        );
    }
    let mcp_val = obj
        .entry("mcp")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(mcp_map) = mcp_val.as_object_mut() else {
        bail!(
            "refusing to overwrite {}: 'mcp' must be a JSON object",
            path.display()
        );
    };
    if mcp_map
        .get(server_key)
        .is_some_and(is_direct_legacy_opencode_mcp_entry)
    {
        mcp_map.remove(server_key);
    }
    let servers_val = mcp_map
        .entry("servers")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(servers_map) = servers_val.as_object_mut() else {
        bail!(
            "refusing to overwrite {}: 'mcp.servers' must be a JSON object",
            path.display()
        );
    };
    servers_map.insert(
        server_key.to_string(),
        json!({
            "type": "local",
            "command": command
        }),
    );
    let formatted = serde_json::to_string_pretty(&root)? + "\n";
    atomic_write_file(path, &formatted, private_0600)
}

fn arah_paradigm_skill_markdown(profile: &str) -> String {
    format!(
        r#"---
name: arah-agent
description: Operate through the connected arah-agent MCP harness ({profile} profile) covering 100% of Arah v1.2.0 (36 MCP tools, zero-SGD solvers, formal kernel verifier, PredictionCache, taped pebbling) and Demotic v0.15.0 (98 tools, 14 SHA-256 oracles, 56 Lean-4 proofs, CellGemma, orthogonal reranker, parity guard, claim auditor).
---

# Arah v1.2.0 & Demotic v0.15.0 Paradigm via `arah-agent` MCP

When working in this workspace, prefer the connected **`arah-agent`** MCP server tools over ad-hoc default workflows:

1. **Arah v1.2.0 discipline:** Consult `arah_director_rank` (24 built-in procedures & guardrails) and `arah_plan_experiment` (`PredictionCache` + VoI pre-registration) before launching correlated compute; use `arah_zero_sgd_solve` instead of ad-hoc SGD on statistical/domain-shift tasks; verify tensor kernels with `arah_kernel_verify`; inspect `arah_taped_pebble_and_circuits` & `arah_eval_audit`; keep Author and Verifier strictly isolated; seal final numbers with `arah_verifier_render_report`.
2. **Demotic v0.15.0 discipline:** Start campaigns with `demotic_openbox_brief`; use the 98-tool toolbox, 14 SHA-256 oracles, and 56 Lean-4 formal proofs; enforce pre-registered condition parity (`demotic_preregistered_eval`), separate PoseBusters chemical validity from `rmsd_le_2A`, check CellGemma vital-organ safety & BSB penetration (`demotic_virtual_cell_codesign`), rerank multi-model candidates (`demotic_rerank_multimodel`), mint figures (`demotic_mint_figure`), and run `demotic_audit_claims` before reporting final numbers.
3. **Never overclaim:** Inspect `tape://list`, `arah://bundles`, `demotic://capabilities`, and `demotic://workspace/ledger` via `vfs_read`, and distinguish `structural` vs offline-verified `arah-pce-v1` `certified` proof bundles honestly.
"#
    )
}

/// Atomically installs `arah-agent mcp` into Antigravity, Claude Code, Codex CLI, Kimi Code,
/// or OpenCode config files (preserving all existing MCP servers and refusing to wipe malformed
/// configs!) plus the Arah paradigm skill file.
pub fn install_mcp_bridge(
    target: &str,
    workspace: &Path,
    profile: &str,
    global: bool,
) -> Result<McpSetupOutcome> {
    let norm = target.trim().to_ascii_lowercase();
    let canon_ws = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| {
            let stem = p.file_stem()?.to_string_lossy().to_ascii_lowercase();
            stem.starts_with("arah-agent").then_some(p)
        })
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "arah-agent".to_string());

    let args = vec![
        "--profile".to_string(),
        profile.to_string(),
        "--workspace".to_string(),
        canon_ws.display().to_string(),
        "mcp".to_string(),
    ];

    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);

    let skill_path = if global {
        let h = home
            .clone()
            .ok_or_else(|| anyhow::anyhow!("HOME not set for --global"))?;
        h.join(".agents")
            .join("skills")
            .join("arah-agent")
            .join("SKILL.md")
    } else {
        canon_ws
            .join(".agents")
            .join("skills")
            .join("arah-agent")
            .join("SKILL.md")
    };

    match norm.as_str() {
        "antigravity" | "agy" => {
            let cfg_path = if global {
                let gem_dir = std::env::var_os("GEMINI_HOME")
                    .map(PathBuf::from)
                    .or_else(|| home.map(|h| h.join(".gemini")))
                    .ok_or_else(|| anyhow::anyhow!("HOME/GEMINI_HOME not set for --global"))?;
                gem_dir.join("config").join("mcp_config.json")
            } else {
                canon_ws.join(".agents").join("mcp_config.json")
            };
            merge_json_mcp_server(
                &cfg_path,
                "arah-agent",
                json!({
                    "command": exe,
                    "args": args,
                    "timeoutSeconds": 300
                }),
                global,
            )?;
            atomic_write_file(&skill_path, &arah_paradigm_skill_markdown(profile), false)?;
            Ok(McpSetupOutcome {
                target: "antigravity".into(),
                config_path: cfg_path,
                skill_path: Some(skill_path),
                next_step: "Open Antigravity CLI (`agy`) or Antigravity App in this workspace: it will use your Antigravity subscription with all arah-agent tools and the Arah paradigm skill.".into(),
            })
        }
        "claude" | "claude-code" => {
            let cfg_path = if global {
                if let Some(cdir) = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from) {
                    cdir.join(".claude.json")
                } else {
                    let h = home.ok_or_else(|| anyhow::anyhow!("HOME not set for --global"))?;
                    h.join(".claude.json")
                }
            } else {
                canon_ws.join(".mcp.json")
            };
            merge_json_mcp_server(
                &cfg_path,
                "arah-agent",
                json!({
                    "command": exe,
                    "args": args
                }),
                global,
            )?;
            atomic_write_file(&skill_path, &arah_paradigm_skill_markdown(profile), false)?;
            Ok(McpSetupOutcome {
                target: "claude".into(),
                config_path: cfg_path,
                skill_path: Some(skill_path),
                next_step: "Run `claude` in this workspace: native Claude Code uses your Claude Pro/Max subscription compliantly while calling all arah-agent MCP tools.".into(),
            })
        }
        "kimi" | "kimi-code" => {
            let cfg_path = if global {
                let kimi_dir = std::env::var_os("KIMI_CODE_HOME")
                    .map(PathBuf::from)
                    .or_else(|| home.map(|h| h.join(".kimi-code")))
                    .ok_or_else(|| anyhow::anyhow!("HOME/KIMI_CODE_HOME not set for --global"))?;
                kimi_dir.join("mcp.json")
            } else {
                canon_ws.join(".kimi").join("mcp.json")
            };
            merge_json_mcp_server(
                &cfg_path,
                "arah-agent",
                json!({
                    "command": exe,
                    "args": args
                }),
                global,
            )?;
            atomic_write_file(&skill_path, &arah_paradigm_skill_markdown(profile), false)?;
            Ok(McpSetupOutcome {
                target: "kimi".into(),
                config_path: cfg_path,
                skill_path: Some(skill_path),
                next_step: "Run `kimi` (or select `Kimi Code` inside `arah-agent /login`) to use your Kimi subscription with all arah-agent tools.".into(),
            })
        }
        "codex" => {
            let cfg_path = if global {
                let codex_dir = std::env::var_os("CODEX_HOME")
                    .map(PathBuf::from)
                    .or_else(|| home.map(|h| h.join(".codex")))
                    .ok_or_else(|| anyhow::anyhow!("HOME/CODEX_HOME not set for --global"))?;
                codex_dir.join("config.toml")
            } else {
                canon_ws.join(".codex").join("config.toml")
            };
            let existing = if cfg_path.exists() {
                fs::read_to_string(&cfg_path)?
            } else {
                String::new()
            };
            let mut doc: toml::Value = if existing.trim().is_empty() {
                toml::Value::Table(toml::map::Map::new())
            } else {
                toml::from_str(&existing).with_context(|| {
                    format!(
                        "refusing to overwrite malformed TOML in {} (fix syntax first)",
                        cfg_path.display()
                    )
                })?
            };
            let root = doc
                .as_table_mut()
                .ok_or_else(|| anyhow::anyhow!("Codex config.toml root must be a table"))?;
            let mcp_tbl = root
                .entry("mcp_servers".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            let Some(mcp_map) = mcp_tbl.as_table_mut() else {
                bail!(
                    "refusing to overwrite {}: 'mcp_servers' must be a TOML table",
                    cfg_path.display()
                );
            };
            let mut srv = toml::map::Map::new();
            srv.insert("command".to_string(), toml::Value::String(exe));
            srv.insert(
                "args".to_string(),
                toml::Value::Array(args.into_iter().map(toml::Value::String).collect()),
            );
            mcp_map.insert("arah_agent".to_string(), toml::Value::Table(srv));
            atomic_write_file(&cfg_path, &toml::to_string_pretty(&doc)?, global)?;
            atomic_write_file(&skill_path, &arah_paradigm_skill_markdown(profile), false)?;
            Ok(McpSetupOutcome {
                target: "codex".into(),
                config_path: cfg_path,
                skill_path: Some(skill_path),
                next_step: "Run `codex` (or select `OpenAI Codex` inside `arah-agent /login`) to use your ChatGPT Plus/Pro subscription with all arah-agent tools.".into(),
            })
        }
        "opencode" | "opencode-cli" => {
            let cfg_path = if global {
                let oc_cfg_dir = std::env::var_os("OPENCODE_CONFIG_DIR").map(PathBuf::from);
                let xdg_cfg_dir = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
                let opencode_dir = resolve_opencode_global_config_dir(
                    oc_cfg_dir.as_deref(),
                    xdg_cfg_dir.as_deref(),
                    home.as_deref(),
                )
                .ok_or_else(|| {
                    anyhow::anyhow!("HOME/XDG_CONFIG_HOME/OPENCODE_CONFIG_DIR not set for --global")
                })?;
                opencode_dir.join("opencode.json")
            } else {
                canon_ws.join("opencode.json")
            };
            let mut command = Vec::with_capacity(1 + args.len());
            command.push(exe);
            command.extend(args);
            merge_opencode_mcp_server(&cfg_path, "arah-agent", command, global)?;
            atomic_write_file(&skill_path, &arah_paradigm_skill_markdown(profile), false)?;
            Ok(McpSetupOutcome {
                target: "opencode".into(),
                config_path: cfg_path,
                skill_path: Some(skill_path),
                next_step: "Run `opencode` (or select `OpenCode` inside `arah-agent /login`) to use your OpenCode login with all arah-agent MCP tools and the Arah paradigm skill.".into(),
            })
        }
        other => bail!(
            "unsupported MCP bridge target '{other}'. Use one of: antigravity, claude, codex, kimi, opencode"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_workspace_setup_creates_valid_v2_schema_and_skill() {
        let ws = tempfile::tempdir().expect("temp workspace");
        let outcome =
            install_mcp_bridge("opencode", ws.path(), "arah", false).expect("setup-mcp opencode");

        let canon_ws = fs::canonicalize(ws.path()).expect("canonical workspace");
        assert_eq!(outcome.target, "opencode");
        assert_eq!(outcome.config_path, canon_ws.join("opencode.json"));
        let skill_path = outcome
            .skill_path
            .as_ref()
            .expect("skill_path must be installed");
        assert_eq!(
            skill_path,
            &canon_ws
                .join(".agents")
                .join("skills")
                .join("arah-agent")
                .join("SKILL.md")
        );
        let skill_text = fs::read_to_string(skill_path).expect("read SKILL.md");
        assert!(skill_text.contains("name: arah-agent"));
        assert!(skill_text.contains("(arah profile)"));
        assert!(!outcome.next_step.contains('\u{2014}'));

        let raw = fs::read_to_string(&outcome.config_path).expect("read opencode.json");
        let parsed: Value = serde_json::from_str(&raw).expect("valid opencode.json");
        assert_eq!(parsed["$schema"], OPENCODE_SCHEMA_URL);
        let entry = &parsed["mcp"]["servers"]["arah-agent"];
        assert_eq!(entry["type"], "local");
        let cmd = entry["command"]
            .as_array()
            .expect("command must be a JSON string array");
        assert_eq!(cmd.len(), 6);
        assert!(!cmd[0].as_str().unwrap_or_default().is_empty());
        assert_eq!(cmd[1], "--profile");
        assert_eq!(cmd[2], "arah");
        assert_eq!(cmd[3], "--workspace");
        assert_eq!(cmd[4], canon_ws.display().to_string());
        assert_eq!(cmd[5], "mcp");

        // Alias `opencode-cli` routes identically to `opencode`
        let alias_outcome = install_mcp_bridge("opencode-cli", ws.path(), "core", false)
            .expect("setup-mcp opencode-cli");
        assert_eq!(alias_outcome.target, "opencode");
        assert_eq!(alias_outcome.config_path, canon_ws.join("opencode.json"));
    }

    #[test]
    fn opencode_setup_merges_existing_keys_without_clobbering() {
        let ws = tempfile::tempdir().expect("temp workspace");
        let cfg_path = ws.path().join("opencode.json");
        let existing = json!({
            "$schema": "https://example.com/custom-opencode-schema.json",
            "model": "anthropic/claude-sonnet-4-5",
            "default_agent": "build",
            "mcp": {
                "timeout": { "startup": 15000 },
                "arah-agent": {
                    "type": "local",
                    "command": ["legacy-arah-agent", "mcp"]
                },
                "legacy-other": {
                    "type": "local",
                    "command": ["npx", "-y", "other-mcp"]
                },
                "servers": {
                    "remote-docs": {
                        "type": "remote",
                        "url": "https://mcp.example.com/sse"
                    }
                }
            }
        });
        fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&existing).expect("serialize existing"),
        )
        .expect("write existing opencode.json");

        let outcome =
            install_mcp_bridge("opencode", ws.path(), "demotic", false).expect("merge opencode");
        let raw = fs::read_to_string(&outcome.config_path).expect("read merged opencode.json");
        let merged: Value = serde_json::from_str(&raw).expect("parse merged opencode.json");

        // Unrelated top-level and nested keys are preserved verbatim
        assert_eq!(
            merged["$schema"],
            "https://example.com/custom-opencode-schema.json"
        );
        assert_eq!(merged["model"], "anthropic/claude-sonnet-4-5");
        assert_eq!(merged["default_agent"], "build");
        assert_eq!(merged["mcp"]["timeout"]["startup"], 15000);
        assert_eq!(merged["mcp"]["legacy-other"]["type"], "local");
        assert_eq!(
            merged["mcp"]["servers"]["remote-docs"]["url"],
            "https://mcp.example.com/sse"
        );
        // Stale legacy direct `mcp.arah-agent` entry is cleared so V2 does not warn on conflict
        assert!(merged["mcp"].get("arah-agent").is_none());
        // Native V2 `mcp.servers.arah-agent` is installed cleanly
        assert_eq!(merged["mcp"]["servers"]["arah-agent"]["type"], "local");
        assert_eq!(
            merged["mcp"]["servers"]["arah-agent"]["command"][2],
            "demotic"
        );
        assert_eq!(merged["mcp"]["servers"]["arah-agent"]["command"][5], "mcp");
    }

    #[test]
    fn opencode_setup_rejects_malformed_json_and_invalid_mcp_shapes() {
        let ws = tempfile::tempdir().expect("temp workspace");
        let cfg_path = ws.path().join("opencode.json");

        fs::write(&cfg_path, "{ not valid json").expect("write malformed");
        let err = install_mcp_bridge("opencode", ws.path(), "core", false)
            .expect_err("must reject malformed opencode.json");
        assert!(err.to_string().contains("malformed JSON"));
        assert_eq!(
            fs::read_to_string(&cfg_path).expect("read preserved"),
            "{ not valid json"
        );

        fs::write(&cfg_path, r#"{"mcp": []}"#).expect("write non-object mcp");
        let err = install_mcp_bridge("opencode", ws.path(), "core", false)
            .expect_err("must reject non-object mcp");
        assert!(err.to_string().contains("'mcp' must be a JSON object"));

        fs::write(&cfg_path, r#"{"mcp": {"servers": "bad"}}"#)
            .expect("write non-object mcp.servers");
        let err = install_mcp_bridge("opencode", ws.path(), "core", false)
            .expect_err("must reject non-object mcp.servers");
        assert!(
            err.to_string()
                .contains("'mcp.servers' must be a JSON object")
        );
    }

    #[test]
    fn opencode_global_config_dir_resolution_and_unsupported_target_msg() {
        let oc = Path::new("/custom/opencode");
        let xdg = Path::new("/custom/xdg");
        let home = Path::new("/home/alice");

        assert_eq!(
            resolve_opencode_global_config_dir(Some(oc), Some(xdg), Some(home)),
            Some(PathBuf::from("/custom/opencode"))
        );
        assert_eq!(
            resolve_opencode_global_config_dir(Some(Path::new("")), Some(xdg), Some(home)),
            Some(PathBuf::from("/custom/xdg/opencode"))
        );
        assert_eq!(
            resolve_opencode_global_config_dir(None, None, Some(home)),
            Some(PathBuf::from("/home/alice/.config/opencode"))
        );
        assert_eq!(resolve_opencode_global_config_dir(None, None, None), None);

        let ws = tempfile::tempdir().expect("temp workspace");
        let err = install_mcp_bridge("unknown-harness", ws.path(), "core", false)
            .expect_err("must reject unknown target");
        assert!(err.to_string().contains("opencode"));
        assert!(SUPPORTED_MCP_TARGETS.contains(&"opencode"));
    }
}
