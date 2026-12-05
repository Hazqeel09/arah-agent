//! Autonomous inner `AgentLoop`:
//! - Steering & follow-up queues
//! - **TRUE mid-stream TTSR interruption** via `complete_streaming` + cooperative `AbortSignal`
//! - **Context-overflow one-shot compact-and-retry** (HTTP 413 / cross-provider overflow)
//! - **Cross-turn `ToolCallLoopGuard`** breaking identical repeated tool-call spin loops
//! - **DeepSeek/Claude `reasoning_content` + `thinking_signature` preservation** across tool turns
//! - Anti-defeatism goal continuation & post-compaction `auto_refine_after_compaction` distillation
//! - Optional `operations_only_chat` amino-acid redaction preventing hosted safety false aborts

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt as _;
use tokio::sync::watch;

use arah_config::{Config, resolve_harness_tier};
use arah_tape::{TapeStore, arah_canonical_dumps};
use arah_types::{
    ArahError, Result, ToolCallRequest, ToolExecutionResult, format_tool_output_for_display,
};

use crate::calltrace::CallTrace;
use crate::context_mgr::{
    AnchoredTokenHint, ContextBuildResult, ContextEditOutcome, ContextManager, WorkingContextBridge,
};
use crate::continual::{
    AutoRefineEvent, AutoRefineTriggerState, ContinualHarness, EntryKind, EntryScope,
    capture_workspace_fingerprint,
};
use crate::goal::{GoalStatus, GoalStore};
use crate::pipeline::{ToolExecutionPipeline, ToolStepSnapshot};
use crate::providers::{
    AbortSignal, LlmProvider, StreamEvent, StreamSink, TokenUsage, is_context_overflow_error,
    lookup_model_pricing,
};
use crate::session::{ChatMessage, SessionStore};
use crate::ttsr::{TtsrEngine, TtsrMatch, TtsrSeverity};

const MAX_TOOL_OUTPUT_FULL_BYTES: usize = 128 * 1024;
const MAX_AUTO_REFINE_DETAILS_BYTES: usize = 64 * 1024;
const MAX_VERIFIER_STREAM_CAPTURE_BYTES: usize = 512 * 1024;
const MAX_AUTO_REFINE_PROMPT_CHARS: usize = 4000;
const AUTO_REFINE_OK_MARKER: &str = "[AUTO_REFINE_OK]";

static DEFEATIST_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(would you like me to|want me to proceed|which option would you prefer|please choose how to proceed|option\s*[a1]\s*[:.)-].*option\s*[b2]\s*[:.)-]|stopping here|context is (at |nearly )?(exhausted|\d+%)|close-out)",
    )
    .expect("valid regex")
});

static LONG_AA_SEQ_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[ACDEFGHIKLMNPQRSTVWY]{25,}\b").expect("valid regex"));

static TAPE_UID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"tape:[A-Za-z0-9_.:-]+").expect("valid regex"));

tokio::task_local! {
    /// Active task-local `SessionStore` for the currently executing `AgentLoop` (parent or child
    /// subagent), preventing subagents from mutating the parent's session via `context_manage`.
    pub static CURRENT_SESSION: Arc<RwLock<SessionStore>>;
}

