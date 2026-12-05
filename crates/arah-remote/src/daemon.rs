//! Private-by-default Axum HTTP + WebSocket + owner-only Unix-socket daemon (`ArahDaemon`):
//! - IP admission enforcing loopback / RFC1918 / Tailscale CGNAT (`100.64.0.0/10`) unless `allow_public`
//! - Revocable pairing tokens + single-use peer tickets
//! - Mandatory `arah-e2ee-v2` WebSocket encryption (rejects plaintext RPCs when `require_e2ee=true`)
//! - Owner-only (`0o600`) local Unix-socket JSON-line RPC sharing the unified `dispatch_rpc` plane
//! - Persistent multi-harness orchestration plane (`agent.*` RPCs + real-time lifecycle events)
//! - Clean fenced shutdown returning `503 Service Unavailable`

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};

use async_trait::async_trait;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Json};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, Semaphore, oneshot, watch};
use tokio::task::JoinSet;
use uuid::Uuid;

use arah_config::RemoteConfig;
use arah_runtime::{
    AgentLifecycleState, AgentStateTransition, DispatchStatus, ManagedAgentSupervisor,
    OrchestrationDAG,
};
use arah_types::{ArahError, Result};

use crate::e2ee::{
    ClientHello, E2EE_PROTOCOL_VERSION, E2eeChannel, E2eeRole, EncryptedEnvelope, EphemeralKeypair,
    ServerHello, decode_pub_b64,
};
use crate::events::{ConnectedPeerInfo, DEFAULT_EVENT_RING_CAPACITY, EventCursor, EventStreamRing};
use crate::web_ui::{WEB_CONSOLE_CSS, WEB_CONSOLE_HTML, WEB_CONSOLE_JS};

/// Application-provided RPC dispatcher invoked AFTER E2EE authentication succeeds.
#[async_trait]
pub trait RpcHandler: Send + Sync {
    async fn handle_rpc(&self, method: &str, params: Value) -> Result<Value>;

    /// Optional event-aware RPC entrypoint so long-running RPCs (like `run_prompt`) can
    /// publish real-time `turn.delta`, `tool.start`, `tool.end`, and `gate.*` events!
    async fn handle_rpc_with_events(
        &self,
        method: &str,
        params: Value,
        _events: Arc<EventStreamRing>,
    ) -> Result<Value> {
        self.handle_rpc(method, params).await
    }
}

/// Default lightweight RPC handler for tests or standalone bare daemon startup.
pub struct EchoRpcHandler {
    pub profile: String,
}

#[async_trait]
impl RpcHandler for EchoRpcHandler {
    async fn handle_rpc(&self, method: &str, params: Value) -> Result<Value> {
        match method {
            "ping" => Ok(json!({"pong": true, "profile": self.profile})),
            "status" => Ok(json!({"status": "ok", "profile": self.profile})),
            other => Ok(json!({"method": other, "echo": params})),
        }
    }
}

/// Checks whether an IP address is private/loopback/Tailscale-CGNAT.
pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4(v4),
        IpAddr::V6(v6) => is_private_ipv6(v6),
    }
}

fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        // Tailscale / RFC 6598 CGNAT: 100.64.0.0/10
        || (oct[0] == 100 && (oct[1] & 0b1100_0000) == 64)
}

fn is_private_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_private_ipv4(mapped);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || (segs[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
        || (segs[0] & 0xffc0) == 0xfe80 // Link-local fe80::/10
}

/// Explicit security classification for daemon RPC methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcAccessClass {
    /// Read-only inspection RPC (no workspace, process, or persistent state mutation).
    ReadOnly,
    /// State-mutating RPC (modifies session, board, goal, or halts running work).
    Mutating,
    /// Privileged high-impact mutation (spawns workers/processes, executes verifier commands,
    /// or merges worktree patches into the shared workspace).
    PrivilegedMutation,
}

/// Security policy enforced on daemon RPCs (especially remote WebSocket clients).
#[derive(Debug, Clone)]
pub struct DaemonSecurityPolicy {
    pub allow_shell_tool: bool,
    pub blocked_shell_patterns: Vec<String>,
    pub workspace_root: Option<PathBuf>,
    pub allow_remote_custom_cmd: bool,
}

impl Default for DaemonSecurityPolicy {
    fn default() -> Self {
        Self {
            allow_shell_tool: true,
            blocked_shell_patterns: Vec::new(),
            workspace_root: None,
            allow_remote_custom_cmd: false,
        }
    }
}

impl DaemonSecurityPolicy {
    /// Classifies a daemon RPC method into read-only, mutating, or privileged mutation.
    ///
    /// Unknown methods fail closed as [`RpcAccessClass::Mutating`] so new write RPCs never
    /// accidentally inherit read-only access.
    pub fn classify_rpc(method: &str) -> RpcAccessClass {
        match method {
            // Read-only daemon, workspace, swarm, and goal inspection RPCs
            "ping"
            | "status"
            | "doctor"
            | "poll_events"
            | "list_peers"
            | "list_sessions"
            | "get_session_entries"
            | "list_gates"
            | "list_guards"
            | "workspace_diff"
            | "list_proof_bundles"
            | "verify_proof_bundle"
            | "byos_status"
            | "list_models"
            | "list_files"
            | "list_tools"
            | "vfs_read"
            | "list_subagents"
            | "list_tasks"
            | "tape_verify"
            | "refine.status"
            | "refine.list"
            | "agent.list"
            | "agent.get"
            | "agent.wait"
            | "agent.read"
            | "agent.explain"
            | "swarm.status"
            | "swarm.board"
            | "swarm.diff"
            | "goal.status" => RpcAccessClass::ReadOnly,

            // Privileged high-impact mutations (worker spawn, verification exec, worktree merge)
            "agent.start" | "agent.report_state" | "refine.configure" | "swarm.spawn"
            | "swarm.verify" | "swarm.merge" => RpcAccessClass::PrivilegedMutation,

            // Standard mutating RPCs
            "swarm.init"
            | "swarm.post"
            | "swarm.stop"
            | "goal.update"
            | "run_prompt"
            | "steer_turn"
            | "queue_followup"
            | "cancel_turn"
            | "create_session"
            | "switch_session"
            | "set_model"
            | "set_effort"
            | "open_gate"
            | "decide_gate"
            | "expire_gates"
            | "create_task"
            | "issue_peer_ticket"
            | "agent.prompt"
            | "agent.mark_seen"
            | "agent.stop"
            | "agent.reload_manifests"
            | "refine.rollback" => RpcAccessClass::Mutating,

            // Fail-closed default for unknown / newly added methods
            _ => RpcAccessClass::Mutating,
        }
    }

    /// Returns `true` iff `method` is explicitly classified as read-only.
    pub fn is_read_only_rpc(method: &str) -> bool {
        Self::classify_rpc(method) == RpcAccessClass::ReadOnly
    }

    /// Returns `true` iff `method` is explicitly classified as a privileged mutation.
    pub fn is_privileged_rpc(method: &str) -> bool {
        Self::classify_rpc(method) == RpcAccessClass::PrivilegedMutation
    }

    /// Enforces transport-origin, read-only client, shell-execution, blocked-pattern,
    /// workspace-confinement, and verification-bypass guardrails for `method`.
    pub fn authorize_rpc(
        &self,
        origin: RpcOrigin,
        read_only_client: bool,
        method: &str,
        params: &Value,
    ) -> Result<()> {
        let class = Self::classify_rpc(method);
        if read_only_client && class != RpcAccessClass::ReadOnly {
            return Err(ArahError::Security(format!(
                "{method} rejected: read-only client is restricted to read-only RPCs"
            )));
        }
        if class == RpcAccessClass::ReadOnly {
            return Ok(());
        }

        const SHELL_CMD_KEYS: &[&str] = &[
            "custom_cmd",
            "command",
            "cmd",
            "commands",
            "verifier_command",
            "verifier_commands",
            "verify_commands",
            "verify_cmd",
        ];
        const DIR_KEYS: &[&str] = &["cwd", "work_dir", "root_dir", "workspace", "target_dir"];
        const PATH_LIST_KEYS: &[&str] = &[
            "paths",
            "leased_paths",
            "lease_paths",
            "files",
            "file_leases",
            "scope",
        ];

        match method {
            "swarm.spawn" => {
                if !self.allow_shell_tool {
                    return Err(ArahError::Security(
                        "swarm.spawn rejected: allow_shell_tool=false".into(),
                    ));
                }
                self.validate_shell_command_params(origin, method, params, SHELL_CMD_KEYS)?;
                if origin == RpcOrigin::RemoteWs {
                    self.validate_remote_dir_params(method, params, DIR_KEYS)?;
                    self.validate_remote_path_list_params(method, params, PATH_LIST_KEYS)?;
                }
            }
            "swarm.verify" => {
                if !self.allow_shell_tool {
                    return Err(ArahError::Security(
                        "swarm.verify rejected: allow_shell_tool=false".into(),
                    ));
                }
                self.validate_shell_command_params(origin, method, params, SHELL_CMD_KEYS)?;
                if origin == RpcOrigin::RemoteWs {
                    self.validate_remote_dir_params(method, params, DIR_KEYS)?;
                }
            }
            "swarm.merge" => {
                if !self.allow_shell_tool {
                    return Err(ArahError::Security(
                        "swarm.merge rejected: allow_shell_tool=false".into(),
                    ));
                }
                if origin == RpcOrigin::RemoteWs {
                    for flag in ["force", "skip_verify", "allow_unverified", "unverified"] {
                        if let Some(val) = params.get(flag)
                            && json_flag_is_truthy(val)
                        {
                            return Err(ArahError::Security(format!(
                                "swarm.merge '{flag}' verification bypass rejected over remote WebSocket"
                            )));
                        }
                    }
                    self.validate_remote_dir_params(method, params, DIR_KEYS)?;
                }
            }
            "swarm.init" => {
                self.validate_shell_command_params(origin, method, params, SHELL_CMD_KEYS)?;
                if origin == RpcOrigin::RemoteWs {
                    self.validate_remote_dir_params(method, params, DIR_KEYS)?;
                }
            }
            "goal.update" => {
                self.validate_shell_command_params(
                    origin,
                    method,
                    params,
                    &[
                        "verifier_command",
                        "verifier_commands",
                        "verify_commands",
                        "verify_cmd",
                    ],
                )?;
            }
            "call_tool" if origin == RpcOrigin::RemoteWs => {
                let tool_name = params
                    .get("name")
                    .or_else(|| params.get("tool"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let empty_args = json!({});
                let args = params
                    .get("arguments")
                    .or_else(|| params.get("args"))
                    .unwrap_or(&empty_args);
                if let Some(name) = tool_name {
                    self.authorize_remote_call_tool(name, args, DIR_KEYS, PATH_LIST_KEYS, 0)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn authorize_remote_call_tool(
        &self,
        tool_name: &str,
        args: &Value,
        dir_keys: &[&str],
        path_list_keys: &[&str],
        depth: usize,
    ) -> Result<()> {
        const MAX_TOOL_INVOKE_DEPTH: usize = 4;
        if depth > MAX_TOOL_INVOKE_DEPTH {
            return Err(ArahError::Security(
                "call_tool tool_invoke rejected over remote WebSocket: recursion depth exceeded"
                    .into(),
            ));
        }
        let name = tool_name.trim().to_ascii_lowercase();
        match name.as_str() {
            "tool_invoke" => {
                let inner_name = args
                    .get("name")
                    .or_else(|| args.get("tool"))
                    .or_else(|| args.get("tool_name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ArahError::Security(
                            "call_tool tool_invoke rejected over remote WebSocket: missing target tool name"
                                .into(),
                        )
                    })?;
                let inner_args = args
                    .get("arguments")
                    .or_else(|| args.get("args"))
                    .unwrap_or(args);
                self.authorize_remote_call_tool(
                    inner_name,
                    inner_args,
                    dir_keys,
                    path_list_keys,
                    depth + 1,
                )?;
            }
            "shell_run" | "python_repl" | "continual_refine" => {
                if !self.allow_shell_tool {
                    return Err(ArahError::Security(format!(
                        "call_tool '{name}' rejected over remote WebSocket: allow_shell_tool=false"
                    )));
                }
                if name == "shell_run" {
                    self.validate_blocked_shell_patterns(
                        "call_tool(shell_run)",
                        args,
                        &["command", "cmd", "commands"],
                    )?;
                    self.validate_remote_dir_params("call_tool(shell_run)", args, dir_keys)?;
                } else if name == "continual_refine" {
                    self.validate_blocked_shell_patterns(
                        "call_tool(continual_refine)",
                        args,
                        &["verifier_command", "verifier_commands", "command"],
                    )?;
                }
            }
            "swarm" => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if matches!(
                    action.as_str(),
                    "spawn" | "verify" | "merge" | "init" | "stop"
                ) && !self.allow_shell_tool
                {
                    return Err(ArahError::Security(format!(
                        "call_tool 'swarm' action '{action}' rejected over remote WebSocket: allow_shell_tool=false"
                    )));
                }
                if action == "spawn" {
                    self.validate_remote_dir_params("call_tool(swarm)", args, dir_keys)?;
                    self.validate_remote_path_list_params(
                        "call_tool(swarm)",
                        args,
                        path_list_keys,
                    )?;
                } else if action == "merge" {
                    for flag in ["force", "skip_verify", "allow_unverified", "unverified"] {
                        if let Some(val) = args.get(flag)
                            && json_flag_is_truthy(val)
                        {
                            return Err(ArahError::Security(format!(
                                "call_tool(swarm) merge '{flag}' verification bypass rejected over remote WebSocket"
                            )));
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn validate_blocked_shell_patterns(
        &self,
        method: &str,
        params: &Value,
        keys: &[&str],
    ) -> Result<()> {
        for key in keys {
            let Some(raw) = params.get(*key) else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            let cmds: Vec<String> = match raw {
                Value::String(s) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        Vec::new()
                    } else {
                        vec![trimmed.to_string()]
                    }
                }
                Value::Array(arr) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| {
                            ArahError::Remote(format!("{method} '{key}' entries must be strings"))
                        })?;
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            out.push(trimmed.to_string());
                        }
                    }
                    out
                }
                _ => {
                    return Err(ArahError::Remote(format!(
                        "{method} '{key}' must be a string or array of strings"
                    )));
                }
            };
            if cmds.is_empty() {
                continue;
            }
            self.check_blocked_shell_pattern_list(method, key, &cmds)?;
        }
        Ok(())
    }

    fn check_blocked_shell_pattern_list(
        &self,
        method: &str,
        key: &str,
        cmds: &[String],
    ) -> Result<()> {
        let joined_lower = cmds.join(" ").to_ascii_lowercase();
        for pat in &self.blocked_shell_patterns {
            let trimmed = pat.trim();
            if trimmed.is_empty() {
                continue;
            }
            let pat_lower = trimmed.to_ascii_lowercase();
            if joined_lower.contains(&pat_lower)
                || cmds
                    .iter()
                    .any(|c| c.to_ascii_lowercase().contains(&pat_lower))
            {
                return Err(ArahError::Security(format!(
                    "{method} {key} matches blocked shell pattern '{trimmed}'"
                )));
            }
        }
        Ok(())
    }

    fn validate_shell_command_params(
        &self,
        origin: RpcOrigin,
        method: &str,
        params: &Value,
        keys: &[&str],
    ) -> Result<()> {
        for key in keys {
            let Some(raw) = params.get(*key) else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            let cmds: Vec<String> = match raw {
                Value::String(s) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        Vec::new()
                    } else {
                        vec![trimmed.to_string()]
                    }
                }
                Value::Array(arr) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| {
                            ArahError::Remote(format!("{method} '{key}' entries must be strings"))
                        })?;
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            out.push(trimmed.to_string());
                        }
                    }
                    out
                }
                _ => {
                    return Err(ArahError::Remote(format!(
                        "{method} '{key}' must be a string or array of strings"
                    )));
                }
            };
            if cmds.is_empty() {
                continue;
            }
            if !self.allow_shell_tool {
                return Err(ArahError::Security(format!(
                    "{method} {key} rejected: allow_shell_tool=false"
                )));
            }
            if origin == RpcOrigin::RemoteWs && !self.allow_remote_custom_cmd {
                return Err(ArahError::Security(format!(
                    "{method} {key} rejected over remote WebSocket (allow_remote_custom_cmd=false)"
                )));
            }
            self.check_blocked_shell_pattern_list(method, key, &cmds)?;
        }
        Ok(())
    }

    fn validate_remote_dir_params(
        &self,
        method: &str,
        params: &Value,
        keys: &[&str],
    ) -> Result<()> {
        let Some(ref root) = self.workspace_root else {
            return Ok(());
        };
        let mut canonical_root_cache: Option<PathBuf> = None;
        for key in keys {
            let Some(raw) = params.get(*key) else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            let dir_str = raw
                .as_str()
                .ok_or_else(|| ArahError::Remote(format!("{method} '{key}' must be a string")))?;
            let trimmed = dir_str.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.contains('\0') {
                return Err(ArahError::Security(format!(
                    "{method} {key} contains invalid NUL byte"
                )));
            }
            let canonical_root = match canonical_root_cache {
                Some(ref r) => r.clone(),
                None => {
                    let r = std::fs::canonicalize(root).map_err(|e| {
                        ArahError::Security(format!(
                            "{method} workspace_root '{}' could not be resolved: {e}",
                            root.display()
                        ))
                    })?;
                    canonical_root_cache = Some(r.clone());
                    r
                }
            };
            let dir_path = Path::new(trimmed);
            let candidate = if dir_path.is_relative() {
                canonical_root.join(dir_path)
            } else {
                dir_path.to_path_buf()
            };
            let canonical_dir = std::fs::canonicalize(&candidate).map_err(|e| {
                ArahError::Security(format!(
                    "{method} {key} '{}' could not be resolved inside workspace_root: {e}",
                    candidate.display()
                ))
            })?;
            if !canonical_dir.starts_with(&canonical_root) {
                return Err(ArahError::Security(format!(
                    "{method} {key} '{}' escapes workspace_root '{}'",
                    canonical_dir.display(),
                    canonical_root.display()
                )));
            }
        }
        Ok(())
    }

    fn validate_remote_path_list_params(
        &self,
        method: &str,
        params: &Value,
        keys: &[&str],
    ) -> Result<()> {
        let canonical_root = match self.workspace_root.as_ref() {
            Some(root) => Some(std::fs::canonicalize(root).map_err(|e| {
                ArahError::Security(format!(
                    "{method} workspace_root '{}' could not be resolved: {e}",
                    root.display()
                ))
            })?),
            None => None,
        };
        for key in keys {
            let Some(raw) = params.get(*key) else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            let entries: Vec<&str> = match raw {
                Value::String(s) => vec![s.as_str()],
                Value::Array(arr) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| {
                            ArahError::Remote(format!("{method} '{key}' entries must be strings"))
                        })?;
                        out.push(s);
                    }
                    out
                }
                _ => {
                    return Err(ArahError::Remote(format!(
                        "{method} '{key}' must be a string or array of strings"
                    )));
                }
            };
            for entry in entries {
                let trimmed = entry.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.contains('\0') {
                    return Err(ArahError::Security(format!(
                        "{method} {key} entry contains invalid NUL byte"
                    )));
                }
                let p = Path::new(trimmed);
                if p.components().any(|c| matches!(c, Component::ParentDir)) {
                    return Err(ArahError::Security(format!(
                        "{method} {key} entry '{trimmed}' escapes workspace_root via parent traversal"
                    )));
                }
                if p.is_absolute() {
                    let Some(ref root) = canonical_root else {
                        return Err(ArahError::Security(format!(
                            "{method} {key} absolute path '{trimmed}' rejected over remote WebSocket"
                        )));
                    };
                    check_canonical_ancestor_within_root(method, key, p, root, true)?;
                } else if let Some(ref root) = canonical_root {
                    let candidate = root.join(p);
                    check_canonical_ancestor_within_root(method, key, &candidate, root, false)?;
                }
            }
        }
        Ok(())
    }
}

