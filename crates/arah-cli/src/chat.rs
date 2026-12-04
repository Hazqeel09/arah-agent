//! Interactive terminal agent session (`arah-agent` / `arah-agent chat`) with:
//! - Full raw-mode inline-viewport TUI (`run_interactive_tui`) when attached to a TTY:
//!   live `/` slash-command & argument autocomplete, `@file` fuzzy completion, multiline composer,
//!   interactive arrow-key `/login`, `/model`, `/theme` (live preview!), `/profile`, streaming Markdown,
//!   tool-execution cards, unified diff view, `Esc`/`Ctrl+C` mid-stream cancellation, and RAII terminal restore.
//! - Clean deterministic line-buffered fallback (`run_interactive_chat` / `run_login_wizard`) for
//!   piped non-TTY stdin/stdout and automated tests.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::{Value, json};

use arah_config::{LoadOptions, ProviderConfig, load_config, normalize_profile_name};
use arah_core::{
    ContextManager, LlmProvider, SessionStore, StreamEvent, build_provider,
    load_saved_credentials_map,
};
use arah_remote::RunningDaemon;
use arah_tape::ProofCarryingBundle;
use arah_tui::{
    AutocompletePopup, BRAILLE_SPINNER, CompletionTrigger, ComposerState, DockFrame, InlineDock,
    NonBlockingRenderer, ResolvedTheme, SelectItem, SelectorState, TerminalGuard,
    build_composer_dock_frame, builtin_slash_commands, normalize_crlf, osc7_cwd, osc8_hyperlink,
    osc9_4_progress, osc7501_program_status, render_markdown, render_tool_card,
    render_unified_diff, render_user_message, render_welcome_header, run_inline_selector,
    terminal_size_clamped, truncate_to_width,
};

use crate::app::ArahAgentApp;
use crate::auth::{
    credentials_path as auth_credentials_path, find_preset, persist_provider_config,
    provider_auth_status_list, remove_credential, run_interactive_login,
    run_interactive_model_picker, save_credential, update_user_config_toml,
};

/// Loads saved API keys from `~/.config/arah-agent/credentials.env` (if present).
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
/// skipping heavy/hidden build directories, capped cleanly at 1200 files).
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

/// Standalone interactive TTY `/login` (`arah-agent login` when attached to a terminal).
pub async fn run_standalone_login_tui(current: &ProviderConfig, theme_name: &str) -> Result<()> {
    let _guard = TerminalGuard::enter()?;
    let mut stdout = io::stdout();
    let mut dock = InlineDock::new();
    let mut theme = ResolvedTheme::resolve_detected(theme_name);
    let _ = run_interactive_login(&mut stdout, &mut dock, &mut theme, current).await?;
    dock.clear(&mut stdout)?;
    Ok(())
}

