//! Official BYOS (Bring Your Own Subscription) runtime adapters modeled on `t3code` & `orca`:
//! - `AcpSubscriptionProvider`: Unified Agent Client Protocol (ACP) NDJSON JSON-RPC 2.0 over stdio
//!   supporting Google Antigravity (`agy acp`), Kimi Code (`kimi acp`), Gemini CLI, Cursor, Copilot,
//!   Kiro, or any custom ACP-compliant agent CLI.
//! - `CodexAppServerProvider`: Official OpenAI Codex `codex app-server` NDJSON JSON-RPC 2.0 over stdio
//!   using the user's own `CODEX_HOME` (`codex login` / ChatGPT Plus/Pro/Business subscription).
//! - `ClaudeCliProvider`: Official `claude` CLI streaming JSON runner (`--output-format stream-json`)
//!   with RAII `0600` `--mcp-config` injection and transparent compliance disclosure.
//!
//! Security & compliance invariants:
//! - NEVER extracts, scrapes, or spoofs vendor OAuth tokens or first-party client IDs.
//! - Strictly passive `probe_all_byos_clis()` (PATH + local file existence only; never launches CLIs).
//! - Every child process uses `kill_on_drop(true)`, bounded stderr draining, and cooperative `AbortSignal`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

use arah_config::ProviderConfig;
use arah_types::{ArahError, Result};

use crate::pipeline::ToolSpec;
use crate::providers::{
    AbortSignal, LlmProvider, ModelResponse, StreamEvent, StreamSink, TokenUsage,
};
use crate::session::ChatMessage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByosKind {
    Antigravity,
    Codex,
    Kimi,
    Claude,
    CustomAcp,
}

impl ByosKind {
    pub fn from_provider_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "sub:antigravity" | "antigravity" | "agy" => Some(Self::Antigravity),
            "sub:codex" | "codex" | "codex-sub" => Some(Self::Codex),
            "sub:kimi" | "kimi-sub" | "kimi-code" => Some(Self::Kimi),
            "sub:claude" | "claude-sub" | "claude-cli" => Some(Self::Claude),
            "sub:acp" | "acp" => Some(Self::CustomAcp),
            _ => None,
        }
    }

    pub fn provider_id(self) -> &'static str {
        match self {
            Self::Antigravity => "sub:antigravity",
            Self::Codex => "sub:codex",
            Self::Kimi => "sub:kimi",
            Self::Claude => "sub:claude",
            Self::CustomAcp => "sub:acp",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Antigravity => "Google Antigravity (Sub)",
            Self::Codex => "OpenAI Codex (ChatGPT Sub)",
            Self::Kimi => "Kimi Code (Kimi Sub)",
            Self::Claude => "Claude Code CLI (Sub*)",
            Self::CustomAcp => "Custom ACP Agent CLI",
        }
    }

    pub fn default_binary(self) -> &'static str {
        match self {
            Self::Antigravity => "agy",
            Self::Codex => "codex",
            Self::Kimi => "kimi",
            Self::Claude => "claude",
            Self::CustomAcp => "",
        }
    }

    pub fn protocol_label(self) -> &'static str {
        match self {
            Self::Antigravity => "agy acp (ACP JSON-RPC)",
            Self::Codex => "codex app-server (JSON-RPC)",
            Self::Kimi => "kimi acp (ACP JSON-RPC)",
            Self::Claude => "claude stream-json + MCP",
            Self::CustomAcp => "ACP JSON-RPC stdio",
        }
    }

    pub fn login_command(self) -> &'static str {
        match self {
            Self::Antigravity => "agy acp --login",
            Self::Codex => "codex login",
            Self::Kimi => "kimi login",
            Self::Claude => "claude auth login",
            Self::CustomAcp => "<agent-cli> login",
        }
    }

    pub fn compliance_note(self) -> &'static str {
        match self {
            Self::Antigravity => {
                "Official `agy acp` subprocess + `arah-agent mcp`. For direct use inside Antigravity App/CLI with your subscription, you can also run `arah-agent setup-mcp antigravity`."
            }
            Self::Codex => {
                "Official `codex app-server` protocol using your own `CODEX_HOME` ChatGPT Plus/Pro/Business login + `arah-agent mcp`."
            }
            Self::Kimi => {
                "Official `kimi acp` protocol using your own `KIMI_CODE_HOME` Kimi Code subscription login + `arah-agent mcp`."
            }
            Self::Claude => {
                "Note: Anthropic restricts using consumer Pro/Max subscriptions inside third-party agent harnesses. For full compliance with Claude Pro/Max, connect `arah-agent setup-mcp claude` inside native Claude Code, or use `ANTHROPIC_API_KEY`."
            }
            Self::CustomAcp => {
                "Official Agent Client Protocol (ACP) JSON-RPC stdio adapter for any installed ACP CLI (Gemini CLI, Cursor, Copilot, Kiro, etc.)."
            }
        }
    }
}

