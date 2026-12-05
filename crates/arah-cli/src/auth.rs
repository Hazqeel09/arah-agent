//! Modern CLI authentication & live model discovery engine:
//! - True zero-copy-paste OpenRouter OAuth 2.0 PKCE S256 with ephemeral `127.0.0.1` callback,
//!   CSRF `state` binding, `/launch` redirect, headless URL display & inline paste fallback
//! - Generic RFC 7636 OAuth 2.0 PKCE (`oauth_pkce`) + RFC 8628 Device Authorization Grant (`oauth_device`)
//! - Browser-assisted API-key setup (auto-opens dashboard + OSC 8 link + masked input + verify-BEFORE-save!)
//! - Live OpenRouter `/auth/key` check, Gemini 400 `API_KEY_INVALID` check, Ollama `/api/tags` discovery
//! - Atomic `0600` credential & `config.toml` persistence with newline-injection protection

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::extract::{Query, State};
use axum::response::{Html, Redirect};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, oneshot};

use arah_config::{ProviderConfig, user_config_path};
use arah_core::{ByosKind, is_byos_provider_name, load_saved_credentials_map, probe_byos_cli};
use arah_tui::{
    BRAILLE_SPINNER, DockFrame, InlineDock, ResolvedTheme, SecretPromptOutcome, SelectItem,
    SelectorState, osc8_hyperlink, osc7501_program_status, run_inline_selector, run_secret_prompt,
    run_secret_prompt_interactive, run_text_prompt, sanitize_paste_text, terminal_size_clamped,
    truncate_to_width,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    ByosSubscription,
    OpenRouterPkce,
    BrowserApiKey,
    LocalNoKey,
    CustomPkceOAuth,
    DeviceCodeOAuth,
    CustomOpenAi,
}

#[derive(Debug, Clone)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub display_name: &'static str,
    pub auth_mode: AuthMode,
    pub auth_badge: &'static str,
    pub default_api_base: &'static str,
    pub default_model: &'static str,
    pub default_env_key: &'static str,
    pub dashboard_url: &'static str,
    pub description: &'static str,
    pub curated_models: &'static [&'static str],
}

pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "sub:antigravity",
        display_name: "Antigravity (Sub · agy acp)",
        auth_mode: AuthMode::ByosSubscription,
        auth_badge: "BYOS Sub",
        default_api_base: "",
        default_model: "default",
        default_env_key: "",
        dashboard_url: "https://antigravity.google",
        description: "Use your Google Antigravity subscription via official `agy acp` + MCP",
        curated_models: &["default"],
    },
    ProviderPreset {
        id: "sub:codex",
        display_name: "OpenAI Codex (ChatGPT Sub)",
        auth_mode: AuthMode::ByosSubscription,
        auth_badge: "BYOS Sub",
        default_api_base: "",
        default_model: "default",
        default_env_key: "",
        dashboard_url: "https://chatgpt.com/codex",
        description: "Use your ChatGPT Plus/Pro/Business plan via official `codex app-server` + MCP",
        curated_models: &["default", "gpt-5.3-codex", "o4-mini"],
    },
    ProviderPreset {
        id: "sub:kimi",
        display_name: "Kimi Code (Kimi Sub)",
        auth_mode: AuthMode::ByosSubscription,
        auth_badge: "BYOS Sub",
        default_api_base: "",
        default_model: "default",
        default_env_key: "",
        dashboard_url: "https://code.kimi.com",
        description: "Use your Kimi For Coding subscription via official `kimi acp` + MCP",
        curated_models: &["default"],
    },
    ProviderPreset {
        id: "sub:claude",
        display_name: "Claude Code CLI (Sub* / MCP)",
        auth_mode: AuthMode::ByosSubscription,
        auth_badge: "BYOS / MCP",
        default_api_base: "",
        default_model: "default",
        default_env_key: "",
        dashboard_url: "https://claude.ai",
        description: "Official `claude` CLI / MCP bridge (Anthropic restricts Pro/Max in 3P harnesses; MCP recommended)",
        curated_models: &["default", "sonnet", "opus"],
    },
    ProviderPreset {
        id: "sub:opencode",
        display_name: "OpenCode (Sub · opencode acp)",
        auth_mode: AuthMode::ByosSubscription,
        auth_badge: "BYOS Sub",
        default_api_base: "",
        default_model: "default",
        default_env_key: "",
        dashboard_url: "https://opencode.ai",
        description: "Use your OpenCode subscription via official `opencode acp` (`opencode auth login` + `arah-agent setup-mcp opencode`)",
        curated_models: &["default"],
    },
    ProviderPreset {
        id: "openrouter",
        display_name: "OpenRouter",
        auth_mode: AuthMode::OpenRouterPkce,
        auth_badge: "OAuth PKCE",
        default_api_base: "https://openrouter.ai/api/v1",
        default_model: "deepseek/deepseek-chat-v3",
        default_env_key: "OPENROUTER_API_KEY",
        dashboard_url: "https://openrouter.ai/settings/keys",
        description: "One-click browser OAuth PKCE (zero copy-paste) · 300+ models",
        curated_models: &[
            "deepseek/deepseek-chat-v3",
            "deepseek/deepseek-r1",
            "anthropic/claude-sonnet-4",
            "openai/gpt-4.1",
            "google/gemini-2.5-pro",
        ],
    },
    ProviderPreset {
        id: "deepseek",
        display_name: "DeepSeek API",
        auth_mode: AuthMode::BrowserApiKey,
        auth_badge: "API Key",
        default_api_base: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        default_env_key: "DEEPSEEK_API_KEY",
        dashboard_url: "https://platform.deepseek.com/api_keys",
        description: "DeepSeek V3 / R1 with native reasoning_content replay",
        curated_models: &["deepseek-chat", "deepseek-reasoner"],
    },
    ProviderPreset {
        id: "anthropic",
        display_name: "Anthropic API",
        auth_mode: AuthMode::BrowserApiKey,
        auth_badge: "API Key",
        default_api_base: "https://api.anthropic.com/v1",
        default_model: "claude-sonnet-4-20250514",
        default_env_key: "ANTHROPIC_API_KEY",
        dashboard_url: "https://console.anthropic.com/settings/keys",
        description: "Native /v1/messages SSE, 3-breakpoint prompt caching & extended thinking",
        curated_models: &[
            "claude-sonnet-4-20250514",
            "claude-opus-4-20250514",
            "claude-3-7-sonnet-20250219",
            "claude-3-5-haiku-20241022",
        ],
    },
    ProviderPreset {
        id: "openai",
        display_name: "OpenAI API",
        auth_mode: AuthMode::BrowserApiKey,
        auth_badge: "API Key",
        default_api_base: "https://api.openai.com/v1",
        default_model: "gpt-4.1",
        default_env_key: "OPENAI_API_KEY",
        dashboard_url: "https://platform.openai.com/api-keys",
        description: "OpenAI API platform (GPT-4.1 / o3 / o4-mini)",
        curated_models: &["gpt-4.1", "gpt-4.1-mini", "o4-mini", "o3"],
    },
    ProviderPreset {
        id: "gemini",
        display_name: "Google Gemini API",
        auth_mode: AuthMode::BrowserApiKey,
        auth_badge: "API Key",
        default_api_base: "https://generativelanguage.googleapis.com/v1beta/openai",
        default_model: "gemini-2.5-pro",
        default_env_key: "GEMINI_API_KEY",
        dashboard_url: "https://aistudio.google.com/apikey",
        description: "Google AI Studio OpenAI-compatible endpoint",
        curated_models: &["gemini-2.5-pro", "gemini-2.5-flash"],
    },
    ProviderPreset {
        id: "kimi",
        display_name: "Kimi Coding API",
        auth_mode: AuthMode::BrowserApiKey,
        auth_badge: "API Key",
        default_api_base: "https://api.kimi.com/coding/v1",
        default_model: "kimi-for-coding",
        default_env_key: "KIMI_API_KEY",
        dashboard_url: "https://platform.moonshot.ai/console/api-keys",
        description: "Moonshot Kimi Coding / Platform API key endpoint",
        curated_models: &["kimi-for-coding", "kimi-k2-0711-preview"],
    },
    ProviderPreset {
        id: "ollama",
        display_name: "Ollama (Local)",
        auth_mode: AuthMode::LocalNoKey,
        auth_badge: "Local Auto",
        default_api_base: "http://127.0.0.1:11434/v1",
        default_model: "qwen2.5-coder:14b",
        default_env_key: "",
        dashboard_url: "https://ollama.com",
        description: "Zero-key local inference with automatic model discovery",
        curated_models: &["qwen2.5-coder:14b", "deepseek-r1:14b", "llama3.3:70b"],
    },
    ProviderPreset {
        id: "oauth_pkce",
        display_name: "OAuth 2.0 PKCE",
        auth_mode: AuthMode::CustomPkceOAuth,
        auth_badge: "RFC 7636",
        default_api_base: "",
        default_model: "",
        default_env_key: "ARAH_AGENT_API_KEY",
        dashboard_url: "",
        description: "Standard RFC 7636 browser PKCE S256 for enterprise / team LLM gateways",
        curated_models: &[],
    },
    ProviderPreset {
        id: "oauth_device",
        display_name: "OAuth Device Flow",
        auth_mode: AuthMode::DeviceCodeOAuth,
        auth_badge: "RFC 8628",
        default_api_base: "",
        default_model: "",
        default_env_key: "ARAH_AGENT_API_KEY",
        dashboard_url: "",
        description: "Standard RFC 8628 device-code login for headless / SSH gateways",
        curated_models: &[],
    },
    ProviderPreset {
        id: "custom",
        display_name: "Custom Endpoint",
        auth_mode: AuthMode::CustomOpenAi,
        auth_badge: "OpenAI API",
        default_api_base: "",
        default_model: "",
        default_env_key: "ARAH_AGENT_API_KEY",
        dashboard_url: "",
        description: "vLLM, LiteLLM, LM Studio, or any OpenAI-compatible server",
        curated_models: &[],
    },
];

pub fn find_preset(id: &str) -> Option<&'static ProviderPreset> {
    let lower = id.trim().to_ascii_lowercase();
    let alias = match lower.as_str() {
        "antigravity" | "agy" => "sub:antigravity",
        "codex" | "codex-sub" => "sub:codex",
        "kimi-sub" | "kimi-code" => "sub:kimi",
        "claude" | "claude-sub" | "claude-cli" => "sub:claude",
        "opencode" | "opencode-sub" | "opencode-cli" => "sub:opencode",
        other => other,
    };
    if let Some(preset) = PROVIDER_PRESETS.iter().find(|p| p.id == alias) {
        return Some(preset);
    }
    ByosKind::from_provider_name(&lower)
        .and_then(|kind| PROVIDER_PRESETS.iter().find(|p| p.id == kind.provider_id()))
}

