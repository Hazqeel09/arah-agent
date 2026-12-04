//! Authenticated `arah-e2ee-v2` WebSocket remote client (`RemoteClient`).

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

use arah_types::{ArahError, Result};

use crate::e2ee::{
    ClientHello, E2EE_PROTOCOL_VERSION, E2eeChannel, E2eeRole, EncryptedEnvelope, EphemeralKeypair,
    ServerHello, decode_pub_b64,
};

pub struct RemoteClient {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    channel: E2eeChannel,
    last_settled_status: Option<Value>,
}

impl RemoteClient {
    pub async fn connect(ws_url: &str, auth_token: &str) -> Result<Self> {
        let (mut ws, _resp) = connect_async(ws_url).await.map_err(|e| {
            ArahError::Remote(format!("WebSocket connect to '{ws_url}' failed: {e}"))
        })?;

        let keys = EphemeralKeypair::generate();
        let hello = ClientHello {
            protocol: E2EE_PROTOCOL_VERSION.to_string(),
            client_pub_b64: keys.public_b64(),
            auth_token: auth_token.to_string(),
        };
        ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
            .await
            .map_err(|e| ArahError::Remote(format!("failed to send ClientHello: {e}")))?;

        let reply = ws
            .next()
            .await
            .ok_or_else(|| ArahError::Remote("daemon closed connection during handshake".into()))?
            .map_err(|e| ArahError::Remote(format!("handshake read failed: {e}")))?;

        let Message::Text(text) = reply else {
            return Err(ArahError::Remote("unexpected non-text ServerHello".into()));
        };

        let server_hello: ServerHello = serde_json::from_str(&text)
            .map_err(|_| ArahError::Remote(format!("daemon rejected handshake: {text}")))?;
        if server_hello.protocol != E2EE_PROTOCOL_VERSION {
            return Err(ArahError::Remote(format!(
                "server protocol downgrade rejected: got '{}'",
                server_hello.protocol
            )));
        }
        let server_pub = decode_pub_b64(&server_hello.server_pub_b64)?;
        let channel =
            E2eeChannel::establish(E2eeRole::Client, keys, server_pub, server_hello.session_id)?;

        Ok(Self {
            ws,
            channel,
            last_settled_status: None,
        })
    }

    pub fn session_id(&self) -> &str {
        self.channel.session_id()
    }

    pub fn last_settled_status(&self) -> Option<&Value> {
        self.last_settled_status.as_ref()
    }

    pub async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        let req_id = format!("rpc_{}", Uuid::new_v4().simple());
        let env = self.channel.encrypt_json(&json!({
            "id": req_id,
            "method": method,
            "params": params,
        }))?;
        self.ws
            .send(Message::Text(serde_json::to_string(&env)?.into()))
            .await
            .map_err(|e| ArahError::Remote(format!("WS send failed: {e}")))?;

        let reply = self
            .ws
            .next()
            .await
            .ok_or_else(|| ArahError::Remote("daemon closed WS before RPC response".into()))?
            .map_err(|e| ArahError::Remote(format!("WS recv failed: {e}")))?;
        let Message::Text(raw) = reply else {
            return Err(ArahError::Remote(
                "unexpected non-text WS RPC response".into(),
            ));
        };
        let resp_env: EncryptedEnvelope = serde_json::from_str(&raw)?;
        let dec = self.channel.decrypt_json(&resp_env)?;
        if dec.get("ok").and_then(Value::as_bool) == Some(true) {
            let result = dec.get("result").cloned().unwrap_or(Value::Null);
            if method == "status" {
                self.last_settled_status = Some(result.clone());
            }
            Ok(result)
        } else {
            let err_msg = dec
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown remote RPC error");
            Err(ArahError::Remote(err_msg.to_string()))
        }
    }

    pub async fn close(mut self) {
        let _ = self.ws.close(None).await;
    }
}