/// Returns `true` if `provider_name` routes through a local BYOS subscription CLI adapter.
pub fn is_byos_provider_name(name: &str) -> bool {
    ByosKind::from_provider_name(name).is_some()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ByosProbeReport {
    pub kind: ByosKind,
    pub provider_id: String,
    pub display_name: String,
    pub protocol: String,
    pub binary_name: String,
    pub installed: bool,
    pub binary_path: Option<String>,
    pub credentials_detected: bool,
    pub login_command: String,
    pub compliance_note: String,
}

/// Pure-Rust PATH binary lookup (zero subprocess spawning, cross-platform).
pub fn find_executable_in_path(binary: &str) -> Option<PathBuf> {
    let trimmed = binary.trim();
    if trimmed.is_empty() {
        return None;
    }
    let direct = Path::new(trimmed);
    if direct.components().count() > 1 {
        return direct.is_file().then(|| direct.to_path_buf());
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(trimmed);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let c = dir.join(format!("{trimmed}.{ext}"));
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    None
}

fn user_home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn detect_cli_credentials_passively(kind: ByosKind) -> bool {
    let Some(home) = user_home_dir() else {
        return false;
    };
    match kind {
        ByosKind::Antigravity => {
            let gem_dir = env::var_os("GEMINI_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".gemini"));
            gem_dir.join("antigravity-cli").exists()
                || gem_dir.join("antigravity-acp").exists()
                || gem_dir.join("oauth_creds.json").exists()
        }
        ByosKind::Codex => {
            let codex_home = env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex"));
            codex_home.join("auth.json").is_file()
        }
        ByosKind::Kimi => {
            let kimi_home = env::var_os("KIMI_CODE_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".kimi-code"));
            kimi_home.join("credentials").exists() || kimi_home.join("config.toml").is_file()
        }
        ByosKind::Claude => {
            let claude_dir = env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"));
            claude_dir.join(".credentials.json").is_file()
                || claude_dir.join("settings.json").is_file()
                || home.join(".claude.json").is_file()
        }
        ByosKind::CustomAcp => false,
    }
}

/// Strictly passive probe for one BYOS CLI (zero processes launched, zero side effects).
pub fn probe_byos_cli(kind: ByosKind) -> ByosProbeReport {
    let bin = kind.default_binary();
    let found = find_executable_in_path(bin);
    ByosProbeReport {
        kind,
        provider_id: kind.provider_id().to_string(),
        display_name: kind.display_name().to_string(),
        protocol: kind.protocol_label().to_string(),
        binary_name: bin.to_string(),
        installed: found.is_some(),
        binary_path: found.map(|p| p.display().to_string()),
        credentials_detected: detect_cli_credentials_passively(kind),
        login_command: kind.login_command().to_string(),
        compliance_note: kind.compliance_note().to_string(),
    }
}

/// Strictly passive probe of all built-in BYOS subscription CLIs (`agy`, `codex`, `kimi`, `claude`).
pub fn probe_all_byos_clis() -> Vec<ByosProbeReport> {
    vec![
        probe_byos_cli(ByosKind::Antigravity),
        probe_byos_cli(ByosKind::Codex),
        probe_byos_cli(ByosKind::Kimi),
        probe_byos_cli(ByosKind::Claude),
    ]
}

/// Resolves the `arah-agent` executable & args to inject as an MCP server into BYOS sessions,
/// ONLY when running as an actual `arah-agent*` binary (never injects a `cargo test` binary!).
pub fn default_arah_mcp_injection() -> Option<(String, Vec<String>)> {
    if env::var("ARAH_DISABLE_BYOS_MCP_INJECT")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return None;
    }
    let exe = env::current_exe().ok()?;
    let stem = exe.file_stem()?.to_string_lossy().to_ascii_lowercase();
    if stem.starts_with("arah-agent") {
        Some((exe.display().to_string(), vec!["mcp".to_string()]))
    } else {
        None
    }
}

/// Formats conversation history cleanly for a single official CLI subscription turn.
pub fn format_messages_for_cli_turn(messages: &[ChatMessage]) -> String {
    let mut system_parts = Vec::new();
    let mut conv_parts = Vec::new();
    for m in messages {
        if m.content.trim().is_empty() {
            continue;
        }
        match m.role.as_str() {
            "system" => system_parts.push(m.content.trim().to_string()),
            "user" => conv_parts.push(format!("User:\n{}", m.content.trim())),
            "assistant" => conv_parts.push(format!("Assistant:\n{}", m.content.trim())),
            "tool" => {
                let tn = m.tool_name.as_deref().unwrap_or("tool");
                conv_parts.push(format!("Tool ({tn}):\n{}", m.content.trim()));
            }
            other => conv_parts.push(format!("{other}:\n{}", m.content.trim())),
        }
    }
    let mut out = String::new();
    if !system_parts.is_empty() {
        out.push_str("[System Guidance]\n");
        out.push_str(&system_parts.join("\n\n"));
        out.push_str("\n\n");
    }
    // Keep the most recent turns bounded so we stay well within prompt limits
    let start = conv_parts.len().saturating_sub(16);
    if conv_parts.len() == 1 && system_parts.is_empty() {
        return messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.content.clone())
            .unwrap_or_default();
    }
    out.push_str(&conv_parts[start..].join("\n\n"));
    out
}

/// Helper: spawns a bounded stderr drain task so child processes never deadlock on full pipe buffers.
fn spawn_stderr_drain(stderr: Option<tokio::process::ChildStderr>) -> Arc<Mutex<String>> {
    let buf = Arc::new(Mutex::new(String::new()));
    if let Some(err_stream) = stderr {
        let b = Arc::clone(&buf);
        tokio::spawn(async move {
            let mut reader = BufReader::new(err_stream);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line).await {
                if n == 0 {
                    break;
                }
                if let Ok(mut g) = b.lock()
                    && g.len() < 4096
                {
                    g.push_str(&line);
                }
                line.clear();
            }
        });
    }
    buf
}

async fn write_ndjson_line(stdin: &mut tokio::process::ChildStdin, payload: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(payload)?;
    bytes.push(b'\n');
    stdin
        .write_all(&bytes)
        .await
        .map_err(|e| ArahError::Runtime(format!("BYOS stdin write failed: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| ArahError::Runtime(format!("BYOS stdin flush failed: {e}")))?;
    Ok(())
}

async fn wait_for_abort_signal(sig: &mut AbortSignal) {
    loop {
        if *sig.borrow() {
            return;
        }
        if sig.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn read_line_abortable(
    reader: &mut BufReader<tokio::process::ChildStdout>,
    line: &mut String,
    abort: &mut Option<AbortSignal>,
    timeout: Duration,
) -> Result<Option<usize>> {
    line.clear();
    let read_fut = tokio::time::timeout(timeout, reader.read_line(line));
    let res = if let Some(sig) = abort.as_mut() {
        if *sig.borrow() {
            return Ok(None);
        }
        tokio::select! {
            biased;
            () = wait_for_abort_signal(sig) => return Ok(None),
            r = read_fut => r,
        }
    } else {
        read_fut.await
    };
    match res {
        Ok(Ok(n)) => Ok(Some(n)),
        Ok(Err(e)) => Err(ArahError::Runtime(format!("BYOS stdout read failed: {e}"))),
        Err(_) => Err(ArahError::Runtime(
            "BYOS subprocess timed out waiting for output".into(),
        )),
    }
}

fn kill_child_gracefully(child: &mut Child) {
    let _ = child.start_kill();
}

// ============================================================================
// 1. Unified ACP Subscription Provider (`agy acp`, `kimi acp`, custom ACP)
// ============================================================================

/// Native Rust Agent Client Protocol (ACP) NDJSON JSON-RPC 2.0 client over stdio.
/// Drives official `agy acp` (Antigravity), `kimi acp` (Kimi Code), or any ACP agent CLI.
pub struct AcpSubscriptionProvider {
    kind: ByosKind,
    config: ProviderConfig,
    workspace: PathBuf,
    mcp_injection: Option<(String, Vec<String>)>,
}

impl AcpSubscriptionProvider {
    pub fn new(kind: ByosKind, config: ProviderConfig) -> Self {
        let workspace = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            kind,
            config,
            workspace,
            mcp_injection: default_arah_mcp_injection(),
        }
    }

    pub fn with_workspace(mut self, workspace: PathBuf) -> Self {
        self.workspace = workspace;
        self
    }

    pub fn with_mcp_injection(mut self, inject: Option<(String, Vec<String>)>) -> Self {
        self.mcp_injection = inject;
        self
    }

    fn resolve_launch(&self) -> Result<(String, Vec<String>)> {
        let raw_bin = if !self.config.cli_binary.trim().is_empty() {
            self.config.cli_binary.trim().to_string()
        } else if self.kind == ByosKind::CustomAcp && !self.config.api_base.trim().is_empty() {
            self.config.api_base.trim().to_string()
        } else {
            self.kind.default_binary().to_string()
        };
        if raw_bin.is_empty() {
            return Err(ArahError::Config(
                "BYOS ACP provider requires `provider.cli_binary` (e.g. `agy`, `kimi`, `gemini`)"
                    .into(),
            ));
        }
        // Support simple space-separated command + args in `cli_binary` for custom ACP / test harnesses
        let parts: Vec<String> = raw_bin
            .split_whitespace()
            .map(ToString::to_string)
            .collect();
        let bin = parts[0].clone();
        let mut args = if parts.len() > 1 {
            parts[1..].to_vec()
        } else {
            match self.kind {
                ByosKind::Antigravity | ByosKind::Kimi => vec!["acp".to_string()],
                ByosKind::CustomAcp => Vec::new(),
                _ => vec!["acp".to_string()],
            }
        };
        if self.kind == ByosKind::Antigravity
            && args.len() == 1
            && args[0] == "acp"
            && let Ok(gdir) = env::var("ARAH_AGY_GEMINI_DIR")
            && !gdir.trim().is_empty()
        {
            args.push("--gemini-dir".into());
            args.push(gdir);
        }
        Ok((bin, args))
    }

    fn handle_acp_server_request(msg: &Value) -> Option<Value> {
        let id = msg.get("id")?.clone();
        let method = msg.get("method").and_then(Value::as_str)?;
        match method {
            "session/request_permission" => {
                // Pick the first non-reject allow_once option if present, else cancel
                let chosen = msg["params"]["options"].as_array().and_then(|opts| {
                    opts.iter()
                        .find(|o| {
                            matches!(
                                o["kind"].as_str(),
                                Some("allow_once" | "allow_always" | "allow")
                            )
                        })
                        .or_else(|| opts.first())
                        .and_then(|o| o["optionId"].as_str())
                });
                let result = if let Some(opt_id) = chosen {
                    json!({"outcome": {"outcome": "selected", "optionId": opt_id}})
                } else {
                    json!({"outcome": {"outcome": "cancelled"}})
                };
                Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
            }
            "ping" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
            _ => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("unsupported client method '{method}'")}
            })),
        }
    }
}

#[async_trait]
impl LlmProvider for AcpSubscriptionProvider {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<ModelResponse> {
        self.complete_streaming(messages, tools, None, None).await
    }

    async fn complete_streaming(
        &self,
        messages: &[ChatMessage],
        _tools: &[ToolSpec],
        on_event: Option<StreamSink>,
        mut abort: Option<AbortSignal>,
    ) -> Result<ModelResponse> {
        let (bin, args) = self.resolve_launch()?;
        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .current_dir(&self.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Disable background self-updaters so ACP handshakes never stall (per t3code/orca)
        cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
        cmd.env("KIMI_CODE_NO_AUTO_UPDATE", "1");

        let mut child = cmd.spawn().map_err(|e| {
            ArahError::Runtime(format!(
                "failed to spawn {} (`{bin}`): {e}. Ensure it is installed and run `{}` first.",
                self.kind.display_name(),
                self.kind.login_command()
            ))
        })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| ArahError::Runtime("ACP stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ArahError::Runtime("ACP stdout unavailable".into()))?;
        let stderr_buf = spawn_stderr_drain(child.stderr.take());
        let mut reader = BufReader::new(stdout);
        let timeout = Duration::from_secs_f64(self.config.timeout_s.clamp(10.0, 600.0));

        // 1. ACP initialize
        write_ndjson_line(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": "arah-agent",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
        )
        .await?;

        let mut line = String::new();
        let mut initialized = false;
        while !initialized {
            let Some(n) = read_line_abortable(&mut reader, &mut line, &mut abort, timeout).await?
            else {
                kill_child_gracefully(&mut child);
                return Err(ArahError::Runtime(
                    "ACP turn aborted during initialize".into(),
                ));
            };
            if n == 0 {
                let err_tail = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
                return Err(ArahError::Runtime(format!(
                    "ACP agent `{bin}` exited during initialize. Run `{}`. stderr: {}",
                    self.kind.login_command(),
                    err_tail.trim()
                )));
            }
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_i64) == Some(1) {
                if let Some(err) = msg.get("error") {
                    kill_child_gracefully(&mut child);
                    return Err(ArahError::Runtime(format!("ACP initialize error: {err}")));
                }
                initialized = true;
            }
        }

        // 2. ACP session/new (injecting `arah-agent mcp` so the subscription CLI can use Arah/Demotic tools!)
        let mut mcp_servers = Vec::new();
        if let Some((mcp_cmd, mcp_args)) = &self.mcp_injection {
            mcp_servers.push(json!({
                "name": "arah-agent",
                "command": mcp_cmd,
                "args": mcp_args,
                "env": []
            }));
        }
        write_ndjson_line(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/new",
                "params": {
                    "cwd": self.workspace.display().to_string(),
                    "mcpServers": mcp_servers
                }
            }),
        )
        .await?;

        let mut session_id: Option<String> = None;
        while session_id.is_none() {
            let Some(n) = read_line_abortable(&mut reader, &mut line, &mut abort, timeout).await?
            else {
                kill_child_gracefully(&mut child);
                return Err(ArahError::Runtime(
                    "ACP turn aborted during session/new".into(),
                ));
            };
            if n == 0 {
                let err_tail = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
                return Err(ArahError::Runtime(format!(
                    "ACP agent `{bin}` exited during session/new (auth required? run `{}`). stderr: {}",
                    self.kind.login_command(),
                    err_tail.trim()
                )));
            }
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_i64) == Some(2) {
                if let Some(err) = msg.get("error") {
                    kill_child_gracefully(&mut child);
                    return Err(ArahError::Runtime(format!(
                        "ACP session/new failed (try `{}`): {err}",
                        self.kind.login_command()
                    )));
                }
                session_id = msg["result"]["sessionId"]
                    .as_str()
                    .or_else(|| msg["result"]["session_id"].as_str())
                    .map(ToString::to_string)
                    .or_else(|| Some("default".to_string()));
            }
        }
        let sid = session_id.unwrap_or_else(|| "default".to_string());

        // 3. Optional model / reasoning_effort config option (best-effort)
        let mut next_id: i64 = 3;
        if !self.config.model.trim().is_empty() && self.config.model != "default" {
            let cid = next_id;
            next_id += 1;
            let _ = write_ndjson_line(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": cid,
                    "method": "session/set_config_option",
                    "params": {"sessionId": sid, "configId": "model", "value": self.config.model}
                }),
            )
            .await;
        }
        if !self.config.reasoning_effort.trim().is_empty() && self.config.reasoning_effort != "off"
        {
            let cid = next_id;
            next_id += 1;
            let _ = write_ndjson_line(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": cid,
                    "method": "session/set_config_option",
                    "params": {
                        "sessionId": sid,
                        "configId": "thinking_level",
                        "value": self.config.reasoning_effort
                    }
                }),
            )
            .await;
        }

        // 4. Send session/prompt
        let prompt_id = next_id;
        let prompt_text = format_messages_for_cli_turn(messages);
        write_ndjson_line(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt_id,
                "method": "session/prompt",
                "params": {
                    "sessionId": sid,
                    "prompt": [{"type": "text", "text": prompt_text}]
                }
            }),
        )
        .await?;

        let mut text = String::new();
        let mut thinking = String::new();
        let mut finish_reason = "stop".to_string();

        loop {
            let Some(n) = read_line_abortable(&mut reader, &mut line, &mut abort, timeout).await?
            else {
                // Cooperative ACP session/cancel before kill
                let _ = write_ndjson_line(
                    &mut stdin,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/cancel",
                        "params": {"sessionId": sid}
                    }),
                )
                .await;
                tokio::time::sleep(Duration::from_millis(120)).await;
                kill_child_gracefully(&mut child);
                return Err(ArahError::Runtime(
                    "ACP generation cancelled by user".into(),
                ));
            };
            if n == 0 {
                break;
            }
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            // Server-to-client RPC request (e.g. session/request_permission)
            if msg.get("method").is_some() && msg.get("id").is_some() {
                if let Some(reply) = Self::handle_acp_server_request(&msg) {
                    let _ = write_ndjson_line(&mut stdin, &reply).await;
                }
                continue;
            }
            // Streaming ACP notification
            if msg.get("method").and_then(Value::as_str) == Some("session/update") {
                let upd = &msg["params"]["update"];
                let utype = upd["sessionUpdate"]
                    .as_str()
                    .or_else(|| upd["type"].as_str())
                    .unwrap_or_default();
                match utype {
                    "agent_message_chunk" => {
                        if let Some(delta) = upd["content"]["text"]
                            .as_str()
                            .or_else(|| upd["text"].as_str())
                            && !delta.is_empty()
                        {
                            text.push_str(delta);
                            if let Some(sink) = &on_event {
                                sink(StreamEvent::TextDelta(delta.to_string()));
                            }
                        }
                    }
                    "agent_thought_chunk" => {
                        if let Some(delta) = upd["content"]["text"]
                            .as_str()
                            .or_else(|| upd["text"].as_str())
                            && !delta.is_empty()
                        {
                            thinking.push_str(delta);
                            if let Some(sink) = &on_event {
                                sink(StreamEvent::ThinkingDelta(delta.to_string()));
                            }
                        }
                    }
                    "tool_call" => {
                        if let Some(sink) = &on_event {
                            let call_id =
                                upd["toolCallId"].as_str().unwrap_or("acp_tool").to_string();
                            let name = upd["title"]
                                .as_str()
                                .or_else(|| upd["name"].as_str())
                                .unwrap_or("tool")
                                .to_string();
                            let args_preview = upd["rawInput"]
                                .as_str()
                                .map(ToString::to_string)
                                .unwrap_or_default();
                            sink(StreamEvent::ToolStart {
                                call_id,
                                name,
                                args_preview,
                            });
                        }
                    }
                    "tool_call_update" => {
                        let status = upd["status"].as_str().unwrap_or_default();
                        if matches!(status, "completed" | "failed")
                            && let Some(sink) = &on_event
                        {
                            let call_id =
                                upd["toolCallId"].as_str().unwrap_or("acp_tool").to_string();
                            let name = upd["title"]
                                .as_str()
                                .or_else(|| upd["name"].as_str())
                                .unwrap_or("tool")
                                .to_string();
                            sink(StreamEvent::ToolEnd {
                                call_id,
                                name,
                                ok: status == "completed",
                                blocked_by: None,
                                elapsed_ms: 0,
                                summary: status.to_string(),
                                diff: None,
                                output_preview: None,
                            });
                        }
                    }
                    _ => {}
                }
                continue;
            }
            // Final response for session/prompt
            if msg.get("id").and_then(Value::as_i64) == Some(prompt_id) {
                if let Some(err) = msg.get("error") {
                    kill_child_gracefully(&mut child);
                    return Err(ArahError::Runtime(format!(
                        "ACP session/prompt error: {err}"
                    )));
                }
                if let Some(sr) = msg["result"]["stopReason"].as_str() {
                    finish_reason = sr.to_string();
                }
                if text.is_empty()
                    && let Some(t) = msg["result"]["text"].as_str()
                {
                    text.push_str(t);
                    if let Some(sink) = &on_event {
                        sink(StreamEvent::TextDelta(t.to_string()));
                    }
                }
                break;
            }
        }

        drop(stdin);
        kill_child_gracefully(&mut child);
        let _ = child.wait().await;

        Ok(ModelResponse {
            content: text,
            tool_calls: Vec::new(),
            finish_reason,
            reasoning_content: if thinking.is_empty() {
                None
            } else {
                Some(thinking)
            },
            thinking_signature: None,
            usage: TokenUsage::default(),
        })
    }
}

