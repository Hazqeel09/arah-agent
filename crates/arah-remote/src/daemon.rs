//! Private-by-default Axum HTTP + WebSocket daemon (`ArahDaemon`):
//! - IP admission enforcing loopback / RFC1918 / Tailscale CGNAT (`100.64.0.0/10`) unless `allow_public`
//! - Revocable pairing tokens + single-use peer tickets
//! - Mandatory `arah-e2ee-v2` WebSocket encryption (rejects plaintext RPCs when `require_e2ee=true`)
//! - Clean fenced shutdown returning `503 Service Unavailable`

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Json};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, oneshot, watch};
use tokio::task::JoinSet;
use uuid::Uuid;

use arah_config::RemoteConfig;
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
    pub events: Arc<EventStreamRing>,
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
        Self {
            config,
            profile: profile.into(),
            rpc,
            events: Arc::new(EventStreamRing::new(
                generation,
                DEFAULT_EVENT_RING_CAPACITY,
            )),
            shutting_down: AtomicBool::new(false),
            shutdown_tx,
            tokens: Mutex::new(HashMap::new()),
            peers: Mutex::new(HashMap::new()),
            last_activity: Mutex::new(Instant::now()),
        }
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub async fn touch_activity(&self) {
        *self.last_activity.lock().await = Instant::now();
    }

    /// Evaluates whether the daemon has exceeded `remote.idle_hibernation_minutes` with zero active peers.
    pub async fn idle_hibernation_ready(&self) -> bool {
        if self.config.idle_hibernation_minutes == 0 {
            return false;
        }
        let peer_count = self.peers.lock().await.len();
        if peer_count > 0 {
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
        let _ = self.shutdown_tx.send(true);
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

    let listener = TcpListener::bind(parsed)
        .await
        .map_err(|e| ArahError::Remote(format!("failed to bind {parsed}: {e}")))?;
    let actual_addr = listener.local_addr()?;

    let state = Arc::new(DaemonState::new(config, profile, rpc));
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
    let writer_handle = tokio::spawn(async move {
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

    let mut push_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut rpc_tasks = JoinSet::new();
    let rpc_sem = Arc::new(Semaphore::new(16));
    let mut shutdown_rx = state.subscribe_shutdown();

    // Multiplexed encrypted RPC loop (wakes immediately on daemon shutdown so stop() never hangs!)
    loop {
        // Reap finished RPC tasks without blocking
        while rpc_tasks.try_join_next().is_some() {}

        let next_msg = tokio::select! {
            biased;
            _ = async {
                while !*shutdown_rx.borrow() {
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => {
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
            if push_task.is_none() {
                let mut rx = state.events.subscribe();
                let tx_ev = out_tx.clone();
                push_task = Some(tokio::spawn(async move {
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
                }));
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

        let state_c = Arc::clone(&state);
        let session_c = session_id.clone();
        let tx_c = out_tx.clone();
        let sem_c = Arc::clone(&rpc_sem);
        rpc_tasks.spawn(async move {
            let Ok(_permit) = sem_c.acquire_owned().await else {
                return;
            };
            let rpc_res = match method.as_str() {
                "poll_events" => {
                    let since: Option<EventCursor> = params
                        .get("cursor")
                        .and_then(|v| serde_json::from_value(v.clone()).ok());
                    let limit = params
                        .get("limit")
                        .and_then(Value::as_u64)
                        .and_then(|n| usize::try_from(n).ok())
                        .unwrap_or(100);
                    let batch = state_c.events.replay_since(since.as_ref(), limit);
                    serde_json::to_value(batch).map_err(ArahError::from)
                }
                "list_peers" => {
                    let peers = state_c.connected_peers().await;
                    serde_json::to_value(peers).map_err(ArahError::from)
                }
                "issue_peer_ticket" => {
                    let ttl_s = params.get("ttl_s").and_then(Value::as_u64);
                    let ticket = state_c.issue_peer_ticket(ttl_s).await;
                    Ok(json!({"ticket": ticket}))
                }
                _ => {
                    let out = state_c
                        .rpc
                        .handle_rpc_with_events(&method, params, Arc::clone(&state_c.events))
                        .await;
                    if out.is_ok() && !matches!(method.as_str(), "ping" | "status") {
                        state_c.events.publish(
                            "rpc.completed",
                            json!({"method": method, "peer": session_c}),
                        );
                    }
                    out
                }
            };

            let resp_payload = match rpc_res {
                Ok(result) => json!({"id": req_id, "ok": true, "result": result}),
                Err(err) => json!({"id": req_id, "ok": false, "error": err.to_string()}),
            };
            let _ = tx_c.send(OutFrame::Encrypted(resp_payload)).await;
        });
    }

    rpc_tasks.abort_all();
    if let Some(pt) = push_task {
        pt.abort();
    }
    drop(out_tx);
    let _ = writer_handle.await;
    state.unregister_peer(&session_id).await;
}