/// Passively auto-detects an immediately usable provider from exported shell environment keys
/// or saved credentials when `config.provider.name == "mock"` (fixes fresh-install dead-end!).
pub fn detect_auto_provider_from_env() -> Option<(ProviderConfig, String)> {
    let saved = load_saved_credentials_map();
    for preset in PROVIDER_PRESETS {
        if preset.auth_mode != AuthMode::OpenRouterPkce
            && preset.auth_mode != AuthMode::BrowserApiKey
        {
            continue;
        }
        if preset.default_env_key.is_empty() {
            continue;
        }
        if std::env::var(preset.default_env_key)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        {
            return Some((
                ProviderConfig {
                    name: preset.id.to_string(),
                    model: preset.default_model.to_string(),
                    api_base: preset.default_api_base.to_string(),
                    api_key_env: preset.default_env_key.to_string(),
                    ..Default::default()
                },
                format!("shell env ${}", preset.default_env_key),
            ));
        }
        if saved
            .get(preset.default_env_key)
            .is_some_and(|v| !v.trim().is_empty())
        {
            return Some((
                ProviderConfig {
                    name: preset.id.to_string(),
                    model: preset.default_model.to_string(),
                    api_base: preset.default_api_base.to_string(),
                    api_key_env: preset.default_env_key.to_string(),
                    ..Default::default()
                },
                format!("saved {}", preset.default_env_key),
            ));
        }
    }
    None
}

/// Derives a sanitized host-scoped env variable name for custom endpoints so multiple custom
/// servers do not overwrite each other's credentials.
pub fn custom_env_key_for_url(api_base: &str) -> String {
    let stripped = api_base
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let host = stripped.split('/').next().unwrap_or("CUSTOM");
    let host_no_port = host.split(':').next().unwrap_or(host);
    let slug: String = host_no_port
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('_');
    if trimmed.is_empty() {
        "ARAH_AGENT_API_KEY".to_string()
    } else {
        format!("ARAH_CUSTOM_{trimmed}_API_KEY")
    }
}

pub fn credentials_path() -> Option<PathBuf> {
    user_config_path().and_then(|p| p.parent().map(|d| d.join("credentials.env")))
}

