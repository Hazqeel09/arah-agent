//! Interactive terminal agent session (`arah-agent` / `arah-agent chat`) with:
//! - Full raw-mode inline-viewport TUI (`run_interactive_tui`) when attached to a TTY:
//!   - Live `/` slash-command & argument autocomplete (token-range replacement, ghost hints, PageUp/Down)
//!   - Real `@file` workspace mention attachment (reads & injects workspace file contents safely!)
//!   - Live progressive streaming commit + live tool execution cards with real millisecond timings
//!   - Cooperative `AbortSignal` cancellation (`Esc`/`Ctrl+C`) that never leaves dangling `tool_calls`
//!   - Interactive selectors for `/login`, `/login logout`, `/model`, `/theme` (live preview),
//!     `/profile`, `/sessions` (hot-swap!), `/branch`, `/tools`, and `/proof`
//!   - Legacy unbracketed burst-paste coalescing + `Event::Resize` reflow tracking + RAII restore
//! - Clean deterministic line-buffered fallback (`run_interactive_chat` / `run_login_wizard`) for
//!   piped non-TTY stdin/stdout and automated tests.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::{Value, json};
use tokio::sync::watch;

use arah_config::{LoadOptions, ProviderConfig, load_config, normalize_profile_name};
use arah_core::{
    ContextManager, ContinualHarness, GoalRecord, GoalStatus, GoalStore, LlmProvider, SessionStore,
    StreamEvent, StreamSink, SwarmBoardEntry, SwarmCoordinator, SwarmEntryKind, SwarmManifest,
    SwarmStatusSnapshot, build_provider, load_saved_credentials_map, probe_all_byos_clis,
};
use arah_remote::RunningDaemon;
use arah_runtime::{IsolationMode, MergeOutcome, TaskStatus, WorktreeDiffSummary};
use arah_tape::ProofCarryingBundle;
use arah_tui::{
    AltScreenGuard, AutocompletePopup, BRAILLE_SPINNER, BannerGroup, CompletionTrigger,
    ComposerState, DEC_2026_BEGIN, DEC_2026_END, DetailLevel, DockBanner, FooterSegment,
    InlineDock, InspectableKind, KeyDispatch, KeybindRouter, NonBlockingRenderer,
    OutputInspectorState, ProofTier, ResolvedTheme, SelectItem, SelectorState, SemanticTone,
    SlashCommandEntry, SlashStreamingPolicy, TerminalGuard, ToolCardData, TranscriptOutputLedger,
    UserMessageMeta, build_composer_dock_frame_rich, builtin_slash_commands,
    emergency_restore_terminal, find_slash_command_suggestion, format_duration_compact,
    ghost_arg_hint, is_path_word, normalize_crlf, osc7_cwd, osc8_hyperlink, osc9_4_progress,
    osc52_clipboard_text, osc7501_program_status, render_compact_header, render_context_bar,
    render_markdown, render_refinement_card, render_thinking_block, render_thinking_summary_line,
    render_tool_card_compressed, render_unified_diff, render_user_message_card,
    run_inline_selector, streaming_policy_for, terminal_size_clamped, truncate_to_width,
    user_message_will_fold,
};
use arah_types::{
    ToolCallRequest, format_stored_tool_text_for_display, format_tool_output_for_display,
};

use crate::app::ArahAgentApp;
use crate::auth::{
    credentials_path as auth_credentials_path, detect_auto_provider_from_env, find_preset,
    persist_provider_config, provider_auth_status_list, provider_is_ready, remove_credential,
    run_interactive_login_with_context, run_interactive_logout, run_interactive_model_picker,
    save_credential, update_user_config_toml,
};

pub fn load_saved_credentials() -> BTreeMap<String, String> {
    load_saved_credentials_map()
}

pub fn credentials_path() -> Option<PathBuf> {
    auth_credentials_path()
}

pub fn set_user_default_profile(raw_profile: &str) -> Result<(String, PathBuf)> {
    let norm = normalize_profile_name(raw_profile);
    let path = update_user_config_toml(|tbl| {
        let entry = tbl
            .entry("profile")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(ptbl) = entry.as_table_mut() {
            ptbl.insert("name".into(), toml::Value::String(norm.clone()));
        }
    })?;
    Ok((norm, path))
}

fn persist_user_theme(theme_name: &str) -> Result<PathBuf> {
    update_user_config_toml(|tbl| {
        let entry = tbl
            .entry("tui")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(ttbl) = entry.as_table_mut() {
            ttbl.insert("theme".into(), toml::Value::String(theme_name.to_string()));
        }
    })
}

/// Collects relative workspace file paths for `@file` autocomplete (non-following `lstat`,
/// skipping build/cache directories, capped cleanly at `limit` files).
pub fn scan_workspace_files_for_completion(root: &Path, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 7 || out.len() >= limit {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        children.sort();
        for path in children {
            if out.len() >= limit {
                break;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(
                name,
                ".git"
                    | "target"
                    | "node_modules"
                    | ".venv"
                    | "venv"
                    | "__pycache__"
                    | ".arah-agent"
                    | "dist"
                    | "build"
                    | ".next"
            ) {
                continue;
            }
            if meta.is_dir() {
                stack.push((path, depth + 1));
            } else if meta.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

/// Safely extracts `@relative/path` mentions from a prompt, verifies canonical containment
/// inside `workspace`, skips binary files & traversal attempts, and injects bounded
/// `<attached_file path="...">` context blocks (modeled on `oh-my-pi` & `prime-agent`).
/// Returns `(augmented_prompt, attached_summaries)`.
pub fn expand_at_file_mentions(workspace: &Path, prompt: &str) -> (String, Vec<(String, usize)>) {
    const MAX_PER_FILE_BYTES: usize = 24 * 1024;
    const MAX_TOTAL_BYTES: usize = 64 * 1024;

    let Ok(canon_ws) = fs::canonicalize(workspace) else {
        return (prompt.to_string(), Vec::new());
    };
    let mut seen = Vec::<String>::new();
    let mut blocks = Vec::<String>::new();
    let mut attached = Vec::<(String, usize)>::new();
    let mut total_bytes = 0usize;

    for raw_tok in prompt.split_whitespace() {
        let trimmed =
            raw_tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';'));
        let Some(rel) = trimmed.strip_prefix('@') else {
            continue;
        };
        let rel = rel.trim_end_matches(['.', ':', '?', '!']);
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.contains("..")
            || seen.contains(&rel.to_string())
        {
            continue;
        }
        let candidate = workspace.join(rel);
        let Ok(canon) = fs::canonicalize(&candidate) else {
            continue;
        };
        if !canon.starts_with(&canon_ws) || !canon.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&canon) else {
            continue;
        };
        // Skip binary files (NUL byte in first 4 KiB)
        if bytes.iter().take(4096).any(|&b| b == 0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let line_count = text.lines().count();
        let snippet = if text.len() > MAX_PER_FILE_BYTES {
            let head_end = text.floor_char_boundary(MAX_PER_FILE_BYTES / 2);
            let tail_start =
                text.ceil_char_boundary(text.len().saturating_sub(MAX_PER_FILE_BYTES / 3));
            format!(
                "{}\n... [truncated {} bytes] ...\n{}",
                &text[..head_end],
                tail_start.saturating_sub(head_end),
                &text[tail_start..]
            )
        } else {
            text
        };
        if total_bytes + snippet.len() > MAX_TOTAL_BYTES {
            continue;
        }
        total_bytes += snippet.len();
        seen.push(rel.to_string());
        attached.push((rel.to_string(), line_count));
        blocks.push(format!(
            "<attached_file path=\"{rel}\">\n{snippet}\n</attached_file>"
        ));
    }

    if blocks.is_empty() {
        (prompt.to_string(), attached)
    } else {
        (format!("{prompt}\n\n{}", blocks.join("\n\n")), attached)
    }
}

/// Spawns a Unix `SIGTERM` + `SIGHUP` watcher that immediately restores cooked terminal
/// mode via `emergency_restore_terminal()` and sets `stop_flag` so the TUI exits cleanly.
fn spawn_termination_watcher() -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    {
        let stop_c = Arc::clone(&stop);
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sighup = signal(SignalKind::hangup()).ok();
            tokio::select! {
                _ = async {
                    if let Some(s) = sigterm.as_mut() {
                        let _ = s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                _ = async {
                    if let Some(s) = sighup.as_mut() {
                        let _ = s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
            stop_c.store(true, Ordering::SeqCst);
            emergency_restore_terminal();
        });
    }
    stop
}

/// Computes the honest 3-tier scientific verification badge for the current workspace:
/// `Certified` ONLY if a valid offline-verified `arah-pce-v1` proof bundle exists;
/// `Structural` if monotonic guards or live TapeStore drops are active; else `Unverified`.
fn detect_workspace_proof_tier(
    workspace: &Path,
    guard_count: usize,
    tape_drops: usize,
) -> ProofTier {
    let dir = workspace.join(".arah-agent").join("proof_bundles");
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) == Some("json")
                && let Ok(raw) = fs::read_to_string(&p)
                && let Ok(bundle) = serde_json::from_str::<ProofCarryingBundle>(&raw)
                && bundle.verify_offline(None).valid
            {
                return ProofTier::Certified;
            }
        }
    }
    if guard_count > 0 || tape_drops > 0 {
        ProofTier::Structural
    } else {
        ProofTier::Unverified
    }
}

/// Standalone interactive TTY `/login` (`arah-agent login` when attached to a terminal).
pub async fn run_standalone_login_tui(current: &ProviderConfig, theme_name: &str) -> Result<()> {
    let ws = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    run_standalone_login_tui_in(current, theme_name, "arah-demotic", &ws).await
}

/// Standalone interactive TTY `/login` with explicit profile & workspace context (for BYOS MCP install).
pub async fn run_standalone_login_tui_in(
    current: &ProviderConfig,
    theme_name: &str,
    active_profile: &str,
    workspace: &Path,
) -> Result<()> {
    let _guard = TerminalGuard::enter()?;
    let _term_stop = spawn_termination_watcher();
    let mut stdout = io::stdout();
    let mut dock = InlineDock::new();
    let mut theme = ResolvedTheme::resolve_detected(theme_name);
    let _ = run_interactive_login_with_context(
        &mut stdout,
        &mut dock,
        &mut theme,
        current,
        None,
        active_profile,
        workspace,
    )
    .await?;
    dock.clear(&mut stdout)?;
    Ok(())
}

/// Formats a token count cleanly (`1_048_576` -> `1M`, `128_000` -> `128k`, `12_400` -> `12.4k`).
fn format_tokens_compact(tokens: usize) -> String {
    if tokens >= 999_500 {
        if tokens == 1_000_000 || tokens == 1_048_576 {
            "1M".to_string()
        } else {
            let m = tokens as f64 / 1_000_000.0;
            if (m - m.round()).abs() < 0.05 {
                format!("{}M", m.round() as usize)
            } else {
                format!("{m:.1}M")
            }
        }
    } else if tokens >= 100_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else if tokens >= 10_000 {
        let k = tokens as f64 / 1_000.0;
        if (k - k.round()).abs() < 0.05 {
            format!("{}k", k.round() as usize)
        } else {
            format!("{k:.1}k")
        }
    } else if tokens >= 1_000 {
        let k = tokens as f64 / 1_000.0;
        format!("{k:.1}k")
    } else {
        tokens.to_string()
    }
}

fn read_goal_record(app: &ArahAgentApp) -> Option<GoalRecord> {
    app.goal_store
        .read()
        .ok()
        .and_then(|g| g.current().cloned())
}

struct StreamSinkGuard {
    app: Arc<ArahAgentApp>,
}

impl Drop for StreamSinkGuard {
    fn drop(&mut self) {
        self.app.sync_stream_sinks(None);
    }
}

/// In-memory cached TUI chrome snapshot: guarantees ZERO disk, JSON, SHA-256, or SQLite I/O
/// inside the 120ms interactive paint & keystroke loop!
struct ChromeSnapshot {
    provider: ProviderConfig,
    provider_ready: bool,
    tape_drops: usize,
    proof_tier: ProofTier,
    pending_gates: usize,
    top_pending_gate: Option<(String, String)>,
    goal_record: Option<GoalRecord>,
    active_swarm: bool,
    refreshed_at: Instant,
}

impl ChromeSnapshot {
    fn capture(app: &ArahAgentApp, guard_count: usize) -> Self {
        let provider = app.current_provider();
        let provider_ready = provider_is_ready(&provider);
        let tape_drops = app
            .services
            .tape
            .read()
            .map(|t| t.live_drop_uids().len())
            .unwrap_or(0);
        let proof_tier = detect_workspace_proof_tier(&app.workspace, guard_count, tape_drops);
        let gates = app.services.dag.list_gates(None).unwrap_or_default();
        let open: Vec<_> = gates.into_iter().filter(|g| g.winner.is_none()).collect();
        let pending_gates = open.len();
        let top_pending_gate = open.first().map(|g| (g.gate_id.clone(), g.prompt.clone()));
        let goal_record = read_goal_record(app);
        let active_swarm = app.swarm.render_active_swarm_anchor().is_some();
        Self {
            provider,
            provider_ready,
            tape_drops,
            proof_tier,
            pending_gates,
            top_pending_gate,
            goal_record,
            active_swarm,
            refreshed_at: Instant::now(),
        }
    }
}

fn key_event_to_chord_token(code: KeyCode, mods: KeyModifiers) -> Option<String> {
    let (key_part, implicit_shift) = match code {
        KeyCode::Char(c) => (
            c.to_ascii_lowercase().to_string(),
            c.is_ascii_uppercase() || mods.contains(KeyModifiers::SHIFT),
        ),
        KeyCode::Tab => ("tab".to_string(), mods.contains(KeyModifiers::SHIFT)),
        KeyCode::BackTab => ("shift+tab".to_string(), false),
        KeyCode::Esc => ("esc".to_string(), mods.contains(KeyModifiers::SHIFT)),
        KeyCode::Enter => ("enter".to_string(), mods.contains(KeyModifiers::SHIFT)),
        _ => return None,
    };
    let mut parts = Vec::new();
    if mods.contains(KeyModifiers::CONTROL) {
        parts.push("ctrl");
    }
    if mods.contains(KeyModifiers::ALT) {
        parts.push("alt");
    }
    if implicit_shift && key_part != "shift+tab" {
        parts.push("shift");
    }
    if parts.is_empty() {
        Some(key_part)
    } else {
        Some(format!("{}+{key_part}", parts.join("+")))
    }
}

fn copy_text_to_clipboard<W: Write>(writer: &mut W, text: &str) -> &'static str {
    // 1. Always emit base64-encoded OSC 52 (works seamlessly over SSH, Ghostty, Kitty, WezTerm, iTerm2)
    let seq = osc52_clipboard_text(text);
    let _ = write!(writer, "{seq}");
    let _ = writer.flush();
    // 2. Best-effort native OS clipboard fallback (wl-copy / xclip / pbcopy)
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("pbcopy", &[])];
    #[cfg(not(target_os = "macos"))]
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for &(bin, args) in candidates {
        if let Ok(mut child) = std::process::Command::new(bin)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            if let Some(mut sin) = child.stdin.take() {
                let _ = sin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return "OSC 52 + system clipboard";
            }
        }
    }
    "OSC 52 terminal clipboard"
}

fn extract_last_code_block(md: &str) -> Option<String> {
    let mut in_block = false;
    let mut current = Vec::new();
    let mut last_block: Option<String> = None;
    for line in md.lines() {
        if line.trim_start().starts_with("```") {
            if in_block {
                last_block = Some(current.join("\n"));
                current.clear();
                in_block = false;
            } else {
                in_block = true;
            }
        } else if in_block {
            current.push(line);
        }
    }
    last_block
}

fn cycle_effort_level(cur: &str) -> &'static str {
    match cur.trim().to_ascii_lowercase().as_str() {
        "" | "off" => "low",
        "low" => "medium",
        "medium" => "high",
        "high" => "max",
        _ => "off",
    }
}

fn hhmm_from_epoch_secs(secs: u64) -> String {
    let day_secs = secs % 86_400;
    let hours = day_secs / 3_600;
    let minutes = (day_secs % 3_600) / 60;
    format!("{hours:02}:{minutes:02}")
}

fn current_hhmm() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    hhmm_from_epoch_secs(secs)
}

/// Compact one-line preview of tool call JSON arguments (matches live `AgentLoop` preview).
fn format_tool_args_preview(arguments: &Value) -> Option<String> {
    let raw_args = arguments.to_string();
    if raw_args == "{}" || raw_args == "null" {
        None
    } else if raw_args.chars().count() > 80 {
        let trunc: String = raw_args.chars().take(77).collect();
        Some(format!("{trunc}..."))
    } else {
        Some(raw_args)
    }
}

/// Detects legacy unbracketed multiline paste bursts (`>= 4` rapid keys with an embedded Enter)
/// so pasting multiline text in either idle or streaming mode stays inside the composer.
fn extract_burst_paste(batch: &[Event]) -> Option<String> {
    let enter_positions: Vec<usize> = batch
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, Event::Key(k) if k.code == KeyCode::Enter).then_some(i))
        .collect();
    let has_embedded_newline = enter_positions.len() >= 2
        || enter_positions
            .first()
            .is_some_and(|&pos| pos + 1 < batch.len());
    let is_burst_paste = batch.len() >= 4
        && has_embedded_newline
        && batch.iter().all(|e| {
            matches!(
                e,
                Event::Key(k)
                    if (k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat)
                        && matches!(k.code, KeyCode::Char(_) | KeyCode::Enter | KeyCode::Tab)
                        && !k.modifiers.contains(KeyModifiers::CONTROL)
                        && !k.modifiers.contains(KeyModifiers::ALT)
            )
        });
    if !is_burst_paste {
        return None;
    }
    let mut pasted = String::new();
    for e in batch {
        if let Event::Key(k) = e {
            match k.code {
                KeyCode::Char(c) => pasted.push(c),
                KeyCode::Enter => pasted.push('\n'),
                KeyCode::Tab => pasted.push_str("    "),
                _ => {}
            }
        }
    }
    Some(pasted)
}

/// Returns `true` when `trimmed` looks like a slash command rather than a Unix path
/// (e.g. `/theme oled` -> `true`, `/home/user/file.rs` -> `false`).
fn is_slash_command_input(trimmed: &str) -> bool {
    if trimmed.contains('\n') {
        return false;
    }
    let Some(after_slash) = trimmed.strip_prefix('/') else {
        return false;
    };
    if after_slash.is_empty() || after_slash.starts_with(char::is_whitespace) {
        return false;
    }
    let first_tok = after_slash.split_whitespace().next().unwrap_or("");
    !first_tok.is_empty() && !is_path_word(first_tok)
}

/// Splits a slash command line into `(lowercased_command, trimmed_args)` while preserving
/// argument case and returning `None` for non-commands or Unix paths like `/usr/bin/env`.
fn split_slash_command(line: &str) -> Option<(String, &str)> {
    let trimmed = line.trim();
    if !is_slash_command_input(trimmed) {
        return None;
    }
    let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (trimmed, ""),
    };
    Some((cmd.to_ascii_lowercase(), rest))
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let plen = prefix.len();
    if s.len() >= plen && s.is_char_boundary(plen) && s[..plen].eq_ignore_ascii_case(prefix) {
        Some(&s[plen..])
    } else {
        None
    }
}

struct UserCardCtx<'a, W: Write> {
    stdout: &'a mut W,
    dock: &'a mut InlineDock,
    theme: &'a ResolvedTheme,
    output_ledger: &'a mut TranscriptOutputLedger,
    user_turn_count: &'a mut usize,
}

fn commit_user_prompt_card<W: Write>(
    ctx: &mut UserCardCtx<'_, W>,
    prompt: &str,
    width: usize,
    badge: Option<&str>,
) -> Result<()> {
    *ctx.user_turn_count += 1;
    let turn_num = *ctx.user_turn_count;
    let ts = current_hhmm();
    let card = render_user_message_card(
        ctx.theme,
        prompt,
        width,
        &UserMessageMeta {
            turn_number: Some(turn_num),
            timestamp: Some(&ts),
            badge,
            emit_osc133: true,
        },
    );
    ctx.dock.commit_above(ctx.stdout, &card)?;
    if user_message_will_fold(prompt, width) {
        let logical_lines = prompt.lines().count().max(1);
        ctx.output_ledger.push(
            InspectableKind::UserPrompt,
            format!("You #{turn_num}"),
            badge.unwrap_or("prompt"),
            format!("{logical_lines} lines"),
            prompt.to_string(),
            ts,
        );
    }
    Ok(())
}

struct ReplayCtx<'a, W: Write> {
    app: &'a ArahAgentApp,
    stdout: &'a mut W,
    dock: &'a mut InlineDock,
    theme: &'a ResolvedTheme,
    detail_level: DetailLevel,
    width: usize,
    output_ledger: &'a mut TranscriptOutputLedger,
    user_turn_count: &'a mut usize,
    last_assistant_response: &'a mut String,
    last_diff_text: &'a mut String,
}

struct ReplayedEntry {
    role: String,
    kind: String,
    content: String,
    timestamp_ms: u64,
    tool_calls: Vec<ToolCallRequest>,
    tool_call_id: Option<String>,
    tool_name: Option<String>,
    reasoning_content: Option<String>,
}

/// Replays up to the last 12 displayable entries of the active session on startup (`--resume`)
/// or after `/sessions` hot-switch using boxed user cards, rendered Markdown, and compressed
/// tool cards, while repopulating `output_ledger` for `Ctrl+O` inspection. Slices the tail
/// window BEFORE blob hydration so one corrupt ancient blob never aborts replay.
fn replay_recent_session_history<W: Write>(ctx: &mut ReplayCtx<'_, W>) -> Result<()> {
    let (session_id, total_count, prior_user_turns, mut tool_args_by_call_id, tail_entries) = {
        let Ok(guard) = ctx.app.session.read() else {
            return Ok(());
        };
        let all_entries = guard.entries();
        if all_entries.is_empty() {
            return Ok(());
        }
        let sid = guard.session_id().to_string();

        // Walk the active branch (respecting `/branch` head_id) without hydrating blobs yet.
        let active_branch: Vec<&arah_core::SessionEntry> = if let Some(head) = guard.head_id() {
            let by_id: HashMap<&str, &arah_core::SessionEntry> =
                all_entries.iter().map(|e| (e.id.as_str(), e)).collect();
            let mut chain = Vec::new();
            let mut cur = Some(head);
            let mut steps = 0usize;
            while let Some(id) = cur {
                steps += 1;
                if steps > all_entries.len() + 1 {
                    break;
                }
                let Some(&entry) = by_id.get(id) else {
                    break;
                };
                chain.push(entry);
                cur = entry.parent_id.as_deref();
            }
            chain.reverse();
            chain
        } else {
            all_entries.iter().collect()
        };

        let is_displayable = |e: &arah_core::SessionEntry| -> bool {
            let is_internal = e
                .metadata
                .get("internal")
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            !is_internal
                && (e.kind == "message" || e.kind == "compaction_summary" || e.kind == "compaction")
        };
        let is_compaction_entry = |e: &arah_core::SessionEntry| -> bool {
            e.kind == "compaction_summary"
                || e.kind == "compaction"
                || e.content.starts_with("[NON-DESTRUCTIVE COMPACTION SUMMARY")
        };

        let total_displayable = active_branch
            .iter()
            .copied()
            .filter(|e| is_displayable(e))
            .count();
        if total_displayable == 0 {
            return Ok(());
        }

        // Slice the tail 24 entries FIRST so ancient blobs are never touched, then take up to
        // the last 12 displayable messages from that window.
        let tail_window_start = active_branch.len().saturating_sub(24);
        let tail_window = &active_branch[tail_window_start..];
        let mut displayable_in_tail: Vec<(usize, &arah_core::SessionEntry)> = tail_window
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, e)| is_displayable(e))
            .map(|(rel_idx, e)| (tail_window_start + rel_idx, e))
            .collect();
        let replay_start_in_tail = displayable_in_tail.len().saturating_sub(12);
        let first_replayed_idx = displayable_in_tail
            .get(replay_start_in_tail)
            .map_or(active_branch.len(), |(idx, _)| *idx);

        let prior_user_turns = active_branch[..first_replayed_idx]
            .iter()
            .copied()
            .filter(|e| is_displayable(e) && e.role == "user" && !is_compaction_entry(e))
            .count();

        // Pair `assistant.tool_calls` (`call_id -> args_preview`) across the full 24-entry
        // tail window so even a `role == "tool"` entry at the start of the 12-message slice
        // displays its arguments preview cleanly.
        let mut tool_args_map: HashMap<String, String> = HashMap::new();
        for entry in tail_window {
            if entry.role == "assistant"
                && let Some(val) = entry.metadata.get("tool_calls")
                && let Ok(calls) = serde_json::from_value::<Vec<ToolCallRequest>>(val.clone())
            {
                for tc in calls {
                    if let Some(prev) = format_tool_args_preview(&tc.arguments) {
                        tool_args_map.insert(tc.call_id, prev);
                    }
                }
            }
        }

        let replayed: Vec<ReplayedEntry> = displayable_in_tail
            .drain(replay_start_in_tail..)
            .map(|(_, entry)| {
                let content = guard
                    .resolve_content(entry)
                    .unwrap_or_else(|_| entry.content.clone());
                let is_comp = entry.kind == "compaction_summary" || entry.kind == "compaction";
                let role = if is_comp && entry.role == "system" {
                    "user".to_string()
                } else {
                    entry.role.clone()
                };
                let tool_calls: Vec<ToolCallRequest> = entry
                    .metadata
                    .get("tool_calls")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let tool_call_id = entry
                    .metadata
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let tool_name = entry
                    .metadata
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let reasoning_content = entry
                    .metadata
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                ReplayedEntry {
                    role,
                    kind: entry.kind.clone(),
                    content,
                    timestamp_ms: entry.timestamp_ms,
                    tool_calls,
                    tool_call_id,
                    tool_name,
                    reasoning_content,
                }
            })
            .collect();

        (
            sid,
            total_displayable,
            prior_user_turns,
            tool_args_map,
            replayed,
        )
    };

    if tail_entries.is_empty() {
        return Ok(());
    }

    let mut turn_num = prior_user_turns;
    let shown = tail_entries.len();
    let suffix = if total_count > shown {
        format!("showing last {shown} of {total_count}")
    } else {
        format!("{total_count} message(s)")
    };
    ctx.dock.commit_above(
        ctx.stdout,
        &format!(
            "  {} Resumed session {} {}",
            ctx.theme.accent("↺"),
            ctx.theme.bold(&session_id),
            ctx.theme.dim(&format!("({suffix})"))
        ),
    )?;

    for msg in &tail_entries {
        let ts_str = if msg.timestamp_ms > 0 {
            hhmm_from_epoch_secs(msg.timestamp_ms / 1000)
        } else {
            current_hhmm()
        };
        let is_compaction = msg.kind == "compaction_summary"
            || msg.kind == "compaction"
            || msg
                .content
                .starts_with("[NON-DESTRUCTIVE COMPACTION SUMMARY");

        match msg.role.as_str() {
            "user" => {
                if is_compaction {
                    let first = msg
                        .content
                        .lines()
                        .next()
                        .unwrap_or("Compaction checkpoint");
                    ctx.dock.commit_above(
                        ctx.stdout,
                        &format!(
                            "  {} {}",
                            ctx.theme.dim("·"),
                            ctx.theme
                                .dim(&truncate_to_width(first, ctx.width.saturating_sub(6)))
                        ),
                    )?;
                    continue;
                }
                turn_num += 1;
                let (body, badge) = if let Some(rest) = msg.content.strip_prefix("[STEERING] ") {
                    (rest, Some("steered"))
                } else {
                    (msg.content.as_str(), None)
                };
                let card = render_user_message_card(
                    ctx.theme,
                    body,
                    ctx.width,
                    &UserMessageMeta {
                        turn_number: Some(turn_num),
                        timestamp: Some(&ts_str),
                        badge,
                        emit_osc133: false,
                    },
                );
                ctx.dock.commit_above(ctx.stdout, &card)?;
                if user_message_will_fold(body, ctx.width) {
                    let logical_lines = body.lines().count().max(1);
                    ctx.output_ledger.push(
                        InspectableKind::UserPrompt,
                        format!("You #{turn_num}"),
                        badge.unwrap_or("resumed"),
                        format!("{logical_lines} lines"),
                        body.to_string(),
                        ts_str,
                    );
                }
            }
            "assistant" => {
                for tc in &msg.tool_calls {
                    if let Some(prev) = format_tool_args_preview(&tc.arguments) {
                        tool_args_by_call_id.insert(tc.call_id.clone(), prev);
                    }
                }
                if let Some(rc) = &msg.reasoning_content
                    && !rc.trim().is_empty()
                {
                    let line_count = rc.lines().filter(|l| !l.trim().is_empty()).count().max(1);
                    ctx.output_ledger.push(
                        InspectableKind::Thinking,
                        "Thinking trace",
                        "resumed",
                        format!("{line_count} lines"),
                        rc.clone(),
                        ts_str.clone(),
                    );
                    let summary = render_thinking_summary_line(ctx.theme, line_count, ctx.width);
                    if !summary.is_empty() {
                        ctx.dock.commit_above(ctx.stdout, &summary)?;
                    }
                }
                if !msg.content.trim().is_empty() {
                    *ctx.last_assistant_response = msg.content.clone();
                    ctx.dock.commit_above(
                        ctx.stdout,
                        &render_markdown(ctx.theme, &msg.content, ctx.width),
                    )?;
                }
            }
            "tool" => {
                let tool_name = msg.tool_name.as_deref().unwrap_or("tool");
                let args_prev = msg
                    .tool_call_id
                    .as_deref()
                    .and_then(|cid| tool_args_by_call_id.get(cid))
                    .map(String::as_str);
                let parsed = serde_json::from_str::<Value>(&msg.content).ok();
                let ok = parsed
                    .as_ref()
                    .and_then(|v| v.get("ok").and_then(Value::as_bool))
                    .unwrap_or_else(|| {
                        !parsed
                            .as_ref()
                            .is_some_and(|v| v.get("error").is_some_and(|e| !e.is_null()))
                    });
                let diff = parsed
                    .as_ref()
                    .and_then(|v| {
                        v.get("diff")
                            .or_else(|| v.get("output").and_then(|o| o.get("diff")))
                            .and_then(Value::as_str)
                    })
                    .map(ToString::to_string);
                if let Some(ref d) = diff
                    && !d.trim().is_empty()
                {
                    *ctx.last_diff_text = d.clone();
                }
                let formatted_out = format_stored_tool_text_for_display(tool_name, &msg.content);
                let line_count = formatted_out.lines().count();
                let ledger_body = match &diff {
                    Some(d) if !d.trim().is_empty() && !formatted_out.contains(d.as_str()) => {
                        format!("{d}\n\n── tool output ──\n{formatted_out}")
                    }
                    _ => formatted_out.clone(),
                };
                ctx.output_ledger.push(
                    InspectableKind::Tool,
                    tool_name.to_string(),
                    args_prev.unwrap_or("resumed"),
                    format!("{} · {line_count} lines", if ok { "ok" } else { "failed" }),
                    ledger_body,
                    ts_str,
                );
                let card = render_tool_card_compressed(
                    ctx.theme,
                    &ToolCardData {
                        name: tool_name,
                        ok,
                        elapsed_ms: 0,
                        args_preview: args_prev,
                        output_text: Some(formatted_out.as_str()),
                        total_lines: line_count,
                        diff: diff.as_deref(),
                        detail: ctx.detail_level,
                    },
                    ctx.width,
                );
                ctx.dock.commit_above(ctx.stdout, &card)?;
            }
            _ => {}
        }
    }
    *ctx.user_turn_count = turn_num;
    Ok(())
}

enum AutoRefineOutcome {
    Status(Value),
    Updated(String),
    Error(String),
}

fn apply_auto_refine_command(app: &ArahAgentApp, raw_args: &str) -> AutoRefineOutcome {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
        return AutoRefineOutcome::Status(app.auto_refine_status_json());
    }
    if trimmed.eq_ignore_ascii_case("off") {
        app.set_auto_refine_enabled(false);
        return AutoRefineOutcome::Updated("Auto-refine disabled.".into());
    }
    if trimmed.eq_ignore_ascii_case("clear-verifiers") {
        app.set_auto_refine_verifiers(Vec::new());
        return AutoRefineOutcome::Updated("Cleared all auto-refine verifier commands.".into());
    }
    if trimmed.eq_ignore_ascii_case("on") {
        app.set_auto_refine_enabled(true);
        let passes = app.auto_refine_max_passes();
        let vcount = app.auto_refine_verifiers().len();
        return AutoRefineOutcome::Updated(format!(
            "Auto-refine enabled (max_passes={passes}, verifiers={vcount})."
        ));
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "on ") {
        let rest_t = rest.trim();
        let tokens: Vec<&str> = rest_t.split_whitespace().collect();
        let parsed_passes: Option<usize> = match tokens.as_slice() {
            [] => None,
            [flag, val]
                if flag.eq_ignore_ascii_case("--passes") || flag.eq_ignore_ascii_case("passes") =>
            {
                match val.parse::<usize>() {
                    Ok(n) if (1..=6).contains(&n) => Some(n),
                    _ => {
                        return AutoRefineOutcome::Error(
                            "Passes must be an integer between 1 and 6.".into(),
                        );
                    }
                }
            }
            [single] if strip_prefix_ascii_ci(single, "--passes=").is_some() => {
                let val = strip_prefix_ascii_ci(single, "--passes=").unwrap_or("");
                match val.parse::<usize>() {
                    Ok(n) if (1..=6).contains(&n) => Some(n),
                    _ => {
                        return AutoRefineOutcome::Error(
                            "Passes must be an integer between 1 and 6.".into(),
                        );
                    }
                }
            }
            _ => {
                return AutoRefineOutcome::Error("Usage: /auto-refine on [passes <1..6>]".into());
            }
        };
        if let Some(n) = parsed_passes {
            app.set_auto_refine_max_passes(n);
        }
        app.set_auto_refine_enabled(true);
        let passes = app.auto_refine_max_passes();
        let vcount = app.auto_refine_verifiers().len();
        return AutoRefineOutcome::Updated(format!(
            "Auto-refine enabled (max_passes={passes}, verifiers={vcount})."
        ));
    }
    if trimmed.eq_ignore_ascii_case("passes") {
        return AutoRefineOutcome::Error("Usage: /auto-refine passes <1..6>".into());
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "passes ") {
        match rest.trim().parse::<usize>() {
            Ok(n) if (1..=6).contains(&n) => {
                app.set_auto_refine_max_passes(n);
                return AutoRefineOutcome::Updated(format!("Auto-refine max_passes set to {n}."));
            }
            _ => {
                return AutoRefineOutcome::Error(
                    "Passes must be an integer between 1 and 6 (usage: /auto-refine passes <1..6>)."
                        .into(),
                );
            }
        }
    }
    if trimmed.eq_ignore_ascii_case("verifier") {
        return AutoRefineOutcome::Error("Usage: /auto-refine verifier <cmd>".into());
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "verifier ") {
        let cmd = rest.trim();
        if cmd.is_empty() {
            return AutoRefineOutcome::Error("Usage: /auto-refine verifier <cmd>".into());
        }
        let mut verifiers = app.auto_refine_verifiers();
        if !verifiers.iter().any(|v| v == cmd) {
            verifiers.push(cmd.to_string());
        }
        app.set_auto_refine_verifiers(verifiers.clone());
        app.set_auto_refine_enabled(true);
        return AutoRefineOutcome::Updated(format!(
            "Added verifier `{cmd}` and enabled auto-refine ({} configured).",
            verifiers.len()
        ));
    }
    AutoRefineOutcome::Error(
        "Usage: /auto-refine [on|off|status|passes <1..6>|verifier <cmd>|clear-verifiers]".into(),
    )
}

fn format_auto_refine_status_tui(app: &ArahAgentApp, theme: &ResolvedTheme, doc: &Value) -> String {
    let enabled = doc
        .get("turn_verification")
        .or_else(|| doc.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| app.auto_refine_enabled());
    let max_passes = doc
        .get("max_passes")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or_else(|| app.auto_refine_max_passes());
    let verifiers: Vec<String> = doc
        .get("verifier_commands")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_else(|| app.auto_refine_verifiers());
    let turn_interval = doc
        .get("turn_interval")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(app.config.loop_cfg.auto_refine_turn_interval);
    let cooldown_ms = doc
        .get("cooldown_ms")
        .and_then(Value::as_u64)
        .unwrap_or(app.config.loop_cfg.auto_refine_cooldown_ms);
    let revision_count = doc
        .get("revision_count")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or_else(|| {
            app.services
                .continual
                .read()
                .map(|c| c.revisions().len())
                .unwrap_or(0)
        });
    let state_badge = if enabled {
        theme.ok("on")
    } else {
        theme.dim("off")
    };
    let verifiers_str = if verifiers.is_empty() {
        theme.dim("(none configured)")
    } else {
        verifiers.join(", ")
    };
    let mut out = format!("\n  {}\n", theme.bold("Auto-Refine Configuration"));
    out.push_str(&format!("  ├── Turn verify:   {state_badge}\n"));
    out.push_str(&format!("  ├── Max passes:    {max_passes}\n"));
    out.push_str(&format!("  ├── Verifiers:     {verifiers_str}\n"));
    out.push_str(&format!("  ├── Turn interval: {turn_interval} turns\n"));
    out.push_str(&format!("  ├── Cooldown:      {cooldown_ms}ms\n"));
    out.push_str(&format!("  └── Revisions:     {revision_count}\n"));
    out
}

fn write_auto_refine_outcome<W: Write>(writer: &mut W, out: AutoRefineOutcome) -> Result<()> {
    match out {
        AutoRefineOutcome::Status(doc) => {
            writeln!(writer, "{}", serde_json::to_string_pretty(&doc)?)?;
        }
        AutoRefineOutcome::Updated(msg) | AutoRefineOutcome::Error(msg) => {
            writeln!(writer, "{msg}")?;
        }
    }
    Ok(())
}

fn handle_auto_refine_tui<W: Write>(
    app: &ArahAgentApp,
    stdout: &mut W,
    dock: &mut InlineDock,
    theme: &ResolvedTheme,
    raw_args: &str,
) -> Result<()> {
    match apply_auto_refine_command(app, raw_args) {
        AutoRefineOutcome::Status(doc) => {
            dock.commit_above(stdout, &format_auto_refine_status_tui(app, theme, &doc))?;
        }
        AutoRefineOutcome::Updated(msg) => {
            dock.commit_above(stdout, &format!("  {} {msg}", theme.ok("✓")))?;
        }
        AutoRefineOutcome::Error(msg) => {
            dock.commit_above(stdout, &format!("  {} {msg}", theme.warn("!")))?;
        }
    }
    Ok(())
}