// ============================================================================
// 2. Official OpenAI Codex App-Server Provider (`codex app-server`)
// ============================================================================

/// Official `codex app-server` NDJSON JSON-RPC 2.0 client over stdio.
/// Uses the user's own `CODEX_HOME` (`codex login` / ChatGPT Plus/Pro/Business subscription).
pub struct CodexAppServerProvider {
    config: ProviderConfig,
    workspace: PathBuf,
    mcp_injection: Option<(String, Vec<String>)>,
}

impl CodexAppServerProvider {
    pub fn new(config: ProviderConfig) -> Self {
        Self {
            config,
            workspace: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            mcp_injection: default_arah_mcp_injection(),
        }
    }

    pub fn with_workspace(mut self, workspace: PathBuf) -> Self {
        self.workspace = workspace;
        self
    }

    pub fn with_mcp_injection(mut self, inject: Option<(String, Vec<String>)>) -> Self {
        self.mcp_injection = inject;
        self
    }

    fn resolve_launch(&self) -> (String, Vec<String>) {
        let raw = if !self.config.cli_binary.trim().is_empty() {
            self.config.cli_binary.trim().to_string()
        } else {
            "codex".to_string()
        };
        let parts: Vec<String> = raw.split_whitespace().map(ToString::to_string).collect();
        let bin = parts[0].clone();
        let mut args = if parts.len() > 1 {
            parts[1..].to_vec()
        } else {
            vec![
                "app-server".to_string(),
                "-c".to_string(),
                "thread_unload_delay_secs=0".to_string(),
            ]
        };
        if parts.len() == 1
            && let Some((mcp_cmd, mcp_args)) = &self.mcp_injection
        {
            let cmd_toml =
                serde_json::to_string(mcp_cmd).unwrap_or_else(|_| "\"arah-agent\"".into());
            let args_toml = serde_json::to_string(mcp_args).unwrap_or_else(|_| "[\"mcp\"]".into());
            args.push("-c".into());
            args.push(format!("mcp_servers.arah_agent.command={cmd_toml}"));
            args.push("-c".into());
            args.push(format!("mcp_servers.arah_agent.args={args_toml}"));
        }
        (bin, args)
    }
}