/// Validates and atomically saves a credential to `~/.config/arah-agent/credentials.env` (`0600`).
/// Rejects newlines/control chars to prevent `.env` key injection.
pub fn save_credential(env_key: &str, secret: &str) -> Result<PathBuf> {
    let clean_key = env_key.trim();
    let clean_secret = secret.trim();
    if clean_key.is_empty()
        || !clean_key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        bail!("invalid credential environment variable name '{env_key}'");
    }
    if clean_secret.is_empty()
        || clean_secret
            .chars()
            .any(|c| matches!(c, '\n' | '\r' | '\0') || (c as u32) < 0x20)
    {
        bail!("credential secret contains invalid newline or control characters");
    }
    let path = credentials_path()
        .ok_or_else(|| anyhow::anyhow!("unable to determine user config directory"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut existing = load_saved_credentials_map();
    existing.insert(clean_key.to_string(), clean_secret.to_string());
    write_credentials_file_atomic(&path, &existing)?;
    Ok(path)
}

pub fn remove_credential(env_key: &str) -> Result<bool> {
    let Some(path) = credentials_path() else {
        return Ok(false);
    };
    let mut existing = load_saved_credentials_map();
    let removed = existing.remove(env_key).is_some();
    if removed {
        write_credentials_file_atomic(&path, &existing)?;
    }
    Ok(removed)
}

fn write_credentials_file_atomic(path: &PathBuf, map: &BTreeMap<String, String>) -> Result<()> {
    let mut body = String::from("# arah-agent saved provider credentials (mode 0600)\n");
    for (k, v) in map {
        body.push_str(&format!("{k}={v}\n"));
    }
    let tmp = path.with_extension(format!("env.tmp.{}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Atomically updates `~/.config/arah-agent/config.toml` (temp + `sync_all` + rename).
/// Refuses to silently wipe an existing malformed `config.toml`!
pub fn update_user_config_toml(mutate: impl FnOnce(&mut toml::Table)) -> Result<PathBuf> {
    let path = user_config_path()
        .ok_or_else(|| anyhow::anyhow!("unable to determine user config path"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tbl = if path.is_file() {
        let raw = fs::read_to_string(&path)?;
        if raw.trim().is_empty() {
            toml::Table::new()
        } else {
            raw.parse::<toml::Table>().with_context(|| {
                format!(
                    "refusing to overwrite malformed TOML in {} (fix syntax first)",
                    path.display()
                )
            })?
        }
    } else {
        toml::Table::new()
    };
    mutate(&mut tbl);
    let rendered = toml::to_string_pretty(&tbl)?;
    let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(rendered.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn persist_provider_config(cfg: &ProviderConfig) -> Result<PathBuf> {
    update_user_config_toml(|tbl| {
        let entry = tbl
            .entry("provider")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(ptbl) = entry.as_table_mut() {
            ptbl.insert("name".into(), toml::Value::String(cfg.name.clone()));
            ptbl.insert("api_base".into(), toml::Value::String(cfg.api_base.clone()));
            ptbl.insert("model".into(), toml::Value::String(cfg.model.clone()));
            ptbl.insert(
                "api_key_env".into(),
                toml::Value::String(cfg.api_key_env.clone()),
            );
            ptbl.insert(
                "reasoning_effort".into(),
                toml::Value::String(cfg.reasoning_effort.clone()),
            );
            if !cfg.cli_binary.trim().is_empty() {
                ptbl.insert(
                    "cli_binary".into(),
                    toml::Value::String(cfg.cli_binary.clone()),
                );
            } else {
                ptbl.remove("cli_binary");
            }
        }
    })
}

pub fn mask_key_fingerprint(raw: &str) -> String {
    let chars: Vec<char> = raw.trim().chars().collect();
    if chars.len() <= 8 {
        return "••••••••".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}••••{tail}")
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderAuthStatus {
    pub id: String,
    pub display_name: String,
    pub auth_badge: String,
    pub env_key: String,
    pub source: String, // "env" | "saved" | "local" | "none"
    pub fingerprint: Option<String>,
    pub active: bool,
}

/// Returns live credential status across all built-in providers without leaking secrets.
pub fn provider_auth_status_list(active_provider: &str) -> Vec<ProviderAuthStatus> {
    let saved = load_saved_credentials_map();
    let active_canonical = find_preset(active_provider).map(|p| p.id);
    PROVIDER_PRESETS
        .iter()
        .map(|p| {
            let (source, fp) = if p.auth_mode == AuthMode::ByosSubscription {
                if let Some(kind) = ByosKind::from_provider_name(p.id) {
                    let rep = probe_byos_cli(kind);
                    if rep.installed && rep.credentials_detected {
                        ("sub_ready".to_string(), Some(rep.protocol))
                    } else if rep.installed {
                        ("sub_login".to_string(), Some(rep.login_command))
                    } else {
                        (
                            "sub_missing".to_string(),
                            Some(format!("install `{}`", rep.binary_name)),
                        )
                    }
                } else {
                    ("none".to_string(), None)
                }
            } else if p.auth_mode == AuthMode::LocalNoKey {
                ("local".to_string(), None)
            } else if !p.default_env_key.is_empty() {
                if let Ok(v) = std::env::var(p.default_env_key)
                    && !v.trim().is_empty()
                {
                    ("env".to_string(), Some(mask_key_fingerprint(&v)))
                } else if let Some(v) = saved.get(p.default_env_key)
                    && !v.trim().is_empty()
                {
                    ("saved".to_string(), Some(mask_key_fingerprint(v)))
                } else {
                    ("none".to_string(), None)
                }
            } else {
                ("none".to_string(), None)
            };
            ProviderAuthStatus {
                id: p.id.to_string(),
                display_name: p.display_name.to_string(),
                auth_badge: p.auth_badge.to_string(),
                env_key: p.default_env_key.to_string(),
                source,
                fingerprint: fp,
                active: active_canonical
                    .map(|id| p.id == id)
                    .unwrap_or_else(|| p.id.eq_ignore_ascii_case(active_provider.trim())),
            }
        })
        .collect()
}

/// Resolves an already-present API key for `env_key` (shell env takes precedence over saved).
pub fn resolve_existing_key(env_key: &str) -> Option<(String, &'static str)> {
    if env_key.is_empty() {
        return None;
    }
    if let Ok(v) = std::env::var(env_key)
        && !v.trim().is_empty()
    {
        return Some((v, "shell env"));
    }
    let saved = load_saved_credentials_map();
    if let Some(v) = saved.get(env_key)
        && !v.trim().is_empty()
    {
        return Some((v.clone(), "saved credentials.env"));
    }
    None
}

/// Returns `true` when `cfg` is a real provider AND has usable credentials (or an installed BYOS CLI).
pub fn provider_is_ready(cfg: &ProviderConfig) -> bool {
    if cfg.name == "mock" {
        return false;
    }
    if let Some(kind) = ByosKind::from_provider_name(&cfg.name) {
        if !cfg.cli_binary.trim().is_empty() {
            let parts = arah_core::split_cli_command(&cfg.cli_binary);
            return parts
                .first()
                .and_then(|bin| arah_core::find_executable_in_path(bin))
                .is_some();
        }
        return probe_byos_cli(kind).installed;
    }
    if cfg.name != "anthropic" && cfg.api_base.trim().is_empty() {
        return false;
    }
    if cfg.name == "ollama" || cfg.api_key_env.trim().is_empty() {
        return true;
    }
    resolve_existing_key(&cfg.api_key_env).is_some()
}

/// Hardened absolute-path browser launcher modeled on `prime-agent` & `oh-my-pi`:
/// validates `http(s)://` with zero control characters and never executes via a shell.
pub fn open_in_browser(url: &str) -> bool {
    if (!url.starts_with("https://") && !url.starts_with("http://"))
        || url.chars().any(|c| (c as u32) < 0x20 || c == '\x7f')
    {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        return Command::new("/usr/bin/open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok();
    }
    #[cfg(target_os = "linux")]
    {
        let is_wsl = std::env::var("WSL_DISTRO_NAME").is_ok()
            || fs::read_to_string("/proc/version")
                .map(|s| s.to_ascii_lowercase().contains("microsoft"))
                .unwrap_or(false);
        if !is_wsl
            && std::env::var("DISPLAY").unwrap_or_default().is_empty()
            && std::env::var("WAYLAND_DISPLAY")
                .unwrap_or_default()
                .is_empty()
        {
            return false;
        }
        // Honor explicit absolute `$BROWSER` path first when valid
        if let Ok(browser) = std::env::var("BROWSER") {
            let bin = browser.trim();
            if bin.starts_with('/')
                && std::path::Path::new(bin).is_file()
                && Command::new(bin)
                    .arg(url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
            {
                return true;
            }
        }
        let candidates: &[&str] = if is_wsl {
            &[
                "/usr/bin/wslview",
                "/usr/local/bin/wslview",
                "/usr/bin/xdg-open",
                "/usr/local/bin/xdg-open",
                "/bin/xdg-open",
            ]
        } else {
            &[
                "/usr/bin/xdg-open",
                "/usr/local/bin/xdg-open",
                "/bin/xdg-open",
            ]
        };
        for bin in candidates {
            if std::path::Path::new(bin).is_file()
                && Command::new(bin)
                    .arg(url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
            {
                return true;
            }
        }
        false
    }
    #[cfg(target_os = "windows")]
    {
        let escaped = url.replace('\'', "''");
        let ps_cmd = format!("$ErrorActionPreference='Stop';Start-Process '{escaped}'");
        let utf16: Vec<u8> = ps_cmd
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let ps = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        return Command::new(ps)
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = url;
        false
    }
}

/// Cryptographic RFC 7636 PKCE S256 verifier + challenge pair.
#[derive(Debug, Clone)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

impl PkcePair {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let verifier = URL_SAFE_NO_PAD.encode(bytes);
        let hash = Sha256::digest(verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(hash);
        Self {
            verifier,
            challenge,
        }
    }
}

/// Percent-encodes a URL query value per RFC 3986 unreserved characters.
pub fn url_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Clone)]
struct PkceServerState {
    launch_target: String,
    expected_state: Option<String>,
    tx: Arc<Mutex<Option<oneshot::Sender<Result<String>>>>>,
}

#[derive(Debug, Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Ephemeral loopback-only (`127.0.0.1:0`) PKCE OAuth callback server with CSRF `state` check.
pub struct LoopbackPkceServer {
    pub addr: SocketAddr,
    pub launch_url: String,
    pub callback_url: String,
    pub authorize_url: String,
    pub pkce: PkcePair,
    pub state_nonce: String,
    pub rx: oneshot::Receiver<Result<String>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl LoopbackPkceServer {
    /// Starts an ephemeral `127.0.0.1:0` server for OpenRouter PKCE S256, embedding a
    /// CSRF `state` nonce inside `callback_url` and verifying it on callback.
    pub async fn start_openrouter(auth_base_url: &str) -> Result<Self> {
        let pkce = PkcePair::generate();
        let mut state_bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut state_bytes);
        let state_tok = URL_SAFE_NO_PAD.encode(state_bytes);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let callback_url = format!(
            "http://127.0.0.1:{}/callback?state={}",
            addr.port(),
            state_tok
        );
        let launch_url = format!("http://127.0.0.1:{}/launch", addr.port());
        let authorize_url = format!(
            "{}?callback_url={}&code_challenge={}&code_challenge_method=S256",
            auth_base_url.trim_end_matches('/'),
            url_encode_component(&callback_url),
            url_encode_component(&pkce.challenge),
        );
        Self::serve(
            listener,
            addr,
            launch_url,
            callback_url,
            authorize_url,
            pkce,
            state_tok,
        )
        .await
    }

    /// Standard RFC 7636 OAuth 2.0 PKCE server enforcing constant-time CSRF `state` verification.
    pub async fn start_with_state(
        auth_base_url: &str,
        client_id: &str,
        scope: &str,
    ) -> Result<Self> {
        let pkce = PkcePair::generate();
        let mut state_bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut state_bytes);
        let state_tok = URL_SAFE_NO_PAD.encode(state_bytes);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let callback_url = format!("http://127.0.0.1:{}/callback", addr.port());
        let launch_url = format!("http://127.0.0.1:{}/launch", addr.port());
        let authorize_url = format!(
            "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
            auth_base_url.trim_end_matches('/'),
            url_encode_component(client_id),
            url_encode_component(&callback_url),
            url_encode_component(scope),
            url_encode_component(&state_tok),
            url_encode_component(&pkce.challenge),
        );
        Self::serve(
            listener,
            addr,
            launch_url,
            callback_url,
            authorize_url,
            pkce,
            state_tok,
        )
        .await
    }

    async fn serve(
        listener: tokio::net::TcpListener,
        addr: SocketAddr,
        launch_url: String,
        callback_url: String,
        authorize_url: String,
        pkce: PkcePair,
        state_nonce: String,
    ) -> Result<Self> {
        let (tx, rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let state = PkceServerState {
            launch_target: authorize_url.clone(),
            expected_state: Some(state_nonce.clone()),
            tx: Arc::new(Mutex::new(Some(tx))),
        };
        let app = Router::new()
            .route("/launch", get(handle_launch))
            .route("/callback", get(handle_callback))
            .with_state(state);

        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        Ok(Self {
            addr,
            launch_url,
            callback_url,
            authorize_url,
            pkce,
            state_nonce,
            rx,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn handle_launch(State(st): State<PkceServerState>) -> Redirect {
    Redirect::temporary(&st.launch_target)
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn handle_callback(
    State(st): State<PkceServerState>,
    Query(q): Query<CallbackQuery>,
) -> Html<&'static str> {
    if let Some(err) = q.error {
        if let Some(tx) = st.tx.lock().await.take() {
            let _ = tx.send(Err(anyhow::anyhow!("authorization denied: {err}")));
        }
        return Html(
            "<!doctype html><html><body style=\"font-family:system-ui;background:#0e1218;color:#e8edf5;padding:40px;text-align:center\"><h2>Authorization cancelled</h2><p>You can close this tab and return to arah-agent.</p></body></html>",
        );
    }
    if let Some(expected) = &st.expected_state {
        let got = q.state.as_deref().unwrap_or("");
        if !constant_time_eq(expected, got) {
            if let Some(tx) = st.tx.lock().await.take() {
                let _ = tx.send(Err(anyhow::anyhow!(
                    "OAuth CSRF state mismatch: rejecting callback"
                )));
            }
            return Html(
                "<!doctype html><html><body style=\"font-family:system-ui;background:#0e1218;color:#eb6f80;padding:40px;text-align:center\"><h2>Security check failed</h2><p>OAuth state mismatch. Please retry from arah-agent.</p></body></html>",
            );
        }
    }
    let Some(code) = q.code.filter(|c| !c.trim().is_empty()) else {
        if let Some(tx) = st.tx.lock().await.take() {
            let _ = tx.send(Err(anyhow::anyhow!("callback missing authorization code")));
        }
        return Html(
            "<!doctype html><html><body style=\"font-family:system-ui;background:#0e1218;color:#eb6f80;padding:40px;text-align:center\"><h2>Missing authorization code</h2><p>Return to arah-agent and try again.</p></body></html>",
        );
    };

    if let Some(tx) = st.tx.lock().await.take() {
        let _ = tx.send(Ok(code));
    }
    Html(
        "<!doctype html><html><body style=\"font-family:system-ui;background:#0e1218;color:#e8edf5;padding:40px;text-align:center\"><h2 style=\"color:#67b7f7\">Authorization code received</h2><p>Returning to arah-agent to finish the PKCE S256 key exchange. You may close this tab.</p></body></html>",
    )
}

/// Parses an authorization code from either a raw code, a pasted callback URL
/// (`http://127.0.0.1:.../callback?code=xyz`), or a direct `sk-or-` API key.
pub enum PastedAuthInput {
    ApiKey(String),
    AuthCode(String),
}

pub fn parse_pasted_oauth_or_key(raw: &str) -> Option<PastedAuthInput> {
    let trimmed = sanitize_paste_text(raw)
        .lines()
        .find(|l| !l.trim().is_empty())?
        .trim()
        .to_string();
    if trimmed.starts_with("sk-") {
        return Some(PastedAuthInput::ApiKey(trimmed));
    }
    if let Some(q_idx) = trimmed.find('?') {
        let query = &trimmed[q_idx + 1..];
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "code"
                && !v.is_empty()
            {
                return Some(PastedAuthInput::AuthCode(v.to_string()));
            }
        }
    }
    if !trimmed.is_empty() {
        return Some(PastedAuthInput::AuthCode(trimmed));
    }
    None
}

/// Exchanges an OpenRouter PKCE authorization code for a durable user-scoped API key.
pub async fn exchange_openrouter_pkce_code(
    keys_endpoint: &str,
    code: &str,
    code_verifier: &str,
) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;
    let resp = client
        .post(keys_endpoint)
        .json(&json!({
            "code": code,
            "code_verifier": code_verifier,
            "code_challenge_method": "S256",
        }))
        .send()
        .await
        .context("failed contacting OpenRouter PKCE key exchange endpoint")?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .context("invalid JSON response from OpenRouter PKCE exchange")?;
    if !status.is_success() {
        bail!(
            "OpenRouter PKCE exchange failed (HTTP {}): {}",
            status.as_u16(),
            body
        );
    }
    let key = body
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("OpenRouter exchange response missing 'key' field"))?;
    Ok(key.to_string())
}

/// Exchanges a standard RFC 7636 OAuth 2.0 PKCE authorization code for an access token.
pub async fn exchange_oauth_pkce_token(
    token_endpoint: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let resp = client
        .post(token_endpoint)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", code_verifier),
        ])
        .send()
        .await
        .context("failed contacting OAuth 2.0 token endpoint")?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        bail!(
            "OAuth PKCE token exchange failed (HTTP {}): {}",
            status.as_u16(),
            body
        );
    }
    let tok = body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("OAuth token response missing 'access_token'"))?;
    Ok(tok.to_string())
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    #[serde(default = "default_device_expires")]
    pub expires_in: u64,
    #[serde(default = "default_device_interval")]
    pub interval: u64,
}

fn default_device_expires() -> u64 {
    600
}
fn default_device_interval() -> u64 {
    5
}

/// Validates that an OAuth verification URI is strictly HTTPS (or loopback HTTP for tests).
pub fn validate_verification_uri(uri: &str) -> Result<()> {
    if uri.chars().any(|c| (c as u32) < 0x20 || c == '\x7f') || uri.contains('@') {
        bail!("verification_uri contains forbidden characters or userinfo");
    }
    if uri.starts_with("https://")
        || uri.starts_with("http://127.0.0.1:")
        || uri.starts_with("http://localhost:")
    {
        return Ok(());
    }
    bail!("verification_uri must use HTTPS (got '{uri}')");
}

/// Standard RFC 8628 Device Authorization Grant initiator.
pub async fn request_device_code(
    device_endpoint: &str,
    client_id: &str,
    scope: &str,
) -> Result<DeviceCodeResponse> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut form = vec![("client_id", client_id)];
    if !scope.trim().is_empty() {
        form.push(("scope", scope.trim()));
    }
    let resp = client
        .post(device_endpoint)
        .header("Accept", "application/json")
        .form(&form)
        .send()
        .await
        .context("failed contacting OAuth device authorization endpoint")?;
    if !resp.status().is_success() {
        bail!(
            "device authorization request failed (HTTP {})",
            resp.status().as_u16()
        );
    }
    let parsed: DeviceCodeResponse = resp.json().await?;
    validate_verification_uri(&parsed.verification_uri)?;
    if let Some(full) = &parsed.verification_uri_complete {
        validate_verification_uri(full)?;
    }
    Ok(parsed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicePollStep {
    Pending,
    SlowDown,
    AccessToken(String),
}

/// Performs one RFC 8628 token polling attempt.
pub async fn poll_device_token_once(
    token_endpoint: &str,
    client_id: &str,
    device_code: &str,
) -> Result<DevicePollStep> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let resp = client
        .post(token_endpoint)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("client_id", client_id),
            ("device_code", device_code),
        ])
        .send()
        .await
        .context("failed contacting OAuth device token endpoint")?;
    let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if let Some(tok) = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Ok(DevicePollStep::AccessToken(tok.to_string()));
    }
    match body.get("error").and_then(Value::as_str).unwrap_or("") {
        "authorization_pending" => Ok(DevicePollStep::Pending),
        "slow_down" => Ok(DevicePollStep::SlowDown),
        "access_denied" => bail!("user denied authorization"),
        "expired_token" => bail!("device code expired: please start /login again"),
        other => bail!("device token exchange failed: {other} ({body})"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelDiscoveryResult {
    Verified(Vec<String>),
    Unauthorized(String),
    NotSupported(Vec<String>),
    OfflineFallback { models: Vec<String>, reason: String },
}

#[derive(Debug, Clone, Default)]
struct ModelDisplayMeta {
    badge: String,
    description: String,
}

fn format_ctx_tokens(ctx: u64) -> String {
    if ctx >= 1_000_000 {
        format!("{:.1}M ctx", ctx as f64 / 1_000_000.0)
    } else if ctx >= 1_000 {
        format!("{}k ctx", ctx / 1_000)
    } else {
        format!("{ctx} ctx")
    }
}

async fn discover_provider_models_with_meta(
    provider_name: &str,
    api_base: &str,
    api_key: Option<&str>,
) -> (ModelDiscoveryResult, BTreeMap<String, ModelDisplayMeta>) {
    let mut meta: BTreeMap<String, ModelDisplayMeta> = BTreeMap::new();
    let fallback: Vec<String> = find_preset(provider_name)
        .map(|p| p.curated_models.iter().map(|s| (*s).to_string()).collect())
        .unwrap_or_default();

    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()
    else {
        return (
            ModelDiscoveryResult::OfflineFallback {
                models: fallback,
                reason: "HTTP client initialization failed".into(),
            },
            meta,
        );
    };

    let base = api_base.trim_end_matches('/');
    if provider_name == "ollama" {
        let root = base.strip_suffix("/v1").unwrap_or(base);
        let tags_url = format!("{root}/api/tags");
        match client.get(&tags_url).send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(val) = resp.json::<Value>().await {
                    let mut models: Vec<String> = Vec::new();
                    if let Some(arr) = val.get("models").and_then(Value::as_array) {
                        for m in arr {
                            let Some(name) = m.get("name").and_then(Value::as_str) else {
                                continue;
                            };
                            models.push(name.to_string());
                            let param_sz =
                                m["details"]["parameter_size"].as_str().unwrap_or_default();
                            let quant = m["details"]["quantization_level"]
                                .as_str()
                                .unwrap_or_default();
                            let fam = m["details"]["family"].as_str().unwrap_or_default();
                            let badge = if !param_sz.is_empty() {
                                param_sz.to_string()
                            } else {
                                "local".to_string()
                            };
                            let mut desc_parts = Vec::new();
                            if !fam.is_empty() {
                                desc_parts.push(fam.to_string());
                            }
                            if !quant.is_empty() {
                                desc_parts.push(quant.to_string());
                            }
                            if let Some(sz) = m["size"].as_u64() {
                                desc_parts.push(format!("{:.1} GB", sz as f64 / 1_073_741_824.0));
                            }
                            meta.insert(
                                name.to_string(),
                                ModelDisplayMeta {
                                    badge,
                                    description: if desc_parts.is_empty() {
                                        "ollama local model".into()
                                    } else {
                                        desc_parts.join(" · ")
                                    },
                                },
                            );
                        }
                    }
                    if !models.is_empty() {
                        models.sort();
                        return (ModelDiscoveryResult::Verified(models), meta);
                    }
                }
            }
            Err(_) => {
                return (
                    ModelDiscoveryResult::OfflineFallback {
                        models: fallback,
                        reason: format!("Ollama not reachable at {base} (run 'ollama serve')"),
                    },
                    meta,
                );
            }
            _ => {}
        }
    }

    if base.is_empty() {
        return (
            ModelDiscoveryResult::OfflineFallback {
                models: fallback,
                reason: "empty API base URL".into(),
            },
            meta,
        );
    }

    // OpenRouter `/models` is public even with a bogus key -> MUST verify via `/auth/key` first!
    if provider_name == "openrouter"
        && let Some(k) = api_key.filter(|s| !s.is_empty())
    {
        let auth_check_url = format!("{base}/auth/key");
        if let Ok(resp) = client.get(&auth_check_url).bearer_auth(k).send().await {
            let st = resp.status().as_u16();
            if st == 401 || st == 403 {
                let text = resp.text().await.unwrap_or_default();
                return (
                    ModelDiscoveryResult::Unauthorized(format!(
                        "HTTP {st}: {}",
                        truncate_to_width(&text, 120)
                    )),
                    meta,
                );
            }
        }
    }

    let models_url = format!("{base}/models");
    let mut req = client.get(&models_url);
    if provider_name == "anthropic" {
        if let Some(k) = api_key.filter(|s| !s.is_empty()) {
            req = req
                .header("x-api-key", k)
                .header("anthropic-version", "2023-06-01");
        }
    } else if let Some(k) = api_key.filter(|s| !s.is_empty()) {
        req = req.bearer_auth(k);
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let code = status.as_u16();
            if code == 401 || code == 403 {
                let text = resp.text().await.unwrap_or_default();
                return (
                    ModelDiscoveryResult::Unauthorized(format!(
                        "HTTP {code}: {}",
                        truncate_to_width(&text, 120)
                    )),
                    meta,
                );
            }
            if code == 400 {
                let text = resp.text().await.unwrap_or_default();
                let lower = text.to_ascii_lowercase();
                if lower.contains("api_key_invalid")
                    || lower.contains("invalid api key")
                    || lower.contains("authentication")
                {
                    return (
                        ModelDiscoveryResult::Unauthorized(format!(
                            "HTTP 400: {}",
                            truncate_to_width(&text, 120)
                        )),
                        meta,
                    );
                }
                return (
                    ModelDiscoveryResult::OfflineFallback {
                        models: fallback,
                        reason: format!(
                            "endpoint returned HTTP 400: {}",
                            truncate_to_width(&text, 80)
                        ),
                    },
                    meta,
                );
            }
            if code == 404 || code == 405 {
                return (ModelDiscoveryResult::NotSupported(fallback), meta);
            }
            if !status.is_success() {
                return (
                    ModelDiscoveryResult::OfflineFallback {
                        models: fallback,
                        reason: format!("endpoint returned HTTP {code}"),
                    },
                    meta,
                );
            }
            let Ok(val) = resp.json::<Value>().await else {
                return (ModelDiscoveryResult::Verified(fallback), meta);
            };
            let mut live: Vec<String> = Vec::new();
            if let Some(arr) = val.get("data").and_then(Value::as_array) {
                for m in arr {
                    let Some(id) = m.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    live.push(id.to_string());
                    let ctx = m["context_length"]
                        .as_u64()
                        .or_else(|| m["top_provider"]["context_length"].as_u64());
                    let prompt_px = m["pricing"]["prompt"]
                        .as_str()
                        .and_then(|s| s.parse::<f64>().ok())
                        .map(|p| p * 1_000_000.0);
                    let comp_px = m["pricing"]["completion"]
                        .as_str()
                        .and_then(|s| s.parse::<f64>().ok())
                        .map(|p| p * 1_000_000.0);
                    let badge = ctx.map(format_ctx_tokens).unwrap_or_default();
                    let mut dparts = Vec::new();
                    if let Some(name) = m["name"].as_str().filter(|s| *s != id) {
                        dparts.push(truncate_to_width(name, 34));
                    }
                    if let (Some(pp), Some(cp)) = (prompt_px, comp_px) {
                        if pp == 0.0 && cp == 0.0 {
                            dparts.push("free".into());
                        } else {
                            dparts.push(format!("${pp:.2}/${cp:.2} per 1M"));
                        }
                    }
                    if !badge.is_empty() || !dparts.is_empty() {
                        meta.insert(
                            id.to_string(),
                            ModelDisplayMeta {
                                badge,
                                description: if dparts.is_empty() {
                                    format!("{provider_name} model")
                                } else {
                                    dparts.join(" · ")
                                },
                            },
                        );
                    }
                }
            }
            let mut ordered = Vec::new();
            for c in &fallback {
                if live.iter().any(|m| m == c) || live.is_empty() {
                    ordered.push(c.clone());
                }
            }
            live.sort();
            for m in live {
                if !ordered.contains(&m) {
                    ordered.push(m);
                }
            }
            if ordered.is_empty() {
                ordered = fallback;
            }
            (ModelDiscoveryResult::Verified(ordered), meta)
        }
        Err(e) => (
            ModelDiscoveryResult::OfflineFallback {
                models: fallback,
                reason: format!("network error: {}", truncate_to_width(&e.to_string(), 80)),
            },
            meta,
        ),
    }
}

/// Probes a provider's live auth + `/models` (or Ollama `/api/tags`) endpoint to BOTH verify
/// credentials accurately (including OpenRouter `/auth/key` & Gemini HTTP 400 `API_KEY_INVALID`)
/// and discover live models for the picker!
pub async fn discover_provider_models(
    provider_name: &str,
    api_base: &str,
    api_key: Option<&str>,
) -> ModelDiscoveryResult {
    discover_provider_models_with_meta(provider_name, api_base, api_key)
        .await
        .0
}

/// Interactive raw-mode `/login [provider]` workflow. Supports direct provider target
/// (`/login openrouter`) OR interactive arrow-key picker, verifying keys BEFORE saving!
pub async fn run_interactive_login<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    current_provider: &ProviderConfig,
) -> Result<Option<ProviderConfig>> {
    let ws = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    run_interactive_login_with_context(
        writer,
        dock,
        theme,
        current_provider,
        None,
        "arah-demotic",
        &ws,
    )
    .await
}

pub async fn run_interactive_login_for<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    current_provider: &ProviderConfig,
    preselected_provider: Option<&str>,
) -> Result<Option<ProviderConfig>> {
    let ws = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    run_interactive_login_with_context(
        writer,
        dock,
        theme,
        current_provider,
        preselected_provider,
        "arah-demotic",
        &ws,
    )
    .await
}

pub async fn run_interactive_login_with_context<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    current_provider: &ProviderConfig,
    preselected_provider: Option<&str>,
    active_profile: &str,
    workspace: &Path,
) -> Result<Option<ProviderConfig>> {
    let _ = write!(
        writer,
        "{}",
        osc7501_program_status(
            "blocked",
            Some("auth"),
            None,
            "arah-agent",
            Some("Provider sign-in")
        )
    );
    let _ = writer.flush();

    let preset = if let Some(target) = preselected_provider.and_then(find_preset) {
        target
    } else {
        let statuses = provider_auth_status_list(&current_provider.name);
        let items: Vec<SelectItem> = PROVIDER_PRESETS
            .iter()
            .zip(statuses.iter())
            .map(|(p, st)| {
                let badge = match st.source.as_str() {
                    "sub_ready" => "✓ sub ready".to_string(),
                    "sub_login" => "○ run login".to_string(),
                    "sub_missing" => "◌ CLI missing".to_string(),
                    "env" => format!("✓ env · {}", p.auth_badge),
                    "saved" => format!("✓ saved · {}", p.auth_badge),
                    "local" => p.auth_badge.to_string(),
                    _ => p.auth_badge.to_string(),
                };
                let desc = if let Some(fp) = &st.fingerprint {
                    format!("{} ({fp})", p.description)
                } else {
                    p.description.to_string()
                };
                SelectItem {
                    id: p.id.to_string(),
                    label: p.display_name.to_string(),
                    badge,
                    description: desc,
                }
            })
            .collect();

        let mut sel = SelectorState::new(
            "Connect Subscription (BYOS) or API Provider",
            "Top: use your existing Antigravity/Codex/Kimi/Claude/OpenCode plan via official ACP/CLI + MCP · Below: OpenRouter PKCE & direct API keys",
            items,
            true,
        );
        sel.select_by_id(&current_provider.name);

        let Some(chosen) = run_inline_selector(
            writer,
            dock,
            theme,
            &mut sel,
            None::<fn(&SelectItem, &mut ResolvedTheme)>,
        )?
        else {
            clear_auth_status(writer);
            return Ok(None);
        };
        let Some(p) = find_preset(&chosen.id) else {
            clear_auth_status(writer);
            return Ok(None);
        };
        p
    };

    let result = match preset.auth_mode {
        AuthMode::ByosSubscription => {
            login_byos_interactive(
                writer,
                dock,
                theme,
                preset,
                &current_provider.reasoning_effort,
                active_profile,
                workspace,
            )
            .await
        }
        AuthMode::OpenRouterPkce => login_openrouter_interactive(writer, dock, theme, preset).await,
        AuthMode::BrowserApiKey => login_browser_key_interactive(writer, dock, theme, preset).await,
        AuthMode::LocalNoKey => login_local_ollama_interactive(writer, dock, theme, preset).await,
        AuthMode::CustomPkceOAuth => login_custom_pkce_interactive(writer, dock, theme).await,
        AuthMode::DeviceCodeOAuth => login_device_flow_interactive(writer, dock, theme).await,
        AuthMode::CustomOpenAi => login_custom_openai_interactive(writer, dock, theme).await,
    };

    let result = result.map(|opt| {
        opt.map(|mut cfg| {
            if cfg.reasoning_effort.is_empty() && !current_provider.reasoning_effort.is_empty() {
                cfg.reasoning_effort = current_provider.reasoning_effort.clone();
                let _ = persist_provider_config(&cfg);
            }
            cfg
        })
    });

    clear_auth_status(writer);
    result
}

/// Interactive `/login logout` credential revocation picker.
pub fn run_interactive_logout<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
) -> Result<Option<String>> {
    let saved = load_saved_credentials_map();
    if saved.is_empty() {
        dock.commit_above(
            writer,
            &format!(
                "  {} No saved credentials in credentials.env.",
                theme.muted("·")
            ),
        )?;
        return Ok(None);
    }
    let items: Vec<SelectItem> = saved
        .iter()
        .map(|(k, v)| SelectItem {
            id: k.clone(),
            label: k.clone(),
            badge: mask_key_fingerprint(v),
            description: "Remove saved credential from ~/.config/arah-agent/credentials.env".into(),
        })
        .collect();
    let mut sel = SelectorState::new(
        "Remove Saved Credential",
        "Select a key to revoke from credentials.env",
        items,
        false,
    );
    let Some(picked) = run_inline_selector(
        writer,
        dock,
        theme,
        &mut sel,
        None::<fn(&SelectItem, &mut ResolvedTheme)>,
    )?
    else {
        return Ok(None);
    };
    remove_credential(&picked.id)?;
    dock.commit_above(
        writer,
        &format!(
            "  {} Removed {} from credentials.env",
            theme.ok("✓"),
            picked.id
        ),
    )?;
    Ok(Some(picked.id))
}

