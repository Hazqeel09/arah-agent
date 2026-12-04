//! Shared leaf vocabulary crate for `arah-agent` (zero workspace dependencies).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Unified error type across the `arah-agent` workspace.
#[derive(Debug, Error)]
pub enum ArahError {
    #[error("config error: {0}")]
    Config(String),
    #[error("kernel error: {0}")]
    Kernel(String),
    #[error("tape violation: {0}")]
    Tape(String),
    #[error("security / permission violation: {0}")]
    Security(String),
    #[error("edit error: {0}")]
    Edit(String),
    #[error("runtime / worker error: {0}")]
    Runtime(String),
    #[error("orchestration error: {0}")]
    Orchestration(String),
    #[error("e2ee / remote error: {0}")]
    Remote(String),
    #[error("tripwire triggered at '{point}': {message}")]
    Tripwire { point: String, message: String },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, ArahError>;

/// Direction of a compositional dataflow chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Variance {
    Covariant,
    Contravariant,
}

/// Determinism classification governing broadcast hoisting and replay guarantees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeterminismClass {
    Deterministic,
    Stochastic,
    Effectful,
}

/// Declares a domain dataflow chain owned by a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainDeclaration {
    pub chain_id: String,
    pub variance: Variance,
    pub determinism: DeterminismClass,
    pub description: String,
}

/// Static manifest describing a native or external `arah-agent` plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub optional_requires: Vec<String>,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub chains: Vec<String>,
    #[serde(default)]
    pub isolated_services: Vec<String>,
}

/// Ghostty-inspired deterministic fault-injection registry (`tripwire`).
/// Zero runtime cost when unarmed (single empty-check on test/rollback boundaries).
#[derive(Default)]
pub struct TripwireRegistry {
    armed: Mutex<HashMap<String, String>>,
}

impl TripwireRegistry {
    pub fn arm(&self, point: impl Into<String>, message: impl Into<String>) {
        if let Ok(mut guard) = self.armed.lock() {
            guard.insert(point.into(), message.into());
        }
    }

    pub fn disarm(&self, point: Option<&str>) {
        if let Ok(mut guard) = self.armed.lock() {
            match point {
                Some(p) => {
                    guard.remove(p);
                }
                None => guard.clear(),
            }
        }
    }

    pub fn check(&self, point: &str) -> Result<()> {
        let maybe_msg = self.armed.lock().ok().and_then(|mut g| g.remove(point));
        if let Some(message) = maybe_msg {
            return Err(ArahError::Tripwire {
                point: point.to_string(),
                message,
            });
        }
        Ok(())
    }
}

pub static TRIPWIRE: LazyLock<TripwireRegistry> = LazyLock::new(TripwireRegistry::default);

/// Normalized tool call request shared across inner loop, pipeline, and remote RPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Normalized tool execution result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolExecutionResult {
    pub call_id: String,
    pub name: String,
    pub ok: bool,
    pub output: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<String>,
    #[serde(default)]
    pub conclude_turn: bool,
    #[serde(default)]
    pub elapsed_ms: u64,
}

impl ToolExecutionResult {
    pub fn to_json_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"ok\":false}".to_string())
    }

    /// Compact model-facing JSON omitting fields already carried by the provider's
    /// `tool_call_id` / `tool_name` envelope (saves ~15-25% tool-result tokens per turn).
    pub fn to_compact_model_text(&self) -> String {
        if self.ok && self.error.is_none() && self.blocked_by.is_none() {
            match &self.output {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => "{\"ok\":true}".to_string(),
                other => serde_json::to_string(other).unwrap_or_else(|_| "{\"ok\":true}".into()),
            }
        } else {
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), serde_json::Value::Bool(self.ok));
            if let Some(b) = &self.blocked_by {
                obj.insert("blocked_by".into(), serde_json::Value::String(b.clone()));
            }
            if let Some(e) = &self.error {
                obj.insert("error".into(), serde_json::Value::String(e.clone()));
            }
            if !self.output.is_null() {
                obj.insert("output".into(), self.output.clone());
            }
            serde_json::Value::Object(obj).to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tripwire_fires_once_and_clears() {
        let reg = TripwireRegistry::default();
        assert!(reg.check("disk.flush").is_ok());
        reg.arm("disk.flush", "simulated ENOSPC");
        let err = reg.check("disk.flush").unwrap_err();
        assert!(err.to_string().contains("ENOSPC"));
        assert!(reg.check("disk.flush").is_ok());
    }
}