fn handle_rollback_tui<W: Write>(
    app: &ArahAgentApp,
    stdout: &mut W,
    dock: &mut InlineDock,
    theme: &ResolvedTheme,
    output_ledger: &mut TranscriptOutputLedger,
    rev_id: &str,
) -> Result<()> {
    let rev_id = rev_id.trim();
    if rev_id.is_empty() {
        dock.commit_above(
            stdout,
            &format!("  {}", theme.muted("Usage: /rollback <revision_id>")),
        )?;
        return Ok(());
    }
    if let Ok(mut c) = app.services.continual.write() {
        match c.rollback(rev_id) {
            Ok(rev) => {
                let diff_txt = ContinualHarness::render_revision_diff(&rev);
                output_ledger.push(
                    InspectableKind::Refinement,
                    format!("Rollback {}", rev.key),
                    rev.revision_id.clone(),
                    "rolled back",
                    diff_txt,
                    current_hhmm(),
                );
                dock.commit_above(
                    stdout,
                    &format!(
                        "  {} Rolled back to revision {}",
                        theme.ok("✓"),
                        theme.accent(&rev.revision_id)
                    ),
                )?;
            }
            Err(e) => dock.commit_above(
                stdout,
                &format!("  {} Rollback error: {e}", theme.error("✗")),
            )?,
        }
    }
    Ok(())
}

fn handle_refine_tui<W: Write>(
    app: &ArahAgentApp,
    stdout: &mut W,
    dock: &mut InlineDock,
    theme: &ResolvedTheme,
    output_ledger: &mut TranscriptOutputLedger,
    raw_args: &str,
) -> Result<()> {
    let trimmed = raw_args.trim();
    if trimmed.eq_ignore_ascii_case("auto on") {
        return handle_auto_refine_tui(app, stdout, dock, theme, "on");
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "auto on ") {
        return handle_auto_refine_tui(app, stdout, dock, theme, &format!("on {}", rest.trim()));
    }
    if trimmed.eq_ignore_ascii_case("auto off") {
        return handle_auto_refine_tui(app, stdout, dock, theme, "off");
    }
    if trimmed.eq_ignore_ascii_case("status") || trimmed.eq_ignore_ascii_case("auto status") {
        return handle_auto_refine_tui(app, stdout, dock, theme, "status");
    }
    if trimmed.eq_ignore_ascii_case("list") {
        if let Ok(c) = app.services.continual.read() {
            let revs = c.list_revisions();
            if revs.is_empty() {
                dock.commit_above(
                    stdout,
                    &format!(
                        "  {} No ContinualHarness revisions committed yet.",
                        theme.muted("·")
                    ),
                )?;
            } else {
                let mut out = format!(
                    "\n  {} ({})\n",
                    theme.bold("ContinualHarness Revisions"),
                    revs.len()
                );
                for rev in &revs {
                    let tag = if rev.rolled_back {
                        theme.warn("rollback")
                    } else {
                        theme.ok("refine")
                    };
                    out.push_str(&format!(
                        "  · {} [{}] {} · {}\n",
                        theme.accent(&rev.revision_id),
                        tag,
                        theme.bold(&rev.key),
                        theme.muted(&truncate_to_width(&rev.verifier_note, 48))
                    ));
                }
                if let Some(latest) = revs.last() {
                    let diff_txt = ContinualHarness::render_revision_diff(latest);
                    output_ledger.push(
                        InspectableKind::Refinement,
                        format!("Revision {}", latest.key),
                        latest.revision_id.clone(),
                        latest.verifier_note.clone(),
                        diff_txt,
                        current_hhmm(),
                    );
                    out.push_str(&format!(
                        "  {}\n",
                        theme.dim("(Ctrl+O to inspect latest revision diff)")
                    ));
                }
                dock.commit_above(stdout, &out)?;
            }
        }
        return Ok(());
    }
    if trimmed.eq_ignore_ascii_case("rollback") {
        return handle_rollback_tui(app, stdout, dock, theme, output_ledger, "");
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "rollback ") {
        return handle_rollback_tui(app, stdout, dock, theme, output_ledger, rest.trim());
    }
    if let Some((key, val)) = trimmed.split_once(char::is_whitespace) {
        if let Ok(mut c) = app.services.continual.write() {
            match c.refine(key.trim(), val.trim(), true, "interactive /refine") {
                Ok(rev) => {
                    let diff_txt = ContinualHarness::render_revision_diff(&rev);
                    output_ledger.push(
                        InspectableKind::Refinement,
                        format!("Refine {}", rev.key),
                        rev.revision_id.clone(),
                        rev.verifier_note.clone(),
                        diff_txt,
                        current_hhmm(),
                    );
                    dock.commit_above(
                        stdout,
                        &format!(
                            "  {} Committed refinement {} (`{}` = `{}`)",
                            theme.ok("✓"),
                            theme.accent(&rev.revision_id),
                            key.trim(),
                            truncate_to_width(val.trim(), 56)
                        ),
                    )?;
                }
                Err(e) => {
                    dock.commit_above(stdout, &format!("  {} Refine error: {e}", theme.error("✗")))?
                }
            }
        }
    } else {
        dock.commit_above(
            stdout,
            &format!(
                "  {}",
                theme.muted(
                    "Usage: /refine <key> <value> | auto on | auto off | status | list | rollback <rev_id>"
                )
            ),
        )?;
    }
    Ok(())
}

fn format_hotkeys_block(
    theme: &ResolvedTheme,
    active_leader_key: &str,
    keybinds: &KeybindRouter,
) -> String {
    let mut hk = format!(
        "\n  {}\n",
        theme.bold("Active Keyboard Shortcuts & Ghostty Chords")
    );
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("Ctrl+O            "),
        theme.muted("Open full-output inspector overlay (scroll, search, wrap, copy)")
    ));
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("Alt+O             "),
        theme.muted("Cycle inline detail tier (compact -> details -> expanded)")
    ));
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("Shift+Enter/Ctrl+J"),
        theme.muted("Insert newline in composer (idle & streaming)")
    ));
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("Alt+Enter         "),
        theme.muted("Queue follow-up prompt while streaming (newline when idle)")
    ));
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("Ctrl+M            "),
        theme.muted("Open interactive model switcher")
    ));
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("Shift+Tab         "),
        theme.muted("Cycle reasoning effort (off -> low -> medium -> high -> max)")
    ));
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("Ctrl+S            "),
        theme.muted("Stash current draft / pop last stashed draft")
    ));
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("Ctrl+Z / Ctrl+Y   "),
        theme.muted("Undo edit / yank killed text")
    ));
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("Ctrl+A / Ctrl+E   "),
        theme.muted("Line start / line end (Emacs)")
    ));
    hk.push_str(&format!(
        "  {}  {}\n",
        theme.accent("/ @ $ #           "),
        theme.muted("Live popups: commands, files, Arah/Demotic skills, Tape anchors")
    ));
    hk.push_str(&format!(
        "\n  {} (leader: {})\n",
        theme.bold("Ghostty Chord Bindings"),
        theme.accent(active_leader_key)
    ));
    for (chord, act) in keybinds.list_bindings() {
        hk.push_str(&format!(
            "  {}  {}\n",
            theme.accent(&format!("{chord:<18}")),
            theme.muted(&act.action)
        ));
    }
    hk
}

fn slash_command_help_description(cmd: &SlashCommandEntry) -> &str {
    match cmd.name.as_str() {
        "login" => {
            "Connect subscription (Antigravity/Codex/Kimi/Claude/OpenCode sub:opencode via opencode acp), OpenRouter PKCE, or API key"
        }
        "mcp-setup" => {
            "Install arah-agent MCP bridge + Arah skill into Antigravity, Claude, Codex, Kimi, or OpenCode"
        }
        _ => cmd.description.as_str(),
    }
}

fn format_help_block(
    theme: &ResolvedTheme,
    slash_commands: &[SlashCommandEntry],
    newline_hint: &str,
) -> String {
    let mut help = format!("\n  {}\n", theme.bold("arah-agent Commands"));
    for cat in ["Auth", "Verify", "Tools", "Session", "Remote", "System"] {
        let matching: Vec<_> = slash_commands
            .iter()
            .filter(|c| c.category == cat)
            .collect();
        if matching.is_empty() {
            continue;
        }
        help.push_str(&format!(
            "\n  {}\n",
            theme.paint(&format!("{}{}", theme.fg_sgr, theme.bold_sgr), cat)
        ));
        for cmd in matching {
            let sig = if cmd.args_hint.is_empty() {
                format!("/{}", cmd.name)
            } else {
                format!("/{} {}", cmd.name, cmd.args_hint)
            };
            help.push_str(&format!(
                "    {}  {}\n",
                theme.paint(&theme.accent_sgr, &format!("{sig:<34}")),
                theme.muted(slash_command_help_description(cmd))
            ));
        }
    }
    help.push_str(&format!(
        "\n  {}\n",
        theme.dim(&format!(
            "Shortcuts: / commands · @ files · $ skills · # tape · Ctrl+O inspect (f filter) · Alt+O detail · Shift+Tab effort · Ctrl+S stash · /hotkeys · {newline_hint}"
        ))
    ));
    help
}

fn format_guards_block(theme: &ResolvedTheme, guard_ids: &[String]) -> String {
    let mut block = format!(
        "\n  {} ({} locked · append-only)\n",
        theme.bold("Monotonic Security & Scientific Guards"),
        guard_ids.len()
    );
    if guard_ids.is_empty() {
        block.push_str(&format!(
            "  {}\n",
            theme.muted("No domain guards active in bare core profile.")
        ));
    } else {
        for g in guard_ids {
            block.push_str(&format!(
                "  {} {}\n",
                theme.ok("🔒"),
                theme.paint(&theme.fg_sgr, g)
            ));
        }
    }
    block
}

fn format_context_block(
    app: &ArahAgentApp,
    theme: &ResolvedTheme,
    tool_specs_len: usize,
    guard_count: usize,
) -> String {
    let hist = app
        .session
        .read()
        .ok()
        .and_then(|s| s.derive_model_messages(None).ok())
        .unwrap_or_default();
    let live_uids = app
        .services
        .tape
        .read()
        .map(|t| t.live_drop_uids())
        .unwrap_or_default();
    let ctx_window = app.active_context_window();
    let cm = ContextManager::new(
        "arah-agent context inspection",
        ctx_window,
        app.config.loop_cfg.compaction_trigger_ratio,
    );
    let built = cm.build_context(&hist, None, &live_uids);
    let bar = render_context_bar(built.estimated_tokens, ctx_window, 12);
    let mut out = format!("\n  {}\n", theme.bold("Context Window Breakdown"));
    out.push_str(&format!(
        "  ├── Budget:   {bar} ({} / {} est tokens)\n",
        format_tokens_compact(built.estimated_tokens),
        format_tokens_compact(ctx_window)
    ));
    out.push_str(&format!(
        "  ├── Messages: {} active branch entries ({} tool obs masked)\n",
        built.messages.len(),
        built.masked_observations
    ));
    out.push_str(&format!(
        "  ├── Tape:     {} preserved live TapeStore UIDs\n",
        built.preserved_tape_uids.len()
    ));
    out.push_str(&format!(
        "  └── Tools:    {tool_specs_len} registered ({guard_count} monotonic guards)\n"
    ));
    out
}

const MAX_DEFERRED_DELTA_BYTES: usize = 512 * 1024;
const MAX_DEFERRED_EVENTS: usize = 512;
const OSC52_MAX_RAW_BYTES: usize = 74 * 1024;

fn push_commit_chunk(buf: &mut String, text: &str) {
    buf.push_str(text);
    if !text.ends_with('\n') {
        buf.push('\n');
    }
}

fn append_bounded_delta(dst: &mut String, chunk: &str, max_bytes: usize) {
    if dst.len() >= max_bytes {
        return;
    }
    let remain = max_bytes - dst.len();
    if chunk.len() <= remain {
        dst.push_str(chunk);
    } else {
        let mut end = remain;
        while end > 0 && !chunk.is_char_boundary(end) {
            end -= 1;
        }
        dst.push_str(&chunk[..end]);
    }
}