fn clear_auth_status<W: Write>(writer: &mut W) {
    let _ = write!(
        writer,
        "{}",
        osc7501_program_status("idle", None, None, "arah-agent", None)
    );
    let _ = writer.flush();
}

/// Official BYOS subscription connection flow (`sub:antigravity`, `sub:codex`, `sub:kimi`, `sub:claude`, `sub:opencode`):
/// - Strictly passive CLI & auth probe (zero OAuth token spoofing!)
/// - Shows clear compliance guidance (especially Anthropic's consumer sub rule!)
/// - Lets user either activate the official ACP/CLI driver inside `arah-agent` OR install the
///   official `arah-agent mcp` bridge + Arah `SKILL.md` into Antigravity / Claude / Codex / Kimi / OpenCode!
async fn login_byos_interactive<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    preset: &ProviderPreset,
    current_effort: &str,
    active_profile: &str,
    workspace: &Path,
) -> Result<Option<ProviderConfig>> {
    let Some(kind) = ByosKind::from_provider_name(preset.id) else {
        return Ok(None);
    };
    let probe = probe_byos_cli(kind);
    let status_line = if probe.installed && probe.credentials_detected {
        format!(
            "  {} {} detected at {} (cached subscription login found)",
            theme.ok("●"),
            theme.bold(preset.display_name),
            probe.binary_path.as_deref().unwrap_or(&probe.binary_name)
        )
    } else if probe.installed {
        format!(
            "  {} {} detected at {} (run `{}` in a shell if not yet logged in)",
            theme.warn("○"),
            theme.bold(preset.display_name),
            probe.binary_path.as_deref().unwrap_or(&probe.binary_name),
            probe.login_command
        )
    } else {
        format!(
            "  {} `{}` CLI not found in PATH (install it first and run `{}`)",
            theme.warn("◌"),
            probe.binary_name,
            probe.login_command
        )
    };
    dock.commit_above(writer, &status_line)?;
    dock.commit_above(
        writer,
        &format!(
            "  {} {}",
            theme.muted("Policy:"),
            theme.dim(&probe.compliance_note)
        ),
    )?;

    let mcp_target = match kind {
        ByosKind::Antigravity => "antigravity",
        ByosKind::Codex => "codex",
        ByosKind::Kimi => "kimi",
        ByosKind::Claude => "claude",
        ByosKind::OpenCode => "opencode",
        ByosKind::CustomAcp => "antigravity",
    };

    let mut items = Vec::new();
    if kind == ByosKind::Claude {
        items.push(SelectItem {
            id: "install_mcp".into(),
            label: "Install `arah-agent mcp` bridge into Claude Code (Recommended for Pro/Max)".into(),
            badge: "Compliant".into(),
            description: "Writes .mcp.json + Arah SKILL.md so native `claude` uses your Pro/Max sub with all arah-agent tools".into(),
        });
        items.push(SelectItem {
            id: "activate_byos".into(),
            label: format!("Activate `{}` driver inside arah-agent ({})", preset.id, probe.protocol),
            badge: "CLI Subprocess".into(),
            description: "Spawns local `claude` CLI in stream-json mode with --mcp-config (for API/enterprise use)".into(),
        });
    } else {
        items.push(SelectItem {
            id: "activate_byos".into(),
            label: format!("Activate {} inside arah-agent ({})", preset.display_name, probe.protocol),
            badge: if probe.installed { "Ready" } else { "Install CLI" }.into(),
            description: "Uses your subscription via official subprocess protocol + auto-injects `arah-agent mcp`".into(),
        });
        items.push(SelectItem {
            id: "install_mcp".into(),
            label: format!("Install `arah-agent mcp` bridge into {mcp_target} (use inside native app/CLI)"),
            badge: "Official MCP".into(),
            description: "Writes workspace MCP config + Arah paradigm SKILL.md (preserving existing MCP servers)".into(),
        });
    }

    let mut sel = SelectorState::new(
        format!("{} Setup", preset.display_name),
        "Choose how to connect your subscription (zero OAuth spoofing)",
        items,
        false,
    );
    let Some(choice) = run_inline_selector(
        writer,
        dock,
        theme,
        &mut sel,
        None::<fn(&SelectItem, &mut ResolvedTheme)>,
    )?
    else {
        return Ok(None);
    };

    if choice.id == "install_mcp" {
        let outcome = crate::mcp::install_mcp_bridge(mcp_target, workspace, active_profile, false)?;
        dock.commit_above(
            writer,
            &format!(
                "  {} Installed MCP bridge at {}",
                theme.ok("✓"),
                outcome.config_path.display()
            ),
        )?;
        if let Some(sp) = outcome.skill_path {
            dock.commit_above(
                writer,
                &format!(
                    "  {} Installed Arah paradigm skill at {}",
                    theme.ok("✓"),
                    sp.display()
                ),
            )?;
        }
        dock.commit_above(
            writer,
            &format!("  {} {}", theme.accent("Next:"), outcome.next_step),
        )?;
        return Ok(None);
    }

    let model = if preset.curated_models.len() > 1 {
        let model_items: Vec<SelectItem> = preset
            .curated_models
            .iter()
            .enumerate()
            .map(|(i, m)| SelectItem {
                id: (*m).to_string(),
                label: (*m).to_string(),
                badge: if i == 0 {
                    "Default".into()
                } else {
                    String::new()
                },
                description: format!("{} model", preset.display_name),
            })
            .collect();
        let mut msel = SelectorState::new(
            format!("Select {} Model", preset.display_name),
            "Choose `default` to honor the CLI's own configured subscription model",
            model_items,
            false,
        );
        match run_inline_selector(
            writer,
            dock,
            theme,
            &mut msel,
            None::<fn(&SelectItem, &mut ResolvedTheme)>,
        )? {
            Some(picked) => picked.id,
            None => return Ok(None),
        }
    } else {
        preset.default_model.to_string()
    };

    let cfg = ProviderConfig {
        name: preset.id.to_string(),
        model,
        api_base: String::new(),
        api_key_env: String::new(),
        reasoning_effort: current_effort.to_string(),
        ..Default::default()
    };
    let cfg_path = persist_provider_config(&cfg)?;
    dock.commit_above(
        writer,
        &format!(
            "  {} Active BYOS subscription: {} · {} (saved to {})",
            theme.ok("✓"),
            theme.bold(&cfg.name),
            theme.accent(&cfg.model),
            theme.muted(&cfg_path.display().to_string())
        ),
    )?;
    if !probe.installed {
        dock.commit_above(
            writer,
            &format!(
                "  {} Install `{}` and run `{}` before sending your first prompt.",
                theme.warn("!"),
                probe.binary_name,
                probe.login_command
            ),
        )?;
    }
    Ok(Some(cfg))
}