/// Returns the task-local active `SessionStore`, if executing inside `AgentLoop::run_turn`.
pub fn current_session() -> Option<Arc<RwLock<SessionStore>>> {
    CURRENT_SESSION.try_with(Arc::clone).ok()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoopTurnOutcome {
    pub final_response: String,
    pub turns_executed: usize,
    pub tool_results: Vec<ToolExecutionResult>,
    pub ttsr_triggers: Vec<TtsrMatch>,
    pub anti_defeatism_nudges: usize,
    pub compacted: bool,
    #[serde(default)]
    pub overflow_recoveries: usize,
    #[serde(default)]
    pub loop_guard_breaks: usize,
    #[serde(default)]
    pub usage: TokenUsage,
    #[serde(default)]
    pub final_context_tokens: usize,
    #[serde(default)]
    pub auto_refine_passes: usize,
    #[serde(default)]
    pub auto_refine_events: Vec<AutoRefineEvent>,
    #[serde(default)]
    pub goal_rounds_executed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_prompt_anchor: Option<AnchoredTokenHint>,
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn cap_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn clip_chars_head_tail(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    if max_chars <= 32 {
        return s.chars().take(max_chars).collect();
    }
    let marker = "\n...[truncated]...\n";
    let keep = max_chars.saturating_sub(marker.len());
    let head_len = (keep * 2) / 5;
    let tail_len = keep.saturating_sub(head_len);
    let head: String = s.chars().take(head_len).collect();
    let tail: String = s.chars().skip(total.saturating_sub(tail_len)).collect();
    format!("{head}{marker}{tail}")
}

fn strip_auto_refine_ok_marker(text: &str) -> String {
    text.replace(AUTO_REFINE_OK_MARKER, "").trim().to_string()
}

/// Incremental streaming filter that strips `[AUTO_REFINE_OK]` (even when split across arbitrary
/// SSE text delta boundaries) so the internal self-review sentinel never leaks into the UI stream.
struct AutoRefineMarkerFilter {
    pending: String,
    trim_leading_ws: bool,
}

impl AutoRefineMarkerFilter {
    fn new() -> Self {
        Self {
            pending: String::new(),
            trim_leading_ws: false,
        }
    }

    fn push(&mut self, delta: &str) -> String {
        let mut out = String::new();
        self.pending.push_str(delta);
        loop {
            if let Some(pos) = self.pending.find(AUTO_REFINE_OK_MARKER) {
                out.push_str(&self.pending[..pos]);
                let after = pos + AUTO_REFINE_OK_MARKER.len();
                self.pending.drain(..after);
                self.trim_leading_ws = true;
                continue;
            }
            if self.trim_leading_ws {
                let trimmed_len = self.pending.len() - self.pending.trim_start().len();
                if trimmed_len > 0 {
                    self.pending.drain(..trimmed_len);
                }
                if !self.pending.is_empty() {
                    self.trim_leading_ws = false;
                }
            }
            let mut hold = 0usize;
            let max_check = self
                .pending
                .len()
                .min(AUTO_REFINE_OK_MARKER.len().saturating_sub(1));
            for k in (1..=max_check).rev() {
                let start = self.pending.len() - k;
                if self.pending.is_char_boundary(start)
                    && AUTO_REFINE_OK_MARKER.starts_with(&self.pending[start..])
                {
                    hold = k;
                    break;
                }
            }
            let emit_len = self.pending.len() - hold;
            if emit_len > 0 {
                out.push_str(&self.pending[..emit_len]);
                self.pending.drain(..emit_len);
            }
            break;
        }
        out
    }

    fn finish(&mut self) -> String {
        if self.trim_leading_ws {
            let rest = self.pending.trim_start().to_string();
            self.pending.clear();
            self.trim_leading_ws = false;
            rest
        } else {
            std::mem::take(&mut self.pending)
        }
    }
}

fn summarize_tool_outcomes(results: &[ToolExecutionResult]) -> String {
    let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for tr in results {
        let entry = counts.entry(tr.name.as_str()).or_insert((0, 0));
        if tr.ok {
            entry.0 += 1;
        } else {
            entry.1 += 1;
        }
    }
    counts
        .into_iter()
        .take(8)
        .map(|(name, (ok, err))| {
            if err == 0 {
                format!("{name}({ok} ok)")
            } else if ok == 0 {
                format!("{name}({err} err)")
            } else {
                format!("{name}({ok} ok, {err} err)")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn emit_auto_refine(
    sink: Option<&StreamSink>,
    events: &mut Vec<AutoRefineEvent>,
    mut ev: AutoRefineEvent,
) {
    if let Some(d) = ev.details {
        ev.details = Some(cap_utf8_bytes(&d, MAX_AUTO_REFINE_DETAILS_BYTES));
    }
    if let Some(ui) = sink {
        ui(StreamEvent::AutoRefine {
            phase: ev.phase.clone(),
            pass: ev.pass,
            max_passes: ev.max_passes,
            verifier_passed: ev.verifier_passed,
            summary: ev.summary.clone(),
            revision_id: ev.revision_id.clone(),
            details: ev.details.clone(),
        });
    }
    events.push(ev);
}

fn has_unresolved_auto_refine(auto_refine_passes: usize, events: &[AutoRefineEvent]) -> bool {
    if auto_refine_passes == 0 {
        return false;
    }
    !events
        .iter()
        .rev()
        .find(|e| e.phase != "distilled")
        .is_some_and(|e| matches!(e.phase.as_str(), "passed" | "stopped"))
}

fn auto_refine_internal_meta() -> BTreeMap<String, serde_json::Value> {
    let mut meta = BTreeMap::new();
    meta.insert("auto_refine".to_string(), serde_json::Value::Bool(true));
    meta.insert("internal".to_string(), serde_json::Value::Bool(true));
    meta
}

fn goal_round_internal_meta() -> BTreeMap<String, serde_json::Value> {
    let mut meta = BTreeMap::new();
    meta.insert("internal".to_string(), serde_json::Value::Bool(true));
    meta.insert("goal_round".to_string(), serde_json::Value::Bool(true));
    meta
}

fn compute_workspace_activity_fingerprint(root: &Path) -> String {
    const MAX_FILES: usize = 5000;
    const MAX_DEPTH: usize = 12;

    let mut entries: Vec<(String, u64, u128)> = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH || entries.len() >= MAX_FILES {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for item in rd.flatten() {
            if entries.len() >= MAX_FILES {
                break;
            }
            let fname = item.file_name();
            let name_s = fname.to_string_lossy();
            if matches!(
                name_s.as_ref(),
                ".arah-agent" | ".git" | "target" | "node_modules" | ".venv" | "__pycache__"
            ) {
                continue;
            }
            let path = item.path();
            let Ok(ft) = item.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push((path, depth + 1));
            } else if ft.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let (len, mtime_ns) = item
                    .metadata()
                    .ok()
                    .map(|m| {
                        let ns = m
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map_or(0, |d| d.as_nanos());
                        (m.len(), ns)
                    })
                    .unwrap_or((0, 0));
                entries.push((rel, len, mtime_ns));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    hasher.update((entries.len() as u64).to_le_bytes());
    for (rel, len, mtime_ns) in entries {
        hasher.update(rel.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(len.to_le_bytes());
        hasher.update(mtime_ns.to_le_bytes());
        hasher.update(b"\x1e");
    }
    hex::encode(hasher.finalize())
}

fn compute_round_activity_digest(
    results: &[ToolExecutionResult],
    noop_call_ids: &BTreeSet<String>,
) -> String {
    let meaningful: Vec<&ToolExecutionResult> = results
        .iter()
        .filter(|tr| !noop_call_ids.contains(&tr.call_id))
        .collect();
    if meaningful.is_empty() {
        return String::new();
    }
    let mut hasher = Sha256::new();
    for tr in meaningful {
        hasher.update(tr.name.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(if tr.ok { b"1" } else { b"0" });
        hasher.update(b"\x1f");
        if let Some(b) = &tr.blocked_by {
            hasher.update(b.as_bytes());
        }
        hasher.update(b"\x1f");
        if let Some(e) = &tr.error {
            hasher.update(e.as_bytes());
        }
        hasher.update(b"\x1f");
        hasher.update(tr.to_compact_model_text().as_bytes());
        hasher.update(b"\x1e");
    }
    hex::encode(hasher.finalize())
}

fn compute_byos_round_activity_digest(workspace_fp: &str, final_response: &str) -> String {
    let norm_resp = final_response
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let mut hasher = Sha256::new();
    hasher.update(b"byos_ws_v1\x1f");
    hasher.update(workspace_fp.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(norm_resp.as_bytes());
    hex::encode(hasher.finalize())
}

fn truncate_inline_preview(raw: &str, max_chars: usize) -> String {
    let single = raw.replace(['\r', '\n'], " ");
    let trimmed = single.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else if max_chars <= 3 {
        trimmed.chars().take(max_chars).collect()
    } else {
        let head: String = trimmed.chars().take(max_chars - 3).collect();
        format!("{head}...")
    }
}

fn format_tool_args_preview(name: &str, arguments: &serde_json::Value) -> String {
    let str_field = |k: &str| {
        arguments
            .get(k)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let extracted: Option<String> = match name {
        "write_file" => str_field("path").map(ToString::to_string),
        "hashline_read" => str_field("path").map(|p| {
            let s = arguments
                .get("start_line")
                .and_then(serde_json::Value::as_u64);
            let e = arguments
                .get("end_line")
                .and_then(serde_json::Value::as_u64);
            match (s, e) {
                (Some(a), Some(b)) => format!("{p}:{a}-{b}"),
                (Some(a), None) => format!("{p}:{a}+"),
                _ => p.to_string(),
            }
        }),
        "hashline_edit" => str_field("path").map(|p| {
            let n = arguments
                .get("edits")
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len);
            if n > 0 {
                format!("{p} ({n} edit{})", if n == 1 { "" } else { "s" })
            } else {
                p.to_string()
            }
        }),
        "vfs_read" => str_field("uri").map(ToString::to_string),
        "shell_run" => str_field("command").map(ToString::to_string),
        "grep_search" | "glob_find" => str_field("pattern").map(|pat| {
            if let Some(p) = str_field("path") {
                format!("{pat} in {p}")
            } else {
                pat.to_string()
            }
        }),
        "tool_search" => str_field("query")
            .or_else(|| str_field("owner"))
            .map(ToString::to_string),
        "goal" | "arah_prediction_cache" | "context_manage" => str_field("action").map(|act| {
            if let Some(extra) = str_field("objective").or_else(|| str_field("summary")) {
                format!("{act}: {extra}")
            } else {
                act.to_string()
            }
        }),
        "tool_invoke" | "arah_mcp_call" | "demotic_call" => str_field("tool_name")
            .or_else(|| str_field("name"))
            .map(ToString::to_string),
        other if other.starts_with("subagent_") => str_field("role")
            .or_else(|| str_field("subagent_id"))
            .map(ToString::to_string)
            .or_else(|| {
                arguments
                    .get("subagent_ids")
                    .and_then(serde_json::Value::as_array)
                    .map(|arr| format!("{} subagent(s)", arr.len()))
            }),
        _ => None,
    };

    if let Some(text) = extracted {
        return truncate_inline_preview(&text, 80);
    }
    let raw_args = arguments.to_string();
    if raw_args == "{}" || raw_args == "null" {
        String::new()
    } else {
        truncate_inline_preview(&raw_args, 80)
    }
}

fn scrub_verifier_env(cmd: &mut tokio::process::Command, extra_api_key_env: &str) {
    let extra_trimmed = extra_api_key_env.trim();
    if !extra_trimmed.is_empty() {
        cmd.env_remove(extra_trimmed);
    }
    for (k, _) in std::env::vars() {
        let up = k.to_ascii_uppercase();
        let is_sensitive = (!extra_trimmed.is_empty() && k.eq_ignore_ascii_case(extra_trimmed))
            || up.ends_with("_API_KEY")
            || up.ends_with("_SECRET")
            || up.contains("_SECRET_")
            || up.ends_with("_TOKEN")
            || up.contains("PASSWORD")
            || up == "GOOGLE_APPLICATION_CREDENTIALS"
            || up.starts_with("ANTHROPIC_")
            || up.starts_with("OPENAI_")
            || up.starts_with("DEEPSEEK_")
            || up.starts_with("OPENROUTER_")
            || up.starts_with("GEMINI_")
            || up.starts_with("KIMI_")
            || up.starts_with("MOONSHOT_")
            || up.starts_with("HF_")
            || up.starts_with("HUGGINGFACE_")
            || up.starts_with("AZURE_")
            || up.starts_with("RUNPOD_")
            || up.starts_with("AWS_")
            || up.starts_with("GH_")
            || up.starts_with("GITHUB_");
        if is_sensitive {
            cmd.env_remove(&k);
        }
    }
}

async fn drain_bounded_bytes<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    sink: Arc<Mutex<Vec<u8>>>,
    max_bytes: usize,
) {
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut guard) = sink.lock()
                    && guard.len() < max_bytes
                {
                    let remain = max_bytes - guard.len();
                    let take = n.min(remain);
                    guard.extend_from_slice(&buf[..take]);
                    if take < n && !truncated {
                        truncated = true;
                        guard.extend_from_slice(b"\n...[output capped at 512 KiB]...\n");
                    }
                }
            }
        }
    }
}

async fn wait_for_abort_flag(sig: &mut AbortSignal) {
    loop {
        if *sig.borrow() {
            return;
        }
        if sig.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn kill_process_group(pid: Option<u32>, child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pgid) = pid {
        let target = format!("-{pgid}");
        let _ = tokio::process::Command::new("kill")
            .args(["-TERM", "--", &target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = tokio::process::Command::new("kill")
            .args(["-KILL", "--", &target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
}

struct ProcessGroupGuard {
    pgid: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(pgid: Option<u32>) -> Self {
        Self { pgid }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            let target = format!("-{pgid}");
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &target])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(not(unix))]
        {
            let _ = self.pgid.take();
        }
    }
}

async fn capture_workspace_fingerprint_async(
    workspace: PathBuf,
    mut abort: Option<AbortSignal>,
) -> Result<Option<String>> {
    if abort.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Err(ArahError::Runtime(
            "turn cancelled during auto-refine verification".into(),
        ));
    }
    let handle = tokio::task::spawn_blocking(move || capture_workspace_fingerprint(&workspace));
    let dur = Duration::from_secs(10);
    if let Some(ref mut sig) = abort {
        tokio::select! {
            biased;
            () = wait_for_abort_flag(sig) => {
                Err(ArahError::Runtime(
                    "turn cancelled during auto-refine verification".into(),
                ))
            }
            res = tokio::time::timeout(dur, handle) => match res {
                Ok(Ok(fp)) => Ok(fp),
                _ => Ok(None),
            }
        }
    } else {
        match tokio::time::timeout(dur, handle).await {
            Ok(Ok(fp)) => Ok(fp),
            _ => Ok(None),
        }
    }
}

struct VerifierCommandOutcome {
    exit_code: i32,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

async fn run_verifier_command(
    command: &str,
    cwd: &Path,
    timeout_s: f64,
    api_key_env: &str,
    mut abort: Option<AbortSignal>,
) -> Result<VerifierCommandOutcome> {
    if abort.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Err(ArahError::Runtime(
            "turn cancelled during auto-refine verification".into(),
        ));
    }
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.as_std_mut().process_group(0);
    }
    scrub_verifier_env(&mut cmd, api_key_env);
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let mut pg_guard = ProcessGroupGuard::new(pid);

    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stdout_task = child.stdout.take().map(|r| {
        let sink = Arc::clone(&stdout_buf);
        tokio::spawn(drain_bounded_bytes(
            r,
            sink,
            MAX_VERIFIER_STREAM_CAPTURE_BYTES,
        ))
    });
    let stderr_task = child.stderr.take().map(|r| {
        let sink = Arc::clone(&stderr_buf);
        tokio::spawn(drain_bounded_bytes(
            r,
            sink,
            MAX_VERIFIER_STREAM_CAPTURE_BYTES,
        ))
    });

    enum WaitOutcome {
        Finished(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Aborted,
    }

    let safe_secs = if timeout_s.is_finite() {
        timeout_s.clamp(1.0, 3600.0)
    } else {
        120.0
    };
    let dur = Duration::from_secs_f64(safe_secs);
    let wait_res = if let Some(ref mut sig) = abort {
        tokio::select! {
            biased;
            () = wait_for_abort_flag(sig) => WaitOutcome::Aborted,
            r = tokio::time::timeout(dur, child.wait()) => match r {
                Ok(status_res) => WaitOutcome::Finished(status_res),
                Err(_) => WaitOutcome::TimedOut,
            }
        }
    } else {
        match tokio::time::timeout(dur, child.wait()).await {
            Ok(status_res) => WaitOutcome::Finished(status_res),
            Err(_) => WaitOutcome::TimedOut,
        }
    };

    match wait_res {
        WaitOutcome::Aborted => {
            kill_process_group(pid, &mut child).await;
            pg_guard.disarm();
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            Err(ArahError::Runtime(
                "turn cancelled during auto-refine verification".into(),
            ))
        }
        WaitOutcome::Finished(Ok(status)) => {
            pg_guard.disarm();
            if let Some(mut t) = stdout_task
                && tokio::time::timeout(Duration::from_secs(2), &mut t)
                    .await
                    .is_err()
            {
                t.abort();
            }
            if let Some(mut t) = stderr_task
                && tokio::time::timeout(Duration::from_secs(2), &mut t)
                    .await
                    .is_err()
            {
                t.abort();
            }
            let stdout_bytes = stdout_buf
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            let stderr_bytes = stderr_buf
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            Ok(VerifierCommandOutcome {
                exit_code: status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&stdout_bytes).to_string(),
                stderr: String::from_utf8_lossy(&stderr_bytes).to_string(),
                timed_out: false,
            })
        }
        WaitOutcome::Finished(Err(e)) => {
            kill_process_group(pid, &mut child).await;
            pg_guard.disarm();
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            Err(ArahError::Io(e))
        }
        WaitOutcome::TimedOut => {
            kill_process_group(pid, &mut child).await;
            pg_guard.disarm();
            if let Some(mut t) = stdout_task
                && tokio::time::timeout(Duration::from_millis(250), &mut t)
                    .await
                    .is_err()
            {
                t.abort();
            }
            if let Some(mut t) = stderr_task
                && tokio::time::timeout(Duration::from_millis(250), &mut t)
                    .await
                    .is_err()
            {
                t.abort();
            }
            let stdout_bytes = stdout_buf
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            let stderr_bytes = stderr_buf
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            let mut stderr_str = String::from_utf8_lossy(&stderr_bytes).to_string();
            if !stderr_str.is_empty() && !stderr_str.ends_with('\n') {
                stderr_str.push('\n');
            }
            stderr_str.push_str(&format!(
                "verifier command timed out after {safe_secs}s and was terminated"
            ));
            Ok(VerifierCommandOutcome {
                exit_code: -1,
                stdout: String::from_utf8_lossy(&stdout_bytes).to_string(),
                stderr: stderr_str,
                timed_out: true,
            })
        }
    }
}

struct DistillRequest<'a> {
    key: &'a str,
    value: &'a str,
    kind: EntryKind,
    scope: EntryScope,
    verifier_note: &'a str,
    summary_prefix: &'a str,
    pass: usize,
    max_passes: usize,
    force_reason: Option<&'a str>,
    expected_branch_version: u64,
}

/// Redacts long raw amino-acid sequences when `security.operations_only_chat = true`.
pub fn redact_operations_only(text: &str) -> String {
    LONG_AA_SEQ_RE
        .replace_all(text, "[REDACTED_PROTEIN_SEQ_HANDLE]")
        .into_owned()
}

/// Cross-turn repeated-tool-call loop detector (from `oh-my-pi/packages/ai/src/utils/tool-call-loop-guard.ts`).
#[derive(Debug, Default)]
struct ToolCallLoopGuard {
    last_sig: Option<String>,
    consecutive_repeats: usize,
}

impl ToolCallLoopGuard {
    fn signature(calls: &[ToolCallRequest]) -> String {
        calls
            .iter()
            .map(|c| {
                let canon =
                    arah_canonical_dumps(&c.arguments).unwrap_or_else(|_| c.arguments.to_string());
                format!("{}({canon})", c.name)
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    /// Records the current turn's tool calls and returns `true` when the exact same call
    /// signature has repeated >= `threshold` consecutive turns.
    fn record_and_check(&mut self, calls: &[ToolCallRequest], threshold: usize) -> bool {
        if calls.is_empty() {
            self.last_sig = None;
            self.consecutive_repeats = 0;
            return false;
        }
        let sig = Self::signature(calls);
        if self.last_sig.as_deref() == Some(sig.as_str()) {
            self.consecutive_repeats += 1;
        } else {
            self.last_sig = Some(sig);
            self.consecutive_repeats = 1;
        }
        self.consecutive_repeats >= threshold
    }
}

pub struct AgentLoop {
    config: Config,
    provider: Arc<dyn LlmProvider>,
    pipeline: Arc<ToolExecutionPipeline>,
    session: Arc<RwLock<SessionStore>>,
    tape: Arc<RwLock<TapeStore>>,
    context_mgr: ContextManager,
    ttsr: Arc<RwLock<TtsrEngine>>,
    continual: Option<Arc<RwLock<ContinualHarness>>>,
    steering_queue: VecDeque<String>,
    followup_queue: VecDeque<String>,
    live_steering: Option<Arc<Mutex<VecDeque<String>>>>,
    live_followup: Option<Arc<Mutex<VecDeque<String>>>>,
    stream_sink: Option<StreamSink>,
    external_abort: Option<AbortSignal>,
    workspace: PathBuf,
    auto_refine_allow_shell: bool,
    auto_refine_blocked_patterns: Vec<String>,
    auto_refine_state: Arc<RwLock<AutoRefineTriggerState>>,
    goal_store: Option<Arc<RwLock<GoalStore>>>,
    swarm: Option<Arc<crate::swarm::SwarmCoordinator>>,
    initial_prompt_anchor: Option<AnchoredTokenHint>,
}

impl AgentLoop {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        provider: Arc<dyn LlmProvider>,
        pipeline: Arc<ToolExecutionPipeline>,
        session: Arc<RwLock<SessionStore>>,
        tape: Arc<RwLock<TapeStore>>,
        context_mgr: ContextManager,
        ttsr: Arc<RwLock<TtsrEngine>>,
        continual: Option<Arc<RwLock<ContinualHarness>>>,
    ) -> Self {
        let auto_refine_allow_shell = config.security.allow_shell_tool;
        let auto_refine_blocked_patterns = config.security.blocked_shell_patterns.clone();
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let context_mgr =
            context_mgr.with_default_auto_compact_cap(config.loop_cfg.auto_compact_cap_tokens);
        Self {
            config,
            provider,
            pipeline,
            session,
            tape,
            context_mgr,
            ttsr,
            continual,
            steering_queue: VecDeque::new(),
            followup_queue: VecDeque::new(),
            live_steering: None,
            live_followup: None,
            stream_sink: None,
            external_abort: None,
            workspace,
            auto_refine_allow_shell,
            auto_refine_blocked_patterns,
            auto_refine_state: Arc::new(RwLock::new(AutoRefineTriggerState::default())),
            goal_store: None,
            swarm: None,
            initial_prompt_anchor: None,
        }
    }

    /// Attaches a durable `GoalStore` powering autonomous `/goal` continuation rounds.
    pub fn with_goal_store(mut self, goal_store: Arc<RwLock<GoalStore>>) -> Self {
        self.goal_store = Some(goal_store);
        self
    }

    /// Attaches a `SwarmCoordinator` so active `<active_swarm>` state always survives compaction.
    pub fn with_swarm(mut self, swarm: Arc<crate::swarm::SwarmCoordinator>) -> Self {
        self.swarm = Some(swarm);
        self
    }

    /// Seeds the initial usage-anchored prompt token hint carried across turns.
    pub fn with_initial_prompt_anchor(mut self, anchor: Option<AnchoredTokenHint>) -> Self {
        self.initial_prompt_anchor = anchor;
        self
    }

    fn auto_pause_active_goal(&self) {
        if let Some(ref gs) = self.goal_store
            && let Ok(mut g) = gs.write()
        {
            let _ = g.pause();
        }
    }

    fn current_goal_status(&self) -> Option<String> {
        self.goal_store.as_ref().and_then(|gs| {
            if let Ok(mut g) = gs.write() {
                g.reload_from_disk();
                g.current().map(|r| r.status.as_str().to_string())
            } else {
                None
            }
        })
    }

    fn active_goal_objective(&self) -> Option<String> {
        self.goal_store.as_ref().and_then(|gs| {
            if let Ok(mut g) = gs.write() {
                g.reload_from_disk();
                g.active_objective().map(ToString::to_string)
            } else {
                None
            }
        })
    }

    fn persist_compaction_result(
        &self,
        ctx_res: &mut ContextBuildResult,
        live_drops: &BTreeSet<String>,
        before_tokens: usize,
        is_overflow: bool,
    ) -> Result<Option<Vec<ChatMessage>>> {
        let Some(ref summary) = ctx_res.compacted_summary else {
            return Ok(None);
        };
        // Skip persisting proactive compaction if it achieved zero net token reduction
        // (avoids JSONL thrashing and pointless KV-cache invalidation).
        if !is_overflow && ctx_res.estimated_tokens >= before_tokens {
            return Ok(None);
        }
        let mut summary_text = summary.clone();
        if let Some(anchor) = self
            .swarm
            .as_ref()
            .and_then(|s| s.render_active_swarm_anchor())
            && !summary_text.contains("<active_swarm")
        {
            summary_text.push_str("\n\n");
            summary_text.push_str(&anchor);
            ctx_res.compacted_summary = Some(summary_text.clone());
            if let Some(msg) = ctx_res.messages.iter_mut().find(|m| {
                m.role == "user" && m.content.starts_with("[NON-DESTRUCTIVE COMPACTION SUMMARY")
            }) {
                msg.content = summary_text.clone();
            }
        }
        let uids: Vec<String> = live_drops.iter().cloned().collect();
        let new_base = {
            let mut s = self
                .session
                .write()
                .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
            s.append_compaction_checkpoint_preserving_tail(
                &summary_text,
                &uids,
                &ctx_res.compacted_tail,
            )?;
            s.derive_model_messages(None)?
        };
        if let Some(ui) = &self.stream_sink {
            let preview = truncate_inline_preview(&summary_text, 160);
            ui(StreamEvent::Compaction {
                before_tokens: before_tokens.max(ctx_res.estimated_tokens),
                after_tokens: ctx_res.estimated_tokens,
                summary_preview: preview,
            });
        }
        Ok(Some(new_base))
    }

    /// Configures workspace path and shell security guardrails for post-turn verifier auto-refine.
    pub fn with_auto_refine_env(
        mut self,
        workspace: impl Into<PathBuf>,
        allow_shell_tool: bool,
        blocked_shell_patterns: Vec<String>,
    ) -> Self {
        self.workspace = workspace.into();
        self.auto_refine_allow_shell = allow_shell_tool;
        self.auto_refine_blocked_patterns = blocked_shell_patterns;
        self
    }

    /// Attaches shared cross-turn auto-refine trigger state (cooldown, settled-turn counter,
    /// branch version, and SHA-256 content deduplication) owned by the host application.
    pub fn with_auto_refine_state(mut self, state: Arc<RwLock<AutoRefineTriggerState>>) -> Self {
        self.auto_refine_state = state;
        self
    }

    fn check_verifier_security(&self, cmds: &[String]) -> Option<String> {
        let allow_shell = self.auto_refine_allow_shell && self.config.security.allow_shell_tool;
        if !allow_shell {
            return Some(
                "auto-refine verifier commands blocked: security.allow_shell_tool=false".into(),
            );
        }
        for cmd in cmds {
            let cmd_lc = cmd.to_ascii_lowercase();
            for pat in self
                .auto_refine_blocked_patterns
                .iter()
                .chain(self.config.security.blocked_shell_patterns.iter())
            {
                let pat_trimmed = pat.trim();
                if !pat_trimmed.is_empty() && cmd_lc.contains(&pat_trimmed.to_ascii_lowercase()) {
                    return Some(format!(
                        "auto-refine verifier command `{cmd}` matched blocked pattern '{pat_trimmed}'"
                    ));
                }
            }
        }
        None
    }

    fn try_distill_lesson(
        &self,
        req: DistillRequest<'_>,
        auto_refine_events: &mut Vec<AutoRefineEvent>,
    ) -> Option<String> {
        if !self.config.loop_cfg.enable_continual_refine {
            return None;
        }
        let cont = self.continual.as_ref()?;
        let trimmed_val = req.value.trim();
        if trimmed_val.is_empty() {
            return None;
        }
        let now_ms = current_epoch_ms();
        let content_digest = AutoRefineTriggerState::content_digest(trimmed_val);
        let cooldown_ms = self.config.loop_cfg.auto_refine_cooldown_ms;
        let allowed = self
            .auto_refine_state
            .read()
            .map(|st| {
                st.branch_version == req.expected_branch_version
                    && st.should_distill_now(now_ms, cooldown_ms, req.force_reason)
                    && !st.is_duplicate_digest(&content_digest)
            })
            .unwrap_or(false);
        if !allowed {
            return None;
        }
        let rev = cont.write().ok().and_then(|mut g| {
            g.distill_verified_lesson(req.key, trimmed_val, req.kind, req.scope, req.verifier_note)
                .ok()
                .flatten()
        })?;
        if let Ok(mut st) = self.auto_refine_state.write()
            && st.branch_version == req.expected_branch_version
        {
            st.mark_distilled(now_ms, content_digest);
        }
        let rev_id = rev.revision_id.clone();
        let diff = ContinualHarness::render_revision_diff(&rev);
        emit_auto_refine(
            self.stream_sink.as_ref(),
            auto_refine_events,
            AutoRefineEvent {
                phase: "distilled".into(),
                pass: req.pass,
                max_passes: req.max_passes,
                verifier_passed: true,
                summary: format!("{} ({rev_id})", req.summary_prefix),
                revision_id: Some(rev_id.clone()),
                details: Some(diff),
            },
        );
        Some(rev_id)
    }

    /// Attaches shared mid-turn steering & follow-up queues so an interactive TUI or
    /// remote Web Console can steer/queue messages live while a turn is running.
    pub fn with_live_queues(
        mut self,
        steering: Arc<Mutex<VecDeque<String>>>,
        followup: Arc<Mutex<VecDeque<String>>>,
    ) -> Self {
        self.live_steering = Some(steering);
        self.live_followup = Some(followup);
        self
    }

    /// Attaches an optional downstream UI stream callback for live token, thinking & tool lifecycle rendering.
    pub fn with_stream_sink(mut self, sink: StreamSink) -> Self {
        self.stream_sink = Some(sink);
        self
    }

    /// Attaches an external cooperative cancellation signal (`Esc`/`Ctrl+C`) that cleanly
    /// aborts in-flight HTTP/SSE streams & tool execution and repairs dangling tool calls.
    pub fn with_abort_signal(mut self, sig: AbortSignal) -> Self {
        self.external_abort = Some(sig);
        self
    }

    fn is_externally_aborted(&self) -> bool {
        self.external_abort.as_ref().is_some_and(|rx| *rx.borrow())
    }

    pub fn push_steering(&mut self, msg: impl Into<String>) {
        self.steering_queue.push_back(msg.into());
    }

    pub fn push_followup(&mut self, msg: impl Into<String>) {
        self.followup_queue.push_back(msg.into());
    }

    pub fn context_manager_mut(&mut self) -> &mut ContextManager {
        &mut self.context_mgr
    }

    pub async fn run_turn(
        &mut self,
        user_prompt: &str,
        active_goal: Option<&str>,
    ) -> Result<LoopTurnOutcome> {
        let session_arc = Arc::clone(&self.session);
        let res = CURRENT_SESSION
            .scope(session_arc, self.run_turn_inner(user_prompt, active_goal))
            .await;
        if res.is_err() && self.is_externally_aborted() {
            self.auto_pause_active_goal();
        }
        res
    }

    async fn run_turn_inner(
        &mut self,
        user_prompt: &str,
        active_goal: Option<&str>,
    ) -> Result<LoopTurnOutcome> {
        let prompt_clean = if self.config.security.operations_only_chat {
            redact_operations_only(user_prompt)
        } else {
            user_prompt.to_string()
        };

        let (initial_goal_snapshot, goal_workspace) = if let Some(ref gs) = self.goal_store {
            if let Ok(mut g) = gs.write() {
                g.reload_from_disk();
                let snap = g.current().map(|r| (r.id.clone(), r.status, r.updated_ms));
                let ws = g
                    .path()
                    .parent()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| self.workspace.clone());
                (snap, ws)
            } else {
                (None, self.workspace.clone())
            }
        } else {
            (None, self.workspace.clone())
        };
        let goal_was_active_at_start = initial_goal_snapshot
            .as_ref()
            .is_some_and(|(_, st, _)| *st == GoalStatus::Active);
        let mut goal_changed_this_turn = false;
        let mut prev_ws_fp = if self.goal_store.is_some() {
            Some(compute_workspace_activity_fingerprint(&goal_workspace))
        } else {
            None
        };
        let mut round_noop_call_ids: BTreeSet<String> = BTreeSet::new();

        if let Some(goal) = active_goal {
            self.context_mgr
                .add_immutable_directive(format!("ACTIVE GOAL: {goal}"));
        } else if let Some(obj) = self.active_goal_objective() {
            self.context_mgr
                .add_immutable_directive(format!("ACTIVE GOAL: {obj}"));
        }

        {
            let mut s = self
                .session
                .write()
                .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
            s.append("message", "user", &prompt_clean, None, BTreeMap::new())?;
        }

        let turn_branch_version = self
            .auto_refine_state
            .read()
            .map(|st| st.branch_version)
            .unwrap_or(0);
        let mut all_tool_results = Vec::new();
        let mut all_ttsr = Vec::new();
        let mut anti_defeatism_nudges = 0;
        let mut any_compacted = false;
        let mut overflow_recoveries = 0;
        let mut loop_guard_breaks = 0;
        let mut auto_refined_once = false;
        let mut auto_refine_passes: usize = 0;
        let mut auto_refine_events: Vec<AutoRefineEvent> = Vec::new();
        let mut last_failed_fingerprint: Option<String> = None;
        let mut last_failed_verifier_cmd: Option<String> = None;
        let mut last_failure_sig: Option<(String, i32, String)> = None;
        let mut mutating_tool_ran_since_failure = false;
        let mut auto_review_requested = false;
        let mut pre_review_final_response: Option<String> = None;
        let mut total_usage = TokenUsage::default();
        let mut final_response = String::new();
        let mut loop_guard = ToolCallLoopGuard::default();
        let max_turns = self.config.loop_cfg.max_turns.max(1);
        let mut goal_rounds_executed: usize = 0;
        let mut round_tool_start_idx: usize = 0;

        let effective_tier = resolve_harness_tier(
            &self.config.loop_cfg.mode,
            &self.config.loop_cfg.harness_tier,
            &self.config.provider.name,
            &self.config.provider.model,
        );
        let is_frontier = effective_tier == "frontier";
        let use_progressive_tools = is_frontier && self.config.loop_cfg.progressive_tool_disclosure;

        // FreeHand-inspired cryptographically guarded working context projection + out-of-band CallTrace
        let (sess_dir, sess_id) = {
            let s = self
                .session
                .read()
                .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
            (s.session_dir(), s.session_id().to_string())
        };
        let mut working_ctx = if self.config.loop_cfg.enable_self_editable_context {
            Some(WorkingContextBridge::new(&sess_dir, &sess_id))
        } else {
            None
        };
        let mut call_trace = if self.config.loop_cfg.enable_call_trace {
            CallTrace::open(CallTrace::default_dir_for_session(&sess_id)).ok()
        } else {
            None
        };
        let mut edited_history_override: Option<Vec<ChatMessage>> = None;
        let mut base_cursor: usize = 0;
        let mut last_context_tokens: usize = 0;
        let mut anchored_prompt_tokens: Option<(usize, usize)> = self
            .initial_prompt_anchor
            .map(|a| (a.prompt_tokens, a.history_len));
        let pricing_opt =
            lookup_model_pricing(&self.config.provider.name, &self.config.provider.model);

        for turn in 1..=max_turns {
            // Hard spend cap guard (`loop.max_cost_usd`)
            if self.config.loop_cfg.max_cost_usd.is_finite()
                && self.config.loop_cfg.max_cost_usd > 0.0
                && total_usage.estimated_cost_usd >= self.config.loop_cfg.max_cost_usd
            {
                self.auto_pause_active_goal();
                let note = format!(
                    "[harness] stopped: reached max_cost_usd cap (${:.2} / ${:.2})",
                    total_usage.estimated_cost_usd, self.config.loop_cfg.max_cost_usd
                );
                if has_unresolved_auto_refine(auto_refine_passes, &auto_refine_events) {
                    let has_verifier_cmds = self
                        .config
                        .loop_cfg
                        .auto_refine_verifier_commands
                        .iter()
                        .any(|s| !s.trim().is_empty());
                    let stopped_max_passes = if auto_review_requested && !has_verifier_cmds {
                        1
                    } else {
                        self.config.loop_cfg.auto_refine_max_passes.clamp(1, 6)
                    };
                    emit_auto_refine(
                        self.stream_sink.as_ref(),
                        &mut auto_refine_events,
                        AutoRefineEvent {
                            phase: "stopped".into(),
                            pass: auto_refine_passes.max(1),
                            max_passes: stopped_max_passes,
                            verifier_passed: false,
                            summary: note.clone(),
                            revision_id: None,
                            details: None,
                        },
                    );
                }
                let cleaned = strip_auto_refine_ok_marker(&final_response);
                let out_response = if cleaned.is_empty() {
                    note
                } else {
                    format!("{cleaned}\n\n{note}")
                };
                let final_prompt_anchor =
                    anchored_prompt_tokens.map(|(prompt_tokens, history_len)| AnchoredTokenHint {
                        prompt_tokens,
                        history_len,
                    });
                self.initial_prompt_anchor = final_prompt_anchor;
                return Ok(LoopTurnOutcome {
                    final_response: out_response,
                    turns_executed: turn.saturating_sub(1),
                    tool_results: all_tool_results,
                    ttsr_triggers: all_ttsr,
                    anti_defeatism_nudges,
                    compacted: any_compacted,
                    overflow_recoveries,
                    loop_guard_breaks,
                    usage: total_usage,
                    final_context_tokens: last_context_tokens,
                    auto_refine_passes,
                    auto_refine_events,
                    goal_rounds_executed,
                    goal_status: self.current_goal_status(),
                    final_prompt_anchor,
                });
            }
            if self.is_externally_aborted() {
                self.auto_pause_active_goal();
                if let Ok(mut s) = self.session.write() {
                    let _ = s.repair_dangling_tool_calls();
                }
                return Err(ArahError::Runtime("turn cancelled by user".into()));
            }
            if let Some(ls) = &self.live_steering
                && let Ok(mut q) = ls.lock()
            {
                while let Some(m) = q.pop_front() {
                    self.steering_queue.push_back(m);
                }
            }
            if let Some(lf) = &self.live_followup
                && let Ok(mut q) = lf.lock()
            {
                while let Some(m) = q.pop_front() {
                    self.followup_queue.push_back(m);
                }
            }
            if let Some(ui) = &self.stream_sink {
                ui(StreamEvent::TurnStart { turn });
            }
            // Drain mid-turn steering messages
            while let Some(steer) = self.steering_queue.pop_front() {
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append(
                    "message",
                    "user",
                    format!("[STEERING] {steer}"),
                    None,
                    BTreeMap::new(),
                )?;
            }

            // Use budgeted model projection (`derive_model_messages`) so spilled multi-MB blobs
            // stay as compact head+tail stubs with `session://blob/<sha256>` recovery URIs!
            let base_history = {
                let s = self
                    .session
                    .read()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.derive_model_messages(None)?
            };
            let mut base_history_len = base_history.len();
            let live_drops = self
                .tape
                .read()
                .map(|t| t.live_drop_uids())
                .unwrap_or_default();

            // Detect model edits to `working_context.json` (SHA-256) and enforce 4 invariants!
            // Track `base_cursor` across turns so newly appended `[assistant, tool]` entries in
            // `SessionStore` are ALWAYS merged as `new_tail = &base_history[base_cursor..]` onto
            // `edited_history_override` (never dropping new tool results AND never reverting prunes!).
            let mut context_edited_by_model = false;
            let mut working_edit_note: Option<String> = None;
            let mut had_prior_override = false;
            let mut history = if let Some(ref mut wc) = working_ctx {
                let current_logical = if let Some(mut ov) = edited_history_override.take() {
                    if base_cursor <= base_history_len {
                        had_prior_override = true;
                        ov.extend_from_slice(&base_history[base_cursor..]);
                        ov
                    } else {
                        base_history.clone()
                    }
                } else {
                    base_history.clone()
                };
                base_cursor = base_history_len;

                let (next_hist, outcome) = wc.load_if_edited(&current_logical, &live_drops);
                match outcome {
                    ContextEditOutcome::Unchanged => {
                        if had_prior_override {
                            edited_history_override = Some(current_logical.clone());
                        }
                        let _ = wc.save_snapshot(&current_logical, turn == 1);
                        current_logical
                    }
                    ContextEditOutcome::Applied {
                        before_len,
                        after_len,
                        repinned_uids,
                        repaired_pairs,
                    } => {
                        context_edited_by_model = true;
                        let mut note = format!(
                            "[harness] applied working_context.json edit ({before_len} -> {after_len} msgs"
                        );
                        if !repinned_uids.is_empty() {
                            note.push_str(&format!(
                                "; re-pinned {} live tape UID(s)",
                                repinned_uids.len()
                            ));
                        }
                        if repaired_pairs > 0 {
                            note.push_str(&format!("; repaired {repaired_pairs} tool pair(s)"));
                        }
                        note.push(')');
                        working_edit_note = Some(note);
                        edited_history_override = Some(next_hist.clone());
                        anchored_prompt_tokens = None;
                        next_hist
                    }
                    ContextEditOutcome::Malformed(err_msg) => {
                        working_edit_note = Some(format!(
                            "[harness] working_context.json ignored ({err_msg}); keeping previous context"
                        ));
                        if had_prior_override {
                            edited_history_override = Some(current_logical.clone());
                        }
                        let _ = wc.save_snapshot(&current_logical, false);
                        current_logical
                    }
                }
            } else {
                base_cursor = base_history_len;
                base_history
            };

            let digest = if self.config.loop_cfg.enable_continual_refine {
                self.continual.as_ref().and_then(|c| {
                    c.read()
                        .ok()
                        .and_then(|g| g.render_digest(&prompt_clean, 6))
                })
            } else {
                None
            };

            let snapshot = self.pipeline.snapshot();
            let specs = snapshot.active_specs(use_progressive_tools);
            let tool_schema_tokens = ToolStepSnapshot::estimate_schema_tokens(&specs);

            // Calm operational telemetry meter at tail (NEVER emit % / ctx_win / max_turns
            // denominators that induce model context anxiety or premature stopping).
            let tail_meter: Option<String> = if self.config.loop_cfg.emit_resource_meter
                && (turn > 1 || working_edit_note.is_some())
            {
                let mut lines = Vec::new();
                if let Some(n) = working_edit_note.take() {
                    lines.push(n);
                }
                if turn > 1 {
                    let cost_seg = if pricing_opt.is_some() || total_usage.estimated_cost_usd > 0.0
                    {
                        format!(" | ${:.3}", total_usage.estimated_cost_usd)
                    } else {
                        String::new()
                    };
                    let hidden_tools = snapshot.specs().len().saturating_sub(specs.len());
                    let disc_seg = if hidden_tools > 0 {
                        format!(" | tools={}(+{hidden_tools} via tool_search)", specs.len())
                    } else {
                        String::new()
                    };
                    lines.push(format!(
                        "[harness] step {turn} | tape {}{cost_seg} | tier={effective_tier}{disc_seg}",
                        live_drops.len()
                    ));
                }
                if lines.is_empty() {
                    None
                } else {
                    Some(lines.join("\n"))
                }
            } else {
                None
            };

            let tail_notes: Vec<String> = tail_meter.iter().cloned().collect();
            let anchor =
                anchored_prompt_tokens.map(|(prompt_tokens, history_len)| AnchoredTokenHint {
                    prompt_tokens,
                    history_len,
                });
            let prefix_est: usize =
                ContextManager::estimate_tokens(self.context_mgr.stable_prefix())
                    + 4
                    + if self.context_mgr.immutable_directives().is_empty() {
                        0
                    } else {
                        self.context_mgr
                            .immutable_directives()
                            .iter()
                            .map(|d| ContextManager::estimate_tokens(d) + 2)
                            .sum::<usize>()
                            + 16
                    }
                    + digest
                        .as_deref()
                        .map_or(0, |d| ContextManager::estimate_tokens(d) + 4)
                    + tail_notes
                        .iter()
                        .map(|t| ContextManager::estimate_tokens(t) + 4)
                        .sum::<usize>();
            let est_before = ContextManager::estimate_history_tokens(&history)
                .saturating_add(tool_schema_tokens)
                .saturating_add(prefix_est);
            let before_tokens = last_context_tokens.max(est_before).max(
                anchor
                    .filter(|a| a.history_len <= history.len())
                    .map_or(0, |a| a.prompt_tokens),
            );

            let mut ctx_res = self.context_mgr.build_context_with_anchor(
                &history,
                digest.as_deref(),
                &live_drops,
                tool_schema_tokens,
                false,
                &tail_notes,
                anchor,
            );
            last_context_tokens = ctx_res.estimated_tokens;
            if ctx_res.compacted
                && let Some(new_base) =
                    self.persist_compaction_result(&mut ctx_res, &live_drops, before_tokens, false)?
            {
                any_compacted = true;
                base_cursor = new_base.len();
                base_history_len = new_base.len();
                history = new_base;
                edited_history_override = None;
                anchored_prompt_tokens = None;
                last_context_tokens = ctx_res.estimated_tokens;
                if let Some(ref mut wc) = working_ctx {
                    wc.clear_edited_pending();
                    let _ = wc.save_snapshot(&history, false);
                }
                // Mode 2A: Synthesize rich, non-redundant compaction memory via
                // `ContinualHarness::distill_verified_lesson` + cooldown outside `StablePrefix`.
                if self.config.loop_cfg.enable_continual_refine
                    && self.config.loop_cfg.auto_refine_after_compaction
                    && !auto_refined_once
                {
                    let mut parts = Vec::new();
                    if let Some(goal) = active_goal.map(str::trim).filter(|s| !s.is_empty()) {
                        parts.push(format!(
                            "goal=\"{}\"",
                            clip_chars_head_tail(&goal.replace(['\r', '\n'], " "), 200)
                        ));
                    } else if !prompt_clean.trim().is_empty() {
                        parts.push(format!(
                            "prompt=\"{}\"",
                            clip_chars_head_tail(
                                &prompt_clean.trim().replace(['\r', '\n'], " "),
                                160
                            )
                        ));
                    }
                    if !all_tool_results.is_empty() {
                        parts.push(format!(
                            "tools=[{}]",
                            summarize_tool_outcomes(&all_tool_results)
                        ));
                    }
                    if !ctx_res.preserved_tape_uids.is_empty() {
                        parts.push(format!(
                            "live_tape_uids=[{}]",
                            ctx_res.preserved_tape_uids.join(", ")
                        ));
                    }
                    let summary_val = if parts.is_empty() {
                        "Context compacted; verify all claims and receipts before concluding."
                            .to_string()
                    } else {
                        format!(
                            "Compaction memory: {}; verify claims before concluding.",
                            parts.join("; ")
                        )
                    };
                    let note = format!(
                        "auto-distilled after compaction (preserved {} tape UID(s), {} tool result(s))",
                        ctx_res.preserved_tape_uids.len(),
                        all_tool_results.len()
                    );
                    if self
                        .try_distill_lesson(
                            DistillRequest {
                                key: "session.compaction_anchor",
                                value: &summary_val,
                                kind: EntryKind::Memory,
                                scope: EntryScope::Local,
                                verifier_note: &note,
                                summary_prefix: "Auto-distilled compaction memory",
                                pass: auto_refine_passes.max(1),
                                max_passes: self.config.loop_cfg.auto_refine_max_passes.clamp(1, 6),
                                force_reason: Some("compaction"),
                                expected_branch_version: turn_branch_version,
                            },
                            &mut auto_refine_events,
                        )
                        .is_some()
                    {
                        auto_refined_once = true;
                    }
                }
            }

            // True mid-stream TTSR interceptor + cooperative AbortSignal!
            let mut overflow_retried = false;
            let mut edit_rollback_retried = false;
            let (resp, stream_ttsr_hits) = loop {
                let (abort_tx, abort_rx) = watch::channel(self.is_externally_aborted());
                // Forward external UI cancel signal into this turn's provider abort channel!
                let ext_bridge = self.external_abort.clone().map(|mut ext_rx| {
                    let tx_fwd = abort_tx.clone();
                    tokio::spawn(async move {
                        loop {
                            if *ext_rx.borrow() {
                                let _ = tx_fwd.send(true);
                                break;
                            }
                            if ext_rx.changed().await.is_err() {
                                break;
                            }
                        }
                    })
                });
                let stream_buf = Arc::new(Mutex::new(String::new()));
                let stream_hits: Arc<Mutex<Vec<TtsrMatch>>> = Arc::new(Mutex::new(Vec::new()));
                let marker_filter = if auto_review_requested {
                    Some(Arc::new(Mutex::new(AutoRefineMarkerFilter::new())))
                } else {
                    None
                };

                let sink: Option<StreamSink> = if self.config.loop_cfg.enable_ttsr
                    || self.stream_sink.is_some()
                {
                    let ttsr_c = Arc::clone(&self.ttsr);
                    let enable_ttsr = self.config.loop_cfg.enable_ttsr;
                    let buf_c = Arc::clone(&stream_buf);
                    let hits_c = Arc::clone(&stream_hits);
                    let ui_sink = self.stream_sink.clone();
                    let tx_c = abort_tx.clone();
                    let filter_c = marker_filter.clone();
                    Some(Arc::new(move |ev: StreamEvent| {
                        if let Some(ui) = &ui_sink {
                            if let (Some(mf), StreamEvent::TextDelta(t)) = (&filter_c, &ev) {
                                if let Ok(mut f) = mf.lock() {
                                    let cleaned = f.push(t);
                                    if !cleaned.is_empty() {
                                        ui(StreamEvent::TextDelta(cleaned));
                                    }
                                }
                            } else {
                                ui(ev.clone());
                            }
                        }
                        if !enable_ttsr {
                            return;
                        }
                        let piece = match &ev {
                            StreamEvent::TextDelta(t) | StreamEvent::ThinkingDelta(t) => t.as_str(),
                            StreamEvent::ToolCallDelta { args_delta, .. } => args_delta.as_str(),
                            StreamEvent::TurnStart { .. }
                            | StreamEvent::ToolStart { .. }
                            | StreamEvent::ToolEnd { .. }
                            | StreamEvent::AutoRefine { .. }
                            | StreamEvent::SubagentProgress { .. }
                            | StreamEvent::GoalProgress { .. }
                            | StreamEvent::Compaction { .. }
                            | StreamEvent::SwarmUpdate { .. } => "",
                        };
                        if piece.is_empty() {
                            return;
                        }
                        if let Ok(mut b) = buf_c.lock() {
                            b.push_str(piece);
                            if let Ok(mut engine) = ttsr_c.write() {
                                let matched = engine.scan(&b);
                                if !matched.is_empty() {
                                    let interrupt = matched
                                        .iter()
                                        .any(|m| m.severity == TtsrSeverity::Interrupt);
                                    if let Ok(mut h) = hits_c.lock() {
                                        h.extend(matched);
                                    }
                                    if interrupt {
                                        let _ = tx_c.send(true);
                                    }
                                }
                            }
                        }
                    }))
                } else {
                    None
                };

                let stream_res = self
                    .provider
                    .complete_streaming(&ctx_res.messages, &specs, sink, Some(abort_rx))
                    .await;
                if let Some(h) = ext_bridge {
                    h.abort();
                }
                match stream_res {
                    Ok(r) => {
                        if let (Some(mf), Some(ui)) = (&marker_filter, &self.stream_sink)
                            && let Ok(mut f) = mf.lock()
                        {
                            let tail = f.finish();
                            if !tail.is_empty() {
                                ui(StreamEvent::TextDelta(tail));
                            }
                        }
                        if let Some(ref mut wc) = working_ctx {
                            let _ = wc.mark_api_accepted(&history);
                        }
                        let hits = stream_hits.lock().map(|g| g.clone()).unwrap_or_default();
                        break (r, hits);
                    }
                    Err(err) => {
                        if self.is_externally_aborted() {
                            self.auto_pause_active_goal();
                            if let Ok(mut s) = self.session.write() {
                                let _ = s.repair_dangling_tool_calls();
                            }
                            return Err(ArahError::Runtime("turn cancelled by user".into()));
                        }
                        let hits = stream_hits.lock().map(|g| g.clone()).unwrap_or_default();
                        if !hits.is_empty() {
                            // Aborted mid-stream specifically by a TTSR Interrupt rule!
                            break (crate::providers::ModelResponse::text_only(""), hits);
                        }
                        let err_s = err.to_string();
                        // FreeHand safety net: if model edited working_context.json and provider
                        // rejected with HTTP 400/422/unpaired, automatically roll back to `.last_good`!
                        if !edit_rollback_retried
                            && working_ctx.as_ref().is_some_and(|w| w.is_edited_pending())
                            && (err_s.contains("400")
                                || err_s.contains("422")
                                || err_s.to_ascii_lowercase().contains("tool_call")
                                || err_s.to_ascii_lowercase().contains("tool_use"))
                            && let Some(ref mut wc) = working_ctx
                            && let Ok(Some(rolled)) = wc.rollback_to_last_good()
                        {
                            edit_rollback_retried = true;
                            history = rolled;
                            context_edited_by_model = false;
                            edited_history_override = if had_prior_override {
                                Some(history.clone())
                            } else {
                                None
                            };
                            base_cursor = base_history_len;
                            anchored_prompt_tokens = None;
                            let rb_note = format!(
                                "[harness] working_context.json edit rejected by provider ({}); rolled back to last good snapshot.",
                                err_s.chars().take(240).collect::<String>()
                            );
                            let rb_notes = vec![rb_note];
                            ctx_res = self.context_mgr.build_context_with_anchor(
                                &history,
                                digest.as_deref(),
                                &live_drops,
                                tool_schema_tokens,
                                false,
                                &rb_notes,
                                None,
                            );
                            continue;
                        }
                        if !overflow_retried && is_context_overflow_error(&err_s) {
                            overflow_retried = true;
                            overflow_recoveries += 1;
                            any_compacted = true;
                            let ov_before = last_context_tokens.max(before_tokens);
                            ctx_res = self.context_mgr.build_context_with_anchor(
                                &history,
                                digest.as_deref(),
                                &live_drops,
                                tool_schema_tokens,
                                true,
                                &tail_notes,
                                anchor,
                            );
                            if ctx_res.compacted
                                && let Some(new_base) = self.persist_compaction_result(
                                    &mut ctx_res,
                                    &live_drops,
                                    ov_before,
                                    true,
                                )?
                            {
                                base_cursor = new_base.len();
                                base_history_len = new_base.len();
                                history = new_base;
                                edited_history_override = None;
                                anchored_prompt_tokens = None;
                                last_context_tokens = ctx_res.estimated_tokens;
                                if let Some(ref mut wc) = working_ctx {
                                    wc.clear_edited_pending();
                                    let _ = wc.save_snapshot(&history, false);
                                }
                            }
                            continue;
                        }
                        return Err(err);
                    }
                }
            };

            total_usage.accumulate(&resp.usage);
            let prompt_toks = resp.usage.effective_prompt_tokens();
            if prompt_toks > 0 {
                last_context_tokens = prompt_toks as usize;
                anchored_prompt_tokens = Some((prompt_toks as usize, history.len()));
            }
            if let Some(ref mut ct) = call_trace {
                let _ = ct.record_request_with_tools(
                    turn,
                    &self.config.provider.name,
                    &self.config.provider.model,
                    effective_tier,
                    &specs,
                    &ctx_res.messages,
                    context_edited_by_model,
                    ctx_res.compacted,
                    &resp.usage,
                );
            }

            // Combine mid-stream TTSR hits + post-response scan over finalized tool calls
            let mut hits = stream_ttsr_hits;
            if self.config.loop_cfg.enable_ttsr
                && (!resp.content.is_empty() || !resp.tool_calls.is_empty())
            {
                let mut scan_blob = resp.content.clone();
                for tc in &resp.tool_calls {
                    scan_blob.push('\n');
                    scan_blob.push_str(&tc.name);
                    scan_blob.push(' ');
                    scan_blob.push_str(&tc.arguments.to_string());
                }
                let post_hits = self
                    .ttsr
                    .write()
                    .map(|mut t| t.scan(&scan_blob))
                    .unwrap_or_default();
                for h in post_hits {
                    if !hits.iter().any(|e| e.rule_id == h.rule_id) {
                        hits.push(h);
                    }
                }
            }

            if !hits.is_empty() {
                let has_interrupt = hits.iter().any(|h| h.severity == TtsrSeverity::Interrupt);
                let reminder_block: String = hits
                    .iter()
                    .map(|h| format!("[TTSR:{}] {}", h.rule_id, h.reminder))
                    .collect::<Vec<_>>()
                    .join("\n");
                all_ttsr.extend(hits);
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append("message", "system", reminder_block, None, BTreeMap::new())?;
                if has_interrupt && turn < max_turns {
                    continue;
                }
            }

            // Legacy anti-defeatism check when only a string `active_goal` (no active durable
            // `GoalStore`) is present and model stalls with no tool calls.
            let has_active_goal_store = self.goal_store.as_ref().is_some_and(|gs| {
                gs.write()
                    .ok()
                    .and_then(|mut g| {
                        g.reload_from_disk();
                        g.current().map(|r| r.status == GoalStatus::Active)
                    })
                    .unwrap_or(false)
            });
            if !has_active_goal_store
                && active_goal.is_some()
                && self.config.loop_cfg.anti_defeatism_goal_mode
                && resp.tool_calls.is_empty()
                && DEFEATIST_RE.is_match(&resp.content)
                && anti_defeatism_nudges < 2
                && turn < max_turns
            {
                anti_defeatism_nudges += 1;
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append(
                    "message",
                    "user",
                    "[AUTONOMOUS CONTINUATION] An active goal is in progress. Do not stop to present option menus: execute the best next verified step directly.",
                    None,
                    BTreeMap::new(),
                )?;
                continue;
            }

            let raw_content = if self.config.security.operations_only_chat {
                redact_operations_only(&resp.content)
            } else {
                resp.content.clone()
            };
            let had_auto_refine_ok = raw_content.contains(AUTO_REFINE_OK_MARKER);
            let content_to_store = if had_auto_refine_ok {
                strip_auto_refine_ok_marker(&raw_content)
            } else {
                raw_content
            };

            let limited_calls: Vec<_> = resp
                .tool_calls
                .into_iter()
                .take(self.config.loop_cfg.max_tool_calls_per_turn)
                .collect();

            // Cross-turn ToolCallLoopGuard: break identical repeated tool loops cleanly!
            // Give read-only polling tools a looser threshold (5) vs mutating tools (3) so frontier
            // models polling background compute/subagents aren't caged prematurely.
            let all_read_only = !limited_calls.is_empty()
                && limited_calls.iter().all(|c| {
                    snapshot
                        .get_spec(&c.name)
                        .is_some_and(|s| s.concurrency_safe)
                });
            let repeat_threshold = if is_frontier && all_read_only { 5 } else { 3 };
            if loop_guard.record_and_check(&limited_calls, repeat_threshold) && turn < max_turns {
                loop_guard_breaks += 1;
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append(
                    "message",
                    "user",
                    format!("[LOOP GUARD] You have repeated the exact same tool call {repeat_threshold} consecutive times. Change strategy, inspect diagnostics, or conclude with verified findings."),
                    None,
                    BTreeMap::new(),
                )?;
                continue;
            }

            // Persist assistant message including tool_calls + DeepSeek/Claude reasoning metadata.
            // `[AUTO_REFINE_OK]` is stripped before persistence so the internal sentinel never
            // leaks into SessionStore history.
            if !content_to_store.is_empty() || !limited_calls.is_empty() {
                let mut meta = BTreeMap::new();
                if !limited_calls.is_empty() {
                    meta.insert(
                        "tool_calls".to_string(),
                        serde_json::to_value(&limited_calls)?,
                    );
                }
                if let Some(rc) = &resp.reasoning_content {
                    meta.insert(
                        "reasoning_content".to_string(),
                        serde_json::Value::String(rc.clone()),
                    );
                }
                if let Some(sig) = &resp.thinking_signature {
                    meta.insert(
                        "thinking_signature".to_string(),
                        serde_json::Value::String(sig.clone()),
                    );
                }
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append("message", "assistant", &content_to_store, None, meta)?;
                if !content_to_store.is_empty() {
                    final_response = content_to_store;
                }
            } else if had_auto_refine_ok
                && let Some(pre) = pre_review_final_response.as_ref().filter(|s| !s.is_empty())
            {
                final_response = strip_auto_refine_ok_marker(pre);
            }

            if !limited_calls.is_empty() {
                for c in &limited_calls {
                    let goal_action = if c.name == "goal" {
                        c.arguments
                            .get("action")
                            .and_then(serde_json::Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase())
                    } else if c.name == "tool_invoke"
                        && c.arguments.get("name").and_then(serde_json::Value::as_str)
                            == Some("goal")
                    {
                        c.arguments
                            .get("arguments")
                            .and_then(|a| a.get("action"))
                            .and_then(serde_json::Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase())
                    } else {
                        None
                    };
                    if let Some(act) = goal_action {
                        if act == "get" {
                            round_noop_call_ids.insert(c.call_id.clone());
                        } else {
                            goal_changed_this_turn = true;
                        }
                    }
                }
                if let Some(ui) = &self.stream_sink {
                    for c in &limited_calls {
                        let args_preview = format_tool_args_preview(&c.name, &c.arguments);
                        ui(StreamEvent::ToolStart {
                            call_id: c.call_id.clone(),
                            name: c.name.clone(),
                            args_preview,
                        });
                    }
                }
                let batch_results = if let Some(mut ext_rx) = self.external_abort.clone() {
                    let exec_fut = self.pipeline.execute_batch(&snapshot, limited_calls);
                    tokio::select! {
                        res = exec_fut => res,
                        _ = async {
                            loop {
                                if *ext_rx.borrow() {
                                    break;
                                }
                                if ext_rx.changed().await.is_err() {
                                    std::future::pending::<()>().await;
                                }
                            }
                        } => {
                            self.auto_pause_active_goal();
                            // Repair unclosed tool_calls immediately so the next turn never gets HTTP 400!
                            if let Ok(mut s) = self.session.write() {
                                let _ = s.repair_dangling_tool_calls();
                            }
                            return Err(ArahError::Runtime("turn cancelled during tool execution".into()));
                        }
                    }
                } else {
                    self.pipeline.execute_batch(&snapshot, limited_calls).await
                };
                if batch_results.iter().any(|tr| {
                    tr.blocked_by.is_none()
                        && !snapshot
                            .get_spec(&tr.name)
                            .is_some_and(|s| s.concurrency_safe)
                }) {
                    mutating_tool_ran_since_failure = true;
                }
                let post_batch_live_drops: Vec<String> = self
                    .tape
                    .read()
                    .map(|t| t.live_drop_uids().into_iter().collect())
                    .unwrap_or_default();
                let mut conclude = false;
                {
                    let mut s = self
                        .session
                        .write()
                        .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                    for tr in &batch_results {
                        let compact_text = tr.to_compact_model_text();
                        let display_str = format_tool_output_for_display(
                            &tr.name,
                            &tr.output,
                            tr.error.as_deref(),
                        );
                        let display_capped =
                            cap_utf8_bytes(&display_str, MAX_TOOL_OUTPUT_FULL_BYTES);
                        let output_lines = if display_capped.is_empty() {
                            0
                        } else {
                            display_capped.lines().count()
                        };
                        if let Some(ui) = &self.stream_sink {
                            let diff = tr
                                .output
                                .get("diff")
                                .and_then(serde_json::Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(ToString::to_string);
                            let preview_src = display_capped.trim();
                            let output_preview = if preview_src.is_empty() {
                                None
                            } else if preview_src.chars().count() > 240 {
                                let trunc: String = preview_src.chars().take(237).collect();
                                Some(format!("{trunc}..."))
                            } else {
                                Some(preview_src.to_string())
                            };
                            let output_full =
                                (!display_capped.is_empty()).then_some(display_capped);
                            ui(StreamEvent::ToolEnd {
                                call_id: tr.call_id.clone(),
                                name: tr.name.clone(),
                                ok: tr.ok,
                                blocked_by: tr.blocked_by.clone(),
                                elapsed_ms: tr.elapsed_ms,
                                summary: tr.error.clone().unwrap_or_else(|| {
                                    if tr.ok { "ok".into() } else { "error".into() }
                                }),
                                diff,
                                output_preview,
                                output_full,
                                output_lines,
                            });
                        }
                        if tr.conclude_turn {
                            conclude = true;
                        }
                        let mut meta = BTreeMap::new();
                        meta.insert(
                            "tool_call_id".to_string(),
                            serde_json::Value::String(tr.call_id.clone()),
                        );
                        meta.insert(
                            "tool_name".to_string(),
                            serde_json::Value::String(tr.name.clone()),
                        );
                        meta.insert("ok".to_string(), serde_json::Value::Bool(tr.ok));
                        meta.insert(
                            "elapsed_ms".to_string(),
                            serde_json::Value::from(tr.elapsed_ms),
                        );
                        meta.insert(
                            "output_lines".to_string(),
                            serde_json::Value::from(output_lines),
                        );
                        if let Some(blocked) = &tr.blocked_by {
                            meta.insert(
                                "blocked_by".to_string(),
                                serde_json::Value::String(blocked.clone()),
                            );
                        }
                        // Store compact model-facing JSON (saves ~15-25% tokens on every tool turn!)
                        s.append("message", "tool", compact_text, None, meta)?;
                    }
                    // Deferred `context_manage(compact_now)` checkpoint commit: append strictly
                    // AFTER all `role == "tool"` messages of this batch have closed the tool turn!
                    for tr in &batch_results {
                        if tr.ok
                            && (tr.name == "context_manage" || tr.name == "tool_invoke")
                            && tr
                                .output
                                .get("deferred_compaction")
                                .and_then(serde_json::Value::as_bool)
                                == Some(true)
                            && let Some(summary) =
                                tr.output.get("summary").and_then(serde_json::Value::as_str)
                        {
                            let mut uids: Vec<String> = tr
                                .output
                                .get("preserved_tape_uids")
                                .and_then(serde_json::Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(serde_json::Value::as_str)
                                        .map(ToString::to_string)
                                        .collect()
                                })
                                .unwrap_or_default();
                            // Include any live non-Markov Tape UIDs dropped by sibling tools
                            // that executed alongside or after `context_manage(compact_now)`.
                            for live_uid in &post_batch_live_drops {
                                if !uids.contains(live_uid) {
                                    uids.push(live_uid.clone());
                                }
                            }
                            let mut merged_summary = summary.to_string();
                            if batch_results.len() > 1 {
                                let mut sibling_lines = Vec::new();
                                for sib in &batch_results {
                                    if sib.call_id == tr.call_id {
                                        continue;
                                    }
                                    let compact_out = sib.to_compact_model_text();
                                    for m in TAPE_UID_RE.find_iter(&compact_out) {
                                        let cleaned = m.as_str().trim_end_matches(['.', ':']);
                                        if cleaned.len() > "tape:".len()
                                            && !uids.iter().any(|u| u == cleaned)
                                        {
                                            uids.push(cleaned.to_string());
                                        }
                                    }
                                    let compact_single = compact_out.replace(['\r', '\n'], " ");
                                    let status = if sib.ok { "ok" } else { "err" };
                                    let preview = if compact_single.chars().count() > 400 {
                                        let head: String =
                                            compact_single.chars().take(397).collect();
                                        format!("{head}...")
                                    } else {
                                        compact_single
                                    };
                                    sibling_lines
                                        .push(format!("- {} [{}]: {}", sib.name, status, preview));
                                }
                                if !sibling_lines.is_empty() {
                                    merged_summary
                                        .push_str("\n\n[Same-turn tool results preserved]\n");
                                    merged_summary.push_str(&sibling_lines.join("\n"));
                                }
                            }
                            let missing_uids: Vec<&str> = uids
                                .iter()
                                .map(String::as_str)
                                .filter(|u| !merged_summary.contains(*u))
                                .collect();
                            if !missing_uids.is_empty() {
                                merged_summary.push_str(&format!(
                                    "\nLive non-Markov tape UIDs: {}",
                                    missing_uids.join(", ")
                                ));
                            }
                            if let Some(anchor) = self
                                .swarm
                                .as_ref()
                                .and_then(|sw| sw.render_active_swarm_anchor())
                                && !merged_summary.contains("<active_swarm")
                            {
                                merged_summary.push_str("\n\n");
                                merged_summary.push_str(&anchor);
                            }
                            s.append_compaction_checkpoint(&merged_summary, &uids)?;
                            any_compacted = true;
                            edited_history_override = None;
                            anchored_prompt_tokens = None;
                            base_cursor = 0;
                            if let Some(ref mut wc) = working_ctx {
                                wc.clear_edited_pending();
                            }
                        }
                    }
                }
                all_tool_results.extend(batch_results);
                if conclude {
                    let final_prompt_anchor =
                        anchored_prompt_tokens.map(|(prompt_tokens, history_len)| {
                            AnchoredTokenHint {
                                prompt_tokens,
                                history_len,
                            }
                        });
                    self.initial_prompt_anchor = final_prompt_anchor;
                    return Ok(LoopTurnOutcome {
                        final_response: strip_auto_refine_ok_marker(&final_response),
                        turns_executed: turn,
                        tool_results: all_tool_results,
                        ttsr_triggers: all_ttsr,
                        anti_defeatism_nudges,
                        compacted: any_compacted,
                        overflow_recoveries,
                        loop_guard_breaks,
                        usage: total_usage,
                        final_context_tokens: last_context_tokens,
                        auto_refine_passes,
                        auto_refine_events,
                        goal_rounds_executed,
                        goal_status: self.current_goal_status(),
                        final_prompt_anchor,
                    });
                }
                continue;
            }

            // P1-2 Fix: Drain live mid-turn steering BEFORE concluding direct-text / BYOS turns
            // so user steering notes queued during streaming are NEVER silently dropped!
            if let Some(ls) = &self.live_steering
                && let Ok(mut q) = ls.lock()
            {
                while let Some(m) = q.pop_front() {
                    self.steering_queue.push_back(m);
                }
            }
            if !self.steering_queue.is_empty() {
                continue;
            }

            // Mode 1: Post-Turn Verifier Auto-Refine (runs on settled turn BEFORE draining live_followup!)
            let within_cost_budget = !(self.config.loop_cfg.max_cost_usd.is_finite()
                && self.config.loop_cfg.max_cost_usd > 0.0
                && total_usage.estimated_cost_usd >= self.config.loop_cfg.max_cost_usd);

            // Durable `/goal` Continuation Driver: keeps autonomous runs driving forward across
            // premature pauses until `goal(complete)` / `goal(block)` is called, `max_rounds` is
            // reached, or `goal_stall_limit` consecutive zero-progress rounds occur.
            if let Some(ref gs) = self.goal_store
                && !self.is_externally_aborted()
                && within_cost_budget
                && turn < max_turns
            {
                let goal_still_active = {
                    let mut g = gs
                        .write()
                        .map_err(|_| ArahError::Runtime("goal store lock poisoned".into()))?;
                    g.reload_from_disk();
                    let cur_snap = g.current().map(|r| (r.id.clone(), r.status, r.updated_ms));
                    if cur_snap != initial_goal_snapshot {
                        goal_changed_this_turn = true;
                    }
                    g.current().is_some_and(|r| r.status == GoalStatus::Active)
                };
                if goal_still_active {
                    let round_slice = &all_tool_results[round_tool_start_idx..];
                    let mut activity_digest =
                        compute_round_activity_digest(round_slice, &round_noop_call_ids);
                    round_tool_start_idx = all_tool_results.len();
                    round_noop_call_ids.clear();
                    if activity_digest.is_empty() {
                        let curr_ws_fp = compute_workspace_activity_fingerprint(&goal_workspace);
                        let ws_changed = prev_ws_fp
                            .as_deref()
                            .is_some_and(|prev| prev != curr_ws_fp.as_str());
                        if ws_changed
                            || crate::byos::is_byos_provider_name(&self.config.provider.name)
                        {
                            prev_ws_fp = Some(curr_ws_fp.clone());
                            activity_digest =
                                compute_byos_round_activity_digest(&curr_ws_fp, &final_response);
                        }
                    } else {
                        prev_ws_fp = Some(compute_workspace_activity_fingerprint(&goal_workspace));
                    }

                    let (rounds_used, stall_count, goal_max_rounds, goal_brief) = {
                        let mut g = gs
                            .write()
                            .map_err(|_| ArahError::Runtime("goal store lock poisoned".into()))?;
                        let (r_used, s_cnt) = g.record_round_activity(&activity_digest)?;
                        let max_r = g
                            .current()
                            .map(|r| r.max_rounds)
                            .unwrap_or(self.config.loop_cfg.goal_max_rounds);
                        let brief = g.render_goal_brief();
                        (r_used, s_cnt, max_r, brief)
                    };
                    goal_rounds_executed += 1;
                    let stall_limit = self.config.loop_cfg.goal_stall_limit.clamp(1, 10);

                    if rounds_used >= goal_max_rounds {
                        self.auto_pause_active_goal();
                        if let Some(ui) = &self.stream_sink {
                            ui(StreamEvent::GoalProgress {
                                round: rounds_used,
                                max_rounds: goal_max_rounds,
                                status: "max_rounds".to_string(),
                                summary: format!(
                                    "Goal reached max rounds ({rounds_used}/{goal_max_rounds}) without explicit completion."
                                ),
                            });
                        }
                    } else if stall_count >= stall_limit {
                        self.auto_pause_active_goal();
                        if let Some(ui) = &self.stream_sink {
                            ui(StreamEvent::GoalProgress {
                                round: rounds_used,
                                max_rounds: goal_max_rounds,
                                status: "stalled".to_string(),
                                summary: format!(
                                    "Goal stopped after {stall_count} consecutive zero-progress round(s) (limit {stall_limit})."
                                ),
                            });
                        }
                    } else {
                        let eff_cap = self.context_mgr.effective_compact_cap();
                        let goal_compact_trigger = ((eff_cap as f64) * 0.65) as usize;
                        if last_context_tokens > goal_compact_trigger {
                            let cur_base = {
                                let s = self.session.read().map_err(|_| {
                                    ArahError::Runtime("session lock poisoned".into())
                                })?;
                                s.derive_model_messages(None)?
                            };
                            let before_goal_comp = last_context_tokens;
                            let mut comp_res = self.context_mgr.build_context_with_anchor(
                                &cur_base,
                                None,
                                &live_drops,
                                tool_schema_tokens,
                                true,
                                &[],
                                None,
                            );
                            if comp_res.compacted
                                && let Some(new_base) = self.persist_compaction_result(
                                    &mut comp_res,
                                    &live_drops,
                                    before_goal_comp,
                                    false,
                                )?
                            {
                                any_compacted = true;
                                base_cursor = new_base.len();
                                edited_history_override = None;
                                anchored_prompt_tokens = None;
                                last_context_tokens = comp_res.estimated_tokens;
                                if let Some(ref mut wc) = working_ctx {
                                    wc.clear_edited_pending();
                                    let _ = wc.save_snapshot(&new_base, false);
                                }
                            }
                        }

                        if let Some(ui) = &self.stream_sink {
                            ui(StreamEvent::GoalProgress {
                                round: rounds_used,
                                max_rounds: goal_max_rounds,
                                status: "continuing".to_string(),
                                summary: format!(
                                    "Goal round {rounds_used}/{goal_max_rounds} continuing autonomously."
                                ),
                            });
                        }

                        let brief_section =
                            goal_brief.map(|b| format!("\n\n{b}")).unwrap_or_default();
                        let continuation_msg = format!(
                            "<goal_round round=\"{rounds_used}\">\nGoal round {rounds_used} is active. Do NOT pause, ask permission, shrink scope, or stop due to context length (compaction is automatic). Verify actual workspace state, execute the next concrete step toward the full objective, and call `goal(action=\"complete\", summary=...)` ONLY after direct evidence confirms every requirement is satisfied (or `goal(action=\"block\", reason=...)` if genuinely blocked).{brief_section}\n</goal_round>"
                        );
                        let mut s = self
                            .session
                            .write()
                            .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                        s.append(
                            "message",
                            "user",
                            continuation_msg,
                            None,
                            goal_round_internal_meta(),
                        )?;
                        continue;
                    }
                }
            } else if self.goal_store.is_some()
                && (self.is_externally_aborted() || !within_cost_budget || turn >= max_turns)
            {
                self.auto_pause_active_goal();
            }

            if self.config.loop_cfg.auto_refine_turn_verification && !self.is_externally_aborted() {
                let max_passes = self.config.loop_cfg.auto_refine_max_passes.clamp(1, 6);
                if !within_cost_budget {
                    if has_unresolved_auto_refine(auto_refine_passes, &auto_refine_events) {
                        let has_verifier_cmds = self
                            .config
                            .loop_cfg
                            .auto_refine_verifier_commands
                            .iter()
                            .any(|s| !s.trim().is_empty());
                        let stopped_max_passes = if auto_review_requested && !has_verifier_cmds {
                            1
                        } else {
                            max_passes
                        };
                        emit_auto_refine(
                            self.stream_sink.as_ref(),
                            &mut auto_refine_events,
                            AutoRefineEvent {
                                phase: "stopped".into(),
                                pass: auto_refine_passes.max(1),
                                max_passes: stopped_max_passes,
                                verifier_passed: false,
                                summary: format!(
                                    "Auto-refine stopped: reached max_cost_usd cap (${:.2} / ${:.2})",
                                    total_usage.estimated_cost_usd,
                                    self.config.loop_cfg.max_cost_usd
                                ),
                                revision_id: None,
                                details: None,
                            },
                        );
                    }
                } else {
                    let cmds: Vec<String> = self
                        .config
                        .loop_cfg
                        .auto_refine_verifier_commands
                        .iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();

                    if !cmds.is_empty() {
                        // Case 1A: Deterministic verifier commands
                        let attempt_pass = auto_refine_passes + 1;
                        if let Some(sec_err) = self.check_verifier_security(&cmds) {
                            emit_auto_refine(
                                self.stream_sink.as_ref(),
                                &mut auto_refine_events,
                                AutoRefineEvent {
                                    phase: "stopped".into(),
                                    pass: attempt_pass,
                                    max_passes,
                                    verifier_passed: false,
                                    summary: "Auto-refine verifier blocked by security policy"
                                        .into(),
                                    revision_id: None,
                                    details: Some(sec_err),
                                },
                            );
                        } else {
                            let mut guard_block: Option<(String, String)> = None;
                            for (idx, cmd) in cmds.iter().enumerate() {
                                let guard_req = ToolCallRequest {
                                    call_id: format!("autorefine_guard_{idx}"),
                                    name: "shell_run".into(),
                                    arguments: serde_json::json!({ "command": cmd }),
                                };
                                if let Err((guard_id, reason)) =
                                    self.pipeline.evaluate_guards(&snapshot, &guard_req).await
                                {
                                    guard_block = Some((guard_id, reason));
                                    break;
                                }
                            }
                            if let Some((guard_id, reason)) = guard_block {
                                let summary = format!(
                                    "Auto-refine verifier blocked by guard '{guard_id}': {reason}"
                                );
                                emit_auto_refine(
                                    self.stream_sink.as_ref(),
                                    &mut auto_refine_events,
                                    AutoRefineEvent {
                                        phase: "stopped".into(),
                                        pass: attempt_pass,
                                        max_passes,
                                        verifier_passed: false,
                                        summary,
                                        revision_id: None,
                                        details: Some(reason),
                                    },
                                );
                            } else {
                                let worktree_fp = capture_workspace_fingerprint_async(
                                    self.workspace.clone(),
                                    self.external_abort.clone(),
                                )
                                .await?;
                                let unchanged_since_failure = auto_refine_passes > 0
                                    && matches!(
                                        (&worktree_fp, &last_failed_fingerprint),
                                        (Some(curr), Some(prev)) if curr == prev
                                    );
                                if unchanged_since_failure {
                                    emit_auto_refine(
                                        self.stream_sink.as_ref(),
                                        &mut auto_refine_events,
                                        AutoRefineEvent {
                                            phase: "stopped".into(),
                                            pass: attempt_pass,
                                            max_passes,
                                            verifier_passed: false,
                                            summary: "Workspace unchanged since last verifier failure; stopping auto-refine to prevent spin".into(),
                                            revision_id: None,
                                            details: worktree_fp
                                                .map(|fp| format!("worktree_fingerprint={fp}")),
                                        },
                                    );
                                } else {
                                    emit_auto_refine(
                                        self.stream_sink.as_ref(),
                                        &mut auto_refine_events,
                                        AutoRefineEvent {
                                            phase: "checking".into(),
                                            pass: attempt_pass,
                                            max_passes,
                                            verifier_passed: false,
                                            summary: format!(
                                                "Running {} verifier gate(s)",
                                                cmds.len()
                                            ),
                                            revision_id: None,
                                            details: Some(cmds.join("\n")),
                                        },
                                    );

                                    let gate_timeout_s =
                                        self.config.loop_cfg.auto_refine_gate_timeout_s;
                                    let mut combined_log = String::new();
                                    let mut failed_gate: Option<(String, i32, bool, String)> = None;

                                    for cmd in &cmds {
                                        if self.is_externally_aborted() {
                                            return Err(ArahError::Runtime(
                                                "turn cancelled during auto-refine verification"
                                                    .into(),
                                            ));
                                        }
                                        let out = run_verifier_command(
                                            cmd,
                                            &self.workspace,
                                            gate_timeout_s,
                                            &self.config.provider.api_key_env,
                                            self.external_abort.clone(),
                                        )
                                        .await?;
                                        let mut cmd_out = String::new();
                                        if !out.stdout.is_empty() {
                                            cmd_out.push_str(&out.stdout);
                                        }
                                        if !out.stderr.is_empty() {
                                            if !cmd_out.is_empty() && !cmd_out.ends_with('\n') {
                                                cmd_out.push('\n');
                                            }
                                            cmd_out.push_str(&out.stderr);
                                        }
                                        let timeout_tag =
                                            if out.timed_out { " [timed_out]" } else { "" };
                                        if !combined_log.is_empty() {
                                            combined_log.push('\n');
                                        }
                                        combined_log.push_str(&format!(
                                            "$ {cmd}\nexit={}{timeout_tag}\n{}",
                                            out.exit_code, cmd_out
                                        ));
                                        if out.timed_out || out.exit_code != 0 {
                                            failed_gate = Some((
                                                cmd.clone(),
                                                out.exit_code,
                                                out.timed_out,
                                                cmd_out,
                                            ));
                                            break;
                                        }
                                    }

                                    if let Some((cmd, exit_code, timed_out, fail_out)) = failed_gate
                                    {
                                        let post_fail_fp = capture_workspace_fingerprint_async(
                                            self.workspace.clone(),
                                            self.external_abort.clone(),
                                        )
                                        .await?;
                                        last_failed_fingerprint = post_fail_fp.or(worktree_fp);
                                        let fail_hash =
                                            AutoRefineTriggerState::content_digest(&fail_out);
                                        let cur_failure_sig = (cmd.clone(), exit_code, fail_hash);
                                        let identical_failure_no_edits = auto_refine_passes > 0
                                            && !mutating_tool_ran_since_failure
                                            && last_failure_sig.as_ref() == Some(&cur_failure_sig);
                                        last_failure_sig = Some(cur_failure_sig);
                                        last_failed_verifier_cmd = Some(cmd.clone());
                                        mutating_tool_ran_since_failure = false;

                                        if identical_failure_no_edits {
                                            emit_auto_refine(
                                                self.stream_sink.as_ref(),
                                                &mut auto_refine_events,
                                                AutoRefineEvent {
                                                    phase: "stopped".into(),
                                                    pass: attempt_pass,
                                                    max_passes,
                                                    verifier_passed: false,
                                                    summary: format!(
                                                        "Verifier `{cmd}` repeated identical failure with no workspace edits; stopping auto-refine to prevent spin"
                                                    ),
                                                    revision_id: None,
                                                    details: Some(combined_log),
                                                },
                                            );
                                        } else if auto_refine_passes < max_passes
                                            && turn < max_turns
                                        {
                                            let timeout_note =
                                                if timed_out { ", timed out" } else { "" };
                                            emit_auto_refine(
                                                self.stream_sink.as_ref(),
                                                &mut auto_refine_events,
                                                AutoRefineEvent {
                                                    phase: "retrying".into(),
                                                    pass: attempt_pass,
                                                    max_passes,
                                                    verifier_passed: false,
                                                    summary: format!(
                                                        "Verifier `{cmd}` failed (exit {exit_code}{timeout_note}); refining pass {attempt_pass}/{max_passes}"
                                                    ),
                                                    revision_id: None,
                                                    details: Some(combined_log),
                                                },
                                            );
                                            auto_refine_passes += 1;
                                            let header = format!(
                                                "[AUTO-REFINE VERIFIER FAILED pass {attempt_pass}/{max_passes}]\nCommand: `{cmd}` (exit {exit_code}{timeout_note})\nFix the root cause directly without weakening tests or skipping verification, then provide a concise verified answer.\n\nVerifier output:\n"
                                            );
                                            let avail = MAX_AUTO_REFINE_PROMPT_CHARS
                                                .saturating_sub(header.chars().count());
                                            let clipped = clip_chars_head_tail(&fail_out, avail);
                                            let retry_msg = format!("{header}{clipped}");
                                            let mut s = self.session.write().map_err(|_| {
                                                ArahError::Runtime("session lock poisoned".into())
                                            })?;
                                            s.append(
                                                "message",
                                                "user",
                                                retry_msg,
                                                None,
                                                auto_refine_internal_meta(),
                                            )?;
                                            continue;
                                        } else {
                                            emit_auto_refine(
                                                self.stream_sink.as_ref(),
                                                &mut auto_refine_events,
                                                AutoRefineEvent {
                                                    phase: "stopped".into(),
                                                    pass: attempt_pass,
                                                    max_passes,
                                                    verifier_passed: false,
                                                    summary: format!(
                                                        "Verifier `{cmd}` still failing after {auto_refine_passes}/{max_passes} pass(es)"
                                                    ),
                                                    revision_id: None,
                                                    details: Some(combined_log),
                                                },
                                            );
                                        }
                                    } else {
                                        emit_auto_refine(
                                            self.stream_sink.as_ref(),
                                            &mut auto_refine_events,
                                            AutoRefineEvent {
                                                phase: "passed".into(),
                                                pass: attempt_pass,
                                                max_passes,
                                                verifier_passed: true,
                                                summary: format!(
                                                    "All {} verifier gate(s) passed",
                                                    cmds.len()
                                                ),
                                                revision_id: None,
                                                details: Some(combined_log),
                                            },
                                        );
                                        if auto_refine_passes > 0 {
                                            let failed_cmd = last_failed_verifier_cmd
                                                .as_deref()
                                                .unwrap_or_else(|| cmds[0].as_str());
                                            let tool_summary = if all_tool_results.is_empty() {
                                                "direct_edit".to_string()
                                            } else {
                                                summarize_tool_outcomes(&all_tool_results)
                                            };
                                            let resp_excerpt = clip_chars_head_tail(
                                                &final_response.replace(['\r', '\n'], " "),
                                                200,
                                            );
                                            let lesson = format!(
                                                "Verified recovery after `{failed_cmd}` failed: passed all {} verifier gate(s) on pass {auto_refine_passes}/{max_passes} (tools=[{tool_summary}]; summary=\"{resp_excerpt}\").",
                                                cmds.len()
                                            );
                                            let note = format!(
                                                "auto-refine recovery verified by {} gate(s) on pass {auto_refine_passes}",
                                                cmds.len()
                                            );
                                            self.try_distill_lesson(
                                                DistillRequest {
                                                    key: "auto_refine.recovery",
                                                    value: &lesson,
                                                    kind: EntryKind::Memory,
                                                    scope: EntryScope::Local,
                                                    verifier_note: &note,
                                                    summary_prefix: "Distilled verified recovery lesson",
                                                    pass: attempt_pass,
                                                    max_passes,
                                                    force_reason: None,
                                                    expected_branch_version: turn_branch_version,
                                                },
                                                &mut auto_refine_events,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    } else if auto_review_requested {
                        // Case 1B completion: self-review pass finished
                        emit_auto_refine(
                            self.stream_sink.as_ref(),
                            &mut auto_refine_events,
                            AutoRefineEvent {
                                phase: "passed".into(),
                                pass: auto_refine_passes.max(1),
                                max_passes: 1,
                                verifier_passed: true,
                                summary: if had_auto_refine_ok {
                                    "Self-review pass 1/1 confirmed".into()
                                } else {
                                    "Self-review pass 1/1 completed with revisions".into()
                                },
                                revision_id: None,
                                details: None,
                            },
                        );
                    } else {
                        // Case 1B: No custom verifier commands; run a single cheap self-review pass
                        let did_real_work =
                            !all_tool_results.is_empty() || final_response.chars().count() > 200;
                        if auto_refine_passes == 0
                            && did_real_work
                            && !had_auto_refine_ok
                            && turn < max_turns
                        {
                            pre_review_final_response = Some(final_response.clone());
                            auto_refine_passes += 1;
                            auto_review_requested = true;
                            emit_auto_refine(
                                self.stream_sink.as_ref(),
                                &mut auto_refine_events,
                                AutoRefineEvent {
                                    phase: "checking".into(),
                                    pass: 1,
                                    max_passes: 1,
                                    verifier_passed: false,
                                    summary: "Running self-review pass 1/1".into(),
                                    revision_id: None,
                                    details: None,
                                },
                            );
                            let mut s = self
                                .session
                                .write()
                                .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                            s.append(
                                "message",
                                "user",
                                "[AUTO-REFINE REVIEW pass 1/1] Verify your edits, tool outputs, and claims against every requirement. Fix any real bug or omission directly with tools; otherwise reply with [AUTO_REFINE_OK] followed by a concise final confirmation.",
                                None,
                                auto_refine_internal_meta(),
                            )?;
                            continue;
                        }
                    }
                }
            }

            // Mode 2B: Periodic settled-turn continual harness distillation (`auto_refine_turn_interval`)
            if self.config.loop_cfg.enable_continual_refine && !self.is_externally_aborted() {
                let interval = self.config.loop_cfg.auto_refine_turn_interval.max(1);
                let interval_hit = self
                    .auto_refine_state
                    .write()
                    .map(|mut st| st.record_settled_turn(interval))
                    .unwrap_or(false);
                if interval_hit
                    && !all_tool_results.is_empty()
                    && all_tool_results.iter().all(|tr| tr.ok)
                {
                    let tool_summary = summarize_tool_outcomes(&all_tool_results);
                    let goal_anchor = active_goal
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| prompt_clean.trim());
                    let goal_clip =
                        clip_chars_head_tail(&goal_anchor.replace(['\r', '\n'], " "), 160);
                    let resp_clip =
                        clip_chars_head_tail(&final_response.replace(['\r', '\n'], " "), 200);
                    let lesson = format!(
                        "Verified trajectory (turn_interval={interval}): task=\"{goal_clip}\"; tools=[{tool_summary}]; outcome=\"{resp_clip}\""
                    );
                    let settled_count = self
                        .auto_refine_state
                        .read()
                        .map(|s| s.settled_turns)
                        .unwrap_or(interval);
                    let note = format!(
                        "periodic auto-refine after {settled_count} settled turn(s) ({} clean tool call(s))",
                        all_tool_results.len()
                    );
                    self.try_distill_lesson(
                        DistillRequest {
                            key: "session.verified_trajectory",
                            value: &lesson,
                            kind: EntryKind::Memory,
                            scope: EntryScope::Local,
                            verifier_note: &note,
                            summary_prefix: "Auto-distilled verified trajectory",
                            pass: auto_refine_passes.max(1),
                            max_passes: self.config.loop_cfg.auto_refine_max_passes.clamp(1, 6),
                            force_reason: None,
                            expected_branch_version: turn_branch_version,
                        },
                        &mut auto_refine_events,
                    );
                }
            }

            // Drain live follow-up prompts ONLY after the current turn has settled and passed Mode 1.
            if let Some(lf) = &self.live_followup
                && let Ok(mut q) = lf.lock()
            {
                while let Some(m) = q.pop_front() {
                    self.followup_queue.push_back(m);
                }
            }
            if let Some(followup) = self.followup_queue.pop_front() {
                auto_refine_passes = 0;
                auto_review_requested = false;
                last_failed_fingerprint = None;
                last_failure_sig = None;
                last_failed_verifier_cmd = None;
                mutating_tool_ran_since_failure = false;
                pre_review_final_response = None;
                let mut s = self
                    .session
                    .write()
                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                s.append("message", "user", followup, None, BTreeMap::new())?;
                continue;
            }

            if let Some(ref gs) = self.goal_store {
                let terminal_event: Option<(usize, usize, String, String)> = {
                    if let Ok(mut g) = gs.write() {
                        g.reload_from_disk();
                        let cur_snap = g.current().map(|r| (r.id.clone(), r.status, r.updated_ms));
                        if cur_snap != initial_goal_snapshot {
                            goal_changed_this_turn = true;
                        }
                        if goal_was_active_at_start || goal_changed_this_turn {
                            g.current()
                                .filter(|rec| {
                                    matches!(
                                        rec.status,
                                        GoalStatus::Completed | GoalStatus::Blocked
                                    )
                                })
                                .map(|rec| {
                                    let summary = match rec.status {
                                        GoalStatus::Completed => rec
                                            .completion_summary
                                            .clone()
                                            .unwrap_or_else(|| "Goal completed.".to_string()),
                                        GoalStatus::Blocked => rec
                                            .blocker_reason
                                            .clone()
                                            .unwrap_or_else(|| "Goal blocked.".to_string()),
                                        _ => String::new(),
                                    };
                                    (
                                        rec.rounds_used,
                                        rec.max_rounds,
                                        rec.status.as_str().to_string(),
                                        summary,
                                    )
                                })
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let (Some(ui), Some((round, max_rounds, status, summary))) =
                    (&self.stream_sink, terminal_event)
                {
                    ui(StreamEvent::GoalProgress {
                        round,
                        max_rounds,
                        status,
                        summary,
                    });
                }
            }

            let final_prompt_anchor =
                anchored_prompt_tokens.map(|(prompt_tokens, history_len)| AnchoredTokenHint {
                    prompt_tokens,
                    history_len,
                });
            self.initial_prompt_anchor = final_prompt_anchor;
            return Ok(LoopTurnOutcome {
                final_response: strip_auto_refine_ok_marker(&final_response),
                turns_executed: turn,
                tool_results: all_tool_results,
                ttsr_triggers: all_ttsr,
                anti_defeatism_nudges,
                compacted: any_compacted,
                overflow_recoveries,
                loop_guard_breaks,
                usage: total_usage,
                final_context_tokens: last_context_tokens,
                auto_refine_passes,
                auto_refine_events,
                goal_rounds_executed,
                goal_status: self.current_goal_status(),
                final_prompt_anchor,
            });
        }

        self.auto_pause_active_goal();
        let note = format!("[harness] stopped: reached max_turns limit ({max_turns})");
        if has_unresolved_auto_refine(auto_refine_passes, &auto_refine_events) {
            let has_verifier_cmds = self
                .config
                .loop_cfg
                .auto_refine_verifier_commands
                .iter()
                .any(|s| !s.trim().is_empty());
            let stopped_max_passes = if auto_review_requested && !has_verifier_cmds {
                1
            } else {
                self.config.loop_cfg.auto_refine_max_passes.clamp(1, 6)
            };
            emit_auto_refine(
                self.stream_sink.as_ref(),
                &mut auto_refine_events,
                AutoRefineEvent {
                    phase: "stopped".into(),
                    pass: auto_refine_passes.max(1),
                    max_passes: stopped_max_passes,
                    verifier_passed: false,
                    summary: format!("Auto-refine stopped: reached max_turns limit ({max_turns})"),
                    revision_id: None,
                    details: None,
                },
            );
        }
        let cleaned = strip_auto_refine_ok_marker(&final_response);
        let out_response = if cleaned.is_empty() {
            note
        } else {
            format!("{cleaned}\n\n{note}")
        };
        let final_prompt_anchor =
            anchored_prompt_tokens.map(|(prompt_tokens, history_len)| AnchoredTokenHint {
                prompt_tokens,
                history_len,
            });
        self.initial_prompt_anchor = final_prompt_anchor;
        Ok(LoopTurnOutcome {
            final_response: out_response,
            turns_executed: max_turns,
            tool_results: all_tool_results,
            ttsr_triggers: all_ttsr,
            anti_defeatism_nudges,
            compacted: any_compacted,
            overflow_recoveries,
            loop_guard_breaks,
            usage: total_usage,
            final_context_tokens: last_context_tokens,
            auto_refine_passes,
            auto_refine_events,
            goal_rounds_executed,
            goal_status: self.current_goal_status(),
            final_prompt_anchor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{MockProvider, ModelResponse};
    use tempfile::TempDir;

    #[tokio::test]
    async fn text_only_max_turns_cost_budget_and_late_abort_auto_pause_active_goal() {
        let tmp = TempDir::new().unwrap();
        let goal_store = Arc::new(RwLock::new(GoalStore::open(tmp.path())));
        goal_store
            .write()
            .unwrap()
            .set_objective("Complete long task", 5)
            .unwrap();

        let mut cfg = Config::default();
        cfg.loop_cfg.max_turns = 1;
        cfg.loop_cfg.auto_refine_turn_verification = false;
        cfg.loop_cfg.enable_continual_refine = false;

        let provider = Arc::new(MockProvider::new(vec![ModelResponse::text_only(
            "Working on step 1.",
        )]));
        let pipeline = Arc::new(ToolExecutionPipeline::new(None));
        let session = Arc::new(RwLock::new(
            SessionStore::open_or_create(tmp.path(), Some("s1"), "goal test").unwrap(),
        ));
        let tape = Arc::new(RwLock::new(TapeStore::new(
            tmp.path().join("blobs"),
            64 * 1024,
        )));
        let ctx_mgr = ContextManager::new("system", 128_000, 0.85);
        let ttsr = Arc::new(RwLock::new(TtsrEngine::new()));

        let mut loop_eng = AgentLoop::new(
            cfg.clone(),
            provider,
            Arc::clone(&pipeline),
            Arc::clone(&session),
            Arc::clone(&tape),
            ctx_mgr,
            Arc::clone(&ttsr),
            None,
        )
        .with_goal_store(Arc::clone(&goal_store));
        loop_eng.workspace = tmp.path().to_path_buf();

        let outcome = loop_eng
            .run_turn("Continue the goal", Some("Complete long task"))
            .await
            .unwrap();
        assert_eq!(outcome.turns_executed, 1);
        assert_eq!(outcome.goal_status.as_deref(), Some("paused"));
        assert_eq!(
            goal_store.read().unwrap().current().unwrap().status,
            GoalStatus::Paused
        );

        // Also verify max_cost_usd exhaustion on a text-only response auto-pauses an active goal!
        goal_store.write().unwrap().resume().unwrap();
        assert_eq!(
            goal_store.read().unwrap().current().unwrap().status,
            GoalStatus::Active
        );
        let mut cost_cfg = cfg.clone();
        cost_cfg.loop_cfg.max_turns = 4;
        cost_cfg.loop_cfg.max_cost_usd = 0.0001;
        let pricey_provider = Arc::new(MockProvider::new(vec![ModelResponse {
            content: "Partial text before cost cap.".into(),
            tool_calls: vec![],
            finish_reason: "stop".into(),
            reasoning_content: None,
            thinking_signature: None,
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
                estimated_cost_usd: 0.05,
                ..Default::default()
            },
        }]));
        let mut cost_loop = AgentLoop::new(
            cost_cfg,
            pricey_provider,
            Arc::clone(&pipeline),
            Arc::clone(&session),
            Arc::clone(&tape),
            ContextManager::new("system", 128_000, 0.85),
            Arc::clone(&ttsr),
            None,
        )
        .with_goal_store(Arc::clone(&goal_store));
        cost_loop.workspace = tmp.path().to_path_buf();

        let cost_out = cost_loop
            .run_turn("Keep going", Some("Complete long task"))
            .await
            .unwrap();
        assert_eq!(cost_out.goal_status.as_deref(), Some("paused"));
        assert_eq!(
            goal_store.read().unwrap().current().unwrap().status,
            GoalStatus::Paused
        );

        // Also verify late external_abort triggered right as a text-only response returns auto-pauses!
        struct LateAbortProvider {
            abort_tx: watch::Sender<bool>,
        }
        #[async_trait::async_trait]
        impl LlmProvider for LateAbortProvider {
            async fn complete(
                &self,
                _messages: &[ChatMessage],
                _tools: &[crate::pipeline::ToolSpec],
            ) -> Result<ModelResponse> {
                let _ = self.abort_tx.send(true);
                Ok(ModelResponse::text_only("Late abort partial text."))
            }
        }
        goal_store.write().unwrap().resume().unwrap();
        let (abort_tx, abort_rx) = watch::channel(false);
        let mut abort_cfg = cfg;
        abort_cfg.loop_cfg.max_turns = 4;
        let mut abort_loop = AgentLoop::new(
            abort_cfg,
            Arc::new(LateAbortProvider { abort_tx }),
            pipeline,
            session,
            tape,
            ContextManager::new("system", 128_000, 0.85),
            ttsr,
            None,
        )
        .with_abort_signal(abort_rx)
        .with_goal_store(Arc::clone(&goal_store));
        abort_loop.workspace = tmp.path().to_path_buf();

        let abort_out = abort_loop
            .run_turn("Keep going again", Some("Complete long task"))
            .await
            .unwrap();
        assert_eq!(abort_out.goal_status.as_deref(), Some("paused"));
        assert_eq!(
            goal_store.read().unwrap().current().unwrap().status,
            GoalStatus::Paused
        );
    }
}