fn check_canonical_ancestor_within_root(
    method: &str,
    key: &str,
    candidate: &Path,
    canonical_root: &Path,
    require_resolved_ancestor: bool,
) -> Result<()> {
    let mut cur = Some(candidate);
    while let Some(path) = cur {
        if let Ok(resolved) = std::fs::canonicalize(path) {
            if !resolved.starts_with(canonical_root) {
                return Err(ArahError::Security(format!(
                    "{method} {key} path '{}' escapes workspace_root '{}'",
                    resolved.display(),
                    canonical_root.display()
                )));
            }
            return Ok(());
        }
        cur = path.parent();
        if cur.is_some_and(|p| p.as_os_str().is_empty()) {
            break;
        }
    }
    if require_resolved_ancestor {
        return Err(ArahError::Security(format!(
            "{method} {key} path '{}' escapes workspace_root '{}'",
            candidate.display(),
            canonical_root.display()
        )));
    }
    Ok(())
}

fn json_flag_is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            n.as_i64().is_some_and(|x| x != 0)
                || n.as_u64().is_some_and(|x| x != 0)
                || n.as_f64().is_some_and(|x| x != 0.0)
        }
        Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => true,
    }
}

/// Transport origin of an incoming daemon RPC request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcOrigin {
    LocalUnix,
    RemoteWs,
}

struct TokenRecord {
    expires_at: Instant,
    revoked: bool,
    single_use: bool,
    used: bool,
    read_only: bool,
}

pub struct DaemonState {
    pub config: RemoteConfig,
    pub profile: String,
    pub rpc: Arc<dyn RpcHandler>,
    pub events: Arc<EventStreamRing>,
    pub managed_agents: Arc<ManagedAgentSupervisor>,
    security_policy: std::sync::RwLock<DaemonSecurityPolicy>,
    read_only_peers: std::sync::RwLock<HashSet<String>>,
    dag: Arc<std::sync::RwLock<Option<Arc<OrchestrationDAG>>>>,
    shutting_down: AtomicBool,
    shutdown_tx: watch::Sender<bool>,
    tokens: Mutex<HashMap<String, TokenRecord>>,
    peers: Mutex<HashMap<String, ConnectedPeerInfo>>,
    last_activity: Mutex<Instant>,
}

impl DaemonState {
    pub fn new(config: RemoteConfig, profile: impl Into<String>, rpc: Arc<dyn RpcHandler>) -> Self {
        let generation = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_secs());
        let (shutdown_tx, _) = watch::channel(false);
        let events = Arc::new(EventStreamRing::new(
            generation,
            DEFAULT_EVENT_RING_CAPACITY,
        ));
        let managed_agents = Arc::new(ManagedAgentSupervisor::new());
        let dag: Arc<std::sync::RwLock<Option<Arc<OrchestrationDAG>>>> =
            Arc::new(std::sync::RwLock::new(None));
        let dispatches_for_agents: Arc<std::sync::Mutex<HashMap<String, String>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let events_for_agents = Arc::clone(&events);
        let dag_for_agents = Arc::clone(&dag);
        managed_agents.set_transition_listener(Arc::new(move |tr: AgentStateTransition| {
            emit_agent_lifecycle_events(&events_for_agents, &tr);
            sync_agent_transition_to_dag(&dag_for_agents, &dispatches_for_agents, &tr);
        }));
        Self {
            config,
            profile: profile.into(),
            rpc,
            events,
            managed_agents,
            security_policy: std::sync::RwLock::new(DaemonSecurityPolicy::default()),
            read_only_peers: std::sync::RwLock::new(HashSet::new()),
            dag,
            shutting_down: AtomicBool::new(false),
            shutdown_tx,
            tokens: Mutex::new(HashMap::new()),
            peers: Mutex::new(HashMap::new()),
            last_activity: Mutex::new(Instant::now()),
        }
    }

    /// Configures the runtime security policy enforced on daemon RPCs.
    pub fn set_security_policy(&self, policy: DaemonSecurityPolicy) {
        if let Ok(mut guard) = self.security_policy.write() {
            *guard = policy;
        }
    }

    /// Returns a snapshot of the active daemon security policy.
    pub fn security_policy(&self) -> DaemonSecurityPolicy {
        self.security_policy
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Marks or clears `peer_id` as a read-only remote client restricted to read-only RPCs.
    pub fn set_peer_read_only(&self, peer_id: &str, read_only: bool) {
        if let Ok(mut guard) = self.read_only_peers.write() {
            if read_only {
                guard.insert(peer_id.to_string());
            } else {
                guard.remove(peer_id);
            }
        }
    }

    /// Returns `true` when `peer_id` is restricted to read-only RPCs.
    pub fn is_peer_read_only(&self, peer_id: &str) -> bool {
        self.read_only_peers
            .read()
            .map(|g| g.contains(peer_id))
            .unwrap_or(true)
    }

    /// Attaches a SQLite WAL [`OrchestrationDAG`] so managed agents linked via `dag_node_id`
    /// automatically start and settle DAG dispatches on lifecycle transitions.
    pub fn attach_dag(&self, dag: Arc<OrchestrationDAG>) {
        if let Ok(mut guard) = self.dag.write() {
            *guard = Some(dag);
        }
    }

    pub fn managed_agents(&self) -> Arc<ManagedAgentSupervisor> {
        Arc::clone(&self.managed_agents)
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub async fn touch_activity(&self) {
        *self.last_activity.lock().await = Instant::now();
    }

    /// Evaluates whether the daemon has exceeded `remote.idle_hibernation_minutes` with zero
    /// active peers and zero active running managed agents.
    pub async fn idle_hibernation_ready(&self) -> bool {
        if self.config.idle_hibernation_minutes == 0 {
            return false;
        }
        let peer_count = self.peers.lock().await.len();
        if peer_count > 0 {
            return false;
        }
        if self.managed_agents.active_agent_count() > 0 {
            return false;
        }
        let elapsed = self.last_activity.lock().await.elapsed();
        elapsed >= Duration::from_secs(self.config.idle_hibernation_minutes.saturating_mul(60))
    }

    pub async fn connected_peers(&self) -> Vec<ConnectedPeerInfo> {
        self.peers.lock().await.values().cloned().collect()
    }

    async fn register_peer(&self, session_id: &str, remote: SocketAddr) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        self.peers.lock().await.insert(
            session_id.to_string(),
            ConnectedPeerInfo {
                session_id: session_id.to_string(),
                remote_addr: remote.to_string(),
                connected_ms: now,
                last_activity_ms: now,
            },
        );
        self.touch_activity().await;
        self.events.publish(
            "peer.connected",
            json!({"session_id": session_id, "remote": remote.to_string()}),
        );
    }

    async fn touch_peer(&self, session_id: &str) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if let Some(p) = self.peers.lock().await.get_mut(session_id) {
            p.last_activity_ms = now;
        }
        self.touch_activity().await;
    }

    async fn unregister_peer(&self, session_id: &str) {
        self.peers.lock().await.remove(session_id);
        self.set_peer_read_only(session_id, false);
        self.events
            .publish("peer.disconnected", json!({"session_id": session_id}));
    }

    fn prune_tokens(map: &mut HashMap<String, TokenRecord>) {
        let now = Instant::now();
        map.retain(|_, rec| !rec.revoked && !(rec.single_use && rec.used) && now <= rec.expires_at);
    }

    pub async fn issue_pairing_token(&self, ttl_s: Option<u64>) -> String {
        let tok = format!("pair_{}", Uuid::new_v4().simple());
        let ttl = ttl_s.unwrap_or(self.config.pairing_token_ttl_s.max(5));
        let mut map = self.tokens.lock().await;
        Self::prune_tokens(&mut map);
        let expires_at = Instant::now()
            .checked_add(Duration::from_secs(ttl))
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        map.insert(
            tok.clone(),
            TokenRecord {
                expires_at,
                revoked: false,
                single_use: false,
                used: false,
                read_only: false,
            },
        );
        tok
    }

    /// Issues a revocable read-only remote token restricted to [`RpcAccessClass::ReadOnly`] RPCs.
    pub async fn issue_read_only_token(&self, ttl_s: Option<u64>) -> String {
        let tok = format!("ro_{}", Uuid::new_v4().simple());
        let ttl = ttl_s.unwrap_or(self.config.pairing_token_ttl_s.max(5));
        let mut map = self.tokens.lock().await;
        Self::prune_tokens(&mut map);
        let expires_at = Instant::now()
            .checked_add(Duration::from_secs(ttl))
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        map.insert(
            tok.clone(),
            TokenRecord {
                expires_at,
                revoked: false,
                single_use: false,
                used: false,
                read_only: true,
            },
        );
        tok
    }

    pub async fn issue_peer_ticket(&self, ttl_s: Option<u64>) -> String {
        let tok = format!("ticket_{}", Uuid::new_v4().simple());
        let max_ttl = self.config.peer_ticket_ttl_s.max(300);
        let ttl = ttl_s
            .unwrap_or(self.config.peer_ticket_ttl_s.max(2))
            .clamp(1, max_ttl);
        let mut map = self.tokens.lock().await;
        Self::prune_tokens(&mut map);
        if map.len() >= 1024 {
            // Evict oldest expiring single-use ticket ONLY (never evict multi-use pairing tokens!)
            if let Some(oldest_k) = map
                .iter()
                .filter(|(_, r)| r.single_use)
                .min_by_key(|(_, r)| r.expires_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_k);
            }
        }
        let expires_at = Instant::now()
            .checked_add(Duration::from_secs(ttl))
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(300));
        map.insert(
            tok.clone(),
            TokenRecord {
                expires_at,
                revoked: false,
                single_use: true,
                used: false,
                read_only: false,
            },
        );
        tok
    }

    pub async fn revoke_token(&self, token: &str) -> bool {
        let mut map = self.tokens.lock().await;
        if let Some(rec) = map.get_mut(token) {
            rec.revoked = true;
            true
        } else {
            false
        }
    }

    pub async fn verify_and_consume_token(&self, token: &str) -> bool {
        self.verify_and_consume_token_access(token).await.is_some()
    }

    async fn verify_and_consume_token_access(&self, token: &str) -> Option<bool> {
        let mut map = self.tokens.lock().await;
        let rec = map.get_mut(token)?;
        if rec.revoked || Instant::now() > rec.expires_at {
            return None;
        }
        if rec.single_use {
            if rec.used {
                return None;
            }
            rec.used = true;
        }
        Some(rec.read_only)
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send_replace(true);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }
}