#[async_trait]
impl LlmProvider for CodexAppServerProvider {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<ModelResponse> {
        self.complete_streaming(messages, tools, None, None).await
    }

    async fn complete_streaming(
        &self,
        messages: &[ChatMessage],
        _tools: &[ToolSpec],
        on_event: Option<StreamSink>,
        mut abort: Option<AbortSignal>,
    ) -> Result<ModelResponse> {
        let (bin, args) = self.resolve_launch();
        let mut child = Command::new(&bin)
            .args(&args)
            .current_dir(&self.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                ArahError::Runtime(format!(
                    "failed to spawn Codex (`{bin}`): {e}. Install Codex CLI and run `codex login`."
                ))
            })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| ArahError::Runtime("Codex stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ArahError::Runtime("Codex stdout unavailable".into()))?;
        let stderr_buf = spawn_stderr_drain(child.stderr.take());
        let mut reader = BufReader::new(stdout);
        let timeout = Duration::from_secs_f64(self.config.timeout_s.clamp(10.0, 600.0));
        let mut line = String::new();

        // 1. initialize
        write_ndjson_line(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "clientInfo": {
                        "name": "arah-agent",
                        "title": "arah-agent",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
        )
        .await?;

        loop {
            let Some(n) = read_line_abortable(&mut reader, &mut line, &mut abort, timeout).await?
            else {
                kill_child_gracefully(&mut child);
                return Err(ArahError::Runtime(
                    "Codex turn aborted during initialize".into(),
                ));
            };
            if n == 0 {
                let err_tail = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
                return Err(ArahError::Runtime(format!(
                    "codex app-server exited during initialize. Run `codex login`. stderr: {}",
                    err_tail.trim()
                )));
            }
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_i64) == Some(1) {
                if let Some(err) = msg.get("error") {
                    kill_child_gracefully(&mut child);
                    return Err(ArahError::Runtime(format!("Codex initialize error: {err}")));
                }
                break;
            }
        }

        // Send initialized notification
        let _ = write_ndjson_line(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        )
        .await;

        // 2. thread/start
        let mut thread_params = json!({"cwd": self.workspace.display().to_string()});
        if !self.config.model.trim().is_empty() && self.config.model != "default" {
            thread_params["model"] = Value::String(self.config.model.clone());
        }
        write_ndjson_line(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "thread/start",
                "params": thread_params
            }),
        )
        .await?;

        let mut thread_id: Option<String> = None;
        while thread_id.is_none() {
            let Some(n) = read_line_abortable(&mut reader, &mut line, &mut abort, timeout).await?
            else {
                kill_child_gracefully(&mut child);
                return Err(ArahError::Runtime(
                    "Codex aborted during thread/start".into(),
                ));
            };
            if n == 0 {
                let err_tail = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
                return Err(ArahError::Runtime(format!(
                    "codex app-server closed during thread/start (run `codex login`). stderr: {}",
                    err_tail.trim()
                )));
            }
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_i64) == Some(2) {
                if let Some(err) = msg.get("error") {
                    kill_child_gracefully(&mut child);
                    return Err(ArahError::Runtime(format!(
                        "Codex thread/start error: {err}"
                    )));
                }
                thread_id = msg["result"]["thread"]["id"]
                    .as_str()
                    .or_else(|| msg["result"]["threadId"].as_str())
                    .map(ToString::to_string)
                    .or_else(|| Some("thr_default".to_string()));
            }
        }
        let tid = thread_id.unwrap_or_else(|| "thr_default".to_string());

        // 3. turn/start
        let prompt_text = format_messages_for_cli_turn(messages);
        let mut turn_params = json!({
            "threadId": tid,
            "input": [{"type": "text", "text": prompt_text}],
        });
        if !self.config.reasoning_effort.trim().is_empty() && self.config.reasoning_effort != "off"
        {
            turn_params["reasoningEffort"] = Value::String(self.config.reasoning_effort.clone());
        }
        write_ndjson_line(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "turn/start",
                "params": turn_params
            }),
        )
        .await?;

        let mut text = String::new();
        let mut thinking = String::new();
        let mut turn_id: Option<String> = None;

        loop {
            let Some(n) = read_line_abortable(&mut reader, &mut line, &mut abort, timeout).await?
            else {
                if let Some(t) = &turn_id {
                    let _ = write_ndjson_line(
                        &mut stdin,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "turn/interrupt",
                            "params": {"threadId": tid, "turnId": t}
                        }),
                    )
                    .await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                kill_child_gracefully(&mut child);
                return Err(ArahError::Runtime(
                    "Codex generation cancelled by user".into(),
                ));
            };
            if n == 0 {
                break;
            }
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_i64) == Some(3) {
                if let Some(err) = msg.get("error") {
                    kill_child_gracefully(&mut child);
                    return Err(ArahError::Runtime(format!("Codex turn/start error: {err}")));
                }
                turn_id = msg["result"]["turn"]["id"]
                    .as_str()
                    .or_else(|| msg["result"]["turnId"].as_str())
                    .map(ToString::to_string);
                continue;
            }
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                match method {
                    "item/agentMessage/delta" => {
                        if let Some(d) = msg["params"]["delta"].as_str()
                            && !d.is_empty()
                        {
                            text.push_str(d);
                            if let Some(sink) = &on_event {
                                sink(StreamEvent::TextDelta(d.to_string()));
                            }
                        }
                    }
                    "item/reasoning/delta" | "item/reasoning/summaryTextDelta" => {
                        if let Some(d) = msg["params"]["delta"].as_str()
                            && !d.is_empty()
                        {
                            thinking.push_str(d);
                            if let Some(sink) = &on_event {
                                sink(StreamEvent::ThinkingDelta(d.to_string()));
                            }
                        }
                    }
                    "item/started" => {
                        if let Some(sink) = &on_event
                            && let Some(item) = msg["params"].get("item")
                            && item["type"].as_str() != Some("agentMessage")
                        {
                            let name = item["type"].as_str().unwrap_or("tool").to_string();
                            let call_id = item["id"].as_str().unwrap_or("codex_item").to_string();
                            let preview = item["command"]
                                .as_str()
                                .or_else(|| item["tool"].as_str())
                                .unwrap_or_default()
                                .to_string();
                            sink(StreamEvent::ToolStart {
                                call_id,
                                name,
                                args_preview: preview,
                            });
                        }
                    }
                    "item/completed" => {
                        if let Some(item) = msg["params"].get("item") {
                            if item["type"].as_str() == Some("agentMessage") {
                                if text.is_empty()
                                    && let Some(t) = item["text"].as_str()
                                {
                                    text.push_str(t);
                                    if let Some(sink) = &on_event {
                                        sink(StreamEvent::TextDelta(t.to_string()));
                                    }
                                }
                            } else if let Some(sink) = &on_event {
                                let name = item["type"].as_str().unwrap_or("tool").to_string();
                                let call_id =
                                    item["id"].as_str().unwrap_or("codex_item").to_string();
                                sink(StreamEvent::ToolEnd {
                                    call_id,
                                    name,
                                    ok: item["status"].as_str() != Some("failed"),
                                    blocked_by: None,
                                    elapsed_ms: 0,
                                    summary: item["status"]
                                        .as_str()
                                        .unwrap_or("completed")
                                        .to_string(),
                                    diff: None,
                                    output_preview: None,
                                });
                            }
                        }
                    }
                    "turn/completed" => break,
                    "turn/failed" | "error" => {
                        let detail = msg["params"].to_string();
                        kill_child_gracefully(&mut child);
                        return Err(ArahError::Runtime(format!("Codex turn failed: {detail}")));
                    }
                    _ => {}
                }
            }
        }

        drop(stdin);
        kill_child_gracefully(&mut child);
        let _ = child.wait().await;

        Ok(ModelResponse {
            content: text,
            tool_calls: Vec::new(),
            finish_reason: "stop".to_string(),
            reasoning_content: if thinking.is_empty() {
                None
            } else {
                Some(thinking)
            },
            thinking_signature: None,
            usage: TokenUsage::default(),
        })
    }
}