fn push_deferred_stream_event(deferred: &mut Vec<StreamEvent>, ev: StreamEvent) {
    match ev {
        StreamEvent::TextDelta(t) => {
            if let Some(StreamEvent::TextDelta(prev)) = deferred.last_mut() {
                append_bounded_delta(prev, &t, MAX_DEFERRED_DELTA_BYTES);
                return;
            }
            if deferred.len() < MAX_DEFERRED_EVENTS {
                let mut buf = String::new();
                append_bounded_delta(&mut buf, &t, MAX_DEFERRED_DELTA_BYTES);
                deferred.push(StreamEvent::TextDelta(buf));
            }
        }
        StreamEvent::ThinkingDelta(t) => {
            if let Some(StreamEvent::ThinkingDelta(prev)) = deferred.last_mut() {
                append_bounded_delta(prev, &t, MAX_DEFERRED_DELTA_BYTES);
                return;
            }
            if deferred.len() < MAX_DEFERRED_EVENTS {
                let mut buf = String::new();
                append_bounded_delta(&mut buf, &t, MAX_DEFERRED_DELTA_BYTES);
                deferred.push(StreamEvent::ThinkingDelta(buf));
            }
        }
        StreamEvent::ToolCallDelta { name: None, .. } => {
            // No-op during TUI replay; drop immediately so large streaming tool args
            // cannot saturate `MAX_DEFERRED_EVENTS` and starve real Text/ToolEnd events.
        }
        StreamEvent::ToolCallDelta {
            index,
            name: Some(name),
            args_delta,
        } => {
            if let Some(StreamEvent::ToolCallDelta {
                index: prev_idx,
                name: Some(prev_name),
                ..
            }) = deferred.last()
                && *prev_idx == index
                && prev_name == &name
            {
                return;
            }
            if deferred.len() < MAX_DEFERRED_EVENTS {
                deferred.push(StreamEvent::ToolCallDelta {
                    index,
                    name: Some(name),
                    args_delta,
                });
            }
        }
        StreamEvent::SubagentProgress {
            subagent_id,
            role,
            state,
            turn,
            active_tool,
            elapsed_ms,
            guard_blocks,
        } => {
            if state == "running"
                && let Some(existing) = deferred.iter_mut().rev().find(|prev| {
                    matches!(
                        prev,
                        StreamEvent::SubagentProgress {
                            subagent_id: pid,
                            state: pst,
                            ..
                        } if pid == &subagent_id && pst == "running"
                    )
                })
            {
                *existing = StreamEvent::SubagentProgress {
                    subagent_id,
                    role,
                    state,
                    turn,
                    active_tool,
                    elapsed_ms,
                    guard_blocks,
                };
                return;
            }
            if deferred.len() < MAX_DEFERRED_EVENTS {
                deferred.push(StreamEvent::SubagentProgress {
                    subagent_id,
                    role,
                    state,
                    turn,
                    active_tool,
                    elapsed_ms,
                    guard_blocks,
                });
            }
        }
        other => {
            if deferred.len() < MAX_DEFERRED_EVENTS {
                deferred.push(other);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct LiveSubagentStatus {
    role: String,
    state: String,
    turn: usize,
    active_tool: Option<String>,
    elapsed_ms: u64,
    guard_blocks: usize,
}

#[derive(Default)]
struct StreamTurnState {
    current_turn: usize,
    thinking_buf: String,
    active_tool: Option<(String, String)>,
    tool_args_map: HashMap<String, String>,
    live_line_buf: String,
    block_buf: String,
    in_fence: bool,
    in_table: bool,
    committed_any_stream_lines: bool,
    committed_tool_cards: usize,
    committed_inline_diffs: usize,
    subagent_live: BTreeMap<String, LiveSubagentStatus>,
    subagent_last_milestone: HashMap<String, String>,
    last_subagent_id: Option<String>,
    goal_banner: Option<String>,
    last_goal_round: usize,
    swarm_banner: Option<String>,
    last_compacted_tokens: Option<usize>,
}

impl StreamTurnState {
    fn active_subagent_banner(&self) -> Option<(String, bool)> {
        let running: Vec<(&String, &LiveSubagentStatus)> = self
            .subagent_live
            .iter()
            .filter(|(_, s)| s.state == "running")
            .collect();
        if running.is_empty() {
            return None;
        }
        let (_, lead) = self
            .last_subagent_id
            .as_ref()
            .and_then(|id| running.iter().find(|(k, _)| *k == id))
            .copied()
            .unwrap_or(running[0]);
        let total_guard_blocks: usize = running.iter().map(|(_, s)| s.guard_blocks).sum();
        let dur = format_duration_compact(lead.elapsed_ms);
        let mut line = if let Some(ref tool) = lead.active_tool {
            format!(
                "subagent {} · turn {} · {} · {dur}",
                lead.role, lead.turn, tool
            )
        } else if lead.turn > 0 {
            format!(
                "subagent {} · {} · turn {} · {dur}",
                lead.role, lead.state, lead.turn
            )
        } else {
            format!("subagent {} · {} · {dur}", lead.role, lead.state)
        };
        if running.len() > 1 {
            line.push_str(&format!(" (+{} running)", running.len() - 1));
        }
        if total_guard_blocks > 0 {
            line.push_str(&format!(
                " · {total_guard_blocks} guard block{}",
                if total_guard_blocks == 1 { "" } else { "s" }
            ));
        }
        Some((line, total_guard_blocks > 0))
    }
}

struct StreamRenderCtx<'a> {
    pending_commit: &'a mut String,
    theme: &'a ResolvedTheme,
    detail_level: DetailLevel,
    width: usize,
    output_ledger: &'a mut TranscriptOutputLedger,
    last_diff_text: &'a mut String,
    goal_store: Option<&'a Arc<RwLock<GoalStore>>>,
    swarm: Option<&'a Arc<SwarmCoordinator>>,
}

/// Immediately flushes `thinking_buf` into `output_ledger` (as `InspectableKind::Thinking`)
/// and commits a quiet chronological summary line (or expanded excerpt in `DetailLevel::Expanded`)
/// BEFORE any streaming text or tool card so reasoning NEVER splits a final response.
fn flush_thinking_buf(st: &mut StreamTurnState, ctx: &mut StreamRenderCtx<'_>, emit_visual: bool) {
    if st.thinking_buf.is_empty() {
        return;
    }
    let raw = std::mem::take(&mut st.thinking_buf);
    if raw.trim().is_empty() {
        return;
    }
    let line_count = raw.lines().filter(|l| !l.trim().is_empty()).count().max(1);
    let char_count = raw.chars().count();
    let title = if st.current_turn > 0 {
        format!("Thinking (turn {})", st.current_turn)
    } else {
        "Thinking trace".to_string()
    };
    ctx.output_ledger.push(
        InspectableKind::Thinking,
        title,
        format!("{line_count} lines"),
        format!("{char_count} chars"),
        raw.clone(),
        current_hhmm(),
    );
    if emit_visual {
        match ctx.detail_level {
            DetailLevel::Expanded => {
                let blk = render_thinking_block(ctx.theme, &raw, 24, ctx.width);
                if !blk.is_empty() {
                    push_commit_chunk(ctx.pending_commit, &blk);
                }
            }
            DetailLevel::Compact | DetailLevel::Details => {
                let summary = render_thinking_summary_line(ctx.theme, line_count, ctx.width);
                if !summary.is_empty() {
                    push_commit_chunk(ctx.pending_commit, &summary);
                }
            }
        }
    }
}

const AUTO_REFINE_OK_MARKER: &str = "[AUTO_REFINE_OK]";

/// Strips the internal `[AUTO_REFINE_OK]` sentinel from a line of streamed text.
/// Returns `None` when the line consisted solely of the sentinel and whitespace,
/// preventing sentinel-only auto-refine responses from leaking into scrollback.
fn strip_auto_refine_ok_line(line: &str) -> Option<String> {
    if !line.contains(AUTO_REFINE_OK_MARKER) {
        return Some(line.to_string());
    }
    let stripped = line.replace(AUTO_REFINE_OK_MARKER, "");
    if stripped.trim().is_empty() {
        None
    } else if line.trim_start().starts_with(AUTO_REFINE_OK_MARKER) {
        Some(stripped.trim_start().to_string())
    } else {
        Some(stripped.trim_end().to_string())
    }
}

/// Returns `true` when `trimmed_l` looks like a piped or pipeless GFM table row
/// (not inside a code fence, heading `#`, or blockquote `>`).
fn looks_like_table_row(trimmed_l: &str) -> bool {
    if trimmed_l.is_empty()
        || trimmed_l.starts_with('#')
        || trimmed_l.starts_with('>')
        || trimmed_l.starts_with("```")
    {
        return false;
    }
    if trimmed_l.starts_with('|') {
        return true;
    }
    if !trimmed_l.contains('|') {
        return false;
    }
    let chars: Vec<char> = trimmed_l.chars().collect();
    let mut i = 0usize;
    let mut code_ticks = 0usize;
    let mut pipes = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && code_ticks == 0 && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if ch == '`' {
            let mut run = 0usize;
            while i + run < chars.len() && chars[i + run] == '`' {
                run += 1;
            }
            if code_ticks == 0 {
                let mut j = i + run;
                let mut has_close = false;
                while j < chars.len() {
                    if chars[j] == '`' {
                        let mut crun = 0usize;
                        while j + crun < chars.len() && chars[j + crun] == '`' {
                            crun += 1;
                        }
                        if crun == run {
                            has_close = true;
                            break;
                        }
                        j += crun;
                        continue;
                    }
                    j += 1;
                }
                if has_close {
                    code_ticks = run;
                }
            } else if run == code_ticks {
                code_ticks = 0;
            }
            i += run;
            continue;
        }
        if ch == '|' && code_ticks == 0 {
            pipes += 1;
        }
        i += 1;
    }
    pipes >= 1
}

/// Flushes any buffered Markdown table/fence block and partial trailing line together through
/// `render_markdown` so column widths, alignment, and inline spans render identically during
/// streaming and after completion.
fn flush_markdown_buffers(st: &mut StreamTurnState, ctx: &mut StreamRenderCtx<'_>) {
    let rem_line = std::mem::take(&mut st.live_line_buf);
    let rem_line_clean = rem_line.trim_end_matches('\r');
    let effective_rem = if st.in_fence {
        Some(rem_line_clean.to_string())
    } else {
        strip_auto_refine_ok_line(rem_line_clean)
    };
    if let Some(ref clean_rem) = effective_rem
        && !clean_rem.trim().is_empty()
    {
        if !st.block_buf.is_empty() && !st.block_buf.ends_with('\n') {
            st.block_buf.push('\n');
        }
        st.block_buf.push_str(clean_rem);
    }
    st.in_fence = false;
    st.in_table = false;
    if !st.block_buf.trim().is_empty() {
        let rem = std::mem::take(&mut st.block_buf);
        push_commit_chunk(
            ctx.pending_commit,
            &render_markdown(ctx.theme, &rem, ctx.width),
        );
        st.committed_any_stream_lines = true;
    } else {
        st.block_buf.clear();
    }
}

fn process_stream_event(ev: StreamEvent, st: &mut StreamTurnState, ctx: &mut StreamRenderCtx<'_>) {
    let w = ctx.width;
    match ev {
        StreamEvent::TurnStart { turn } => {
            if turn > 1 {
                flush_markdown_buffers(st, ctx);
                flush_thinking_buf(st, ctx, true);
                st.committed_any_stream_lines = false;
            }
            st.current_turn = turn;
            st.thinking_buf.clear();
            st.live_line_buf.clear();
            st.block_buf.clear();
            st.in_fence = false;
            st.in_table = false;
            st.active_tool = None;
        }
        StreamEvent::ThinkingDelta(t) => {
            st.thinking_buf.push_str(&t);
        }
        StreamEvent::TextDelta(t) => {
            if !st.thinking_buf.is_empty()
                && t.trim().is_empty()
                && st.live_line_buf.is_empty()
                && st.block_buf.is_empty()
            {
                return;
            }
            if !t.trim().is_empty() && !st.thinking_buf.is_empty() {
                flush_thinking_buf(st, ctx, true);
            }
            st.live_line_buf.push_str(&t);
            while let Some(nl) = st.live_line_buf.find('\n') {
                let raw_line = st.live_line_buf[..nl].trim_end_matches('\r').to_string();
                st.live_line_buf.drain(..=nl);
                let settled_line = if st.in_fence {
                    raw_line
                } else {
                    match strip_auto_refine_ok_line(&raw_line) {
                        Some(clean) => clean,
                        None => continue,
                    }
                };
                let trimmed_l = settled_line.trim_start();
                if trimmed_l.starts_with("```") {
                    if st.in_table && !st.block_buf.is_empty() {
                        let tbl = std::mem::take(&mut st.block_buf);
                        st.in_table = false;
                        push_commit_chunk(ctx.pending_commit, &render_markdown(ctx.theme, &tbl, w));
                        st.committed_any_stream_lines = true;
                    }
                    st.block_buf.push_str(&settled_line);
                    st.block_buf.push('\n');
                    if st.in_fence {
                        st.in_fence = false;
                        let blk = std::mem::take(&mut st.block_buf);
                        push_commit_chunk(ctx.pending_commit, &render_markdown(ctx.theme, &blk, w));
                        st.committed_any_stream_lines = true;
                    } else {
                        st.in_fence = true;
                    }
                    continue;
                }
                if st.in_fence {
                    st.block_buf.push_str(&settled_line);
                    st.block_buf.push('\n');
                    continue;
                }
                if looks_like_table_row(trimmed_l) {
                    st.in_table = true;
                    st.block_buf.push_str(&settled_line);
                    st.block_buf.push('\n');
                    continue;
                }
                if st.in_table && !st.block_buf.is_empty() {
                    let tbl = std::mem::take(&mut st.block_buf);
                    st.in_table = false;
                    push_commit_chunk(ctx.pending_commit, &render_markdown(ctx.theme, &tbl, w));
                    st.committed_any_stream_lines = true;
                }
                let rendered = render_markdown(ctx.theme, &settled_line, w)
                    .trim_end_matches('\n')
                    .to_string();
                push_commit_chunk(ctx.pending_commit, &rendered);
                st.committed_any_stream_lines = true;
            }
        }
        StreamEvent::ToolCallDelta { name: Some(n), .. } => {
            if !n.is_empty() {
                st.active_tool = Some((n, String::new()));
            }
        }
        StreamEvent::ToolCallDelta { .. } => {}
        StreamEvent::ToolStart {
            call_id,
            name,
            args_preview,
        } => {
            flush_markdown_buffers(st, ctx);
            flush_thinking_buf(st, ctx, true);
            if !args_preview.trim().is_empty() {
                st.tool_args_map.insert(call_id, args_preview.clone());
            }
            st.active_tool = Some((name, args_preview));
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
            st.active_tool = None;
            let args_prev = st.tool_args_map.remove(&call_id);
            let best_output = output_full
                .as_deref()
                .or(output_preview.as_deref())
                .unwrap_or(&summary);
            let effective_lines = if output_lines > 0 {
                output_lines
            } else if best_output.trim().is_empty() {
                0
            } else {
                best_output.lines().count()
            };
            if let Some(ref d) = diff
                && !d.trim().is_empty()
            {
                *ctx.last_diff_text = d.clone();
                st.committed_inline_diffs += 1;
            }
            let inspect_body = match &diff {
                Some(d) if !d.trim().is_empty() => {
                    if best_output.trim().is_empty()
                        || best_output.trim() == "ok"
                        || best_output.contains(d.as_str())
                    {
                        d.clone()
                    } else {
                        format!("{d}\n\n── tool output ──\n{best_output}")
                    }
                }
                _ => best_output.to_string(),
            };
            let dur = format_duration_compact(elapsed_ms);
            let status_meta = if let Some(ref g) = blocked_by {
                format!("blocked:{g} · {dur}")
            } else if ok {
                format!("ok · {dur} · {effective_lines} lines")
            } else {
                format!("failed · {dur} · {effective_lines} lines")
            };
            ctx.output_ledger.push(
                InspectableKind::Tool,
                name.clone(),
                args_prev.clone().unwrap_or_default(),
                status_meta,
                inspect_body,
                current_hhmm(),
            );

            let card_output = output_full
                .as_deref()
                .or(output_preview.as_deref())
                .or(Some(summary.as_str()));
            let mut card = render_tool_card_compressed(
                ctx.theme,
                &ToolCardData {
                    name: &name,
                    ok,
                    elapsed_ms,
                    args_preview: args_prev.as_deref(),
                    output_text: card_output,
                    total_lines: effective_lines,
                    diff: diff.as_deref(),
                    detail: ctx.detail_level,
                },
                w,
            );
            if let Some(guard) = blocked_by.as_deref() {
                card.push_str(&format!(
                    "  {} Guard blocked: {}\n",
                    ctx.theme.warn("⊘"),
                    ctx.theme.warn(guard)
                ));
            }
            flush_markdown_buffers(st, ctx);
            flush_thinking_buf(st, ctx, true);
            push_commit_chunk(ctx.pending_commit, &card);
            st.committed_tool_cards += 1;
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
            flush_markdown_buffers(st, ctx);
            flush_thinking_buf(st, ctx, true);
            let title = if max_passes > 0 && pass > 0 {
                format!("Auto-refine ({phase} {pass}/{max_passes})")
            } else {
                format!("Auto-refine ({phase})")
            };
            if details.is_some() || revision_id.is_some() {
                let mut body = summary.clone();
                if let Some(ref rev) = revision_id {
                    body.push_str(&format!("\nrevision_id: {rev}"));
                }
                if let Some(ref det) = details
                    && !det.trim().is_empty()
                {
                    body.push_str("\n\n");
                    body.push_str(det);
                }
                let meta = format!(
                    "pass {pass}/{max_passes} · {}",
                    if verifier_passed {
                        "verified"
                    } else {
                        "failed"
                    }
                );
                ctx.output_ledger.push(
                    InspectableKind::Refinement,
                    title.clone(),
                    revision_id.clone().unwrap_or_else(|| phase.clone()),
                    meta,
                    body,
                    current_hhmm(),
                );
            }
            let card = render_refinement_card(
                ctx.theme,
                &title,
                &summary,
                revision_id.as_deref(),
                verifier_passed,
                ctx.detail_level,
                w,
            );
            push_commit_chunk(ctx.pending_commit, &card);
        }
        StreamEvent::SubagentProgress {
            subagent_id,
            role,
            state,
            turn,
            active_tool,
            elapsed_ms,
            guard_blocks,
        } => {
            let state_lc = state.trim().to_ascii_lowercase();
            st.last_subagent_id = Some(subagent_id.clone());
            if state_lc == "running" {
                st.subagent_live.insert(
                    subagent_id.clone(),
                    LiveSubagentStatus {
                        role: role.clone(),
                        state: state_lc.clone(),
                        turn,
                        active_tool,
                        elapsed_ms,
                        guard_blocks,
                    },
                );
            } else {
                st.subagent_live.remove(&subagent_id);
            }

            let prev_milestone = st.subagent_last_milestone.get(&subagent_id).cloned();
            let dur = format_duration_compact(elapsed_ms);
            let guard_note = if guard_blocks > 0 {
                format!(
                    " · {guard_blocks} guard block{}",
                    if guard_blocks == 1 { "" } else { "s" }
                )
            } else {
                String::new()
            };
            let short_id: String = subagent_id.chars().take(12).collect();
            if state_lc == "running" && prev_milestone.is_none() {
                st.subagent_last_milestone
                    .insert(subagent_id, "running".to_string());
                flush_markdown_buffers(st, ctx);
                flush_thinking_buf(st, ctx, true);
                push_commit_chunk(
                    ctx.pending_commit,
                    &format!(
                        "  {} {}",
                        ctx.theme.accent("▸"),
                        ctx.theme
                            .muted(&format!("subagent {role} ({short_id}) started"))
                    ),
                );
            } else if state_lc != "running" && prev_milestone.as_deref() != Some(state_lc.as_str())
            {
                st.subagent_last_milestone
                    .insert(subagent_id, state_lc.clone());
                let line = match state_lc.as_str() {
                    "completed" => format!(
                        "  {} {}",
                        ctx.theme.ok("✓"),
                        ctx.theme.muted(&format!(
                            "subagent {role} completed · {turn} turn(s) · {dur}{guard_note}"
                        ))
                    ),
                    "cancelled" => format!(
                        "  {} {}",
                        ctx.theme.warn("!"),
                        ctx.theme
                            .muted(&format!("subagent {role} cancelled · {dur}{guard_note}"))
                    ),
                    other => format!(
                        "  {} {}",
                        ctx.theme.error("✗"),
                        ctx.theme.muted(&format!(
                            "subagent {role} {other} · {turn} turn(s) · {dur}{guard_note}"
                        ))
                    ),
                };
                flush_markdown_buffers(st, ctx);
                flush_thinking_buf(st, ctx, true);
                push_commit_chunk(ctx.pending_commit, &line);
            }
        }
        StreamEvent::GoalProgress {
            round,
            max_rounds,
            status,
            summary,
        } => {
            let criteria_counts = ctx.goal_store.and_then(|gs| {
                gs.read().ok().and_then(|g| {
                    g.current().map(|rec| {
                        let done = rec.checklist.iter().filter(|c| c.done).count();
                        (done, rec.checklist.len())
                    })
                })
            });
            let criteria_tag = match criteria_counts {
                Some((done, total)) if total > 0 => format!(" ({done}/{total})"),
                _ => String::new(),
            };
            st.goal_banner = Some(format!(
                "goal {round}/{max_rounds} · {status}{criteria_tag}"
            ));
            let is_terminal = !status.eq_ignore_ascii_case("continuing");
            if round > st.last_goal_round || is_terminal {
                flush_markdown_buffers(st, ctx);
                flush_thinking_buf(st, ctx, true);
                st.last_goal_round = round;
                let divider_label =
                    format!("goal round {round}/{max_rounds} · {status}{criteria_tag}");
                let divider_tone = if status.eq_ignore_ascii_case("stalled")
                    || status.eq_ignore_ascii_case("max_rounds")
                    || status.eq_ignore_ascii_case("blocked")
                {
                    ctx.theme.warn(&divider_label)
                } else if status.eq_ignore_ascii_case("completed") {
                    ctx.theme.ok(&divider_label)
                } else {
                    ctx.theme.accent(&divider_label)
                };
                let mut block = format!(
                    "  {} {divider_tone} {}",
                    ctx.theme.dim("──"),
                    ctx.theme.dim("──")
                );
                if is_terminal && !summary.trim().is_empty() {
                    block.push_str(&format!(
                        "\n  {} {}",
                        ctx.theme.dim("·"),
                        ctx.theme
                            .muted(&truncate_to_width(summary.trim(), w.saturating_sub(6)))
                    ));
                }
                push_commit_chunk(ctx.pending_commit, &block);
            }
        }
        StreamEvent::Compaction {
            before_tokens,
            after_tokens,
            summary_preview: _,
        } => {
            flush_markdown_buffers(st, ctx);
            flush_thinking_buf(st, ctx, true);
            st.last_compacted_tokens = Some(after_tokens);
            let before_s = format_tokens_compact(before_tokens);
            let after_s = format_tokens_compact(after_tokens);
            push_commit_chunk(
                ctx.pending_commit,
                &format!(
                    "  {} {}",
                    ctx.theme.dim("·"),
                    ctx.theme.dim(&format!(
                        "compacted context {before_s} -> {after_s} (checkpoint persisted)"
                    ))
                ),
            );
        }
        StreamEvent::SwarmUpdate {
            swarm_id,
            kind,
            actor,
            summary,
        } => {
            let short_sum = truncate_to_width(&summary, 52);
            st.swarm_banner = Some(format!("swarm · {actor} · {kind}: {short_sum}"));

            let mut ledger_body = format!(
                "[SWARM] {swarm_id}\n· actor: {actor}\n· event: {kind}\n· summary: {summary}\n"
            );
            if let Some(anchor) = ctx.swarm.and_then(|sw| sw.render_active_swarm_anchor()) {
                ledger_body.push_str("\n[BOARD]\n");
                ledger_body.push_str(&anchor);
                ledger_body.push('\n');
            }
            ctx.output_ledger.push(
                InspectableKind::Swarm,
                format!("Swarm {actor} ({kind})"),
                swarm_id,
                format!("{actor} · {kind}"),
                ledger_body,
                current_hhmm(),
            );

            let kind_lc = kind.trim().to_ascii_lowercase();
            let line_opt = match kind_lc.as_str() {
                "merge_conflict" | "watchdog_escalation" | "budget_exceeded" | "escalation" => {
                    Some(format!(
                        "  {} {}",
                        ctx.theme.warn("!"),
                        ctx.theme.warn(&format!(
                            "swarm {actor} · {kind}: {}",
                            truncate_to_width(&summary, w.saturating_sub(24))
                        ))
                    ))
                }
                "merged" | "verification_receipt" => Some(format!(
                    "  {} {}",
                    ctx.theme.ok("✓"),
                    ctx.theme.muted(&format!(
                        "swarm {actor} · {kind}: {}",
                        truncate_to_width(&summary, w.saturating_sub(24))
                    ))
                )),
                "init" | "worker_spawned" | "worker_finished" | "stopped" | "decision"
                | "merged_no_changes" => Some(format!(
                    "  {} {}",
                    ctx.theme.accent("◈"),
                    ctx.theme.muted(&format!(
                        "swarm {actor} · {kind}: {}",
                        truncate_to_width(&summary, w.saturating_sub(24))
                    ))
                )),
                _ => None,
            };
            if let Some(line) = line_opt {
                flush_markdown_buffers(st, ctx);
                flush_thinking_buf(st, ctx, true);
                push_commit_chunk(ctx.pending_commit, &line);
            }
        }
    }
}

struct InspectorOverlayIo<'a, W: Write> {
    writer: &'a mut W,
    dock: &'a mut InlineDock,
    theme: &'a ResolvedTheme,
    detail_level: &'a mut DetailLevel,
    term_stop: &'a AtomicBool,
}

/// Runs the alt-screen `Ctrl+O` full-output inspector overlay guarded by RAII `AltScreenGuard`.
/// When invoked during an active streaming turn, drains `active_ev_rx` into `deferred_events`
/// (coalescing consecutive text/thinking deltas safely) so ZERO streaming chunks or tool
/// completions are lost while inspecting!
fn run_output_inspector_overlay<W: Write>(
    io_ctx: &mut InspectorOverlayIo<'_, W>,
    ledger: &TranscriptOutputLedger,
    inspector: &mut OutputInspectorState,
    mut active_ev_rx: Option<&mut tokio::sync::mpsc::UnboundedReceiver<StreamEvent>>,
    deferred_events: &mut Vec<StreamEvent>,
) -> Result<()> {
    io_ctx.dock.clear(io_ctx.writer)?;
    inspector.open_latest(ledger);
    let mut alt_guard = AltScreenGuard::enter(io_ctx.writer)?;

    let mut last_screen = String::new();
    let loop_res: Result<()> = (|| {
        loop {
            if io_ctx.term_stop.load(Ordering::SeqCst) {
                break;
            }
            if let Some(rx) = active_ev_rx.as_deref_mut() {
                while let Ok(ev) = rx.try_recv() {
                    push_deferred_stream_event(deferred_events, ev);
                }
            }
            inspector.set_live_buffered_count(deferred_events.len());
            let (w, h) = terminal_size_clamped();
            let screen =
                inspector.render_inspector_screen(ledger, io_ctx.theme, *io_ctx.detail_level, w, h);
            if screen != last_screen {
                let normalized = normalize_crlf(&screen);
                write!(
                    io_ctx.writer,
                    "{DEC_2026_BEGIN}\x1b[?7l\x1b[H\x1b[2J{normalized}\x1b[0m\x1b[?7h{DEC_2026_END}"
                )?;
                io_ctx.writer.flush()?;
                last_screen = screen;
            }

            if !event::poll(Duration::from_millis(50))? {
                continue;
            }
            let ev = event::read()?;
            match ev {
                Event::Resize(new_w, _) => {
                    io_ctx.dock.handle_resize(new_w as usize);
                    last_screen.clear();
                }
                Event::Key(k)
                    if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat =>
                {
                    let viewport_rows = h.max(4).saturating_sub(4).max(1);
                    let total_rows = inspector.total_visual_lines(ledger, w);
                    if inspector.search_active {
                        match (k.code, k.modifiers) {
                            (KeyCode::Esc, _) => inspector.cancel_search(),
                            (KeyCode::Enter, _) => inspector.commit_search(),
                            (KeyCode::Backspace, _) => inspector.pop_search_char(),
                            (KeyCode::Char('o'), KeyModifiers::CONTROL)
                            | (KeyCode::Char('c'), KeyModifiers::CONTROL) => break,
                            (KeyCode::Char(c), m)
                                if !m.contains(KeyModifiers::CONTROL)
                                    && !m.contains(KeyModifiers::ALT) =>
                            {
                                inspector.push_search_char(c);
                            }
                            _ => {}
                        }
                    } else {
                        match (k.code, k.modifiers) {
                            (KeyCode::Esc, _)
                            | (KeyCode::Char('q'), KeyModifiers::NONE)
                            | (KeyCode::Char('o'), KeyModifiers::CONTROL)
                            | (KeyCode::Char('c'), KeyModifiers::CONTROL) => break,
                            (KeyCode::Char('h'), KeyModifiers::NONE) => {
                                if !inspector.wrap_lines {
                                    inspector.scroll_left(8);
                                }
                            }
                            (KeyCode::Char('l'), KeyModifiers::NONE) => {
                                if !inspector.wrap_lines {
                                    inspector.scroll_right(8);
                                }
                            }
                            (KeyCode::Left, m) if m.contains(KeyModifiers::SHIFT) => {
                                if !inspector.wrap_lines {
                                    inspector.scroll_left(8);
                                }
                            }
                            (KeyCode::Right, m) if m.contains(KeyModifiers::SHIFT) => {
                                if !inspector.wrap_lines {
                                    inspector.scroll_right(8);
                                }
                            }
                            (KeyCode::Left, _)
                            | (KeyCode::Char('['), _)
                            | (KeyCode::BackTab, _) => inspector.select_prev(ledger),
                            (KeyCode::Right, _) | (KeyCode::Char(']'), _) | (KeyCode::Tab, _) => {
                                inspector.select_next(ledger)
                            }
                            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                                inspector.scroll_up(1);
                            }
                            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                                inspector.scroll_down(1, viewport_rows, total_rows);
                            }
                            (KeyCode::PageUp, _) | (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                                inspector.scroll_up(viewport_rows);
                            }
                            (KeyCode::PageDown, _)
                            | (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                                inspector.scroll_down(viewport_rows, viewport_rows, total_rows);
                            }
                            (KeyCode::Home, _) | (KeyCode::Char('g'), KeyModifiers::NONE) => {
                                inspector.scroll_top();
                            }
                            (KeyCode::End, _) | (KeyCode::Char('G'), _) => {
                                inspector.scroll_bottom(viewport_rows, total_rows);
                            }
                            (KeyCode::Char('w'), KeyModifiers::NONE) => inspector.toggle_wrap(),
                            (KeyCode::Char('f'), KeyModifiers::NONE) => {
                                inspector.cycle_kind_filter(ledger);
                            }
                            (KeyCode::Char('/'), KeyModifiers::NONE) => inspector.start_search(),
                            (KeyCode::Char('n'), KeyModifiers::NONE) => {
                                inspector.next_match(viewport_rows);
                            }
                            (KeyCode::Char('N'), _) => inspector.prev_match(viewport_rows),
                            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                                if let Some(body) = inspector.current_body(ledger) {
                                    let via = copy_text_to_clipboard(io_ctx.writer, body);
                                    let osc52_only = !via.contains("system clipboard");
                                    let toast_msg =
                                        if osc52_only && body.len() > OSC52_MAX_RAW_BYTES {
                                            "Copied to clipboard (truncated to 74 KiB via OSC 52)"
                                                .to_string()
                                        } else {
                                            format!("Copied full output to clipboard ({via})")
                                        };
                                    inspector.status_toast = Some(toast_msg);
                                }
                            }
                            (KeyCode::Char('d'), KeyModifiers::NONE) => {
                                *io_ctx.detail_level = io_ctx.detail_level.next();
                                inspector.status_toast =
                                    Some(format!("Detail view: {}", io_ctx.detail_level.label()));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })();

    let _ = alt_guard.leave(io_ctx.writer);
    inspector.set_live_buffered_count(0);
    if let Some(rx) = active_ev_rx {
        while let Ok(ev) = rx.try_recv() {
            push_deferred_stream_event(deferred_events, ev);
        }
    }
    loop_res
}

struct KickoffTurn {
    display_text: String,
    model_prompt: String,
    badge: Option<String>,
    goal_override: Option<String>,
}

fn format_goal_status_tui(theme: &ResolvedTheme, rec: Option<&GoalRecord>) -> String {
    let Some(rec) = rec else {
        return format!(
            "  {} No active goal. Run `/goal <objective>` to start a durable autonomous goal.",
            theme.muted("·")
        );
    };
    let status_badge = match rec.status {
        GoalStatus::Active => theme.accent("active"),
        GoalStatus::Paused => theme.warn("paused"),
        GoalStatus::Completed => theme.ok("completed"),
        GoalStatus::Blocked => theme.error("blocked"),
    };
    let mut out = format!(
        "\n  {}  [{}]  ({}/{} rounds)\n",
        theme.bold("Durable Goal"),
        status_badge,
        rec.rounds_used,
        rec.max_rounds
    );
    out.push_str(&format!("  ├── ID:        {}\n", theme.dim(&rec.id)));
    out.push_str(&format!("  ├── Objective: {}\n", rec.objective));
    if !rec.checklist.is_empty() {
        let done_cnt = rec.checklist.iter().filter(|c| c.done).count();
        out.push_str(&format!(
            "  ├── Criteria ({done_cnt}/{}):\n",
            rec.checklist.len()
        ));
        for item in &rec.checklist {
            let mark = if item.done {
                theme.ok("[x]")
            } else {
                theme.muted("[ ]")
            };
            if let Some(ev) = item.evidence.as_deref().filter(|s| !s.trim().is_empty()) {
                out.push_str(&format!(
                    "  │   {mark} {}: {} {}\n",
                    theme.accent(&item.id),
                    item.description,
                    theme.dim(&format!("({})", truncate_to_width(ev, 48)))
                ));
            } else {
                out.push_str(&format!(
                    "  │   {mark} {}: {}\n",
                    theme.accent(&item.id),
                    item.description
                ));
            }
        }
    }
    if let Some(sum) = rec
        .completion_summary
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        out.push_str(&format!("  ├── Summary:   {}\n", theme.ok(sum)));
    }
    if let Some(reason) = rec
        .blocker_reason
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        out.push_str(&format!("  ├── Blocker:   {}\n", theme.error(reason)));
    }
    out.push_str(&format!(
        "  └── Controls:  {}\n",
        theme.dim("/goal status · /goal pause · /goal resume · /goal clear")
    ));
    out
}

fn format_goal_kickoff_prompt(objective: &str) -> String {
    format!(
        "Pursue and complete this durable goal thoroughly. Break down concrete acceptance criteria with `goal(action=\"update_checklist\", ...)`, execute and verify every requirement with real tool receipts, and call `goal(action=\"complete\", summary=...)` once fully verified (or `goal(action=\"block\", reason=...)` if genuinely blocked).\n\nObjective: {objective}"
    )
}

fn handle_goal_tui<W: Write>(
    app: &ArahAgentApp,
    stdout: &mut W,
    dock: &mut InlineDock,
    theme: &ResolvedTheme,
    raw_args: &str,
    allow_kickoff: bool,
) -> Result<Option<KickoffTurn>> {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
        let rec = read_goal_record(app);
        dock.commit_above(stdout, &format_goal_status_tui(theme, rec.as_ref()))?;
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("pause") {
        let res = app
            .goal_store
            .write()
            .map_err(|_| anyhow::anyhow!("goal store lock poisoned"))
            .and_then(|mut g| g.pause().map_err(anyhow::Error::from));
        match res {
            Ok(Some(rec)) => {
                dock.commit_above(
                    stdout,
                    &format!(
                        "  {} Goal paused ({}/{} rounds): {} (run `/goal resume` to continue)",
                        theme.ok("✓"),
                        rec.rounds_used,
                        rec.max_rounds,
                        truncate_to_width(&rec.objective, 56)
                    ),
                )?;
            }
            Ok(None) => {
                dock.commit_above(
                    stdout,
                    &format!("  {} No active goal to pause.", theme.muted("·")),
                )?;
            }
            Err(e) => {
                dock.commit_above(
                    stdout,
                    &format!("  {} Goal pause error: {e}", theme.error("✗")),
                )?;
            }
        }
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("clear") {
        let res = app
            .goal_store
            .write()
            .map_err(|_| anyhow::anyhow!("goal store lock poisoned"))
            .and_then(|mut g| g.clear().map_err(anyhow::Error::from));
        match res {
            Ok(()) => {
                dock.commit_above(
                    stdout,
                    &format!("  {} Cleared durable goal.", theme.ok("✓")),
                )?;
            }
            Err(e) => {
                dock.commit_above(
                    stdout,
                    &format!("  {} Goal clear error: {e}", theme.error("✗")),
                )?;
            }
        }
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("resume") {
        let res = app
            .goal_store
            .write()
            .map_err(|_| anyhow::anyhow!("goal store lock poisoned"))
            .and_then(|mut g| {
                let resumed = g.resume().map_err(anyhow::Error::from)?;
                let brief = g.render_goal_brief().unwrap_or_default();
                Ok((resumed, brief))
            });
        match res {
            Ok((Some(rec), brief)) => {
                dock.commit_above(
                    stdout,
                    &format!(
                        "  {} Resumed durable goal ({} · round {}/{}): {}",
                        theme.ok("✓"),
                        theme.dim(&rec.id),
                        rec.rounds_used,
                        rec.max_rounds,
                        rec.objective
                    ),
                )?;
                if allow_kickoff {
                    let model_prompt = format!(
                        "Resume and continue the active durable goal from its saved checkpoint. Inspect current workspace state first, complete all remaining work and criteria, and call `goal(action=\"complete\", summary=...)` only once verified.\n\n{brief}"
                    );
                    return Ok(Some(KickoffTurn {
                        display_text: format!("Resume goal: {}", rec.objective),
                        model_prompt,
                        badge: Some("goal resume".to_string()),
                        goal_override: Some(rec.objective),
                    }));
                }
            }
            Ok((None, _)) => {
                dock.commit_above(
                    stdout,
                    &format!(
                        "  {} No saved goal to resume. Start one with `/goal <objective>`.",
                        theme.muted("·")
                    ),
                )?;
            }
            Err(e) => {
                dock.commit_above(
                    stdout,
                    &format!("  {} Goal resume error: {e}", theme.error("✗")),
                )?;
            }
        }
        return Ok(None);
    }

    let max_rounds = app.config.loop_cfg.goal_max_rounds;
    let res = app
        .goal_store
        .write()
        .map_err(|_| anyhow::anyhow!("goal store lock poisoned"))
        .and_then(|mut g| {
            g.set_objective(trimmed, max_rounds)
                .map_err(anyhow::Error::from)
        });
    match res {
        Ok(rec) => {
            dock.commit_above(
                stdout,
                &format!(
                    "  {} Durable goal started ({} · max {} rounds): {}",
                    theme.ok("✓"),
                    theme.dim(&rec.id),
                    rec.max_rounds,
                    rec.objective
                ),
            )?;
            if allow_kickoff {
                let model_prompt = format_goal_kickoff_prompt(&rec.objective);
                return Ok(Some(KickoffTurn {
                    display_text: rec.objective.clone(),
                    model_prompt,
                    badge: Some("goal".to_string()),
                    goal_override: Some(rec.objective),
                }));
            }
        }
        Err(e) => {
            dock.commit_above(
                stdout,
                &format!("  {} Failed setting goal: {e}", theme.error("✗")),
            )?;
        }
    }
    Ok(None)
}

fn swarm_isolation_label(manifest: &SwarmManifest) -> &'static str {
    if manifest.use_worktrees && manifest.base_snapshot.is_some() {
        "git_worktree"
    } else if manifest.use_worktrees {
        "shared_workspace_with_leases (non-git)"
    } else {
        "shared_workspace_with_leases"
    }
}

fn format_swarm_status_tui(theme: &ResolvedTheme, snap: &SwarmStatusSnapshot) -> String {
    let m = &snap.manifest;
    let st_badge = match m.status.as_str() {
        "active" => theme.ok("active"),
        "stopped" => theme.dim("stopped"),
        other => theme.warn(other),
    };
    let budget = if snap.max_cost_usd > 0.0 {
        format!("${:.4} / ${:.4}", snap.spent_cost_usd, snap.max_cost_usd)
    } else {
        format!("${:.4} (unlimited)", snap.spent_cost_usd)
    };
    let mut out = format!(
        "\n  {}  {}  [{}]\n",
        theme.bold("Swarm"),
        theme.accent(&m.swarm_id),
        st_badge
    );
    out.push_str(&format!("  ├── Goal:      {}\n", m.goal));
    out.push_str(&format!(
        "  ├── Isolation: {} · max {} workers · {} active leases\n",
        swarm_isolation_label(m),
        m.max_workers,
        snap.active_leases.len()
    ));
    out.push_str(&format!(
        "  ├── Budget:    {budget} · {} running · {} unverified\n",
        snap.active_worker_count, snap.pending_unverified_count
    ));
    if m.workers.is_empty() {
        out.push_str(&format!(
            "  └── Workers:   {}\n",
            theme.muted("none spawned yet")
        ));
    } else {
        out.push_str(&format!("  ├── Workers ({}):\n", m.workers.len()));
        for w in m.workers.values() {
            let files_n = w.receipt.as_ref().map_or(0, |r| r.files_changed.len());
            let delta = w
                .receipt
                .as_ref()
                .filter(|r| r.insertions > 0 || r.deletions > 0)
                .map(|r| format!(" (+{}/-{})", r.insertions, r.deletions))
                .unwrap_or_default();
            let v_badge = if w.verified {
                theme.ok("✓ verified")
            } else if w.status == TaskStatus::FinishedUnverified {
                theme.warn("◌ unverified")
            } else if w.role.is_read_only() {
                theme.dim("read-only")
            } else {
                theme.muted(w.status.as_str())
            };
            out.push_str(&format!(
                "  │   · {:<16} [{}] {} · {files_n} file(s){delta} · {v_badge}\n",
                theme.accent(&w.name),
                w.role.as_str(),
                theme.dim(w.status.as_str()),
            ));
        }
        out.push_str(&format!(
            "  └── Inspect:   {}\n",
            theme.dim("(Ctrl+O for full swarm board, receipts & diffs)")
        ));
    }
    out
}

fn format_swarm_status_inspector(snap: &SwarmStatusSnapshot) -> String {
    let m = &snap.manifest;
    let budget = if snap.max_cost_usd > 0.0 {
        format!("${:.4} / ${:.4}", snap.spent_cost_usd, snap.max_cost_usd)
    } else {
        format!("${:.4} (unlimited)", snap.spent_cost_usd)
    };
    let mut out = format!(
        "[SWARM] {}\n· status: {}\n· goal: {}\n· isolation: {}\n· max_workers: {}\n· budget: {budget}\n· active_workers: {} · pending_unverified: {}\n",
        m.swarm_id,
        m.status,
        m.goal,
        swarm_isolation_label(m),
        m.max_workers,
        snap.active_worker_count,
        snap.pending_unverified_count
    );
    if !m.workers.is_empty() {
        out.push_str("\n[WORKER] Roster\n");
        for w in m.workers.values() {
            let prefix = if w.verified {
                "✓ [verified]"
            } else if w.status == TaskStatus::Failed {
                "✗ [failed]"
            } else {
                "·"
            };
            let iso = match w.isolation {
                IsolationMode::GitWorktree => "git_worktree",
                IsolationMode::SharedWorkspaceWithLeases => "shared_leases",
            };
            out.push_str(&format!(
                "{prefix} {} ({}, status={}, isolation={}, branch={})\n",
                w.name,
                w.role.as_str(),
                w.status.as_str(),
                iso,
                w.branch_name.as_deref().unwrap_or("-")
            ));
            if !w.leased_paths.is_empty() {
                out.push_str(&format!("  · leases: {}\n", w.leased_paths.join(", ")));
            }
            if let Some(ref r) = w.receipt {
                out.push_str(&format!(
                    "[RECEIPT] {} · files={} (+{}/-{}) · turns={} · tools={} · guard_blocks={}\n",
                    r.worker_name,
                    r.files_changed.len(),
                    r.insertions,
                    r.deletions,
                    r.turns_executed,
                    r.tool_calls_executed,
                    r.guard_blocks
                ));
                if let Some(ref sha) = r.diff_sha256 {
                    out.push_str(&format!("  · diff_sha256: {sha}\n"));
                }
                if let Some(ref vb) = r.verified_by {
                    let vp = if r.verified_passed == Some(true) {
                        "passed"
                    } else {
                        "failed"
                    };
                    out.push_str(&format!("  · verified_by: {vb} ({vp})\n"));
                }
                if let Some(ref notes) = r.verification_notes
                    && !notes.trim().is_empty()
                {
                    out.push_str(&format!("  · notes: {notes}\n"));
                }
            }
        }
    }
    if !snap.recent_board.is_empty() {
        out.push('\n');
        out.push_str(&format_swarm_board_inspector(&snap.recent_board));
    }
    out
}

fn format_swarm_board_tui(
    theme: &ResolvedTheme,
    entries: &[SwarmBoardEntry],
    width: usize,
) -> String {
    if entries.is_empty() {
        return format!("  {} Swarm board is empty.", theme.muted("·"));
    }
    let mut out = format!(
        "\n  {} ({} recent entries)\n",
        theme.bold("Swarm Board"),
        entries.len()
    );
    let body_w = width.saturating_sub(36).max(24);
    for e in entries {
        let mentions = if e.mentions.is_empty() {
            String::new()
        } else {
            format!(
                " -> {}",
                e.mentions
                    .iter()
                    .map(|m| format!("@{m}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        let kind_styled = match e.kind {
            SwarmEntryKind::VerificationReceipt => theme.ok(e.kind.as_str()),
            SwarmEntryKind::Escalation => theme.warn(e.kind.as_str()),
            SwarmEntryKind::Decision | SwarmEntryKind::Goal => theme.accent(e.kind.as_str()),
            _ => theme.dim(e.kind.as_str()),
        };
        let preview = truncate_to_width(&e.body.replace('\n', " "), body_w);
        out.push_str(&format!(
            "  · #{} [{}] {}{}: {}\n",
            e.seq,
            kind_styled,
            theme.bold(&e.author),
            theme.accent(&mentions),
            theme.muted(&preview)
        ));
    }
    out.push_str(&format!(
        "  {}\n",
        theme.dim("(Ctrl+O to inspect full swarm board & receipts)")
    ));
    out
}

fn format_swarm_board_inspector(entries: &[SwarmBoardEntry]) -> String {
    let swarm_id = entries.first().map_or("unknown", |e| e.swarm_id.as_str());
    let mut out = format!("[BOARD] {swarm_id} ({} entries)\n", entries.len());
    for e in entries {
        let mentions = if e.mentions.is_empty() {
            String::new()
        } else {
            format!(
                " -> {}",
                e.mentions
                    .iter()
                    .map(|m| format!("@{m}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        out.push_str(&format!(
            "\n#{} [{}] {}{mentions}\n{}\n",
            e.seq,
            e.kind.as_str(),
            e.author,
            e.body
        ));
        if let Some(ref r) = e.artifact_receipt {
            out.push_str(&format!(
                "[RECEIPT] {} · files={} (+{}/-{}) · diff_sha256={}\n",
                r.worker_name,
                r.files_changed.len(),
                r.insertions,
                r.deletions,
                r.diff_sha256.as_deref().unwrap_or("none")
            ));
        }
    }
    out
}

fn format_swarm_diff_inspector(worker: &str, diff: &WorktreeDiffSummary) -> String {
    let mut out = format!(
        "[DIFF] worker={worker}\n· base_sha: {}\n· worker_sha: {}\n· diff_sha256: {}\n· stats: {} file(s), +{} -{}\n",
        diff.base_sha,
        diff.worker_sha,
        diff.diff_sha256,
        diff.files_changed.len(),
        diff.insertions,
        diff.deletions
    );
    if !diff.files_changed.is_empty() {
        out.push_str("· files:\n");
        for f in &diff.files_changed {
            out.push_str(&format!("  · {f}\n"));
        }
    }
    if !diff.unified_diff.trim().is_empty() {
        out.push('\n');
        out.push_str(&diff.unified_diff);
        if !diff.unified_diff.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn build_swarm_coordinator_prompt(manifest: &SwarmManifest) -> String {
    format!(
        "Coordinate active swarm '{}' to accomplish the goal below using the `swarm` tool.\n\
         Goal: {}\n\n\
         Protocol:\n\
         1. Decompose the goal into bounded, non-overlapping file scopes and spawn parallel `author` workers (`swarm` action=\"spawn\", role=\"author\", leased_paths=[...]).\n\
         2. Wait for authors (`swarm` action=\"wait\") and inspect their diffs (`swarm` action=\"diff\").\n\
         3. For every author artifact in `finished_unverified`, spawn an independent read-only `verifier` worker (`role=\"verifier\"`, `target_worker=\"<author>\"`) that runs checks and records a verification verdict (`swarm` action=\"verify\", worker=\"<author>\", passed=true|false, notes=...). Never self-verify.\n\
         4. Merge only verified artifacts (`swarm` action=\"merge\"), resolve any conflict rescue branches cleanly, stop/clean up when complete, and synthesize the final verified summary citing concrete receipts and file paths.",
        manifest.swarm_id, manifest.goal
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_swarm_tui<W: Write>(
    app: &ArahAgentApp,
    stdout: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    output_ledger: &mut TranscriptOutputLedger,
    last_diff_text: &mut String,
    width: usize,
    raw_args: &str,
) -> Result<Option<KickoffTurn>> {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
        match app.swarm.status(None).await {
            Ok(Some(snap)) => {
                output_ledger.push(
                    InspectableKind::Swarm,
                    format!("Swarm status ({})", snap.manifest.swarm_id),
                    snap.manifest.status.clone(),
                    format!(
                        "{} workers · {} board entries",
                        snap.manifest.workers.len(),
                        snap.recent_board.len()
                    ),
                    format_swarm_status_inspector(&snap),
                    current_hhmm(),
                );
                dock.commit_above(stdout, &format_swarm_status_tui(theme, &snap))?;
            }
            Ok(None) => {
                dock.commit_above(
                    stdout,
                    &format!(
                        "  {} No active swarm. Run `/swarm <goal>` to launch a proof-carrying swarm.",
                        theme.muted("·")
                    ),
                )?;
            }
            Err(e) => {
                dock.commit_above(
                    stdout,
                    &format!("  {} Swarm status error: {e}", theme.error("✗")),
                )?;
            }
        }
        return Ok(None);
    }

    if trimmed.eq_ignore_ascii_case("board") {
        match app.swarm.read_board(None, None, Some(30)).await {
            Ok(entries) => {
                if !entries.is_empty() {
                    let sid = entries
                        .first()
                        .map(|e| e.swarm_id.clone())
                        .unwrap_or_default();
                    output_ledger.push(
                        InspectableKind::Swarm,
                        "Swarm board",
                        sid,
                        format!("{} entries", entries.len()),
                        format_swarm_board_inspector(&entries),
                        current_hhmm(),
                    );
                }
                dock.commit_above(stdout, &format_swarm_board_tui(theme, &entries, width))?;
            }
            Err(e) => {
                dock.commit_above(
                    stdout,
                    &format!("  {} Swarm board error: {e}", theme.error("✗")),
                )?;
            }
        }
        return Ok(None);
    }

    if trimmed.eq_ignore_ascii_case("post") {
        dock.commit_above(
            stdout,
            &format!("  {} Usage: /swarm post <message>", theme.muted("·")),
        )?;
        return Ok(None);
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "post ") {
        let msg = rest.trim();
        if msg.is_empty() {
            dock.commit_above(
                stdout,
                &format!("  {} Usage: /swarm post <message>", theme.muted("·")),
            )?;
            return Ok(None);
        }
        match app
            .swarm
            .post_message(None, "user", SwarmEntryKind::Post, msg, vec![], None)
            .await
        {
            Ok(entry) => {
                output_ledger.push(
                    InspectableKind::Swarm,
                    format!("Swarm post #{}", entry.seq),
                    entry.swarm_id.clone(),
                    "user · post",
                    format!(
                        "[BOARD] {}\n#{} [post] user\n{}",
                        entry.swarm_id, entry.seq, entry.body
                    ),
                    current_hhmm(),
                );
                dock.commit_above(
                    stdout,
                    &format!(
                        "  {} Posted #{} to swarm board ({})",
                        theme.ok("✓"),
                        entry.seq,
                        theme.dim(&entry.swarm_id)
                    ),
                )?;
            }
            Err(e) => {
                dock.commit_above(
                    stdout,
                    &format!("  {} Swarm post error: {e}", theme.error("✗")),
                )?;
            }
        }
        return Ok(None);
    }

    if trimmed.eq_ignore_ascii_case("diff") || strip_prefix_ascii_ci(trimmed, "diff ").is_some() {
        let worker_opt = if let Some(rest) = strip_prefix_ascii_ci(trimmed, "diff ")
            && !rest.trim().is_empty()
        {
            Some(rest.trim().to_string())
        } else {
            match app.swarm.status(None).await {
                Ok(Some(snap)) if !snap.manifest.workers.is_empty() => {
                    let items: Vec<SelectItem> = snap
                        .manifest
                        .workers
                        .values()
                        .map(|w| SelectItem {
                            id: w.name.clone(),
                            label: w.name.clone(),
                            badge: format!("{} · {}", w.role.as_str(), w.status.as_str()),
                            description: format!(
                                "{} file(s) · {}",
                                w.receipt.as_ref().map_or(0, |r| r.files_changed.len()),
                                if w.verified { "verified" } else { "unverified" }
                            ),
                        })
                        .collect();
                    let mut sel = SelectorState::new(
                        "Inspect Swarm Worker Diff",
                        "Pick a worker worktree to inspect",
                        items,
                        true,
                    );
                    run_inline_selector(
                        stdout,
                        dock,
                        theme,
                        &mut sel,
                        None::<fn(&SelectItem, &mut ResolvedTheme)>,
                    )?
                    .map(|p| p.id)
                }
                Ok(_) => {
                    dock.commit_above(
                        stdout,
                        &format!(
                            "  {} No active swarm workers to diff. Usage: /swarm diff <worker>",
                            theme.muted("·")
                        ),
                    )?;
                    None
                }
                Err(e) => {
                    dock.commit_above(
                        stdout,
                        &format!("  {} Swarm diff error: {e}", theme.error("✗")),
                    )?;
                    None
                }
            }
        };
        if let Some(worker) = worker_opt {
            match app.swarm.diff_worker(None, &worker).await {
                Ok(diff) => {
                    let short_sha = &diff.diff_sha256[..diff.diff_sha256.len().min(12)];
                    if !diff.unified_diff.trim().is_empty() {
                        *last_diff_text = diff.unified_diff.clone();
                    }
                    output_ledger.push(
                        InspectableKind::Swarm,
                        format!("Swarm diff ({worker})"),
                        format!("sha256:{short_sha}"),
                        format!(
                            "{} file(s) · +{} -{}",
                            diff.files_changed.len(),
                            diff.insertions,
                            diff.deletions
                        ),
                        format_swarm_diff_inspector(&worker, &diff),
                        current_hhmm(),
                    );
                    let mut summary = format!(
                        "\n  {} {}  {} {} · {} file(s) · sha256:{}\n",
                        theme.accent("◈"),
                        theme.bold(&format!("Swarm diff: {worker}")),
                        theme.paint(&theme.ins_sgr, &format!("+{}", diff.insertions)),
                        theme.paint(&theme.del_sgr, &format!("-{}", diff.deletions)),
                        diff.files_changed.len(),
                        theme.dim(short_sha)
                    );
                    for f in diff.files_changed.iter().take(12) {
                        summary.push_str(&format!("  · {f}\n"));
                    }
                    if diff.files_changed.len() > 12 {
                        summary.push_str(&format!(
                            "  {}\n",
                            theme.dim(&format!(
                                "... +{} more files",
                                diff.files_changed.len() - 12
                            ))
                        ));
                    }
                    if !diff.unified_diff.trim().is_empty() {
                        summary.push_str(&render_unified_diff(
                            theme,
                            &worker,
                            &diff.unified_diff,
                            width,
                        ));
                    }
                    summary.push_str(&format!(
                        "  {}\n",
                        theme.dim("(Ctrl+O to inspect full worker diff)")
                    ));
                    dock.commit_above(stdout, &summary)?;
                }
                Err(e) => {
                    dock.commit_above(
                        stdout,
                        &format!("  {} Swarm diff error: {e}", theme.error("✗")),
                    )?;
                }
            }
        }
        return Ok(None);
    }

    if trimmed.eq_ignore_ascii_case("merge") || strip_prefix_ascii_ci(trimmed, "merge ").is_some() {
        let worker_opt = if let Some(rest) = strip_prefix_ascii_ci(trimmed, "merge ")
            && !rest.trim().is_empty()
        {
            Some(rest.trim().to_string())
        } else {
            match app.swarm.status(None).await {
                Ok(Some(snap)) if !snap.manifest.workers.is_empty() => {
                    let items: Vec<SelectItem> = snap
                        .manifest
                        .workers
                        .values()
                        .map(|w| SelectItem {
                            id: w.name.clone(),
                            label: w.name.clone(),
                            badge: if w.verified {
                                "✓ verified".to_string()
                            } else {
                                format!("◌ {}", w.status.as_str())
                            },
                            description: format!(
                                "{} · {} file(s)",
                                w.role.as_str(),
                                w.receipt.as_ref().map_or(0, |r| r.files_changed.len())
                            ),
                        })
                        .collect();
                    let mut sel = SelectorState::new(
                        "Merge Verified Swarm Worker",
                        "Proof-carrying gate requires independent verification before merge",
                        items,
                        true,
                    );
                    run_inline_selector(
                        stdout,
                        dock,
                        theme,
                        &mut sel,
                        None::<fn(&SelectItem, &mut ResolvedTheme)>,
                    )?
                    .map(|p| p.id)
                }
                Ok(_) => {
                    dock.commit_above(
                        stdout,
                        &format!(
                            "  {} No active swarm workers to merge. Usage: /swarm merge <worker>",
                            theme.muted("·")
                        ),
                    )?;
                    None
                }
                Err(e) => {
                    dock.commit_above(
                        stdout,
                        &format!("  {} Swarm merge error: {e}", theme.error("✗")),
                    )?;
                    None
                }
            }
        };
        if let Some(worker) = worker_opt {
            match app.swarm.merge_worker(None, &worker, false, None).await {
                Ok(MergeOutcome::Merged {
                    merged_sha,
                    files_changed,
                    insertions,
                    deletions,
                }) => {
                    let short_sha = &merged_sha[..merged_sha.len().min(12)];
                    output_ledger.push(
                        InspectableKind::Swarm,
                        format!("Swarm merged ({worker})"),
                        format!("sha:{short_sha}"),
                        format!("{} file(s) · +{insertions} -{deletions}", files_changed.len()),
                        format!(
                            "[SWARM] Merged verified worker '{worker}'\n✓ [merged] sha={merged_sha}\n· files ({}): {}\n· stats: +{insertions} -{deletions}\n",
                            files_changed.len(),
                            files_changed.join(", ")
                        ),
                        current_hhmm(),
                    );
                    dock.commit_above(
                        stdout,
                        &format!(
                            "  {} Merged verified worker '{}' (sha {} · {} file(s) · {} {})",
                            theme.ok("✓"),
                            theme.accent(&worker),
                            theme.dim(short_sha),
                            files_changed.len(),
                            theme.paint(&theme.ins_sgr, &format!("+{insertions}")),
                            theme.paint(&theme.del_sgr, &format!("-{deletions}")),
                        ),
                    )?;
                }
                Ok(MergeOutcome::NoChanges) => {
                    dock.commit_above(
                        stdout,
                        &format!(
                            "  {} Worker '{}' produced no file changes to merge.",
                            theme.muted("·"),
                            worker
                        ),
                    )?;
                }
                Ok(MergeOutcome::Conflict {
                    conflicting_files,
                    rescue_branch,
                    message,
                }) => {
                    let files_list = conflicting_files.join(", ");
                    output_ledger.push(
                        InspectableKind::Swarm,
                        format!("Swarm conflict ({worker})"),
                        rescue_branch.clone(),
                        format!("{} conflicting file(s)", conflicting_files.len()),
                        format!(
                            "[SWARM] Merge conflict for '{worker}'\n✗ [conflict] {message}\n· rescue_branch: {rescue_branch}\n· conflicting_files: {files_list}\n"
                        ),
                        current_hhmm(),
                    );
                    dock.commit_above(
                        stdout,
                        &format!(
                            "  {} Merge conflict for '{}': {message}\n    {} conflicting files: {files_list}\n    {} preserved on rescue branch: {}",
                            theme.warn("!"),
                            worker,
                            theme.dim("·"),
                            theme.dim("·"),
                            theme.accent(&rescue_branch)
                        ),
                    )?;
                }
                Err(e) => {
                    dock.commit_above(
                        stdout,
                        &format!("  {} Swarm merge blocked: {e}", theme.error("✗")),
                    )?;
                }
            }
        }
        return Ok(None);
    }

    if trimmed.eq_ignore_ascii_case("stop") {
        match app.swarm.stop_swarm(None, true, true).await {
            Ok(snap) => {
                output_ledger.push(
                    InspectableKind::Swarm,
                    format!("Swarm stopped ({})", snap.manifest.swarm_id),
                    "stopped",
                    format!("{} workers", snap.manifest.workers.len()),
                    format_swarm_status_inspector(&snap),
                    current_hhmm(),
                );
                dock.commit_above(
                    stdout,
                    &format!(
                        "  {} Stopped swarm {} ({} worker(s) halted, leases released, non-rescue worktrees cleaned)",
                        theme.ok("✓"),
                        theme.accent(&snap.manifest.swarm_id),
                        snap.manifest.workers.len()
                    ),
                )?;
            }
            Err(e) => {
                dock.commit_above(
                    stdout,
                    &format!("  {} Swarm stop error: {e}", theme.error("✗")),
                )?;
            }
        }
        return Ok(None);
    }

    match app.swarm.init_swarm(trimmed, true, None, None, None).await {
        Ok(manifest) => {
            let iso = swarm_isolation_label(&manifest);
            let brief_body = format!(
                "[SWARM] {}\n· status: {}\n· goal: {}\n· isolation: {iso}\n· max_workers: {}\n· base_sha: {}\n",
                manifest.swarm_id,
                manifest.status,
                manifest.goal,
                manifest.max_workers,
                manifest
                    .base_snapshot
                    .as_ref()
                    .map_or("none", |b| b.head_sha.as_str())
            );
            output_ledger.push(
                InspectableKind::Swarm,
                format!("Swarm initialized ({})", manifest.swarm_id),
                iso,
                format!("max {} workers", manifest.max_workers),
                brief_body,
                current_hhmm(),
            );
            dock.commit_above(
                stdout,
                &format!(
                    "  {} Initialized swarm {} ({iso}, max {} workers): {}",
                    theme.accent("◈"),
                    theme.bold(&manifest.swarm_id),
                    manifest.max_workers,
                    manifest.goal
                ),
            )?;
            let coord_prompt = build_swarm_coordinator_prompt(&manifest);
            Ok(Some(KickoffTurn {
                display_text: manifest.goal,
                model_prompt: coord_prompt,
                badge: Some("swarm".to_string()),
                goal_override: None,
            }))
        }
        Err(e) => {
            dock.commit_above(
                stdout,
                &format!("  {} Swarm init error: {e}", theme.error("✗")),
            )?;
            Ok(None)
        }
    }
}

async fn handle_swarm_repl<W: Write>(
    app: &ArahAgentApp,
    writer: &mut W,
    raw_args: &str,
) -> Result<Option<KickoffTurn>> {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
        match app.swarm.status(None).await {
            Ok(Some(snap)) => writeln!(writer, "{}", serde_json::to_string_pretty(&snap)?)?,
            Ok(None) => writeln!(writer, "No active swarm.")?,
            Err(e) => writeln!(writer, "Swarm status error: {e}")?,
        }
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("board") {
        match app.swarm.read_board(None, None, Some(30)).await {
            Ok(entries) => writeln!(writer, "{}", serde_json::to_string_pretty(&entries)?)?,
            Err(e) => writeln!(writer, "Swarm board error: {e}")?,
        }
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("post") {
        writeln!(writer, "Usage: /swarm post <message>")?;
        return Ok(None);
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "post ") {
        let msg = rest.trim();
        if msg.is_empty() {
            writeln!(writer, "Usage: /swarm post <message>")?;
            return Ok(None);
        }
        match app
            .swarm
            .post_message(None, "user", SwarmEntryKind::Post, msg, vec![], None)
            .await
        {
            Ok(entry) => writeln!(writer, "Posted #{} to swarm {}", entry.seq, entry.swarm_id)?,
            Err(e) => writeln!(writer, "Swarm post error: {e}")?,
        }
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("diff") {
        writeln!(writer, "Usage: /swarm diff <worker>")?;
        return Ok(None);
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "diff ") {
        let worker = rest.trim();
        if worker.is_empty() {
            writeln!(writer, "Usage: /swarm diff <worker>")?;
            return Ok(None);
        }
        match app.swarm.diff_worker(None, worker).await {
            Ok(diff) => writeln!(writer, "{}", serde_json::to_string_pretty(&diff)?)?,
            Err(e) => writeln!(writer, "Swarm diff error: {e}")?,
        }
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("merge") {
        writeln!(writer, "Usage: /swarm merge <worker>")?;
        return Ok(None);
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "merge ") {
        let worker = rest.trim();
        if worker.is_empty() {
            writeln!(writer, "Usage: /swarm merge <worker>")?;
            return Ok(None);
        }
        match app.swarm.merge_worker(None, worker, false, None).await {
            Ok(outcome) => writeln!(writer, "{}", serde_json::to_string_pretty(&outcome)?)?,
            Err(e) => writeln!(writer, "Swarm merge error: {e}")?,
        }
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("stop") {
        match app.swarm.stop_swarm(None, true, true).await {
            Ok(snap) => writeln!(writer, "{}", serde_json::to_string_pretty(&snap)?)?,
            Err(e) => writeln!(writer, "Swarm stop error: {e}")?,
        }
        return Ok(None);
    }
    match app.swarm.init_swarm(trimmed, true, None, None, None).await {
        Ok(manifest) => {
            writeln!(
                writer,
                "Initialized swarm {} ({}): {}",
                manifest.swarm_id,
                swarm_isolation_label(&manifest),
                manifest.goal
            )?;
            let coord_prompt = build_swarm_coordinator_prompt(&manifest);
            Ok(Some(KickoffTurn {
                display_text: manifest.goal,
                model_prompt: coord_prompt,
                badge: Some("swarm".to_string()),
                goal_override: None,
            }))
        }
        Err(e) => {
            writeln!(writer, "Swarm init error: {e}")?;
            Ok(None)
        }
    }
}

struct StreamingSlashCtx<'a, W: Write> {
    app: &'a ArahAgentApp,
    stdout: &'a mut W,
    dock: &'a mut InlineDock,
    theme: &'a mut ResolvedTheme,
    chrome: &'a mut ChromeSnapshot,
    output_ledger: &'a mut TranscriptOutputLedger,
    last_assistant_response: &'a str,
    last_diff_text: &'a mut String,
    slash_commands: &'a [SlashCommandEntry],
    tool_specs_len: usize,
    guard_ids: &'a [String],
    vfs_schemes: &'a [String],
    active_leader_key: &'a str,
    keybinds: &'a KeybindRouter,
    newline_hint: &'a str,
    width: usize,
}

/// Executes a `SlashStreamingPolicy::Immediate` command cleanly while a turn is actively streaming,
/// without aborting the turn or blocking inside an interactive selector.
async fn exec_immediate_streaming_slash_cmd<W: Write>(
    ctx: &mut StreamingSlashCtx<'_, W>,
    line: &str,
) -> Result<()> {
    let trimmed = line.trim();
    ctx.dock.commit_above(
        ctx.stdout,
        &format!("  {} {}", ctx.theme.dim("❯"), ctx.theme.accent(trimmed)),
    )?;

    let Some((cmd, args)) = split_slash_command(trimmed) else {
        return Ok(());
    };

    match cmd.as_str() {
        "/help" => {
            let help = format_help_block(ctx.theme, ctx.slash_commands, ctx.newline_hint);
            ctx.dock.commit_above(ctx.stdout, &help)?;
        }
        "/hotkeys" => {
            let hk = format_hotkeys_block(ctx.theme, ctx.active_leader_key, ctx.keybinds);
            ctx.dock.commit_above(ctx.stdout, &hk)?;
        }
        "/theme" => {
            if !args.is_empty() {
                *ctx.theme = ResolvedTheme::resolve_detected(args);
                let _ = persist_user_theme(&ctx.theme.name);
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Theme switched to {}",
                        ctx.theme.ok("✓"),
                        ctx.theme.accent(&ctx.theme.name)
                    ),
                )?;
            } else {
                let names: Vec<String> = ResolvedTheme::builtin_themes()
                    .into_iter()
                    .map(|t| t.name)
                    .collect();
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Active theme: {} · available: {} (pass `/theme <name>`)",
                        ctx.theme.muted("·"),
                        ctx.theme.accent(&ctx.theme.name),
                        names.join(", ")
                    ),
                )?;
            }
        }
        "/tier" => {
            let arg = args.to_ascii_lowercase();
            if matches!(
                arg.as_str(),
                "auto" | "frontier" | "freehand" | "guided" | "structured"
            ) {
                ctx.app.set_harness_tier(&arg);
                let (_, norm_tier) = ctx.app.current_harness_tier();
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Harness tier set to '{}' (effective next turn; monotonic guards & sandboxes always active)",
                        ctx.theme.ok("✓"),
                        ctx.theme.accent(&norm_tier)
                    ),
                )?;
            } else {
                let (mode, tier_cfg) = ctx.app.current_harness_tier();
                let eff = arah_config::resolve_harness_tier(
                    &mode,
                    &tier_cfg,
                    &ctx.app.current_provider().name,
                    &ctx.app.current_provider().model,
                );
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Active harness tier: {} (configured: {} · mode: {} · usage: /tier auto|frontier|guided)",
                        ctx.theme.accent("◆"),
                        ctx.theme.bold(eff),
                        tier_cfg,
                        mode
                    ),
                )?;
            }
        }
        "/effort" => {
            let arg = args.to_ascii_lowercase();
            let mut p = ctx.app.current_provider();
            if arg.is_empty() {
                let eff = if p.reasoning_effort.is_empty() {
                    "off"
                } else {
                    p.reasoning_effort.as_str()
                };
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Reasoning effort: {} (use `/effort off|low|medium|high|max` or Shift+Tab)",
                        ctx.theme.muted("·"),
                        ctx.theme.accent(eff)
                    ),
                )?;
            } else if matches!(arg.as_str(), "off" | "low" | "medium" | "high" | "max") {
                p.reasoning_effort = if arg == "off" {
                    String::new()
                } else {
                    arg.clone()
                };
                ctx.app.set_active_provider(p.clone());
                let _ = persist_provider_config(&p);
                *ctx.chrome = ChromeSnapshot::capture(ctx.app, ctx.guard_ids.len());
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Reasoning effort set to {}",
                        ctx.theme.ok("✓"),
                        ctx.theme.accent(&arg)
                    ),
                )?;
            } else {
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Effort must be one of: off, low, medium, high, max",
                        ctx.theme.warn("!")
                    ),
                )?;
            }
        }
        "/guards" => {
            let block = format_guards_block(ctx.theme, ctx.guard_ids);
            ctx.dock.commit_above(ctx.stdout, &block)?;
        }
        "/inspect" => {
            let summary = ctx.app.inspect_summary().await;
            if args.eq_ignore_ascii_case("--json") {
                ctx.dock
                    .commit_above(ctx.stdout, &serde_json::to_string_pretty(&summary)?)?;
            } else {
                let plugins: Vec<&str> = summary["loaded_plugins"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let guards: Vec<&str> = summary["monotonic_guards"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let schemes: Vec<&str> = summary["vfs_schemes"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let tool_n = summary["tools"].as_array().map(Vec::len).unwrap_or(0);
                let mut out = format!("\n  {}\n", ctx.theme.bold("Workspace Harness Inspection"));
                out.push_str(&format!(
                    "  ├── Profile:   {} ({})\n",
                    ctx.theme.accent(&ctx.app.config.profile.name),
                    ctx.app.workspace.display()
                ));
                out.push_str(&format!(
                    "  ├── Plugins:   {} ({tool_n} tools)\n",
                    plugins.join(", ")
                ));
                out.push_str(&format!("  ├── VFS:       {}\n", schemes.join(", ")));
                out.push_str(&format!(
                    "  └── Guards:    {}\n",
                    if guards.is_empty() {
                        "none".to_string()
                    } else {
                        guards.join(", ")
                    }
                ));
                ctx.dock.commit_above(ctx.stdout, &out)?;
            }
        }
        "/verify" => {
            let doc = ctx.app.doctor_report().await;
            let tape_n = ctx
                .app
                .services
                .tape
                .read()
                .map(|t| t.live_drop_uids().len())
                .unwrap_or(0);
            let tier = detect_workspace_proof_tier(&ctx.app.workspace, ctx.guard_ids.len(), tape_n);
            let lean_ok = doc
                .pointer("/lean4/available")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let arah_ok = doc
                .pointer("/venvs/arah/exists")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let dm_ok = doc
                .pointer("/venvs/demotic/exists")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let pending_g = ctx.app.services.dag.unresolved_gate_count().unwrap_or(0);
            let block = format!(
                "\n  {}  {}\n  {} Profile: {} · Monotonic guards locked: {} · TapeStore drops: {}\n  {} OS Isolation (Arah): {} · Demotic Oracles: {} · Lean 4 Prover: {}\n  {} Pending Decision Gates: {} (type /gates after turn to decide)\n",
                ctx.theme.bold("Scientific Verification & Provenance"),
                tier.styled_badge(ctx.theme),
                ctx.theme.muted("·"),
                ctx.app.config.profile.name,
                ctx.guard_ids.len(),
                tape_n,
                ctx.theme.muted("·"),
                if arah_ok {
                    ctx.theme.ok("ready (2-PID sandbox)")
                } else {
                    ctx.theme.dim("inactive")
                },
                if dm_ok {
                    ctx.theme.ok("ready (SHA-256 oracles)")
                } else {
                    ctx.theme.dim("inactive")
                },
                if lean_ok {
                    ctx.theme.ok("ready (#print axioms)")
                } else {
                    ctx.theme.dim("absent")
                },
                ctx.theme.muted("·"),
                pending_g,
            );
            ctx.dock.commit_above(ctx.stdout, &block)?;
        }
        "/tools" => {
            let q = args.to_ascii_lowercase();
            let all = ctx.app.services.pipeline.list_specs();
            let matching: Vec<_> = all
                .iter()
                .filter(|t| {
                    q.is_empty()
                        || t.name.to_ascii_lowercase().contains(&q)
                        || t.owner_plugin.to_ascii_lowercase().contains(&q)
                        || t.description.to_ascii_lowercase().contains(&q)
                })
                .collect();
            let mut out = format!(
                "\n  {} ({}/{})\n",
                ctx.theme.bold("Registered Tools"),
                matching.len(),
                all.len()
            );
            for t in matching.iter().take(20) {
                out.push_str(&format!(
                    "  · {:<28} [{}] {}\n",
                    ctx.theme.accent(&t.name),
                    ctx.theme.dim(&t.owner_plugin),
                    ctx.theme.muted(&truncate_to_width(&t.description, 44))
                ));
            }
            if matching.len() > 20 {
                out.push_str(&format!(
                    "  {}\n",
                    ctx.theme.dim(&format!(
                        "... +{} more tools (pass `/tools <filter>` to narrow)",
                        matching.len() - 20
                    ))
                ));
            }
            ctx.dock.commit_above(ctx.stdout, &out)?;
        }
        "/context" => {
            let out =
                format_context_block(ctx.app, ctx.theme, ctx.tool_specs_len, ctx.guard_ids.len());
            ctx.dock.commit_above(ctx.stdout, &out)?;
        }
        "/diff" => {
            let path = args;
            let diff = ctx
                .app
                .workspace_git_diff(if path.is_empty() { None } else { Some(path) });
            if diff.trim().is_empty() {
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Working tree clean (no uncommitted diff).",
                        ctx.theme.muted("·")
                    ),
                )?;
            } else {
                *ctx.last_diff_text = diff.clone();
                let label = if path.is_empty() {
                    "workspace (git diff)"
                } else {
                    path
                };
                ctx.output_ledger.push(
                    InspectableKind::Diff,
                    label.to_string(),
                    "git diff",
                    format!("{} lines", diff.lines().count()),
                    diff.clone(),
                    current_hhmm(),
                );
                ctx.dock.commit_above(
                    ctx.stdout,
                    &render_unified_diff(ctx.theme, label, &diff, ctx.width),
                )?;
            }
        }
        "/copy" => {
            let what = args.to_ascii_lowercase();
            let payload = match what.as_str() {
                "code" => extract_last_code_block(ctx.last_assistant_response),
                "diff" => {
                    if !ctx.last_diff_text.trim().is_empty() {
                        Some(ctx.last_diff_text.clone())
                    } else {
                        let d = ctx.app.workspace_git_diff(None);
                        if d.trim().is_empty() { None } else { Some(d) }
                    }
                }
                _ => {
                    if ctx.last_assistant_response.trim().is_empty() {
                        None
                    } else {
                        Some(ctx.last_assistant_response.to_string())
                    }
                }
            };
            if let Some(txt) = payload {
                let via = copy_text_to_clipboard(ctx.stdout, &txt);
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Copied {} chars via {via}",
                        ctx.theme.ok("✓"),
                        txt.chars().count()
                    ),
                )?;
            } else {
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Nothing to copy yet (try `/copy last`, `/copy code`, or `/copy diff`).",
                        ctx.theme.warn("!")
                    ),
                )?;
            }
        }
        "/proof" => {
            let arg = args;
            if !arg.is_empty() {
                match fs::read_to_string(arg)
                    .map_err(anyhow::Error::from)
                    .and_then(|raw| Ok(serde_json::from_str::<ProofCarryingBundle>(&raw)?))
                {
                    Ok(bundle) => {
                        let rep = bundle.verify_offline(None);
                        let badge = if rep.valid {
                            ctx.theme.ok("✓ FORMALLY VERIFIED OFFLINE")
                        } else {
                            ctx.theme.error("✗ INTEGRITY VIOLATION DETECTED")
                        };
                        let mut out = format!(
                            "\n  {badge} · {} ({})\n  {} {} · {} receipt links · 3-PID isolated: {}\n",
                            ctx.theme.bold(&bundle.bundle_id),
                            bundle.schema_version,
                            ctx.theme.muted("claim:"),
                            bundle.statement,
                            bundle.links.len(),
                            bundle.process_isolation.all_distinct
                        );
                        for v in &rep.violations {
                            out.push_str(&format!("    {} {v}\n", ctx.theme.error("!")));
                        }
                        ctx.output_ledger.push(
                            InspectableKind::Proof,
                            bundle.bundle_id.clone(),
                            bundle.schema_version.clone(),
                            if rep.valid { "verified" } else { "violation" },
                            serde_json::to_string_pretty(&bundle).unwrap_or_default(),
                            current_hhmm(),
                        );
                        ctx.dock.commit_above(ctx.stdout, &out)?;
                    }
                    Err(e) => ctx.dock.commit_above(
                        ctx.stdout,
                        &format!("  {} Failed reading bundle: {e}", ctx.theme.error("✗")),
                    )?,
                }
            } else {
                let bundles = ctx.app.list_proof_bundles();
                if bundles.is_empty() {
                    ctx.dock.commit_above(
                        ctx.stdout,
                        &format!(
                            "  {} No proof bundles recorded yet. Pass `/proof <path>` to audit a bundle.",
                            ctx.theme.muted("◌")
                        ),
                    )?;
                } else {
                    ctx.dock.commit_above(
                        ctx.stdout,
                        &format!(
                            "  {} Proof bundles ({}): {} (run `/proof <path>` to audit)",
                            ctx.theme.ok("✓"),
                            bundles.len(),
                            bundles.join(", ")
                        ),
                    )?;
                }
            }
        }
        "/doctor" => {
            let report = ctx.app.doctor_report().await;
            ctx.dock
                .commit_above(ctx.stdout, &format_doctor_summary(ctx.theme, &report))?;
        }
        "/vfs" => {
            let uri = args;
            if uri.is_empty() {
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} Usage: /vfs <uri> (schemes: {})",
                        ctx.theme.muted("·"),
                        ctx.vfs_schemes.join(", ")
                    ),
                )?;
                return Ok(());
            }
            match ctx.app.services.vfs.read(uri).await {
                Ok(content) => {
                    let lines = content.lines().count();
                    if lines > 16 {
                        ctx.output_ledger.push(
                            InspectableKind::Tool,
                            format!("vfs {uri}"),
                            "vfs_read",
                            format!("{lines} lines"),
                            content.clone(),
                            current_hhmm(),
                        );
                    }
                    ctx.dock.commit_above(ctx.stdout, &content)?;
                }
                Err(e) => ctx.dock.commit_above(
                    ctx.stdout,
                    &format!("  {} VFS error: {e}", ctx.theme.error("✗")),
                )?,
            }
        }
        "/auto-refine" => {
            handle_auto_refine_tui(ctx.app, ctx.stdout, ctx.dock, ctx.theme, args)?;
        }
        "/subagents" => {
            // Read-only status check while streaming: NEVER drain coalesced inbox mid-turn
            // so reports stay intact for the active LLM loop.
            let list = ctx.app.services.subagents.list().await;
            if list.is_empty() {
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!("  {} No active subagents.", ctx.theme.muted("·")),
                )?;
            } else {
                let mut out = format!("\n  {}\n", ctx.theme.bold("Active Subagents"));
                for sa in &list {
                    out.push_str(&format!(
                        "  · {} [{:?}] {}\n",
                        ctx.theme.accent(&sa.subagent_id),
                        sa.state,
                        ctx.theme.muted(&sa.role)
                    ));
                }
                out.push_str(&format!(
                    "  {}\n",
                    ctx.theme.dim(
                        "(Inbox reserved for active turn; run /subagents when idle to drain.)"
                    )
                ));
                ctx.dock.commit_above(ctx.stdout, &out)?;
            }
        }
        "/goal" => {
            let _ = handle_goal_tui(ctx.app, ctx.stdout, ctx.dock, ctx.theme, args, false)?;
            *ctx.chrome = ChromeSnapshot::capture(ctx.app, ctx.guard_ids.len());
        }
        "/gates" => match ctx.app.services.dag.list_gates(None) {
            Ok(gates) if gates.is_empty() => {
                ctx.dock.commit_above(
                    ctx.stdout,
                    &format!(
                        "  {} No SQLite WAL Decision Gates recorded yet.",
                        ctx.theme.muted("·")
                    ),
                )?;
            }
            Ok(gates) => {
                let mut out = format!(
                    "\n  {} ({})\n",
                    ctx.theme.bold("Decision Gates"),
                    gates.len()
                );
                for g in &gates {
                    let st = g
                        .winner
                        .as_deref()
                        .map(|w| ctx.theme.ok(&format!("✓ {w}")))
                        .unwrap_or_else(|| ctx.theme.warn("pending"));
                    out.push_str(&format!(
                        "  · {} [{}] {}\n",
                        ctx.theme.accent(&g.gate_id),
                        st,
                        ctx.theme.muted(&truncate_to_width(&g.prompt, 52))
                    ));
                }
                out.push_str(&format!(
                    "  {}\n",
                    ctx.theme
                        .dim("Run /gates after this turn to approve/reject interactively.")
                ));
                ctx.dock.commit_above(ctx.stdout, &out)?;
            }
            Err(e) => ctx.dock.commit_above(
                ctx.stdout,
                &format!("  {} Gates error: {e}", ctx.theme.error("✗")),
            )?,
        },
        "/rollback" => {
            handle_rollback_tui(
                ctx.app,
                ctx.stdout,
                ctx.dock,
                ctx.theme,
                ctx.output_ledger,
                args,
            )?;
        }
        _ => {
            ctx.dock.commit_above(
                ctx.stdout,
                &format!(
                    "  {} Command '{trimmed}' is not available mid-stream.",
                    ctx.theme.dim("·")
                ),
            )?;
        }
    }
    Ok(())
}