async fn login_openrouter_interactive<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    preset: &ProviderPreset,
) -> Result<Option<ProviderConfig>> {
    let existing = resolve_existing_key(preset.default_env_key);
    let chosen_method = if let Some((ref k, src)) = existing {
        let method_items = vec![
            SelectItem {
                id: "quick_activate".into(),
                label: format!(
                    "Activate OpenRouter immediately ({})",
                    mask_key_fingerprint(k)
                ),
                badge: format!("✓ {src}"),
                description: format!(
                    "Switch to {} without re-authenticating",
                    preset.default_model
                ),
            },
            SelectItem {
                id: "reuse".into(),
                label: format!(
                    "Verify existing key & pick model ({})",
                    mask_key_fingerprint(k)
                ),
                badge: format!("✓ {src}"),
                description: "Keep existing OPENROUTER_API_KEY and browse live models".into(),
            },
            SelectItem {
                id: "pkce".into(),
                label: "Re-authenticate with OpenRouter (Browser OAuth PKCE)".into(),
                badge: "OAuth PKCE".into(),
                description: "Opens browser & exchanges key automatically via 127.0.0.1".into(),
            },
            SelectItem {
                id: "paste".into(),
                label: "Paste new API key manually".into(),
                badge: "Fallback".into(),
                description: "Paste sk-or-v1-... directly".into(),
            },
        ];
        let mut msel = SelectorState::new(
            "OpenRouter Authentication",
            "Existing key detected: choose action",
            method_items,
            false,
        );
        match run_inline_selector(
            writer,
            dock,
            theme,
            &mut msel,
            None::<fn(&SelectItem, &mut ResolvedTheme)>,
        )? {
            Some(m) => m.id,
            None => return Ok(None),
        }
    } else {
        "pkce".to_string()
    };

    if chosen_method == "quick_activate" {
        let cfg = ProviderConfig {
            name: preset.id.to_string(),
            model: preset.default_model.to_string(),
            api_base: preset.default_api_base.to_string(),
            api_key_env: preset.default_env_key.to_string(),
            ..Default::default()
        };
        let cfg_path = persist_provider_config(&cfg)?;
        dock.commit_above(
            writer,
            &format!(
                "  {} Switched to {} · {} (saved to {})",
                theme.ok("✓"),
                theme.bold(&cfg.name),
                theme.accent(&cfg.model),
                theme.muted(&cfg_path.display().to_string())
            ),
        )?;
        return Ok(Some(cfg));
    }

    let method_id = chosen_method;

    let (api_key, should_save) = match method_id.as_str() {
        "reuse" => (existing.map(|(k, _)| k).unwrap_or_default(), false),
        "paste" => {
            let opened = open_in_browser(preset.dashboard_url);
            let hint = if opened {
                format!("Opened {} · paste sk-or-v1-... below", preset.dashboard_url)
            } else {
                format!("Create key at {} · paste below", preset.dashboard_url)
            };
            let Some(k) =
                run_secret_prompt(writer, dock, theme, "OpenRouter API Key", &hint, false)?
            else {
                return Ok(None);
            };
            (k, true)
        }
        _ => {
            let mut server =
                LoopbackPkceServer::start_openrouter("https://openrouter.ai/auth").await?;
            let opened = open_in_browser(&server.launch_url);
            // On headless/SSH show the real public authorize URL instead of unreachable 127.0.0.1!
            let display_url = if opened {
                &server.launch_url
            } else {
                &server.authorize_url
            };
            let clickable = osc8_hyperlink(display_url, display_url);
            dock.commit_above(
                writer,
                &format!(
                    "  {} {}\n  {} Callback: {} (or paste a redirect URL / sk-or-... key directly)",
                    theme.accent("→"),
                    if opened {
                        format!("Opened OpenRouter sign-in in your browser ({clickable})")
                    } else {
                        format!("Open this link to sign in: {clickable}")
                    },
                    theme.dim("·"),
                    theme.muted(&server.callback_url)
                ),
            )?;

            let deadline = Instant::now() + Duration::from_secs(300);
            let mut frame_i = 0usize;
            let mut got_code: Option<String> = None;
            let mut pasted_direct_key: Option<String> = None;
            let mut switch_to_paste = false;
            let mut callback_err: Option<anyhow::Error> = None;

            loop {
                if let Ok(res) = server.rx.try_recv() {
                    match res {
                        Ok(c) => got_code = Some(c),
                        Err(e) => callback_err = Some(e),
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    callback_err = Some(anyhow::anyhow!("OAuth login timed out after 5 minutes"));
                    break;
                }
                let (w, _) = terminal_size_clamped();
                let sp = BRAILLE_SPINNER[frame_i % BRAILLE_SPINNER.len()];
                frame_i += 1;
                let msg = truncate_to_width(
                    "Waiting for OpenRouter browser auth (paste URL/key · k: manual · Esc: cancel)",
                    w.saturating_sub(6),
                );
                dock.paint(
                    writer,
                    &DockFrame {
                        lines: vec![format!(
                            "  {} {}",
                            theme.accent(sp),
                            theme.paint(&theme.fg_sgr, &msg)
                        )],
                        cursor: None,
                    },
                )?;
                if event::poll(Duration::from_millis(90))? {
                    match event::read()? {
                        Event::Key(k) if k.kind == KeyEventKind::Press => {
                            match (k.code, k.modifiers) {
                                (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                    dock.clear(writer)?;
                                    server.shutdown();
                                    return Ok(None);
                                }
                                (KeyCode::Char('k') | KeyCode::Char('K'), KeyModifiers::NONE) => {
                                    switch_to_paste = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        Event::Paste(raw) => {
                            if let Some(parsed) = parse_pasted_oauth_or_key(&raw) {
                                match parsed {
                                    PastedAuthInput::ApiKey(k) => {
                                        pasted_direct_key = Some(k);
                                        break;
                                    }
                                    PastedAuthInput::AuthCode(c) => {
                                        got_code = Some(c);
                                        break;
                                    }
                                }
                            }
                        }
                        Event::Resize(new_w, _) => dock.handle_resize(new_w as usize),
                        _ => {}
                    }
                }
            }
            dock.clear(writer)?;
            let verifier = server.pkce.verifier.clone();
            server.shutdown();

            if let Some(err) = callback_err {
                return Err(err);
            }
            if let Some(k) = pasted_direct_key {
                (k, true)
            } else if switch_to_paste {
                let Some(k) = run_secret_prompt(
                    writer,
                    dock,
                    theme,
                    "OpenRouter API Key",
                    &format!("Paste sk-or-v1-... from {}", preset.dashboard_url),
                    false,
                )?
                else {
                    return Ok(None);
                };
                (k, true)
            } else {
                let code = got_code.ok_or_else(|| anyhow::anyhow!("missing PKCE code"))?;
                dock.commit_above(
                    writer,
                    &format!(
                        "  {} Authorization received, exchanging PKCE S256 verifier for API key...",
                        theme.accent("→")
                    ),
                )?;
                let key = exchange_openrouter_pkce_code(
                    "https://openrouter.ai/api/v1/auth/keys",
                    &code,
                    &verifier,
                )
                .await?;
                (key, true)
            }
        }
    };

    finish_model_pick_and_save(
        writer,
        dock,
        theme,
        preset.id,
        preset.default_api_base,
        preset.default_env_key,
        preset.default_model,
        Some(&api_key),
        should_save,
    )
    .await
}

async fn login_browser_key_interactive<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    preset: &ProviderPreset,
) -> Result<Option<ProviderConfig>> {
    let existing = resolve_existing_key(preset.default_env_key);
    let mode_id = if let Some((ref k, src)) = existing {
        let choices = vec![
            SelectItem {
                id: "quick_activate".into(),
                label: format!(
                    "Activate {} immediately ({})",
                    preset.display_name,
                    mask_key_fingerprint(k)
                ),
                badge: format!("✓ {src}"),
                description: format!("Switch to {} without re-pasting key", preset.default_model),
            },
            SelectItem {
                id: "reuse".into(),
                label: format!(
                    "Verify {} & pick model ({})",
                    preset.default_env_key,
                    mask_key_fingerprint(k)
                ),
                badge: format!("✓ {src}"),
                description: "Query live /models and choose a model".into(),
            },
            SelectItem {
                id: "paste_new".into(),
                label: "Enter a new API key (Ctrl+O inside prompt opens dashboard)".into(),
                badge: "Verify first".into(),
                description: preset.dashboard_url.to_string(),
            },
        ];
        let mut sel = SelectorState::new(
            format!("{} Sign-In", preset.display_name),
            "Existing key found: activate, browse models, or replace key",
            choices,
            false,
        );
        match run_inline_selector(
            writer,
            dock,
            theme,
            &mut sel,
            None::<fn(&SelectItem, &mut ResolvedTheme)>,
        )? {
            Some(m) => m.id,
            None => return Ok(None),
        }
    } else {
        "paste_new".to_string()
    };

    if mode_id == "quick_activate" {
        let cfg = ProviderConfig {
            name: preset.id.to_string(),
            model: preset.default_model.to_string(),
            api_base: preset.default_api_base.to_string(),
            api_key_env: preset.default_env_key.to_string(),
            ..Default::default()
        };
        let cfg_path = persist_provider_config(&cfg)?;
        dock.commit_above(
            writer,
            &format!(
                "  {} Switched to {} · {} (saved to {})",
                theme.ok("✓"),
                theme.bold(&cfg.name),
                theme.accent(&cfg.model),
                theme.muted(&cfg_path.display().to_string())
            ),
        )?;
        return Ok(Some(cfg));
    }

    if mode_id == "reuse" {
        let k = existing.map(|(k, _)| k).unwrap_or_default();
        return finish_model_pick_and_save(
            writer,
            dock,
            theme,
            preset.id,
            preset.default_api_base,
            preset.default_env_key,
            preset.default_model,
            Some(&k),
            false,
        )
        .await;
    }

    if !preset.dashboard_url.is_empty() {
        let link = osc8_hyperlink(preset.dashboard_url, preset.dashboard_url);
        dock.commit_above(
            writer,
            &format!(
                "  {} Key dashboard: {link} (press Ctrl+O below to open in browser)",
                theme.accent("→")
            ),
        )?;
    }

    let mut last_err: Option<String> = None;
    loop {
        match run_secret_prompt_interactive(
            writer,
            dock,
            theme,
            &format!("{} ({})", preset.display_name, preset.default_env_key),
            "Masked input · verified live BEFORE overwriting saved keys",
            last_err.as_deref(),
            false,
            !preset.dashboard_url.is_empty(),
        )? {
            SecretPromptOutcome::Cancelled => return Ok(None),
            SecretPromptOutcome::OpenBrowser => {
                let opened = open_in_browser(preset.dashboard_url);
                dock.commit_above(
                    writer,
                    &format!(
                        "  {} {}",
                        theme.accent("→"),
                        if opened {
                            format!("Opened {} in your browser.", preset.dashboard_url)
                        } else {
                            format!("Open {} manually to create your key.", preset.dashboard_url)
                        }
                    ),
                )?;
                continue;
            }
            SecretPromptOutcome::Submitted(api_key) => {
                match finish_model_pick_and_save_inner(
                    writer,
                    dock,
                    theme,
                    preset.id,
                    preset.default_api_base,
                    preset.default_env_key,
                    preset.default_model,
                    Some(&api_key),
                    true,
                )
                .await?
                {
                    ModelPickOutcome::Saved(cfg) => return Ok(Some(cfg)),
                    ModelPickOutcome::Cancelled => return Ok(None),
                    ModelPickOutcome::Unauthorized(msg) => {
                        last_err = Some(format!(
                            "Key rejected ({msg}): retry below or press Esc to cancel"
                        ));
                        continue;
                    }
                }
            }
        }
    }
}

async fn login_local_ollama_interactive<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    preset: &ProviderPreset,
) -> Result<Option<ProviderConfig>> {
    let Some(base) = run_text_prompt(
        writer,
        dock,
        theme,
        "Ollama Base URL",
        "Press Enter for default local Ollama (auto-discovers installed models)",
        preset.default_api_base,
    )?
    else {
        return Ok(None);
    };
    let resolved_base = if base.is_empty() {
        preset.default_api_base.to_string()
    } else {
        base
    };
    finish_model_pick_and_save(
        writer,
        dock,
        theme,
        "ollama",
        &resolved_base,
        "",
        preset.default_model,
        None,
        false,
    )
    .await
}

/// Interactive RFC 7636 OAuth 2.0 PKCE S256 login for enterprise/team gateways.
async fn login_custom_pkce_interactive<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
) -> Result<Option<ProviderConfig>> {
    let Some(auth_ep) = run_text_prompt(
        writer,
        dock,
        theme,
        "OAuth Authorization URL (RFC 7636)",
        "e.g. https://auth.example.com/oauth2/authorize",
        "",
    )?
    else {
        return Ok(None);
    };
    let Some(token_ep) = run_text_prompt(
        writer,
        dock,
        theme,
        "OAuth Token Endpoint URL",
        "e.g. https://auth.example.com/oauth2/token",
        "",
    )?
    else {
        return Ok(None);
    };
    let Some(client_id) = run_text_prompt(
        writer,
        dock,
        theme,
        "OAuth Public Client ID",
        "Public PKCE client_id registered for http://127.0.0.1:<port>/callback",
        "",
    )?
    else {
        return Ok(None);
    };
    let Some(scope) = run_text_prompt(
        writer,
        dock,
        theme,
        "OAuth Scope",
        "Space-separated scopes (press Enter for 'openid profile')",
        "openid profile",
    )?
    else {
        return Ok(None);
    };
    let Some(api_base) = run_text_prompt(
        writer,
        dock,
        theme,
        "OpenAI-Compatible Inference Base URL",
        "e.g. https://llm.example.com/v1",
        "",
    )?
    else {
        return Ok(None);
    };
    if !auth_ep.starts_with("https://")
        || !token_ep.starts_with("http")
        || client_id.is_empty()
        || !api_base.starts_with("http")
    {
        dock.commit_above(
            writer,
            &format!(
                "  {} All OAuth URLs and client_id must be valid.",
                theme.error("✗")
            ),
        )?;
        return Ok(None);
    }

    let mut server = LoopbackPkceServer::start_with_state(&auth_ep, &client_id, &scope).await?;
    let opened = open_in_browser(&server.launch_url);
    let url_to_show = if opened {
        &server.launch_url
    } else {
        &server.authorize_url
    };
    let link = osc8_hyperlink(url_to_show, url_to_show);
    dock.commit_above(
        writer,
        &format!(
            "  {} {}",
            theme.accent("→"),
            if opened {
                format!("Opened OAuth PKCE login in browser ({link})")
            } else {
                format!("Open this link to sign in: {link}")
            }
        ),
    )?;

    let deadline = Instant::now() + Duration::from_secs(300);
    let mut frame_i = 0usize;
    let code_res: Result<String> = loop {
        if let Ok(r) = server.rx.try_recv() {
            break r;
        }
        if Instant::now() >= deadline {
            break Err(anyhow::anyhow!("OAuth PKCE login timed out"));
        }
        let (w, _) = terminal_size_clamped();
        let sp = BRAILLE_SPINNER[frame_i % BRAILLE_SPINNER.len()];
        frame_i += 1;
        let msg = truncate_to_width(
            "Waiting for OAuth PKCE callback (Esc to cancel)",
            w.saturating_sub(6),
        );
        dock.paint(
            writer,
            &DockFrame {
                lines: vec![format!(
                    "  {} {}",
                    theme.accent(sp),
                    theme.paint(&theme.fg_sgr, &msg)
                )],
                cursor: None,
            },
        )?;
        if event::poll(Duration::from_millis(90))? {
            match event::read()? {
                Event::Key(k)
                    if k.kind == KeyEventKind::Press
                        && matches!(
                            (k.code, k.modifiers),
                            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
                        ) =>
                {
                    dock.clear(writer)?;
                    server.shutdown();
                    return Ok(None);
                }
                Event::Resize(nw, _) => dock.handle_resize(nw as usize),
                _ => {}
            }
        }
    };
    dock.clear(writer)?;
    let verifier = server.pkce.verifier.clone();
    let cb_url = server.callback_url.clone();
    server.shutdown();

    let code = code_res?;
    let token = exchange_oauth_pkce_token(&token_ep, &client_id, &code, &cb_url, &verifier).await?;

    finish_model_pick_and_save(
        writer,
        dock,
        theme,
        "custom",
        &api_base,
        "ARAH_AGENT_API_KEY",
        "",
        Some(&token),
        true,
    )
    .await
}

async fn login_device_flow_interactive<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
) -> Result<Option<ProviderConfig>> {
    let Some(device_ep) = run_text_prompt(
        writer,
        dock,
        theme,
        "RFC 8628 Device Authorization URL",
        "e.g. https://auth.example.com/oauth2/device/code",
        "",
    )?
    else {
        return Ok(None);
    };
    let Some(token_ep) = run_text_prompt(
        writer,
        dock,
        theme,
        "OAuth Token Endpoint URL",
        "e.g. https://auth.example.com/oauth2/token",
        "",
    )?
    else {
        return Ok(None);
    };
    let Some(client_id) = run_text_prompt(
        writer,
        dock,
        theme,
        "OAuth Client ID",
        "Public CLI client_id registered with your gateway",
        "",
    )?
    else {
        return Ok(None);
    };
    let Some(scope) = run_text_prompt(
        writer,
        dock,
        theme,
        "OAuth Scope (optional)",
        "Press Enter for 'openid profile' or clear for IdP default",
        "openid profile",
    )?
    else {
        return Ok(None);
    };
    let Some(api_base) = run_text_prompt(
        writer,
        dock,
        theme,
        "OpenAI-Compatible Inference Base URL",
        "e.g. https://llm.example.com/v1",
        "",
    )?
    else {
        return Ok(None);
    };

    if !device_ep.starts_with("http")
        || !token_ep.starts_with("http")
        || client_id.is_empty()
        || !api_base.starts_with("http")
    {
        dock.commit_above(
            writer,
            &format!(
                "  {} Invalid device-flow URL or empty client_id.",
                theme.error("✗")
            ),
        )?;
        return Ok(None);
    }

    let dc = request_device_code(&device_ep, &client_id, &scope).await?;
    let launch = dc
        .verification_uri_complete
        .as_deref()
        .unwrap_or(&dc.verification_uri);
    let opened = open_in_browser(launch);
    let link = osc8_hyperlink(launch, launch);
    dock.commit_above(
        writer,
        &format!(
            "  {} Enter code {} at {}{}",
            theme.accent("→"),
            theme.bold(&dc.user_code),
            link,
            if opened { " (opened in browser)" } else { "" }
        ),
    )?;

    let mut interval = Duration::from_secs(dc.interval.max(2));
    let deadline = Instant::now() + Duration::from_secs(dc.expires_in.min(900));
    let mut next_poll = Instant::now() + interval;
    let mut frame_i = 0usize;
    let token_res: Result<String> = loop {
        if Instant::now() >= deadline {
            break Err(anyhow::anyhow!("device authorization timed out"));
        }
        if Instant::now() >= next_poll {
            match poll_device_token_once(&token_ep, &client_id, &dc.device_code).await {
                Ok(DevicePollStep::AccessToken(t)) => break Ok(t),
                Ok(DevicePollStep::Pending) => {
                    next_poll = Instant::now() + interval;
                }
                Ok(DevicePollStep::SlowDown) => {
                    interval += Duration::from_secs(5);
                    next_poll = Instant::now() + interval;
                }
                Err(e) => break Err(e),
            }
        }
        let (w, _) = terminal_size_clamped();
        let sp = BRAILLE_SPINNER[frame_i % BRAILLE_SPINNER.len()];
        frame_i += 1;
        let msg = truncate_to_width(
            &format!(
                "Waiting for device approval (code {}) · Esc cancel",
                dc.user_code
            ),
            w.saturating_sub(6),
        );
        dock.paint(
            writer,
            &DockFrame {
                lines: vec![format!(
                    "  {} {}",
                    theme.accent(sp),
                    theme.paint(&theme.fg_sgr, &msg)
                )],
                cursor: None,
            },
        )?;
        if event::poll(Duration::from_millis(120))? {
            match event::read()? {
                Event::Key(k)
                    if k.kind == KeyEventKind::Press
                        && matches!(
                            (k.code, k.modifiers),
                            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
                        ) =>
                {
                    dock.clear(writer)?;
                    return Ok(None);
                }
                Event::Resize(nw, _) => dock.handle_resize(nw as usize),
                _ => {}
            }
        }
    };
    dock.clear(writer)?;
    let token = token_res?;

    finish_model_pick_and_save(
        writer,
        dock,
        theme,
        "custom",
        &api_base,
        "ARAH_AGENT_API_KEY",
        "",
        Some(&token),
        true,
    )
    .await
}