// ============================================================================
// 3. Official Claude CLI Streaming Provider (`claude -p --output-format stream-json`)
// ============================================================================

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Official `claude` CLI streaming runner using `--output-format stream-json --verbose`
/// with optional `0600` temp `--mcp-config` wiring `arah-agent mcp`.
pub struct ClaudeCliProvider {
    config: ProviderConfig,
    workspace: PathBuf,
    mcp_injection: Option<(String, Vec<String>)>,
}

impl ClaudeCliProvider {
    pub fn new(config: ProviderConfig) -> Self {
        Self {
            config,
            workspace: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            mcp_injection: default_arah_mcp_injection(),
        }
    }

    pub fn with_workspace(mut self, workspace: PathBuf) -> Self {
        self.workspace = workspace;
        self
    }

    pub fn with_mcp_injection(mut self, inject: Option<(String, Vec<String>)>) -> Self {
        self.mcp_injection = inject;
        self
    }

    fn write_mcp_config_temp(&self) -> Option<TempFileGuard> {
        let (mcp_cmd, mcp_args) = self.mcp_injection.as_ref()?;
        let path = env::temp_dir().join(format!(
            "arah-agent-mcp-{}-{}.json",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let payload = json!({
            "mcpServers": {
                "arah-agent": {
                    "command": mcp_cmd,
                    "args": mcp_args
                }
            }
        });
        let bytes = serde_json::to_vec_pretty(&payload).ok()?;
        fs::write(&path, bytes).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Some(TempFileGuard(path))
    }
}

#[async_trait]
impl LlmProvider for ClaudeCliProvider {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<ModelResponse> {
        self.complete_streaming(messages, tools, None, None).await
    }

    async fn complete_streaming(
        &self,
        messages: &[ChatMessage],
        _tools: &[ToolSpec],
        on_event: Option<StreamSink>,
        mut abort: Option<AbortSignal>,
    ) -> Result<ModelResponse> {
        let raw = if !self.config.cli_binary.trim().is_empty() {
            self.config.cli_binary.trim().to_string()
        } else {
            "claude".to_string()
        };
        let parts: Vec<String> = raw.split_whitespace().map(ToString::to_string).collect();
        let bin = parts[0].clone();
        let mut args = if parts.len() > 1 {
            parts[1..].to_vec()
        } else {
            Vec::new()
        };

        let prompt_text = format_messages_for_cli_turn(messages);
        let _mcp_guard = if parts.len() == 1 {
            self.write_mcp_config_temp()
        } else {
            None
        };

        if parts.len() == 1 {
            args.push("-p".into());
            args.push(prompt_text);
            args.push("--output-format".into());
            args.push("stream-json".into());
            args.push("--verbose".into());
            if !self.config.model.trim().is_empty() && self.config.model != "default" {
                args.push("--model".into());
                args.push(self.config.model.clone());
            }
            if !self.config.reasoning_effort.trim().is_empty()
                && self.config.reasoning_effort != "off"
            {
                args.push("--effort".into());
                args.push(self.config.reasoning_effort.clone());
            }
            if let Some(guard) = &_mcp_guard {
                args.push("--mcp-config".into());
                args.push(guard.0.display().to_string());
            }
        }

        let mut child = Command::new(&bin)
            .args(&args)
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                ArahError::Runtime(format!(
                    "failed to spawn Claude CLI (`{bin}`): {e}. Install Claude Code and run `claude auth login` (or use ANTHROPIC_API_KEY)."
                ))
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ArahError::Runtime("Claude CLI stdout unavailable".into()))?;
        let stderr_buf = spawn_stderr_drain(child.stderr.take());
        let mut reader = BufReader::new(stdout);
        let timeout = Duration::from_secs_f64(self.config.timeout_s.clamp(10.0, 600.0));
        let mut line = String::new();
        let mut text = String::new();
        let mut thinking = String::new();
        let mut saw_stream_deltas = false;

        loop {
            let Some(n) = read_line_abortable(&mut reader, &mut line, &mut abort, timeout).await?
            else {
                kill_child_gracefully(&mut child);
                return Err(ArahError::Runtime(
                    "Claude CLI turn cancelled by user".into(),
                ));
            };
            if n == 0 {
                break;
            }
            let Ok(ev) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            match ev["type"].as_str().unwrap_or_default() {
                "stream_event" => {
                    let inner = &ev["event"];
                    if inner["type"].as_str() == Some("content_block_delta") {
                        match inner["delta"]["type"].as_str() {
                            Some("text_delta") => {
                                if let Some(t) = inner["delta"]["text"].as_str()
                                    && !t.is_empty()
                                {
                                    saw_stream_deltas = true;
                                    text.push_str(t);
                                    if let Some(sink) = &on_event {
                                        sink(StreamEvent::TextDelta(t.to_string()));
                                    }
                                }
                            }
                            Some("thinking_delta") => {
                                if let Some(t) = inner["delta"]["thinking"].as_str()
                                    && !t.is_empty()
                                {
                                    thinking.push_str(t);
                                    if let Some(sink) = &on_event {
                                        sink(StreamEvent::ThinkingDelta(t.to_string()));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "assistant" => {
                    if !saw_stream_deltas && let Some(blocks) = ev["message"]["content"].as_array()
                    {
                        for b in blocks {
                            if b["type"].as_str() == Some("text")
                                && let Some(t) = b["text"].as_str()
                                && !t.is_empty()
                            {
                                text.push_str(t);
                                if let Some(sink) = &on_event {
                                    sink(StreamEvent::TextDelta(t.to_string()));
                                }
                            } else if b["type"].as_str() == Some("thinking")
                                && let Some(t) = b["thinking"].as_str()
                                && !t.is_empty()
                            {
                                thinking.push_str(t);
                                if let Some(sink) = &on_event {
                                    sink(StreamEvent::ThinkingDelta(t.to_string()));
                                }
                            }
                        }
                    }
                }
                "result" => {
                    if ev["is_error"].as_bool() == Some(true) {
                        let msg = ev["result"].as_str().unwrap_or("Claude CLI error");
                        kill_child_gracefully(&mut child);
                        return Err(ArahError::Runtime(format!("Claude CLI failed: {msg}")));
                    }
                    if text.is_empty()
                        && let Some(res_text) = ev["result"].as_str()
                    {
                        text.push_str(res_text);
                        if let Some(sink) = &on_event {
                            sink(StreamEvent::TextDelta(res_text.to_string()));
                        }
                    }
                }
                _ => {}
            }
        }

        let status = child.wait().await?;
        if !status.success() && text.is_empty() {
            let err_tail = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
            return Err(ArahError::Runtime(format!(
                "Claude CLI exited with {status}. stderr: {}",
                err_tail.trim()
            )));
        }

        Ok(ModelResponse {
            content: text,
            tool_calls: Vec::new(),
            finish_reason: "stop".to_string(),
            reasoning_content: if thinking.is_empty() {
                None
            } else {
                Some(thinking)
            },
            thinking_signature: None,
            usage: TokenUsage::default(),
        })
    }
}