enum StreamingSlashOutcome {
    Handled,
    AbortTurn,
}

async fn route_streaming_slash_cmd<W: Write>(
    draft_trimmed: &str,
    composer: Option<&mut ComposerState>,
    popup: &mut AutocompletePopup,
    pending_post_turn_cmd: &mut Option<String>,
    toast: &mut Option<(String, Instant)>,
    sctx: &mut StreamingSlashCtx<'_, W>,
) -> Result<StreamingSlashOutcome> {
    let cmd_name = draft_trimmed
        .trim_start_matches('/')
        .split_whitespace()
        .next()
        .unwrap_or("");
    let is_known = cmd_name.eq_ignore_ascii_case("exit")
        || sctx
            .slash_commands
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(cmd_name));
    if !is_known {
        let msg = if let Some(sug) = find_slash_command_suggestion(cmd_name, sctx.slash_commands) {
            format!("Unknown command '/{cmd_name}'. Did you mean '/{sug}'?")
        } else {
            format!("Unknown command '/{cmd_name}'. Type /help.")
        };
        sctx.dock
            .commit_above(sctx.stdout, &format!("  {} {msg}", sctx.theme.warn("·")))?;
        *toast = Some((msg, Instant::now() + Duration::from_secs(4)));
        return Ok(StreamingSlashOutcome::Handled);
    }

    match streaming_policy_for(cmd_name, sctx.slash_commands) {
        SlashStreamingPolicy::Immediate => {
            let cmd_str = if let Some(comp) = composer {
                popup.close();
                comp.submit().trim().to_string()
            } else {
                draft_trimmed.trim().to_string()
            };
            exec_immediate_streaming_slash_cmd(sctx, &cmd_str).await?;
            Ok(StreamingSlashOutcome::Handled)
        }
        SlashStreamingPolicy::QueueForBoundary => {
            let cmd_str = if let Some(comp) = composer {
                popup.close();
                comp.submit().trim().to_string()
            } else {
                draft_trimmed.trim().to_string()
            };
            let prev = pending_post_turn_cmd.replace(cmd_str.clone());
            let (notice, toast_msg) = if let Some(old) = prev {
                (
                    format!(
                        "  {} Queued '{cmd_str}' for turn boundary (replaced '{old}').",
                        sctx.theme.dim("·")
                    ),
                    format!("Queued '{cmd_str}' (replaced '{old}')"),
                )
            } else {
                (
                    format!(
                        "  {} Queued '{cmd_str}' to run when this turn finishes.",
                        sctx.theme.dim("·")
                    ),
                    format!("Queued '{cmd_str}' for turn boundary"),
                )
            };
            sctx.dock.commit_above(sctx.stdout, &notice)?;
            *toast = Some((toast_msg, Instant::now() + Duration::from_secs(3)));
            Ok(StreamingSlashOutcome::Handled)
        }
        SlashStreamingPolicy::BlockWhileStreaming => {
            let msg = format!("Finish or cancel the active turn before running /{cmd_name}.");
            sctx.dock
                .commit_above(sctx.stdout, &format!("  {} {msg}", sctx.theme.warn("·")))?;
            *toast = Some((msg, Instant::now() + Duration::from_secs(3)));
            Ok(StreamingSlashOutcome::Handled)
        }
        SlashStreamingPolicy::AbortAndExecute => {
            let cmd_str = if let Some(comp) = composer {
                popup.close();
                comp.submit().trim().to_string()
            } else {
                draft_trimmed.trim().to_string()
            };
            *pending_post_turn_cmd = Some(cmd_str);
            Ok(StreamingSlashOutcome::AbortTurn)
        }
    }
}

