//! Transcript-bound directional E2EE v2 (`arah-e2ee-v2`):
//! - Ephemeral X25519 ECDH (`x25519-dalek`)
//! - HKDF-SHA256 bound to `SHA256("arah-e2ee-v2|" || client_pub || server_pub || session_id)`
//! - Separate directional keys & IV bases (`c2s` vs `s2c`) preventing reflection attacks
//! - AES-256-GCM with strictly monotonic 64-bit sequence numbers and authenticated AAD
//!   preventing replay, downgrade, truncation, and ciphertext tampering

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hkdf::Hkdf;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

use arah_types::{ArahError, Result};

pub const E2EE_PROTOCOL_VERSION: &str = "arah-e2ee-v2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum E2eeRole {
    Client,
    Server,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol: String,
    pub client_pub_b64: String,
    pub auth_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerHello {
    pub protocol: String,
    pub server_pub_b64: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedEnvelope {
    pub protocol: String,
    pub seq: u64,
    pub dir: String,
    pub ciphertext_b64: String,
}

pub struct EphemeralKeypair {
    secret: StaticSecret,
    public: PublicKey,
}

impl EphemeralKeypair {
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    pub fn public_bytes(&self) -> [u8; 32] {
        *self.public.as_bytes()
    }

    pub fn public_b64(&self) -> String {
        B64.encode(self.public.as_bytes())
    }
}

pub fn decode_pub_b64(raw: &str) -> Result<[u8; 32]> {
    let bytes = B64
        .decode(raw.trim())
        .map_err(|e| ArahError::Remote(format!("invalid base64 public key: {e}")))?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| ArahError::Remote("X25519 public key must be exactly 32 bytes".into()))?;
    Ok(arr)
}

/// Split send half of an established `E2eeChannel` (strictly monotonic `send_seq`, zero lock contention).
pub struct E2eeSender {
    session_id: String,
    send_dir: &'static str,
    send_cipher: Aes256Gcm,
    send_iv_base: [u8; 12],
    send_seq: u64,
}

impl E2eeSender {
    pub fn encrypt_json(&mut self, value: &serde_json::Value) -> Result<EncryptedEnvelope> {
        let plaintext = serde_json::to_vec(value)?;
        self.encrypt_bytes(&plaintext)
    }

    pub fn encrypt_bytes(&mut self, plaintext: &[u8]) -> Result<EncryptedEnvelope> {
        self.send_seq = self
            .send_seq
            .checked_add(1)
            .ok_or_else(|| ArahError::Remote("E2EE sequence counter overflow".into()))?;
        let seq = self.send_seq;
        let nonce_bytes = derive_nonce(&self.send_iv_base, seq);
        let aad = format!(
            "{E2EE_PROTOCOL_VERSION}|{}|{}|{seq}",
            self.session_id, self.send_dir
        );
        let ct = self
            .send_cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| ArahError::Remote("AES-256-GCM encryption failed".into()))?;
        Ok(EncryptedEnvelope {
            protocol: E2EE_PROTOCOL_VERSION.to_string(),
            seq,
            dir: self.send_dir.to_string(),
            ciphertext_b64: B64.encode(ct),
        })
    }
}

/// Split receive half of an established `E2eeChannel` (monotonic replay & reflection defense).
pub struct E2eeReceiver {
    session_id: String,
    recv_dir: &'static str,
    recv_cipher: Aes256Gcm,
    recv_iv_base: [u8; 12],
    last_recv_seq: u64,
}

impl E2eeReceiver {
    pub fn decrypt_json(&mut self, env: &EncryptedEnvelope) -> Result<serde_json::Value> {
        let pt = self.decrypt_bytes(env)?;
        Ok(serde_json::from_slice(&pt)?)
    }

