//! Official MCP 2025-03-26 JSON-RPC 2.0 `stdio` Server (`arah-agent mcp`) and
//! one-command subscription bridge installer (`arah-agent setup-mcp <antigravity|claude|codex|kimi>`).
//!
//! Lets Google Antigravity (`agy` / Antigravity App / IDE), Claude Code, Codex CLI, and Kimi Code
//! run on YOUR existing subscription while executing all Arah + Demotic tools, monotonic guards,
//! VFS, SQLite WAL Decision Gates, and Proof-Carrying Tape verification through `arah-agent`.
//! Also exposes an official Antigravity MCP App (`ui://arah-agent/console.html`,
//! `io.modelcontextprotocol/ui` + `com.google.antigravity/ui` `aux_pane` & `global` entrypoints).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use arah_remote::MCP_APP_HTML;

use crate::app::ArahAgentApp;

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
pub const MCP_APP_RESOURCE_URI: &str = "ui://arah-agent/console.html";
pub const MCP_APP_MIME_TYPE: &str = "text/html;profile=mcp-app";

/// Handles a single MCP JSON-RPC 2.0 request against `app`.
/// Returns `Ok(None)` for notifications (requests without `id`).
pub async fn handle_mcp_request(app: &ArahAgentApp, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    // JSON-RPC 2.0 notifications have no `id` and MUST NOT receive a response.
    let req_id = id?;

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
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if name.is_empty() {
                Err((-32602, "tools/call requires non-empty 'name'".into()))
            } else if name == "arah_console" {
                let doc = app.doctor_report().await;
                let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
                Ok(json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": doc,
                    "isError": false
                }))
            } else {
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
        "resources/list" => Ok(json!({
            "resources": [
                {
                    "uri": MCP_APP_RESOURCE_URI,
                    "name": "arah-agent Interactive Console",
                    "description": "MCP App HTML surface for Antigravity App side-panel & full-page verification console",
                    "mimeType": MCP_APP_MIME_TYPE
                },
                {
                    "uri": "tape://list",
                    "name": "Live TapeStore Drops",
                    "description": "All verified structural Tape drops in the current workspace",
                    "mimeType": "application/json"
                },
                {
                    "uri": "arah://bundles",
                    "name": "Sealed arah-pce-v1 Proof Bundles",
                    "description": "Offline-auditable Proof-Carrying Execution bundles",
                    "mimeType": "application/json"
                }
            ]
        })),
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
                    Ok(content) => Ok(json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "text/plain",
                            "text": content
                        }]
                    })),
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
                    "description": "Arah verification-first paradigm prompt",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": "Operate strictly under the Arah paradigm via the connected arah-agent MCP server: never fall back to conventional fine-tuning or donor vendoring; rank candidates through the Arah Director; preserve Author vs Verifier isolation; verify every structural claim against TapeStore and sealed arah-pce-v1 receipts before reporting success."
                        }
                    }]
                })),
                "demotic-paradigm" => Ok(json!({
                    "description": "Demotic scientific verification prompt",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": "Operate strictly under Demotic verification discipline via arah-agent MCP: pass demotic preflight gates, verify unit discipline and multi-draw stability, and audit claims against SHA-256 oracle receipts."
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

/// Runs the official MCP 2025-03-26 NDJSON JSON-RPC 2.0 server over `stdin`/`stdout`.
pub async fn run_mcp_stdio_server(app: Arc<ArahAgentApp>) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    loop {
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
                stdout.write_all(&bytes).await?;
                stdout.flush().await?;
                continue;
            }
        };
        if let Some(resp) = handle_mcp_request(&app, &msg).await {
            let mut bytes = serde_json::to_vec(&resp)?;
            bytes.push(b'\n');
            stdout.write_all(&bytes).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct McpSetupOutcome {
    pub target: String,
    pub config_path: PathBuf,
    pub skill_path: Option<PathBuf>,
    pub next_step: String,
}

fn atomic_write_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp.arah");
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn merge_json_mcp_server(path: &Path, server_key: &str, entry: Value) -> Result<()> {
    let mut root: Value = if path.exists() {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        serde_json::from_str(&raw).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !root.is_object() {
        root = json!({});
    }
    let obj = root.as_object_mut().expect("object");
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()));
    if !servers.is_object() {
        *servers = Value::Object(Map::new());
    }
    servers
        .as_object_mut()
        .expect("mcpServers map")
        .insert(server_key.to_string(), entry);
    let formatted = serde_json::to_string_pretty(&root)? + "\n";
    atomic_write_file(path, &formatted)
}

fn arah_paradigm_skill_markdown(profile: &str) -> String {
    format!(
        r#"---
name: arah-agent
description: Operate through the connected arah-agent MCP harness ({profile} profile) so Arah & Demotic monotonic guards, Director ranking, VFS, and Proof-Carrying Execution bundles are enforced natively.
---

# Arah & Demotic Paradigm via `arah-agent` MCP

When working in this workspace, prefer the connected **`arah-agent`** MCP server tools over ad-hoc default workflows:

1. **Stay in paradigm:** Never fall back to conventional fine-tuning or donor vendoring when Arah's training-free Director & OS-isolated Author/Verifier workflow applies.
2. **Use verified surfaces:** Inspect `tape://list` and `arah://bundles` via `vfs_read`, verify structural graphs via `tape_verify_graph`, check GPU/RAM health via `watchdog_status`, and run Demotic preflight audits before declaring results.
3. **Never overclaim:** Distinguish `structural` vs offline-verified `arah-pce-v1` `certified` proof bundles honestly.
"#
    )
}

/// Atomically installs `arah-agent mcp` into Antigravity, Claude Code, Codex CLI, or Kimi Code
/// config files (preserving all existing MCP servers!) plus the Arah paradigm skill file.
pub fn install_mcp_bridge(
    target: &str,
    workspace: &Path,
    profile: &str,
    global: bool,
) -> Result<McpSetupOutcome> {
    let norm = target.trim().to_ascii_lowercase();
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
        workspace.display().to_string(),
        "mcp".to_string(),
    ];

    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);

    let skill_path = workspace
        .join(".agents")
        .join("skills")
        .join("arah-agent")
        .join("SKILL.md");

    match norm.as_str() {
        "antigravity" | "agy" => {
            let cfg_path = if global {
                let h = home.ok_or_else(|| anyhow::anyhow!("HOME not set for --global"))?;
                h.join(".gemini").join("config").join("mcp_config.json")
            } else {
                workspace.join(".agents").join("mcp_config.json")
            };
            merge_json_mcp_server(
                &cfg_path,
                "arah-agent",
                json!({
                    "command": exe,
                    "args": args,
                    "timeoutSeconds": 300
                }),
            )?;
            atomic_write_file(&skill_path, &arah_paradigm_skill_markdown(profile))?;
            Ok(McpSetupOutcome {
                target: "antigravity".into(),
                config_path: cfg_path,
                skill_path: Some(skill_path),
                next_step: "Open Antigravity CLI (`agy`) or Antigravity App in this workspace — it will use your Antigravity subscription with all arah-agent tools & the Arah paradigm skill!".into(),
            })
        }
        "claude" | "claude-code" => {
            let cfg_path = workspace.join(".mcp.json");
            merge_json_mcp_server(
                &cfg_path,
                "arah-agent",
                json!({
                    "command": exe,
                    "args": args
                }),
            )?;
            atomic_write_file(&skill_path, &arah_paradigm_skill_markdown(profile))?;
            Ok(McpSetupOutcome {
                target: "claude".into(),
                config_path: cfg_path,
                skill_path: Some(skill_path),
                next_step: "Run `claude` in this workspace — native Claude Code uses your Claude Pro/Max subscription compliantly while calling all arah-agent MCP tools!".into(),
            })
        }
        "kimi" | "kimi-code" => {
            let cfg_path = if global {
                let h = home.ok_or_else(|| anyhow::anyhow!("HOME not set for --global"))?;
                h.join(".kimi-code").join("mcp.json")
            } else {
                workspace.join(".kimi").join("mcp.json")
            };
            merge_json_mcp_server(
                &cfg_path,
                "arah-agent",
                json!({
                    "command": exe,
                    "args": args
                }),
            )?;
            atomic_write_file(&skill_path, &arah_paradigm_skill_markdown(profile))?;
            Ok(McpSetupOutcome {
                target: "kimi".into(),
                config_path: cfg_path,
                skill_path: Some(skill_path),
                next_step: "Run `kimi` (or select `Kimi Code` inside `arah-agent /login`) to use your Kimi subscription with all arah-agent tools!".into(),
            })
        }
        "codex" => {
            let cfg_path = if global {
                let h = home.ok_or_else(|| anyhow::anyhow!("HOME not set for --global"))?;
                h.join(".codex").join("config.toml")
            } else {
                workspace.join(".codex").join("config.toml")
            };
            let existing = if cfg_path.exists() {
                fs::read_to_string(&cfg_path)?
            } else {
                String::new()
            };
            let mut doc: toml::Value = if existing.trim().is_empty() {
                toml::Value::Table(toml::map::Map::new())
            } else {
                toml::from_str(&existing)
                    .unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new()))
            };
            let root = doc
                .as_table_mut()
                .ok_or_else(|| anyhow::anyhow!("Codex config.toml root must be a table"))?;
            let mcp_tbl = root
                .entry("mcp_servers".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            if !mcp_tbl.is_table() {
                *mcp_tbl = toml::Value::Table(toml::map::Map::new());
            }
            let mut srv = toml::map::Map::new();
            srv.insert("command".to_string(), toml::Value::String(exe));
            srv.insert(
                "args".to_string(),
                toml::Value::Array(args.into_iter().map(toml::Value::String).collect()),
            );
            mcp_tbl
                .as_table_mut()
                .expect("table")
                .insert("arah_agent".to_string(), toml::Value::Table(srv));
            atomic_write_file(&cfg_path, &toml::to_string_pretty(&doc)?)?;
            atomic_write_file(&skill_path, &arah_paradigm_skill_markdown(profile))?;
            Ok(McpSetupOutcome {
                target: "codex".into(),
                config_path: cfg_path,
                skill_path: Some(skill_path),
                next_step: "Run `codex` (or select `OpenAI Codex` inside `arah-agent /login`) to use your ChatGPT Plus/Pro subscription with all arah-agent tools!".into(),
            })
        }
        other => bail!(
            "unsupported MCP bridge target '{other}'. Use one of: antigravity, claude, codex, kimi"
        ),
    }
}