/// Full raw-mode inline-viewport interactive TUI session (`arah-agent` / `arah-agent chat`).
pub async fn run_interactive_tui(app: Arc<ArahAgentApp>) -> Result<()> {
    let _guard = TerminalGuard::enter()?;
    let mut stdout = io::stdout();
    let mut dock = InlineDock::new();
    let mut theme = ResolvedTheme::resolve_detected(&app.config.tui.theme);
    let mut active_provider_cfg = app.config.provider.clone();
    let mut active_goal: Option<String> = None;
    let mut active_daemon: Option<RunningDaemon> = None;
    let mut last_tokens_label = String::new();
    let mut toast: Option<(String, Instant)> = None;
    let mut last_ctrl_c: Option<Instant> = None;

    // Emit Ghostty OSC 7 CWD & OSC 7501 idle status cleanly
    let _ = write!(
        stdout,
        "{}{}",
        osc7_cwd(&app.workspace.display().to_string()),
        osc7501_program_status("idle", None, None, "arah-agent", None)
    );
    let _ = stdout.flush();

    let loaded_plugins = app.loaded_plugins().await;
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
    let workspace_files = scan_workspace_files_for_completion(&app.workspace, 1200);

    let is_unconfigured = |cfg: &ProviderConfig| -> bool {
        cfg.name == "mock" || (cfg.name != "anthropic" && cfg.api_base.trim().is_empty())
    };

    let (init_w, _) = terminal_size_clamped();
    let provider_ready = !is_unconfigured(&active_provider_cfg);
    let provider_label = if provider_ready {
        format!(
            "{} · {}",
            active_provider_cfg.name, active_provider_cfg.model
        )
    } else {
        "not connected (type /login)".to_string()
    };
    let header = render_welcome_header(
        &theme,
        env!("CARGO_PKG_VERSION"),
        &app.config.profile.name,
        &app.workspace.display().to_string(),
        &loaded_plugins,
        tool_specs.len(),
        guard_ids.len(),
        &provider_label,
        provider_ready,
        init_w,
    );
    dock.commit_above(&mut stdout, &header)?;

    if let Ok(home) = std::env::var("HOME")
        && app.workspace == Path::new(&home)
    {
        dock.commit_above(
            &mut stdout,
            &format!(
                "  {} Running inside $HOME — `cd /path/to/project` for project-scoped edits & sessions.",
                theme.warn("tip:")
            ),
        )?;
    }

    let mut composer = ComposerState::new();
    let mut popup = AutocompletePopup::new(8);

    loop {
        if let Some((_, exp)) = &toast
            && Instant::now() >= *exp
        {
            toast = None;
        }

        let (width, _) = terminal_size_clamped();
        let text_w = width.saturating_sub(4).max(1);
        let wrapped = composer.wrapped_lines(text_w);
        let (cv_row, cv_col) = composer.cursor_visual_position(text_w);
        let popup_lines = popup.render_lines(width, &theme);

        let prov_short = if is_unconfigured(&active_provider_cfg) {
            "unconfigured · /login".to_string()
        } else {
            format!(
                "{} / {}",
                active_provider_cfg.name, active_provider_cfg.model
            )
        };
        let tape_drops = app
            .services
            .tape
            .read()
            .map(|t| t.live_drop_uids().len())
            .unwrap_or(0);
        let mut footer_left = format!(
            "{} · {} · {} guards",
            app.config.profile.name,
            prov_short,
            guard_ids.len()
        );
        if tape_drops > 0 {
            footer_left.push_str(&format!(" · {tape_drops} tape"));
        }
        if let Some(g) = &active_goal {
            footer_left.push_str(&format!(" · goal:{}", truncate_to_width(g, 20)));
        }
        let footer_right = if !last_tokens_label.is_empty() {
            format!("{last_tokens_label} · / commands")
        } else {
            "/ commands · @ files · Shift+Enter newline".to_string()
        };
        let placeholder = if is_unconfigured(&active_provider_cfg) {
            "Type /login to connect a provider, or / to browse commands..."
        } else {
            "Ask anything, type / for commands, or @ for workspace files..."
        };

        let frame = build_composer_dock_frame(
            width,
            &theme,
            &wrapped,
            cv_row,
            cv_col,
            composer.is_empty(),
            placeholder,
            &popup_lines,
            toast.as_ref().map(|(s, _)| s.as_str()),
            &footer_left,
            &footer_right,
        );
        dock.paint(&mut stdout, &frame)?;

        if !event::poll(Duration::from_millis(120))? {
            continue;
        }
        let ev = event::read()?;
        let mut submitted_line: Option<String> = None;

        match ev {
            Event::Key(k) if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat => {
                match (k.code, k.modifiers) {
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
                        } else if last_ctrl_c.is_some_and(|t| t.elapsed() < Duration::from_secs(2))
                        {
                            dock.clear(&mut stdout)?;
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
                    (KeyCode::Up, KeyModifiers::NONE) => {
                        if popup.is_open() {
                            popup.move_up();
                        } else {
                            composer.move_up_or_history();
                        }
                    }
                    (KeyCode::Down, KeyModifiers::NONE) => {
                        if popup.is_open() {
                            popup.move_down();
                        } else {
                            composer.move_down_or_history();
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
                    // Multiline newline bindings (Shift+Enter via Kitty, Alt+Enter, Ctrl+J)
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
                            let is_slash_trigger = matches!(
                                popup.trigger,
                                Some(CompletionTrigger::SlashCommand { .. })
                                    | Some(CompletionTrigger::SlashArg { .. })
                            );
                            apply_completion(&mut composer, &popup.trigger, &cand.insert_text);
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
                        } else if composer.text().ends_with('\\') {
                            composer.backspace();
                            composer.insert_newline();
                        } else if !composer.text().trim().is_empty() {
                            popup.close();
                            submitted_line = Some(composer.submit());
                        }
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
                    | (KeyCode::Char('b'), KeyModifiers::ALT) => {
                        composer.move_word_left();
                    }
                    (KeyCode::Right, KeyModifiers::ALT)
                    | (KeyCode::Char('f'), KeyModifiers::ALT) => {
                        composer.move_word_right();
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
                        composer.move_line_start();
                    }
                    (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                        composer.move_line_end();
                    }
                    (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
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
                    }
                    (KeyCode::Char(c), m)
                        if !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) =>
                    {
                        last_ctrl_c = None;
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
            Event::Resize(_, _) => {}
            _ => {}
        }

        let Some(raw_submitted) = submitted_line else {
            continue;
        };
        let line = raw_submitted.trim();
        if line.is_empty() {
            continue;
        }

        // Handle interactive slash commands
        if line == "/quit" || line == "/exit" {
            dock.clear(&mut stdout)?;
            break;
        }
        if line == "/clear" {
            dock.clear(&mut stdout)?;
            let _ = write!(stdout, "\x1b[2J\x1b[H");
            let _ = stdout.flush();
            continue;
        }
        if line == "/help" {
            let mut help = String::from("\n");
            for cmd in &slash_commands {
                let sig = if cmd.args_hint.is_empty() {
                    format!("/{}", cmd.name)
                } else {
                    format!("/{} {}", cmd.name, cmd.args_hint)
                };
                help.push_str(&format!(
                    "  {}  {}\n",
                    theme.paint(&theme.accent_sgr, &format!("{sig:<34}")),
                    theme.muted(&cmd.description)
                ));
            }
            help.push_str(&format!(
                "\n  {}\n",
                theme.dim("Keys: / live command palette · @ workspace files · Tab complete · Shift+Enter newline · Esc cancel")
            ));
            dock.commit_above(&mut stdout, &help)?;
            continue;
        }
        if line == "/login" || line.starts_with("/login ") {
            let sub = line.strip_prefix("/login").unwrap_or("").trim();
            if sub == "status" {
                let statuses = provider_auth_status_list(&active_provider_cfg.name);
                let mut block = format!("\n  {}\n", theme.bold("Provider Authentication Status"));
                for st in statuses {
                    let active_mark = if st.active {
                        theme.accent("▸")
                    } else {
                        " ".into()
                    };
                    let state_str = match st.source.as_str() {
                        "env" => theme.ok(&format!("env ({})", st.fingerprint.unwrap_or_default())),
                        "saved" => {
                            theme.ok(&format!("saved ({})", st.fingerprint.unwrap_or_default()))
                        }
                        "local" => theme.accent("local (no key required)"),
                        _ => theme.dim("not configured"),
                    };
                    block.push_str(&format!(
                        "  {active_mark} {:<18} {:<16} {}\n",
                        st.display_name,
                        theme.muted(&format!("[{}]", st.auth_badge)),
                        state_str
                    ));
                }
                dock.commit_above(&mut stdout, &block)?;
            } else if let Some(rest) = sub.strip_prefix("logout") {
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
                    dock.commit_above(
                        &mut stdout,
                        &format!(
                            "  {}",
                            theme.muted(
                                "Usage: /login logout <openrouter|deepseek|anthropic|openai|gemini>"
                            )
                        ),
                    )?;
                }
            } else {
                match run_interactive_login(
                    &mut stdout,
                    &mut dock,
                    &mut theme,
                    &active_provider_cfg,
                )
                .await
                {
                    Ok(Some(new_cfg)) => {
                        active_provider_cfg = new_cfg;
                    }
                    Ok(None) => {}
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
            if !direct.is_empty() {
                active_provider_cfg.model = direct.to_string();
                let _ = persist_provider_config(&active_provider_cfg);
                dock.commit_above(
                    &mut stdout,
                    &format!(
                        "  {} Active model switched to {}",
                        theme.ok("✓"),
                        theme.accent(&active_provider_cfg.model)
                    ),
                )?;
            } else {
                match run_interactive_model_picker(
                    &mut stdout,
                    &mut dock,
                    &mut theme,
                    &active_provider_cfg,
                )
                .await
                {
                    Ok(Some(updated)) => active_provider_cfg = updated,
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
                        badge: "Arah".into(),
                        description:
                            "OS-isolated Author/Verifier, 24-tool MCP, Director, ReportGuard".into(),
                    },
                    SelectItem {
                        id: "demotic".into(),
                        label: "demotic".into(),
                        badge: "Demotic".into(),
                        description: "85-tool AgentToolbox, 38 formal theorems, SHA-256 oracles"
                            .into(),
                    },
                    SelectItem {
                        id: "arah-demotic".into(),
                        label: "arah-demotic".into(),
                        badge: "Science".into(),
                        description: "Simultaneous Arah + Demotic + Proof-Carrying Execution"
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
                        if !rep.violations.is_empty() {
                            for v in &rep.violations {
                                out.push_str(&format!("    {} {v}\n", theme.error("!")));
                            }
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
        if line == "/inspect" {
            let summary = app.inspect_summary().await;
            dock.commit_above(&mut stdout, &serde_json::to_string_pretty(&summary)?)?;
            continue;
        }
        if line == "/sessions" {
            match SessionStore::list_sessions(app.sessions_dir()) {
                Ok(list) => {
                    let mut out = format!(
                        "\n  {} ({} total)\n",
                        theme.bold("Workspace Sessions"),
                        list.len()
                    );
                    for s in list.iter().take(20) {
                        out.push_str(&format!(
                            "  {} {:<36} {}\n",
                            theme.accent("·"),
                            s.session_id,
                            theme.muted(&s.title)
                        ));
                    }
                    dock.commit_above(&mut stdout, &out)?;
                }
                Err(e) => dock.commit_above(
                    &mut stdout,
                    &format!("  {} Sessions error: {e}", theme.error("✗")),
                )?,
            }
            continue;
        }
        if line == "/tools" || line.starts_with("/tools ") {
            let q = line
                .strip_prefix("/tools")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let mut out = String::from("\n");
            for t in app.services.pipeline.list_specs() {
                if !q.is_empty()
                    && !t.name.to_ascii_lowercase().contains(&q)
                    && !t.owner_plugin.to_ascii_lowercase().contains(&q)
                    && !t.description.to_ascii_lowercase().contains(&q)
                {
                    continue;
                }
                out.push_str(&format!(
                    "  {} {} {}\n",
                    theme.paint(&theme.fg_sgr, &format!("{:<30}", t.name)),
                    theme.paint(&theme.accent_sgr, &format!("[{:<7}]", t.owner_plugin)),
                    theme.muted(&t.description)
                ));
            }
            dock.commit_above(&mut stdout, &out)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("/tool ") {
            let trimmed = rest.trim();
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
            let t0 = Instant::now();
            let out = app.call_tool(name, parsed_args).await;
            let elapsed = t0.elapsed().as_millis() as u64;
            let (w, _) = terminal_size_clamped();
            let card = render_tool_card(
                &theme,
                name,
                out.ok,
                out.blocked_by.as_deref(),
                elapsed,
                out.error.as_deref().unwrap_or("completed"),
                w,
            );
            dock.commit_above(&mut stdout, &card)?;
            if let Some(diff) = out.output.get("diff").and_then(Value::as_str) {
                let p = out
                    .output
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("file");
                dock.commit_above(&mut stdout, &render_unified_diff(&theme, p, diff, w))?;
            } else {
                dock.commit_above(&mut stdout, &serde_json::to_string_pretty(&out.output)?)?;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("/vfs ") {
            let uri = rest.trim();
            match app.services.vfs.read(uri).await {
                Ok(content) => dock.commit_above(&mut stdout, &content)?,
                Err(e) => dock.commit_above(
                    &mut stdout,
                    &format!("  {} VFS error: {e}", theme.error("✗")),
                )?,
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("/branch ") {
            let entry_id = rest.trim();
            match app.session.write() {
                Ok(mut s) => match s.branch_from(entry_id) {
                    Ok(()) => dock.commit_above(
                        &mut stdout,
                        &format!(
                            "  {} Branched active session head to '{entry_id}'",
                            theme.ok("✓")
                        ),
                    )?,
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
            continue;
        }
        if line == "/compact" {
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
                "arah-agent compact check",
                app.config.loop_cfg.context_token_budget,
                app.config.loop_cfg.compaction_trigger_ratio,
            );
            let built = cm.build_context(&hist, None, &live_uids);
            dock.commit_above(
                &mut stdout,
                &format!(
                    "  {} Context budget: {} est tokens ({} msgs · {} masked · {} preserved tape UIDs)",
                    theme.accent("◆"),
                    built.estimated_tokens,
                    built.messages.len(),
                    built.masked_observations,
                    built.preserved_tape_uids.len()
                ),
            )?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("/refine ") {
            let trimmed = rest.trim();
            if let Some((key, val)) = trimmed.split_once(char::is_whitespace) {
                if let Ok(mut c) = app.services.continual.write() {
                    match c.refine(key.trim(), val.trim(), true, "interactive /refine") {
                        Ok(rev) => {
                            dock.commit_above(&mut stdout, &serde_json::to_string_pretty(&rev)?)?
                        }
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
        if let Some(rest) = line.strip_prefix("/rollback ") {
            let rev_id = rest.trim();
            if let Ok(mut c) = app.services.continual.write() {
                match c.rollback(rev_id) {
                    Ok(rev) => {
                        dock.commit_above(&mut stdout, &serde_json::to_string_pretty(&rev)?)?
                    }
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
            dock.commit_above(
                &mut stdout,
                &serde_json::to_string_pretty(&json!({"subagents": list, "inbox": inbox}))?,
            )?;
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
            active_provider_cfg = reloaded.config.provider.clone();
            theme = ResolvedTheme::resolve_detected(&reloaded.config.tui.theme);
            dock.commit_above(
                &mut stdout,
                &format!(
                    "  {} Reloaded config · provider={} / {} · theme={}",
                    theme.ok("✓"),
                    active_provider_cfg.name,
                    active_provider_cfg.model,
                    theme.name
                ),
            )?;
            continue;
        }
        if line == "/daemon" {
            if let Some(d) = &active_daemon {
                let tok = d.state.issue_pairing_token(None).await;
                let link = osc8_hyperlink(&d.http_url(), &d.http_url());
                dock.commit_above(
                    &mut stdout,
                    &format!(
                        "  {} Daemon running at {link}\n  {} WebSocket: {}\n  {} New pairing token: {}",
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
                        let link = osc8_hyperlink(&d.http_url(), &d.http_url());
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

        // Standard prompt turn!
        dock.commit_above(&mut stdout, &render_user_message(&theme, line))?;

        if is_unconfigured(&active_provider_cfg) {
            dock.commit_above(
                &mut stdout,
                &format!(
                    "  {} No provider connected yet. Type {} to sign in (OpenRouter OAuth PKCE, DeepSeek, Anthropic, OpenAI, Gemini, Ollama).",
                    theme.warn("!"),
                    theme.accent("/login")
                ),
            )?;
            continue;
        }

        let provider: Arc<dyn LlmProvider> = match build_live_provider(&active_provider_cfg) {
            Ok(p) => p,
            Err(e) => {
                dock.commit_above(
                    &mut stdout,
                    &format!(
                        "  {} Provider error: {e} (run /login to fix)",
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
        let app_turn = Arc::clone(&app);
        let prompt_owned = line.to_string();
        let goal_owned = active_goal.clone();
        let handle = tokio::spawn(async move {
            app_turn
                .run_prompt_streaming(
                    &prompt_owned,
                    goal_owned.as_deref(),
                    Some(provider),
                    Some(stream_sink),
                )
                .await
        });

        let started = Instant::now();
        let mut spin_i = 0usize;
        let mut thinking_chars = 0usize;
        let mut streamed_text = String::new();
        let mut cancelled = false;

        let turn_res = loop {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    StreamEvent::ThinkingDelta(t) => thinking_chars += t.chars().count(),
                    StreamEvent::TextDelta(t) => streamed_text.push_str(&t),
                    StreamEvent::ToolCallDelta { .. } => {}
                }
            }
            if handle.is_finished() {
                break handle.await;
            }
            let (w, _) = terminal_size_clamped();
            let sp = BRAILLE_SPINNER[spin_i % BRAILLE_SPINNER.len()];
            spin_i += 1;
            let secs = started.elapsed().as_secs_f32();
            let mut status_lines = Vec::new();
            let preview_tail = streamed_text
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(|l| truncate_to_width(l.trim(), w.saturating_sub(6)));
            if let Some(tail) = preview_tail {
                status_lines.push(format!("  {}", theme.paint(&theme.fg_sgr, &tail)));
            }
            let detail = if thinking_chars > 0 && streamed_text.is_empty() {
                format!("Thinking ({thinking_chars} chars) · {secs:.1}s")
            } else if !streamed_text.is_empty() {
                format!(
                    "Streaming ({} chars) · {secs:.1}s",
                    streamed_text.chars().count()
                )
            } else {
                format!("Working · {secs:.1}s")
            };
            status_lines.push(format!(
                "  {} {}  {}",
                theme.accent(sp),
                theme.muted(&detail),
                theme.dim("(Esc or Ctrl+C to cancel)")
            ));
            dock.paint(
                &mut stdout,
                &DockFrame {
                    lines: status_lines,
                    cursor: None,
                },
            )?;
            if event::poll(Duration::from_millis(80))?
                && let Event::Key(k) = event::read()?
                && k.kind == KeyEventKind::Press
                && matches!(
                    (k.code, k.modifiers),
                    (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
                )
            {
                handle.abort();
                cancelled = true;
                break handle.await;
            }
        };

        dock.clear(&mut stdout)?;
        let _ = write!(
            stdout,
            "{}{}",
            osc9_4_progress(0, 0),
            osc7501_program_status("idle", None, None, "arah-agent", None)
        );
        let _ = stdout.flush();

        if cancelled {
            dock.commit_above(
                &mut stdout,
                &format!("  {} Generation cancelled.", theme.warn("!")),
            )?;
            continue;
        }

        let (w, _) = terminal_size_clamped();
        match turn_res {
            Ok(Ok(out)) => {
                for tr in &out.tool_results {
                    let summary = tr
                        .error
                        .as_deref()
                        .unwrap_or(if tr.ok { "ok" } else { "error" });
                    let card = render_tool_card(
                        &theme,
                        &tr.name,
                        tr.ok,
                        tr.blocked_by.as_deref(),
                        0,
                        summary,
                        w,
                    );
                    dock.commit_above(&mut stdout, &card)?;
                    if let Some(diff) = tr.output.get("diff").and_then(Value::as_str) {
                        let p = tr
                            .output
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or("file");
                        dock.commit_above(&mut stdout, &render_unified_diff(&theme, p, diff, w))?;
                    }
                }
                if !out.final_response.trim().is_empty() {
                    let rendered = render_markdown(&theme, &out.final_response, w);
                    dock.commit_above(&mut stdout, &rendered)?;
                }
                if !out.tool_results.is_empty() || out.usage.input_tokens > 0 {
                    last_tokens_label = format!(
                        "{}in/{}out · ${:.4}",
                        out.usage.input_tokens,
                        out.usage.output_tokens,
                        out.usage.estimated_cost_usd
                    );
                    let meta = format!(
                        "  {}\n",
                        theme.dim(&format!(
                            "{} tool(s) · {} turn(s) · in:{} out:{} cache:{} · ${:.4}",
                            out.tool_results.len(),
                            out.turns_executed,
                            out.usage.input_tokens,
                            out.usage.output_tokens,
                            out.usage.cache_read_tokens,
                            out.usage.estimated_cost_usd
                        ))
                    );
                    dock.commit_above(&mut stdout, &meta)?;
                }
            }
            Ok(Err(e)) => {
                dock.commit_above(
                    &mut stdout,
                    &format!("  {} Turn error: {e}", theme.error("✗")),
                )?;
            }
            Err(e) => {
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

fn apply_completion(
    composer: &mut ComposerState,
    trigger: &Option<CompletionTrigger>,
    insert_text: &str,
) {
    match trigger {
        Some(CompletionTrigger::FileMention { start_char, .. }) => {
            composer.replace_before_cursor(*start_char, insert_text);
        }
        _ => {
            composer.set_text(insert_text);
        }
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
    let mut out = format!(
        "\n  {badge} · arah-agent v{ver} ({prof})\n  {} provider: {prov} / {model} · {tools} tools\n  {} Lean 4: {} · Arah venv: {} · Demotic venv: {}\n",
        theme.muted("·"),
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
    let mut active_provider_cfg = app.config.provider.clone();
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
    let is_unconfigured = |cfg: &ProviderConfig| -> bool {
        cfg.name == "mock" || (cfg.name != "anthropic" && cfg.api_base.trim().is_empty())
    };
    let provider_banner = if is_unconfigured(&active_provider_cfg) {
        "not configured (run /login)".to_string()
    } else {
        format!(
            "{} / {}",
            active_provider_cfg.name, active_provider_cfg.model
        )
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
        if line == "/login" {
            match run_login_wizard(reader, writer) {
                Ok(new_cfg) => {
                    active_provider_cfg = new_cfg;
                    writeln!(
                        writer,
                        "Active provider switched to {} / {}.",
                        active_provider_cfg.name, active_provider_cfg.model
                    )?;
                }
                Err(e) => writeln!(writer, "Login error: {e}")?,
            }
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
        if line == "/compact" {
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
                "arah-agent compact check",
                app.config.loop_cfg.context_token_budget,
                app.config.loop_cfg.compaction_trigger_ratio,
            );
            let built = cm.build_context(&hist, None, &live_uids);
            writeln!(
                writer,
                "{}",
                serde_json::to_string_pretty(&json!({
                    "history_messages": hist.len(),
                    "assembled_messages": built.messages.len(),
                    "estimated_tokens": built.estimated_tokens,
                    "masked_observations": built.masked_observations,
                    "compacted": built.compacted,
                    "preserved_tape_uids": built.preserved_tape_uids,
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
            active_provider_cfg = reloaded.config.provider.clone();
            renderer = NonBlockingRenderer::new("arah-agent").with_settings(
                &reloaded.config.tui.theme,
                reloaded.config.tui.fps_cap,
                reloaded.config.tui.inline_scrollback,
            );
            writeln!(
                writer,
                "Reloaded config: provider={} / {}, theme={}, fps_cap={}, diagnostics={}",
                active_provider_cfg.name,
                active_provider_cfg.model,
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

        if is_unconfigured(&active_provider_cfg) {
            writeln!(
                writer,
                "No LLM provider configured yet. Run /login to connect DeepSeek / OpenAI / OpenRouter / Anthropic / Gemini / Ollama, or use /tool <name> to invoke tools directly."
            )?;
            continue;
        }

        let provider: Arc<dyn LlmProvider> = match build_live_provider(&active_provider_cfg) {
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
            .run_prompt_streaming(line, active_goal.as_deref(), Some(provider), stream_sink)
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

/// Builds a live LLM provider, resolving API keys from shell env OR saved `credentials.env`.
pub fn build_live_provider(cfg: &ProviderConfig) -> Result<Arc<dyn LlmProvider>> {
    Ok(build_provider(cfg, None)?)
}