pub struct RunningDaemon {
    pub addr: SocketAddr,
    pub state: Arc<DaemonState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
    unix_socket_path: Option<PathBuf>,
    unix_join_handle: Option<tokio::task::JoinHandle<()>>,
    socket_cleaned: bool,
}

/// Alias matching the daemon's architectural name (`ArahDaemon`).
pub type ArahDaemon = RunningDaemon;

impl RunningDaemon {
    pub fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.addr)
    }

    pub fn http_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn managed_agents(&self) -> Arc<ManagedAgentSupervisor> {
        Arc::clone(&self.state.managed_agents)
    }

    pub fn unix_socket_path(&self) -> Option<PathBuf> {
        self.unix_socket_path.clone()
    }

    pub async fn stop(mut self) {
        self.state.begin_shutdown();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.await;
        }
        if let Some(uh) = self.unix_join_handle.take() {
            let _ = uh.await;
        }
        self.state.managed_agents.stop_all().await;
        if let Some(ref path) = self.unix_socket_path {
            cleanup_unix_socket(path);
        }
        self.socket_cleaned = true;
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        self.state.begin_shutdown();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(jh) = self.join_handle.take() {
            jh.abort();
        }
        if let Some(uh) = self.unix_join_handle.take() {
            uh.abort();
        }
        if !self.socket_cleaned
            && let Some(ref path) = self.unix_socket_path
        {
            cleanup_unix_socket(path);
            self.socket_cleaned = true;
        }
    }
}

fn emit_agent_lifecycle_events(events: &EventStreamRing, tr: &AgentStateTransition) {
    let payload = serde_json::to_value(tr).unwrap_or_else(|_| {
        json!({
            "agent_id": tr.agent_id,
            "name": tr.name,
            "kind": tr.kind,
            "previous_state": tr.previous_state,
            "state": tr.state,
            "state_change_seq": tr.state_change_seq,
            "exit_code": tr.exit_code,
            "reason": tr.reason,
        })
    });
    events.publish("agent.status_changed", payload.clone());
    if tr.state == AgentLifecycleState::Blocked {
        events.publish("agent.attention", payload.clone());
    }
    if tr.state == AgentLifecycleState::Done && tr.previous_state != AgentLifecycleState::Done {
        events.publish("agent.completed", payload);
    }
}

fn sync_agent_transition_to_dag(
    dag_slot: &std::sync::RwLock<Option<Arc<OrchestrationDAG>>>,
    dispatches_slot: &std::sync::Mutex<HashMap<String, String>>,
    tr: &AgentStateTransition,
) {
    let Some(node_id) = tr
        .dag_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let Some(dag) = dag_slot.read().ok().and_then(|g| g.clone()) else {
        return;
    };

    if tr.reason == "started" {
        if let Ok(rec) = dag.start_dispatch(node_id, &tr.agent_id)
            && let Ok(mut map) = dispatches_slot.lock()
        {
            map.insert(tr.agent_id.clone(), rec.dispatch_id);
        }
        return;
    }

    if tr.state == AgentLifecycleState::Done && tr.previous_state != AgentLifecycleState::Done {
        let dispatch_id = dispatches_slot
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&tr.agent_id));
        if let Some(did) = dispatch_id {
            let note = format!(
                "managed agent {} ({}) completed ({})",
                tr.name, tr.agent_id, tr.reason
            );
            let _ = dag.settle_dispatch(&did, DispatchStatus::Settled, Some(0), Some(&note));
        }
        return;
    }

    if tr.reason == "stopped" {
        let dispatch_id = dispatches_slot
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&tr.agent_id));
        if let Some(did) = dispatch_id {
            let note = format!("managed agent {} ({}) stopped", tr.name, tr.agent_id);
            let _ = dag.settle_dispatch(&did, DispatchStatus::Destroyed, None, Some(&note));
        }
        return;
    }

    if tr.reason == "process_exited" && tr.state != AgentLifecycleState::Done {
        let dispatch_id = dispatches_slot
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&tr.agent_id));
        if let Some(did) = dispatch_id {
            if tr.exit_code == Some(0) {
                let note = format!(
                    "managed agent {} ({}) exited cleanly (exit_code=0)",
                    tr.name, tr.agent_id
                );
                let _ = dag.settle_dispatch(&did, DispatchStatus::Settled, Some(0), Some(&note));
            } else {
                let note = format!(
                    "managed agent {} ({}) exited with failure (exit_code={:?})",
                    tr.name, tr.agent_id, tr.exit_code
                );
                let _ = dag.settle_dispatch(&did, DispatchStatus::Ended, tr.exit_code, Some(&note));
            }
        }
    }
}

/// Maximum safe Unix domain socket path length in bytes (`sun_path` is 104 bytes on macOS,
/// 108 bytes on Linux, including the trailing NUL terminator).
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = 103;
/// Conservative byte overhead appended to `parent` by zero-TOCTOU staging (`/.as_XXXXXXXX/s`).
const UNIX_SOCKET_STAGING_OVERHEAD_BYTES: usize = 16;

/// Returns `true` iff both `path` and its zero-TOCTOU sibling staging socket
/// (`<parent>/.as_XXXXXXXX/s`) fit within the 103-byte Unix `sun_path` limit (104 with NUL).
pub fn unix_socket_staging_fits(path: &Path) -> bool {
    let path_bytes = path.as_os_str().as_encoded_bytes().len();
    if path_bytes == 0 || path_bytes > MAX_UNIX_SOCKET_PATH_BYTES {
        return false;
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent_bytes = parent.as_os_str().as_encoded_bytes().len();
    parent_bytes.saturating_add(UNIX_SOCKET_STAGING_OVERHEAD_BYTES) <= MAX_UNIX_SOCKET_PATH_BYTES
}

fn sha256_short_12(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(12);
    for &b in &digest[..6] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Resolves the canonical default local Unix-socket path for `workspace`, relocating to a
/// deterministic short hashed path (`ag-<12hex>.sock`) whenever `<workspace>/.arah-agent/arah.sock`
/// or its zero-TOCTOU staging socket would exceed the macOS 104-byte `sun_path` limit.
pub fn resolve_default_unix_socket_path(workspace: &Path) -> PathBuf {
    let candidate = workspace.join(".arah-agent").join("arah.sock");
    if unix_socket_staging_fits(&candidate) {
        return candidate;
    }
    let canonical = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let short = sha256_short_12(canonical.as_os_str().as_encoded_bytes());
    let sock_name = format!("ag-{short}.sock");

    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed).join(&sock_name);
            if unix_socket_staging_fits(&p) {
                return p;
            }
        }
    }

    let tmp_p = std::env::temp_dir().join(&sock_name);
    if unix_socket_staging_fits(&tmp_p) {
        return tmp_p;
    }

    #[cfg(unix)]
    {
        let unix_tmp = PathBuf::from("/tmp").join(&sock_name);
        if unix_socket_staging_fits(&unix_tmp) {
            return unix_tmp;
        }
    }

    tmp_p
}

#[cfg(unix)]
fn cleanup_unix_socket(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_socket()
    {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(not(unix))]
fn cleanup_unix_socket(_path: &Path) {}

#[cfg(unix)]
fn bind_owner_only_unix_socket(path: &Path) -> Result<(UnixListener, u32)> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let stage_id = Uuid::new_v4().simple().to_string();
    let stage_dir = parent.join(format!(".as_{}", &stage_id[..8]));
    let stage_sock = stage_dir.join("s");
    let path_len = path.as_os_str().as_encoded_bytes().len();
    let stage_sock_len = stage_sock.as_os_str().as_encoded_bytes().len();
    if path_len > MAX_UNIX_SOCKET_PATH_BYTES || stage_sock_len > MAX_UNIX_SOCKET_PATH_BYTES {
        return Err(ArahError::Remote(format!(
            "unix socket path '{}' ({path_len} bytes) or staging path '{}' ({stage_sock_len} bytes) exceeds the {MAX_UNIX_SOCKET_PATH_BYTES}-byte Unix sun_path limit (104 bytes including NUL on macOS); pass a shorter --unix-socket path",
            path.display(),
            stage_sock.display(),
        )));
    }
    if parent != Path::new(".") {
        std::fs::create_dir_all(parent).map_err(|e| {
            ArahError::Remote(format!(
                "failed to create parent directory for unix socket '{}': {e}",
                path.display()
            ))
        })?;
    }

    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(ArahError::Security(format!(
                    "refusing to overwrite non-socket path '{}' when binding unix_socket",
                    path.display()
                )));
            }
            // Refuse to steal an active or inaccessible socket; treat ONLY ConnectionRefused/NotFound as stale.
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => {
                    return Err(ArahError::Remote(format!(
                        "unix socket '{}' is already active",
                        path.display()
                    )));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    // Stale socket: atomic rename below will replace it without an unlinked gap.
                }
                Err(err) => {
                    return Err(ArahError::Security(format!(
                        "refusing to replace unix socket '{}' ({}): {err}",
                        path.display(),
                        err.kind()
                    )));
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(ArahError::Remote(format!(
                "failed to inspect unix socket path '{}': {err}",
                path.display()
            )));
        }
    }

    // Zero-TOCTOU bind: create 0o700 sibling staging dir, bind + chmod 0o600 inside it,
    // atomically rename onto `path`, then remove the empty staging dir.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&stage_dir)
        .map_err(|e| {
            ArahError::Security(format!(
                "failed to create 0o700 staging directory '{}' for unix socket: {e}",
                stage_dir.display()
            ))
        })?;

    let listener = match UnixListener::bind(&stage_sock) {
        Ok(l) => l,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return Err(ArahError::Remote(format!(
                "failed to bind staged unix socket '{}': {e}",
                stage_sock.display()
            )));
        }
    };

    if let Err(err) = std::fs::set_permissions(&stage_sock, std::fs::Permissions::from_mode(0o600))
    {
        drop(listener);
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err(ArahError::Security(format!(
            "failed to set 0o600 permissions on unix socket '{}': {err}",
            stage_sock.display()
        )));
    }

    if let Err(err) = std::fs::rename(&stage_sock, path) {
        drop(listener);
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err(ArahError::Remote(format!(
            "failed to atomically install unix socket '{}': {err}",
            path.display()
        )));
    }
    let _ = std::fs::remove_dir(&stage_dir);

    let owner_uid = std::fs::symlink_metadata(path)
        .map_err(|e| {
            let _ = std::fs::remove_file(path);
            ArahError::Security(format!(
                "failed to inspect owner uid on unix socket '{}': {e}",
                path.display()
            ))
        })?
        .uid();

    Ok((listener, owner_uid))
}

/// Starts the Axum HTTP + WebSocket remote daemon (bind `port = 0` for OS-assigned test port),
/// plus an owner-only (`0o600`) local Unix-socket JSON-line RPC listener when `config.unix_socket`
/// is non-empty on Unix platforms.
pub async fn start_daemon(
    config: RemoteConfig,
    profile: impl Into<String>,
    rpc: Arc<dyn RpcHandler>,
) -> Result<RunningDaemon> {
    start_daemon_with_options(config, profile, rpc, DaemonSecurityPolicy::default(), None).await
}

/// Starts the remote daemon with `security_policy` and optional `dag` applied to [`DaemonState`]
/// BEFORE binding either the TCP/WS or local Unix-socket listener (zero startup policy/DAG race).
pub async fn start_daemon_with_options(
    config: RemoteConfig,
    profile: impl Into<String>,
    rpc: Arc<dyn RpcHandler>,
    security_policy: DaemonSecurityPolicy,
    dag: Option<Arc<OrchestrationDAG>>,
) -> Result<RunningDaemon> {
    let parsed: SocketAddr = if let Ok(ip) = config
        .host
        .trim()
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
    {
        SocketAddr::new(ip, config.port)
    } else {
        let bind_addr = format!("{}:{}", config.host, config.port);
        bind_addr
            .parse()
            .map_err(|e| ArahError::Remote(format!("invalid bind address '{bind_addr}': {e}")))?
    };
    if !config.allow_public && !is_private_ip(parsed.ip()) {
        return Err(ArahError::Security(format!(
            "refusing to bind public IP {} with remote.allow_public=false",
            parsed.ip()
        )));
    }

    let unix_socket_cfg = config.unix_socket.trim().to_string();
    let unix_disabled = unix_socket_cfg.is_empty()
        || unix_socket_cfg.eq_ignore_ascii_case("none")
        || unix_socket_cfg.eq_ignore_ascii_case("off");
    #[cfg(not(unix))]
    if !unix_disabled {
        return Err(ArahError::Remote(
            "remote.unix_socket is only supported on Unix platforms".into(),
        ));
    }

    let state = Arc::new(DaemonState::new(config, profile, rpc));
    state.set_security_policy(security_policy);
    if let Some(d) = dag {
        state.attach_dag(d);
    }

    #[cfg(unix)]
    let (unix_socket_path, unix_listener) = if !unix_disabled {
        let path = PathBuf::from(&unix_socket_cfg);
        let (ul, owner_uid) = bind_owner_only_unix_socket(&path)?;
        state.managed_agents.set_socket_path(Some(path.clone()));
        (Some(path), Some((ul, owner_uid)))
    } else {
        (None, None)
    };
    #[cfg(not(unix))]
    let unix_socket_path: Option<PathBuf> = None;

    let listener = match TcpListener::bind(parsed).await {
        Ok(l) => l,
        Err(e) => {
            if let Some(ref p) = unix_socket_path {
                cleanup_unix_socket(p);
            }
            return Err(ArahError::Remote(format!("failed to bind {parsed}: {e}")));
        }
    };
    let actual_addr = listener.local_addr()?;

    let app = Router::new()
        .route("/", get(handle_index))
        .route("/app.css", get(handle_css))
        .route("/app.js", get(handle_js))
        .route("/health", get(handle_health))
        .route("/ws", get(handle_ws_upgrade))
        .with_state(Arc::clone(&state));

    let (tx, rx) = oneshot::channel::<()>();
    let serve_state = Arc::clone(&state);
    let join_handle = tokio::spawn(async move {
        let svc = app.into_make_service_with_connect_info::<SocketAddr>();
        let _ = axum::serve(listener, svc)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
                serve_state.begin_shutdown();
            })
            .await;
    });

    #[cfg(unix)]
    let unix_join_handle = unix_listener.map(|(ul, owner_uid)| {
        let unix_state = Arc::clone(&state);
        tokio::spawn(async move {
            serve_unix_listener(ul, owner_uid, unix_state).await;
        })
    });
    #[cfg(not(unix))]
    let unix_join_handle: Option<tokio::task::JoinHandle<()>> = None;

    Ok(RunningDaemon {
        addr: actual_addr,
        state,
        shutdown_tx: Some(tx),
        join_handle: Some(join_handle),
        unix_socket_path,
        unix_join_handle,
        socket_cleaned: false,
    })
}

