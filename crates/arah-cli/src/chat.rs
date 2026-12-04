//! Interactive terminal agent session (`arah-agent` / `arah-agent chat`) and guided
//! provider login (`arah-agent login` / `/login`).

use std::fs::{self, OpenOptions};
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};

use arah_config::{
    LoadOptions, ProviderConfig, load_config, normalize_profile_name, user_config_path,
};
use arah_core::{
    ContextManager, LlmProvider, SessionStore, StreamEvent, build_provider,
    load_saved_credentials_map,
};
use arah_remote::RunningDaemon;
use arah_tui::{NonBlockingRenderer, ResolvedTheme, osc9_4_progress};

use crate::app::ArahAgentApp;

/// Loads saved API keys from `~/.config/arah-agent/credentials.env` (if present) without
/// overwriting env vars already exported in the caller's shell.
pub fn load_saved_credentials() -> std::collections::BTreeMap<String, String> {
    load_saved_credentials_map()
}

pub fn credentials_path() -> Option<PathBuf> {
    user_config_path().and_then(|p| p.parent().map(|d| d.join("credentials.env")))
}

fn save_credential(env_key: &str, secret: &str) -> Result<PathBuf> {
    let path = credentials_path()
        .ok_or_else(|| anyhow::anyhow!("unable to determine user config directory"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut existing = load_saved_credentials();
    existing.insert(env_key.to_string(), secret.to_string());
    let mut body = String::from("# arah-agent saved provider credentials (mode 0600)\n");
    for (k, v) in existing {
        body.push_str(&format!("{k}={v}\n"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        fs::write(&path, body)?;
    }
    Ok(path)
}

fn update_user_config_toml(mutate: impl FnOnce(&mut toml::Table)) -> Result<PathBuf> {
    let path = user_config_path()
        .ok_or_else(|| anyhow::anyhow!("unable to determine user config path"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tbl = if path.is_file() {
        fs::read_to_string(&path)?
            .parse::<toml::Table>()
            .unwrap_or_default()
    } else {
        toml::Table::new()
    };
    mutate(&mut tbl);
    fs::write(&path, toml::to_string_pretty(&tbl)?)?;
    Ok(path)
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

/// Interactive guided provider setup (`/login` or `arah-agent login`).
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

    let cfg_path = update_user_config_toml(|tbl| {
        let entry = tbl
            .entry("provider")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(ptbl) = entry.as_table_mut() {
            ptbl.insert("name".into(), toml::Value::String(prov_name.into()));
            ptbl.insert("api_base".into(), toml::Value::String(api_base.clone()));
            ptbl.insert("model".into(), toml::Value::String(model.clone()));
            ptbl.insert(
                "api_key_env".into(),
                toml::Value::String(api_key_env.clone()),
            );
        }
    })?;
    writeln!(
        writer,
        "Updated provider settings in {}.\n",
        cfg_path.display()
    )?;

    Ok(ProviderConfig {
        name: prov_name.to_string(),
        model,
        api_base,
        api_key_env,
        ..Default::default()
    })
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
    writeln!(
        writer,
        "\nCommands:\n\
         \x20 /help                         Show this command summary\n\
         \x20 /login                        Configure LLM provider (DeepSeek / OpenAI / OpenRouter / Anthropic / Gemini / Ollama / Custom)\n\
         \x20 /doctor                       Run full health check (config, venvs, Lean 4, SQLite DAG, Watchdog)\n\
         \x20 /inspect                      Show active profile, plugins, chains, guards, and detected venvs\n\
         \x20 /tools                        List all registered tools\n\
         \x20 /tool <name> [json_args]      Run a tool directly (e.g. /tool arah_mcp_list)\n\
         \x20 /vfs <uri>                    Read a VFS URI (file://, tape://, arah://, demotic://)\n\
         \x20 /sessions                     List workspace sessions (O(1) 256-byte header scan)\n\
         \x20 /branch <entry_id>            Branch active session non-destructively to an earlier entry\n\
         \x20 /compact                      Preview Tape-safe non-destructive compaction & live UIDs\n\
         \x20 /refine <key> <value>         Commit a verified ContinualHarness rule\n\
         \x20 /rollback <revision_id>       Roll back a ContinualHarness revision atomically\n\
         \x20 /subagents                    List parallel child subagents & drain coalesced inbox\n\
         \x20 /goal <objective|clear>       Set or clear an active autonomous goal\n\
         \x20 /profile [name]               Show or switch default profile (core | arah | demotic | arah-demotic)\n\
         \x20 /reload                       Hot-reload provider & TUI settings from config.toml\n\
         \x20 /daemon                       Start the E2EE v2 remote daemon & print pairing token\n\
         \x20 /quit                         Shut down workers cleanly and exit\n"
    )?;
    Ok(())
}

/// Interactive terminal agent REPL driven by any `BufRead`/`Write` (TTY or scripted test).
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
    let _active_theme: ResolvedTheme = renderer.theme().clone();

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
    if let Ok(home) = std::env::var("HOME")
        && app.workspace == std::path::Path::new(&home)
    {
        writeln!(
            writer,
            "tip       : running inside $HOME; `cd /path/to/project` for project-scoped edits & sessions."
        )?;
    }
    writeln!(
        writer,
        "Type a prompt, or /help for commands (/login, /tools, /tool, /inspect, /vfs, /daemon, /quit).\n"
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
                let norm = normalize_profile_name(target);
                match update_user_config_toml(|tbl| {
                    let entry = tbl
                        .entry("profile")
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                    if let Some(ptbl) = entry.as_table_mut() {
                        ptbl.insert("name".into(), toml::Value::String(norm.clone()));
                    }
                }) {
                    Ok(path) => writeln!(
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

        // Standard prompt turn through AgentLoop with live SSE streaming & OSC 9;4 progress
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
        let streamed_any = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let streamed_flag = Arc::clone(&streamed_any);
        let stream_sink: Option<arah_core::StreamSink> = if is_tty {
            Some(Arc::new(move |ev: StreamEvent| {
                if let StreamEvent::TextDelta(t) = ev {
                    streamed_flag.store(true, std::sync::atomic::Ordering::Relaxed);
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
                    if streamed_any.load(std::sync::atomic::Ordering::Relaxed) {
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
                if !is_tty || !streamed_any.load(std::sync::atomic::Ordering::Relaxed) {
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
    let _ = json!({}); // keep serde_json imported cleanly
    Ok(())
}

/// Builds a live LLM provider, resolving API keys from shell env OR saved `credentials.env`.
pub fn build_live_provider(cfg: &ProviderConfig) -> Result<Arc<dyn LlmProvider>> {
    Ok(build_provider(cfg, None)?)
}
