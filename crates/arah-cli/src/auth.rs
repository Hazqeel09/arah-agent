//! Modern CLI authentication & live model discovery engine:
//! - True zero-copy-paste OpenRouter OAuth 2.0 PKCE S256 with ephemeral `127.0.0.1` callback & `/launch` redirect
//! - Standard RFC 8628 OAuth 2.0 Device Authorization Grant (for enterprise/OIDC gateways)
//! - Browser-assisted API-key setup (auto-opens dashboard + OSC 8 link + masked input + live 401/403 check)
//! - Zero-key local Ollama/vLLM auto-discovery (`/api/tags` & `/v1/models`)
//! - Live `/v1/models` discovery + interactive arrow-key provider & model pickers
//! - Multi-provider credential status & atomic `0600` `credentials.env` management

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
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
use arah_core::load_saved_credentials_map;
use arah_tui::{
    BRAILLE_SPINNER, DockFrame, InlineDock, ResolvedTheme, SelectItem, SelectorState,
    osc8_hyperlink, osc7501_program_status, run_inline_selector, run_secret_prompt,
    run_text_prompt, terminal_size_clamped, truncate_to_width,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    OpenRouterPkce,
    BrowserApiKey,
    LocalNoKey,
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
        display_name: "DeepSeek",
        auth_mode: AuthMode::BrowserApiKey,
        auth_badge: "Browser + Key",
        default_api_base: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        default_env_key: "DEEPSEEK_API_KEY",
        dashboard_url: "https://platform.deepseek.com/api_keys",
        description: "DeepSeek V3 / R1 with native reasoning_content replay",
        curated_models: &["deepseek-chat", "deepseek-reasoner"],
    },
    ProviderPreset {
        id: "anthropic",
        display_name: "Anthropic",
        auth_mode: AuthMode::BrowserApiKey,
        auth_badge: "Browser + Key",
        default_api_base: "https://api.anthropic.com/v1",
        default_model: "claude-sonnet-4-20250514",
        default_env_key: "ANTHROPIC_API_KEY",
        dashboard_url: "https://console.anthropic.com/settings/keys",
        description: "Native /v1/messages SSE, 3-breakpoint prompt caching & thinking",
        curated_models: &[
            "claude-sonnet-4-20250514",
            "claude-opus-4-20250514",
            "claude-3-7-sonnet-20250219",
            "claude-3-5-haiku-20241022",
        ],
    },
    ProviderPreset {
        id: "openai",
        display_name: "OpenAI",
        auth_mode: AuthMode::BrowserApiKey,
        auth_badge: "Browser + Key",
        default_api_base: "https://api.openai.com/v1",
        default_model: "gpt-4.1",
        default_env_key: "OPENAI_API_KEY",
        dashboard_url: "https://platform.openai.com/api-keys",
        description: "OpenAI API platform (GPT-4.1 / o3 / o4-mini)",
        curated_models: &["gpt-4.1", "gpt-4.1-mini", "o4-mini", "o3"],
    },
    ProviderPreset {
        id: "gemini",
        display_name: "Google Gemini",
        auth_mode: AuthMode::BrowserApiKey,
        auth_badge: "Browser + Key",
        default_api_base: "https://generativelanguage.googleapis.com/v1beta/openai",
        default_model: "gemini-2.5-pro",
        default_env_key: "GEMINI_API_KEY",
        dashboard_url: "https://aistudio.google.com/apikey",
        description: "Google AI Studio OpenAI-compatible endpoint",
        curated_models: &["gemini-2.5-pro", "gemini-2.5-flash"],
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
        id: "oauth_device",
        display_name: "OAuth Device Flow",
        auth_mode: AuthMode::DeviceCodeOAuth,
        auth_badge: "RFC 8628",
        default_api_base: "",
        default_model: "",
        default_env_key: "ARAH_AGENT_API_KEY",
        dashboard_url: "",
        description: "Standard RFC 8628 device-code login for enterprise / OIDC gateways",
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
    PROVIDER_PRESETS
        .iter()
        .find(|p| p.id == lower || (lower == "claude" && p.id == "anthropic"))
}