fn check_admission(state: &DaemonState, remote: SocketAddr) -> std::result::Result<(), StatusCode> {
    if state.is_shutting_down() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if !state.config.allow_public && !is_private_ip(remote.ip()) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

async fn handle_index(
    State(state): State<Arc<DaemonState>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    if let Err(code) = check_admission(&state, remote) {
        return code.into_response();
    }
    if !state.config.enable_web_ui {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        [
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; connect-src 'self' ws: wss:; script-src 'self'; style-src 'self'; img-src 'self' data:; frame-ancestors 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Html(WEB_CONSOLE_HTML),
    )
        .into_response()
}

async fn handle_css(
    State(state): State<Arc<DaemonState>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    if let Err(code) = check_admission(&state, remote) {
        return code.into_response();
    }
    if !state.config.enable_web_ui {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        WEB_CONSOLE_CSS,
    )
        .into_response()
}

async fn handle_js(
    State(state): State<Arc<DaemonState>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    if let Err(code) = check_admission(&state, remote) {
        return code.into_response();
    }
    if !state.config.enable_web_ui {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        WEB_CONSOLE_JS,
    )
        .into_response()
}

async fn handle_health(
    State(state): State<Arc<DaemonState>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    if let Err(code) = check_admission(&state, remote) {
        return (
            code,
            Json(json!({"ok": false, "shutting_down": state.is_shutting_down()})),
        )
            .into_response();
    }
    let connected_peers = state.connected_peers().await.len();
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "profile": state.profile,
            "require_e2ee": state.config.require_e2ee,
            "protocol": E2EE_PROTOCOL_VERSION,
            "shutting_down": state.is_shutting_down(),
            "connected_peers": connected_peers,
            "event_generation": state.events.generation(),
            "idle_hibernation_minutes": state.config.idle_hibernation_minutes,
        })),
    )
        .into_response()
}

fn check_ws_origin(headers: &HeaderMap, allow_public: bool) -> std::result::Result<(), StatusCode> {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        return Ok(());
    };
    let Ok(origin) = origin_val.to_str() else {
        return Err(StatusCode::FORBIDDEN);
    };
    let trimmed = origin.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return Err(StatusCode::FORBIDDEN);
    }
    if allow_public {
        return Ok(());
    }
    let Some(host_val) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return Err(StatusCode::FORBIDDEN);
    };
    let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return Err(StatusCode::FORBIDDEN);
    };
    // RFC 6454 Origin has NO path, query, fragment, or userinfo!
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let origin_host_port = rest;
    if origin_host_port.eq_ignore_ascii_case(host_val.trim()) {
        return Ok(());
    }
    fn split_hp(hp: &str) -> Option<(&str, Option<&str>)> {
        if let Some(rest) = hp.strip_prefix('[') {
            let end = rest.find(']')?;
            let h = &rest[..end];
            let tail = &rest[end + 1..];
            if tail.is_empty() {
                return Some((h, None));
            }
            let port = tail.strip_prefix(':')?;
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            return Some((h, Some(port)));
        }
        match hp.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                Some((h, Some(p)))
            }
            Some(_) => None,
            None => Some((hp, None)),
        }
    }
    let is_loopback_host =
        |h: &str| h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1";
    let (Some((oh, op)), Some((hh, hp))) = (split_hp(origin_host_port), split_hp(host_val.trim()))
    else {
        return Err(StatusCode::FORBIDDEN);
    };
    if is_loopback_host(oh) && is_loopback_host(hh) && op == hp {
        return Ok(());
    }
    Err(StatusCode::FORBIDDEN)
}

async fn handle_ws_upgrade(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<DaemonState>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    if let Err(code) = check_admission(&state, remote) {
        return code.into_response();
    }
    if let Err(code) = check_ws_origin(&headers, state.config.allow_public) {
        return code.into_response();
    }
    ws.max_message_size(2 * 1024 * 1024)
        .max_frame_size(1024 * 1024)
        .on_upgrade(move |socket| serve_ws_session(socket, state, remote))
}

struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl AbortOnDrop {
    fn new(handle: tokio::task::AbortHandle) -> Self {
        Self(Some(handle))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    while !*shutdown_rx.borrow() {
        if shutdown_rx.changed().await.is_err() {
            break;
        }
    }
}

async fn serve_ws_session(socket: WebSocket, state: Arc<DaemonState>, remote: SocketAddr) {
    let (mut sender, mut receiver) = socket.split();

    // First frame MUST be ClientHello within 10s (blocks slowloris idle sockets)!
    let first_msg = match tokio::time::timeout(Duration::from_secs(10), receiver.next()).await {
        Ok(Some(Ok(m))) => m,
        _ => return,
    };
    let Message::Text(first_text) = first_msg else {
        let _ = sender
            .send(Message::Text(
                json!({"ok": false, "error": "expected E2EE ClientHello text frame"})
                    .to_string()
                    .into(),
            ))
            .await;
        return;
    };

    let hello: ClientHello = match serde_json::from_str(&first_text) {
        Ok(h) => h,
        Err(_) => {
            let _ = sender
                .send(Message::Text(
                    json!({"ok": false, "error": "plaintext RPC rejected: arah-e2ee-v2 handshake required"}).to_string().into(),
                ))
                .await;
            return;
        }
    };

    if hello.protocol != E2EE_PROTOCOL_VERSION {
        let _ = sender
            .send(Message::Text(
                json!({"ok": false, "error": format!("protocol mismatch: expected {E2EE_PROTOCOL_VERSION}")}).to_string().into(),
            ))
            .await;
        return;
    }

    let Some(token_read_only) = state
        .verify_and_consume_token_access(&hello.auth_token)
        .await
    else {
        let _ = sender
            .send(Message::Text(
                json!({"ok": false, "error": "unauthorized: invalid, expired, revoked, or already-used token"}).to_string().into(),
            ))
            .await;
        return;
    };

    let client_pub = match decode_pub_b64(&hello.client_pub_b64) {
        Ok(k) => k,
        Err(e) => {
            let _ = sender
                .send(Message::Text(
                    json!({"ok": false, "error": e.to_string()})
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
    };

    let server_keys = EphemeralKeypair::generate();
    let server_pub_b64 = server_keys.public_b64();
    let session_id = format!("ws_{}", Uuid::new_v4().simple());

    let channel = match E2eeChannel::establish(
        E2eeRole::Server,
        server_keys,
        client_pub,
        session_id.clone(),
    ) {
        Ok(ch) => ch,
        Err(e) => {
            let _ = sender
                .send(Message::Text(
                    json!({"ok": false, "error": e.to_string()})
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
    };

    let server_hello = ServerHello {
        protocol: E2EE_PROTOCOL_VERSION.to_string(),
        server_pub_b64,
        session_id: session_id.clone(),
    };
    if sender
        .send(Message::Text(
            serde_json::to_string(&server_hello)
                .unwrap_or_default()
                .into(),
        ))
        .await
        .is_err()
    {
        return;
    }

    if token_read_only {
        state.set_peer_read_only(&session_id, true);
    }
    state.register_peer(&session_id, remote).await;

    // Split E2EE channel into independent send & receive halves so long-running RPCs
    // (like `run_prompt`) run concurrently alongside `decide_gate`, `cancel_turn`, `workspace_diff`,
    // and live `subscribe_events` push while keeping `send_seq` strictly monotonic!
    let (mut e2ee_tx, mut e2ee_rx) = channel.split();
    enum OutFrame {
        Encrypted(Value),
        Pong(axum::body::Bytes),
        Close,
    }
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<OutFrame>(256);
    let mut writer_handle = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            match frame {
                OutFrame::Encrypted(payload) => {
                    let Ok(enc) = e2ee_tx.encrypt_json(&payload) else {
                        break;
                    };
                    let Ok(wire) = serde_json::to_string(&enc) else {
                        break;
                    };
                    if sender.send(Message::Text(wire.into())).await.is_err() {
                        break;
                    }
                }
                OutFrame::Pong(bytes) => {
                    if sender.send(Message::Pong(bytes)).await.is_err() {
                        break;
                    }
                }
                OutFrame::Close => {
                    let _ = sender.close().await;
                    break;
                }
            }
        }
    });
    let mut writer_guard = AbortOnDrop::new(writer_handle.abort_handle());

    let mut push_tasks = JoinSet::new();
    let mut rpc_tasks = JoinSet::new();
    let rpc_sem = Arc::new(Semaphore::new(16));
    let mut shutdown_rx = state.subscribe_shutdown();

    // Multiplexed encrypted RPC loop (wakes immediately on daemon shutdown so stop() never hangs!)
    loop {
        // Reap finished RPC tasks without blocking
        while rpc_tasks.try_join_next().is_some() {}

        let next_msg = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                let _ = out_tx.try_send(OutFrame::Close);
                break;
            }
            m = receiver.next() => m,
        };
        let Some(Ok(msg)) = next_msg else {
            break;
        };
        if state.is_shutting_down() {
            let _ = out_tx.try_send(OutFrame::Close);
            break;
        }
        state.touch_peer(&session_id).await;
        let raw_txt = match msg {
            Message::Text(t) => t,
            Message::Ping(payload) => {
                let _ = out_tx.send(OutFrame::Pong(payload)).await;
                continue;
            }
            Message::Pong(_) => continue,
            Message::Close(_) => break,
            _ => continue,
        };

        let env: EncryptedEnvelope = match serde_json::from_str(&raw_txt) {
            Ok(e) => e,
            Err(_) => {
                let _ = out_tx.try_send(OutFrame::Close);
                break;
            }
        };

        let req = match e2ee_rx.decrypt_json(&env) {
            Ok(v) => v,
            Err(_) => {
                let _ = out_tx.try_send(OutFrame::Close);
                break;
            }
        };

        let req_id = req.get("id").cloned().unwrap_or_else(|| json!(""));
        let method = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        if method == "subscribe_events" {
            if push_tasks.is_empty() {
                let mut rx = state.events.subscribe();
                let tx_ev = out_tx.clone();
                push_tasks.spawn(async move {
                    loop {
                        match rx.recv().await {
                            Ok(ev) => {
                                let frame = json!({
                                    "event": ev.topic,
                                    "generation": ev.generation,
                                    "sequence": ev.sequence,
                                    "timestamp_ms": ev.timestamp_ms,
                                    "payload": ev.payload,
                                });
                                if tx_ev.send(OutFrame::Encrypted(frame)).await.is_err() {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                let _ = tx_ev.try_send(OutFrame::Encrypted(json!({
                                    "event": "stream.lagged",
                                    "payload": {"skipped": skipped}
                                })));
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
            }
            let _ = out_tx
                .send(OutFrame::Encrypted(json!({
                    "id": req_id,
                    "ok": true,
                    "result": {"subscribed": true, "generation": state.events.generation()}
                })))
                .await;
            continue;
        }

        // Apply backpressure BEFORE spawning so a client cannot queue unbounded RPC tasks!
        let permit = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                let _ = out_tx.try_send(OutFrame::Close);
                break;
            }
            res = Arc::clone(&rpc_sem).acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => break,
            },
        };

        let state_c = Arc::clone(&state);
        let session_c = session_id.clone();
        let tx_c = out_tx.clone();
        rpc_tasks.spawn(async move {
            let _permit = permit;
            let rpc_res = dispatch_rpc_with_origin(
                &state_c,
                &session_c,
                RpcOrigin::RemoteWs,
                &method,
                params,
            )
            .await;

            let resp_payload = match rpc_res {
                Ok(result) => json!({"id": req_id, "ok": true, "result": result}),
                Err(err) => json!({"id": req_id, "ok": false, "error": err.to_string()}),
            };
            let _ = tx_c.send(OutFrame::Encrypted(resp_payload)).await;
        });
    }

    rpc_tasks.abort_all();
    push_tasks.abort_all();
    drop(out_tx);
    if tokio::time::timeout(Duration::from_secs(2), &mut writer_handle)
        .await
        .is_err()
    {
        writer_handle.abort();
    }
    writer_guard.disarm();
    state.unregister_peer(&session_id).await;
}

/// Unified RPC dispatcher shared verbatim by encrypted `arah-e2ee-v2` WebSocket clients and
/// owner-only (`0o600`) local Unix-socket JSON-line clients.
pub async fn dispatch_rpc(
    state: &Arc<DaemonState>,
    peer_id: &str,
    method: &str,
    params: Value,
) -> Result<Value> {
    let origin = if peer_id.starts_with("unix_") {
        RpcOrigin::LocalUnix
    } else {
        RpcOrigin::RemoteWs
    };
    dispatch_rpc_with_origin(state, peer_id, origin, method, params).await
}

/// Origin-aware unified RPC dispatcher enforcing [`DaemonSecurityPolicy`] on remote clients.
pub async fn dispatch_rpc_with_origin(
    state: &Arc<DaemonState>,
    peer_id: &str,
    origin: RpcOrigin,
    method: &str,
    params: Value,
) -> Result<Value> {
    let policy = state.security_policy();
    let read_only_client = origin == RpcOrigin::RemoteWs && state.is_peer_read_only(peer_id);
    policy.authorize_rpc(origin, read_only_client, method, &params)?;

    match method {
        "poll_events" => {
            let since: Option<EventCursor> = params
                .get("cursor")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(100);
            let batch = state.events.replay_since(since.as_ref(), limit);
            serde_json::to_value(batch).map_err(ArahError::from)
        }
        "list_peers" => {
            let peers = state.connected_peers().await;
            serde_json::to_value(peers).map_err(ArahError::from)
        }
        "issue_peer_ticket" => {
            let ttl_s = params.get("ttl_s").and_then(Value::as_u64);
            let ticket = state.issue_peer_ticket(ttl_s).await;
            Ok(json!({"ticket": ticket}))
        }
        "agent.list" => {
            let dag_filter = params
                .get("dag_node_id")
                .or_else(|| params.get("dag_node"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut agents = state.managed_agents.list_agents().await;
            if let Some(node_id) = dag_filter {
                agents.retain(|a| a.dag_node_id.as_deref() == Some(node_id));
            }
            Ok(json!({"agents": agents}))
        }
        "agent.get" => {
            let target = extract_agent_target(&params, "agent.get")?;
            let info = state.managed_agents.get_agent(target).await?;
            serde_json::to_value(info).map_err(ArahError::from)
        }
        "agent.start" => {
            let policy = state.security_policy();
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| ArahError::Remote("agent.start requires 'name'".into()))?;
            let kind = params
                .get("kind")
                .or_else(|| params.get("harness"))
                .or_else(|| params.get("harness_kind"))
                .and_then(Value::as_str)
                .unwrap_or("arah-agent");
            let mut cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_default();
            let custom_cmd = parse_string_vec(&params, &["custom_cmd", "command", "cmd"]);

            if let Some(ref cmd) = custom_cmd {
                if !policy.allow_shell_tool {
                    return Err(ArahError::Security(
                        "agent.start custom_cmd rejected: allow_shell_tool=false".into(),
                    ));
                }
                if origin == RpcOrigin::RemoteWs && !policy.allow_remote_custom_cmd {
                    return Err(ArahError::Security(
                        "agent.start custom_cmd rejected over remote WebSocket (allow_remote_custom_cmd=false)".into(),
                    ));
                }
                let joined_lower = cmd.join(" ").to_ascii_lowercase();
                for pat in &policy.blocked_shell_patterns {
                    let trimmed = pat.trim();
                    if !trimmed.is_empty() && joined_lower.contains(&trimmed.to_ascii_lowercase()) {
                        return Err(ArahError::Security(format!(
                            "agent.start custom_cmd matches blocked shell pattern '{trimmed}'"
                        )));
                    }
                }
            }

            if origin == RpcOrigin::RemoteWs
                && let Some(ref root) = policy.workspace_root
            {
                let canonical_root = std::fs::canonicalize(root).map_err(|e| {
                    ArahError::Security(format!(
                        "agent.start workspace_root '{}' could not be resolved: {e}",
                        root.display()
                    ))
                })?;
                let candidate = if cwd.as_os_str().is_empty() {
                    canonical_root.clone()
                } else if cwd.is_relative() {
                    canonical_root.join(&cwd)
                } else {
                    cwd.clone()
                };
                let canonical_cwd = std::fs::canonicalize(&candidate).map_err(|e| {
                    ArahError::Security(format!(
                        "agent.start cwd '{}' could not be resolved inside workspace_root: {e}",
                        candidate.display()
                    ))
                })?;
                if !canonical_cwd.starts_with(&canonical_root) {
                    return Err(ArahError::Security(format!(
                        "agent.start cwd '{}' escapes workspace_root '{}'",
                        canonical_cwd.display(),
                        canonical_root.display()
                    )));
                }
                cwd = canonical_cwd;
            }

            let dag_node_id = params
                .get("dag_node_id")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let info = state
                .managed_agents
                .start_agent(name, kind, cwd, custom_cmd, dag_node_id)
                .await?;
            serde_json::to_value(info).map_err(ArahError::from)
        }
        "agent.prompt" => {
            let target = extract_agent_target(&params, "agent.prompt")?;
            let text = params
                .get("text")
                .or_else(|| params.get("prompt"))
                .or_else(|| params.get("message"))
                .and_then(Value::as_str)
                .ok_or_else(|| ArahError::Remote("agent.prompt requires 'text'".into()))?;
            let wait = params.get("wait").and_then(Value::as_bool).unwrap_or(false);
            let timeout_ms = params.get("timeout_ms").and_then(Value::as_u64);
            let stall_timeout_ms = params.get("stall_timeout_ms").and_then(Value::as_u64);
            let res = state
                .managed_agents
                .prompt_agent_with_stall_timeout(target, text, wait, timeout_ms, stall_timeout_ms)
                .await?;
            serde_json::to_value(res).map_err(ArahError::from)
        }
        "agent.wait" => {
            let target = extract_agent_target(&params, "agent.wait")?;
            let mut until_states = Vec::new();
            if let Some(val) = params
                .get("until_states")
                .or_else(|| params.get("states"))
                .or_else(|| params.get("until"))
            {
                match val {
                    Value::Array(arr) => {
                        for item in arr {
                            let raw = item.as_str().ok_or_else(|| {
                                ArahError::Remote(
                                    "agent.wait 'until_states' entries must be strings".into(),
                                )
                            })?;
                            let st = AgentLifecycleState::parse_str(raw).ok_or_else(|| {
                                ArahError::Remote(format!(
                                    "agent.wait unknown lifecycle state '{raw}'"
                                ))
                            })?;
                            until_states.push(st);
                        }
                    }
                    Value::String(raw_csv) => {
                        for raw in raw_csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                            let st = AgentLifecycleState::parse_str(raw).ok_or_else(|| {
                                ArahError::Remote(format!(
                                    "agent.wait unknown lifecycle state '{raw}'"
                                ))
                            })?;
                            until_states.push(st);
                        }
                    }
                    Value::Null => {}
                    _ => {
                        return Err(ArahError::Remote(
                            "agent.wait 'until_states'/'until' must be a string or array of strings".into(),
                        ));
                    }
                }
            }
            let timeout_ms = params.get("timeout_ms").and_then(Value::as_u64);
            let info = state
                .managed_agents
                .wait_agent(target, &until_states, timeout_ms)
                .await?;
            serde_json::to_value(info).map_err(ArahError::from)
        }
        "agent.read" => {
            let target = extract_agent_target(&params, "agent.read")?;
            let limit = params
                .get("lines")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok());
            let lines = state.managed_agents.read_output(target, limit).await?;
            let text = lines.join("\n");
            Ok(json!({"target": target, "lines": lines, "text": text}))
        }
        "agent.explain" => {
            let target = extract_agent_target(&params, "agent.explain")?;
            let report = state.managed_agents.explain_agent(target).await?;
            serde_json::to_value(report).map_err(ArahError::from)
        }
        "agent.report_state" => {
            if origin != RpcOrigin::LocalUnix {
                return Err(ArahError::Security(
                    "agent.report_state is restricted to local Unix socket clients".into(),
                ));
            }
            let target = extract_agent_target(&params, "agent.report_state")?;
            let seq = params.get("seq").and_then(Value::as_u64).ok_or_else(|| {
                ArahError::Remote("agent.report_state requires integer 'seq'".into())
            })?;
            if seq == 0 || seq == u64::MAX {
                return Err(ArahError::Security(format!(
                    "agent.report_state invalid monotonic seq {seq}"
                )));
            }
            let raw_state = params.get("state").and_then(Value::as_str).ok_or_else(|| {
                ArahError::Remote("agent.report_state requires string 'state'".into())
            })?;
            let lifecycle_state = AgentLifecycleState::parse_str(raw_state).ok_or_else(|| {
                ArahError::Remote(format!(
                    "agent.report_state invalid lifecycle state '{raw_state}'"
                ))
            })?;
            let session_ref = params
                .get("session_ref")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let info = state
                .managed_agents
                .report_agent_state(target, seq, lifecycle_state, session_ref)
                .await?;
            serde_json::to_value(info).map_err(ArahError::from)
        }
        "agent.mark_seen" => {
            let target = extract_agent_target(&params, "agent.mark_seen")?;
            let info = state.managed_agents.mark_seen(target).await?;
            serde_json::to_value(info).map_err(ArahError::from)
        }
        "agent.stop" => {
            let target = extract_agent_target(&params, "agent.stop")?;
            let info = state.managed_agents.stop_agent(target).await?;
            serde_json::to_value(info).map_err(ArahError::from)
        }
        "agent.reload_manifests" => {
            let dir = params
                .get("dir")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            if origin == RpcOrigin::RemoteWs && dir.is_some() {
                return Err(ArahError::Security(
                    "agent.reload_manifests custom 'dir' is restricted to local Unix socket clients".into(),
                ));
            }
            let report = state
                .managed_agents
                .reload_manifests(dir.as_deref())
                .await?;
            serde_json::to_value(report).map_err(ArahError::from)
        }
        "refine.configure" => {
            if let Some(raw_cmds) = params.get("verifier_commands")
                && !raw_cmds.is_null()
            {
                let cmds = raw_cmds.as_array().ok_or_else(|| {
                    ArahError::Remote(
                        "refine.configure 'verifier_commands' must be an array of strings".into(),
                    )
                })?;
                if !cmds.is_empty() {
                    let policy = state.security_policy();
                    if !policy.allow_shell_tool {
                        return Err(ArahError::Security(
                            "refine.configure verifier_commands rejected: allow_shell_tool=false"
                                .into(),
                        ));
                    }
                    if origin == RpcOrigin::RemoteWs && !policy.allow_remote_custom_cmd {
                        return Err(ArahError::Security(
                            "refine.configure verifier_commands rejected over remote WebSocket (allow_remote_custom_cmd=false)".into(),
                        ));
                    }
                    for item in cmds {
                        let cmd_str = item.as_str().ok_or_else(|| {
                            ArahError::Remote(
                                "refine.configure 'verifier_commands' entries must be strings"
                                    .into(),
                            )
                        })?;
                        let cmd_lower = cmd_str.trim().to_ascii_lowercase();
                        for pat in &policy.blocked_shell_patterns {
                            let trimmed = pat.trim();
                            if !trimmed.is_empty()
                                && cmd_lower.contains(&trimmed.to_ascii_lowercase())
                            {
                                return Err(ArahError::Security(format!(
                                    "refine.configure verifier_commands matches blocked shell pattern '{trimmed}'"
                                )));
                            }
                        }
                    }
                }
            }
            let out = state
                .rpc
                .handle_rpc_with_events(method, params, Arc::clone(&state.events))
                .await;
            if out.is_ok() {
                state
                    .events
                    .publish("rpc.completed", json!({"method": method, "peer": peer_id}));
            }
            out
        }
        _ => {
            let out = state
                .rpc
                .handle_rpc_with_events(method, params, Arc::clone(&state.events))
                .await;
            if out.is_ok()
                && !matches!(
                    method,
                    "ping"
                        | "status"
                        | "swarm.status"
                        | "swarm.board"
                        | "swarm.diff"
                        | "goal.status"
                )
            {
                state
                    .events
                    .publish("rpc.completed", json!({"method": method, "peer": peer_id}));
            }
            out
        }
    }
}

fn extract_agent_target<'a>(params: &'a Value, method: &str) -> Result<&'a str> {
    params
        .get("target")
        .or_else(|| params.get("id"))
        .or_else(|| params.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ArahError::Remote(format!("{method} requires 'target'")))
}

fn parse_string_vec(params: &Value, keys: &[&str]) -> Option<Vec<String>> {
    for key in keys {
        if let Some(arr) = params.get(*key).and_then(Value::as_array) {
            let items: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .filter(|s| !s.is_empty())
                .collect();
            if !items.is_empty() {
                return Some(items);
            }
        }
    }
    None
}

#[cfg(unix)]
const MAX_UNIX_RPC_LINE_BYTES: u64 = 2 * 1024 * 1024;

#[cfg(unix)]
async fn serve_unix_listener(listener: UnixListener, owner_uid: u32, state: Arc<DaemonState>) {
    let mut shutdown_rx = state.subscribe_shutdown();
    let conn_sem = Arc::new(Semaphore::new(64));
    let mut conns = JoinSet::new();

    loop {
        while conns.try_join_next().is_some() {}

        let accepted = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            res = listener.accept() => res,
        };

        let Ok((stream, _addr)) = accepted else {
            if state.is_shutting_down() {
                break;
            }
            continue;
        };
        if state.is_shutting_down() {
            break;
        }

        // Enforce SO_PEERCRED owner-UID matching before admitting any local Unix session.
        if !stream.peer_cred().is_ok_and(|c| c.uid() == owner_uid) {
            drop(stream);
            continue;
        }

        let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
            continue;
        };
        let state_c = Arc::clone(&state);
        conns.spawn(async move {
            let _permit = permit;
            serve_unix_session(stream, state_c).await;
        });
    }

    // Give active Unix sessions up to 2s to drain cleanly on shutdown before aborting.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while conns.join_next().await.is_some() {}
    })
    .await;
    conns.abort_all();
    while conns.join_next().await.is_some() {}
}

#[cfg(unix)]
async fn read_bounded_unix_line(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    cap: u64,
) -> std::io::Result<Option<std::result::Result<String, String>>> {
    let mut buf = Vec::new();
    let n = reader.take(cap + 1).read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if n as u64 > cap {
        return Ok(Some(Err(format!(
            "JSON-RPC line exceeded {cap}-byte frame limit"
        ))));
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(Some(Ok(s))),
        Err(err) => Ok(Some(Err(format!("invalid UTF-8 JSON-RPC line: {err}")))),
    }
}

