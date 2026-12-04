//! OS-process-isolated Author vs Verifier `ActorSandbox`:
//! - Runs Author and Verifier in two distinct OS worker PIDs so live sealed Verifier
//!   objects (`Claim`, `HoldoutDecision`, `LedgerRecord`, `ReportGuard`) NEVER share
//!   process memory with Author code.
//! - Recursively scans every payload crossing from Verifier to Author and rejects
//!   forbidden raw gate / holdout / sealing-token keys fail-closed.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use arah_types::{ArahError, Result};

use crate::worker_pool::{WorkerExecResult, WorkerKernel};

pub const FORBIDDEN_AUTHOR_KEYS: &[&str] = &[
    "gate_raw",
    "raw_gate_scores",
    "edit_gate_scores",
    "baseline_gate_scores",
    "holdout_score",
    "holdout_scores",
    "holdout_logits",
    "holdout_predictions",
    "holdout_labels",
    "holdout_split",
    "raw_holdout",
    "sealing_token",
    "_seal",
    "_secret_token",
];

/// Recursively verifies that no forbidden Verifier-only or raw holdout key exists anywhere
/// in a JSON payload before it crosses to the Author actor.
pub fn assert_leak_free_for_author(value: &Value) -> Result<()> {
    scan_value(value, "$")
}

fn scan_value(value: &Value, path: &str) -> Result<()> {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let lower = k.to_ascii_lowercase();
                for forbidden in FORBIDDEN_AUTHOR_KEYS {
                    if lower == *forbidden || lower.contains(forbidden) {
                        return Err(ArahError::Security(format!(
                            "ActorSandbox leak blocked: forbidden key '{k}' at '{path}.{k}' cannot cross from Verifier to Author"
                        )));
                    }
                }
                scan_value(v, &format!("{path}.{k}"))?;
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                scan_value(item, &format!("{path}[{i}]"))?;
            }
        }
        Value::String(s) => {
            scan_text_for_leaks(s, path)?;
        }
        _ => {}
    }
    Ok(())
}

/// Scans arbitrary text (JSON string values, stdout, stderr, tracebacks) for forbidden
/// Verifier-only secret/holdout markers before crossing to Author.
pub fn scan_text_for_leaks(text: &str, location: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let lower = text.to_ascii_lowercase();
    for forbidden in FORBIDDEN_AUTHOR_KEYS {
        // Avoid false-positives on normal English prose containing "is_sealed" while catching
        // dict reprs / JSON / attribute leaks like "'_seal'", "._seal", "holdout_scores", etc.
        if *forbidden == "_seal" {
            if lower.contains("'_seal'")
                || lower.contains("\"_seal\"")
                || lower.contains("._seal")
                || lower.contains("_seal=")
            {
                return Err(ArahError::Security(format!(
                    "ActorSandbox leak blocked: forbidden marker '_seal' in {location}"
                )));
            }
        } else if lower.contains(forbidden) {
            return Err(ArahError::Security(format!(
                "ActorSandbox leak blocked: forbidden marker '{forbidden}' in {location}"
            )));
        }
    }
    Ok(())
}

/// Dual-process OS sandbox separating Author exploration from sealed Verifier gating.
pub struct ActorSandbox {
    author: Arc<WorkerKernel>,
    verifier: Arc<WorkerKernel>,
}

impl ActorSandbox {
    pub fn new(python_executable: &Path, cwd: &Path) -> Result<Self> {
        let mut author_env = BTreeMap::new();
        author_env.insert("ARAH_ACTOR_ROLE".to_string(), "author".to_string());
        let mut verifier_env = BTreeMap::new();
        verifier_env.insert("ARAH_ACTOR_ROLE".to_string(), "verifier".to_string());

        let author = Arc::new(WorkerKernel::new(
            "arah_author",
            python_executable,
            cwd,
            author_env,
        )?);
        let verifier = Arc::new(WorkerKernel::new(
            "arah_verifier",
            python_executable,
            cwd,
            verifier_env,
        )?);
        Ok(Self { author, verifier })
    }

    pub async fn verify_distinct_pids(&self) -> Result<(u32, u32)> {
        let a_pid = self.author.pid().await?;
        let v_pid = self.verifier.pid().await?;
        if a_pid == 0 || v_pid == 0 || a_pid == v_pid {
            return Err(ArahError::Security(format!(
                "ActorSandbox invariant failed: author pid ({a_pid}) and verifier pid ({v_pid}) must be distinct non-zero OS processes"
            )));
        }
        Ok((a_pid, v_pid))
    }

    pub async fn exec_author(&self, code: &str, timeout_s: f64) -> Result<WorkerExecResult> {
        self.author.exec(code, timeout_s).await
    }

    pub async fn exec_verifier(&self, code: &str, timeout_s: f64) -> Result<WorkerExecResult> {
        self.verifier.exec(code, timeout_s).await
    }

    /// Executes inside the Verifier OS process and returns the result ONLY after proving
    /// the returned JSON payload, stdout, stderr, and traceback are leak-free for Author.
    pub async fn exec_verifier_sanitized(
        &self,
        code: &str,
        timeout_s: f64,
    ) -> Result<WorkerExecResult> {
        let res = self.verifier.exec(code, timeout_s).await?;
        assert_leak_free_for_author(&res.value)?;
        scan_text_for_leaks(&res.stdout, "verifier.stdout")?;
        scan_text_for_leaks(&res.stderr, "verifier.stderr")?;
        if let Some(tb) = &res.traceback {
            scan_text_for_leaks(tb, "verifier.traceback")?;
        }
        Ok(res)
    }

    pub async fn shutdown(&self) -> Result<()> {
        let _ = self.author.shutdown().await;
        let _ = self.verifier.shutdown().await;
        Ok(())
    }
}