    pub fn decrypt_bytes(&mut self, env: &EncryptedEnvelope) -> Result<Vec<u8>> {
        if env.protocol != E2EE_PROTOCOL_VERSION {
            return Err(ArahError::Remote(format!(
                "E2EE protocol downgrade rejected: expected '{E2EE_PROTOCOL_VERSION}', got '{}'",
                env.protocol
            )));
        }
        if env.dir != self.recv_dir {
            return Err(ArahError::Remote(format!(
                "E2EE direction mismatch / reflection rejected: expected '{}', got '{}'",
                self.recv_dir, env.dir
            )));
        }
        if env.seq <= self.last_recv_seq {
            return Err(ArahError::Remote(format!(
                "E2EE replay/out-of-order rejected: seq {} <= last {}",
                env.seq, self.last_recv_seq
            )));
        }
        let ct = B64
            .decode(env.ciphertext_b64.trim())
            .map_err(|e| ArahError::Remote(format!("invalid ciphertext base64: {e}")))?;
        let nonce_bytes = derive_nonce(&self.recv_iv_base, env.seq);
        let aad = format!(
            "{E2EE_PROTOCOL_VERSION}|{}|{}|{}",
            self.session_id, self.recv_dir, env.seq
        );
        let pt = self
            .recv_cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &ct,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| {
                ArahError::Remote(
                    "AES-256-GCM authentication failed (tampered frame or wrong key)".into(),
                )
            })?;
        self.last_recv_seq = env.seq;
        Ok(pt)
    }
}

/// Active directional AES-256-GCM session channel with monotonic replay defense.
pub struct E2eeChannel {
    session_id: String,
    send_dir: &'static str,
    recv_dir: &'static str,
    send_cipher: Aes256Gcm,
    send_iv_base: [u8; 12],
    recv_cipher: Aes256Gcm,
    recv_iv_base: [u8; 12],
    send_seq: u64,
    last_recv_seq: u64,
}