#[cfg(unix)]
async fn serve_unix_session(stream: UnixStream, state: Arc<DaemonState>) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let peer_id = format!("unix_{}", Uuid::new_v4().simple());

    enum UnixOutFrame {
        Json(Value),
        Close,
    }
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<UnixOutFrame>(256);
    let mut writer_handle = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            match frame {
                UnixOutFrame::Json(payload) => {
                    let Ok(mut line) = serde_json::to_string(&payload) else {
                        break;
                    };
                    line.push('\n');
                    if write_half.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                    if write_half.flush().await.is_err() {
                        break;
                    }
                }
                UnixOutFrame::Close => {
                    let _ = write_half.shutdown().await;
                    break;
                }
            }
        }
    });
    let mut writer_guard = AbortOnDrop::new(writer_handle.abort_handle());

    let mut push_tasks = JoinSet::new();
    let mut rpc_tasks = JoinSet::new();
    let rpc_sem = Arc::new(Semaphore::new(16));
    let mut shutdown_rx = state.subscribe_shutdown();
    let mut shutdown_triggered = false;

    loop {
        while rpc_tasks.try_join_next().is_some() {}

        let next_line = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                shutdown_triggered = true;
                let _ = out_tx.try_send(UnixOutFrame::Close);
                break;
            }
            res = read_bounded_unix_line(&mut reader, MAX_UNIX_RPC_LINE_BYTES) => res,
        };

        let line = match next_line {
            Ok(Some(Ok(s))) => s,
            Ok(Some(Err(err_msg))) => {
                let _ = out_tx
                    .send(UnixOutFrame::Json(json!({
                        "id": Value::Null,
                        "ok": false,
                        "error": err_msg,
                    })))
                    .await;
                break;
            }
            Ok(None) | Err(_) => break,
        };

        if state.is_shutting_down() {
            shutdown_triggered = true;
            let _ = out_tx.try_send(UnixOutFrame::Close);
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        state.touch_activity().await;

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let _ = out_tx
                    .send(UnixOutFrame::Json(json!({
                        "id": Value::Null,
                        "ok": false,
                        "error": format!("invalid JSON-RPC request: {err}"),
                    })))
                    .await;
                continue;
            }
        };

        let req_id = req.get("id").cloned().unwrap_or_else(|| json!(""));
        let method = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        if method == "subscribe_events" {
            if push_tasks.is_empty() {
                let mut rx = state.events.subscribe();
                let tx_ev = out_tx.clone();
                push_tasks.spawn(async move {
                    loop {
                        match rx.recv().await {
                            Ok(ev) => {
                                let frame = json!({
                                    "event": ev.topic,
                                    "generation": ev.generation,
                                    "sequence": ev.sequence,
                                    "timestamp_ms": ev.timestamp_ms,
                                    "payload": ev.payload,
                                });
                                if tx_ev.send(UnixOutFrame::Json(frame)).await.is_err() {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                let _ = tx_ev.try_send(UnixOutFrame::Json(json!({
                                    "event": "stream.lagged",
                                    "payload": {"skipped": skipped}
                                })));
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
            }
            let _ = out_tx
                .send(UnixOutFrame::Json(json!({
                    "id": req_id,
                    "ok": true,
                    "result": {"subscribed": true, "generation": state.events.generation()}
                })))
                .await;
            continue;
        }

        // Apply backpressure BEFORE spawning so local callers cannot queue unbounded RPC tasks.
        let permit = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                shutdown_triggered = true;
                let _ = out_tx.try_send(UnixOutFrame::Close);
                break;
            }
            res = Arc::clone(&rpc_sem).acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => break,
            },
        };

        let state_c = Arc::clone(&state);
        let peer_c = peer_id.clone();
        let tx_c = out_tx.clone();
        rpc_tasks.spawn(async move {
            let _permit = permit;
            let rpc_res =
                dispatch_rpc_with_origin(&state_c, &peer_c, RpcOrigin::LocalUnix, &method, params)
                    .await;
            let resp_payload = match rpc_res {
                Ok(result) => json!({"id": req_id, "ok": true, "result": result}),
                Err(err) => json!({"id": req_id, "ok": false, "error": err.to_string()}),
            };
            let _ = tx_c.send(UnixOutFrame::Json(resp_payload)).await;
        });
    }

    if shutdown_triggered {
        rpc_tasks.abort_all();
    } else {
        // Drain in-flight RPCs on half-closed Unix clients (e.g. one-shot CLI/hook invocations)
        // while still waking immediately if daemon shutdown begins.
        loop {
            let done = tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    rpc_tasks.abort_all();
                    true
                }
                next = rpc_tasks.join_next() => next.is_none(),
            };
            if done {
                break;
            }
        }
    }
    push_tasks.abort_all();
    drop(out_tx);
    if tokio::time::timeout(Duration::from_secs(2), &mut writer_handle)
        .await
        .is_err()
    {
        writer_handle.abort();
    }
    writer_guard.disarm();
}

#[cfg(all(test, unix))]
mod unix_rpc_tests {
    use super::*;