async fn login_custom_openai_interactive<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
) -> Result<Option<ProviderConfig>> {
    let Some(base) = run_text_prompt(
        writer,
        dock,
        theme,
        "Custom API Base URL",
        "Must start with http:// or https:// (e.g. http://127.0.0.1:8000/v1)",
        "http://127.0.0.1:8000/v1",
    )?
    else {
        return Ok(None);
    };
    if !base.starts_with("http://") && !base.starts_with("https://") {
        dock.commit_above(
            writer,
            &format!("  {} Invalid API base URL '{base}'", theme.error("✗")),
        )?;
        return Ok(None);
    }
    let Some(key_val) = run_secret_prompt(
        writer,
        dock,
        theme,
        "API Key (optional for local servers)",
        "Leave empty and press Enter if your local server needs no key",
        true,
    )?
    else {
        return Ok(None);
    };
    let (env_key, should_save) = if key_val.is_empty() {
        (String::new(), false)
    } else {
        (custom_env_key_for_url(&base), true)
    };
    finish_model_pick_and_save(
        writer,
        dock,
        theme,
        "custom",
        &base,
        &env_key,
        "",
        if key_val.is_empty() {
            None
        } else {
            Some(key_val.as_str())
        },
        should_save,
    )
    .await
}

fn curated_models_for(provider_name: &str) -> Vec<String> {
    find_preset(provider_name)
        .map(|p| p.curated_models.iter().map(|s| (*s).to_string()).collect())
        .unwrap_or_default()
}