impl E2eeChannel {
    pub fn establish(
        role: E2eeRole,
        local_keys: EphemeralKeypair,
        peer_pub_bytes: [u8; 32],
        session_id: impl Into<String>,
    ) -> Result<Self> {
        let session_id = session_id.into();
        let peer_pub = PublicKey::from(peer_pub_bytes);
        let shared = local_keys.secret.diffie_hellman(&peer_pub);
        if shared.as_bytes().iter().all(|&b| b == 0) {
            return Err(ArahError::Remote(
                "rejected low-order X25519 shared secret".into(),
            ));
        }

        let (client_pub, server_pub) = match role {
            E2eeRole::Client => (local_keys.public_bytes(), peer_pub_bytes),
            E2eeRole::Server => (peer_pub_bytes, local_keys.public_bytes()),
        };

        let mut transcript = Sha256::new();
        transcript.update(E2EE_PROTOCOL_VERSION.as_bytes());
        transcript.update(b"|");
        transcript.update(client_pub);
        transcript.update(server_pub);
        transcript.update(session_id.as_bytes());
        let salt = transcript.finalize();

        let hk = Hkdf::<Sha256>::new(Some(&salt), shared.as_bytes());
        let mut c2s = [0u8; 44];
        let mut s2c = [0u8; 44];
        hk.expand(b"arah-e2ee-v2/c2s", &mut c2s)
            .map_err(|_| ArahError::Remote("HKDF expand c2s failed".into()))?;
        hk.expand(b"arah-e2ee-v2/s2c", &mut s2c)
            .map_err(|_| ArahError::Remote("HKDF expand s2c failed".into()))?;

        let (send_raw, recv_raw, send_dir, recv_dir) = match role {
            E2eeRole::Client => (c2s, s2c, "c2s", "s2c"),
            E2eeRole::Server => (s2c, c2s, "s2c", "c2s"),
        };

        let send_cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&send_raw[..32]));
        let mut send_iv_base = [0u8; 12];
        send_iv_base.copy_from_slice(&send_raw[32..44]);

        let recv_cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&recv_raw[..32]));
        let mut recv_iv_base = [0u8; 12];
        recv_iv_base.copy_from_slice(&recv_raw[32..44]);

        Ok(Self {
            session_id,
            send_dir,
            recv_dir,
            send_cipher,
            send_iv_base,
            recv_cipher,
            recv_iv_base,
            send_seq: 0,
            last_recv_seq: 0,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Splits this channel into independent send & receive halves for multiplexed full-duplex WS I/O.
    pub fn split(self) -> (E2eeSender, E2eeReceiver) {
        (
            E2eeSender {
                session_id: self.session_id.clone(),
                send_dir: self.send_dir,
                send_cipher: self.send_cipher,
                send_iv_base: self.send_iv_base,
                send_seq: self.send_seq,
            },
            E2eeReceiver {
                session_id: self.session_id,
                recv_dir: self.recv_dir,
                recv_cipher: self.recv_cipher,
                recv_iv_base: self.recv_iv_base,
                last_recv_seq: self.last_recv_seq,
            },
        )
    }

    pub fn encrypt_json(&mut self, value: &serde_json::Value) -> Result<EncryptedEnvelope> {
        let plaintext = serde_json::to_vec(value)?;
        self.encrypt_bytes(&plaintext)
    }

    pub fn encrypt_bytes(&mut self, plaintext: &[u8]) -> Result<EncryptedEnvelope> {
        self.send_seq = self
            .send_seq
            .checked_add(1)
            .ok_or_else(|| ArahError::Remote("E2EE sequence counter overflow".into()))?;
        let seq = self.send_seq;
        let nonce_bytes = derive_nonce(&self.send_iv_base, seq);
        let aad = format!(
            "{E2EE_PROTOCOL_VERSION}|{}|{}|{seq}",
            self.session_id, self.send_dir
        );
        let ct = self
            .send_cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| ArahError::Remote("AES-256-GCM encryption failed".into()))?;

        Ok(EncryptedEnvelope {
            protocol: E2EE_PROTOCOL_VERSION.to_string(),
            seq,
            dir: self.send_dir.to_string(),
            ciphertext_b64: B64.encode(ct),
        })
    }

    pub fn decrypt_json(&mut self, env: &EncryptedEnvelope) -> Result<serde_json::Value> {
        let pt = self.decrypt_bytes(env)?;
        Ok(serde_json::from_slice(&pt)?)
    }

    pub fn decrypt_bytes(&mut self, env: &EncryptedEnvelope) -> Result<Vec<u8>> {
        if env.protocol != E2EE_PROTOCOL_VERSION {
            return Err(ArahError::Remote(format!(
                "E2EE protocol downgrade rejected: expected '{E2EE_PROTOCOL_VERSION}', got '{}'",
                env.protocol
            )));
        }
        if env.dir != self.recv_dir {
            return Err(ArahError::Remote(format!(
                "E2EE direction mismatch / reflection rejected: expected '{}', got '{}'",
                self.recv_dir, env.dir
            )));
        }
        if env.seq <= self.last_recv_seq {
            return Err(ArahError::Remote(format!(
                "E2EE replay/out-of-order rejected: seq {} <= last {}",
                env.seq, self.last_recv_seq
            )));
        }
        let ct = B64
            .decode(env.ciphertext_b64.trim())
            .map_err(|e| ArahError::Remote(format!("invalid ciphertext base64: {e}")))?;
        let nonce_bytes = derive_nonce(&self.recv_iv_base, env.seq);
        let aad = format!(
            "{E2EE_PROTOCOL_VERSION}|{}|{}|{}",
            self.session_id, self.recv_dir, env.seq
        );
        let pt = self
            .recv_cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &ct,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| {
                ArahError::Remote(
                    "AES-256-GCM authentication failed (tampered frame or wrong key)".into(),
                )
            })?;
        self.last_recv_seq = env.seq;
        Ok(pt)
    }
}

fn derive_nonce(base: &[u8; 12], seq: u64) -> [u8; 12] {
    let mut out = *base;
    let seq_bytes = seq.to_be_bytes();
    for i in 0..8 {
        out[4 + i] ^= seq_bytes[i];
    }
    out
}