/// Full raw-mode inline-viewport interactive TUI session (`arah-agent` / `arah-agent chat`).
pub async fn run_interactive_tui(app: Arc<ArahAgentApp>) -> Result<()> {
    let guard = TerminalGuard::enter()?;
    let term_stop = spawn_termination_watcher();
    let kitty_on = guard.kitty_enabled();
    let mut stdout = io::stdout();
    let mut dock = InlineDock::new();
    let mut theme = ResolvedTheme::resolve_detected(&app.config.tui.theme);
    let mut active_daemon: Option<RunningDaemon> = None;
    let mut last_tokens_label = String::new();
    let mut toast: Option<(String, Instant)> = None;
    let mut last_ctrl_c: Option<Instant> = None;
    let mut detail_level = DetailLevel::Details;
    let mut last_assistant_response = String::new();
    let mut last_diff_text = String::new();
    let mut output_ledger = TranscriptOutputLedger::new(200);
    let mut inspector = OutputInspectorState::new();
    let mut user_turn_count: usize = 0;
    let mut pending_post_turn_cmd: Option<String> = None;

    // Wire Ghostty chord KeybindRouter from user config (leader default: `ctrl+x`, zero Ctrl+A clash!)
    let mut active_leader_key = app.config.tui.leader_key.clone();
    let mut keybinds = KeybindRouter::with_defaults(&active_leader_key);
    for (chord, act) in &app.config.tui.keybinds {
        keybinds.bind(chord, act);
    }
    let mut pending_chord_prefix: Option<String> = None;

    let _ = write!(
        stdout,
        "{}{}",
        osc7_cwd(&app.workspace.display().to_string()),
        osc7501_program_status("idle", None, None, "arah-agent", None)
    );
    let _ = stdout.flush();

    let tool_specs = app.services.pipeline.list_specs();
    let tool_tuples: Vec<(String, String, String)> = tool_specs
        .iter()
        .map(|t| {
            (
                t.name.clone(),
                t.owner_plugin.clone(),
                t.description.clone(),
            )
        })
        .collect();
    let vfs_schemes = app.services.vfs.list_schemes();
    let guard_ids = app.services.pipeline.guard_ids();
    let slash_commands = builtin_slash_commands();
    let mut workspace_files = scan_workspace_files_for_completion(&app.workspace, 1200);
    let mut last_file_scan = Instant::now();

    // P0-4 Fix: Zero-friction startup auto-detection of exported shell API keys / saved credentials
    let mut auto_activated_note: Option<String> = None;
    if app.current_provider().name == "mock"
        && let Some((auto_cfg, source_label)) = detect_auto_provider_from_env()
    {
        auto_activated_note = Some(format!(
            "Auto-connected {} / {} via {source_label} · /login to switch or use BYOS subscriptions",
            auto_cfg.name, auto_cfg.model
        ));
        app.set_active_provider(auto_cfg);
    }

    let mut chrome = ChromeSnapshot::capture(&app, guard_ids.len());

    let (init_w, _) = terminal_size_clamped();
    let provider_label = if chrome.provider_ready {
        if chrome.provider.reasoning_effort.is_empty() {
            format!("{} / {}", chrome.provider.name, chrome.provider.model)
        } else {
            format!(
                "{} / {}:{}",
                chrome.provider.name, chrome.provider.model, chrome.provider.reasoning_effort
            )
        }
    } else if chrome.provider.name != "mock" {
        format!("{} · missing key (run /login)", chrome.provider.name)
    } else {
        "not connected (run /login for Antigravity/Codex/Kimi/OpenCode sub or API key)".to_string()
    };
    // P1-3 Fix: Crisp 2-line borderless product header (no noisy 6-row boxed welcome card!)
    let header = render_compact_header(
        &theme,
        env!("CARGO_PKG_VERSION"),
        &app.config.profile.name,
        &app.workspace.display().to_string(),
        tool_specs.len(),
        guard_ids.len(),
        &provider_label,
        chrome.provider_ready,
        init_w,
    );
    dock.commit_above(&mut stdout, &header)?;

    if let Some(note) = auto_activated_note {
        dock.commit_above(&mut stdout, &format!("  {} {note}", theme.ok("✓")))?;
    }

    if let Ok(home) = std::env::var("HOME")
        && app.workspace == Path::new(&home)
    {
        dock.commit_above(
            &mut stdout,
            &format!(
                "  {} Running inside $HOME: `cd /path/to/project` for project-scoped edits & sessions.",
                theme.warn("tip:")
            ),
        )?;
    }

    replay_recent_session_history(&mut ReplayCtx {
        app: &app,
        stdout: &mut stdout,
        dock: &mut dock,
        theme: &theme,
        detail_level,
        width: init_w,
        output_ledger: &mut output_ledger,
        user_turn_count: &mut user_turn_count,
        last_assistant_response: &mut last_assistant_response,
        last_diff_text: &mut last_diff_text,
    })?;

    if let Some(ref rec) = chrome.goal_record
        && matches!(rec.status, GoalStatus::Active | GoalStatus::Paused)
    {
        dock.commit_above(
            &mut stdout,
            &format!(
                "  {} Saved durable goal [{}] ({}/{} rounds): {} (`/goal resume` or `/goal status`)",
                theme.accent("◆"),
                rec.status.as_str(),
                rec.rounds_used,
                rec.max_rounds,
                truncate_to_width(&rec.objective, init_w.saturating_sub(54).max(16))
            ),
        )?;
    }

    let mut composer = ComposerState::new();
    let mut popup = AutocompletePopup::new(8);
    let newline_hint = if kitty_on {
        "Shift+Enter newline"
    } else {
        "Alt+Enter / Ctrl+J newline"
    };

    let mut last_used_tokens: usize = 0;

    loop {
        if term_stop.load(Ordering::SeqCst) {
            dock.clear(&mut stdout)?;
            break;
        }
        let (width, term_rows) = terminal_size_clamped();

        let submitted_line: Option<String> = if let Some(queued_cmd) = pending_post_turn_cmd.take()
        {
            Some(queued_cmd)
        } else {
            if let Some((_, exp)) = &toast
                && Instant::now() >= *exp
            {
                toast = None;
            }
            // Refresh cached ChromeSnapshot at most once every 4 seconds when idle (ZERO I/O on keystrokes!)
            if chrome.refreshed_at.elapsed() >= Duration::from_secs(4) {
                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
            }

            let mut text_w = width.saturating_sub(4).max(1);
            let wrapped = composer.wrapped_lines(text_w);
            let (cv_row, cv_col) = composer.cursor_visual_position(text_w);

            // Attached Priority Banner Stack (t3code ComposerBannerStack: Environment above Attention!)
            let mut banners: Vec<DockBanner> = Vec::new();
            if let Some(prefix) = &pending_chord_prefix {
                banners.push(DockBanner {
                    group: BannerGroup::Environment,
                    tone: SemanticTone::Accent,
                    badge: "CHORD".into(),
                    text: format!(
                        "{prefix}> … (i inspector · t tape · c compact · Shift+R reload · q quit · Esc cancel)"
                    ),
                });
            }
            if let Some((gid, gprompt)) = &chrome.top_pending_gate {
                banners.push(DockBanner {
                    group: BannerGroup::Attention,
                    tone: SemanticTone::Warn,
                    badge: format!("GATE {}", chrome.pending_gates),
                    text: format!(
                        "{gid}: {} (run /gates to approve/reject)",
                        truncate_to_width(gprompt, 44)
                    ),
                });
            }
            if let Some((t_msg, _)) = &toast {
                banners.push(DockBanner {
                    group: BannerGroup::Attention,
                    tone: SemanticTone::Accent,
                    badge: String::new(),
                    text: t_msg.clone(),
                });
            }

            // Exact popup height budget BEFORE rendering so selected row is NEVER clipped!
            let max_dock_rows = term_rows.saturating_sub(1).max(4);
            let max_comp_rows = max_dock_rows.saturating_sub(4).clamp(1, 8);
            let vis_comp = if composer.is_empty() {
                1
            } else {
                wrapped.len().max(1).min(max_comp_rows)
            };
            let fixed_rows = 3 + vis_comp + banners.len().min(3);
            let popup_cap = max_dock_rows
                .saturating_sub(fixed_rows)
                .saturating_sub(1)
                .clamp(1, 6);
            popup.set_max_visible(popup_cap);
            // Seamless fused popup edge (zero double horizontal border!)
            let popup_lines = popup.render_lines_fused(width, &theme, true);
            // Gate ghost hint strictly to cursor-at-EOL (fixes P2-3!)
            let ghost = if !popup.is_open() && composer.cursor_char() == composer.char_len() {
                ghost_arg_hint(composer.text(), &slash_commands)
            } else {
                None
            };

            // Priority-ordered semantically colored footer segments (right side never starved!)
            let mut footer_left = vec![
                FooterSegment::new(app.config.profile.name.clone(), SemanticTone::Muted, 2),
                FooterSegment::new(
                    chrome.proof_tier.plain_badge(),
                    match chrome.proof_tier {
                        ProofTier::Certified => SemanticTone::Ok,
                        ProofTier::Structural => SemanticTone::Accent,
                        ProofTier::Unverified => SemanticTone::Dim,
                    },
                    3,
                ),
            ];
            if chrome.provider_ready {
                let eff = if chrome.provider.reasoning_effort.is_empty() {
                    String::new()
                } else {
                    format!(":{}", chrome.provider.reasoning_effort)
                };
                footer_left.push(FooterSegment::new(
                    format!("{} / {}{eff}", chrome.provider.name, chrome.provider.model),
                    SemanticTone::Muted,
                    0,
                ));
            } else {
                footer_left.push(FooterSegment::new(
                    "unconfigured · /login",
                    SemanticTone::Warn,
                    0,
                ));
            }
            if app.auto_refine_enabled() {
                footer_left.push(FooterSegment::new("auto-refine:on", SemanticTone::Ok, 2));
            }
            if chrome.tape_drops > 0 {
                footer_left.push(FooterSegment::new(
                    format!("{} tape", chrome.tape_drops),
                    SemanticTone::Dim,
                    4,
                ));
            }
            if chrome.pending_gates > 0 {
                footer_left.push(FooterSegment::new(
                    format!("{} gate(s)", chrome.pending_gates),
                    SemanticTone::Warn,
                    1,
                ));
            }
            if composer.stash_count() > 0 {
                footer_left.push(FooterSegment::new(
                    format!("{} stash", composer.stash_count()),
                    SemanticTone::Dim,
                    4,
                ));
            }
            if chrome.active_swarm {
                footer_left.push(FooterSegment::new("swarm:active", SemanticTone::Warn, 2));
            }
            if let Some(ref rec) = chrome.goal_record {
                match rec.status {
                    GoalStatus::Active => {
                        footer_left.push(FooterSegment::new(
                            format!(
                                "goal {}/{}:{}",
                                rec.rounds_used,
                                rec.max_rounds,
                                truncate_to_width(&rec.objective, 16)
                            ),
                            SemanticTone::Accent,
                            3,
                        ));
                    }
                    GoalStatus::Paused => {
                        footer_left.push(FooterSegment::new(
                            format!("goal:paused ({}/{})", rec.rounds_used, rec.max_rounds),
                            SemanticTone::Warn,
                            3,
                        ));
                    }
                    GoalStatus::Completed | GoalStatus::Blocked => {}
                }
            }

            let ctx_window = app.active_context_window();
            let mut footer_right = Vec::new();
            if !last_tokens_label.is_empty() || last_used_tokens > 0 {
                let ratio = last_used_tokens as f64 / ctx_window.max(1) as f64;
                let ctx_tone = if ratio >= 0.90 {
                    SemanticTone::Error
                } else if ratio >= 0.75 {
                    SemanticTone::Warn
                } else {
                    SemanticTone::Dim
                };
                let ctx_bar = render_context_bar(last_used_tokens, ctx_window, 6);
                footer_right.push(FooterSegment::new(ctx_bar, ctx_tone, 0));
                footer_right.push(FooterSegment::new(
                    format!(
                        "{}/{}",
                        format_tokens_compact(last_used_tokens),
                        format_tokens_compact(ctx_window)
                    ),
                    ctx_tone,
                    1,
                ));
                if !last_tokens_label.is_empty() {
                    footer_right.push(FooterSegment::new(
                        last_tokens_label.clone(),
                        SemanticTone::Dim,
                        2,
                    ));
                }
            } else {
                footer_right.push(FooterSegment::new(
                    format!("ctx:{}", format_tokens_compact(ctx_window)),
                    SemanticTone::Dim,
                    1,
                ));
                footer_right.push(FooterSegment::new(
                    format!("{newline_hint} · Shift+Tab effort"),
                    SemanticTone::Dim,
                    2,
                ));
            }
            footer_right.push(FooterSegment::new(
                format!("Ctrl+O inspect · Alt+O:{}", detail_level.label()),
                SemanticTone::Dim,
                1,
            ));

            let placeholder = if !chrome.provider_ready {
                "Type /login for Antigravity/Codex/Kimi/OpenCode sub or API key, or / for commands..."
            } else {
                "Ask anything · / commands · @ files · $ skills · # tape"
            };

            let frame = build_composer_dock_frame_rich(
                width,
                term_rows,
                &theme,
                &wrapped,
                cv_row,
                cv_col,
                composer.is_empty(),
                placeholder,
                ghost.as_deref(),
                &popup_lines,
                &banners,
                &footer_left,
                &footer_right,
            );
            dock.paint(&mut stdout, &frame)?;

            if !event::poll(Duration::from_millis(120))? {
                continue;
            }
            let first_ev = event::read()?;
            // Coalesce legacy unbracketed multiline paste bursts (multiple instant key events queued)
            let mut batch = vec![first_ev];
            while batch.len() < 256 && event::poll(Duration::ZERO)? {
                batch.push(event::read()?);
            }

            if let Some(pasted) = extract_burst_paste(&batch) {
                composer.handle_paste(&pasted);
                popup.update(
                    composer.text(),
                    composer.cursor_char(),
                    &slash_commands,
                    &tool_tuples,
                    &vfs_schemes,
                    &workspace_files,
                );
                continue;
            }

            let mut local_submitted: Option<String> = None;
            let mut should_exit = false;
            let mut chord_dispatched_command: Option<String> = None;
            for ev in batch {
                match ev {
                    Event::Key(k)
                        if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat =>
                    {
                        // Ghostty chord KeybindRouter check (active leader + any custom non-leader `[tui.keybinds]`)
                        if let Some(tok) = key_event_to_chord_token(k.code, k.modifiers)
                            && (pending_chord_prefix.is_some()
                                || tok == active_leader_key.trim().to_ascii_lowercase()
                                || keybinds.has_binding_starting_with(&tok))
                        {
                            if k.code == KeyCode::Esc {
                                let _ = keybinds.feed("__cancel__", |_| false);
                                pending_chord_prefix = None;
                                continue;
                            }
                            match keybinds.feed(&tok, |_| true) {
                                KeyDispatch::PendingChord { prefix } => {
                                    pending_chord_prefix = Some(prefix);
                                    continue;
                                }
                                KeyDispatch::Triggered {
                                    actions,
                                    consume_input,
                                } => {
                                    pending_chord_prefix = None;
                                    for act in actions {
                                        match act.as_str() {
                                            "quit" => {
                                                dock.clear(&mut stdout)?;
                                                should_exit = true;
                                            }
                                            "toggle_inspector" => {
                                                chord_dispatched_command = Some("/verify".into());
                                            }
                                            "show_tape_graph" => {
                                                chord_dispatched_command =
                                                    Some("/vfs tape://list".into());
                                            }
                                            "show_remote_status" => {
                                                chord_dispatched_command = Some("/doctor".into());
                                            }
                                            "compact_context" => {
                                                chord_dispatched_command = Some("/compact".into());
                                            }
                                            "reload_config" => {
                                                chord_dispatched_command = Some("/reload".into());
                                            }
                                            "save_state" => {
                                                toast = Some((
                                                    "Session & SQLite WAL state synced.".into(),
                                                    Instant::now() + Duration::from_secs(2),
                                                ));
                                            }
                                            _ => {}
                                        }
                                    }
                                    if should_exit || chord_dispatched_command.is_some() {
                                        break;
                                    }
                                    if consume_input {
                                        continue;
                                    }
                                }
                                KeyDispatch::Ignored => {
                                    pending_chord_prefix = None;
                                }
                            }
                        }

                        match (k.code, k.modifiers) {
                            // Direct TUI accelerators (Ctrl+O full inspector, Alt+O detail cycle, Ctrl+M model, Shift+Tab effort, Ctrl+S stash, Ctrl+Z undo, Ctrl+Y yank)
                            (KeyCode::Char('o'), KeyModifiers::CONTROL) => {
                                if output_ledger.is_empty() {
                                    toast = Some((
                                        format!(
                                            "No tool outputs or traces to inspect yet · Detail view: {} (Alt+O)",
                                            detail_level.label()
                                        ),
                                        Instant::now() + Duration::from_secs(3),
                                    ));
                                } else {
                                    let mut deferred = Vec::new();
                                    run_output_inspector_overlay(
                                        &mut InspectorOverlayIo {
                                            writer: &mut stdout,
                                            dock: &mut dock,
                                            theme: &theme,
                                            detail_level: &mut detail_level,
                                            term_stop: &term_stop,
                                        },
                                        &output_ledger,
                                        &mut inspector,
                                        None,
                                        &mut deferred,
                                    )?;
                                    break;
                                }
                            }
                            (KeyCode::Char('o'), KeyModifiers::ALT)
                            | (KeyCode::Char('ø'), KeyModifiers::NONE)
                            | (KeyCode::Char('ø'), KeyModifiers::ALT) => {
                                detail_level = detail_level.next();
                                toast = Some((
                                    format!(
                                        "Detail view: {} (Alt+O to cycle)",
                                        detail_level.label()
                                    ),
                                    Instant::now() + Duration::from_secs(2),
                                ));
                            }
                            (KeyCode::Char('m'), KeyModifiers::CONTROL)
                            | (KeyCode::Char('m'), KeyModifiers::ALT) => {
                                chord_dispatched_command = Some("/model".into());
                                break;
                            }
                            (KeyCode::BackTab, _) => {
                                let mut p = app.current_provider();
                                let next = cycle_effort_level(&p.reasoning_effort);
                                p.reasoning_effort = if next == "off" {
                                    String::new()
                                } else {
                                    next.to_string()
                                };
                                app.set_active_provider(p.clone());
                                let _ = persist_provider_config(&p);
                                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                                toast = Some((
                                    format!("Reasoning effort: {next} (Shift+Tab to cycle)"),
                                    Instant::now() + Duration::from_secs(2),
                                ));
                            }
                            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                                if let Some(stashed) = composer.toggle_stash() {
                                    if stashed {
                                        popup.close();
                                    } else {
                                        popup.update(
                                            composer.text(),
                                            composer.cursor_char(),
                                            &slash_commands,
                                            &tool_tuples,
                                            &vfs_schemes,
                                            &workspace_files,
                                        );
                                    }
                                    toast = Some((
                                        if stashed {
                                            format!(
                                                "Draft stashed ({} in stash · Ctrl+S to pop)",
                                                composer.stash_count()
                                            )
                                        } else {
                                            "Restored stashed draft".into()
                                        },
                                        Instant::now() + Duration::from_secs(2),
                                    ));
                                }
                            }
                            (KeyCode::Char('z'), KeyModifiers::CONTROL)
                            | (KeyCode::Char('_'), KeyModifiers::CONTROL) => {
                                if composer.undo() {
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            (KeyCode::Char('y'), KeyModifiers::CONTROL) => {
                                if composer.yank() {
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                if popup.is_open() {
                                    popup.dismiss(composer.text());
                                } else if !composer.is_empty() {
                                    composer.clear();
                                    popup.close();
                                    toast = Some((
                                        "Cleared draft · press Ctrl+C again to exit".into(),
                                        Instant::now() + Duration::from_secs(2),
                                    ));
                                    last_ctrl_c = Some(Instant::now());
                                } else if last_ctrl_c
                                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
                                {
                                    dock.clear(&mut stdout)?;
                                    should_exit = true;
                                    break;
                                } else {
                                    last_ctrl_c = Some(Instant::now());
                                    toast = Some((
                                        "Press Ctrl+C again within 2s to exit (or type /quit)"
                                            .into(),
                                        Instant::now() + Duration::from_secs(2),
                                    ));
                                }
                            }
                            (KeyCode::Char('d'), KeyModifiers::CONTROL) if composer.is_empty() => {
                                dock.clear(&mut stdout)?;
                                should_exit = true;
                                break;
                            }
                            (KeyCode::Char('l'), KeyModifiers::CONTROL) => {
                                dock.clear(&mut stdout)?;
                                let _ = write!(stdout, "\x1b[2J\x1b[H");
                                let _ = stdout.flush();
                            }
                            (KeyCode::Esc, _) => {
                                if popup.is_open() {
                                    popup.dismiss(composer.text());
                                }
                            }
                            (KeyCode::PageUp, _) if popup.is_open() => popup.page_up(),
                            (KeyCode::PageDown, _) if popup.is_open() => popup.page_down(),
                            (KeyCode::Up, KeyModifiers::NONE) => {
                                if popup.is_open() {
                                    popup.move_up();
                                } else {
                                    composer.move_up_visual_or_history(text_w);
                                }
                            }
                            (KeyCode::Down, KeyModifiers::NONE) => {
                                if popup.is_open() {
                                    popup.move_down();
                                } else {
                                    composer.move_down_visual_or_history(text_w);
                                }
                            }
                            (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                                if popup.is_open() {
                                    popup.move_up();
                                } else {
                                    composer.history_prev();
                                }
                            }
                            (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                                if popup.is_open() {
                                    popup.move_down();
                                } else {
                                    composer.history_next();
                                }
                            }
                            (KeyCode::Tab, _) => {
                                if popup.is_open()
                                    && let Some(cand) = popup.selected_item().cloned()
                                {
                                    apply_completion(
                                        &mut composer,
                                        &popup.trigger,
                                        &cand.insert_text,
                                    );
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            (KeyCode::Enter, m)
                                if m.contains(KeyModifiers::SHIFT)
                                    || m.contains(KeyModifiers::ALT) =>
                            {
                                popup.close();
                                composer.insert_newline();
                            }
                            (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                                popup.close();
                                composer.insert_newline();
                            }
                            (KeyCode::Enter, KeyModifiers::NONE) => {
                                if popup.is_open()
                                    && let Some(cand) = popup.selected_item().cloned()
                                {
                                    // If the exact selected tool/command is already typed, run it in 1 Enter!
                                    if popup.exact_query_matches_selected() {
                                        popup.close();
                                        local_submitted = Some(composer.submit());
                                    } else {
                                        let is_slash_trigger = matches!(
                                            popup.trigger,
                                            Some(CompletionTrigger::SlashCommand { .. })
                                                | Some(CompletionTrigger::SlashArg { .. })
                                        );
                                        apply_completion(
                                            &mut composer,
                                            &popup.trigger,
                                            &cand.insert_text,
                                        );
                                        if is_slash_trigger && cand.execute_immediately {
                                            popup.close();
                                            local_submitted = Some(composer.submit());
                                        } else {
                                            popup.update(
                                                composer.text(),
                                                composer.cursor_char(),
                                                &slash_commands,
                                                &tool_tuples,
                                                &vfs_schemes,
                                                &workspace_files,
                                            );
                                        }
                                    }
                                } else if composer.has_backslash_before_cursor() {
                                    composer.backspace();
                                    composer.insert_newline();
                                } else if !composer.text().trim().is_empty() {
                                    popup.close();
                                    local_submitted = Some(composer.submit());
                                }
                            }
                            (KeyCode::Backspace, KeyModifiers::ALT)
                            | (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                                composer.delete_word_backward();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Backspace, _) => {
                                composer.backspace();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Delete, _) => {
                                composer.delete_forward();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Left, KeyModifiers::ALT)
                            | (KeyCode::Left, KeyModifiers::CONTROL)
                            | (KeyCode::Char('b'), KeyModifiers::ALT) => {
                                composer.move_word_left();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Right, KeyModifiers::ALT)
                            | (KeyCode::Right, KeyModifiers::CONTROL)
                            | (KeyCode::Char('f'), KeyModifiers::ALT) => {
                                composer.move_word_right();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Left, _) => {
                                composer.move_left();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Right, _) => {
                                composer.move_right();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
                                if popup.is_open() && k.code == KeyCode::Home {
                                    popup.move_home();
                                } else {
                                    composer.move_line_start();
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                                if popup.is_open() && k.code == KeyCode::End {
                                    popup.move_end();
                                } else {
                                    composer.move_line_end();
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                                composer.kill_to_line_start();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                                composer.kill_to_line_end();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Char(c), m)
                                if !m.contains(KeyModifiers::CONTROL)
                                    && !m.contains(KeyModifiers::ALT) =>
                            {
                                last_ctrl_c = None;
                                // Refresh workspace file index lazily if stale when user types `@`
                                if c == '@' && last_file_scan.elapsed() > Duration::from_secs(10) {
                                    workspace_files =
                                        scan_workspace_files_for_completion(&app.workspace, 1200);
                                    last_file_scan = Instant::now();
                                }
                                composer.insert_char(c);
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            _ => {}
                        }
                    }
                    Event::Paste(raw) => {
                        composer.handle_paste(&raw);
                        popup.update(
                            composer.text(),
                            composer.cursor_char(),
                            &slash_commands,
                            &tool_tuples,
                            &vfs_schemes,
                            &workspace_files,
                        );
                    }
                    Event::Resize(new_w, _) => {
                        dock.handle_resize(new_w as usize);
                        text_w = (new_w as usize).max(20).saturating_sub(4).max(1);
                    }
                    _ => {}
                }
                if local_submitted.is_some() {
                    break;
                }
            }
            if should_exit {
                break;
            }
            if let Some(chord_cmd) = chord_dispatched_command {
                local_submitted = Some(chord_cmd);
            }
            local_submitted
        };

        let Some(raw_submitted) = submitted_line else {
            continue;
        };
        let line = raw_submitted.trim();
        if line.is_empty() {
            continue;
        }

        let mut kickoff_turn: Option<KickoffTurn> = None;
        if let Some((cmd, args)) = split_slash_command(line) {
            if cmd == "/quit" || cmd == "/exit" {
                dock.clear(&mut stdout)?;
                break;
            }
            // Subtle durable command echo for slash commands (modeled on prime-agent)
            if cmd != "/clear" && cmd != "/new" {
                dock.commit_above(
                    &mut stdout,
                    &format!("  {} {}", theme.dim("❯"), theme.accent(line)),
                )?;
            }
            match cmd.as_str() {
                "/clear" => {
                    dock.clear(&mut stdout)?;
                    let _ = write!(stdout, "\x1b[2J\x1b[H");
                    let _ = stdout.flush();
                    output_ledger.clear();
                    toast = Some((
                        "Cleared viewport · session context retained (/new for fresh session)"
                            .into(),
                        Instant::now() + Duration::from_secs(3),
                    ));
                }
                "/new" => match app.switch_session(None) {
                    Ok(new_id) => {
                        dock.clear(&mut stdout)?;
                        let _ = write!(stdout, "\x1b[2J\x1b[H");
                        let _ = stdout.flush();
                        last_used_tokens = 0;
                        last_tokens_label.clear();
                        last_assistant_response.clear();
                        last_diff_text.clear();
                        output_ledger.clear();
                        user_turn_count = 0;
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Started fresh session {}",
                                theme.ok("✓"),
                                theme.accent(&new_id)
                            ),
                        )?;
                        chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                    }
                    Err(e) => dock.commit_above(
                        &mut stdout,
                        &format!("  {} Failed starting new session: {e}", theme.error("✗")),
                    )?,
                },
                "/hotkeys" => {
                    let hk = format_hotkeys_block(&theme, &active_leader_key, &keybinds);
                    dock.commit_above(&mut stdout, &hk)?;
                }
                "/effort" => {
                    let arg = args.to_ascii_lowercase();
                    let mut p = app.current_provider();
                    let chosen = if arg.is_empty() {
                        let items = vec![
                            SelectItem {
                                id: "off".into(),
                                label: "off".into(),
                                badge: "Default".into(),
                                description: "No explicit reasoning effort override".into(),
                            },
                            SelectItem {
                                id: "low".into(),
                                label: "low".into(),
                                badge: "2K".into(),
                                description: "Fast lightweight reasoning".into(),
                            },
                            SelectItem {
                                id: "medium".into(),
                                label: "medium".into(),
                                badge: "8K".into(),
                                description: "Balanced reasoning depth".into(),
                            },
                            SelectItem {
                                id: "high".into(),
                                label: "high".into(),
                                badge: "16K".into(),
                                description: "Deep analytical reasoning".into(),
                            },
                            SelectItem {
                                id: "max".into(),
                                label: "max".into(),
                                badge: "32K".into(),
                                description: "Maximum extended thinking budget".into(),
                            },
                        ];
                        let mut sel = SelectorState::new(
                            "Reasoning Effort",
                            "Also cycle anytime with Shift+Tab",
                            items,
                            false,
                        );
                        sel.select_by_id(if p.reasoning_effort.is_empty() {
                            "off"
                        } else {
                            &p.reasoning_effort
                        });
                        match run_inline_selector(
                            &mut stdout,
                            &mut dock,
                            &mut theme,
                            &mut sel,
                            None::<fn(&SelectItem, &mut ResolvedTheme)>,
                        )? {
                            Some(pick) => pick.id,
                            None => continue,
                        }
                    } else if matches!(arg.as_str(), "off" | "low" | "medium" | "high" | "max") {
                        arg
                    } else {
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Effort must be one of: off, low, medium, high, max",
                                theme.warn("!")
                            ),
                        )?;
                        continue;
                    };
                    p.reasoning_effort = if chosen == "off" {
                        String::new()
                    } else {
                        chosen.clone()
                    };
                    app.set_active_provider(p.clone());
                    let _ = persist_provider_config(&p);
                    chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                    dock.commit_above(
                        &mut stdout,
                        &format!(
                            "  {} Reasoning effort set to {}",
                            theme.ok("✓"),
                            theme.accent(&chosen)
                        ),
                    )?;
                }
                "/mcp-setup" => {
                    let arg = args.to_string();
                    let target = if arg.is_empty() {
                        let items = vec![
                            SelectItem {
                                id: "antigravity".into(),
                                label: "Google Antigravity (agy / App / IDE)".into(),
                                badge: "Official MCP".into(),
                                description: "Writes .agents/mcp_config.json + Arah SKILL.md so Antigravity uses your subscription + arah-agent tools".into(),
                            },
                            SelectItem {
                                id: "claude".into(),
                                label: "Claude Code CLI".into(),
                                badge: "Pro/Max Safe".into(),
                                description: "Writes .mcp.json + Arah SKILL.md for compliant native Claude Code usage".into(),
                            },
                            SelectItem {
                                id: "codex".into(),
                                label: "OpenAI Codex CLI".into(),
                                badge: "ChatGPT Sub".into(),
                                description: "Writes .codex/config.toml [mcp_servers.arah_agent] + Arah SKILL.md".into(),
                            },
                            SelectItem {
                                id: "kimi".into(),
                                label: "Kimi Code CLI".into(),
                                badge: "Kimi Sub".into(),
                                description: "Writes .kimi/mcp.json + Arah SKILL.md".into(),
                            },
                            SelectItem {
                                id: "opencode".into(),
                                label: "OpenCode CLI (opencode acp)".into(),
                                badge: "OpenCode Sub".into(),
                                description: "Writes opencode.json MCP bridge + Arah SKILL.md for `opencode acp`".into(),
                            },
                        ];
                        let mut sel = SelectorState::new(
                            "Install arah-agent MCP Bridge",
                            "Connect your subscription harness to all arah-agent Arah/Demotic tools",
                            items,
                            false,
                        );
                        match run_inline_selector(
                            &mut stdout,
                            &mut dock,
                            &mut theme,
                            &mut sel,
                            None::<fn(&SelectItem, &mut ResolvedTheme)>,
                        )? {
                            Some(pick) => pick.id,
                            None => continue,
                        }
                    } else {
                        arg
                    };
                    match crate::mcp::install_mcp_bridge(
                        &target,
                        &app.workspace,
                        &app.config.profile.name,
                        false,
                    ) {
                        Ok(out) => {
                            dock.commit_above(
                                &mut stdout,
                                &format!(
                                    "  {} Installed MCP bridge ({}) at {}",
                                    theme.ok("✓"),
                                    out.target,
                                    out.config_path.display()
                                ),
                            )?;
                            if let Some(sp) = out.skill_path {
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} Installed Arah paradigm SKILL.md at {}",
                                        theme.ok("✓"),
                                        sp.display()
                                    ),
                                )?;
                            }
                            dock.commit_above(
                                &mut stdout,
                                &format!("  {} {}", theme.accent("Next:"), out.next_step),
                            )?;
                        }
                        Err(e) => dock.commit_above(
                            &mut stdout,
                            &format!("  {} MCP setup failed: {e}", theme.error("✗")),
                        )?,
                    }
                }
                "/diff" => {
                    let path = args;
                    let diff =
                        app.workspace_git_diff(if path.is_empty() { None } else { Some(path) });
                    if diff.trim().is_empty() {
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Working tree clean (no uncommitted diff).",
                                theme.muted("·")
                            ),
                        )?;
                    } else {
                        last_diff_text = diff.clone();
                        let label = if path.is_empty() {
                            "workspace (git diff)"
                        } else {
                            path
                        };
                        output_ledger.push(
                            InspectableKind::Diff,
                            label.to_string(),
                            "git diff",
                            format!("{} lines", diff.lines().count()),
                            diff.clone(),
                            current_hhmm(),
                        );
                        dock.commit_above(
                            &mut stdout,
                            &render_unified_diff(&theme, label, &diff, width),
                        )?;
                    }
                }
                "/copy" => {
                    let what = args.to_ascii_lowercase();
                    let payload = match what.as_str() {
                        "code" => extract_last_code_block(&last_assistant_response),
                        "diff" => {
                            if !last_diff_text.trim().is_empty() {
                                Some(last_diff_text.clone())
                            } else {
                                let d = app.workspace_git_diff(None);
                                if d.trim().is_empty() { None } else { Some(d) }
                            }
                        }
                        _ => {
                            if last_assistant_response.trim().is_empty() {
                                None
                            } else {
                                Some(last_assistant_response.clone())
                            }
                        }
                    };
                    if let Some(txt) = payload {
                        let via = copy_text_to_clipboard(&mut stdout, &txt);
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Copied {} chars via {via}",
                                theme.ok("✓"),
                                txt.chars().count()
                            ),
                        )?;
                    } else {
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Nothing to copy yet (try `/copy last`, `/copy code`, or `/copy diff`).",
                                theme.warn("!")
                            ),
                        )?;
                    }
                }
                "/context" => {
                    let out = format_context_block(&app, &theme, tool_specs.len(), guard_ids.len());
                    dock.commit_above(&mut stdout, &out)?;
                }
                "/help" => {
                    let help = format_help_block(&theme, &slash_commands, newline_hint);
                    dock.commit_above(&mut stdout, &help)?;
                }
                "/login" => {
                    let sub = args;
                    let cur = app.current_provider();
                    if sub.eq_ignore_ascii_case("status") {
                        let statuses = provider_auth_status_list(&cur.name);
                        let mut block =
                            format!("\n  {}\n", theme.bold("Provider Authentication Status"));
                        for st in statuses {
                            let active_mark = if st.active {
                                theme.accent("▸")
                            } else {
                                " ".into()
                            };
                            let badge_padded = format!("{:<16}", format!("[{}]", st.auth_badge));
                            let state_str = match st.source.as_str() {
                                "sub_ready" => theme.ok(&format!(
                                    "sub ready ({})",
                                    st.fingerprint.unwrap_or_default()
                                )),
                                "sub_login" => theme.warn(&format!(
                                    "CLI installed · run `{}`",
                                    st.fingerprint.unwrap_or_default()
                                )),
                                "sub_missing" => theme.dim(&format!(
                                    "CLI missing ({})",
                                    st.fingerprint.unwrap_or_default()
                                )),
                                "env" => theme
                                    .ok(&format!("env ({})", st.fingerprint.unwrap_or_default())),
                                "saved" => theme
                                    .ok(&format!("saved ({})", st.fingerprint.unwrap_or_default())),
                                "local" => theme.accent("local (no key required)"),
                                _ => theme.dim("not configured"),
                            };
                            block.push_str(&format!(
                                "  {active_mark} {:<26} {} {}\n",
                                st.display_name,
                                theme.muted(&badge_padded),
                                state_str
                            ));
                        }
                        dock.commit_above(&mut stdout, &block)?;
                    } else if sub.eq_ignore_ascii_case("logout") {
                        let _ = run_interactive_logout(&mut stdout, &mut dock, &mut theme)?;
                        chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                    } else if let Some(rest) = strip_prefix_ascii_ci(sub, "logout ") {
                        let target = rest.trim();
                        if let Some(p) = find_preset(target) {
                            if !p.default_env_key.is_empty()
                                && remove_credential(p.default_env_key)?
                            {
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} Removed saved {} from credentials.env",
                                        theme.ok("✓"),
                                        p.default_env_key
                                    ),
                                )?;
                            } else {
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} No saved credential found for '{}'",
                                        theme.muted("·"),
                                        p.display_name
                                    ),
                                )?;
                            }
                        } else {
                            let _ = run_interactive_logout(&mut stdout, &mut dock, &mut theme)?;
                        }
                        chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                    } else {
                        let target_opt = if sub.is_empty() { None } else { Some(sub) };
                        match run_interactive_login_with_context(
                            &mut stdout,
                            &mut dock,
                            &mut theme,
                            &cur,
                            target_opt,
                            &app.config.profile.name,
                            &app.workspace,
                        )
                        .await
                        {
                            Ok(Some(new_cfg)) => {
                                app.set_active_provider(new_cfg);
                                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                            }
                            Ok(None) => {
                                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                            }
                            Err(e) => {
                                dock.commit_above(
                                    &mut stdout,
                                    &format!("  {} Login error: {e}", theme.error("✗")),
                                )?;
                            }
                        }
                    }
                }
                "/model" => {
                    let direct = args;
                    let mut cur = app.current_provider();
                    if !direct.is_empty() {
                        cur.model = direct.to_string();
                        let _ = persist_provider_config(&cur);
                        app.set_active_provider(cur.clone());
                        chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Active model switched to {}",
                                theme.ok("✓"),
                                theme.accent(&cur.model)
                            ),
                        )?;
                    } else {
                        match run_interactive_model_picker(&mut stdout, &mut dock, &mut theme, &cur)
                            .await
                        {
                            Ok(Some(updated)) => {
                                app.set_active_provider(updated);
                                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                            }
                            Ok(None) => {}
                            Err(e) => dock.commit_above(
                                &mut stdout,
                                &format!("  {} Model switch error: {e}", theme.error("✗")),
                            )?,
                        }
                    }
                }
                "/theme" => {
                    let target = args;
                    if !target.is_empty() {
                        theme = ResolvedTheme::resolve_detected(target);
                        let _ = persist_user_theme(&theme.name);
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Theme switched to {}",
                                theme.ok("✓"),
                                theme.accent(&theme.name)
                            ),
                        )?;
                    } else {
                        let original = theme.clone();
                        let items: Vec<SelectItem> = ResolvedTheme::builtin_themes()
                            .into_iter()
                            .map(|t| SelectItem {
                                id: t.name.clone(),
                                label: t.name.clone(),
                                badge: t.mode.clone(),
                                description: if t.name == original.name {
                                    "currently active".into()
                                } else {
                                    "arrow keys preview live · Enter saves".into()
                                },
                            })
                            .collect();
                        let mut sel = SelectorState::new(
                            "Select Theme (Live Preview)",
                            "Move ↑↓ to preview colors live · Enter persists to config.toml",
                            items,
                            false,
                        );
                        sel.select_by_id(&original.name);
                        let preview = |item: &SelectItem, th: &mut ResolvedTheme| {
                            *th = ResolvedTheme::resolve_detected(&item.id);
                        };
                        match run_inline_selector(
                            &mut stdout,
                            &mut dock,
                            &mut theme,
                            &mut sel,
                            Some(preview),
                        )? {
                            Some(picked) => {
                                theme = ResolvedTheme::resolve_detected(&picked.id);
                                let _ = persist_user_theme(&theme.name);
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} Theme saved: {}",
                                        theme.ok("✓"),
                                        theme.accent(&theme.name)
                                    ),
                                )?;
                            }
                            None => {
                                theme = original;
                            }
                        }
                    }
                }
                "/profile" => {
                    let target = args;
                    let chosen_prof = if !target.is_empty() {
                        Some(normalize_profile_name(target))
                    } else {
                        let items = vec![
                            SelectItem {
                                id: "core".into(),
                                label: "core".into(),
                                badge: "Bare".into(),
                                description:
                                    "Standalone verification-first harness (no Arah/Demotic)"
                                        .into(),
                            },
                            SelectItem {
                                id: "arah".into(),
                                label: "arah".into(),
                                badge: "Arah v1.2".into(),
                                description:
                                    "OS-isolated Author/Verifier, 36-tool MCP, kernel verifier, zero-SGD"
                                        .into(),
                            },
                            SelectItem {
                                id: "demotic".into(),
                                label: "demotic".into(),
                                badge: "Demotic v0.15".into(),
                                description:
                                    "98-tool AgentToolbox, 56 Lean-4 proofs, 14 SHA-256 oracles"
                                        .into(),
                            },
                            SelectItem {
                                id: "arah-demotic".into(),
                                label: "arah-demotic".into(),
                                badge: "Science".into(),
                                description:
                                    "Simultaneous Arah v1.2 + Demotic v0.15 + Proof-Carrying Execution"
                                        .into(),
                            },
                        ];
                        let mut sel = SelectorState::new(
                            "Default Profile",
                            format!("Currently running '{}'", app.config.profile.name),
                            items,
                            false,
                        );
                        sel.select_by_id(&app.config.profile.name);
                        run_inline_selector(
                            &mut stdout,
                            &mut dock,
                            &mut theme,
                            &mut sel,
                            None::<fn(&SelectItem, &mut ResolvedTheme)>,
                        )?
                        .map(|s| s.id)
                    };
                    if let Some(norm) = chosen_prof {
                        match set_user_default_profile(&norm) {
                            Ok((_, path)) => dock.commit_above(
                                &mut stdout,
                                &format!(
                                    "  {} Saved default profile '{}' to {} (restart arah-agent to apply)",
                                    theme.ok("✓"),
                                    norm,
                                    path.display()
                                ),
                            )?,
                            Err(e) => dock.commit_above(
                                &mut stdout,
                                &format!("  {} Profile error: {e}", theme.error("✗")),
                            )?,
                        }
                        chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                    }
                }
                "/verify" => {
                    let doc = app.doctor_report().await;
                    let tape_n = app
                        .services
                        .tape
                        .read()
                        .map(|t| t.live_drop_uids().len())
                        .unwrap_or(0);
                    let tier = detect_workspace_proof_tier(&app.workspace, guard_ids.len(), tape_n);
                    let lean_ok = doc
                        .pointer("/lean4/available")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let arah_ok = doc
                        .pointer("/venvs/arah/exists")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let dm_ok = doc
                        .pointer("/venvs/demotic/exists")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let pending_g = app.services.dag.unresolved_gate_count().unwrap_or(0);
                    let block = format!(
                        "\n  {}  {}\n  {} Profile: {} · Monotonic guards locked: {} · TapeStore drops: {}\n  {} OS Isolation (Arah): {} · Demotic Oracles: {} · Lean 4 Prover: {}\n  {} Pending Decision Gates: {} (type /gates to decide, /proof to audit bundles)\n",
                        theme.bold("Scientific Verification & Provenance"),
                        tier.styled_badge(&theme),
                        theme.muted("·"),
                        app.config.profile.name,
                        guard_ids.len(),
                        tape_n,
                        theme.muted("·"),
                        if arah_ok {
                            theme.ok("ready (2-PID sandbox)")
                        } else {
                            theme.dim("inactive")
                        },
                        if dm_ok {
                            theme.ok("ready (SHA-256 oracles)")
                        } else {
                            theme.dim("inactive")
                        },
                        if lean_ok {
                            theme.ok("ready (#print axioms)")
                        } else {
                            theme.dim("absent")
                        },
                        theme.muted("·"),
                        pending_g,
                    );
                    dock.commit_above(&mut stdout, &block)?;
                }
                "/gates" => match app.services.dag.list_gates(None) {
                    Ok(gates) if gates.is_empty() => {
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} No SQLite WAL Decision Gates recorded yet.",
                                theme.muted("·")
                            ),
                        )?;
                    }
                    Ok(gates) => {
                        let items: Vec<SelectItem> = gates
                            .iter()
                            .map(|g| SelectItem {
                                id: g.gate_id.clone(),
                                label: g.gate_id.clone(),
                                badge: g
                                    .winner
                                    .clone()
                                    .map(|w| format!("✓ {w}"))
                                    .unwrap_or_else(|| "pending".into()),
                                description: format!("[{}] {}", g.run_id, g.prompt),
                            })
                            .collect();
                        let mut sel = SelectorState::new(
                            "First-Write-Wins Decision Gates",
                            "Select a pending gate to Approve or Reject atomically",
                            items,
                            true,
                        );
                        if let Some(picked) = run_inline_selector(
                            &mut stdout,
                            &mut dock,
                            &mut theme,
                            &mut sel,
                            None::<fn(&SelectItem, &mut ResolvedTheme)>,
                        )? {
                            let d_items = vec![
                                SelectItem {
                                    id: "approve".into(),
                                    label: "Approve".into(),
                                    badge: "✓ allow".into(),
                                    description: format!("Atomically approve gate '{}'", picked.id),
                                },
                                SelectItem {
                                    id: "reject".into(),
                                    label: "Reject".into(),
                                    badge: "✗ deny".into(),
                                    description: format!("Atomically reject gate '{}'", picked.id),
                                },
                            ];
                            let mut dsel = SelectorState::new(
                                format!("Decide Gate: {}", picked.id),
                                picked.description,
                                d_items,
                                false,
                            );
                            if let Some(dec) = run_inline_selector(
                                &mut stdout,
                                &mut dock,
                                &mut theme,
                                &mut dsel,
                                None::<fn(&SelectItem, &mut ResolvedTheme)>,
                            )? {
                                match app
                                    .services
                                    .dag
                                    .decide_gate(&picked.id, &dec.id, "local_tui")
                                {
                                    Ok((won, winner)) => {
                                        chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                                        dock.commit_above(
                                            &mut stdout,
                                            &format!(
                                                "  {} Gate '{}' -> winner: '{}' ({})",
                                                if won {
                                                    theme.ok("✓")
                                                } else {
                                                    theme.warn("·")
                                                },
                                                picked.id,
                                                winner,
                                                if won {
                                                    "decided by you"
                                                } else {
                                                    "already decided"
                                                }
                                            ),
                                        )?;
                                    }
                                    Err(e) => dock.commit_above(
                                        &mut stdout,
                                        &format!("  {} Gate error: {e}", theme.error("✗")),
                                    )?,
                                }
                            }
                        }
                    }
                    Err(e) => dock.commit_above(
                        &mut stdout,
                        &format!("  {} Gates error: {e}", theme.error("✗")),
                    )?,
                },
                "/guards" => {
                    let block = format_guards_block(&theme, &guard_ids);
                    dock.commit_above(&mut stdout, &block)?;
                }
                "/proof" => {
                    let arg = args;
                    let bundle_path = if !arg.is_empty() {
                        Some(PathBuf::from(arg))
                    } else {
                        let dir = app.workspace.join(".arah-agent").join("proof_bundles");
                        let mut bundles = Vec::new();
                        if let Ok(rd) = fs::read_dir(&dir) {
                            for e in rd.flatten() {
                                let p = e.path();
                                if p.extension().and_then(|s| s.to_str()) == Some("json") {
                                    bundles.push(p);
                                }
                            }
                        }
                        bundles.sort();
                        if bundles.is_empty() {
                            dock.commit_above(
                                &mut stdout,
                                &format!(
                                    "  {} No proof bundles in {}. Run `synergy_proof_carrying_run` or pass `/proof <path>`.",
                                    theme.muted("◌"),
                                    dir.display()
                                ),
                            )?;
                            None
                        } else {
                            let items: Vec<SelectItem> = bundles
                                .iter()
                                .map(|p| SelectItem {
                                    id: p.display().to_string(),
                                    label: p
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("bundle.json")
                                        .to_string(),
                                    badge: "arah-pce-v1".into(),
                                    description: p.display().to_string(),
                                })
                                .collect();
                            let mut sel = SelectorState::new(
                                "Audit Proof-Carrying Bundle (Offline)",
                                "100% pure-Rust cryptographic receipt & Lean 4 audit",
                                items,
                                true,
                            );
                            run_inline_selector(
                                &mut stdout,
                                &mut dock,
                                &mut theme,
                                &mut sel,
                                None::<fn(&SelectItem, &mut ResolvedTheme)>,
                            )?
                            .map(|s| PathBuf::from(s.id))
                        }
                    };
                    if let Some(p) = bundle_path {
                        match fs::read_to_string(&p)
                            .map_err(anyhow::Error::from)
                            .and_then(|raw| Ok(serde_json::from_str::<ProofCarryingBundle>(&raw)?))
                        {
                            Ok(bundle) => {
                                let rep = bundle.verify_offline(None);
                                let badge = if rep.valid {
                                    theme.ok("✓ FORMALLY VERIFIED OFFLINE")
                                } else {
                                    theme.error("✗ INTEGRITY VIOLATION DETECTED")
                                };
                                let mut out = format!(
                                    "\n  {badge} · {} ({})\n  {} {} · {} receipt links · 3-PID isolated: {}\n",
                                    theme.bold(&bundle.bundle_id),
                                    bundle.schema_version,
                                    theme.muted("claim:"),
                                    bundle.statement,
                                    bundle.links.len(),
                                    bundle.process_isolation.all_distinct
                                );
                                for link in &bundle.links {
                                    let st = if link.passed {
                                        theme.ok("✓")
                                    } else {
                                        theme.error("✗")
                                    };
                                    out.push_str(&format!(
                                        "    {st} {:?} (pid {}) · {} · {}\n",
                                        link.stage,
                                        link.worker_pid,
                                        theme.dim(&truncate_to_width(&link.link_hash, 16)),
                                        theme.muted(&link.summary)
                                    ));
                                }
                                for v in &rep.violations {
                                    out.push_str(&format!("    {} {v}\n", theme.error("!")));
                                }
                                output_ledger.push(
                                    InspectableKind::Proof,
                                    bundle.bundle_id.clone(),
                                    bundle.schema_version.clone(),
                                    if rep.valid { "verified" } else { "violation" },
                                    serde_json::to_string_pretty(&bundle).unwrap_or_default(),
                                    current_hhmm(),
                                );
                                dock.commit_above(&mut stdout, &out)?;
                            }
                            Err(e) => dock.commit_above(
                                &mut stdout,
                                &format!("  {} Failed reading bundle: {e}", theme.error("✗")),
                            )?,
                        }
                    }
                }
                "/doctor" => {
                    let report = app.doctor_report().await;
                    dock.commit_above(&mut stdout, &format_doctor_summary(&theme, &report))?;
                }
                "/inspect" => {
                    let summary = app.inspect_summary().await;
                    if args.eq_ignore_ascii_case("--json") {
                        dock.commit_above(&mut stdout, &serde_json::to_string_pretty(&summary)?)?;
                    } else {
                        let plugins: Vec<&str> = summary["loaded_plugins"]
                            .as_array()
                            .map(|a| a.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        let guards: Vec<&str> = summary["monotonic_guards"]
                            .as_array()
                            .map(|a| a.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        let schemes: Vec<&str> = summary["vfs_schemes"]
                            .as_array()
                            .map(|a| a.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        let tool_n = summary["tools"].as_array().map(Vec::len).unwrap_or(0);
                        let mut out =
                            format!("\n  {}\n", theme.bold("Workspace Harness Inspection"));
                        out.push_str(&format!(
                            "  ├── Profile:   {} ({})\n",
                            theme.accent(&app.config.profile.name),
                            app.workspace.display()
                        ));
                        out.push_str(&format!(
                            "  ├── Plugins:   {} ({tool_n} tools)\n",
                            plugins.join(", ")
                        ));
                        out.push_str(&format!("  ├── VFS:       {}\n", schemes.join(", ")));
                        out.push_str(&format!(
                            "  └── Guards:    {}\n",
                            if guards.is_empty() {
                                "none".to_string()
                            } else {
                                guards.join(", ")
                            }
                        ));
                        let byos = probe_all_byos_clis();
                        let installed: Vec<String> = byos
                            .iter()
                            .filter(|b| b.installed)
                            .map(|b| b.binary_name.clone())
                            .collect();
                        out.push_str(&format!(
                            "  {} BYOS CLIs detected: {} (run `/inspect --json` for full JSON)\n",
                            theme.dim("·"),
                            if installed.is_empty() {
                                "none".into()
                            } else {
                                installed.join(", ")
                            }
                        ));
                        dock.commit_above(&mut stdout, &out)?;
                    }
                }
                // Interactive `/sessions` picker -> hot-switches active session in place!
                "/sessions" => {
                    let cur_id = app
                        .session
                        .read()
                        .map(|s| s.session_id().to_string())
                        .unwrap_or_default();
                    match SessionStore::list_sessions(app.sessions_dir()) {
                        Ok(list) => {
                            let mut items = vec![SelectItem {
                                id: "__new__".into(),
                                label: "+ Start new session".into(),
                                badge: "New".into(),
                                description: "Create a fresh JSONL session in this workspace"
                                    .into(),
                            }];
                            for s in list {
                                items.push(SelectItem {
                                    id: s.session_id.clone(),
                                    label: s.session_id.clone(),
                                    badge: if s.session_id == cur_id {
                                        "✓ active".into()
                                    } else {
                                        "JSONL".into()
                                    },
                                    description: s.title,
                                });
                            }
                            let mut sel = SelectorState::new(
                                "Workspace Sessions",
                                "Select a session to switch live (O(1) header scan)",
                                items,
                                true,
                            );
                            sel.select_by_id(&cur_id);
                            if let Some(picked) = run_inline_selector(
                                &mut stdout,
                                &mut dock,
                                &mut theme,
                                &mut sel,
                                None::<fn(&SelectItem, &mut ResolvedTheme)>,
                            )? {
                                let target = if picked.id == "__new__" {
                                    None
                                } else {
                                    Some(picked.id.as_str())
                                };
                                match app.switch_session(target) {
                                    Ok(new_id) => {
                                        last_used_tokens = 0;
                                        last_tokens_label.clear();
                                        last_assistant_response.clear();
                                        last_diff_text.clear();
                                        output_ledger.clear();
                                        user_turn_count = 0;
                                        chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                                        dock.commit_above(
                                            &mut stdout,
                                            &format!(
                                                "  {} Active session switched to {}",
                                                theme.ok("✓"),
                                                theme.accent(&new_id)
                                            ),
                                        )?;
                                        replay_recent_session_history(&mut ReplayCtx {
                                            app: &app,
                                            stdout: &mut stdout,
                                            dock: &mut dock,
                                            theme: &theme,
                                            detail_level,
                                            width,
                                            output_ledger: &mut output_ledger,
                                            user_turn_count: &mut user_turn_count,
                                            last_assistant_response: &mut last_assistant_response,
                                            last_diff_text: &mut last_diff_text,
                                        })?;
                                    }
                                    Err(e) => dock.commit_above(
                                        &mut stdout,
                                        &format!(
                                            "  {} Session switch error: {e}",
                                            theme.error("✗")
                                        ),
                                    )?,
                                }
                            }
                        }
                        Err(e) => dock.commit_above(
                            &mut stdout,
                            &format!("  {} Sessions error: {e}", theme.error("✗")),
                        )?,
                    }
                }
                // Interactive `/tools` picker (or filtered list) -> prefills `/tool <name> ` into composer!
                "/tools" => {
                    let q = args;
                    let items: Vec<SelectItem> = app
                        .services
                        .pipeline
                        .list_specs()
                        .into_iter()
                        .map(|t| SelectItem {
                            id: t.name.clone(),
                            label: t.name,
                            badge: t.owner_plugin,
                            description: t.description,
                        })
                        .collect();
                    let mut sel = SelectorState::new(
                        format!("Registered Tools ({})", items.len()),
                        "Type to filter · Enter prefills /tool <name> in composer",
                        items,
                        true,
                    );
                    if !q.is_empty() {
                        sel.set_filter(q);
                    }
                    if let Some(picked) = run_inline_selector(
                        &mut stdout,
                        &mut dock,
                        &mut theme,
                        &mut sel,
                        None::<fn(&SelectItem, &mut ResolvedTheme)>,
                    )? {
                        composer.set_text(format!("/tool {} ", picked.id));
                    }
                }
                "/tool" => {
                    let trimmed = args;
                    if trimmed.is_empty() {
                        let items: Vec<SelectItem> = app
                            .services
                            .pipeline
                            .list_specs()
                            .into_iter()
                            .map(|t| SelectItem {
                                id: t.name.clone(),
                                label: t.name,
                                badge: t.owner_plugin,
                                description: t.description,
                            })
                            .collect();
                        let mut sel = SelectorState::new(
                            "Invoke Tool",
                            "Pick a tool to prefill `/tool <name> ` in the composer",
                            items,
                            true,
                        );
                        if let Some(picked) = run_inline_selector(
                            &mut stdout,
                            &mut dock,
                            &mut theme,
                            &mut sel,
                            None::<fn(&SelectItem, &mut ResolvedTheme)>,
                        )? {
                            composer.set_text(format!("/tool {} ", picked.id));
                        }
                        continue;
                    }
                    let (name, args_raw) = match trimmed.split_once(char::is_whitespace) {
                        Some((n, a)) => (n.trim(), a.trim()),
                        None => (trimmed, "{}"),
                    };
                    let parsed_args: Value = match serde_json::from_str(if args_raw.is_empty() {
                        "{}"
                    } else {
                        args_raw
                    }) {
                        Ok(v) => v,
                        Err(e) => {
                            dock.commit_above(
                                &mut stdout,
                                &format!("  {} Invalid JSON args: {e}", theme.error("✗")),
                            )?;
                            continue;
                        }
                    };
                    let out = app.call_tool(name, parsed_args).await;
                    let (w, _) = terminal_size_clamped();
                    let formatted_out =
                        format_tool_output_for_display(name, &out.output, out.error.as_deref());
                    let diff_opt = out
                        .output
                        .get("diff")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    if let Some(ref d) = diff_opt {
                        last_diff_text = d.clone();
                    }
                    let total_lines = formatted_out.lines().count();
                    let ledger_body = match &diff_opt {
                        Some(d) if !d.trim().is_empty() && !formatted_out.contains(d.as_str()) => {
                            format!("{d}\n\n── tool output ──\n{formatted_out}")
                        }
                        _ => formatted_out.clone(),
                    };
                    output_ledger.push(
                        InspectableKind::Tool,
                        name.to_string(),
                        if args_raw == "{}" { "" } else { args_raw },
                        format!(
                            "{} · {}ms · {total_lines} lines",
                            if out.ok { "ok" } else { "failed" },
                            out.elapsed_ms
                        ),
                        ledger_body,
                        current_hhmm(),
                    );
                    let mut card = render_tool_card_compressed(
                        &theme,
                        &ToolCardData {
                            name,
                            ok: out.ok,
                            elapsed_ms: out.elapsed_ms,
                            args_preview: (args_raw != "{}").then_some(args_raw),
                            output_text: Some(&formatted_out),
                            total_lines,
                            diff: diff_opt.as_deref(),
                            detail: detail_level,
                        },
                        w,
                    );
                    if let Some(guard) = out.blocked_by.as_deref() {
                        card.push_str(&format!(
                            "  {} Guard blocked: {}\n",
                            theme.warn("⊘"),
                            theme.warn(guard)
                        ));
                    }
                    dock.commit_above(&mut stdout, &card)?;
                    chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                }
                "/vfs" => {
                    let uri = args;
                    if uri.is_empty() {
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Usage: /vfs <uri> (schemes: {})",
                                theme.muted("·"),
                                vfs_schemes.join(", ")
                            ),
                        )?;
                        continue;
                    }
                    match app.services.vfs.read(uri).await {
                        Ok(content) => dock.commit_above(&mut stdout, &content)?,
                        Err(e) => dock.commit_above(
                            &mut stdout,
                            &format!("  {} VFS error: {e}", theme.error("✗")),
                        )?,
                    }
                }
                "/branch" => {
                    let entry_arg = args;
                    let target_entry = if !entry_arg.is_empty() {
                        Some(entry_arg.to_string())
                    } else {
                        let entries: Vec<SelectItem> = app
                            .session
                            .read()
                            .map(|s| {
                                s.entries()
                                    .iter()
                                    .rev()
                                    .take(30)
                                    .map(|e| SelectItem {
                                        id: e.id.clone(),
                                        label: e.id.clone(),
                                        badge: e.role.clone(),
                                        description: truncate_to_width(
                                            e.content.lines().next().unwrap_or(""),
                                            60,
                                        ),
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        if entries.is_empty() {
                            dock.commit_above(
                                &mut stdout,
                                &format!(
                                    "  {} No session entries yet to branch from.",
                                    theme.muted("·")
                                ),
                            )?;
                            None
                        } else {
                            let mut sel = SelectorState::new(
                                "Branch Session Head",
                                "Pick an earlier entry to rewind/branch non-destructively",
                                entries,
                                true,
                            );
                            run_inline_selector(
                                &mut stdout,
                                &mut dock,
                                &mut theme,
                                &mut sel,
                                None::<fn(&SelectItem, &mut ResolvedTheme)>,
                            )?
                            .map(|s| s.id)
                        }
                    };
                    if let Some(entry_id) = target_entry {
                        let branch_res = match app.session.write() {
                            Ok(mut s) => s.branch_from(&entry_id).map_err(|e| format!("{e}")),
                            Err(_) => Err("Session lock poisoned".to_string()),
                        };
                        match branch_res {
                            Ok(()) => {
                                app.bump_auto_refine_branch();
                                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} Branched active session head to '{entry_id}'",
                                        theme.ok("✓")
                                    ),
                                )?;
                            }
                            Err(e) => dock.commit_above(
                                &mut stdout,
                                &format!("  {} Branch error: {e}", theme.error("✗")),
                            )?,
                        }
                    }
                }
                "/tier" => {
                    let arg = args.to_ascii_lowercase();
                    if matches!(
                        arg.as_str(),
                        "auto" | "frontier" | "freehand" | "guided" | "structured"
                    ) {
                        app.set_harness_tier(&arg);
                        let (_, norm_tier) = app.current_harness_tier();
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Harness tier set to '{}' (effective next turn; monotonic guards & sandboxes always active)",
                                theme.ok("✓"),
                                theme.accent(&norm_tier)
                            ),
                        )?;
                    } else {
                        let (mode, tier_cfg) = app.current_harness_tier();
                        let eff = arah_config::resolve_harness_tier(
                            &mode,
                            &tier_cfg,
                            &app.current_provider().name,
                            &app.current_provider().model,
                        );
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Active harness tier: {} (configured: {} · mode: {} · usage: /tier auto|frontier|guided)",
                                theme.accent("◆"),
                                theme.bold(eff),
                                tier_cfg,
                                mode
                            ),
                        )?;
                    }
                }
                "/compact" => {
                    let (before_tok, after_tok, masked, uid_cnt, saved) =
                        persist_safe_compaction_checkpoint(&app);
                    if !saved {
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Nothing to compact yet (empty session).",
                                theme.muted("·")
                            ),
                        )?;
                        continue;
                    }
                    last_used_tokens = after_tok;
                    dock.commit_above(
                        &mut stdout,
                        &format!(
                            "  {} Compacted context: {} -> {} est tokens ({} observations masked · {} Tape UIDs preserved · checkpoint saved)",
                            theme.ok("✓"),
                            before_tok,
                            after_tok,
                            masked,
                            uid_cnt
                        ),
                    )?;
                }
                "/auto-refine" => {
                    handle_auto_refine_tui(&app, &mut stdout, &mut dock, &theme, args)?;
                }
                "/refine" => {
                    handle_refine_tui(
                        &app,
                        &mut stdout,
                        &mut dock,
                        &theme,
                        &mut output_ledger,
                        args,
                    )?;
                }
                "/rollback" => {
                    handle_rollback_tui(
                        &app,
                        &mut stdout,
                        &mut dock,
                        &theme,
                        &mut output_ledger,
                        args,
                    )?;
                }
                "/subagents" => {
                    let list = app.services.subagents.list().await;
                    let inbox = app.services.subagents.drain_coalesced_inbox().await;
                    if list.is_empty() && inbox.is_none() {
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} No active subagents or pending inbox messages.",
                                theme.muted("·")
                            ),
                        )?;
                    } else {
                        let mut out =
                            format!("\n  {}\n", theme.bold("Subagents & Coalesced Inbox"));
                        for sa in &list {
                            out.push_str(&format!(
                                "  · {} [{:?}] {}\n",
                                theme.accent(&sa.subagent_id),
                                sa.state,
                                theme.muted(&sa.role)
                            ));
                        }
                        if let Some(msg) = inbox {
                            out.push_str(&format!(
                                "  {} inbox: {}\n",
                                theme.ok("✓"),
                                truncate_to_width(&msg, 72)
                            ));
                        }
                        dock.commit_above(&mut stdout, &out)?;
                    }
                }
                "/goal" => {
                    kickoff_turn =
                        handle_goal_tui(&app, &mut stdout, &mut dock, &theme, args, true)?;
                    chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                }
                "/swarm" => {
                    kickoff_turn = handle_swarm_tui(
                        &app,
                        &mut stdout,
                        &mut dock,
                        &mut theme,
                        &mut output_ledger,
                        &mut last_diff_text,
                        width,
                        args,
                    )
                    .await?;
                    chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                }
                "/reload" => {
                    let reloaded = load_config(&LoadOptions {
                        profile: Some(app.config.profile.name.clone()),
                        workspace: Some(app.workspace.clone()),
                        include_user_global: true,
                        ..Default::default()
                    });
                    app.set_active_provider(reloaded.config.provider.clone());
                    theme = ResolvedTheme::resolve_detected(&reloaded.config.tui.theme);
                    active_leader_key = reloaded.config.tui.leader_key.clone();
                    keybinds = KeybindRouter::with_defaults(&active_leader_key);
                    for (chord, act) in &reloaded.config.tui.keybinds {
                        keybinds.bind(chord, act);
                    }
                    pending_chord_prefix = None;
                    workspace_files = scan_workspace_files_for_completion(&app.workspace, 1200);
                    last_file_scan = Instant::now();
                    chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                    dock.commit_above(
                        &mut stdout,
                        &format!(
                            "  {} Reloaded config · provider={} / {} · theme={} · leader={}",
                            theme.ok("✓"),
                            reloaded.config.provider.name,
                            reloaded.config.provider.model,
                            theme.name,
                            active_leader_key
                        ),
                    )?;
                    for diag in &reloaded.diagnostics {
                        dock.commit_above(
                            &mut stdout,
                            &format!("  {} {}", theme.warn("!"), diag.format_line()),
                        )?;
                    }
                }
                "/daemon" => {
                    if let Some(d) = &active_daemon {
                        let tok = d.state.issue_pairing_token(None).await;
                        let pair_url = format!("{}/#pair={tok}", d.http_url());
                        let link = osc8_hyperlink(&pair_url, &pair_url);
                        dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Daemon running: {link}\n  {} WebSocket: {}\n  {} Pairing token: {}",
                                theme.ok("●"),
                                theme.muted("·"),
                                d.ws_url(),
                                theme.muted("·"),
                                theme.bold(&tok)
                            ),
                        )?;
                    } else {
                        match app.start_remote_daemon().await {
                            Ok(d) => {
                                let tok = d.state.issue_pairing_token(None).await;
                                let pair_url = format!("{}/#pair={tok}", d.http_url());
                                let link = osc8_hyperlink(&pair_url, &pair_url);
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} Started E2EE v2 daemon\n  {} Web/Mobile Console: {link}\n  {} WebSocket         : {}\n  {} Pairing token     : {}",
                                        theme.ok("●"),
                                        theme.muted("·"),
                                        theme.muted("·"),
                                        d.ws_url(),
                                        theme.muted("·"),
                                        theme.bold(&tok)
                                    ),
                                )?;
                                active_daemon = Some(d);
                            }
                            Err(e) => dock.commit_above(
                                &mut stdout,
                                &format!("  {} Failed starting daemon: {e}", theme.error("✗")),
                            )?,
                        }
                    }
                }
                other => {
                    let cmd_tok = other.trim_start_matches('/');
                    let msg = if let Some(sug) =
                        find_slash_command_suggestion(cmd_tok, &slash_commands)
                    {
                        format!(
                            "  {} Unknown command '{line}'. Did you mean '/{sug}'?",
                            theme.warn("!")
                        )
                    } else {
                        format!(
                            "  {} Unknown command '{line}'. Type / to browse available commands.",
                            theme.warn("!")
                        )
                    };
                    dock.commit_above(&mut stdout, &msg)?;
                }
            }
            if kickoff_turn.is_none() {
                continue;
            }
        }
        if kickoff_turn.is_none() && line == "/" {
            toast = Some((
                "Type a command after / (or /help)".into(),
                Instant::now() + Duration::from_secs(2),
            ));
            continue;
        }

        let live_prov_cfg = app.current_provider();
        if !provider_is_ready(&live_prov_cfg) {
            if kickoff_turn.is_some() {
                dock.commit_above(
                    &mut stdout,
                    &format!(
                        "  {} State saved, but no provider is connected yet. Run {} to connect Antigravity/Codex/Kimi/OpenCode subscriptions, OpenRouter PKCE, or an API key, then run {} or send a prompt.",
                        theme.warn("!"),
                        theme.accent("/login"),
                        theme.accent("/goal resume")
                    ),
                )?;
            } else {
                // P0-4 Fix: NEVER discard the user's typed draft when unconfigured!
                composer.set_text(line);
                dock.commit_above(
                    &mut stdout,
                    &format!(
                        "  {} No provider connected yet (draft preserved below). Run {} to use Antigravity/Codex/Kimi/OpenCode subscriptions, OpenRouter PKCE, or an API key.",
                        theme.warn("!"),
                        theme.accent("/login")
                    ),
                )?;
            }
            continue;
        }

        let is_kickoff = kickoff_turn.is_some();
        let (card_display, augmented_prompt, attached_files, card_badge, goal_owned) =
            if let Some(kickoff) = kickoff_turn {
                let (expanded, files) = app
                    .expand_prompt_mentions_with_meta(&kickoff.model_prompt)
                    .await;
                let badge = kickoff.badge.or_else(|| match files.len() {
                    0 => None,
                    1 => Some("@1 file".to_string()),
                    n => Some(format!("@{n} files")),
                });
                let goal_opt = kickoff.goal_override.or_else(|| {
                    read_goal_record(&app)
                        .filter(|r| r.status == GoalStatus::Active)
                        .map(|r| r.objective)
                });
                (kickoff.display_text, expanded, files, badge, goal_opt)
            } else {
                // Single canonical `@file` / `$skill` / `#anchor` expansion (banners always match payload 100%!)
                let (expanded, files) = app.expand_prompt_mentions_with_meta(line).await;
                let badge = match files.len() {
                    0 => None,
                    1 => Some("@1 file".to_string()),
                    n => Some(format!("@{n} files")),
                };
                let goal_opt = read_goal_record(&app)
                    .filter(|r| r.status == GoalStatus::Active)
                    .map(|r| r.objective);
                (line.to_string(), expanded, files, badge, goal_opt)
            };
        commit_user_prompt_card(
            &mut UserCardCtx {
                stdout: &mut stdout,
                dock: &mut dock,
                theme: &theme,
                output_ledger: &mut output_ledger,
                user_turn_count: &mut user_turn_count,
            },
            &card_display,
            width,
            card_badge.as_deref(),
        )?;
        for (path, lines_n) in &attached_files {
            dock.commit_above(
                &mut stdout,
                &format!(
                    "  {} {}",
                    theme.accent("📎"),
                    theme.muted(&format!("attached {path} ({lines_n} lines)"))
                ),
            )?;
        }

        let provider: Arc<dyn LlmProvider> = match app.build_provider_for_workspace(&live_prov_cfg)
        {
            Ok(p) => p,
            Err(e) => {
                if !is_kickoff {
                    composer.set_text(line);
                }
                dock.commit_above(
                    &mut stdout,
                    &format!(
                        "  {} Provider error: {e} ({}; run /login to fix)",
                        theme.error("✗"),
                        if is_kickoff {
                            "state saved"
                        } else {
                            "draft preserved"
                        }
                    ),
                )?;
                continue;
            }
        };

        let _ = write!(
            stdout,
            "{}{}",
            osc9_4_progress(3, 0),
            osc7501_program_status("working", None, None, "arah-agent", Some("Running turn"))
        );
        let _ = stdout.flush();

        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
        let stream_sink: StreamSink = Arc::new(move |ev: StreamEvent| {
            let _ = ev_tx.send(ev);
        });
        app.sync_stream_sinks(Some(Arc::clone(&stream_sink)));
        let _stream_sink_guard = StreamSinkGuard {
            app: Arc::clone(&app),
        };
        let (abort_tx, abort_rx) = watch::channel(false);
        let live_steer = Arc::new(Mutex::new(VecDeque::<String>::new()));
        let live_follow = Arc::new(Mutex::new(VecDeque::<String>::new()));
        let app_turn = Arc::clone(&app);
        let steer_c = Arc::clone(&live_steer);
        let follow_c = Arc::clone(&live_follow);
        let handle = tokio::spawn(async move {
            app_turn
                .run_prompt_streaming_full(
                    &augmented_prompt,
                    goal_owned.as_deref(),
                    Some(provider),
                    Some(stream_sink),
                    Some(abort_rx),
                    Some((steer_c, follow_c)),
                )
                .await
        });

        let started = Instant::now();
        let mut stream_state = StreamTurnState::default();
        let mut pending_commit = String::new();
        let mut cancel_requested = false;
        let mut cancelled = false;
        let mut abort_for_cmd = false;
        let mut force_aborted = false;
        let (mut w, mut term_rows) = terminal_size_clamped();

        let turn_res = 'stream_loop: loop {
            if term_stop.load(Ordering::SeqCst) {
                pending_post_turn_cmd = None;
                let _ = abort_tx.send(true);
                handle.abort();
                cancelled = true;
                force_aborted = true;
                break handle.await;
            }
            if let Some((_, exp)) = &toast
                && Instant::now() >= *exp
            {
                toast = None;
            }
            while let Ok(ev) = ev_rx.try_recv() {
                process_stream_event(
                    ev,
                    &mut stream_state,
                    &mut StreamRenderCtx {
                        pending_commit: &mut pending_commit,
                        theme: &theme,
                        detail_level,
                        width: w,
                        output_ledger: &mut output_ledger,
                        last_diff_text: &mut last_diff_text,
                        goal_store: Some(&app.goal_store),
                        swarm: Some(&app.swarm),
                    },
                );
            }
            if let Some(ct) = stream_state.last_compacted_tokens.take() {
                last_used_tokens = ct;
            }
            if handle.is_finished() {
                break handle.await;
            }

            let spin_idx = (started.elapsed().as_millis() / 100) as usize;
            let sp = BRAILLE_SPINNER[spin_idx % BRAILLE_SPINNER.len()];
            let secs = started.elapsed().as_secs_f32();
            let steer_n = live_steer.lock().map(|q| q.len()).unwrap_or(0);
            let follow_n = live_follow.lock().map(|q| q.len()).unwrap_or(0);
            let queue_tag = match (steer_n, follow_n) {
                (0, 0) => String::new(),
                (s, 0) => format!(" · {s} steer queued"),
                (0, f) => format!(" · {f} follow-up queued"),
                (s, f) => format!(" · {s} steer · {f} queued"),
            };
            let auto_refine_on = app.auto_refine_enabled();
            let refine_tag = if auto_refine_on {
                " · auto-refine:on"
            } else {
                ""
            };
            let status_detail = if cancel_requested {
                if abort_for_cmd {
                    format!(
                        "Stopping turn for queued command… · {secs:.1}s (repeat /quit or Ctrl+C to force stop)"
                    )
                } else {
                    format!("Cancelling cleanly… · {secs:.1}s (Ctrl+C again to force stop)")
                }
            } else if let Some((tname, targs)) = &stream_state.active_tool {
                if targs.is_empty() {
                    format!("Running {tname} · {secs:.1}s{queue_tag}{refine_tag}")
                } else {
                    format!(
                        "Running {tname} {} · {secs:.1}s{queue_tag}{refine_tag}",
                        truncate_to_width(targs, 32)
                    )
                }
            } else if !stream_state.thinking_buf.is_empty() && stream_state.live_line_buf.is_empty()
            {
                format!(
                    "Thinking ({} chars) · {secs:.1}s{queue_tag}{refine_tag}",
                    stream_state.thinking_buf.chars().count(),
                )
            } else {
                format!("Working · {secs:.1}s{queue_tag}{refine_tag}")
            };

            let mut stream_banners = vec![DockBanner {
                group: BannerGroup::Environment,
                tone: if cancel_requested {
                    SemanticTone::Warn
                } else {
                    SemanticTone::Accent
                },
                badge: if cancel_requested {
                    "STOP".into()
                } else {
                    sp.to_string()
                },
                text: status_detail,
            }];
            if let Some(prefix) = &pending_chord_prefix {
                stream_banners.push(DockBanner {
                    group: BannerGroup::Environment,
                    tone: SemanticTone::Accent,
                    badge: "CHORD".into(),
                    text: format!(
                        "{prefix}> … (i inspector · t tape · c compact · Shift+R reload · q quit · Esc cancel)"
                    ),
                });
            }
            if let Some((sub_line, has_blocks)) = stream_state.active_subagent_banner() {
                stream_banners.push(DockBanner {
                    group: BannerGroup::Environment,
                    tone: if has_blocks {
                        SemanticTone::Warn
                    } else {
                        SemanticTone::Accent
                    },
                    badge: if has_blocks {
                        "SUB !".into()
                    } else {
                        "SUB".into()
                    },
                    text: sub_line,
                });
            }
            if let Some(sw_line) = &stream_state.swarm_banner {
                stream_banners.push(DockBanner {
                    group: BannerGroup::Environment,
                    tone: SemanticTone::Warn,
                    badge: "SWARM".into(),
                    text: sw_line.clone(),
                });
            }
            if let Some(g_line) = &stream_state.goal_banner {
                stream_banners.push(DockBanner {
                    group: BannerGroup::Environment,
                    tone: SemanticTone::Accent,
                    badge: "GOAL".into(),
                    text: g_line.clone(),
                });
            }
            let live_preview = stream_state
                .live_line_buf
                .replace(AUTO_REFINE_OK_MARKER, "");
            let live_preview_trimmed = live_preview.trim();
            if stream_banners.len() < 3
                && !live_preview_trimmed.is_empty()
                && !AUTO_REFINE_OK_MARKER.starts_with(live_preview_trimmed)
            {
                stream_banners.push(DockBanner {
                    group: BannerGroup::Environment,
                    tone: SemanticTone::Muted,
                    badge: String::new(),
                    text: truncate_to_width(live_preview_trimmed, w.saturating_sub(6)),
                });
            }
            if let Some((t_msg, _)) = &toast {
                stream_banners.push(DockBanner {
                    group: BannerGroup::Attention,
                    tone: SemanticTone::Accent,
                    badge: String::new(),
                    text: t_msg.clone(),
                });
            }

            let mut text_w = w.saturating_sub(4).max(1);
            let wrapped = composer.wrapped_lines(text_w);
            let (cv_row, cv_col) = composer.cursor_visual_position(text_w);
            let max_dock_rows = term_rows.saturating_sub(1).max(4);
            let max_comp_rows = max_dock_rows.saturating_sub(4).clamp(1, 8);
            let vis_comp = if composer.is_empty() {
                1
            } else {
                wrapped.len().max(1).min(max_comp_rows)
            };
            let fixed_rows = 3 + vis_comp + stream_banners.len().min(3);
            let popup_cap = max_dock_rows
                .saturating_sub(fixed_rows)
                .saturating_sub(1)
                .clamp(1, 6);
            popup.set_max_visible(popup_cap);
            let popup_lines = popup.render_lines_fused(w, &theme, true);
            let ghost = if !popup.is_open() && composer.cursor_char() == composer.char_len() {
                ghost_arg_hint(composer.text(), &slash_commands)
            } else {
                None
            };

            let mut s_footer_left = vec![FooterSegment::new(
                app.config.profile.name.clone(),
                SemanticTone::Muted,
                2,
            )];
            if chrome.provider_ready {
                let eff = if chrome.provider.reasoning_effort.is_empty() {
                    String::new()
                } else {
                    format!(":{}", chrome.provider.reasoning_effort)
                };
                s_footer_left.push(FooterSegment::new(
                    format!("{} / {}{eff}", chrome.provider.name, chrome.provider.model),
                    SemanticTone::Muted,
                    0,
                ));
            }
            if auto_refine_on {
                s_footer_left.push(FooterSegment::new("auto-refine:on", SemanticTone::Ok, 1));
            }
            if composer.stash_count() > 0 {
                s_footer_left.push(FooterSegment::new(
                    format!("{} stash", composer.stash_count()),
                    SemanticTone::Dim,
                    4,
                ));
            }
            if stream_state.swarm_banner.is_some() || chrome.active_swarm {
                s_footer_left.push(FooterSegment::new("swarm:active", SemanticTone::Warn, 2));
            }
            if let Some(ref rec) = chrome.goal_record
                && rec.status == GoalStatus::Active
            {
                s_footer_left.push(FooterSegment::new(
                    format!(
                        "goal {}/{}:{}",
                        rec.rounds_used,
                        rec.max_rounds,
                        truncate_to_width(&rec.objective, 16)
                    ),
                    SemanticTone::Accent,
                    3,
                ));
            }
            let stream_newline_key = if kitty_on { "Shift+Enter" } else { "Ctrl+J" };
            let s_ctx_window = app.active_context_window();
            let s_ctx_seg = if last_used_tokens > 0 {
                format!(
                    "{}/{}",
                    format_tokens_compact(last_used_tokens),
                    format_tokens_compact(s_ctx_window)
                )
            } else {
                format!("ctx:{}", format_tokens_compact(s_ctx_window))
            };
            let s_footer_right = vec![
                FooterSegment::new(s_ctx_seg, SemanticTone::Dim, 3),
                FooterSegment::new(
                    format!(
                        "Enter steer · Alt+Enter queue · {stream_newline_key} newline · Esc cancel"
                    ),
                    SemanticTone::Dim,
                    2,
                ),
                FooterSegment::new(
                    format!("Ctrl+O inspect · Alt+O:{}", detail_level.label()),
                    SemanticTone::Dim,
                    1,
                ),
            ];
            let s_placeholder =
                "Type to steer live · / commands · @ files · $ skills · Alt+Enter queue";
            let s_frame = build_composer_dock_frame_rich(
                w,
                term_rows,
                &theme,
                &wrapped,
                cv_row,
                cv_col,
                composer.is_empty(),
                s_placeholder,
                ghost.as_deref(),
                &popup_lines,
                &stream_banners,
                &s_footer_left,
                &s_footer_right,
            );
            if !pending_commit.is_empty() {
                dock.commit_above_and_paint(&mut stdout, &pending_commit, &s_frame)?;
                pending_commit.clear();
            } else {
                dock.paint(&mut stdout, &s_frame)?;
            }

            if !event::poll(Duration::from_millis(30))? {
                continue;
            }
            let first_ev = event::read()?;
            let mut batch = vec![first_ev];
            while batch.len() < 256 && event::poll(Duration::ZERO)? {
                batch.push(event::read()?);
            }

            if let Some(pasted) = extract_burst_paste(&batch) {
                composer.handle_paste(&pasted);
                popup.update(
                    composer.text(),
                    composer.cursor_char(),
                    &slash_commands,
                    &tool_tuples,
                    &vfs_schemes,
                    &workspace_files,
                );
                continue;
            }

            for ev in batch {
                match ev {
                    Event::Key(k)
                        if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat =>
                    {
                        // Ghostty chord KeybindRouter check during streaming
                        if let Some(tok) = key_event_to_chord_token(k.code, k.modifiers)
                            && (pending_chord_prefix.is_some()
                                || tok == active_leader_key.trim().to_ascii_lowercase()
                                || keybinds.has_binding_starting_with(&tok))
                        {
                            if k.code == KeyCode::Esc {
                                let _ = keybinds.feed("__cancel__", |_| false);
                                pending_chord_prefix = None;
                                continue;
                            }
                            match keybinds.feed(&tok, |_| true) {
                                KeyDispatch::PendingChord { prefix } => {
                                    pending_chord_prefix = Some(prefix);
                                    continue;
                                }
                                KeyDispatch::Triggered {
                                    actions,
                                    consume_input,
                                } => {
                                    pending_chord_prefix = None;
                                    let mut triggered_abort = false;
                                    for act in actions {
                                        let chord_cmd: Option<&str> = match act.as_str() {
                                            "quit" => Some("/quit"),
                                            "toggle_inspector" => Some("/verify"),
                                            "show_tape_graph" => Some("/vfs tape://list"),
                                            "show_remote_status" => Some("/doctor"),
                                            "compact_context" => Some("/compact"),
                                            "reload_config" => Some("/reload"),
                                            "save_state" => {
                                                toast = Some((
                                                    "Session & SQLite WAL state synced.".into(),
                                                    Instant::now() + Duration::from_secs(2),
                                                ));
                                                None
                                            }
                                            _ => None,
                                        };
                                        if let Some(cmd_str) = chord_cmd {
                                            let mut sctx = StreamingSlashCtx {
                                                app: &app,
                                                stdout: &mut stdout,
                                                dock: &mut dock,
                                                theme: &mut theme,
                                                chrome: &mut chrome,
                                                output_ledger: &mut output_ledger,
                                                last_assistant_response: &last_assistant_response,
                                                last_diff_text: &mut last_diff_text,
                                                slash_commands: &slash_commands,
                                                tool_specs_len: tool_specs.len(),
                                                guard_ids: &guard_ids,
                                                vfs_schemes: &vfs_schemes,
                                                active_leader_key: &active_leader_key,
                                                keybinds: &keybinds,
                                                newline_hint,
                                                width: w,
                                            };
                                            if matches!(
                                                route_streaming_slash_cmd(
                                                    cmd_str,
                                                    None,
                                                    &mut popup,
                                                    &mut pending_post_turn_cmd,
                                                    &mut toast,
                                                    &mut sctx,
                                                )
                                                .await?,
                                                StreamingSlashOutcome::AbortTurn
                                            ) {
                                                abort_for_cmd = true;
                                                cancelled = true;
                                                if cancel_requested {
                                                    handle.abort();
                                                    force_aborted = true;
                                                    break 'stream_loop handle.await;
                                                }
                                                let _ = abort_tx.send(true);
                                                cancel_requested = true;
                                                triggered_abort = true;
                                                break;
                                            }
                                        }
                                    }
                                    if triggered_abort {
                                        break;
                                    }
                                    if consume_input {
                                        continue;
                                    }
                                }
                                KeyDispatch::Ignored => {
                                    pending_chord_prefix = None;
                                }
                            }
                        }

                        match (k.code, k.modifiers) {
                            (KeyCode::Char('o'), KeyModifiers::CONTROL) => {
                                if output_ledger.is_empty() {
                                    toast = Some((
                                        format!(
                                            "No tool outputs or traces to inspect yet · Detail view: {} (Alt+O)",
                                            detail_level.label()
                                        ),
                                        Instant::now() + Duration::from_secs(3),
                                    ));
                                } else {
                                    let mut deferred_events = Vec::new();
                                    run_output_inspector_overlay(
                                        &mut InspectorOverlayIo {
                                            writer: &mut stdout,
                                            dock: &mut dock,
                                            theme: &theme,
                                            detail_level: &mut detail_level,
                                            term_stop: &term_stop,
                                        },
                                        &output_ledger,
                                        &mut inspector,
                                        Some(&mut ev_rx),
                                        &mut deferred_events,
                                    )?;
                                    (w, term_rows) = terminal_size_clamped();
                                    for dev in deferred_events {
                                        process_stream_event(
                                            dev,
                                            &mut stream_state,
                                            &mut StreamRenderCtx {
                                                pending_commit: &mut pending_commit,
                                                theme: &theme,
                                                detail_level,
                                                width: w,
                                                output_ledger: &mut output_ledger,
                                                last_diff_text: &mut last_diff_text,
                                                goal_store: Some(&app.goal_store),
                                                swarm: Some(&app.swarm),
                                            },
                                        );
                                    }
                                    break;
                                }
                            }
                            (KeyCode::Char('o'), KeyModifiers::ALT)
                            | (KeyCode::Char('ø'), KeyModifiers::NONE)
                            | (KeyCode::Char('ø'), KeyModifiers::ALT) => {
                                detail_level = detail_level.next();
                                toast = Some((
                                    format!(
                                        "Detail view: {} (Alt+O to cycle)",
                                        detail_level.label()
                                    ),
                                    Instant::now() + Duration::from_secs(2),
                                ));
                            }
                            (KeyCode::Char('m'), KeyModifiers::CONTROL)
                            | (KeyCode::Char('m'), KeyModifiers::ALT) => {
                                let mut sctx = StreamingSlashCtx {
                                    app: &app,
                                    stdout: &mut stdout,
                                    dock: &mut dock,
                                    theme: &mut theme,
                                    chrome: &mut chrome,
                                    output_ledger: &mut output_ledger,
                                    last_assistant_response: &last_assistant_response,
                                    last_diff_text: &mut last_diff_text,
                                    slash_commands: &slash_commands,
                                    tool_specs_len: tool_specs.len(),
                                    guard_ids: &guard_ids,
                                    vfs_schemes: &vfs_schemes,
                                    active_leader_key: &active_leader_key,
                                    keybinds: &keybinds,
                                    newline_hint,
                                    width: w,
                                };
                                let _ = route_streaming_slash_cmd(
                                    "/model",
                                    None,
                                    &mut popup,
                                    &mut pending_post_turn_cmd,
                                    &mut toast,
                                    &mut sctx,
                                )
                                .await?;
                            }
                            (KeyCode::Char('l'), KeyModifiers::CONTROL) => {
                                dock.clear(&mut stdout)?;
                                toast = Some((
                                    "Dock refreshed · finish or cancel the active turn to clear viewport"
                                        .into(),
                                    Instant::now() + Duration::from_secs(2),
                                ));
                            }
                            (KeyCode::BackTab, _) => {
                                let mut p = app.current_provider();
                                let next = cycle_effort_level(&p.reasoning_effort);
                                p.reasoning_effort = if next == "off" {
                                    String::new()
                                } else {
                                    next.to_string()
                                };
                                app.set_active_provider(p.clone());
                                let _ = persist_provider_config(&p);
                                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                                toast = Some((
                                    format!("Reasoning effort: {next} (Shift+Tab to cycle)"),
                                    Instant::now() + Duration::from_secs(2),
                                ));
                            }
                            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                                if let Some(stashed) = composer.toggle_stash() {
                                    if stashed {
                                        popup.close();
                                    } else {
                                        popup.update(
                                            composer.text(),
                                            composer.cursor_char(),
                                            &slash_commands,
                                            &tool_tuples,
                                            &vfs_schemes,
                                            &workspace_files,
                                        );
                                    }
                                    toast = Some((
                                        if stashed {
                                            format!(
                                                "Draft stashed ({} in stash · Ctrl+S to pop)",
                                                composer.stash_count()
                                            )
                                        } else {
                                            "Restored stashed draft".into()
                                        },
                                        Instant::now() + Duration::from_secs(2),
                                    ));
                                }
                            }
                            (KeyCode::Char('z'), KeyModifiers::CONTROL)
                            | (KeyCode::Char('_'), KeyModifiers::CONTROL) => {
                                if composer.undo() {
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            (KeyCode::Char('y'), KeyModifiers::CONTROL) => {
                                if composer.yank() {
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            // 3-stage Esc cascade: dismiss popup -> clear draft -> cancel turn
                            (KeyCode::Esc, _) => {
                                if popup.is_open() {
                                    popup.dismiss(composer.text());
                                } else if !composer.is_empty() {
                                    composer.clear();
                                } else {
                                    if !abort_for_cmd
                                        && let Some(discarded) = pending_post_turn_cmd.take()
                                    {
                                        dock.commit_above(
                                            &mut stdout,
                                            &format!(
                                                "  {} Discarded queued command '{discarded}'.",
                                                theme.muted("·")
                                            ),
                                        )?;
                                    }
                                    if !cancel_requested {
                                        let _ = abort_tx.send(true);
                                        cancel_requested = true;
                                        cancelled = true;
                                    } else {
                                        handle.abort();
                                        cancelled = true;
                                        force_aborted = true;
                                        break 'stream_loop handle.await;
                                    }
                                }
                            }
                            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                if !abort_for_cmd
                                    && let Some(discarded) = pending_post_turn_cmd.take()
                                {
                                    dock.commit_above(
                                        &mut stdout,
                                        &format!(
                                            "  {} Discarded queued command '{discarded}'.",
                                            theme.muted("·")
                                        ),
                                    )?;
                                }
                                if !cancel_requested {
                                    let _ = abort_tx.send(true);
                                    cancel_requested = true;
                                    cancelled = true;
                                } else {
                                    handle.abort();
                                    cancelled = true;
                                    force_aborted = true;
                                    break 'stream_loop handle.await;
                                }
                            }
                            (KeyCode::PageUp, _) if popup.is_open() => popup.page_up(),
                            (KeyCode::PageDown, _) if popup.is_open() => popup.page_down(),
                            (KeyCode::Up, KeyModifiers::NONE) => {
                                if popup.is_open() {
                                    popup.move_up();
                                } else {
                                    composer.move_up_visual_or_history(text_w);
                                }
                            }
                            (KeyCode::Down, KeyModifiers::NONE) => {
                                if popup.is_open() {
                                    popup.move_down();
                                } else {
                                    composer.move_down_visual_or_history(text_w);
                                }
                            }
                            (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                                if popup.is_open() {
                                    popup.move_up();
                                } else {
                                    composer.history_prev();
                                }
                            }
                            (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                                if popup.is_open() {
                                    popup.move_down();
                                } else {
                                    composer.history_next();
                                }
                            }
                            (KeyCode::Tab, _) => {
                                if popup.is_open()
                                    && let Some(cand) = popup.selected_item().cloned()
                                {
                                    apply_completion(
                                        &mut composer,
                                        &popup.trigger,
                                        &cand.insert_text,
                                    );
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            // Shift+Enter and Ctrl+J ALWAYS insert newline during streaming!
                            (KeyCode::Enter, m) if m.contains(KeyModifiers::SHIFT) => {
                                popup.close();
                                composer.insert_newline();
                            }
                            (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                                popup.close();
                                composer.insert_newline();
                            }
                            // Alt+Enter accepts popup completion first, or queues a follow-up / routes slash commands
                            (KeyCode::Enter, m) if m.contains(KeyModifiers::ALT) => {
                                let mut submit_now = false;
                                if popup.is_open()
                                    && let Some(cand) = popup.selected_item().cloned()
                                {
                                    if popup.exact_query_matches_selected() {
                                        popup.close();
                                        submit_now = true;
                                    } else {
                                        let is_slash_trigger = matches!(
                                            popup.trigger,
                                            Some(CompletionTrigger::SlashCommand { .. })
                                                | Some(CompletionTrigger::SlashArg { .. })
                                        );
                                        apply_completion(
                                            &mut composer,
                                            &popup.trigger,
                                            &cand.insert_text,
                                        );
                                        if is_slash_trigger && cand.execute_immediately {
                                            popup.close();
                                            submit_now = true;
                                        } else {
                                            popup.update(
                                                composer.text(),
                                                composer.cursor_char(),
                                                &slash_commands,
                                                &tool_tuples,
                                                &vfs_schemes,
                                                &workspace_files,
                                            );
                                        }
                                    }
                                } else if !composer.text().trim().is_empty() {
                                    submit_now = true;
                                }

                                if submit_now {
                                    let draft_trimmed = composer.text().trim().to_string();
                                    if is_slash_command_input(&draft_trimmed) {
                                        let mut sctx = StreamingSlashCtx {
                                            app: &app,
                                            stdout: &mut stdout,
                                            dock: &mut dock,
                                            theme: &mut theme,
                                            chrome: &mut chrome,
                                            output_ledger: &mut output_ledger,
                                            last_assistant_response: &last_assistant_response,
                                            last_diff_text: &mut last_diff_text,
                                            slash_commands: &slash_commands,
                                            tool_specs_len: tool_specs.len(),
                                            guard_ids: &guard_ids,
                                            vfs_schemes: &vfs_schemes,
                                            active_leader_key: &active_leader_key,
                                            keybinds: &keybinds,
                                            newline_hint,
                                            width: w,
                                        };
                                        if matches!(
                                            route_streaming_slash_cmd(
                                                &draft_trimmed,
                                                Some(&mut composer),
                                                &mut popup,
                                                &mut pending_post_turn_cmd,
                                                &mut toast,
                                                &mut sctx,
                                            )
                                            .await?,
                                            StreamingSlashOutcome::AbortTurn
                                        ) {
                                            abort_for_cmd = true;
                                            cancelled = true;
                                            if cancel_requested {
                                                handle.abort();
                                                force_aborted = true;
                                                break 'stream_loop handle.await;
                                            }
                                            let _ = abort_tx.send(true);
                                            cancel_requested = true;
                                            break;
                                        }
                                    } else if draft_trimmed == "/" {
                                        toast = Some((
                                            "Type a command after / (or /help)".into(),
                                            Instant::now() + Duration::from_secs(2),
                                        ));
                                    } else if !draft_trimmed.is_empty() {
                                        popup.close();
                                        let raw = composer.submit();
                                        let msg = raw.trim();
                                        if !msg.is_empty() {
                                            let (expanded, attached_files) =
                                                app.expand_prompt_mentions_with_meta(msg).await;
                                            commit_user_prompt_card(
                                                &mut UserCardCtx {
                                                    stdout: &mut stdout,
                                                    dock: &mut dock,
                                                    theme: &theme,
                                                    output_ledger: &mut output_ledger,
                                                    user_turn_count: &mut user_turn_count,
                                                },
                                                msg,
                                                w,
                                                Some("queued"),
                                            )?;
                                            for (path, lines_n) in &attached_files {
                                                dock.commit_above(
                                                    &mut stdout,
                                                    &format!(
                                                        "  {} {}",
                                                        theme.accent("📎"),
                                                        theme.muted(&format!(
                                                            "attached {path} ({lines_n} lines)"
                                                        ))
                                                    ),
                                                )?;
                                            }
                                            if let Ok(mut q) = live_follow.lock() {
                                                q.push_back(expanded);
                                            }
                                        }
                                    }
                                }
                            }
                            // Unmodified Enter: accept popup / route slash command / steer live
                            (KeyCode::Enter, KeyModifiers::NONE) => {
                                let mut submit_now = false;
                                if popup.is_open()
                                    && let Some(cand) = popup.selected_item().cloned()
                                {
                                    if popup.exact_query_matches_selected() {
                                        popup.close();
                                        submit_now = true;
                                    } else {
                                        let is_slash_trigger = matches!(
                                            popup.trigger,
                                            Some(CompletionTrigger::SlashCommand { .. })
                                                | Some(CompletionTrigger::SlashArg { .. })
                                        );
                                        apply_completion(
                                            &mut composer,
                                            &popup.trigger,
                                            &cand.insert_text,
                                        );
                                        if is_slash_trigger && cand.execute_immediately {
                                            popup.close();
                                            submit_now = true;
                                        } else {
                                            popup.update(
                                                composer.text(),
                                                composer.cursor_char(),
                                                &slash_commands,
                                                &tool_tuples,
                                                &vfs_schemes,
                                                &workspace_files,
                                            );
                                        }
                                    }
                                } else if composer.has_backslash_before_cursor() {
                                    composer.backspace();
                                    composer.insert_newline();
                                } else if !composer.text().trim().is_empty() {
                                    submit_now = true;
                                }

                                if submit_now {
                                    let draft_trimmed = composer.text().trim().to_string();
                                    if is_slash_command_input(&draft_trimmed) {
                                        let mut sctx = StreamingSlashCtx {
                                            app: &app,
                                            stdout: &mut stdout,
                                            dock: &mut dock,
                                            theme: &mut theme,
                                            chrome: &mut chrome,
                                            output_ledger: &mut output_ledger,
                                            last_assistant_response: &last_assistant_response,
                                            last_diff_text: &mut last_diff_text,
                                            slash_commands: &slash_commands,
                                            tool_specs_len: tool_specs.len(),
                                            guard_ids: &guard_ids,
                                            vfs_schemes: &vfs_schemes,
                                            active_leader_key: &active_leader_key,
                                            keybinds: &keybinds,
                                            newline_hint,
                                            width: w,
                                        };
                                        if matches!(
                                            route_streaming_slash_cmd(
                                                &draft_trimmed,
                                                Some(&mut composer),
                                                &mut popup,
                                                &mut pending_post_turn_cmd,
                                                &mut toast,
                                                &mut sctx,
                                            )
                                            .await?,
                                            StreamingSlashOutcome::AbortTurn
                                        ) {
                                            abort_for_cmd = true;
                                            cancelled = true;
                                            if cancel_requested {
                                                handle.abort();
                                                force_aborted = true;
                                                break 'stream_loop handle.await;
                                            }
                                            let _ = abort_tx.send(true);
                                            cancel_requested = true;
                                            break;
                                        }
                                    } else if draft_trimmed == "/" {
                                        toast = Some((
                                            "Type a command after / (or /help)".into(),
                                            Instant::now() + Duration::from_secs(2),
                                        ));
                                    } else if !draft_trimmed.is_empty() {
                                        popup.close();
                                        let raw = composer.submit();
                                        let msg = raw.trim();
                                        if !msg.is_empty() {
                                            let (expanded, attached_files) =
                                                app.expand_prompt_mentions_with_meta(msg).await;
                                            commit_user_prompt_card(
                                                &mut UserCardCtx {
                                                    stdout: &mut stdout,
                                                    dock: &mut dock,
                                                    theme: &theme,
                                                    output_ledger: &mut output_ledger,
                                                    user_turn_count: &mut user_turn_count,
                                                },
                                                msg,
                                                w,
                                                Some("steered"),
                                            )?;
                                            for (path, lines_n) in &attached_files {
                                                dock.commit_above(
                                                    &mut stdout,
                                                    &format!(
                                                        "  {} {}",
                                                        theme.accent("📎"),
                                                        theme.muted(&format!(
                                                            "attached {path} ({lines_n} lines)"
                                                        ))
                                                    ),
                                                )?;
                                            }
                                            if let Ok(mut q) = live_steer.lock() {
                                                q.push_back(expanded);
                                            }
                                        }
                                    }
                                }
                            }
                            (KeyCode::Backspace, KeyModifiers::ALT)
                            | (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                                composer.delete_word_backward();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Backspace, _) => {
                                composer.backspace();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Delete, _) => {
                                composer.delete_forward();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Left, KeyModifiers::ALT)
                            | (KeyCode::Left, KeyModifiers::CONTROL)
                            | (KeyCode::Char('b'), KeyModifiers::ALT) => {
                                composer.move_word_left();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Right, KeyModifiers::ALT)
                            | (KeyCode::Right, KeyModifiers::CONTROL)
                            | (KeyCode::Char('f'), KeyModifiers::ALT) => {
                                composer.move_word_right();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Left, _) => {
                                composer.move_left();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Right, _) => {
                                composer.move_right();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
                                if popup.is_open() && k.code == KeyCode::Home {
                                    popup.move_home();
                                } else {
                                    composer.move_line_start();
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                                if popup.is_open() && k.code == KeyCode::End {
                                    popup.move_end();
                                } else {
                                    composer.move_line_end();
                                    popup.update(
                                        composer.text(),
                                        composer.cursor_char(),
                                        &slash_commands,
                                        &tool_tuples,
                                        &vfs_schemes,
                                        &workspace_files,
                                    );
                                }
                            }
                            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                                composer.kill_to_line_start();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                                composer.kill_to_line_end();
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            (KeyCode::Char(c), m)
                                if !m.contains(KeyModifiers::CONTROL)
                                    && !m.contains(KeyModifiers::ALT) =>
                            {
                                if c == '@' && last_file_scan.elapsed() > Duration::from_secs(10) {
                                    workspace_files =
                                        scan_workspace_files_for_completion(&app.workspace, 1200);
                                    last_file_scan = Instant::now();
                                }
                                composer.insert_char(c);
                                popup.update(
                                    composer.text(),
                                    composer.cursor_char(),
                                    &slash_commands,
                                    &tool_tuples,
                                    &vfs_schemes,
                                    &workspace_files,
                                );
                            }
                            _ => {}
                        }
                    }
                    Event::Paste(raw) => {
                        composer.handle_paste(&raw);
                        popup.update(
                            composer.text(),
                            composer.cursor_char(),
                            &slash_commands,
                            &tool_tuples,
                            &vfs_schemes,
                            &workspace_files,
                        );
                    }
                    Event::Resize(nw, nh) => {
                        dock.handle_resize(nw as usize);
                        w = (nw as usize).max(20);
                        term_rows = (nh as usize).max(6);
                        text_w = w.saturating_sub(4).max(1);
                    }
                    _ => {}
                }
            }
        };

        drop(_stream_sink_guard);
        pending_chord_prefix = None;

        // Final drain of any trailing StreamEvents (e.g. post-turn AutoRefine cards)
        let (w, _) = terminal_size_clamped();
        {
            let mut final_ctx = StreamRenderCtx {
                pending_commit: &mut pending_commit,
                theme: &theme,
                detail_level,
                width: w,
                output_ledger: &mut output_ledger,
                last_diff_text: &mut last_diff_text,
                goal_store: Some(&app.goal_store),
                swarm: Some(&app.swarm),
            };
            while let Ok(ev) = ev_rx.try_recv() {
                process_stream_event(ev, &mut stream_state, &mut final_ctx);
            }
            if let Some(ct) = stream_state.last_compacted_tokens.take() {
                last_used_tokens = ct;
            }
            // Flush any remaining buffered stream block/table/line FIRST, then any trailing
            // thinking buffer, so reasoning NEVER splits or interleaves inside the final answer!
            if !cancelled {
                flush_markdown_buffers(&mut stream_state, &mut final_ctx);
                flush_thinking_buf(&mut stream_state, &mut final_ctx, true);
            } else {
                flush_thinking_buf(&mut stream_state, &mut final_ctx, false);
            }
        }
        stream_state.thinking_buf.clear();
        if !pending_commit.is_empty() {
            dock.commit_above(&mut stdout, &pending_commit)?;
            pending_commit.clear();
        }

        // Keep any in-progress draft popup seamlessly alive when returning to idle mode!
        if !composer.is_empty() {
            popup.update(
                composer.text(),
                composer.cursor_char(),
                &slash_commands,
                &tool_tuples,
                &vfs_schemes,
                &workspace_files,
            );
        }
        dock.clear(&mut stdout)?;

        if cancelled {
            let _ = write!(
                stdout,
                "{}{}",
                osc9_4_progress(0, 0),
                osc7501_program_status("idle", None, None, "arah-agent", None)
            );
            let _ = stdout.flush();
            if !abort_for_cmd {
                if let Some(discarded) = pending_post_turn_cmd.take() {
                    dock.commit_above(
                        &mut stdout,
                        &format!(
                            "  {} Discarded queued command '{discarded}'.",
                            theme.muted("·")
                        ),
                    )?;
                }
                let cancel_msg = if force_aborted {
                    "Generation force-stopped."
                } else {
                    "Generation cancelled cleanly."
                };
                dock.commit_above(&mut stdout, &format!("  {} {cancel_msg}", theme.warn("!")))?;
            } else if force_aborted {
                dock.commit_above(
                    &mut stdout,
                    &format!("  {} Force-stopped turn to exit.", theme.warn("!")),
                )?;
            }
            chrome = ChromeSnapshot::capture(&app, guard_ids.len());
            continue;
        }

        match turn_res {
            Ok(Ok(out)) => {
                let _ = write!(
                    stdout,
                    "{}{}",
                    osc9_4_progress(0, 0),
                    osc7501_program_status("done", None, None, "arah-agent", Some("Turn complete"))
                );
                let _ = stdout.flush();
                if !out.final_response.trim().is_empty() {
                    last_assistant_response = out.final_response.clone();
                }

                // Show any tool cards/diffs that didn't already commit live
                for tr in &out.tool_results {
                    let diff_opt = tr
                        .output
                        .get("diff")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    if let Some(ref d) = diff_opt {
                        last_diff_text = d.clone();
                    }
                    if stream_state.committed_tool_cards == 0 {
                        let output_body = format_tool_output_for_display(
                            &tr.name,
                            &tr.output,
                            tr.error.as_deref(),
                        );
                        let line_count = output_body.lines().count();
                        let ledger_body = match &diff_opt {
                            Some(d)
                                if !d.trim().is_empty() && !output_body.contains(d.as_str()) =>
                            {
                                format!("{d}\n\n── tool output ──\n{output_body}")
                            }
                            _ => output_body.clone(),
                        };
                        output_ledger.push(
                            InspectableKind::Tool,
                            tr.name.clone(),
                            String::new(),
                            format!(
                                "{} · {} · {line_count} lines",
                                if tr.ok { "ok" } else { "failed" },
                                format_duration_compact(tr.elapsed_ms)
                            ),
                            ledger_body,
                            current_hhmm(),
                        );
                        let mut card = render_tool_card_compressed(
                            &theme,
                            &ToolCardData {
                                name: &tr.name,
                                ok: tr.ok,
                                elapsed_ms: tr.elapsed_ms,
                                args_preview: None,
                                output_text: Some(&output_body),
                                total_lines: line_count,
                                diff: diff_opt.as_deref(),
                                detail: detail_level,
                            },
                            w,
                        );
                        if let Some(guard) = tr.blocked_by.as_deref() {
                            card.push_str(&format!(
                                "  {} Guard blocked: {}\n",
                                theme.warn("⊘"),
                                theme.warn(guard)
                            ));
                        }
                        dock.commit_above(&mut stdout, &card)?;
                    } else if stream_state.committed_inline_diffs == 0
                        && let Some(ref diff) = diff_opt
                    {
                        let p = tr
                            .output
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or("file");
                        dock.commit_above(&mut stdout, &render_unified_diff(&theme, p, diff, w))?;
                    }
                }
                if !stream_state.committed_any_stream_lines && !out.final_response.trim().is_empty()
                {
                    let rendered = render_markdown(&theme, &out.final_response, w);
                    dock.commit_above(&mut stdout, &rendered)?;
                }
                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                if !out.tool_results.is_empty()
                    || out.usage.input_tokens > 0
                    || out.final_context_tokens > 0
                {
                    last_used_tokens = if out.final_context_tokens > 0 {
                        out.final_context_tokens
                    } else {
                        out.usage.input_tokens as usize
                    };
                    let ctx_window = app.active_context_window();
                    let cost_str = if out.usage.estimated_cost_usd > 0.0 {
                        format!(" · ${:.4}", out.usage.estimated_cost_usd)
                    } else {
                        String::new()
                    };
                    last_tokens_label = format!(
                        "{}in/{}out{cost_str}",
                        format_tokens_compact(out.usage.input_tokens as usize),
                        format_tokens_compact(out.usage.output_tokens as usize),
                    );
                    let meta = format!(
                        "  {}\n",
                        theme.dim(&format!(
                            "{} tool(s) · {} turn(s) · ctx:{}/{} · in:{} out:{} cache:{}{cost_str}",
                            out.tool_results.len(),
                            out.turns_executed,
                            format_tokens_compact(last_used_tokens),
                            format_tokens_compact(ctx_window),
                            format_tokens_compact(out.usage.input_tokens as usize),
                            format_tokens_compact(out.usage.output_tokens as usize),
                            format_tokens_compact(out.usage.cache_read_tokens as usize),
                        ))
                    );
                    dock.commit_above(&mut stdout, &meta)?;
                }
            }
            Ok(Err(e)) => {
                let _ = write!(
                    stdout,
                    "{}{}",
                    osc9_4_progress(2, 0),
                    osc7501_program_status("error", None, None, "arah-agent", Some("Turn failed"))
                );
                let _ = stdout.flush();
                dock.commit_above(
                    &mut stdout,
                    &format!("  {} Turn error: {e}", theme.error("✗")),
                )?;
            }
            Err(e) => {
                let _ = write!(stdout, "{}", osc9_4_progress(0, 0));
                let _ = stdout.flush();
                dock.commit_above(
                    &mut stdout,
                    &format!("  {} Task error: {e}", theme.error("✗")),
                )?;
            }
        }
    }

    if let Some(d) = active_daemon {
        d.stop().await;
    }
    Ok(())
}

/// Replaces ONLY the active completion token range (`[trigger.replace_start_char()..cursor_char]`)
/// so trailing JSON arguments or following text are NEVER wiped!
fn apply_completion(
    composer: &mut ComposerState,
    trigger: &Option<CompletionTrigger>,
    insert_text: &str,
) {
    if let Some(tr) = trigger {
        composer.replace_before_cursor(tr.replace_start_char(), insert_text);
    } else {
        composer.set_text(insert_text);
    }
}

fn format_doctor_summary(theme: &ResolvedTheme, rep: &Value) -> String {
    let ok = rep.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let badge = if ok {
        theme.ok("✓ HEALTHY")
    } else {
        theme.warn("! ATTENTION")
    };
    let ver = rep.get("version").and_then(Value::as_str).unwrap_or("?");
    let prof = rep.get("profile").and_then(Value::as_str).unwrap_or("?");
    let tools = rep.get("tool_count").and_then(Value::as_u64).unwrap_or(0);
    let lean = rep
        .pointer("/lean4/available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let arah_v = rep
        .pointer("/venvs/arah/exists")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let dm_v = rep
        .pointer("/venvs/demotic/exists")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prov = rep
        .pointer("/provider/name")
        .and_then(Value::as_str)
        .unwrap_or("mock");
    let model = rep
        .pointer("/provider/model")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let creds = rep
        .pointer("/provider/credentials_present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut out = format!(
        "\n  {badge} · arah-agent v{ver} ({prof})\n  {} provider: {prov} / {model} ({}) · {tools} tools\n  {} Lean 4: {} · Arah venv: {} · Demotic venv: {}\n",
        theme.muted("·"),
        if creds {
            theme.ok("key ready")
        } else {
            theme.warn("missing key")
        },
        theme.muted("·"),
        if lean {
            theme.ok("ready")
        } else {
            theme.dim("absent")
        },
        if arah_v {
            theme.ok("ready")
        } else {
            theme.dim("absent")
        },
        if dm_v {
            theme.ok("ready")
        } else {
            theme.dim("absent")
        },
    );
    if let Some(alerts) = rep
        .pointer("/watchdog/verdict/alerts")
        .and_then(Value::as_array)
    {
        for a in alerts {
            if let Some(s) = a.as_str() {
                out.push_str(&format!("  {} watchdog: {s}\n", theme.warn("!")));
            }
        }
    }
    normalize_crlf(&out)
}

/// Non-TTY / scripted guided provider setup fallback (preserved for pipes & automated tests).
pub fn run_login_wizard<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
) -> Result<ProviderConfig> {
    writeln!(writer, "\nConfigure LLM provider for arah-agent:")?;
    writeln!(
        writer,
        "  1) DeepSeek   (https://api.deepseek.com/v1, deepseek-chat)"
    )?;
    writeln!(
        writer,
        "  2) OpenAI     (https://api.openai.com/v1, gpt-4.1)"
    )?;
    writeln!(
        writer,
        "  3) OpenRouter (https://openrouter.ai/api/v1, deepseek/deepseek-chat-v3)"
    )?;
    writeln!(
        writer,
        "  4) Anthropic  (https://api.anthropic.com/v1, claude-sonnet-4-20250514, native caching)"
    )?;
    writeln!(
        writer,
        "  5) Gemini     (https://generativelanguage.googleapis.com/v1beta/openai, gemini-2.5-pro)"
    )?;
    writeln!(writer, "  6) Ollama     (http://127.0.0.1:11434/v1, local)")?;
    writeln!(writer, "  7) Custom OpenAI-compatible endpoint")?;
    writeln!(
        writer,
        "  8) OpenCode   (sub:opencode via `opencode acp`, subscription CLI)"
    )?;

    let choice = prompt_line(reader, writer, "Select provider [1-8] (default 1): ")?;
    if matches!(
        choice.trim().to_ascii_lowercase().as_str(),
        "8" | "opencode" | "sub:opencode"
    ) {
        let cfg = ProviderConfig {
            name: "sub:opencode".to_string(),
            model: "default".to_string(),
            api_base: String::new(),
            api_key_env: String::new(),
            ..Default::default()
        };
        let cfg_path = persist_provider_config(&cfg)?;
        writeln!(
            writer,
            "Updated provider settings in {} (sub:opencode via `opencode acp`).\n",
            cfg_path.display()
        )?;
        return Ok(cfg);
    }
    let (prov_name, default_base, default_model, default_env) = match choice.trim() {
        "2" | "openai" => (
            "openai",
            "https://api.openai.com/v1",
            "gpt-4.1",
            "OPENAI_API_KEY",
        ),
        "3" | "openrouter" => (
            "openrouter",
            "https://openrouter.ai/api/v1",
            "deepseek/deepseek-chat-v3",
            "OPENROUTER_API_KEY",
        ),
        "4" | "anthropic" | "claude" => (
            "anthropic",
            "https://api.anthropic.com/v1",
            "claude-sonnet-4-20250514",
            "ANTHROPIC_API_KEY",
        ),
        "5" | "gemini" => (
            "gemini",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "gemini-2.5-pro",
            "GEMINI_API_KEY",
        ),
        "6" | "ollama" => (
            "ollama",
            "http://127.0.0.1:11434/v1",
            "qwen2.5-coder:14b",
            "",
        ),
        "7" | "custom" => ("custom", "", "", "ARAH_AGENT_API_KEY"),
        _ => (
            "deepseek",
            "https://api.deepseek.com/v1",
            "deepseek-chat",
            "DEEPSEEK_API_KEY",
        ),
    };

    let api_base = {
        let p = if default_base.is_empty() {
            "API base URL (e.g. https://api.openai.com/v1): ".to_string()
        } else {
            format!("API base URL [{default_base}]: ")
        };
        let v = prompt_line(reader, writer, &p)?;
        let resolved = if v.is_empty() {
            default_base.to_string()
        } else {
            v
        };
        if !resolved.starts_with("http://") && !resolved.starts_with("https://") {
            anyhow::bail!(
                "invalid API base URL '{resolved}' (must start with http:// or https://)"
            );
        }
        resolved
    };
    let model = {
        let p = if default_model.is_empty() {
            "Model ID: ".to_string()
        } else {
            format!("Model ID [{default_model}]: ")
        };
        let v = prompt_line(reader, writer, &p)?;
        if v.is_empty() {
            default_model.to_string()
        } else {
            v
        }
    };
    let api_key_env = if default_env.is_empty() && prov_name == "ollama" {
        String::new()
    } else {
        let p = format!("API key env var [{default_env}]: ");
        let v = prompt_line(reader, writer, &p)?;
        if v.is_empty() {
            default_env.to_string()
        } else {
            v
        }
    };

    if !api_key_env.is_empty() {
        let in_env = std::env::var(&api_key_env)
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
        let prompt = if in_env {
            format!(
                "Detected {api_key_env} in shell environment (press Enter to use it, or paste a key to save): "
            )
        } else {
            format!("Paste {api_key_env} (leave blank to read from shell env later): ")
        };
        let key_val = prompt_line(reader, writer, &prompt)?;
        if !key_val.is_empty() {
            let cred_path = save_credential(&api_key_env, &key_val)?;
            writeln!(
                writer,
                "Saved {api_key_env} to {} (permissions 0600).",
                cred_path.display()
            )?;
        }
    }

    let cfg = ProviderConfig {
        name: prov_name.to_string(),
        model,
        api_base,
        api_key_env,
        ..Default::default()
    };
    let cfg_path = persist_provider_config(&cfg)?;
    writeln!(
        writer,
        "Updated provider settings in {}.\n",
        cfg_path.display()
    )?;
    Ok(cfg)
}

fn prompt_line<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    label: &str,
) -> Result<String> {
    write!(writer, "{label}")?;
    writer.flush()?;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn print_help<W: Write>(writer: &mut W) -> Result<()> {
    writeln!(writer, "\nCommands:")?;
    for cmd in builtin_slash_commands() {
        let sig = if cmd.args_hint.is_empty() {
            format!("/{}", cmd.name)
        } else {
            format!("/{} {}", cmd.name, cmd.args_hint)
        };
        writeln!(
            writer,
            "  {sig:<34} {}",
            slash_command_help_description(&cmd)
        )?;
    }
    writeln!(writer)?;
    Ok(())
}

/// Deterministic line-oriented REPL driven by any `BufRead`/`Write` (piped non-TTY or tests).
pub async fn run_interactive_chat<R: BufRead, W: Write>(
    app: Arc<ArahAgentApp>,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    let mut active_daemon: Option<RunningDaemon> = None;
    let mut renderer = NonBlockingRenderer::new("arah-agent").with_settings(
        &app.config.tui.theme,
        app.config.tui.fps_cap,
        app.config.tui.inline_scrollback,
    );

    let loaded = app.loaded_plugins().await;
    let tools = app.services.pipeline.list_specs();
    let guards = app.services.pipeline.guard_ids();
    let init_prov = app.current_provider();
    let provider_banner = if !provider_is_ready(&init_prov) {
        "not configured (run /login)".to_string()
    } else {
        format!("{} / {}", init_prov.name, init_prov.model)
    };

    writeln!(
        writer,
        "arah-agent v{}  ·  profile: {}",
        env!("CARGO_PKG_VERSION"),
        app.config.profile.name
    )?;
    writeln!(writer, "workspace : {}", app.workspace.display())?;
    writeln!(
        writer,
        "plugins   : {} ({} tools, {} monotonic guards)",
        loaded.join(", "),
        tools.len(),
        guards.len()
    )?;
    writeln!(writer, "provider  : {provider_banner}")?;
    writeln!(
        writer,
        "Type a prompt, or /help for commands (/login, /model, /goal, /swarm, /theme, /tools, /tool, /inspect, /vfs, /daemon, /quit).\n"
    )?;
    writer.flush()?;

    loop {
        if let Some(rec) = read_goal_record(&app).filter(|r| r.status == GoalStatus::Active) {
            write!(
                writer,
                "[goal:{} {}/{}] arah-agent> ",
                rec.objective.chars().take(24).collect::<String>(),
                rec.rounds_used,
                rec.max_rounds
            )?;
        } else {
            write!(writer, "arah-agent> ")?;
        }
        writer.flush()?;

        let mut raw = String::new();
        let n = reader.read_line(&mut raw)?;
        if n == 0 {
            break;
        }
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        let mut kickoff_turn: Option<KickoffTurn> = None;
        if let Some((cmd, args)) = split_slash_command(line) {
            match cmd.as_str() {
                "/quit" | "/exit" => break,
                "/help" => print_help(writer)?,
                "/login" => {
                    if args.eq_ignore_ascii_case("status") {
                        let cur = app.current_provider();
                        let statuses = provider_auth_status_list(&cur.name);
                        writeln!(writer, "{}", serde_json::to_string_pretty(&statuses)?)?;
                    } else {
                        match run_login_wizard(reader, writer) {
                            Ok(new_cfg) => {
                                writeln!(
                                    writer,
                                    "Active provider switched to {} / {}.",
                                    new_cfg.name, new_cfg.model
                                )?;
                                app.set_active_provider(new_cfg);
                            }
                            Err(e) => writeln!(writer, "Login error: {e}")?,
                        }
                    }
                }
                "/new" => match app.switch_session(None) {
                    Ok(new_id) => writeln!(writer, "Started fresh session: {new_id}")?,
                    Err(e) => writeln!(writer, "Session error: {e}")?,
                },
                "/effort" => {
                    let arg = args.to_ascii_lowercase();
                    let mut cur = app.current_provider();
                    if arg.is_empty() {
                        let eff = if cur.reasoning_effort.is_empty() {
                            "off"
                        } else {
                            cur.reasoning_effort.as_str()
                        };
                        writeln!(writer, "Active reasoning effort: {eff}")?;
                    } else if matches!(arg.as_str(), "off" | "low" | "medium" | "high" | "max") {
                        cur.reasoning_effort = if arg == "off" {
                            String::new()
                        } else {
                            arg.clone()
                        };
                        app.set_active_provider(cur.clone());
                        let _ = persist_provider_config(&cur);
                        writeln!(writer, "Reasoning effort set to {arg}")?;
                    } else {
                        writeln!(writer, "Usage: /effort <off|low|medium|high|max>")?;
                    }
                }
                "/model" => {
                    let mut cur = app.current_provider();
                    if args.is_empty() {
                        writeln!(writer, "Active model: {} / {}", cur.name, cur.model)?;
                    } else {
                        cur.model = args.to_string();
                        app.set_active_provider(cur.clone());
                        let _ = persist_provider_config(&cur);
                        writeln!(writer, "Active model switched to {}", cur.model)?;
                    }
                }
                "/theme" => {
                    if args.is_empty() {
                        let names: Vec<String> = ResolvedTheme::builtin_themes()
                            .into_iter()
                            .map(|t| t.name)
                            .collect();
                        writeln!(writer, "Available themes: {}", names.join(", "))?;
                    } else {
                        let resolved = ResolvedTheme::resolve_detected(args);
                        let _ = persist_user_theme(&resolved.name);
                        writeln!(writer, "Theme saved: {}", resolved.name)?;
                    }
                }
                "/diff" => {
                    let diff =
                        app.workspace_git_diff(if args.is_empty() { None } else { Some(args) });
                    if diff.trim().is_empty() {
                        writeln!(writer, "Working tree clean.")?;
                    } else {
                        writeln!(writer, "{diff}")?;
                    }
                }
                "/context" => {
                    let hist = app
                        .session
                        .read()
                        .ok()
                        .and_then(|s| s.derive_model_messages(None).ok())
                        .unwrap_or_default();
                    let live_uids = app
                        .services
                        .tape
                        .read()
                        .map(|t| t.live_drop_uids())
                        .unwrap_or_default();
                    let ctx_window = app.active_context_window();
                    let cm = ContextManager::new(
                        "arah-agent context",
                        ctx_window,
                        app.config.loop_cfg.compaction_trigger_ratio,
                    );
                    let built = cm.build_context(&hist, None, &live_uids);
                    writeln!(
                        writer,
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "history_messages": hist.len(),
                            "estimated_tokens": built.estimated_tokens,
                            "budget": ctx_window,
                            "context_window": format_tokens_compact(ctx_window),
                            "live_tape_uids": live_uids.len(),
                        }))?
                    )?;
                }
                "/hotkeys" => {
                    let mut kb = KeybindRouter::with_defaults(&app.config.tui.leader_key);
                    for (c, a) in &app.config.tui.keybinds {
                        kb.bind(c, a);
                    }
                    for (chord, act) in kb.list_bindings() {
                        writeln!(writer, "{chord:<18} = {}", act.action)?;
                    }
                }
                "/mcp-setup" => {
                    if args.is_empty() {
                        writeln!(
                            writer,
                            "Usage: /mcp-setup <antigravity|claude|codex|kimi|opencode>"
                        )?;
                    } else {
                        match crate::mcp::install_mcp_bridge(
                            args,
                            &app.workspace,
                            &app.config.profile.name,
                            false,
                        ) {
                            Ok(out) => writeln!(
                                writer,
                                "Installed MCP bridge ({}) at {}\nNext: {}",
                                out.target,
                                out.config_path.display(),
                                out.next_step
                            )?,
                            Err(e) => writeln!(writer, "MCP setup error: {e}")?,
                        }
                    }
                }
                "/proof" => {
                    if args.is_empty() {
                        let bundles = app.list_proof_bundles();
                        writeln!(writer, "{}", serde_json::to_string_pretty(&bundles)?)?;
                    } else {
                        match fs::read_to_string(args)
                            .map_err(anyhow::Error::from)
                            .and_then(|raw| Ok(serde_json::from_str::<ProofCarryingBundle>(&raw)?))
                        {
                            Ok(bundle) => {
                                let rep = bundle.verify_offline(None);
                                writeln!(writer, "{}", serde_json::to_string_pretty(&rep)?)?;
                            }
                            Err(e) => writeln!(writer, "Proof error: {e}")?,
                        }
                    }
                }
                "/copy" => {
                    writeln!(writer, "Clipboard copy requires an interactive TTY.")?;
                }
                "/inspect" => {
                    let summary = app.inspect_summary().await;
                    writeln!(writer, "{}", serde_json::to_string_pretty(&summary)?)?;
                }
                "/doctor" => {
                    let report = app.doctor_report().await;
                    writeln!(writer, "{}", serde_json::to_string_pretty(&report)?)?;
                }
                "/verify" => {
                    let tape_n = app
                        .services
                        .tape
                        .read()
                        .map(|t| t.live_drop_uids().len())
                        .unwrap_or(0);
                    let tier = detect_workspace_proof_tier(&app.workspace, guards.len(), tape_n);
                    writeln!(
                        writer,
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "proof_tier": tier.plain_badge(),
                            "profile": app.config.profile.name,
                            "guards": guards,
                            "tape_drops": tape_n,
                            "unresolved_gates": app.services.dag.unresolved_gate_count().unwrap_or(0),
                        }))?
                    )?;
                }
                "/gates" => {
                    let gates = app.services.dag.list_gates(None).unwrap_or_default();
                    writeln!(writer, "{}", serde_json::to_string_pretty(&gates)?)?;
                }
                "/guards" => {
                    writeln!(
                        writer,
                        "{}",
                        serde_json::to_string_pretty(&app.services.pipeline.guard_ids())?
                    )?;
                }
                "/sessions" => match SessionStore::list_sessions(app.sessions_dir()) {
                    Ok(list) => writeln!(writer, "{}", serde_json::to_string_pretty(&list)?)?,
                    Err(e) => writeln!(writer, "Sessions error: {e}")?,
                },
                "/branch" => {
                    let entry_id = args;
                    if entry_id.is_empty() {
                        writeln!(writer, "Usage: /branch <entry_id>")?;
                        continue;
                    }
                    let branch_res = match app.session.write() {
                        Ok(mut s) => s.branch_from(entry_id).map_err(|e| format!("{e}")),
                        Err(_) => Err("Session lock poisoned".to_string()),
                    };
                    match branch_res {
                        Ok(()) => {
                            app.bump_auto_refine_branch();
                            writeln!(writer, "Branched active session head to '{entry_id}'.")?;
                        }
                        Err(e) => writeln!(writer, "Branch error: {e}")?,
                    }
                }
                "/tier" => {
                    let arg = args.to_ascii_lowercase();
                    if matches!(
                        arg.as_str(),
                        "auto" | "frontier" | "freehand" | "guided" | "structured"
                    ) {
                        app.set_harness_tier(&arg);
                        let (_, norm_tier) = app.current_harness_tier();
                        writeln!(writer, "Harness tier set to '{norm_tier}'.")?;
                    } else {
                        let (mode, tier_cfg) = app.current_harness_tier();
                        let eff = arah_config::resolve_harness_tier(
                            &mode,
                            &tier_cfg,
                            &app.current_provider().name,
                            &app.current_provider().model,
                        );
                        writeln!(
                            writer,
                            "Active harness tier: {eff} (configured: {tier_cfg}, mode: {mode})"
                        )?;
                    }
                }
                "/compact" => {
                    let (before_tok, after_tok, masked, uid_cnt, saved) =
                        persist_safe_compaction_checkpoint(&app);
                    writeln!(
                        writer,
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "before_tokens": before_tok,
                            "after_tokens": after_tok,
                            "masked_observations": masked,
                            "compacted": saved,
                            "preserved_tape_uids": uid_cnt,
                        }))?
                    )?;
                }
                "/auto-refine" => {
                    write_auto_refine_outcome(writer, apply_auto_refine_command(&app, args))?;
                }
                "/refine" => {
                    let trimmed = args;
                    if trimmed.eq_ignore_ascii_case("auto on") {
                        write_auto_refine_outcome(writer, apply_auto_refine_command(&app, "on"))?;
                        continue;
                    }
                    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "auto on ") {
                        write_auto_refine_outcome(
                            writer,
                            apply_auto_refine_command(&app, &format!("on {}", rest.trim())),
                        )?;
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("auto off") {
                        write_auto_refine_outcome(writer, apply_auto_refine_command(&app, "off"))?;
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("status")
                        || trimmed.eq_ignore_ascii_case("auto status")
                    {
                        write_auto_refine_outcome(
                            writer,
                            apply_auto_refine_command(&app, "status"),
                        )?;
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("list") {
                        match app.services.continual.read() {
                            Ok(c) => {
                                let revs = c.list_revisions();
                                writeln!(writer, "{}", serde_json::to_string_pretty(&revs)?)?;
                            }
                            Err(_) => writeln!(writer, "Continual lock poisoned")?,
                        }
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("rollback") {
                        writeln!(writer, "Usage: /refine rollback <revision_id>")?;
                        continue;
                    }
                    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "rollback ") {
                        let rev_id = rest.trim();
                        if rev_id.is_empty() {
                            writeln!(writer, "Usage: /refine rollback <revision_id>")?;
                            continue;
                        }
                        match app.services.continual.write() {
                            Ok(mut c) => match c.rollback(rev_id) {
                                Ok(rev) => {
                                    writeln!(writer, "{}", serde_json::to_string_pretty(&rev)?)?
                                }
                                Err(e) => writeln!(writer, "Rollback error: {e}")?,
                            },
                            Err(_) => writeln!(writer, "Continual lock poisoned")?,
                        }
                        continue;
                    }
                    let Some((key, val)) = trimmed.split_once(char::is_whitespace) else {
                        writeln!(
                            writer,
                            "Usage: /refine <key> <value> | auto on | auto off | status | list | rollback <rev_id>"
                        )?;
                        continue;
                    };
                    match app.services.continual.write() {
                        Ok(mut c) => {
                            match c.refine(key.trim(), val.trim(), true, "interactive /refine") {
                                Ok(rev) => {
                                    writeln!(writer, "{}", serde_json::to_string_pretty(&rev)?)?
                                }
                                Err(e) => writeln!(writer, "Refine error: {e}")?,
                            }
                        }
                        Err(_) => writeln!(writer, "Continual lock poisoned")?,
                    }
                }
                "/rollback" => {
                    let rev_id = args;
                    if rev_id.is_empty() {
                        writeln!(writer, "Usage: /rollback <revision_id>")?;
                        continue;
                    }
                    match app.services.continual.write() {
                        Ok(mut c) => match c.rollback(rev_id) {
                            Ok(rev) => writeln!(writer, "{}", serde_json::to_string_pretty(&rev)?)?,
                            Err(e) => writeln!(writer, "Rollback error: {e}")?,
                        },
                        Err(_) => writeln!(writer, "Continual lock poisoned")?,
                    }
                }
                "/subagents" => {
                    let list = app.services.subagents.list().await;
                    let inbox = app.services.subagents.drain_coalesced_inbox().await;
                    writeln!(
                        writer,
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "subagents": list,
                            "inbox": inbox,
                        }))?
                    )?;
                }
                "/tools" => {
                    let q = args.to_ascii_lowercase();
                    for t in app.services.pipeline.list_specs() {
                        if q.is_empty()
                            || t.name.to_ascii_lowercase().contains(&q)
                            || t.owner_plugin.to_ascii_lowercase().contains(&q)
                            || t.description.to_ascii_lowercase().contains(&q)
                        {
                            writeln!(
                                writer,
                                "  {:<32} [{}] {}",
                                t.name, t.owner_plugin, t.description
                            )?;
                        }
                    }
                    writeln!(writer)?;
                }
                "/tool" => {
                    let trimmed = args;
                    if trimmed.is_empty() {
                        writeln!(writer, "Usage: /tool <name> [json_args]")?;
                        continue;
                    }
                    let (name, args_raw) = match trimmed.split_once(char::is_whitespace) {
                        Some((n, a)) => (n.trim(), a.trim()),
                        None => (trimmed, "{}"),
                    };
                    let parsed_args: Value = match serde_json::from_str(if args_raw.is_empty() {
                        "{}"
                    } else {
                        args_raw
                    }) {
                        Ok(v) => v,
                        Err(e) => {
                            writeln!(writer, "Invalid JSON arguments: {e}")?;
                            continue;
                        }
                    };
                    let out = app.call_tool(name, parsed_args).await;
                    writeln!(writer, "{}", serde_json::to_string_pretty(&out)?)?;
                }
                "/vfs" => {
                    let uri = args;
                    if uri.is_empty() {
                        writeln!(
                            writer,
                            "Usage: /vfs <uri>  (schemes: {})",
                            app.services.vfs.list_schemes().join(", ")
                        )?;
                        continue;
                    }
                    match app.services.vfs.read(uri).await {
                        Ok(content) => writeln!(writer, "{content}")?,
                        Err(e) => writeln!(writer, "VFS error: {e}")?,
                    }
                }
                "/goal" => {
                    let g = args.trim();
                    if g.is_empty() || g.eq_ignore_ascii_case("status") {
                        match read_goal_record(&app) {
                            Some(rec) => {
                                let done = rec.checklist.iter().filter(|c| c.done).count();
                                writeln!(
                                    writer,
                                    "Goal [{}]: {} (status: {}, round {}/{}, criteria {}/{})",
                                    rec.id,
                                    rec.objective,
                                    rec.status.as_str(),
                                    rec.rounds_used,
                                    rec.max_rounds,
                                    done,
                                    rec.checklist.len()
                                )?;
                                for c in &rec.checklist {
                                    let mark = if c.done { "[x]" } else { "[ ]" };
                                    writeln!(writer, "  {mark} {}", c.description)?;
                                }
                                if let Some(sum) = rec
                                    .completion_summary
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    writeln!(writer, "  summary: {sum}")?;
                                }
                            }
                            None => writeln!(writer, "No active goal.")?,
                        }
                    } else if g.eq_ignore_ascii_case("pause") {
                        let res = app
                            .goal_store
                            .write()
                            .map_err(|_| anyhow::anyhow!("goal store lock poisoned"))
                            .and_then(|mut store| store.pause().map_err(anyhow::Error::from));
                        match res {
                            Ok(Some(rec)) => writeln!(
                                writer,
                                "Paused goal ({}/{} rounds): {}",
                                rec.rounds_used, rec.max_rounds, rec.objective
                            )?,
                            Ok(None) => writeln!(writer, "No active goal to pause.")?,
                            Err(e) => writeln!(writer, "Goal pause error: {e}")?,
                        }
                    } else if g.eq_ignore_ascii_case("clear") {
                        let res = app
                            .goal_store
                            .write()
                            .map_err(|_| anyhow::anyhow!("goal store lock poisoned"))
                            .and_then(|mut store| store.clear().map_err(anyhow::Error::from));
                        match res {
                            Ok(()) => writeln!(writer, "Cleared durable goal.")?,
                            Err(e) => writeln!(writer, "Goal clear error: {e}")?,
                        }
                    } else if g.eq_ignore_ascii_case("resume") {
                        let res = app
                            .goal_store
                            .write()
                            .map_err(|_| anyhow::anyhow!("goal store lock poisoned"))
                            .and_then(|mut store| {
                                let resumed = store.resume().map_err(anyhow::Error::from)?;
                                let brief = store.render_goal_brief().unwrap_or_default();
                                Ok((resumed, brief))
                            });
                        match res {
                            Ok((Some(rec), brief)) => {
                                writeln!(
                                    writer,
                                    "Resumed durable goal ({}, round {}/{}): {}",
                                    rec.id, rec.rounds_used, rec.max_rounds, rec.objective
                                )?;
                                kickoff_turn = Some(KickoffTurn {
                                    display_text: format!("Resume goal: {}", rec.objective),
                                    model_prompt: format!(
                                        "Resume and continue the active durable goal from its saved checkpoint. Inspect current workspace state first, complete all remaining work and criteria, and call `goal(action=\"complete\", summary=...)` only once verified.\n\n{brief}"
                                    ),
                                    badge: Some("goal resume".to_string()),
                                    goal_override: Some(rec.objective),
                                });
                            }
                            Ok((None, _)) => writeln!(writer, "No saved goal to resume.")?,
                            Err(e) => writeln!(writer, "Goal resume error: {e}")?,
                        }
                    } else {
                        let max_rounds = app.config.loop_cfg.goal_max_rounds;
                        let res = app
                            .goal_store
                            .write()
                            .map_err(|_| anyhow::anyhow!("goal store lock poisoned"))
                            .and_then(|mut store| {
                                store
                                    .set_objective(g, max_rounds)
                                    .map_err(anyhow::Error::from)
                            });
                        match res {
                            Ok(rec) => {
                                writeln!(
                                    writer,
                                    "Durable goal started ({}, max {} rounds): {}",
                                    rec.id, rec.max_rounds, rec.objective
                                )?;
                                let model_prompt = format_goal_kickoff_prompt(&rec.objective);
                                kickoff_turn = Some(KickoffTurn {
                                    display_text: rec.objective.clone(),
                                    model_prompt,
                                    badge: Some("goal".to_string()),
                                    goal_override: Some(rec.objective),
                                });
                            }
                            Err(e) => writeln!(writer, "Goal error: {e}")?,
                        }
                    }
                }
                "/swarm" => {
                    kickoff_turn = handle_swarm_repl(&app, writer, args).await?;
                }
                "/profile" => {
                    let target = args;
                    if target.is_empty() {
                        writeln!(writer, "Active profile: {}", app.config.profile.name)?;
                    } else {
                        match set_user_default_profile(target) {
                            Ok((norm, path)) => writeln!(
                                writer,
                                "Saved default profile '{norm}' to {}. Restart arah-agent to apply.",
                                path.display()
                            )?,
                            Err(e) => writeln!(writer, "Failed to save profile: {e}")?,
                        }
                    }
                }
                "/reload" => {
                    let reloaded = load_config(&LoadOptions {
                        profile: Some(app.config.profile.name.clone()),
                        workspace: Some(app.workspace.clone()),
                        include_user_global: true,
                        ..Default::default()
                    });
                    app.set_active_provider(reloaded.config.provider.clone());
                    renderer = NonBlockingRenderer::new("arah-agent").with_settings(
                        &reloaded.config.tui.theme,
                        reloaded.config.tui.fps_cap,
                        reloaded.config.tui.inline_scrollback,
                    );
                    writeln!(
                        writer,
                        "Reloaded config: provider={} / {}, theme={}, fps_cap={}, diagnostics={}",
                        reloaded.config.provider.name,
                        reloaded.config.provider.model,
                        reloaded.config.tui.theme,
                        reloaded.config.tui.fps_cap,
                        reloaded.diagnostics.len()
                    )?;
                }
                "/daemon" => {
                    if let Some(d) = &active_daemon {
                        let tok = d.state.issue_pairing_token(None).await;
                        writeln!(
                            writer,
                            "Daemon running at {} (ws: {})\nNew pairing token: {tok}",
                            d.http_url(),
                            d.ws_url()
                        )?;
                    } else {
                        match app.start_remote_daemon().await {
                            Ok(d) => {
                                let tok = d.state.issue_pairing_token(None).await;
                                writeln!(
                                    writer,
                                    "Started E2EE v2 daemon:\n  Web/Mobile UI : {}\n  WebSocket     : {}\n  Pairing token : {tok}",
                                    d.http_url(),
                                    d.ws_url()
                                )?;
                                active_daemon = Some(d);
                            }
                            Err(e) => writeln!(writer, "Failed to start daemon: {e}")?,
                        }
                    }
                }
                _ => {
                    writeln!(
                        writer,
                        "Unknown command '{line}'. Type /help for available commands."
                    )?;
                }
            }
            if kickoff_turn.is_none() {
                continue;
            }
        }
        if kickoff_turn.is_none() && line == "/" {
            writeln!(writer, "Type a command after / (or /help).")?;
            continue;
        }

        let active_provider_cfg = app.current_provider();
        if !provider_is_ready(&active_provider_cfg) {
            if kickoff_turn.is_some() {
                writeln!(
                    writer,
                    "State saved, but no LLM provider is configured yet. Run /login to connect DeepSeek / OpenAI / OpenRouter / Anthropic / Gemini / Ollama / OpenCode (sub:opencode via opencode acp), then run /goal resume or send a prompt."
                )?;
            } else {
                writeln!(
                    writer,
                    "No LLM provider configured yet. Run /login to connect DeepSeek / OpenAI / OpenRouter / Anthropic / Gemini / Ollama / OpenCode (sub:opencode via opencode acp), or use /tool <name> to invoke tools directly."
                )?;
            }
            continue;
        }

        let (prompt_source, goal_owned) = if let Some(kt) = kickoff_turn.take() {
            let active_goal_fallback = read_goal_record(&app)
                .filter(|r| r.status == GoalStatus::Active)
                .map(|r| r.objective);
            (kt.model_prompt, kt.goal_override.or(active_goal_fallback))
        } else {
            let active_goal = read_goal_record(&app)
                .filter(|r| r.status == GoalStatus::Active)
                .map(|r| r.objective);
            (line.to_string(), active_goal)
        };
        let augmented = app.expand_prompt_mentions(&prompt_source).await;
        let provider: Arc<dyn LlmProvider> =
            match app.build_provider_for_workspace(&active_provider_cfg) {
                Ok(p) => p,
                Err(e) => {
                    writeln!(writer, "Provider error: {e}")?;
                    continue;
                }
            };

        let is_tty = std::io::stdout().is_terminal();
        renderer.set_progress(3, 0);
        if is_tty {
            let _ = write!(writer, "{}", osc9_4_progress(3, 0));
            let _ = writer.flush();
        }
        let streamed_any = Arc::new(AtomicBool::new(false));
        let plain_stream_state = if is_tty {
            Some(Arc::new(Mutex::new(PlainReplStreamState::default())))
        } else {
            None
        };
        let stream_sink: Option<arah_core::StreamSink> =
            plain_stream_state.as_ref().map(|st_arc| {
                let st_for_sink = Arc::clone(st_arc);
                Arc::new(move |ev: StreamEvent| {
                    if let Ok(mut st) = st_for_sink.lock() {
                        let mut out = std::io::stdout();
                        handle_plain_stream_event(ev, &mut st, &mut out);
                    }
                }) as arah_core::StreamSink
            });
        app.sync_stream_sinks(stream_sink.clone());
        let _stream_sink_guard = StreamSinkGuard {
            app: Arc::clone(&app),
        };

        let turn_res = app
            .run_prompt_streaming(
                &augmented,
                goal_owned.as_deref(),
                Some(provider),
                stream_sink,
            )
            .await;
        drop(_stream_sink_guard);
        if let Some(st_arc) = plain_stream_state
            && let Ok(mut st) = st_arc.lock()
        {
            let mut out = std::io::stdout();
            flush_plain_stream_state(&mut st, &mut out);
            if st.streamed_any {
                streamed_any.store(true, Ordering::Relaxed);
            }
        }
        match turn_res {
            Ok(out) => {
                renderer.clear_progress();
                if is_tty {
                    let _ = write!(writer, "{}", osc9_4_progress(0, 0));
                }
                if !out.tool_results.is_empty() || out.usage.input_tokens > 0 {
                    writeln!(
                        writer,
                        "[executed {} tool call(s) across {} turn(s) | tokens in:{} out:{} cache_read:{} est:${:.4}]",
                        out.tool_results.len(),
                        out.turns_executed,
                        out.usage.input_tokens,
                        out.usage.output_tokens,
                        out.usage.cache_read_tokens,
                        out.usage.estimated_cost_usd
                    )?;
                }
                if !is_tty || !streamed_any.load(Ordering::Relaxed) {
                    writeln!(writer, "\n{}\n", out.final_response)?;
                }
            }
            Err(e) => {
                renderer.clear_progress();
                if is_tty {
                    let _ = write!(writer, "{}", osc9_4_progress(0, 0));
                }
                writeln!(writer, "Turn error: {e}")?;
            }
        }
    }

    if let Some(d) = active_daemon {
        d.stop().await;
    }
    Ok(())
}