enum ModelPickOutcome {
    Saved(ProviderConfig),
    Unauthorized(String),
    Cancelled,
}

/// Verifies credentials live BEFORE saving to disk, discovers models with an animated cancelable
/// spinner, runs interactive arrow-key model selector, warns if a shell env var shadows
/// `credentials.env`, and saves config.
#[allow(clippy::too_many_arguments)]
pub async fn finish_model_pick_and_save<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    provider_name: &str,
    api_base: &str,
    api_key_env: &str,
    default_model: &str,
    api_key: Option<&str>,
    save_new_credential: bool,
) -> Result<Option<ProviderConfig>> {
    match finish_model_pick_and_save_inner(
        writer,
        dock,
        theme,
        provider_name,
        api_base,
        api_key_env,
        default_model,
        api_key,
        save_new_credential,
    )
    .await?
    {
        ModelPickOutcome::Saved(cfg) => Ok(Some(cfg)),
        ModelPickOutcome::Unauthorized(msg) => {
            dock.commit_above(
                writer,
                &format!(
                    "  {} Provider rejected credentials ({msg}). Existing saved keys were NOT overwritten.",
                    theme.error("✗")
                ),
            )?;
            Ok(None)
        }
        ModelPickOutcome::Cancelled => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_model_pick_and_save_inner<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    provider_name: &str,
    api_base: &str,
    api_key_env: &str,
    default_model: &str,
    api_key: Option<&str>,
    save_new_credential: bool,
) -> Result<ModelPickOutcome> {
    let p_owned = provider_name.to_string();
    let b_owned = api_base.to_string();
    let k_owned = api_key.map(ToString::to_string);
    let handle = tokio::spawn(async move {
        discover_provider_models_with_meta(&p_owned, &b_owned, k_owned.as_deref()).await
    });

    let mut tick: usize = 0;
    let (discovery, model_meta) = loop {
        if handle.is_finished() {
            break handle.await.unwrap_or_else(|_| {
                (
                    ModelDiscoveryResult::OfflineFallback {
                        models: curated_models_for(provider_name),
                        reason: "model discovery task interrupted".into(),
                    },
                    BTreeMap::new(),
                )
            });
        }
        let (w, _) = terminal_size_clamped();
        let spin = BRAILLE_SPINNER[tick % BRAILLE_SPINNER.len()];
        let probe_msg = truncate_to_width(
            &format!("Verifying connection & discovering models from {api_base}… (Esc cancel)"),
            w.saturating_sub(6),
        );
        dock.paint(
            writer,
            &DockFrame {
                lines: vec![format!("  {} {probe_msg}", theme.accent(spin))],
                cursor: None,
            },
        )?;
        tick = tick.wrapping_add(1);
        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(k)
                    if k.kind == KeyEventKind::Press
                        && matches!(
                            (k.code, k.modifiers),
                            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
                        ) =>
                {
                    handle.abort();
                    dock.clear(writer)?;
                    return Ok(ModelPickOutcome::Cancelled);
                }
                Event::Resize(nw, _) => dock.handle_resize(nw as usize),
                _ => {}
            }
        }
    };
    dock.clear(writer)?;

    let (models, status_note) = match discovery {
        ModelDiscoveryResult::Verified(m) => (
            m,
            format!(
                "{} Verified connection · discovered models live",
                theme.ok("✓")
            ),
        ),
        ModelDiscoveryResult::Unauthorized(msg) => {
            return Ok(ModelPickOutcome::Unauthorized(msg));
        }
        ModelDiscoveryResult::NotSupported(m) => (
            m,
            format!(
                "{} Endpoint does not expose /models (HTTP 404/405); showing curated models",
                theme.muted("·")
            ),
        ),
        ModelDiscoveryResult::OfflineFallback { models: m, reason } => (
            m,
            format!("{} {reason}; showing curated models", theme.warn("!")),
        ),
    };
    dock.commit_above(writer, &format!("  {status_note}"))?;

    if save_new_credential
        && !api_key_env.is_empty()
        && let Some(k) = api_key.filter(|s| !s.is_empty())
    {
        let saved_at = save_credential(api_key_env, k)?;
        dock.commit_above(
            writer,
            &format!(
                "  {} Saved {} ({}) to {} (0600)",
                theme.ok("✓"),
                api_key_env,
                mask_key_fingerprint(k),
                saved_at.display()
            ),
        )?;
        if let Ok(env_val) = std::env::var(api_key_env)
            && !env_val.trim().is_empty()
            && env_val.trim() != k.trim()
        {
            dock.commit_above(
                writer,
                &format!(
                    "  {} Note: ${api_key_env} is exported in your current shell and overrides credentials.env (run `unset {api_key_env}` to use the newly saved key).",
                    theme.warn("!")
                ),
            )?;
        }
    }

    let chosen_model = if models.is_empty() {
        let Some(m) = run_text_prompt(
            writer,
            dock,
            theme,
            "Model ID",
            "Enter the exact model identifier served by your endpoint",
            default_model,
        )?
        else {
            return Ok(ModelPickOutcome::Cancelled);
        };
        m
    } else {
        let mut items: Vec<SelectItem> = models
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let meta = model_meta.get(m);
                let badge = if let Some(mm) = meta
                    && !mm.badge.is_empty()
                {
                    if i == 0 {
                        format!("✓ {}", mm.badge)
                    } else {
                        mm.badge.clone()
                    }
                } else if i == 0 {
                    "Recommended".into()
                } else {
                    String::new()
                };
                let description = meta
                    .filter(|mm| !mm.description.is_empty())
                    .map(|mm| mm.description.clone())
                    .unwrap_or_else(|| format!("{provider_name} model"));
                SelectItem {
                    id: m.clone(),
                    label: m.clone(),
                    badge,
                    description,
                }
            })
            .collect();
        items.push(SelectItem {
            id: "__custom__".into(),
            label: "Enter custom model ID...".into(),
            badge: "Manual".into(),
            description: "Type any model identifier manually".into(),
        });
        let mut msel = SelectorState::new(
            format!("Select {provider_name} Model"),
            "Type to filter · Enter to activate",
            items,
            true,
        );
        if !default_model.is_empty() {
            msel.select_by_id(default_model);
        }
        let Some(picked) = run_inline_selector(
            writer,
            dock,
            theme,
            &mut msel,
            None::<fn(&SelectItem, &mut ResolvedTheme)>,
        )?
        else {
            return Ok(ModelPickOutcome::Cancelled);
        };
        if picked.id == "__custom__" {
            let Some(m) = run_text_prompt(
                writer,
                dock,
                theme,
                "Custom Model ID",
                "Enter exact model ID",
                default_model,
            )?
            else {
                return Ok(ModelPickOutcome::Cancelled);
            };
            m
        } else {
            picked.id
        }
    };

    let cfg = ProviderConfig {
        name: provider_name.to_string(),
        model: chosen_model,
        api_base: api_base.to_string(),
        api_key_env: api_key_env.to_string(),
        ..Default::default()
    };
    let cfg_path = persist_provider_config(&cfg)?;
    dock.commit_above(
        writer,
        &format!(
            "  {} Connected {} · model {} (saved to {})",
            theme.ok("✓"),
            theme.bold(&cfg.name),
            theme.accent(&cfg.model),
            theme.muted(&cfg_path.display().to_string())
        ),
    )?;
    Ok(ModelPickOutcome::Saved(cfg))
}