    async fn unix_rpc_call(
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
        id: &str,
        method: &str,
        params: Value,
    ) -> Value {
        let mut req = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap();
        req.push('\n');
        writer.write_all(req.as_bytes()).await.unwrap();
        writer.flush().await.unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn owner_only_unix_socket_and_agent_rpc_plane_emit_lifecycle_events() {
        let uid = Uuid::new_v4().simple().to_string();
        let sock_path = std::env::temp_dir().join(format!("arah_rpc_{}.sock", &uid[..12]));

        let cfg = RemoteConfig {
            host: "127.0.0.1".into(),
            port: 0,
            unix_socket: sock_path.display().to_string(),
            ..Default::default()
        };
        let daemon = start_daemon(
            cfg,
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            daemon.unix_socket_path().as_deref(),
            Some(sock_path.as_path())
        );

        // Enforce strict owner-only 0o600 permissions
        let meta = std::fs::symlink_metadata(&sock_path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (rh, mut wh) = stream.into_split();
        let mut reader = BufReader::new(rh);

        let pong = unix_rpc_call(&mut wh, &mut reader, "1", "ping", json!({})).await;
        assert_eq!(pong["ok"], json!(true));
        assert_eq!(pong["result"]["pong"], json!(true));

        // Start a logical managed agent over Unix RPC
        let started = unix_rpc_call(
            &mut wh,
            &mut reader,
            "2",
            "agent.start",
            json!({
                "name": "worker_a",
                "kind": "claude",
                "dag_node_id": "node_7",
            }),
        )
        .await;
        assert_eq!(started["ok"], json!(true));
        assert_eq!(started["result"]["id"], json!("ag_1"));
        assert_eq!(started["result"]["dag_node_id"], json!("node_7"));

        // List & get
        let listed = unix_rpc_call(&mut wh, &mut reader, "3", "agent.list", json!({})).await;
        assert_eq!(listed["result"]["agents"].as_array().unwrap().len(), 1);
        assert_eq!(daemon.managed_agents().list_agents().await.len(), 1);

        // Hook transitions: Idle -> Working -> Blocked -> Working -> Done
        let r1 = unix_rpc_call(
            &mut wh,
            &mut reader,
            "4",
            "agent.report_state",
            json!({"target": "worker_a", "seq": 1, "state": "working", "session_ref": "s_9"}),
        )
        .await;
        assert_eq!(r1["result"]["state"], json!("working"));

        let r2 = unix_rpc_call(
            &mut wh,
            &mut reader,
            "5",
            "agent.report_state",
            json!({"target": "worker_a", "seq": 2, "state": "blocked"}),
        )
        .await;
        assert_eq!(r2["result"]["state"], json!("blocked"));

        // Pre-flight guard rejects agent.prompt while blocked
        let blocked_prompt = unix_rpc_call(
            &mut wh,
            &mut reader,
            "6",
            "agent.prompt",
            json!({"target": "worker_a", "text": "continue", "wait": false}),
        )
        .await;
        assert_eq!(blocked_prompt["ok"], json!(false));
        assert!(
            blocked_prompt["error"]
                .as_str()
                .unwrap()
                .contains("agent_blocked")
        );

        let _ = unix_rpc_call(
            &mut wh,
            &mut reader,
            "7",
            "agent.report_state",
            json!({"target": "ag_1", "seq": 3, "state": "working"}),
        )
        .await;
        let done = unix_rpc_call(
            &mut wh,
            &mut reader,
            "8",
            "agent.report_state",
            json!({"target": "ag_1", "seq": 4, "state": "done"}),
        )
        .await;
        assert_eq!(done["result"]["state"], json!("done"));
        assert_eq!(done["result"]["unseen_done"], json!(true));

        let exp = unix_rpc_call(
            &mut wh,
            &mut reader,
            "9",
            "agent.explain",
            json!({"target": "worker_a"}),
        )
        .await;
        assert_eq!(exp["ok"], json!(true));
        assert_eq!(exp["result"]["harness_id"], json!("claude"));

        let seen = unix_rpc_call(
            &mut wh,
            &mut reader,
            "10",
            "agent.mark_seen",
            json!({"target": "worker_a"}),
        )
        .await;
        assert_eq!(seen["result"]["state"], json!("idle"));

        let reloaded = unix_rpc_call(
            &mut wh,
            &mut reader,
            "11",
            "agent.reload_manifests",
            json!({}),
        )
        .await;
        assert_eq!(reloaded["ok"], json!(true));

        // Verify EventStreamRing received status_changed, attention, and completed events
        let polled = unix_rpc_call(&mut wh, &mut reader, "12", "poll_events", json!({})).await;
        let topics: Vec<&str> = polled["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["topic"].as_str())
            .collect();
        assert!(topics.contains(&"agent.status_changed"));
        assert!(topics.contains(&"agent.attention"));
        assert!(topics.contains(&"agent.completed"));

        let stopped = unix_rpc_call(
            &mut wh,
            &mut reader,
            "13",
            "agent.stop",
            json!({"target": "worker_a"}),
        )
        .await;
        assert_eq!(stopped["result"]["stopped"], json!(true));

        drop(wh);
        drop(reader);
        daemon.stop().await;

        // Socket file cleanly removed on stop()
        assert!(!sock_path.exists());
    }

    #[tokio::test]
    async fn unix_socket_refuses_to_overwrite_non_socket_file() {
        let uid = Uuid::new_v4().simple().to_string();
        let regular_path = std::env::temp_dir().join(format!("arah_not_sock_{}.tmp", &uid[..12]));
        std::fs::write(&regular_path, b"do not clobber").unwrap();

        let cfg = RemoteConfig {
            host: "127.0.0.1".into(),
            port: 0,
            unix_socket: regular_path.display().to_string(),
            ..Default::default()
        };
        let err = start_daemon(
            cfg,
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
        )
        .await
        .err()
        .expect("should refuse regular file");
        assert!(err.to_string().contains("non-socket"));
        let _ = std::fs::remove_file(&regular_path);
    }

    #[tokio::test]
    async fn iter2_security_policy_wait_until_dag_settlement_and_idle_hibernation() {
        let uid = Uuid::new_v4().simple().to_string();
        let base_dir = std::env::temp_dir().join(format!("arah_iter2_{}", &uid[..12]));
        let ws_dir = base_dir.join("ws");
        let outside_dir = base_dir.join("outside");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let sock_path = base_dir.join("arah.sock");
        let dag_path = base_dir.join("dag.sqlite");

        let dag = Arc::new(OrchestrationDAG::open(&dag_path).unwrap());
        let run_id = dag.create_run(Some("run_iter2"), "test dag link").unwrap();
        dag.create_task(&run_id, Some("t_a"), "Stage A", "claude", &[])
            .unwrap();
        dag.create_task(
            &run_id,
            Some("t_b"),
            "Stage B",
            "codex",
            &["t_a".to_string()],
        )
        .unwrap();

        let cfg = RemoteConfig {
            host: "127.0.0.1".into(),
            port: 0,
            unix_socket: sock_path.display().to_string(),
            idle_hibernation_minutes: 1,
            ..Default::default()
        };
        let daemon = start_daemon(
            cfg,
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
        )
        .await
        .unwrap();

        daemon.state.attach_dag(Arc::clone(&dag));
        daemon.state.set_security_policy(DaemonSecurityPolicy {
            allow_shell_tool: true,
            blocked_shell_patterns: vec!["rm -rf".into()],
            workspace_root: Some(ws_dir.clone()),
            allow_remote_custom_cmd: false,
        });

        // 1. Remote WS: custom_cmd rejected by default (`allow_remote_custom_cmd=false`)
        let err_cmd = dispatch_rpc_with_origin(
            &daemon.state,
            "ws_peer_1",
            RpcOrigin::RemoteWs,
            "agent.start",
            json!({"name": "remote_cmd", "kind": "codex", "cwd": ws_dir.display().to_string(), "custom_cmd": ["sh", "-c", "echo hi"]}),
        )
        .await
        .unwrap_err();
        assert!(err_cmd.to_string().contains("allow_remote_custom_cmd"));

        // 2. Remote WS: cwd escaping workspace_root rejected
        let err_cwd = dispatch_rpc_with_origin(
            &daemon.state,
            "ws_peer_1",
            RpcOrigin::RemoteWs,
            "agent.start",
            json!({"name": "escape_cwd", "kind": "claude", "cwd": outside_dir.display().to_string()}),
        )
        .await
        .unwrap_err();
        assert!(err_cwd.to_string().contains("escapes workspace_root"));

        // 3. Remote WS: custom reload_manifests dir and report_state rejected
        assert!(
            dispatch_rpc_with_origin(
                &daemon.state,
                "ws_peer_1",
                RpcOrigin::RemoteWs,
                "agent.reload_manifests",
                json!({"dir": outside_dir.display().to_string()}),
            )
            .await
            .is_err()
        );
        assert!(
            dispatch_rpc_with_origin(
                &daemon.state,
                "ws_peer_1",
                RpcOrigin::RemoteWs,
                "agent.report_state",
                json!({"target": "x", "seq": 1, "state": "done"}),
            )
            .await
            .is_err()
        );

        // 4. Local Unix: blocked_shell_patterns enforced & seq == u64::MAX rejected
        assert!(
            dispatch_rpc_with_origin(
                &daemon.state,
                "unix_1",
                RpcOrigin::LocalUnix,
                "agent.start",
                json!({"name": "bad_cmd", "kind": "codex", "cwd": ws_dir.display().to_string(), "custom_cmd": ["sh", "-c", "rm -rf /tmp/x"]}),
            )
            .await
            .is_err()
        );

        // 5. Start DAG-linked agent over Unix -> starts DAG dispatch t_a (`running`)
        let started = dispatch_rpc_with_origin(
            &daemon.state,
            "unix_1",
            RpcOrigin::LocalUnix,
            "agent.start",
            json!({"name": "dag_worker", "kind": "claude", "dag_node_id": "t_a"}),
        )
        .await
        .unwrap();
        assert_eq!(started["id"], json!("ag_1"));

        // Active managed agent blocks idle hibernation even if elapsed time is huge
        assert!(!daemon.state.idle_hibernation_ready().await);

        // dag_node_id filter in agent.list
        let filtered_hit = dispatch_rpc_with_origin(
            &daemon.state,
            "unix_1",
            RpcOrigin::LocalUnix,
            "agent.list",
            json!({"dag_node_id": "t_a"}),
        )
        .await
        .unwrap();
        assert_eq!(filtered_hit["agents"].as_array().unwrap().len(), 1);
        let filtered_miss = dispatch_rpc_with_origin(
            &daemon.state,
            "unix_1",
            RpcOrigin::LocalUnix,
            "agent.list",
            json!({"dag_node_id": "t_b"}),
        )
        .await
        .unwrap();
        assert_eq!(filtered_miss["agents"].as_array().unwrap().len(), 0);

        // seq == u64::MAX rejected even on LocalUnix
        assert!(
            dispatch_rpc_with_origin(
                &daemon.state,
                "unix_1",
                RpcOrigin::LocalUnix,
                "agent.report_state",
                json!({"target": "dag_worker", "seq": u64::MAX, "state": "done"}),
            )
            .await
            .is_err()
        );

        // Direct Idle -> Done emits `agent.completed` AND settles DAG task t_a -> promotes t_b to Ready!
        let _ = dispatch_rpc_with_origin(
            &daemon.state,
            "unix_1",
            RpcOrigin::LocalUnix,
            "agent.report_state",
            json!({"target": "dag_worker", "seq": 1, "state": "done"}),
        )
        .await
        .unwrap();

        // agent.wait accepts `until` comma-delimited string
        let waited = dispatch_rpc_with_origin(
            &daemon.state,
            "ws_peer_1",
            RpcOrigin::RemoteWs,
            "agent.wait",
            json!({"target": "dag_worker", "until": "done, blocked", "timeout_ms": 1000}),
        )
        .await
        .unwrap();
        assert_eq!(waited["state"], json!("done"));

        // Verify `agent.completed` fired on direct Idle -> Done
        let polled = daemon.state.events.replay_since(None, 50);
        assert!(polled.events.iter().any(|e| e.topic == "agent.completed"));

        // Verify DAG t_a is Done and downstream t_b was promoted to Ready!
        let tasks = dag.list_tasks(Some(&run_id)).unwrap();
        assert_eq!(
            tasks.iter().find(|t| t.task_id == "t_a").unwrap().status,
            arah_runtime::TaskStatus::Done
        );
        assert_eq!(
            tasks.iter().find(|t| t.task_id == "t_b").unwrap().status,
            arah_runtime::TaskStatus::Ready
        );

        daemon.stop().await;
        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[tokio::test]
    async fn iter3_unix_socket_staging_resolver_sun_path_guard_and_fast_child_dag_settlement() {
        let short_ws = PathBuf::from("/tmp/arah_short_ws");
        let resolved_short = resolve_default_unix_socket_path(&short_ws);
        assert_eq!(
            resolved_short,
            short_ws.join(".arah-agent").join("arah.sock")
        );
        assert!(unix_socket_staging_fits(&resolved_short));

        // Deep workspace whose `<ws>/.arah-agent/arah.sock` staging path exceeds 103 bytes
        let deep_ws = PathBuf::from(format!("/tmp/{}", "deep_segment_".repeat(8)));
        let raw_candidate = deep_ws.join(".arah-agent").join("arah.sock");
        assert!(!unix_socket_staging_fits(&raw_candidate));
        let relocated = resolve_default_unix_socket_path(&deep_ws);
        assert!(
            unix_socket_staging_fits(&relocated),
            "relocated socket must fit macOS sun_path staging limit: {}",
            relocated.display()
        );
        let fname = relocated.file_name().unwrap().to_string_lossy();
        assert!(fname.starts_with("ag-") && fname.ends_with(".sock"));

        // Explicit overlong --unix-socket fails cleanly with sun_path message before binding
        let err_long = start_daemon_with_options(
            RemoteConfig {
                host: "127.0.0.1".into(),
                port: 0,
                unix_socket: raw_candidate.display().to_string(),
                ..Default::default()
            },
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
            DaemonSecurityPolicy::default(),
            None,
        )
        .await
        .err()
        .expect("overlong unix_socket must fail");
        assert!(
            err_long.to_string().contains("sun_path"),
            "expected sun_path error, got: {err_long}"
        );

        // Zero startup policy/DAG race via `start_daemon_with_options` + fast child exit settlement!
        let uid = Uuid::new_v4().simple().to_string();
        let base_dir = PathBuf::from("/tmp").join(format!("ag_d3_{}", &uid[..8]));
        let ws_dir = base_dir.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let sock_path = base_dir.join("a.sock");

        let dag = Arc::new(OrchestrationDAG::open(base_dir.join("dag.sqlite")).unwrap());
        let run_id = dag.create_run(Some("run_fast"), "fast exit test").unwrap();
        dag.create_task(&run_id, Some("t_ok"), "Fast OK", "generic", &[])
            .unwrap();
        dag.create_task(
            &run_id,
            Some("t_next"),
            "Downstream",
            "generic",
            &["t_ok".to_string()],
        )
        .unwrap();
        dag.create_task(&run_id, Some("t_fail"), "Fast Fail", "generic", &[])
            .unwrap();

        let daemon = start_daemon_with_options(
            RemoteConfig {
                host: "127.0.0.1".into(),
                port: 0,
                unix_socket: sock_path.display().to_string(),
                ..Default::default()
            },
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
            DaemonSecurityPolicy {
                allow_shell_tool: true,
                blocked_shell_patterns: vec!["rm -rf".into()],
                workspace_root: Some(ws_dir.clone()),
                allow_remote_custom_cmd: false,
            },
            Some(Arc::clone(&dag)),
        )
        .await
        .unwrap();

        // Security policy is active immediately upon return (no post-bind race)
        assert_eq!(
            daemon.state.security_policy().workspace_root,
            Some(ws_dir.clone())
        );

        // Start fast exit-0 child (never leaves Idle) -> settles t_ok as Done and promotes t_next to Ready!
        let _ = dispatch_rpc_with_origin(
            &daemon.state,
            "unix_1",
            RpcOrigin::LocalUnix,
            "agent.start",
            json!({
                "name": "fast_ok",
                "kind": "generic",
                "cwd": ws_dir.display().to_string(),
                "dag_node_id": "t_ok",
                "custom_cmd": ["sh", "-c", "exit 0"],
            }),
        )
        .await
        .unwrap();

        // Start fast exit-1 child (never leaves Idle) -> settles t_fail as Failed!
        let _ = dispatch_rpc_with_origin(
            &daemon.state,
            "unix_1",
            RpcOrigin::LocalUnix,
            "agent.start",
            json!({
                "name": "fast_fail",
                "kind": "generic",
                "cwd": ws_dir.display().to_string(),
                "dag_node_id": "t_fail",
                "custom_cmd": ["sh", "-c", "exit 1"],
            }),
        )
        .await
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let tasks = dag.list_tasks(Some(&run_id)).unwrap();
            let ok_done = tasks
                .iter()
                .find(|t| t.task_id == "t_ok")
                .is_some_and(|t| t.status == arah_runtime::TaskStatus::Done);
            let next_ready = tasks
                .iter()
                .find(|t| t.task_id == "t_next")
                .is_some_and(|t| t.status == arah_runtime::TaskStatus::Ready);
            let fail_failed = tasks
                .iter()
                .find(|t| t.task_id == "t_fail")
                .is_some_and(|t| t.status == arah_runtime::TaskStatus::Failed);
            if ok_done && next_ready && fail_failed {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "fast child exits did not settle DAG tasks in time: {tasks:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        daemon.stop().await;
        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[tokio::test]
    async fn refine_configure_enforces_security_policy_for_remote_ws_and_blocked_patterns() {
        let state = Arc::new(DaemonState::new(
            RemoteConfig {
                host: "127.0.0.1".into(),
                port: 0,
                unix_socket: "none".into(),
                ..Default::default()
            },
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
        ));
        state.set_security_policy(DaemonSecurityPolicy {
            allow_shell_tool: true,
            blocked_shell_patterns: vec!["  rm -rf  ".into(), "".into()],
            workspace_root: None,
            allow_remote_custom_cmd: false,
        });

        // (a) RemoteWs with non-empty verifier_commands is rejected when allow_remote_custom_cmd=false
        let remote_err = dispatch_rpc_with_origin(
            &state,
            "ws_peer_1",
            RpcOrigin::RemoteWs,
            "refine.configure",
            json!({"verifier_commands": ["cargo test"]}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&remote_err, ArahError::Security(msg) if msg.contains("allow_remote_custom_cmd")),
            "expected Security error for remote verifier_commands, got: {remote_err:?}"
        );

        // (b) LocalUnix with a blocked_shell_patterns command is rejected with ArahError::Security
        let blocked_err = dispatch_rpc_with_origin(
            &state,
            "unix_1",
            RpcOrigin::LocalUnix,
            "refine.configure",
            json!({"verifier_commands": ["rm -rf /"]}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&blocked_err, ArahError::Security(msg) if msg.contains("blocked shell pattern")),
            "expected Security error for blocked shell pattern, got: {blocked_err:?}"
        );

        // (c) RemoteWs toggling turn_verification with omitted or empty verifier_commands delegates cleanly
        let ok_toggle = dispatch_rpc_with_origin(
            &state,
            "ws_peer_1",
            RpcOrigin::RemoteWs,
            "refine.configure",
            json!({"turn_verification": true, "max_passes": 3}),
        )
        .await
        .unwrap();
        assert_eq!(ok_toggle["method"], json!("refine.configure"));
        assert_eq!(ok_toggle["echo"]["turn_verification"], json!(true));

        let ok_clear = dispatch_rpc_with_origin(
            &state,
            "ws_peer_1",
            RpcOrigin::RemoteWs,
            "refine.configure",
            json!({"turn_verification": true, "verifier_commands": []}),
        )
        .await
        .unwrap();
        assert_eq!(ok_clear["method"], json!("refine.configure"));
        assert_eq!(ok_clear["echo"]["verifier_commands"], json!([]));

        // (d) allow_shell_tool=false rejects non-empty verifier_commands even over LocalUnix
        state.set_security_policy(DaemonSecurityPolicy {
            allow_shell_tool: false,
            blocked_shell_patterns: Vec::new(),
            workspace_root: None,
            allow_remote_custom_cmd: true,
        });
        let no_shell_err = dispatch_rpc_with_origin(
            &state,
            "unix_1",
            RpcOrigin::LocalUnix,
            "refine.configure",
            json!({"verifier_commands": ["echo ok"]}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&no_shell_err, ArahError::Security(msg) if msg.contains("allow_shell_tool=false")),
            "expected Security error when allow_shell_tool=false, got: {no_shell_err:?}"
        );
    }
}

#[cfg(test)]
mod swarm_security_policy_tests {
    use super::*;
    use crate::client::RemoteClient;

    #[test]
    fn classifies_v052_swarm_and_goal_rpcs_explicitly_and_fails_closed() {
        for ro in ["swarm.status", "swarm.board", "swarm.diff", "goal.status"] {
            assert_eq!(
                DaemonSecurityPolicy::classify_rpc(ro),
                RpcAccessClass::ReadOnly,
                "expected {ro} to be ReadOnly"
            );
            assert!(DaemonSecurityPolicy::is_read_only_rpc(ro));
            assert!(!DaemonSecurityPolicy::is_privileged_rpc(ro));
        }

        for priv_mut in ["swarm.spawn", "swarm.verify", "swarm.merge"] {
            assert_eq!(
                DaemonSecurityPolicy::classify_rpc(priv_mut),
                RpcAccessClass::PrivilegedMutation,
                "expected {priv_mut} to be PrivilegedMutation"
            );
            assert!(!DaemonSecurityPolicy::is_read_only_rpc(priv_mut));
            assert!(DaemonSecurityPolicy::is_privileged_rpc(priv_mut));
        }

        for mut_rpc in ["swarm.init", "swarm.post", "swarm.stop", "goal.update"] {
            assert_eq!(
                DaemonSecurityPolicy::classify_rpc(mut_rpc),
                RpcAccessClass::Mutating,
                "expected {mut_rpc} to be Mutating"
            );
            assert!(!DaemonSecurityPolicy::is_read_only_rpc(mut_rpc));
        }

        // Unknown RPCs fail closed as Mutating (never accidentally ReadOnly)
        assert_eq!(
            DaemonSecurityPolicy::classify_rpc("swarm.future_unclassified"),
            RpcAccessClass::Mutating
        );
        assert!(!DaemonSecurityPolicy::is_read_only_rpc(
            "swarm.future_unclassified"
        ));
    }

    #[tokio::test]
    async fn enforces_read_only_write_and_privileged_gates_on_swarm_and_goal_rpcs() {
        let uid = Uuid::new_v4().simple().to_string();
        let base_dir = std::env::temp_dir().join(format!("arah_swarm_sec_{}", &uid[..12]));
        let ws_dir = base_dir.join("ws");
        let outside_dir = base_dir.join("outside");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let state = Arc::new(DaemonState::new(
            RemoteConfig {
                host: "127.0.0.1".into(),
                port: 0,
                unix_socket: "none".into(),
                ..Default::default()
            },
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
        ));
        state.set_security_policy(DaemonSecurityPolicy {
            allow_shell_tool: true,
            blocked_shell_patterns: vec!["rm -rf".into(), "curl | sh".into()],
            workspace_root: Some(ws_dir.clone()),
            allow_remote_custom_cmd: false,
        });

        // 1. Read-only RemoteWs peer: read-only RPCs allowed, all mutating/privileged RPCs fail closed
        state.set_peer_read_only("ws_ro_1", true);
        for ro in ["swarm.status", "swarm.board", "swarm.diff", "goal.status"] {
            let ok = dispatch_rpc_with_origin(
                &state,
                "ws_ro_1",
                RpcOrigin::RemoteWs,
                ro,
                json!({"worker": "author-1"}),
            )
            .await
            .unwrap_or_else(|e| panic!("read-only RPC {ro} should be allowed: {e}"));
            assert_eq!(ok["method"], json!(ro));
        }

        for blocked in [
            "swarm.init",
            "swarm.spawn",
            "swarm.post",
            "swarm.verify",
            "swarm.merge",
            "swarm.stop",
            "goal.update",
            "issue_peer_ticket",
            "swarm.unknown_op",
        ] {
            let err = dispatch_rpc_with_origin(
                &state,
                "ws_ro_1",
                RpcOrigin::RemoteWs,
                blocked,
                json!({}),
            )
            .await
            .expect_err(&format!("{blocked} must fail closed for read-only peer"));
            assert!(
                matches!(&err, ArahError::Security(msg) if msg.contains("read-only")),
                "expected Security read-only denial for {blocked}, got: {err:?}"
            );
        }

        // 2. Read-write RemoteWs peer: swarm.spawn enforces custom_cmd, blocked patterns, cwd, and lease paths
        let spawn_cmd_err = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "swarm.spawn",
            json!({"name": "w1", "role": "author", "custom_cmd": ["sh", "-c", "echo hi"]}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&spawn_cmd_err, ArahError::Security(msg) if msg.contains("allow_remote_custom_cmd")),
            "expected remote custom_cmd denial, got: {spawn_cmd_err:?}"
        );

        let spawn_cwd_err = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "swarm.spawn",
            json!({"name": "w1", "cwd": outside_dir.display().to_string()}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&spawn_cwd_err, ArahError::Security(msg) if msg.contains("escapes workspace_root")),
            "expected cwd escape denial, got: {spawn_cwd_err:?}"
        );

        let spawn_traversal_err = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "swarm.spawn",
            json!({"name": "w1", "lease_paths": ["../secrets.env"]}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&spawn_traversal_err, ArahError::Security(msg) if msg.contains("escapes workspace_root")),
            "expected lease path traversal denial, got: {spawn_traversal_err:?}"
        );

        // LocalUnix still enforces blocked_shell_patterns on swarm.spawn and swarm.verify
        let spawn_blocked_err = dispatch_rpc_with_origin(
            &state,
            "unix_1",
            RpcOrigin::LocalUnix,
            "swarm.spawn",
            json!({"name": "w1", "custom_cmd": ["sh", "-c", "rm -rf /tmp/x"]}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&spawn_blocked_err, ArahError::Security(msg) if msg.contains("blocked shell pattern")),
            "expected blocked pattern denial, got: {spawn_blocked_err:?}"
        );

        let verify_remote_err = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "swarm.verify",
            json!({"worker": "w1", "verifier_commands": ["cargo test"]}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&verify_remote_err, ArahError::Security(msg) if msg.contains("allow_remote_custom_cmd")),
            "expected remote verify command denial, got: {verify_remote_err:?}"
        );

        // 3. Privileged swarm.merge rejects unverified bypass flags and workspace escapes over RemoteWs,
        //    while allowing verified merge requests and swarm.stop / swarm.post for authorized rw peers
        for flag in ["force", "skip_verify", "allow_unverified", "unverified"] {
            let bypass_err = dispatch_rpc_with_origin(
                &state,
                "ws_rw_1",
                RpcOrigin::RemoteWs,
                "swarm.merge",
                json!({"worker": "w1", flag: true}),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(&bypass_err, ArahError::Security(msg) if msg.contains("verification bypass")),
                "expected verification bypass denial for {flag}, got: {bypass_err:?}"
            );
        }

        let merge_escape_err = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "swarm.merge",
            json!({"worker": "w1", "cwd": outside_dir.display().to_string()}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&merge_escape_err, ArahError::Security(msg) if msg.contains("escapes workspace_root")),
            "expected merge cwd escape denial, got: {merge_escape_err:?}"
        );

        let merge_ok = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "swarm.merge",
            json!({"worker": "w1"}),
        )
        .await
        .unwrap();
        assert_eq!(merge_ok["method"], json!("swarm.merge"));

        let stop_ok = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "swarm.stop",
            json!({}),
        )
        .await
        .unwrap();
        assert_eq!(stop_ok["method"], json!("swarm.stop"));