/// Safely persists a non-destructive compaction checkpoint into `SessionStore` that summarizes
/// older turns, carries forward summaries of the most recent turns (never wiping them!), and
/// pins every live non-Markov Tape UID verbatim. Returns `(before_tokens, after_tokens,
/// masked_observations, preserved_uid_count, saved)`.
fn persist_safe_compaction_checkpoint(app: &ArahAgentApp) -> (usize, usize, usize, usize, bool) {
    let hist = app
        .session
        .read()
        .ok()
        .and_then(|s| s.derive_model_messages(None).ok())
        .unwrap_or_default();
    if hist.is_empty() {
        return (0, 0, 0, 0, false);
    }
    let live_uids = app
        .services
        .tape
        .read()
        .map(|t| t.live_drop_uids())
        .unwrap_or_default();
    let cm = ContextManager::new(
        "arah-agent compaction",
        app.active_context_window(),
        app.config.loop_cfg.compaction_trigger_ratio,
    );
    let before = cm.build_context(&hist, None, &live_uids);
    let compacted = cm.build_context_forced_compact(&hist, None, &live_uids);

    // Build a complete checkpoint carrying BOTH older summaries AND the most recent turns so
    // stopping `derive_model_messages()` at this checkpoint NEVER loses the last 6 messages!
    let mut sections: Vec<String> = Vec::new();
    if let Some(older_sum) = compacted
        .messages
        .iter()
        .find(|m| m.content.contains("[NON-DESTRUCTIVE COMPACTION SUMMARY"))
    {
        sections.push(older_sum.content.clone());
    } else {
        sections.push(format!(
            "[NON-DESTRUCTIVE COMPACTION SUMMARY - {} session messages condensed]",
            hist.len()
        ));
    }
    let recent_tail_start = hist.len().saturating_sub(6);
    let mut recent_lines = Vec::new();
    for m in &hist[recent_tail_start..] {
        let role_label = if let Some(tn) = &m.tool_name {
            format!("tool:{tn}")
        } else {
            m.role.clone()
        };
        let snippet: String = m.content.replace('\n', " ").chars().take(240).collect();
        if !snippet.trim().is_empty() {
            recent_lines.push(format!("- [{role_label}] {snippet}"));
        }
    }
    if !recent_lines.is_empty() {
        sections.push(format!(
            "Recent context preserved:\n{}",
            recent_lines.join("\n")
        ));
    }
    if let Some(anchor) = app.swarm.render_active_swarm_anchor() {
        let combined_so_far = sections.join("\n");
        if !combined_so_far.contains(&anchor) {
            sections.push(anchor);
        }
    }
    if !live_uids.is_empty() {
        let uid_vec: Vec<String> = live_uids.iter().cloned().collect();
        let combined_so_far = sections.join("\n");
        let missing: Vec<&str> = uid_vec
            .iter()
            .filter(|u| !combined_so_far.contains(u.as_str()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            sections.push(format!("Live non-Markov tape UIDs: {}", missing.join(", ")));
        }
    }
    let checkpoint_body = sections.join("\n\n");
    let after_tokens = ContextManager::estimate_tokens(&checkpoint_body) + 8;
    let uid_list: Vec<String> = live_uids.into_iter().collect();
    if let Ok(mut s) = app.session.write() {
        let _ = s.append_compaction_checkpoint(&checkpoint_body, &uid_list);
    }
    app.clear_prompt_anchor();
    (
        before.estimated_tokens,
        after_tokens,
        compacted.masked_observations,
        uid_list.len(),
        true,
    )
}

#[derive(Default)]
struct PlainReplStreamState {
    pending_text: String,
    on_mid_line: bool,
    need_turn_newline: bool,
    stripped_marker_at_line_start: bool,
    streamed_any: bool,
}

fn trailing_marker_prefix_len(buf: &str, marker: &str) -> usize {
    let max_check = buf.len().min(marker.len().saturating_sub(1));
    for len in (1..=max_check).rev() {
        let start = buf.len() - len;
        if buf.is_char_boundary(start) && marker.starts_with(&buf[start..]) {
            return len;
        }
    }
    0
}

fn emit_plain_text_chunk(st: &mut PlainReplStreamState, out: &mut dyn Write, flush_all: bool) {
    if st.pending_text.contains(AUTO_REFINE_OK_MARKER) {
        if !st.on_mid_line
            && st
                .pending_text
                .trim_start()
                .starts_with(AUTO_REFINE_OK_MARKER)
        {
            st.stripped_marker_at_line_start = true;
        }
        st.pending_text = st.pending_text.replace(AUTO_REFINE_OK_MARKER, "");
    }
    let hold_len = if flush_all {
        0
    } else {
        trailing_marker_prefix_len(&st.pending_text, AUTO_REFINE_OK_MARKER)
    };
    let emit_end = st.pending_text.len().saturating_sub(hold_len);
    if emit_end == 0 {
        return;
    }
    let mut chunk: String = st.pending_text.drain(..emit_end).collect();
    if st.stripped_marker_at_line_start {
        let trimmed = chunk.trim_start();
        if trimmed.is_empty() {
            return;
        }
        chunk = trimmed.to_string();
        st.stripped_marker_at_line_start = false;
    }
    if chunk.is_empty() {
        return;
    }
    if st.need_turn_newline {
        if !chunk.starts_with('\n') {
            let _ = writeln!(out);
        }
        st.need_turn_newline = false;
        st.on_mid_line = false;
    }
    let _ = write!(out, "{chunk}");
    let _ = out.flush();
    if !chunk.trim().is_empty() {
        st.streamed_any = true;
    }
    st.on_mid_line = !chunk.ends_with('\n');
}

fn emit_plain_milestone(st: &mut PlainReplStreamState, out: &mut dyn Write, line: &str) {
    emit_plain_text_chunk(st, out, true);
    if st.on_mid_line {
        let _ = writeln!(out);
        st.on_mid_line = false;
    }
    st.need_turn_newline = false;
    st.stripped_marker_at_line_start = false;
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn handle_plain_stream_event(ev: StreamEvent, st: &mut PlainReplStreamState, out: &mut dyn Write) {
    match ev {
        StreamEvent::TurnStart { turn } => {
            emit_plain_text_chunk(st, out, true);
            st.stripped_marker_at_line_start = false;
            if turn > 1 && st.on_mid_line {
                st.need_turn_newline = true;
            }
        }
        StreamEvent::TextDelta(t) => {
            if t.is_empty() {
                return;
            }
            st.pending_text.push_str(&t);
            emit_plain_text_chunk(st, out, false);
        }
        StreamEvent::ToolStart {
            name, args_preview, ..
        } => {
            let trimmed = args_preview.trim();
            let line = if trimmed.is_empty() {
                format!("[tool] {name}")
            } else {
                format!("[tool] {name} ({})", truncate_to_width(trimmed, 72))
            };
            emit_plain_milestone(st, out, &line);
        }
        StreamEvent::ToolEnd {
            name,
            ok,
            blocked_by,
            elapsed_ms,
            summary,
            ..
        } => {
            let dur = format_duration_compact(elapsed_ms);
            let line = if let Some(guard) = blocked_by {
                format!("[tool] {name} blocked:{guard} ({dur})")
            } else if ok {
                format!("[tool] {name} ok ({dur})")
            } else {
                let note = summary.trim();
                if note.is_empty() {
                    format!("[tool] {name} failed ({dur})")
                } else {
                    format!(
                        "[tool] {name} failed ({dur}): {}",
                        truncate_to_width(note, 80)
                    )
                }
            };
            emit_plain_milestone(st, out, &line);
        }
        StreamEvent::AutoRefine {
            phase,
            pass,
            max_passes,
            verifier_passed,
            summary,
            ..
        } => {
            let verdict = if verifier_passed {
                "verified"
            } else {
                "pending"
            };
            let line = if max_passes > 0 && pass > 0 {
                format!(
                    "[auto-refine] {phase} {pass}/{max_passes} ({verdict}): {}",
                    truncate_to_width(summary.trim(), 88)
                )
            } else {
                format!(
                    "[auto-refine] {phase} ({verdict}): {}",
                    truncate_to_width(summary.trim(), 88)
                )
            };
            emit_plain_milestone(st, out, &line);
        }
        StreamEvent::Compaction {
            before_tokens,
            after_tokens,
            ..
        } => {
            let before_s = format_tokens_compact(before_tokens);
            let after_s = format_tokens_compact(after_tokens);
            emit_plain_milestone(
                st,
                out,
                &format!("[compaction] {before_s} -> {after_s} (checkpoint persisted)"),
            );
        }
        StreamEvent::SwarmUpdate {
            actor,
            kind,
            summary,
            ..
        } => {
            emit_plain_milestone(
                st,
                out,
                &format!(
                    "[swarm] {actor} ({kind}): {}",
                    truncate_to_width(summary.trim(), 96)
                ),
            );
        }
        StreamEvent::GoalProgress {
            round,
            max_rounds,
            status,
            summary,
        } => {
            let trimmed = summary.trim();
            let line = if trimmed.is_empty() {
                format!("[goal] round {round}/{max_rounds} ({status})")
            } else {
                format!(
                    "[goal] round {round}/{max_rounds} ({status}): {}",
                    truncate_to_width(trimmed, 96)
                )
            };
            emit_plain_milestone(st, out, &line);
        }
        _ => {}
    }
}

fn flush_plain_stream_state(st: &mut PlainReplStreamState, out: &mut dyn Write) {
    emit_plain_text_chunk(st, out, true);
    if st.on_mid_line {
        let _ = writeln!(out);
        let _ = out.flush();
        st.on_mid_line = false;
    }
}

/// Builds a live LLM provider, resolving API keys from shell env OR saved `credentials.env`.
pub fn build_live_provider(cfg: &ProviderConfig) -> Result<Arc<dyn LlmProvider>> {
    Ok(build_provider(cfg, None)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_kickoff_prompt_uses_update_checklist_complete_and_block() {
        let prompt = format_goal_kickoff_prompt("Ship verified parser");
        assert!(prompt.contains("action=\"update_checklist\""));
        assert!(prompt.contains("action=\"complete\""));
        assert!(prompt.contains("action=\"block\""));
        assert!(!prompt.contains("set_checklist"));
        assert!(prompt.contains("Ship verified parser"));
    }

    #[test]
    fn looks_like_table_row_handles_piped_pipeless_and_exclusions() {
        assert!(looks_like_table_row("| Col A | Col B |"));
        assert!(looks_like_table_row("Col A | Col B"));
        assert!(looks_like_table_row("--- | ---"));
        assert!(looks_like_table_row("foo | bar | baz"));
        assert!(!looks_like_table_row(""));
        assert!(!looks_like_table_row("# Heading | Sub"));
        assert!(!looks_like_table_row("> Quote | Part"));
        assert!(!looks_like_table_row("```rust | demo"));
        assert!(!looks_like_table_row("Use `a | b` inline"));
        assert!(!looks_like_table_row("escaped \\| pipe"));
    }

    #[test]
    fn strip_auto_refine_ok_line_suppresses_sentinel() {
        assert_eq!(strip_auto_refine_ok_line("[AUTO_REFINE_OK]"), None);
        assert_eq!(strip_auto_refine_ok_line("  [AUTO_REFINE_OK]  "), None);
        assert_eq!(
            strip_auto_refine_ok_line("[AUTO_REFINE_OK] Verified summary."),
            Some("Verified summary.".to_string())
        );
        assert_eq!(
            strip_auto_refine_ok_line("All checks pass. [AUTO_REFINE_OK]"),
            Some("All checks pass.".to_string())
        );
        assert_eq!(strip_auto_refine_ok_line(""), Some(String::new()));
    }

    #[test]
    fn streaming_buffers_pipeless_gfm_table_and_preserves_flush_order() {
        let theme = ResolvedTheme::resolve("plain");
        let mut st = StreamTurnState::default();
        let mut pending = String::new();
        let mut ledger = TranscriptOutputLedger::new(32);
        let mut last_diff = String::new();
        let mut ctx = StreamRenderCtx {
            pending_commit: &mut pending,
            theme: &theme,
            detail_level: DetailLevel::Compact,
            width: 80,
            output_ledger: &mut ledger,
            last_diff_text: &mut last_diff,
            goal_store: None,
            swarm: None,
        };

        // Pure whitespace TextDelta must NOT flush thinking_buf.
        process_stream_event(
            StreamEvent::ThinkingDelta("step one".into()),
            &mut st,
            &mut ctx,
        );
        process_stream_event(StreamEvent::TextDelta("   \n".into()), &mut st, &mut ctx);
        assert_eq!(st.thinking_buf, "step one");
        assert!(ctx.pending_commit.is_empty());

        // Compaction must flush thinking_buf BEFORE committing compaction notice.
        process_stream_event(
            StreamEvent::Compaction {
                before_tokens: 10_000,
                after_tokens: 3_000,
                summary_preview: "summary".into(),
            },
            &mut st,
            &mut ctx,
        );
        assert!(st.thinking_buf.is_empty());
        assert_eq!(
            ctx.output_ledger.count_by_kind(InspectableKind::Thinking),
            1
        );
        let think_pos = ctx.pending_commit.find("thought").unwrap_or(usize::MAX);
        let comp_pos = ctx
            .pending_commit
            .find("compacted context")
            .unwrap_or(usize::MAX);
        assert!(
            think_pos < comp_pos,
            "thinking summary must precede compaction line: {}",
            ctx.pending_commit
        );

        // Pipeless GFM table streamed line-by-line then flushed by SwarmUpdate milestone.
        ctx.pending_commit.clear();
        process_stream_event(
            StreamEvent::TextDelta("Metric | Score\n--- | ---\nAcc | 0.99\n".into()),
            &mut st,
            &mut ctx,
        );
        // Table rows should still be buffered until non-table line or milestone flush.
        assert!(st.in_table);
        process_stream_event(
            StreamEvent::SwarmUpdate {
                swarm_id: "sw_1".into(),
                kind: "merged".into(),
                actor: "worker-1".into(),
                summary: "Merged diff".into(),
            },
            &mut st,
            &mut ctx,
        );
        assert!(!st.in_table);
        let tbl_pos = ctx.pending_commit.find("Metric").unwrap_or(usize::MAX);
        let acc_pos = ctx.pending_commit.find("0.99").unwrap_or(usize::MAX);
        let swarm_pos = ctx
            .pending_commit
            .find("swarm worker-1")
            .unwrap_or(usize::MAX);
        assert!(
            tbl_pos < acc_pos && acc_pos < swarm_pos,
            "pipeless table must flush intact before swarm milestone: {}",
            ctx.pending_commit
        );
        assert!(
            ctx.pending_commit.contains('┌') || ctx.pending_commit.contains('─'),
            "expected box-drawn GFM table output: {}",
            ctx.pending_commit
        );

        // Split-chunk [AUTO_REFINE_OK] sentinel must never leak into pending_commit.
        ctx.pending_commit.clear();
        process_stream_event(StreamEvent::TextDelta("[AUTO_".into()), &mut st, &mut ctx);
        process_stream_event(
            StreamEvent::TextDelta("REFINE_OK]\n".into()),
            &mut st,
            &mut ctx,
        );
        flush_markdown_buffers(&mut st, &mut ctx);
        assert!(!ctx.pending_commit.contains("[AUTO_REFINE_OK]"));
        assert!(ctx.pending_commit.trim().is_empty());

        // ToolStart must flush buffered markdown BEFORE trailing thinking_buf so chronological
        // text -> thinking -> tool order never reverses.
        ctx.pending_commit.clear();
        process_stream_event(
            StreamEvent::TextDelta("Leading text before reasoning".into()),
            &mut st,
            &mut ctx,
        );
        process_stream_event(
            StreamEvent::ThinkingDelta("trailing thought before tool".into()),
            &mut st,
            &mut ctx,
        );
        process_stream_event(
            StreamEvent::ToolStart {
                call_id: "c_order".into(),
                name: "read_file".into(),
                args_preview: "path=foo.rs".into(),
            },
            &mut st,
            &mut ctx,
        );
        let text_pos = ctx
            .pending_commit
            .find("Leading text before reasoning")
            .unwrap_or(usize::MAX);
        let trailing_think_pos = ctx.pending_commit.find("thought").unwrap_or(usize::MAX);
        assert!(
            text_pos < trailing_think_pos && trailing_think_pos < usize::MAX,
            "ToolStart must commit buffered text BEFORE trailing thinking: {}",
            ctx.pending_commit
        );
    }

    #[test]
    fn plain_stream_handler_emits_milestones_separates_turns_and_strips_sentinel() {
        let mut st = PlainReplStreamState::default();
        let mut buf: Vec<u8> = Vec::new();

        handle_plain_stream_event(StreamEvent::TurnStart { turn: 1 }, &mut st, &mut buf);
        handle_plain_stream_event(
            StreamEvent::TextDelta("First turn text".into()),
            &mut st,
            &mut buf,
        );
        handle_plain_stream_event(
            StreamEvent::ToolStart {
                call_id: "c1".into(),
                name: "grep_search".into(),
                args_preview: "pattern=foo".into(),
            },
            &mut st,
            &mut buf,
        );
        handle_plain_stream_event(
            StreamEvent::ToolEnd {
                call_id: "c1".into(),
                name: "grep_search".into(),
                ok: true,
                blocked_by: None,
                elapsed_ms: 15,
                summary: "ok".into(),
                diff: None,
                output_preview: None,
                output_full: None,
                output_lines: 1,
            },
            &mut st,
            &mut buf,
        );
        handle_plain_stream_event(
            StreamEvent::Compaction {
                before_tokens: 12_000,
                after_tokens: 4_000,
                summary_preview: "compacted".into(),
            },
            &mut st,
            &mut buf,
        );
        handle_plain_stream_event(
            StreamEvent::SwarmUpdate {
                swarm_id: "sw_1".into(),
                kind: "worker_spawned".into(),
                actor: "author-1".into(),
                summary: "Spawned worker".into(),
            },
            &mut st,
            &mut buf,
        );
        handle_plain_stream_event(
            StreamEvent::GoalProgress {
                round: 1,
                max_rounds: 5,
                status: "continuing".into(),
                summary: "Working".into(),
            },
            &mut st,
            &mut buf,
        );
        handle_plain_stream_event(StreamEvent::TurnStart { turn: 2 }, &mut st, &mut buf);
        handle_plain_stream_event(StreamEvent::TextDelta("[AUTO_".into()), &mut st, &mut buf);
        handle_plain_stream_event(
            StreamEvent::TextDelta("REFINE_OK] Second".into()),
            &mut st,
            &mut buf,
        );
        handle_plain_stream_event(StreamEvent::TurnStart { turn: 3 }, &mut st, &mut buf);
        handle_plain_stream_event(StreamEvent::TextDelta("Third".into()), &mut st, &mut buf);
        flush_plain_stream_state(&mut st, &mut buf);

        let rendered = String::from_utf8(buf).expect("utf-8 output");
        assert!(rendered.contains("First turn text\n[tool] grep_search (pattern=foo)\n"));
        assert!(rendered.contains("[tool] grep_search ok (15ms)\n"));
        assert!(rendered.contains("[compaction]"));
        assert!(rendered.contains("[swarm] author-1 (worker_spawned): Spawned worker\n"));
        assert!(rendered.contains("[goal] round 1/5 (continuing): Working\n"));
        assert!(rendered.contains("Second\nThird\n"));
        assert!(!rendered.contains("[AUTO_REFINE_OK]"));
        assert!(st.streamed_any);
    }
}