/// Interactive `/model` live switcher using current active provider credentials (supports BYOS too!).
pub async fn run_interactive_model_picker<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    current: &ProviderConfig,
) -> Result<Option<ProviderConfig>> {
    if current.name == "mock" {
        dock.commit_above(
            writer,
            &format!(
                "  {} Run /login first to connect a subscription or API provider.",
                theme.warn("!")
            ),
        )?;
        return Ok(None);
    }
    if is_byos_provider_name(&current.name) {
        let curated = curated_models_for(&current.name);
        let mut items: Vec<SelectItem> = curated
            .into_iter()
            .map(|m| SelectItem {
                id: m.clone(),
                label: m,
                badge: "BYOS".into(),
                description: format!("{} subscription model", current.name),
            })
            .collect();
        items.push(SelectItem {
            id: "__custom__".into(),
            label: "Enter custom model ID...".into(),
            badge: "Manual".into(),
            description: "Pass any model slug supported by your CLI subscription".into(),
        });
        let mut msel = SelectorState::new(
            format!("Select {} Model", current.name),
            "Choose `default` to follow your subscription CLI default",
            items,
            true,
        );
        msel.select_by_id(&current.model);
        let Some(picked) = run_inline_selector(
            writer,
            dock,
            theme,
            &mut msel,
            None::<fn(&SelectItem, &mut ResolvedTheme)>,
        )?
        else {
            return Ok(None);
        };
        let model = if picked.id == "__custom__" {
            let Some(m) = run_text_prompt(
                writer,
                dock,
                theme,
                "BYOS Model ID",
                "Enter exact model ID (or `default`)",
                &current.model,
            )?
            else {
                return Ok(None);
            };
            m
        } else {
            picked.id
        };
        let mut cfg = current.clone();
        cfg.model = model;
        persist_provider_config(&cfg)?;
        return Ok(Some(cfg));
    }
    let key = resolve_existing_key(&current.api_key_env).map(|(k, _)| k);
    let picked = finish_model_pick_and_save(
        writer,
        dock,
        theme,
        &current.name,
        &current.api_base,
        &current.api_key_env,
        &current.model,
        key.as_deref(),
        false,
    )
    .await?;
    if let Some(mut cfg) = picked {
        if !current.reasoning_effort.is_empty() && cfg.reasoning_effort.is_empty() {
            cfg.reasoning_effort = current.reasoning_effort.clone();
            let _ = persist_provider_config(&cfg);
        }
        return Ok(Some(cfg));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_byos_preset_and_aliases_resolve_cleanly() {
        let preset = find_preset("sub:opencode").expect("sub:opencode preset must exist");
        assert_eq!(preset.id, "sub:opencode");
        assert_eq!(preset.auth_mode, AuthMode::ByosSubscription);
        assert_eq!(preset.default_model, "default");
        assert!(preset.description.contains("opencode acp"));
        assert!(preset.description.contains("opencode auth login"));
        assert!(preset.description.contains("arah-agent setup-mcp opencode"));
        assert!(!preset.display_name.contains('—') && !preset.display_name.contains("--"));
        assert!(!preset.description.contains('—') && !preset.description.contains("--"));

        for alias in [
            "opencode",
            "opencode-sub",
            "opencode-cli",
            "OPENCODE",
            "sub:opencode/anthropic/claude-sonnet-4-5",
        ] {
            let resolved = find_preset(alias).unwrap_or_else(|| panic!("alias '{alias}' failed"));
            assert_eq!(resolved.id, "sub:opencode");
        }
        assert_eq!(ByosKind::OpenCode.mcp_target_name(), "opencode");
    }

    #[test]
    fn provider_auth_status_list_normalizes_byos_aliases_and_model_targets() {
        for active_input in [
            "opencode",
            "OPENCODE",
            "opencode-sub",
            "sub:opencode",
            "sub:opencode/anthropic/claude-sonnet-4-5",
        ] {
            let list = provider_auth_status_list(active_input);
            let active_ids: Vec<&str> = list
                .iter()
                .filter(|s| s.active)
                .map(|s| s.id.as_str())
                .collect();
            assert_eq!(
                active_ids,
                vec!["sub:opencode"],
                "expected active preset 'sub:opencode' for input '{active_input}'"
            );
        }
    }
}
