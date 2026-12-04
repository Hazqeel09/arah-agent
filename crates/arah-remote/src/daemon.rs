//! Private-by-default Axum HTTP + WebSocket daemon (`ArahDaemon`):
//! - IP admission enforcing loopback / RFC1918 / Tailscale CGNAT (`100.64.0.0/10`) unless `allow_public`
//! - Revocable pairing tokens + single-use peer tickets
//! - Mandatory `arah-e2ee-v2` WebSocket encryption (rejects plaintext RPCs when `require_e2ee=true`)
//! - Clean fenced shutdown returning `503 Service Unavailable`

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Json};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;

use arah_config::RemoteConfig;
use arah_types::{ArahError, Result};

use crate::e2ee::{
    ClientHello, E2EE_PROTOCOL_VERSION, E2eeChannel, E2eeRole, EncryptedEnvelope, EphemeralKeypair,
    ServerHello, decode_pub_b64,
};
use crate::web_ui::WEB_CONSOLE_HTML;

/// Application-provided RPC dispatcher invoked AFTER E2EE authentication succeeds.
#[async_trait]
pub trait RpcHandler: Send + Sync {
    async fn handle_rpc(&self, method: &str, params: Value) -> Result<Value>;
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

struct TokenRecord {
    expires_at: Instant,
    revoked: bool,
    single_use: bool,
    used: bool,
}

pub struct DaemonState {
    pub config: RemoteConfig,
    pub profile: String,
    pub rpc: Arc<dyn RpcHandler>,
    shutting_down: AtomicBool,
    tokens: Mutex<HashMap<String, TokenRecord>>,
}

impl DaemonState {
    pub fn new(config: RemoteConfig, profile: impl Into<String>, rpc: Arc<dyn RpcHandler>) -> Self {
        Self {
            config,
            profile: profile.into(),
            rpc,
            shutting_down: AtomicBool::new(false),
            tokens: Mutex::new(HashMap::new()),
        }
    }

    pub async fn issue_pairing_token(&self, ttl_s: Option<u64>) -> String {
        let tok = format!("pair_{}", Uuid::new_v4().simple());
        let ttl = ttl_s.unwrap_or(self.config.pairing_token_ttl_s.max(5));
        let mut map = self.tokens.lock().await;
        map.insert(
            tok.clone(),
            TokenRecord {
                expires_at: Instant::now() + Duration::from_secs(ttl),
                revoked: false,
                single_use: false,
                used: false,
            },
        );
        tok
    }

    pub async fn issue_peer_ticket(&self, ttl_s: Option<u64>) -> String {
        let tok = format!("ticket_{}", Uuid::new_v4().simple());
        let ttl = ttl_s.unwrap_or(self.config.peer_ticket_ttl_s.max(2));
        let mut map = self.tokens.lock().await;
        map.insert(
            tok.clone(),
            TokenRecord {
                expires_at: Instant::now() + Duration::from_secs(ttl),
                revoked: false,
                single_use: true,
                used: false,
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
        let mut map = self.tokens.lock().await;
        let Some(rec) = map.get_mut(token) else {
            return false;
        };
        if rec.revoked || Instant::now() > rec.expires_at {
            return false;
        }
        if rec.single_use {
            if rec.used {
                return false;
            }
            rec.used = true;
        }
        true
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }
}

pub struct RunningDaemon {
    pub addr: SocketAddr,
    pub state: Arc<DaemonState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl RunningDaemon {
    pub fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.addr)
    }

    pub fn http_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub async fn stop(mut self) {
        self.state.begin_shutdown();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.join_handle.await;
    }
}

/// Starts the Axum HTTP + WebSocket remote daemon (bind `port = 0` for OS-assigned test port).
pub async fn start_daemon(
    config: RemoteConfig,
    profile: impl Into<String>,
    rpc: Arc<dyn RpcHandler>,
) -> Result<RunningDaemon> {
    let bind_addr = format!("{}:{}", config.host, config.port);
    let parsed: SocketAddr = bind_addr
        .parse()
        .map_err(|e| ArahError::Remote(format!("invalid bind address '{bind_addr}': {e}")))?;
    if !config.allow_public && !is_private_ip(parsed.ip()) {
        return Err(ArahError::Security(format!(
            "refusing to bind public IP {} with remote.allow_public=false",
            parsed.ip()
        )));
    }

    let listener = TcpListener::bind(parsed)
        .await
        .map_err(|e| ArahError::Remote(format!("failed to bind {parsed}: {e}")))?;
    let actual_addr = listener.local_addr()?;

    let state = Arc::new(DaemonState::new(config, profile, rpc));
    let app = Router::new()
        .route("/", get(handle_index))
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

    Ok(RunningDaemon {
        addr: actual_addr,
        state,
        shutdown_tx: Some(tx),
        join_handle,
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
    Html(WEB_CONSOLE_HTML).into_response()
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
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "profile": state.profile,
            "require_e2ee": state.config.require_e2ee,
            "protocol": E2EE_PROTOCOL_VERSION,
            "shutting_down": state.is_shutting_down(),
        })),
    )
        .into_response()
}

async fn handle_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<DaemonState>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    if let Err(code) = check_admission(&state, remote) {
        return code.into_response();
    }
    ws.on_upgrade(move |socket| serve_ws_session(socket, state))
}

async fn serve_ws_session(socket: WebSocket, state: Arc<DaemonState>) {
    let (mut sender, mut receiver) = socket.split();

    // First frame MUST be ClientHello when require_e2ee = true!
    let Some(Ok(first_msg)) = receiver.next().await else {
        return;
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

    if !state.verify_and_consume_token(&hello.auth_token).await {
        let _ = sender
            .send(Message::Text(
                json!({"ok": false, "error": "unauthorized: invalid, expired, revoked, or already-used token"}).to_string().into(),
            ))
            .await;
        return;
    }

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

    let mut channel = match E2eeChannel::establish(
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
        session_id,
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

    // Encrypted RPC loop
    while let Some(Ok(msg)) = receiver.next().await {
        if state.is_shutting_down() {
            let _ = sender.close().await;
            break;
        }
        let Message::Text(raw_txt) = msg else {
            if matches!(msg, Message::Close(_)) {
                break;
            }
            continue;
        };

        let env: EncryptedEnvelope = match serde_json::from_str(&raw_txt) {
            Ok(e) => e,
            Err(_) => {
                // Reject unencrypted frames immediately
                let _ = sender.close().await;
                break;
            }
        };

        let req = match channel.decrypt_json(&env) {
            Ok(v) => v,
            Err(_) => {
                // Tampered / replayed / reflected frame -> close immediately
                let _ = sender.close().await;
                break;
            }
        };

        let req_id = req.get("id").cloned().unwrap_or_else(|| json!(""));
        let method = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp_payload = match state.rpc.handle_rpc(method, params).await {
            Ok(result) => json!({"id": req_id, "ok": true, "result": result}),
            Err(err) => json!({"id": req_id, "ok": false, "error": err.to_string()}),
        };

        let Ok(enc_resp) = channel.encrypt_json(&resp_payload) else {
            break;
        };
        let Ok(wire) = serde_json::to_string(&enc_resp) else {
            break;
        };
        if sender.send(Message::Text(wire.into())).await.is_err() {
            break;
        }
    }
}
