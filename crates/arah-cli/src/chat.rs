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

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::{Value, json};
use tokio::sync::watch;

use arah_config::{LoadOptions, ProviderConfig, load_config, normalize_profile_name};
use arah_core::{
    ContextManager, LlmProvider, SessionStore, StreamEvent, build_provider,
    load_saved_credentials_map, probe_all_byos_clis,
};
use arah_remote::RunningDaemon;
use arah_tape::ProofCarryingBundle;
use arah_tui::{
    AutocompletePopup, BRAILLE_SPINNER, BannerGroup, CompletionTrigger, ComposerState, DetailLevel,
    DockBanner, DockFrame, FooterSegment, InlineDock, KeyDispatch, KeybindRouter, LineInputState,
    NonBlockingRenderer, ProofTier, ResolvedTheme, SelectItem, SelectorState, SemanticTone,
    TerminalGuard, build_composer_dock_frame_rich, builtin_slash_commands, display_width,
    emergency_restore_terminal, ghost_arg_hint, normalize_crlf, osc7_cwd, osc8_hyperlink,
    osc9_4_progress, osc52_clipboard_text, osc7501_program_status, render_compact_header,
    render_context_bar, render_markdown, render_thinking_block, render_tool_card,
    render_unified_diff, render_user_message, run_inline_selector, sanitize_paste_text,
    terminal_size_clamped, truncate_to_width,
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

/// In-memory cached TUI chrome snapshot — guarantees ZERO disk, JSON, SHA-256, or SQLite I/O
/// inside the 120ms interactive paint & keystroke loop!
struct ChromeSnapshot {
    provider: ProviderConfig,
    provider_ready: bool,
    tape_drops: usize,
    proof_tier: ProofTier,
    pending_gates: usize,
    top_pending_gate: Option<(String, String)>,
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
        Self {
            provider,
            provider_ready,
            tape_drops,
            proof_tier,
            pending_gates,
            top_pending_gate,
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

/// Full raw-mode inline-viewport interactive TUI session (`arah-agent` / `arah-agent chat`).
pub async fn run_interactive_tui(app: Arc<ArahAgentApp>) -> Result<()> {
    let guard = TerminalGuard::enter()?;
    let term_stop = spawn_termination_watcher();
    let kitty_on = guard.kitty_enabled();
    let mut stdout = io::stdout();
    let mut dock = InlineDock::new();
    let mut theme = ResolvedTheme::resolve_detected(&app.config.tui.theme);
    let mut active_goal: Option<String> = None;
    let mut active_daemon: Option<RunningDaemon> = None;
    let mut last_tokens_label = String::new();
    let mut toast: Option<(String, Instant)> = None;
    let mut last_ctrl_c: Option<Instant> = None;
    let mut detail_level = DetailLevel::Details;
    let mut last_assistant_response = String::new();
    let mut last_thinking_trace = String::new();
    let mut last_diff_text = String::new();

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
        "not connected (run /login for Antigravity/Codex/Kimi sub or API key)".to_string()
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
        if let Some((_, exp)) = &toast
            && Instant::now() >= *exp
        {
            toast = None;
        }
        // Refresh cached ChromeSnapshot at most once every 4 seconds when idle (ZERO I/O on keystrokes!)
        if chrome.refreshed_at.elapsed() >= Duration::from_secs(4) {
            chrome = ChromeSnapshot::capture(&app, guard_ids.len());
        }

        let (width, term_rows) = terminal_size_clamped();
        let text_w = width.saturating_sub(4).max(1);
        let wrapped = composer.wrapped_lines(text_w);
        let (cv_row, cv_col) = composer.cursor_visual_position(text_w);

        // Attached Priority Banner Stack (t3code ComposerBannerStack: Environment above Attention!)
        let mut banners: Vec<DockBanner> = Vec::new();
        if let Some(prefix) = &pending_chord_prefix {
            banners.push(DockBanner {
                group: BannerGroup::Environment,
                tone: SemanticTone::Accent,
                badge: "CHORD".into(),
                text: format!("{prefix}> … (i inspector · t tape · c compact · Shift+R reload · q quit · Esc cancel)"),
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
        let used_chrome = 3 + vis_comp + banners.len().min(3);
        let popup_row_budget = max_dock_rows.saturating_sub(used_chrome);
        popup.set_max_visible(popup_row_budget.saturating_sub(2).clamp(2, 10));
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
        if let Some(g) = &active_goal {
            footer_left.push(FooterSegment::new(
                format!("goal:{}", truncate_to_width(g, 18)),
                SemanticTone::Accent,
                3,
            ));
        }

        let mut footer_right = Vec::new();
        if !last_tokens_label.is_empty() {
            let ratio =
                last_used_tokens as f64 / app.config.loop_cfg.context_token_budget.max(1) as f64;
            let ctx_tone = if ratio >= 0.90 {
                SemanticTone::Error
            } else if ratio >= 0.75 {
                SemanticTone::Warn
            } else {
                SemanticTone::Dim
            };
            let ctx_bar = render_context_bar(
                last_used_tokens,
                app.config.loop_cfg.context_token_budget,
                6,
            );
            footer_right.push(FooterSegment::new(ctx_bar, ctx_tone, 0));
            footer_right.push(FooterSegment::new(
                last_tokens_label.clone(),
                SemanticTone::Dim,
                2,
            ));
        } else {
            footer_right.push(FooterSegment::new(
                format!("{newline_hint} · Shift+Tab effort"),
                SemanticTone::Dim,
                2,
            ));
        }
        footer_right.push(FooterSegment::new(
            format!("Ctrl+O:{}", detail_level.label()),
            SemanticTone::Dim,
            1,
        ));

        let placeholder = if !chrome.provider_ready {
            "Type /login for Antigravity/Codex/Kimi subscription or API key, or / for commands..."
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

        let mut submitted_line: Option<String> = None;

        // Detect unbracketed multiline paste burst: >= 4 rapid keys with an EMBEDDED Enter
        // (either >= 2 Enters, or an Enter followed by additional chars — never a single trailing Enter!).
        let enter_positions: Vec<usize> = batch
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                matches!(e, Event::Key(k) if k.code == KeyCode::Enter).then_some(i)
            })
            .collect();
        let has_embedded_newline = enter_positions.len() >= 2
            || enter_positions
                .first()
                .is_some_and(|&pos| pos + 1 < batch.len());
        let is_burst_paste =
            batch.len() >= 4 && has_embedded_newline && batch.iter().all(|e| {
                matches!(
                    e,
                    Event::Key(k)
                        if (k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat)
                            && (matches!(k.code, KeyCode::Char(_) | KeyCode::Enter | KeyCode::Tab))
                            && !k.modifiers.contains(KeyModifiers::CONTROL)
                            && !k.modifiers.contains(KeyModifiers::ALT)
                )
            });

        if is_burst_paste {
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
                            pending_chord_prefix = None;
                            continue;
                        }
                        match keybinds.feed(&tok, |_| true) {
                            KeyDispatch::PendingChord { prefix } => {
                                pending_chord_prefix = Some(prefix);
                                continue;
                            }
                            KeyDispatch::Triggered { actions, .. } => {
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
                                continue;
                            }
                            KeyDispatch::Ignored => {
                                pending_chord_prefix = None;
                            }
                        }
                    }

                    match (k.code, k.modifiers) {
                        // Direct TUI accelerators (Ctrl+O detail tier, Ctrl+M model, Shift+Tab effort, Ctrl+S stash, Ctrl+Z undo, Ctrl+Y yank)
                        (KeyCode::Char('o'), KeyModifiers::CONTROL) => {
                            detail_level = detail_level.next();
                            if detail_level != DetailLevel::Compact
                                && !last_thinking_trace.is_empty()
                            {
                                let max_l = if detail_level == DetailLevel::Expanded {
                                    40
                                } else {
                                    8
                                };
                                dock.commit_above(
                                    &mut stdout,
                                    &render_thinking_block(
                                        &theme,
                                        &last_thinking_trace,
                                        max_l,
                                        width,
                                    ),
                                )?;
                            }
                            toast = Some((
                                format!("Detail view: {} (Ctrl+O to cycle)", detail_level.label()),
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
                                popup.close();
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
                                    "Press Ctrl+C again within 2s to exit (or type /quit)".into(),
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
                                apply_completion(&mut composer, &popup.trigger, &cand.insert_text);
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
                            if m.contains(KeyModifiers::SHIFT) || m.contains(KeyModifiers::ALT) =>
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
                                    submitted_line = Some(composer.submit());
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
                                        submitted_line = Some(composer.submit());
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
                                submitted_line = Some(composer.submit());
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
                }
                _ => {}
            }
            if submitted_line.is_some() {
                break;
            }
        }
        if should_exit {
            break;
        }
        if let Some(chord_cmd) = chord_dispatched_command {
            submitted_line = Some(chord_cmd);
        }

        let Some(raw_submitted) = submitted_line else {
            continue;
        };
        let line = raw_submitted.trim();
        if line.is_empty() {
            continue;
        }

        if line == "/quit" || line == "/exit" {
            dock.clear(&mut stdout)?;
            break;
        }
        // Subtle durable command echo for slash commands (modeled on prime-agent)
        if line.starts_with('/') && line != "/clear" && line != "/new" {
            dock.commit_above(
                &mut stdout,
                &format!("  {} {}", theme.dim("❯"), theme.accent(line)),
            )?;
        }
        if line == "/clear" {
            dock.clear(&mut stdout)?;
            let _ = write!(stdout, "\x1b[2J\x1b[H");
            let _ = stdout.flush();
            toast = Some((
                "Cleared viewport · session context retained (/new for fresh session)".into(),
                Instant::now() + Duration::from_secs(3),
            ));
            continue;
        }
        if line == "/new" {
            match app.switch_session(None) {
                Ok(new_id) => {
                    dock.clear(&mut stdout)?;
                    let _ = write!(stdout, "\x1b[2J\x1b[H");
                    let _ = stdout.flush();
                    last_used_tokens = 0;
                    last_tokens_label.clear();
                    last_assistant_response.clear();
                    last_thinking_trace.clear();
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
            }
            continue;
        }
        if line == "/hotkeys" {
            let mut hk = format!(
                "\n  {}\n",
                theme.bold("Active Keyboard Shortcuts & Ghostty Chords")
            );
            hk.push_str(&format!(
                "  {}  {}\n",
                theme.accent("Ctrl+O            "),
                theme.muted("Cycle detail tier (compact -> details -> expanded)")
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
                theme.accent(&active_leader_key)
            ));
            for (chord, act) in keybinds.list_bindings() {
                hk.push_str(&format!(
                    "  {}  {}\n",
                    theme.accent(&format!("{chord:<18}")),
                    theme.muted(&act.action)
                ));
            }
            dock.commit_above(&mut stdout, &hk)?;
            continue;
        }
        if line == "/effort" || line.starts_with("/effort ") {
            let arg = line
                .strip_prefix("/effort")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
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
            continue;
        }
        if line == "/mcp-setup" || line.starts_with("/mcp-setup ") {
            let arg = line
                .strip_prefix("/mcp-setup")
                .unwrap_or("")
                .trim()
                .to_string();
            let target = if arg.is_empty() {
                let items = vec![
                    SelectItem { id: "antigravity".into(), label: "Google Antigravity (agy / App / IDE)".into(), badge: "Official MCP".into(), description: "Writes .agents/mcp_config.json + Arah SKILL.md so Antigravity uses your subscription + arah-agent tools".into() },
                    SelectItem { id: "claude".into(), label: "Claude Code CLI".into(), badge: "Pro/Max Safe".into(), description: "Writes .mcp.json + Arah SKILL.md for compliant native Claude Code usage".into() },
                    SelectItem { id: "codex".into(), label: "OpenAI Codex CLI".into(), badge: "ChatGPT Sub".into(), description: "Writes .codex/config.toml [mcp_servers.arah_agent] + Arah SKILL.md".into() },
                    SelectItem { id: "kimi".into(), label: "Kimi Code CLI".into(), badge: "Kimi Sub".into(), description: "Writes .kimi/mcp.json + Arah SKILL.md".into() },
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
            continue;
        }
        if line == "/diff" || line.starts_with("/diff ") {
            let path = line.strip_prefix("/diff").unwrap_or("").trim();
            let diff = app.workspace_git_diff(if path.is_empty() { None } else { Some(path) });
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
                dock.commit_above(
                    &mut stdout,
                    &render_unified_diff(&theme, label, &diff, width),
                )?;
            }
            continue;
        }
        if line == "/copy" || line.starts_with("/copy ") {
            let what = line
                .strip_prefix("/copy")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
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
                    &format!("  {} Nothing to copy yet (try `/copy last`, `/copy code`, or `/copy diff`).", theme.warn("!")),
                )?;
            }
            continue;
        }
        if line == "/context" {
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
            let cm = ContextManager::new(
                "arah-agent context inspection",
                app.config.loop_cfg.context_token_budget,
                app.config.loop_cfg.compaction_trigger_ratio,
            );
            let built = cm.build_context(&hist, None, &live_uids);
            let bar = render_context_bar(
                built.estimated_tokens,
                app.config.loop_cfg.context_token_budget,
                12,
            );
            let mut out = format!("\n  {}\n", theme.bold("Context Window Breakdown"));
            out.push_str(&format!(
                "  ├── Budget:   {bar} ({} / {} est tokens)\n",
                built.estimated_tokens, app.config.loop_cfg.context_token_budget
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
                "  └── Tools:    {} registered ({} monotonic guards)\n",
                tool_specs.len(),
                guard_ids.len()
            ));
            dock.commit_above(&mut stdout, &out)?;
            continue;
        }
        if line == "/help" {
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
                        theme.muted(&cmd.description)
                    ));
                }
            }
            help.push_str(&format!(
                "\n  {}\n",
                theme.dim(&format!(
                    "Shortcuts: / commands · @ files · $ skills · # tape · Ctrl+O detail · Shift+Tab effort · Ctrl+S stash · /hotkeys · {newline_hint}"
                ))
            ));
            dock.commit_above(&mut stdout, &help)?;
            continue;
        }
        if line == "/login" || line.starts_with("/login ") {
            let sub = line.strip_prefix("/login").unwrap_or("").trim();
            let cur = app.current_provider();
            if sub == "status" {
                let statuses = provider_auth_status_list(&cur.name);
                let mut block = format!("\n  {}\n", theme.bold("Provider Authentication Status"));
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
                        "env" => theme.ok(&format!("env ({})", st.fingerprint.unwrap_or_default())),
                        "saved" => {
                            theme.ok(&format!("saved ({})", st.fingerprint.unwrap_or_default()))
                        }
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
            } else if sub == "logout" {
                let _ = run_interactive_logout(&mut stdout, &mut dock, &mut theme)?;
                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
            } else if let Some(rest) = sub.strip_prefix("logout ") {
                let target = rest.trim();
                if let Some(p) = find_preset(target) {
                    if !p.default_env_key.is_empty() && remove_credential(p.default_env_key)? {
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
            continue;
        }
        if line == "/model" || line.starts_with("/model ") {
            let direct = line.strip_prefix("/model").unwrap_or("").trim();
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
                match run_interactive_model_picker(&mut stdout, &mut dock, &mut theme, &cur).await {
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
            continue;
        }
        if line == "/theme" || line.starts_with("/theme ") {
            let target = line.strip_prefix("/theme").unwrap_or("").trim();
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
            continue;
        }
        if line == "/profile" || line.starts_with("/profile ") {
            let target = line.strip_prefix("/profile").unwrap_or("").trim();
            let chosen_prof = if !target.is_empty() {
                Some(normalize_profile_name(target))
            } else {
                let items = vec![
                    SelectItem {
                        id: "core".into(),
                        label: "core".into(),
                        badge: "Bare".into(),
                        description: "Standalone verification-first harness (no Arah/Demotic)"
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
                        description: "98-tool AgentToolbox, 56 Lean-4 proofs, 14 SHA-256 oracles"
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
            continue;
        }
        if line == "/verify" {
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
            continue;
        }
        if line == "/gates" {
            match app.services.dag.list_gates(None) {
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
            }
            continue;
        }
        if line == "/guards" {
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
                for g in &guard_ids {
                    block.push_str(&format!(
                        "  {} {}\n",
                        theme.ok("🔒"),
                        theme.paint(&theme.fg_sgr, g)
                    ));
                }
            }
            dock.commit_above(&mut stdout, &block)?;
            continue;
        }
        if line == "/proof" || line.starts_with("/proof ") {
            let arg = line.strip_prefix("/proof").unwrap_or("").trim();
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
                        dock.commit_above(&mut stdout, &out)?;
                    }
                    Err(e) => dock.commit_above(
                        &mut stdout,
                        &format!("  {} Failed reading bundle: {e}", theme.error("✗")),
                    )?,
                }
            }
            continue;
        }
        if line == "/doctor" {
            let report = app.doctor_report().await;
            dock.commit_above(&mut stdout, &format_doctor_summary(&theme, &report))?;
            continue;
        }
        if line == "/inspect" || line == "/inspect --json" {
            let summary = app.inspect_summary().await;
            if line.ends_with("--json") {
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
                let mut out = format!("\n  {}\n", theme.bold("Workspace Harness Inspection"));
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
            continue;
        }
        // Interactive `/sessions` picker -> hot-switches active session in place!
        if line == "/sessions" {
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
                        description: "Create a fresh JSONL session in this workspace".into(),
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
                                last_thinking_trace.clear();
                                last_diff_text.clear();
                                chrome = ChromeSnapshot::capture(&app, guard_ids.len());
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} Active session switched to {}",
                                        theme.ok("✓"),
                                        theme.accent(&new_id)
                                    ),
                                )?;
                            }
                            Err(e) => dock.commit_above(
                                &mut stdout,
                                &format!("  {} Session switch error: {e}", theme.error("✗")),
                            )?,
                        }
                    }
                }
                Err(e) => dock.commit_above(
                    &mut stdout,
                    &format!("  {} Sessions error: {e}", theme.error("✗")),
                )?,
            }
            continue;
        }
        // Interactive `/tools` picker (or filtered list) -> prefills `/tool <name> ` into composer!
        if line == "/tools" || line.starts_with("/tools ") {
            let q = line.strip_prefix("/tools").unwrap_or("").trim();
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
            continue;
        }
        if line == "/tool" || line.starts_with("/tool ") {
            let trimmed = line.strip_prefix("/tool").unwrap_or("").trim();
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
            let parsed_args: Value =
                match serde_json::from_str(if args_raw.is_empty() { "{}" } else { args_raw }) {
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
            let card = render_tool_card(
                &theme,
                name,
                out.ok,
                out.blocked_by.as_deref(),
                out.elapsed_ms,
                out.error.as_deref().unwrap_or("ok"),
                w,
            );
            dock.commit_above(&mut stdout, &card)?;
            if let Some(diff) = out.output.get("diff").and_then(Value::as_str) {
                let p = out
                    .output
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("file");
                last_diff_text = diff.to_string();
                dock.commit_above(&mut stdout, &render_unified_diff(&theme, p, diff, w))?;
            } else {
                dock.commit_above(&mut stdout, &serde_json::to_string_pretty(&out.output)?)?;
            }
            chrome = ChromeSnapshot::capture(&app, guard_ids.len());
            continue;
        }
        if line == "/vfs" || line.starts_with("/vfs ") {
            let uri = line.strip_prefix("/vfs").unwrap_or("").trim();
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
            continue;
        }
        if line == "/branch" || line.starts_with("/branch ") {
            let entry_arg = line.strip_prefix("/branch").unwrap_or("").trim();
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
                match app.session.write() {
                    Ok(mut s) => match s.branch_from(&entry_id) {
                        Ok(()) => {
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
                    },
                    Err(_) => dock.commit_above(
                        &mut stdout,
                        &format!("  {} Session lock poisoned", theme.error("✗")),
                    )?,
                }
            }
            continue;
        }
        if line == "/tier" || line.starts_with("/tier ") {
            let arg = line
                .strip_prefix("/tier")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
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
            continue;
        }
        if line == "/compact" {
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
            continue;
        }
        if line == "/refine" || line.starts_with("/refine ") {
            let trimmed = line.strip_prefix("/refine").unwrap_or("").trim();
            if let Some((key, val)) = trimmed.split_once(char::is_whitespace) {
                if let Ok(mut c) = app.services.continual.write() {
                    match c.refine(key.trim(), val.trim(), true, "interactive /refine") {
                        Ok(rev) => dock.commit_above(
                            &mut stdout,
                            &format!(
                                "  {} Committed refinement {} (`{}` = `{}`)",
                                theme.ok("✓"),
                                theme.accent(&rev.revision_id),
                                key.trim(),
                                truncate_to_width(val.trim(), 56)
                            ),
                        )?,
                        Err(e) => dock.commit_above(
                            &mut stdout,
                            &format!("  {} Refine error: {e}", theme.error("✗")),
                        )?,
                    }
                }
            } else {
                dock.commit_above(
                    &mut stdout,
                    &format!("  {}", theme.muted("Usage: /refine <key> <value>")),
                )?;
            }
            continue;
        }
        if line == "/rollback" || line.starts_with("/rollback ") {
            let rev_id = line.strip_prefix("/rollback").unwrap_or("").trim();
            if rev_id.is_empty() {
                dock.commit_above(
                    &mut stdout,
                    &format!("  {}", theme.muted("Usage: /rollback <revision_id>")),
                )?;
                continue;
            }
            if let Ok(mut c) = app.services.continual.write() {
                match c.rollback(rev_id) {
                    Ok(rev) => dock.commit_above(
                        &mut stdout,
                        &format!(
                            "  {} Rolled back to revision {}",
                            theme.ok("✓"),
                            theme.accent(&rev.revision_id)
                        ),
                    )?,
                    Err(e) => dock.commit_above(
                        &mut stdout,
                        &format!("  {} Rollback error: {e}", theme.error("✗")),
                    )?,
                }
            }
            continue;
        }
        if line == "/subagents" {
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
                let mut out = format!("\n  {}\n", theme.bold("Subagents & Coalesced Inbox"));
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
            continue;
        }
        if line == "/goal" || line.starts_with("/goal ") {
            let g = line.strip_prefix("/goal").unwrap_or("").trim();
            if g.is_empty() {
                dock.commit_above(
                    &mut stdout,
                    &format!("  {} Active goal: {:?}", theme.accent("·"), active_goal),
                )?;
            } else if g.eq_ignore_ascii_case("clear") {
                active_goal = None;
                dock.commit_above(
                    &mut stdout,
                    &format!("  {} Cleared active goal", theme.ok("✓")),
                )?;
            } else {
                active_goal = Some(g.to_string());
                dock.commit_above(&mut stdout, &format!("  {} Goal set: {g}", theme.ok("✓")))?;
            }
            continue;
        }
        if line == "/reload" {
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
            continue;
        }
        if line == "/daemon" {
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
            continue;
        }
        if line.starts_with('/') {
            dock.commit_above(
                &mut stdout,
                &format!(
                    "  {} Unknown command '{line}'. Type / to browse available commands.",
                    theme.warn("!")
                ),
            )?;
            continue;
        }

        let live_prov_cfg = app.current_provider();
        if !provider_is_ready(&live_prov_cfg) {
            // P0-4 Fix: NEVER discard the user's typed draft when unconfigured!
            composer.set_text(line);
            dock.commit_above(
                &mut stdout,
                &format!(
                    "  {} No provider connected yet (draft preserved below). Run {} to use Antigravity/Codex/Kimi subscriptions, OpenRouter PKCE, or an API key.",
                    theme.warn("!"),
                    theme.accent("/login")
                ),
            )?;
            continue;
        }

        // Single canonical `@file` / `$skill` / `#anchor` expansion (banners always match payload 100%!)
        dock.commit_above(&mut stdout, &render_user_message(&theme, line))?;

        let (augmented_prompt, attached_files) = app.expand_prompt_mentions_with_meta(line).await;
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
                composer.set_text(line);
                dock.commit_above(
                    &mut stdout,
                    &format!(
                        "  {} Provider error: {e} (draft preserved; run /login to fix)",
                        theme.error("✗")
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
        let stream_sink: arah_core::StreamSink = Arc::new(move |ev: StreamEvent| {
            let _ = ev_tx.send(ev);
        });
        let (abort_tx, abort_rx) = watch::channel(false);
        let live_steer = Arc::new(Mutex::new(VecDeque::<String>::new()));
        let live_follow = Arc::new(Mutex::new(VecDeque::<String>::new()));
        let app_turn = Arc::clone(&app);
        let goal_owned = active_goal.clone();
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
        let mut spin_i = 0usize;
        let mut thinking_buf = String::new();
        let mut active_tool: Option<(String, String)> = None;
        let mut live_line_buf = String::new();
        let mut block_buf = String::new();
        let mut in_fence = false;
        let mut in_table = false;
        let mut committed_any_stream_lines = false;
        let mut committed_tool_cards = 0usize;
        let mut committed_inline_diffs = 0usize;
        let mut cancel_requested = false;
        let mut cancelled = false;
        let mut mid_composer = LineInputState::new("");

        let turn_res = loop {
            if term_stop.load(Ordering::SeqCst) {
                let _ = abort_tx.send(true);
                handle.abort();
                cancelled = true;
                break handle.await;
            }
            let (w, _) = terminal_size_clamped();
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    StreamEvent::TurnStart { turn } => {
                        // Flush any trailing partial text from the previous turn before resetting buffers!
                        if turn > 1 {
                            if !live_line_buf.trim().is_empty() {
                                block_buf.push_str(&std::mem::take(&mut live_line_buf));
                            }
                            if !block_buf.trim().is_empty() {
                                let rem = std::mem::take(&mut block_buf);
                                dock.commit_above(&mut stdout, &render_markdown(&theme, &rem, w))?;
                            }
                            committed_any_stream_lines = false;
                        }
                        live_line_buf.clear();
                        block_buf.clear();
                        in_fence = false;
                        in_table = false;
                        active_tool = None;
                    }
                    StreamEvent::ThinkingDelta(t) => {
                        thinking_buf.push_str(&t);
                    }
                    StreamEvent::TextDelta(t) => {
                        live_line_buf.push_str(&t);
                        while let Some(nl) = live_line_buf.find('\n') {
                            let settled_line = live_line_buf[..nl].to_string();
                            live_line_buf.drain(..=nl);
                            let trimmed_l = settled_line.trim_start();
                            if trimmed_l.starts_with("```") {
                                if in_table && !block_buf.is_empty() {
                                    let tbl = std::mem::take(&mut block_buf);
                                    in_table = false;
                                    dock.commit_above(
                                        &mut stdout,
                                        &render_markdown(&theme, &tbl, w),
                                    )?;
                                    committed_any_stream_lines = true;
                                }
                                block_buf.push_str(&settled_line);
                                block_buf.push('\n');
                                if in_fence {
                                    in_fence = false;
                                    let blk = std::mem::take(&mut block_buf);
                                    dock.commit_above(
                                        &mut stdout,
                                        &render_markdown(&theme, &blk, w),
                                    )?;
                                    committed_any_stream_lines = true;
                                } else {
                                    in_fence = true;
                                }
                                continue;
                            }
                            if in_fence {
                                block_buf.push_str(&settled_line);
                                block_buf.push('\n');
                                continue;
                            }
                            if trimmed_l.starts_with('|') && trimmed_l.contains('|') {
                                in_table = true;
                                block_buf.push_str(&settled_line);
                                block_buf.push('\n');
                                continue;
                            }
                            if in_table && !block_buf.is_empty() {
                                let tbl = std::mem::take(&mut block_buf);
                                in_table = false;
                                dock.commit_above(&mut stdout, &render_markdown(&theme, &tbl, w))?;
                            }
                            let rendered = render_markdown(&theme, &settled_line, w)
                                .trim_end_matches('\n')
                                .to_string();
                            dock.commit_above(&mut stdout, &rendered)?;
                            committed_any_stream_lines = true;
                        }
                    }
                    StreamEvent::ToolCallDelta { name: Some(n), .. } => {
                        if !n.is_empty() {
                            active_tool = Some((n, String::new()));
                        }
                    }
                    StreamEvent::ToolCallDelta { .. } => {}
                    StreamEvent::ToolStart {
                        name, args_preview, ..
                    } => {
                        if !block_buf.is_empty() {
                            let blk = std::mem::take(&mut block_buf);
                            in_fence = false;
                            in_table = false;
                            dock.commit_above(&mut stdout, &render_markdown(&theme, &blk, w))?;
                            committed_any_stream_lines = true;
                        }
                        if !live_line_buf.trim().is_empty() {
                            let rem = std::mem::take(&mut live_line_buf);
                            dock.commit_above(&mut stdout, &render_markdown(&theme, &rem, w))?;
                            committed_any_stream_lines = true;
                        }
                        active_tool = Some((name, args_preview));
                    }
                    StreamEvent::ToolEnd {
                        name,
                        ok,
                        blocked_by,
                        elapsed_ms,
                        summary,
                        diff,
                        output_preview,
                        ..
                    } => {
                        active_tool = None;
                        let card = render_tool_card(
                            &theme,
                            &name,
                            ok,
                            blocked_by.as_deref(),
                            elapsed_ms,
                            &summary,
                            w,
                        );
                        dock.commit_above(&mut stdout, &card)?;
                        committed_tool_cards += 1;
                        if detail_level != DetailLevel::Compact
                            && let Some(d) = diff
                        {
                            last_diff_text = d.clone();
                            dock.commit_above(
                                &mut stdout,
                                &render_unified_diff(&theme, &name, &d, w),
                            )?;
                            committed_inline_diffs += 1;
                        }
                        if detail_level == DetailLevel::Expanded
                            && let Some(op) = output_preview
                        {
                            dock.commit_above(
                                &mut stdout,
                                &format!(
                                    "    {} {}",
                                    theme.dim("out:"),
                                    theme.muted(&truncate_to_width(&op, w.saturating_sub(10)))
                                ),
                            )?;
                        }
                    }
                }
            }
            if handle.is_finished() {
                break handle.await;
            }
            let sp = BRAILLE_SPINNER[spin_i % BRAILLE_SPINNER.len()];
            spin_i += 1;
            let secs = started.elapsed().as_secs_f32();
            let mut status_lines = Vec::new();
            if !live_line_buf.trim().is_empty() {
                let tail = truncate_to_width(live_line_buf.trim(), w.saturating_sub(4));
                status_lines.push(format!("  {}", theme.paint(&theme.fg_sgr, &tail)));
            }
            let steer_n = live_steer.lock().map(|q| q.len()).unwrap_or(0);
            let follow_n = live_follow.lock().map(|q| q.len()).unwrap_or(0);
            let queue_tag = match (steer_n, follow_n) {
                (0, 0) => String::new(),
                (s, 0) => format!(" · {s} steer queued"),
                (0, f) => format!(" · {f} follow-up queued"),
                (s, f) => format!(" · {s} steer · {f} queued"),
            };
            let detail = if cancel_requested {
                format!("Cancelling cleanly… · {secs:.1}s  (Ctrl+C again to force stop)")
            } else if let Some((tname, targs)) = &active_tool {
                if targs.is_empty() {
                    format!("Running {tname} · {secs:.1}s{queue_tag}  (Ctrl+O view · Esc cancel)")
                } else {
                    format!(
                        "Running {tname} {} · {secs:.1}s{queue_tag}  (Ctrl+O view · Esc cancel)",
                        truncate_to_width(targs, 32)
                    )
                }
            } else if !thinking_buf.is_empty()
                && !committed_any_stream_lines
                && live_line_buf.is_empty()
            {
                format!(
                    "Thinking ({} chars) · {secs:.1}s{queue_tag}  (Ctrl+O {} · Esc cancel)",
                    thinking_buf.chars().count(),
                    detail_level.label()
                )
            } else {
                format!(
                    "Working · {secs:.1}s{queue_tag}  (Ctrl+O {} · Esc cancel)",
                    detail_level.label()
                )
            };
            let status_row = truncate_to_width(&detail, w.saturating_sub(6));
            status_lines.push(format!(
                "  {} {}",
                theme.accent(sp),
                theme.muted(&status_row)
            ));

            // Live mid-turn composer row: Enter steers active turn, Alt+Enter/Ctrl+J queues follow-up!
            let steer_prefix = "  steer ❯ ";
            let prefix_w = display_width(steer_prefix);
            let max_in_w = w.saturating_sub(prefix_w + 2).max(4);
            let input_row_idx = status_lines.len();
            let (shown_in, caret_off) = if mid_composer.is_empty() {
                (
                    truncate_to_width(
                        "type to steer live (Enter steer · Alt+Enter queue follow-up)",
                        max_in_w,
                    ),
                    0,
                )
            } else {
                mid_composer.visible_window(mid_composer.text(), max_in_w)
            };
            let in_sgr = if mid_composer.is_empty() {
                &theme.dim_sgr
            } else {
                &theme.fg_sgr
            };
            status_lines.push(format!(
                "{}{}",
                theme.paint(&theme.accent_sgr, steer_prefix),
                theme.paint(in_sgr, &shown_in)
            ));
            let caret_col = (prefix_w + caret_off).min(w.saturating_sub(1));
            dock.paint(
                &mut stdout,
                &DockFrame {
                    lines: status_lines,
                    cursor: Some((input_row_idx, caret_col)),
                },
            )?;
            if event::poll(Duration::from_millis(30))? {
                match event::read()? {
                    Event::Key(k)
                        if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat =>
                    {
                        match (k.code, k.modifiers) {
                            (KeyCode::Char('o'), KeyModifiers::CONTROL) => {
                                detail_level = detail_level.next();
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} Detail view: {} (live)",
                                        theme.accent("·"),
                                        detail_level.label()
                                    ),
                                )?;
                                if detail_level != DetailLevel::Compact && !thinking_buf.is_empty()
                                {
                                    let max_l = if detail_level == DetailLevel::Expanded {
                                        24
                                    } else {
                                        6
                                    };
                                    dock.commit_above(
                                        &mut stdout,
                                        &render_thinking_block(&theme, &thinking_buf, max_l, w),
                                    )?;
                                }
                            }
                            (KeyCode::Esc, _) if !mid_composer.is_empty() => {
                                mid_composer.clear();
                            }
                            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                if !cancel_requested {
                                    // Stage 1: cooperative cancel (never freezes UI!)
                                    let _ = abort_tx.send(true);
                                    cancel_requested = true;
                                    cancelled = true;
                                } else {
                                    // Stage 2: force-abort stalled subprocess immediately!
                                    handle.abort();
                                    cancelled = true;
                                    break handle.await;
                                }
                            }
                            (KeyCode::Enter, m)
                                if (m.contains(KeyModifiers::ALT)
                                    || m.contains(KeyModifiers::SHIFT))
                                    && !mid_composer.text().trim().is_empty() =>
                            {
                                let msg = mid_composer.text().trim().to_string();
                                mid_composer.clear();
                                if let Ok(mut q) = live_follow.lock() {
                                    q.push_back(msg.clone());
                                }
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} {}",
                                        theme.accent("↪ queued:"),
                                        theme.muted(&truncate_to_width(&msg, w.saturating_sub(14)))
                                    ),
                                )?;
                            }
                            (KeyCode::Char('j'), KeyModifiers::CONTROL)
                                if !mid_composer.text().trim().is_empty() =>
                            {
                                let msg = mid_composer.text().trim().to_string();
                                mid_composer.clear();
                                if let Ok(mut q) = live_follow.lock() {
                                    q.push_back(msg.clone());
                                }
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} {}",
                                        theme.accent("↪ queued:"),
                                        theme.muted(&truncate_to_width(&msg, w.saturating_sub(14)))
                                    ),
                                )?;
                            }
                            (KeyCode::Enter, KeyModifiers::NONE)
                                if !mid_composer.text().trim().is_empty() =>
                            {
                                let msg = mid_composer.text().trim().to_string();
                                mid_composer.clear();
                                if let Ok(mut q) = live_steer.lock() {
                                    q.push_back(msg.clone());
                                }
                                dock.commit_above(
                                    &mut stdout,
                                    &format!(
                                        "  {} {}",
                                        theme.warn("↪ steer:"),
                                        theme.muted(&truncate_to_width(&msg, w.saturating_sub(14)))
                                    ),
                                )?;
                            }
                            (KeyCode::Left, _) | (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
                                mid_composer.move_left();
                            }
                            (KeyCode::Right, _) | (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
                                mid_composer.move_right();
                            }
                            (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
                                mid_composer.move_home();
                            }
                            (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                                mid_composer.move_end();
                            }
                            (KeyCode::Backspace, _) => mid_composer.backspace(),
                            (KeyCode::Delete, _) | (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                                mid_composer.delete_forward();
                            }
                            (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                                mid_composer.delete_word_backward();
                            }
                            (KeyCode::Char('u'), KeyModifiers::CONTROL) => mid_composer.clear(),
                            (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                                mid_composer.kill_to_end();
                            }
                            (KeyCode::Char(c), m)
                                if !m.contains(KeyModifiers::CONTROL)
                                    && !m.contains(KeyModifiers::ALT) =>
                            {
                                mid_composer.insert_char(c);
                            }
                            _ => {}
                        }
                    }
                    Event::Paste(raw) => {
                        let clean = sanitize_paste_text(&raw)
                            .lines()
                            .collect::<Vec<_>>()
                            .join(" ");
                        mid_composer.insert_str(&clean);
                    }
                    Event::Resize(nw, _) => dock.handle_resize(nw as usize),
                    _ => {}
                }
            }
        };
        // Preserve any unsent text typed in mid_composer into the main composer so zero keystrokes are lost!
        if !mid_composer.is_empty() && composer.is_empty() {
            composer.set_text(mid_composer.text());
        }

        // Save thinking trace for Ctrl+O inspection & emit excerpt in Details/Expanded mode
        let (w, _) = terminal_size_clamped();
        if !thinking_buf.is_empty() {
            last_thinking_trace = thinking_buf.clone();
            if !cancelled && detail_level != DetailLevel::Compact {
                let max_l = if detail_level == DetailLevel::Expanded {
                    24
                } else {
                    5
                };
                dock.commit_above(
                    &mut stdout,
                    &render_thinking_block(&theme, &thinking_buf, max_l, w),
                )?;
            }
        }

        // Drain any remaining buffered stream block/line (e.g. final table row without trailing newline)
        if !cancelled {
            if !live_line_buf.trim().is_empty() {
                block_buf.push_str(&std::mem::take(&mut live_line_buf));
            }
            if !block_buf.trim().is_empty() {
                let rem = std::mem::take(&mut block_buf);
                dock.commit_above(&mut stdout, &render_markdown(&theme, &rem, w))?;
                committed_any_stream_lines = true;
            }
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
            dock.commit_above(
                &mut stdout,
                &format!("  {} Generation cancelled cleanly.", theme.warn("!")),
            )?;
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
                    if committed_tool_cards == 0 {
                        let summary =
                            tr.error
                                .as_deref()
                                .unwrap_or(if tr.ok { "ok" } else { "error" });
                        let card = render_tool_card(
                            &theme,
                            &tr.name,
                            tr.ok,
                            tr.blocked_by.as_deref(),
                            tr.elapsed_ms,
                            summary,
                            w,
                        );
                        dock.commit_above(&mut stdout, &card)?;
                    }
                    if committed_inline_diffs == 0
                        && let Some(diff) = tr.output.get("diff").and_then(Value::as_str)
                    {
                        last_diff_text = diff.to_string();
                        let p = tr
                            .output
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or("file");
                        dock.commit_above(&mut stdout, &render_unified_diff(&theme, p, diff, w))?;
                    }
                }
                if !committed_any_stream_lines && !out.final_response.trim().is_empty() {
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
                    let cost_str = if out.usage.estimated_cost_usd > 0.0 {
                        format!(" · ${:.4}", out.usage.estimated_cost_usd)
                    } else {
                        String::new()
                    };
                    last_tokens_label = format!(
                        "{}in/{}out{cost_str}",
                        out.usage.input_tokens, out.usage.output_tokens,
                    );
                    let meta = format!(
                        "  {}\n",
                        theme.dim(&format!(
                            "{} tool(s) · {} turn(s) · ctx:{} · in:{} out:{} cache:{}{cost_str}",
                            out.tool_results.len(),
                            out.turns_executed,
                            last_used_tokens,
                            out.usage.input_tokens,
                            out.usage.output_tokens,
                            out.usage.cache_read_tokens,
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

    let choice = prompt_line(reader, writer, "Select provider [1-7] (default 1): ")?;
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
        writeln!(writer, "  {sig:<34} {}", cmd.description)?;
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
    let mut active_goal: Option<String> = None;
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
        "Type a prompt, or /help for commands (/login, /model, /theme, /tools, /tool, /inspect, /vfs, /daemon, /quit).\n"
    )?;
    writer.flush()?;

    loop {
        if let Some(g) = &active_goal {
            write!(
                writer,
                "[goal:{}] arah-agent> ",
                g.chars().take(24).collect::<String>()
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

        if line == "/quit" || line == "/exit" {
            break;
        }
        if line == "/help" {
            print_help(writer)?;
            continue;
        }
        if line == "/login status" {
            let cur = app.current_provider();
            let statuses = provider_auth_status_list(&cur.name);
            writeln!(writer, "{}", serde_json::to_string_pretty(&statuses)?)?;
            continue;
        }
        if line == "/login" {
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
            continue;
        }
        if line == "/new" {
            match app.switch_session(None) {
                Ok(new_id) => writeln!(writer, "Started fresh session: {new_id}")?,
                Err(e) => writeln!(writer, "Session error: {e}")?,
            }
            continue;
        }
        if line == "/effort" || line.starts_with("/effort ") {
            let arg = line
                .strip_prefix("/effort")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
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
            continue;
        }
        if line == "/model" || line.starts_with("/model ") {
            let arg = line.strip_prefix("/model").unwrap_or("").trim();
            let mut cur = app.current_provider();
            if arg.is_empty() {
                writeln!(writer, "Active model: {} / {}", cur.name, cur.model)?;
            } else {
                cur.model = arg.to_string();
                app.set_active_provider(cur.clone());
                let _ = persist_provider_config(&cur);
                writeln!(writer, "Active model switched to {}", cur.model)?;
            }
            continue;
        }
        if line == "/theme" || line.starts_with("/theme ") {
            let arg = line.strip_prefix("/theme").unwrap_or("").trim();
            if arg.is_empty() {
                let names: Vec<String> = ResolvedTheme::builtin_themes()
                    .into_iter()
                    .map(|t| t.name)
                    .collect();
                writeln!(writer, "Available themes: {}", names.join(", "))?;
            } else {
                let resolved = ResolvedTheme::resolve_detected(arg);
                let _ = persist_user_theme(&resolved.name);
                writeln!(writer, "Theme saved: {}", resolved.name)?;
            }
            continue;
        }
        if line == "/diff" || line.starts_with("/diff ") {
            let path = line.strip_prefix("/diff").unwrap_or("").trim();
            let diff = app.workspace_git_diff(if path.is_empty() { None } else { Some(path) });
            if diff.trim().is_empty() {
                writeln!(writer, "Working tree clean.")?;
            } else {
                writeln!(writer, "{diff}")?;
            }
            continue;
        }
        if line == "/context" {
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
            let cm = ContextManager::new(
                "arah-agent context",
                app.config.loop_cfg.context_token_budget,
                app.config.loop_cfg.compaction_trigger_ratio,
            );
            let built = cm.build_context(&hist, None, &live_uids);
            writeln!(
                writer,
                "{}",
                serde_json::to_string_pretty(&json!({
                    "history_messages": hist.len(),
                    "estimated_tokens": built.estimated_tokens,
                    "budget": app.config.loop_cfg.context_token_budget,
                    "live_tape_uids": live_uids.len(),
                }))?
            )?;
            continue;
        }
        if line == "/hotkeys" {
            let mut kb = KeybindRouter::with_defaults(&app.config.tui.leader_key);
            for (c, a) in &app.config.tui.keybinds {
                kb.bind(c, a);
            }
            for (chord, act) in kb.list_bindings() {
                writeln!(writer, "{chord:<18} = {}", act.action)?;
            }
            continue;
        }
        if line == "/mcp-setup" || line.starts_with("/mcp-setup ") {
            let target = line.strip_prefix("/mcp-setup").unwrap_or("").trim();
            if target.is_empty() {
                writeln!(writer, "Usage: /mcp-setup <antigravity|claude|codex|kimi>")?;
            } else {
                match crate::mcp::install_mcp_bridge(
                    target,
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
            continue;
        }
        if line == "/proof" || line.starts_with("/proof ") {
            let arg = line.strip_prefix("/proof").unwrap_or("").trim();
            if arg.is_empty() {
                let bundles = app.list_proof_bundles();
                writeln!(writer, "{}", serde_json::to_string_pretty(&bundles)?)?;
            } else {
                match fs::read_to_string(arg)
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
            continue;
        }
        if line == "/copy" || line.starts_with("/copy ") {
            writeln!(writer, "Clipboard copy requires an interactive TTY.")?;
            continue;
        }
        if line == "/inspect" {
            let summary = app.inspect_summary().await;
            writeln!(writer, "{}", serde_json::to_string_pretty(&summary)?)?;
            continue;
        }
        if line == "/doctor" {
            let report = app.doctor_report().await;
            writeln!(writer, "{}", serde_json::to_string_pretty(&report)?)?;
            continue;
        }
        if line == "/verify" {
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
            continue;
        }
        if line == "/gates" {
            let gates = app.services.dag.list_gates(None).unwrap_or_default();
            writeln!(writer, "{}", serde_json::to_string_pretty(&gates)?)?;
            continue;
        }
        if line == "/guards" {
            writeln!(
                writer,
                "{}",
                serde_json::to_string_pretty(&app.services.pipeline.guard_ids())?
            )?;
            continue;
        }
        if line == "/sessions" {
            match SessionStore::list_sessions(app.sessions_dir()) {
                Ok(list) => writeln!(writer, "{}", serde_json::to_string_pretty(&list)?)?,
                Err(e) => writeln!(writer, "Sessions error: {e}")?,
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("/branch") {
            let entry_id = rest.trim();
            if entry_id.is_empty() {
                writeln!(writer, "Usage: /branch <entry_id>")?;
                continue;
            }
            match app.session.write() {
                Ok(mut s) => match s.branch_from(entry_id) {
                    Ok(()) => writeln!(writer, "Branched active session head to '{entry_id}'.")?,
                    Err(e) => writeln!(writer, "Branch error: {e}")?,
                },
                Err(_) => writeln!(writer, "Session lock poisoned")?,
            }
            continue;
        }
        if line == "/tier" || line.starts_with("/tier ") {
            let arg = line
                .strip_prefix("/tier")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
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
            continue;
        }
        if line == "/compact" {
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
            continue;
        }
        if let Some(rest) = line.strip_prefix("/refine") {
            let trimmed = rest.trim();
            let Some((key, val)) = trimmed.split_once(char::is_whitespace) else {
                writeln!(writer, "Usage: /refine <key> <value>")?;
                continue;
            };
            match app.services.continual.write() {
                Ok(mut c) => match c.refine(key.trim(), val.trim(), true, "interactive /refine") {
                    Ok(rev) => writeln!(writer, "{}", serde_json::to_string_pretty(&rev)?)?,
                    Err(e) => writeln!(writer, "Refine error: {e}")?,
                },
                Err(_) => writeln!(writer, "Continual lock poisoned")?,
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("/rollback") {
            let rev_id = rest.trim();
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
            continue;
        }
        if line == "/subagents" {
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
            continue;
        }
        if line == "/tools" {
            for t in app.services.pipeline.list_specs() {
                writeln!(
                    writer,
                    "  {:<32} [{}] {}",
                    t.name, t.owner_plugin, t.description
                )?;
            }
            writeln!(writer)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("/tool") {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                writeln!(writer, "Usage: /tool <name> [json_args]")?;
                continue;
            }
            let (name, args_raw) = match trimmed.split_once(char::is_whitespace) {
                Some((n, a)) => (n.trim(), a.trim()),
                None => (trimmed, "{}"),
            };
            let parsed_args: Value =
                match serde_json::from_str(if args_raw.is_empty() { "{}" } else { args_raw }) {
                    Ok(v) => v,
                    Err(e) => {
                        writeln!(writer, "Invalid JSON arguments: {e}")?;
                        continue;
                    }
                };
            let out = app.call_tool(name, parsed_args).await;
            writeln!(writer, "{}", serde_json::to_string_pretty(&out)?)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("/vfs") {
            let uri = rest.trim();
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
            continue;
        }
        if let Some(rest) = line.strip_prefix("/goal") {
            let g = rest.trim();
            if g.is_empty() {
                writeln!(writer, "Active goal: {:?}", active_goal)?;
            } else if g.eq_ignore_ascii_case("clear") {
                active_goal = None;
                writeln!(writer, "Cleared active goal.")?;
            } else {
                active_goal = Some(g.to_string());
                writeln!(writer, "Active goal set: {g}")?;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("/profile") {
            let target = rest.trim();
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
            continue;
        }
        if line == "/reload" {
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
            continue;
        }
        if line == "/daemon" {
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
            continue;
        }
        if line.starts_with('/') {
            writeln!(
                writer,
                "Unknown command '{line}'. Type /help for available commands."
            )?;
            continue;
        }

        let active_provider_cfg = app.current_provider();
        if !provider_is_ready(&active_provider_cfg) {
            writeln!(
                writer,
                "No LLM provider configured yet. Run /login to connect DeepSeek / OpenAI / OpenRouter / Anthropic / Gemini / Ollama, or use /tool <name> to invoke tools directly."
            )?;
            continue;
        }

        let augmented = app.expand_prompt_mentions(line).await;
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
        let streamed_flag = Arc::clone(&streamed_any);
        let stream_sink: Option<arah_core::StreamSink> = if is_tty {
            Some(Arc::new(move |ev: StreamEvent| {
                if let StreamEvent::TextDelta(t) = ev {
                    streamed_flag.store(true, Ordering::Relaxed);
                    let mut out = std::io::stdout();
                    let _ = write!(out, "{t}");
                    let _ = out.flush();
                }
            }))
        } else {
            None
        };

        match app
            .run_prompt_streaming(
                &augmented,
                active_goal.as_deref(),
                Some(provider),
                stream_sink,
            )
            .await
        {
            Ok(out) => {
                renderer.clear_progress();
                if is_tty {
                    let _ = write!(writer, "{}", osc9_4_progress(0, 0));
                    if streamed_any.load(Ordering::Relaxed) {
                        let _ = writeln!(writer);
                    }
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
        app.config.loop_cfg.context_token_budget,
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
    (
        before.estimated_tokens,
        after_tokens,
        compacted.masked_observations,
        uid_list.len(),
        true,
    )
}

/// Builds a live LLM provider, resolving API keys from shell env OR saved `credentials.env`.
pub fn build_live_provider(cfg: &ProviderConfig) -> Result<Arc<dyn LlmProvider>> {
    Ok(build_provider(cfg, None)?)
}
