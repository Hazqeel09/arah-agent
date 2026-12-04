//! `arah-remote`: Native X25519 + HKDF-SHA256 + AES-256-GCM E2EE v2 daemon, web/mobile UI,
//! and WebSocket client.

pub mod client;
pub mod daemon;
pub mod e2ee;
pub mod events;
pub mod web_ui;

pub use client::RemoteClient;
pub use daemon::{
    DaemonSecurityPolicy, DaemonState, EchoRpcHandler, MAX_UNIX_SOCKET_PATH_BYTES, RpcHandler,
    RpcOrigin, RunningDaemon, is_private_ip, resolve_default_unix_socket_path, start_daemon,
    start_daemon_with_options, unix_socket_staging_fits,
};
pub use e2ee::{
    ClientHello, E2EE_PROTOCOL_VERSION, E2eeChannel, E2eeReceiver, E2eeRole, E2eeSender,
    EncryptedEnvelope, EphemeralKeypair, ServerHello,
};
pub use events::{
    ConnectedPeerInfo, DEFAULT_EVENT_RING_CAPACITY, DaemonEvent, EventCursor, EventReplayBatch,
    EventStreamRing, ReplayStatus,
};
pub use web_ui::{MCP_APP_HTML, WEB_CONSOLE_CSS, WEB_CONSOLE_HTML, WEB_CONSOLE_JS};

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::sync::Arc;

    use arah_config::RemoteConfig;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    #[test]
    fn e2ee_v2_blocks_tamper_replay_downgrade_and_reflection() {
        let c_keys = EphemeralKeypair::generate();
        let s_keys = EphemeralKeypair::generate();
        let c_pub = c_keys.public_bytes();
        let s_pub = s_keys.public_bytes();

        let mut client = E2eeChannel::establish(E2eeRole::Client, c_keys, s_pub, "sess_1").unwrap();
        let mut server = E2eeChannel::establish(E2eeRole::Server, s_keys, c_pub, "sess_1").unwrap();

        let env = client.encrypt_json(&json!({"cmd": "run"})).unwrap();
        let dec = server.decrypt_json(&env).unwrap();
        assert_eq!(dec["cmd"], json!("run"));

        // Replay rejected
        assert!(server.decrypt_json(&env).is_err());

        // Reflection (client decrypting its own c2s frame) rejected
        assert!(client.decrypt_json(&env).is_err());

        // Downgrade rejected
        let mut downgraded = client.encrypt_json(&json!({"x": 1})).unwrap();
        downgraded.protocol = "arah-e2ee-v1".into();
        assert!(server.decrypt_json(&downgraded).is_err());

        // Ciphertext tamper rejected
        let mut tampered = client.encrypt_json(&json!({"x": 2})).unwrap();
        tampered.ciphertext_b64.pop();
        tampered.ciphertext_b64.push('A');
        assert!(server.decrypt_json(&tampered).is_err());
    }

    #[test]
    fn ip_admission_allows_loopback_rfc1918_tailscale_and_denies_public() {
        assert!(is_private_ip("127.0.0.1".parse::<IpAddr>().unwrap()));
        assert!(is_private_ip("10.0.0.5".parse::<IpAddr>().unwrap()));
        assert!(is_private_ip("192.168.1.42".parse::<IpAddr>().unwrap()));
        assert!(is_private_ip("100.100.50.10".parse::<IpAddr>().unwrap())); // Tailscale CGNAT
        assert!(!is_private_ip("8.8.8.8".parse::<IpAddr>().unwrap()));
        assert!(!is_private_ip("1.1.1.1".parse::<IpAddr>().unwrap()));
    }

    #[tokio::test]
    async fn live_daemon_e2ee_rpc_single_use_ticket_revocation_plaintext_reject_and_503_fence() {
        let cfg = RemoteConfig {
            host: "127.0.0.1".into(),
            port: 0, // OS-assigned ephemeral port
            ..Default::default()
        };
        let daemon = start_daemon(
            cfg,
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
        )
        .await
        .unwrap();

        // 1. Pairing token connects cleanly and executes E2EE RPC
        let token = daemon.state.issue_pairing_token(Some(60)).await;
        let mut client = RemoteClient::connect(&daemon.ws_url(), &token)
            .await
            .unwrap();
        let pong = client.rpc("ping", json!({})).await.unwrap();
        assert_eq!(pong["pong"], json!(true));
        let st = client.rpc("status", json!({})).await.unwrap();
        assert_eq!(st["status"], json!("ok"));
        assert!(client.last_settled_status().is_some());
        client.close().await;

        // 2. Revoking pairing token rejects subsequent connections
        assert!(daemon.state.revoke_token(&token).await);
        assert!(
            RemoteClient::connect(&daemon.ws_url(), &token)
                .await
                .is_err()
        );

        // 3. Single-use peer ticket works once and fails on reuse
        let ticket = daemon.state.issue_peer_ticket(Some(30)).await;
        let mut c2 = RemoteClient::connect(&daemon.ws_url(), &ticket)
            .await
            .unwrap();
        assert_eq!(
            c2.rpc("ping", json!({})).await.unwrap()["pong"],
            json!(true)
        );
        c2.close().await;
        assert!(
            RemoteClient::connect(&daemon.ws_url(), &ticket)
                .await
                .is_err()
        );

        // 4. Plaintext RPC without E2EE handshake is rejected
        let (mut raw_ws, _) = connect_async(&daemon.ws_url()).await.unwrap();
        raw_ws
            .send(Message::Text(json!({"method": "ping"}).to_string().into()))
            .await
            .unwrap();
        let reply = raw_ws.next().await.unwrap().unwrap();
        assert!(reply.to_text().unwrap().contains("handshake required"));

        // 5. Fenced shutdown immediately returns 503 on /health
        daemon.state.begin_shutdown();
        let mut stream = tokio::net::TcpStream::connect(daemon.addr).await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut buf = String::new();
        stream.read_to_string(&mut buf).await.unwrap();
        assert!(buf.contains("503 Service Unavailable"), "got: {buf}");

        daemon.stop().await;
    }

    #[tokio::test]
    async fn iter2_event_ring_generation_cursor_replay_eviction_cooldown_and_peer_presence() {
        use std::time::Duration;

        let ring = EventStreamRing::new(42, 16);
        let first = ring.publish("gate.opened", json!({"gate_id": "g1"}));
        assert_eq!(first.generation, 42);
        assert_eq!(first.sequence, 1);

        // Cooldown deduplicates identical burst keys
        assert!(
            ring.publish_with_cooldown("alert:gpu", Duration::from_secs(60), "watchdog", json!({}))
                .is_some()
        );
        assert!(
            ring.publish_with_cooldown("alert:gpu", Duration::from_secs(60), "watchdog", json!({}))
                .is_none()
        );

        // Complete replay from cursor seq=1 yields only seq=2
        let batch = ring.replay_since(
            Some(&EventCursor {
                generation: 42,
                sequence: 1,
            }),
            50,
        );
        assert_eq!(batch.status, ReplayStatus::Complete);
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.cursor.sequence, 2);

        // Wrong generation -> Unavailable
        let mismatch = ring.replay_since(
            Some(&EventCursor {
                generation: 99,
                sequence: 1,
            }),
            50,
        );
        assert!(matches!(
            mismatch.status,
            ReplayStatus::Unavailable { ref reason } if reason == "event_generation_changed"
        ));

        // Eviction gap when > 16 events pushed
        for i in 0..20 {
            ring.publish("tick", json!({"i": i}));
        }
        let gapped = ring.replay_since(
            Some(&EventCursor {
                generation: 42,
                sequence: 1,
            }),
            50,
        );
        assert!(matches!(
            gapped.status,
            ReplayStatus::Unavailable { ref reason } if reason == "event_ring_evicted_gap"
        ));

        // Live daemon peer presence + `poll_events` + `issue_peer_ticket` over E2EE v2!
        let daemon = start_daemon(
            RemoteConfig {
                host: "127.0.0.1".into(),
                port: 0,
                ..Default::default()
            },
            "core",
            Arc::new(EchoRpcHandler {
                profile: "core".into(),
            }),
        )
        .await
        .unwrap();
        let tok = daemon.state.issue_pairing_token(Some(60)).await;
        let mut c = RemoteClient::connect(&daemon.ws_url(), &tok).await.unwrap();
        let peers = c.rpc("list_peers", json!({})).await.unwrap();
        assert_eq!(peers.as_array().unwrap().len(), 1);
        let polled = c.rpc("poll_events", json!({})).await.unwrap();
        assert_eq!(polled["status"], json!("complete"));
        assert!(
            polled["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["topic"] == json!("peer.connected"))
        );
        let issued = c
            .rpc("issue_peer_ticket", json!({"ttl_s": 30}))
            .await
            .unwrap();
        assert!(
            issued["ticket"]
                .as_str()
                .is_some_and(|t| t.starts_with("ticket_"))
        );
        c.close().await;
        daemon.stop().await;
    }
}
