//! Interactive terminal agent session (`arah-agent` / `arah-agent chat`) and guided
//! provider login (`arah-agent login` / `/login`).

use std::fs;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};

use arah_config::{ProviderConfig, normalize_profile_name, user_config_path};
use arah_core::{LlmProvider, MockProvider, OpenAICompatibleProvider};
use arah_remote::RunningDaemon;

use crate::app::ArahAgentApp;

/// Loads saved API keys from `~/.config/arah-agent/credentials.env` (if present) without
/// overwriting env vars already exported in the caller's shell.
pub fn load_saved_credentials() -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let Some(path) = credentials_path() else {
        return out;
    };
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_string();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if !key.is_empty() && !val.is_empty() {
                out.insert(key, val);
            }
        }
    }
    out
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
    fs::write(&path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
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
        "  4) Gemini     (https://generativelanguage.googleapis.com/v1beta/openai, gemini-2.5-pro)"
    )?;
    writeln!(writer, "  5) Ollama     (http://127.0.0.1:11434/v1, local)")?;
    writeln!(writer, "  6) Custom OpenAI-compatible endpoint")?;

    let choice = prompt_line(reader, writer, "Select provider [1-6] (default 1): ")?;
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
        "4" | "gemini" => (
            "gemini",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "gemini-2.5-pro",
            "GEMINI_API_KEY",
        ),
        "5" | "ollama" => (
            "ollama",
            "http://127.0.0.1:11434/v1",
            "qwen2.5-coder:14b",
            "",
        ),
        "6" | "custom" => ("custom", "", "", "ARAH_AGENT_API_KEY"),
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
         \x20 /login                        Configure LLM provider (DeepSeek / OpenAI / OpenRouter / Ollama / Custom)\n\
         \x20 /inspect                      Show active profile, plugins, chains, guards, and detected venvs\n\
         \x20 /tools                        List all registered tools\n\
         \x20 /tool <name> [json_args]      Run a tool directly (e.g. /tool arah_mcp_list)\n\
         \x20 /vfs <uri>                    Read a VFS URI (file://, tape://, arah://, demotic://)\n\
         \x20 /goal <objective|clear>       Set or clear an active autonomous goal\n\
         \x20 /profile [name]               Show or switch default profile (core | arah | demotic | arah-demotic)\n\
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

    let loaded = app.loaded_plugins().await;
    let tools = app.services.pipeline.list_specs();
    let guards = app.services.pipeline.guard_ids();
    let provider_banner =
        if active_provider_cfg.name == "mock" || active_provider_cfg.api_base.trim().is_empty() {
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

        // Standard prompt turn through AgentLoop
        if active_provider_cfg.name == "mock" || active_provider_cfg.api_base.trim().is_empty() {
            writeln!(
                writer,
                "No LLM provider configured yet. Run /login to connect DeepSeek / OpenAI / OpenRouter / Ollama, or use /tool <name> to invoke tools directly."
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

        match app
            .run_prompt(line, active_goal.as_deref(), Some(provider))
            .await
        {
            Ok(out) => {
                if !out.tool_results.is_empty() {
                    writeln!(
                        writer,
                        "[executed {} tool call(s) across {} turn(s)]",
                        out.tool_results.len(),
                        out.turns_executed
                    )?;
                }
                writeln!(writer, "\n{}\n", out.final_response)?;
            }
            Err(e) => writeln!(writer, "Turn error: {e}")?,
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
    if cfg.name == "mock" {
        return Ok(Arc::new(MockProvider::new(vec![])));
    }
    let saved = load_saved_credentials();
    let api_key = if !cfg.api_key_env.trim().is_empty() {
        std::env::var(&cfg.api_key_env)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| saved.get(&cfg.api_key_env).cloned())
    } else {
        None
    };
    let p = OpenAICompatibleProvider::new_with_key(cfg.clone(), api_key)?;
    Ok(Arc::new(p))
}