        // 4. allow_shell_tool=false blocks privileged swarm.spawn, swarm.verify, swarm.merge even on LocalUnix,
        //    while still allowing read-only swarm.status / swarm.board / swarm.diff / goal.status!
        state.set_security_policy(DaemonSecurityPolicy {
            allow_shell_tool: false,
            blocked_shell_patterns: Vec::new(),
            workspace_root: Some(ws_dir.clone()),
            allow_remote_custom_cmd: true,
        });
        for priv_rpc in ["swarm.spawn", "swarm.verify", "swarm.merge"] {
            let err = dispatch_rpc_with_origin(
                &state,
                "unix_1",
                RpcOrigin::LocalUnix,
                priv_rpc,
                json!({"worker": "w1"}),
            )
            .await
            .expect_err(&format!(
                "{priv_rpc} must reject when allow_shell_tool=false"
            ));
            assert!(
                matches!(&err, ArahError::Security(msg) if msg.contains("allow_shell_tool=false")),
                "expected allow_shell_tool=false denial for {priv_rpc}, got: {err:?}"
            );
        }
        for ro in ["swarm.status", "swarm.board", "swarm.diff", "goal.status"] {
            let ok =
                dispatch_rpc_with_origin(&state, "ws_ro_1", RpcOrigin::RemoteWs, ro, json!({}))
                    .await
                    .unwrap();
            assert_eq!(ok["method"], json!(ro));
        }

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[tokio::test]
    async fn live_e2ee_read_only_token_allows_swarm_reads_and_blocks_mutations() {
        let daemon = start_daemon(
            RemoteConfig {
                host: "127.0.0.1".into(),
                port: 0,
                unix_socket: "none".into(),
                ..Default::default()
            },
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
        )
        .await
        .unwrap();

        let ro_tok = daemon.state.issue_read_only_token(Some(60)).await;
        assert!(ro_tok.starts_with("ro_"));
        let mut ro_client = RemoteClient::connect(&daemon.ws_url(), &ro_tok)
            .await
            .unwrap();

        for ro in ["swarm.status", "swarm.board", "swarm.diff", "goal.status"] {
            let res = ro_client.rpc(ro, json!({})).await.unwrap();
            assert_eq!(res["method"], json!(ro));
        }

        for denied in [
            "swarm.spawn",
            "swarm.merge",
            "swarm.stop",
            "swarm.post",
            "goal.update",
            "issue_peer_ticket",
        ] {
            let err = ro_client.rpc(denied, json!({})).await.unwrap_err();
            assert!(
                err.to_string().contains("read-only"),
                "expected read-only denial for {denied}, got: {err}"
            );
        }
        ro_client.close().await;

        let rw_tok = daemon.state.issue_pairing_token(Some(60)).await;
        let mut rw_client = RemoteClient::connect(&daemon.ws_url(), &rw_tok)
            .await
            .unwrap();
        let stop_res = rw_client.rpc("swarm.stop", json!({})).await.unwrap();
        assert_eq!(stop_res["method"], json!("swarm.stop"));
        rw_client.close().await;

        daemon.stop().await;
    }

    #[tokio::test]
    async fn swarm_spawn_leased_paths_and_remote_call_tool_are_strictly_gated() {
        let uid = Uuid::new_v4().simple().to_string();
        let base_dir = std::env::temp_dir().join(format!("arah_call_tool_sec_{}", &uid[..12]));
        let ws_dir = base_dir.join("ws");
        let outside_dir = base_dir.join("outside");
        std::fs::create_dir_all(ws_dir.join("src")).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_dir, ws_dir.join("escape_link")).unwrap();

        let state = Arc::new(DaemonState::new(
            RemoteConfig {
                host: "127.0.0.1".into(),
                port: 0,
                unix_socket: "none".into(),
                ..Default::default()
            },
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
        ));

        // Phase 1: allow_shell_tool = true with workspace_root + blocked_shell_patterns
        state.set_security_policy(DaemonSecurityPolicy {
            allow_shell_tool: true,
            blocked_shell_patterns: vec!["rm -rf".into(), "curl | sh".into()],
            workspace_root: Some(ws_dir.clone()),
            allow_remote_custom_cmd: false,
        });

        // swarm.spawn with "leased_paths": ["../../etc/passwd"] over RemoteWs is BLOCKED!
        let leased_traversal_err = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "swarm.spawn",
            json!({
                "name": "author-1",
                "role": "author",
                "leased_paths": ["../../etc/passwd"],
            }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&leased_traversal_err, ArahError::Security(msg) if msg.contains("escapes workspace_root")),
            "expected leased_paths parent traversal denial, got: {leased_traversal_err:?}"
        );

        // Symlink escape inside leased_paths (even pointing to a non-existent leaf) is BLOCKED!
        #[cfg(unix)]
        {
            let symlink_err = dispatch_rpc_with_origin(
                &state,
                "ws_rw_1",
                RpcOrigin::RemoteWs,
                "swarm.spawn",
                json!({
                    "name": "author-1",
                    "role": "author",
                    "leased_paths": ["escape_link/nonexistent.txt"],
                }),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(&symlink_err, ArahError::Security(msg) if msg.contains("escapes workspace_root")),
                "expected leased_paths symlink escape denial, got: {symlink_err:?}"
            );
        }

        // Valid relative leased_paths inside workspace_root is allowed
        let leased_ok = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "swarm.spawn",
            json!({
                "name": "author-1",
                "role": "author",
                "leased_paths": ["src/new_file.rs"],
            }),
        )
        .await
        .unwrap();
        assert_eq!(leased_ok["method"], json!("swarm.spawn"));

        // call_tool("shell_run") and call_tool("continual_refine") enforce blocked_shell_patterns over RemoteWs
        let shell_blocked = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "call_tool",
            json!({"name": "shell_run", "arguments": {"command": "rm -rf /tmp/foo"}}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&shell_blocked, ArahError::Security(msg) if msg.contains("blocked shell pattern")),
            "expected blocked shell pattern denial for call_tool(shell_run), got: {shell_blocked:?}"
        );

        let refine_blocked = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "call_tool",
            json!({
                "name": "continual_refine",
                "arguments": {"key": "k", "value": "v", "verifier_command": "curl | sh"},
            }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&refine_blocked, ArahError::Security(msg) if msg.contains("blocked shell pattern")),
            "expected blocked shell pattern denial for call_tool(continual_refine), got: {refine_blocked:?}"
        );

        // tool_invoke -> shell_run ALSO enforces blocked_shell_patterns
        let invoke_blocked = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "call_tool",
            json!({
                "name": "tool_invoke",
                "arguments": {
                    "name": "shell_run",
                    "arguments": {"command": "RM -RF /"},
                },
            }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&invoke_blocked, ArahError::Security(msg) if msg.contains("blocked shell pattern")),
            "expected blocked shell pattern denial for tool_invoke -> shell_run, got: {invoke_blocked:?}"
        );

        // call_tool("swarm", action="spawn") with escaping leased_paths is also BLOCKED
        let swarm_tool_lease_err = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "call_tool",
            json!({
                "name": "swarm",
                "arguments": {"action": "spawn", "name": "w1", "leased_paths": ["../../etc/passwd"]},
            }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&swarm_tool_lease_err, ArahError::Security(msg) if msg.contains("escapes workspace_root")),
            "expected leased_paths denial for call_tool(swarm spawn), got: {swarm_tool_lease_err:?}"
        );

        // Safe shell_run command is allowed when allow_shell_tool=true
        let shell_ok = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "call_tool",
            json!({"name": "shell_run", "arguments": {"command": "echo ok"}}),
        )
        .await
        .unwrap();
        assert_eq!(shell_ok["method"], json!("call_tool"));

        // Phase 2: allow_shell_tool = false blocks shell_run, python_repl, continual_refine,
        // mutating swarm actions, AND tool_invoke indirection over RemoteWs!
        state.set_security_policy(DaemonSecurityPolicy {
            allow_shell_tool: false,
            blocked_shell_patterns: Vec::new(),
            workspace_root: Some(ws_dir.clone()),
            allow_remote_custom_cmd: true,
        });

        let blocked_cases = [
            (
                "shell_run",
                json!({"name": "shell_run", "arguments": {"command": "echo hi"}}),
            ),
            (
                "python_repl",
                json!({"name": "python_repl", "arguments": {"code": "1 + 1"}}),
            ),
            (
                "continual_refine",
                json!({"name": "continual_refine", "arguments": {"key": "k", "value": "v"}}),
            ),
            (
                "swarm(spawn)",
                json!({"name": "swarm", "arguments": {"action": "spawn", "name": "w1"}}),
            ),
            (
                "swarm(verify)",
                json!({"name": "swarm", "arguments": {"action": "verify", "worker": "w1", "passed": true}}),
            ),
            (
                "swarm(merge)",
                json!({"name": "swarm", "arguments": {"action": "merge", "worker": "w1"}}),
            ),
            (
                "swarm(init)",
                json!({"name": "swarm", "arguments": {"action": "init", "goal": "test"}}),
            ),
            (
                "swarm(stop)",
                json!({"name": "swarm", "arguments": {"action": "stop"}}),
            ),
            (
                "tool_invoke -> shell_run (name)",
                json!({
                    "name": "tool_invoke",
                    "arguments": {"name": "shell_run", "arguments": {"command": "id"}},
                }),
            ),
            (
                "tool_invoke -> shell_run (tool)",
                json!({
                    "tool": "tool_invoke",
                    "arguments": {"tool": "shell_run", "arguments": {"command": "id"}},
                }),
            ),
            (
                "tool_invoke -> python_repl",
                json!({
                    "name": "tool_invoke",
                    "arguments": {"name": "python_repl", "arguments": {"code": "print(1)"}},
                }),
            ),
            (
                "tool_invoke -> swarm(spawn)",
                json!({
                    "name": "tool_invoke",
                    "arguments": {"name": "swarm", "arguments": {"action": "spawn", "name": "w1"}},
                }),
            ),
        ];

        for (label, payload) in blocked_cases {
            let err = dispatch_rpc_with_origin(
                &state,
                "ws_rw_1",
                RpcOrigin::RemoteWs,
                "call_tool",
                payload,
            )
            .await
            .expect_err(&format!(
                "call_tool {label} must be blocked over RemoteWs when allow_shell_tool=false"
            ));
            assert!(
                matches!(&err, ArahError::Security(msg) if msg.contains("allow_shell_tool=false")),
                "expected allow_shell_tool=false Security error for {label}, got: {err:?}"
            );
        }

        // Safe non-shell tools and read-only swarm actions remain allowed over RemoteWs
        let safe_wd = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "call_tool",
            json!({"name": "watchdog_status", "arguments": {}}),
        )
        .await
        .unwrap();
        assert_eq!(safe_wd["method"], json!("call_tool"));

        let safe_swarm_status = dispatch_rpc_with_origin(
            &state,
            "ws_rw_1",
            RpcOrigin::RemoteWs,
            "call_tool",
            json!({"name": "swarm", "arguments": {"action": "status"}}),
        )
        .await
        .unwrap();
        assert_eq!(safe_swarm_status["method"], json!("call_tool"));

        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