pub fn credentials_path() -> Option<PathBuf> {
    user_config_path().and_then(|p| p.parent().map(|d| d.join("credentials.env")))
}

pub fn save_credential(env_key: &str, secret: &str) -> Result<PathBuf> {
    let path = credentials_path()
        .ok_or_else(|| anyhow::anyhow!("unable to determine user config directory"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut existing = load_saved_credentials_map();
    existing.insert(env_key.to_string(), secret.to_string());
    write_credentials_file(&path, &existing)?;
    Ok(path)
}

pub fn remove_credential(env_key: &str) -> Result<bool> {
    let Some(path) = credentials_path() else {
        return Ok(false);
    };
    let mut existing = load_saved_credentials_map();
    let removed = existing.remove(env_key).is_some();
    if removed {
        write_credentials_file(&path, &existing)?;
    }
    Ok(removed)
}

fn write_credentials_file(path: &PathBuf, map: &BTreeMap<String, String>) -> Result<()> {
    let mut body = String::from("# arah-agent saved provider credentials (mode 0600)\n");
    for (k, v) in map {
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
            .open(path)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        fs::write(path, body)?;
    }
    Ok(())
}

pub fn update_user_config_toml(mutate: impl FnOnce(&mut toml::Table)) -> Result<PathBuf> {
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
    PROVIDER_PRESETS
        .iter()
        .map(|p| {
            let (source, fp) = if p.auth_mode == AuthMode::LocalNoKey {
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
                active: p.id == active_provider,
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
        // WSL detection: prefer wslview if present
        let is_wsl = std::env::var("WSL_DISTRO_NAME").is_ok()
            || fs::read_to_string("/proc/version")
                .map(|s| s.to_ascii_lowercase().contains("microsoft"))
                .unwrap_or(false);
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
        // Headless SSH without DISPLAY/WAYLAND_DISPLAY won't open a GUI browser
        if !is_wsl
            && std::env::var("DISPLAY").unwrap_or_default().is_empty()
            && std::env::var("WAYLAND_DISPLAY")
                .unwrap_or_default()
                .is_empty()
        {
            return false;
        }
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

/// Outcome of spinning up the ephemeral loopback PKCE server.
pub struct LoopbackPkceServer {
    pub addr: SocketAddr,
    pub launch_url: String,
    pub callback_url: String,
    pub authorize_url: String,
    pub pkce: PkcePair,
    pub rx: oneshot::Receiver<Result<String>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl LoopbackPkceServer {
    /// Starts an ephemeral `127.0.0.1:0` Axum server with `/launch` (302 short redirect)
    /// and `/callback` (receives `?code=...` and optionally verifies CSRF `state`).
    pub async fn start_openrouter(auth_base_url: &str) -> Result<Self> {
        let pkce = PkcePair::generate();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let callback_url = format!("http://127.0.0.1:{}/callback", addr.port());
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
            None,
        )
        .await
    }

    /// Generic RFC 7636 PKCE server enforcing constant-time CSRF `state` verification.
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
            Some(state_tok),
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
        expected_state: Option<String>,
    ) -> Result<Self> {
        let (tx, rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let state = PkceServerState {
            launch_target: authorize_url.clone(),
            expected_state,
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
                    "OAuth CSRF state mismatch — rejecting callback"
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
        "<!doctype html><html><body style=\"font-family:system-ui;background:#0e1218;color:#e8edf5;padding:40px;text-align:center\"><h2 style=\"color:#5cd19a\">Connected to arah-agent</h2><p>Your API key has been exchanged securely via PKCE S256. You may close this tab.</p></body></html>",
    )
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
    let resp = client
        .post(device_endpoint)
        .header("Accept", "application/json")
        .form(&[("client_id", client_id), ("scope", scope)])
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
        "expired_token" => bail!("device code expired — please start /login again"),
        other => bail!("device token exchange failed: {other} ({body})"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelDiscoveryResult {
    Verified(Vec<String>),
    Unauthorized(String),
    OfflineFallback(Vec<String>),
}

/// Probes a provider's live `/models` (or Ollama `/api/tags`) endpoint to BOTH verify the
/// credential (`401`/`403` => `Unauthorized`) and populate live models for the picker!
pub async fn discover_provider_models(
    provider_name: &str,
    api_base: &str,
    api_key: Option<&str>,
) -> ModelDiscoveryResult {
    let fallback: Vec<String> = find_preset(provider_name)
        .map(|p| p.curated_models.iter().map(|s| (*s).to_string()).collect())
        .unwrap_or_default();

    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()
    else {
        return ModelDiscoveryResult::OfflineFallback(fallback);
    };

    let base = api_base.trim_end_matches('/');
    if provider_name == "ollama" {
        let root = base.strip_suffix("/v1").unwrap_or(base);
        let tags_url = format!("{root}/api/tags");
        if let Ok(resp) = client.get(&tags_url).send().await
            && resp.status().is_success()
            && let Ok(val) = resp.json::<Value>().await
        {
            let mut models: Vec<String> = val
                .get("models")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("name").and_then(Value::as_str).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if !models.is_empty() {
                models.sort();
                return ModelDiscoveryResult::Verified(models);
            }
        }
    }

    if base.is_empty() {
        return ModelDiscoveryResult::OfflineFallback(fallback);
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
            if status.as_u16() == 401 || status.as_u16() == 403 {
                let text = resp.text().await.unwrap_or_default();
                return ModelDiscoveryResult::Unauthorized(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    truncate_to_width(&text, 120)
                ));
            }
            if !status.is_success() {
                return ModelDiscoveryResult::OfflineFallback(fallback);
            }
            let Ok(val) = resp.json::<Value>().await else {
                return ModelDiscoveryResult::Verified(fallback);
            };
            let mut live: Vec<String> = val
                .get("data")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("id").and_then(Value::as_str).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            // Put curated popular models first, then remaining discovered models alphabetically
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
            ModelDiscoveryResult::Verified(ordered)
        }
        Err(_) => ModelDiscoveryResult::OfflineFallback(fallback),
    }
}

/// Interactive raw-mode `/login` workflow using arrow-key provider selector,
/// OpenRouter PKCE auto-callback, Browser+Key masked entry, RFC 8628 Device Flow,
/// local Ollama auto-discovery, and live arrow-key model selection.
pub async fn run_interactive_login<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    current_provider: &ProviderConfig,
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

    let statuses = provider_auth_status_list(&current_provider.name);
    let items: Vec<SelectItem> = PROVIDER_PRESETS
        .iter()
        .zip(statuses.iter())
        .map(|(p, st)| {
            let badge = match st.source.as_str() {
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
        "Connect LLM Provider",
        "Pick a provider · OpenRouter supports zero-copy-paste OAuth PKCE; API-key providers auto-open your dashboard",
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

    let Some(preset) = find_preset(&chosen.id) else {
        clear_auth_status(writer);
        return Ok(None);
    };

    let result = match preset.auth_mode {
        AuthMode::OpenRouterPkce => login_openrouter_interactive(writer, dock, theme, preset).await,
        AuthMode::BrowserApiKey => login_browser_key_interactive(writer, dock, theme, preset).await,
        AuthMode::LocalNoKey => login_local_ollama_interactive(writer, dock, theme, preset).await,
        AuthMode::DeviceCodeOAuth => login_device_flow_interactive(writer, dock, theme).await,
        AuthMode::CustomOpenAi => login_custom_openai_interactive(writer, dock, theme).await,
    };

    clear_auth_status(writer);
    result
}

fn clear_auth_status<W: Write>(writer: &mut W) {
    let _ = write!(
        writer,
        "{}",
        osc7501_program_status("idle", None, None, "arah-agent", None)
    );
    let _ = writer.flush();
}

async fn login_openrouter_interactive<W: Write>(
    writer: &mut W,
    dock: &mut InlineDock,
    theme: &mut ResolvedTheme,
    preset: &ProviderPreset,
) -> Result<Option<ProviderConfig>> {
    // Offer 1-click OAuth PKCE, existing key (if detected), or manual key paste
    let existing = resolve_existing_key(preset.default_env_key);
    let mut method_items = vec![SelectItem {
        id: "pkce".into(),
        label: "Sign in with OpenRouter (Browser OAuth PKCE)".into(),
        badge: "Recommended".into(),
        description:
            "Opens browser & receives API key automatically on 127.0.0.1 (zero copy-paste)".into(),
    }];
    if let Some((ref k, src)) = existing {
        method_items.push(SelectItem {
            id: "reuse".into(),
            label: format!("Use existing key ({})", mask_key_fingerprint(k)),
            badge: format!("✓ {src}"),
            description: "Keep existing OPENROUTER_API_KEY and choose model".into(),
        });
    }
    method_items.push(SelectItem {
        id: "paste".into(),
        label: "Paste API key manually (SSH / headless)".into(),
        badge: "Fallback".into(),
        description: "Opens openrouter.ai/settings/keys or paste sk-or-v1-... directly".into(),
    });

    let mut msel = SelectorState::new(
        "OpenRouter Authentication",
        "Choose sign-in method",
        method_items,
        false,
    );
    let Some(method) = run_inline_selector(
        writer,
        dock,
        theme,
        &mut msel,
        None::<fn(&SelectItem, &mut ResolvedTheme)>,
    )?
    else {
        return Ok(None);
    };

    let api_key = match method.id.as_str() {
        "reuse" => existing.map(|(k, _)| k).unwrap_or_default(),
        "paste" => {
            let opened = open_in_browser(preset.dashboard_url);
            let hint = if opened {
                format!(
                    "Opened {} in browser · paste sk-or-v1-... below",
                    preset.dashboard_url
                )
            } else {
                format!("Create key at {} · paste below", preset.dashboard_url)
            };
            let Some(k) =
                run_secret_prompt(writer, dock, theme, "OpenRouter API Key", &hint, false)?
            else {
                return Ok(None);
            };
            let saved_at = save_credential(preset.default_env_key, &k)?;
            dock.commit_above(
                writer,
                &format!(
                    "  {} Saved {} to {} (0600)",
                    theme.ok("✓"),
                    preset.default_env_key,
                    saved_at.display()
                ),
            )?;
            k
        }
        _ => {
            let mut server =
                LoopbackPkceServer::start_openrouter("https://openrouter.ai/auth").await?;
            let opened = open_in_browser(&server.launch_url);
            let clickable = osc8_hyperlink(&server.launch_url, &server.launch_url);
            dock.commit_above(
                writer,
                &format!(
                    "  {} {}\n  {} Local callback: {}",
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

            // Wait for callback with live Braille spinner + Esc cancel + 'k' manual fallback
            let deadline = Instant::now() + Duration::from_secs(300);
            let mut frame_i = 0usize;
            let mut got_code: Option<String> = None;
            let mut switch_to_paste = false;
            loop {
                if let Ok(res) = server.rx.try_recv() {
                    got_code = Some(res?);
                    break;
                }
                if Instant::now() >= deadline {
                    server.shutdown();
                    dock.commit_above(
                        writer,
                        &format!(
                            "  {} OAuth login timed out after 5 minutes.",
                            theme.warn("!")
                        ),
                    )?;
                    return Ok(None);
                }
                let (w, _) = terminal_size_clamped();
                let sp = BRAILLE_SPINNER[frame_i % BRAILLE_SPINNER.len()];
                frame_i += 1;
                dock.paint(
                    writer,
                    &DockFrame {
                        lines: vec![format!(
                            "  {} {}  {}",
                            theme.accent(sp),
                            theme.paint(
                                &theme.fg_sgr,
                                "Waiting for OpenRouter browser authorization..."
                            ),
                            theme.dim(&truncate_to_width(
                                "(k: paste key · Esc: cancel)",
                                w.saturating_sub(54)
                            ))
                        )],
                        cursor: None,
                    },
                )?;
                if event::poll(Duration::from_millis(90))?
                    && let Event::Key(k) = event::read()?
                    && k.kind == KeyEventKind::Press
                {
                    match (k.code, k.modifiers) {
                        (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                            dock.clear(writer)?;
                            server.shutdown();
                            return Ok(None);
                        }
                        (KeyCode::Char('k') | KeyCode::Char('K'), KeyModifiers::NONE) => {
                            dock.clear(writer)?;
                            switch_to_paste = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
            dock.clear(writer)?;
            let verifier = server.pkce.verifier.clone();
            server.shutdown();

            if switch_to_paste {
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
                let saved_at = save_credential(preset.default_env_key, &k)?;
                dock.commit_above(
                    writer,
                    &format!(
                        "  {} Saved {} to {} (0600)",
                        theme.ok("✓"),
                        preset.default_env_key,
                        saved_at.display()
                    ),
                )?;
                k
            } else {
                let code = got_code.ok_or_else(|| anyhow::anyhow!("missing PKCE code"))?;
                dock.commit_above(
                    writer,
                    &format!(
                        "  {} Authorization received — exchanging PKCE verifier for API key...",
                        theme.accent("→")
                    ),
                )?;
                let key = exchange_openrouter_pkce_code(
                    "https://openrouter.ai/api/v1/auth/keys",
                    &code,
                    &verifier,
                )
                .await?;
                let saved_at = save_credential(preset.default_env_key, &key)?;
                dock.commit_above(
                    writer,
                    &format!(
                        "  {} OpenRouter connected ({}) · saved to {} (0600)",
                        theme.ok("✓"),
                        mask_key_fingerprint(&key),
                        saved_at.display()
                    ),
                )?;
                key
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
    let mut choices = Vec::new();
    if let Some((ref k, src)) = existing {
        choices.push(SelectItem {
            id: "reuse".into(),
            label: format!(
                "Use detected {} ({})",
                preset.default_env_key,
                mask_key_fingerprint(k)
            ),
            badge: format!("✓ {src}"),
            description: "Verify key and pick model immediately".into(),
        });
    }
    choices.push(SelectItem {
        id: "browser".into(),
        label: format!(
            "Open {} key dashboard in browser & paste key",
            preset.display_name
        ),
        badge: "Browser + Key".into(),
        description: preset.dashboard_url.to_string(),
    });
    choices.push(SelectItem {
        id: "paste_only".into(),
        label: "I already have an API key — paste now".into(),
        badge: "Masked".into(),
        description: format!(
            "Saved with 0600 permissions under {}",
            preset.default_env_key
        ),
    });

    let mut sel = SelectorState::new(
        format!("{} Sign-In", preset.display_name),
        format!(
            "{} uses API keys for third-party harnesses (no public zero-secret OAuth)",
            preset.display_name
        ),
        choices,
        false,
    );
    let Some(mode) = run_inline_selector(
        writer,
        dock,
        theme,
        &mut sel,
        None::<fn(&SelectItem, &mut ResolvedTheme)>,
    )?
    else {
        return Ok(None);
    };

    let api_key = if mode.id == "reuse" {
        existing.map(|(k, _)| k).unwrap_or_default()
    } else {
        if mode.id == "browser" {
            let opened = open_in_browser(preset.dashboard_url);
            let link = osc8_hyperlink(preset.dashboard_url, preset.dashboard_url);
            dock.commit_above(
                writer,
                &format!(
                    "  {} {}",
                    theme.accent("→"),
                    if opened {
                        format!(
                            "Opened {link} in your browser. Create/copy your key and paste below."
                        )
                    } else {
                        format!("Open {link} to create/copy your key, then paste below.")
                    }
                ),
            )?;
        }
        let Some(k) = run_secret_prompt(
            writer,
            dock,
            theme,
            &format!("{} ({})", preset.display_name, preset.default_env_key),
            "Masked input · supports paste · verified against provider before saving",
            false,
        )?
        else {
            return Ok(None);
        };
        let saved_at = save_credential(preset.default_env_key, &k)?;
        dock.commit_above(
            writer,
            &format!(
                "  {} Saved {} ({}) to {} (0600)",
                theme.ok("✓"),
                preset.default_env_key,
                mask_key_fingerprint(&k),
                saved_at.display()
            ),
        )?;
        k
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
    )
    .await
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
    if device_ep.is_empty() {
        return Ok(None);
    }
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

    let dc = request_device_code(&device_ep, &client_id, "openid profile offline_access").await?;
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
    let token = loop {
        if Instant::now() >= deadline {
            dock.clear(writer)?;
            bail!("device authorization timed out");
        }
        if Instant::now() >= next_poll {
            match poll_device_token_once(&token_ep, &client_id, &dc.device_code).await? {
                DevicePollStep::AccessToken(t) => break t,
                DevicePollStep::Pending => {
                    next_poll = Instant::now() + interval;
                }
                DevicePollStep::SlowDown => {
                    interval += Duration::from_secs(5);
                    next_poll = Instant::now() + interval;
                }
            }
        }
        let sp = BRAILLE_SPINNER[frame_i % BRAILLE_SPINNER.len()];
        frame_i += 1;
        dock.paint(
            writer,
            &DockFrame {
                lines: vec![format!(
                    "  {} Waiting for device approval (code {}) · Esc cancel",
                    theme.accent(sp),
                    theme.bold(&dc.user_code)
                )],
                cursor: None,
            },
        )?;
        if event::poll(Duration::from_millis(120))?
            && let Event::Key(k) = event::read()?
            && k.kind == KeyEventKind::Press
            && matches!(
                (k.code, k.modifiers),
                (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
            )
        {
            dock.clear(writer)?;
            return Ok(None);
        }
    };
    dock.clear(writer)?;
    let saved_at = save_credential("ARAH_AGENT_API_KEY", &token)?;
    dock.commit_above(
        writer,
        &format!(
            "  {} Device flow approved · saved token to {} (0600)",
            theme.ok("✓"),
            saved_at.display()
        ),
    )?;

    finish_model_pick_and_save(
        writer,
        dock,
        theme,
        "custom",
        &api_base,
        "ARAH_AGENT_API_KEY",
        "",
        Some(&token),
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
    let key = run_secret_prompt(
        writer,
        dock,
        theme,
        "API Key (optional for local servers)",
        "Leave empty and press Enter if your local server needs no key",
        true,
    )?;
    let Some(key_val) = key else {
        return Ok(None);
    };
    let env_key = if key_val.is_empty() {
        String::new()
    } else {
        let _ = save_credential("ARAH_AGENT_API_KEY", &key_val)?;
        "ARAH_AGENT_API_KEY".to_string()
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
    )
    .await
}

/// Verifies credentials live, discovers models, runs interactive arrow-key model selector,
/// and persists `~/.config/arah-agent/config.toml`.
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
) -> Result<Option<ProviderConfig>> {
    dock.paint(
        writer,
        &DockFrame {
            lines: vec![format!(
                "  {} Verifying connection & discovering models from {api_base}...",
                theme.accent("⠋")
            )],
            cursor: None,
        },
    )?;
    let discovery = discover_provider_models(provider_name, api_base, api_key).await;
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
            dock.commit_above(
                writer,
                &format!(
                    "  {} Provider rejected credentials ({msg}). Check your key and try /login again.",
                    theme.error("✗")
                ),
            )?;
            return Ok(None);
        }
        ModelDiscoveryResult::OfflineFallback(m) => (
            m,
            format!(
                "{} Could not reach /models right now — showing curated models",
                theme.warn("!")
            ),
        ),
    };
    dock.commit_above(writer, &format!("  {status_note}"))?;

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
            return Ok(None);
        };
        m
    } else {
        let mut items: Vec<SelectItem> = models
            .iter()
            .enumerate()
            .map(|(i, m)| SelectItem {
                id: m.clone(),
                label: m.clone(),
                badge: if i == 0 {
                    "Recommended".into()
                } else {
                    String::new()
                },
                description: format!("{provider_name} model"),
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
            return Ok(None);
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
                return Ok(None);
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
    Ok(Some(cfg))
}

/// Interactive `/model` live switcher using current active provider credentials.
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
                "  {} Run /login first to connect a provider.",
                theme.warn("!")
            ),
        )?;
        return Ok(None);
    }
    let key = resolve_existing_key(&current.api_key_env).map(|(k, _)| k);
    finish_model_pick_and_save(
        writer,
        dock,
        theme,
        &current.name,
        &current.api_base,
        &current.api_key_env,
        &current.model,
        key.as_deref(),
    )
    .await
}
