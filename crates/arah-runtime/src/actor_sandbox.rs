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

/// Full union of Arah v1.2.0 `arah.run.brief._FORBIDDEN_RAW_GATE_KEYS` + Verifier secret/holdout keys.
pub const FORBIDDEN_AUTHOR_KEYS: &[&str] = &[
    // Verifier secret & holdout keys
    "sealing_token",
    "_seal",
    "_secret_token",
    "holdout_score",
    "holdout_scores",
    "holdout_metrics",
    "holdout_logits",
    "holdout_predictions",
    "holdout_labels",
    "holdout_split",
    "raw_holdout",
    "held_out_score",
    "held_out_scores",
    "held_out_metrics",
    "held_out_logits",
    "held_out_predictions",
    "held_out_labels",
    // Arah v1.2.0 `_FORBIDDEN_RAW_GATE_KEYS` (complete 26-key parity!)
    "gate_raw",
    "raw_gate",
    "raw_gate_score",
    "raw_gate_scores",
    "raw_gate_delta",
    "raw_gate_deltas",
    "raw_gate_mean",
    "raw_score",
    "gate_score",
    "gate_scores",
    "gate_delta",
    "gate_deltas",
    "mean_gate_score",
    "edit_gate_scores",
    "baseline_gate_scores",
    "item_scores",
    "per_item_scores",
    "per_item_gate_scores",
    "per_item_gate_deltas",
    "control_mean_gains",
    "mean_gain_over_baseline",
    "marginal_gain_over_inference_only",
    "marginal_gain_over_mechanical",
];

/// Secret, holdout, and raw per-item/delta keys that are ALWAYS blocked in text scans
/// regardless of path (never exempted by diagnostic protocol-certificate messages).
const ALWAYS_BLOCKED_SECRET_KEYS: &[&str] = &[
    "sealing_token",
    "_secret_token",
    "holdout_logits",
    "holdout_predictions",
    "holdout_labels",
    "holdout_scores",
    "holdout_score",
    "holdout_metrics",
    "holdout_split",
    "raw_holdout",
    "held_out_score",
    "held_out_scores",
    "held_out_metrics",
    "held_out_logits",
    "held_out_predictions",
    "held_out_labels",
    "raw_gate_scores",
    "edit_gate_scores",
    "baseline_gate_scores",
    "per_item_gate_scores",
    "per_item_gate_deltas",
    "raw_gate_deltas",
    "gate_deltas",
    "control_mean_gains",
    "marginal_gain_over_inference_only",
    "marginal_gain_over_mechanical",
];

fn is_invisible_or_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{00AD}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

/// Strips invisible Unicode format/control/bidi characters and lowercases ASCII.
fn strip_invisible_lowercase(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if !is_invisible_or_control(ch) {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

/// Normalizes identifier separators (`-`, `.`, `/`, `_`) into `_` while stripping invisible
/// Unicode chars and preserving whitespace, so exact/hyphenated/dotted identifiers match
/// without turning normal space-separated English prose into underscore keys.
fn normalize_ident_only(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = false;
    for ch in raw.chars() {
        if is_invisible_or_control(ch) {
            continue;
        }
        let lc = ch.to_ascii_lowercase();
        if matches!(lc, '-' | '.' | '/' | '_') {
            if !prev_sep {
                out.push('_');
                prev_sep = true;
            }
        } else {
            out.push(lc);
            prev_sep = false;
        }
    }
    out
}

/// Normalizes text/keys by stripping invisible Unicode format/control/bidi characters and
/// collapsing `-`, `.`, `/`, whitespace into `_` so separator-obfuscation or zero-width
/// injection (`raw-gate-scores`, `raw\u{200b}gate\u{200b}scores`, `raw gate scores`) cannot bypass.
fn normalize_for_leak_scan(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = false;
    for ch in raw.chars() {
        if is_invisible_or_control(ch) {
            continue;
        }
        let lc = ch.to_ascii_lowercase();
        if lc.is_whitespace() || matches!(lc, '-' | '.' | '/' | '_') {
            if !prev_sep {
                out.push('_');
                prev_sep = true;
            }
        } else {
            out.push(lc);
            prev_sep = false;
        }
    }
    out
}

/// Strips invisible Unicode format/control/bidi characters, lowercases ASCII, and removes
/// all whitespace and identifier separators (`-`, `.`, `/`, `_`) so camelCase and
/// underscore-stripped keys (`rawGateScores`, `sealingToken`, `heldOutMetrics`) match.
fn compact_for_leak_scan(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if is_invisible_or_control(ch) {
            continue;
        }
        let lc = ch.to_ascii_lowercase();
        if !lc.is_whitespace() && !matches!(lc, '-' | '.' | '/' | '_') {
            out.push(lc);
        }
    }
    out
}

/// Strips invisible Unicode format/control/bidi chars and identifier separators (`-`, `.`, `/`, `_`),
/// preserving whitespace so camelCase/separated identifiers in text match without gluing unrelated words.
fn compact_ident_only(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if is_invisible_or_control(ch) {
            continue;
        }
        let lc = ch.to_ascii_lowercase();
        if !matches!(lc, '-' | '.' | '/' | '_') {
            out.push(lc);
        }
    }
    out
}

/// Returns true if `text` contains a standalone numeric score/metric literal
/// (e.g. decimal floats `0.9412`, key-value numbers `score=0.92` / `loss: 1.2`,
/// standalone integers `87`, scientific notation `1e-5`) or a standalone NaN/Inf token,
/// while ignoring digits embedded inside identifier tokens (`[A-Za-z_][A-Za-z0-9_]*`
/// containing at least one ASCII letter, such as `step_1`, `v2`, `sha256`, `f16`).
fn contains_numeric_score_token(text: &str) -> bool {
    let mut clean = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_whitespace() {
            clean.push(' ');
        } else if ch.is_numeric() && !ch.is_ascii_digit() {
            // Non-ASCII numeric digits (e.g. fullwidth/Unicode digits) fail closed.
            return true;
        } else if !is_invisible_or_control(ch) {
            clean.push(ch.to_ascii_lowercase());
        }
    }

    for tok in clean.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if tok.is_empty() {
            continue;
        }
        if matches!(tok, "nan" | "inf" | "infinity") {
            return true;
        }
        let bytes = tok.as_bytes();
        if !bytes.iter().any(u8::is_ascii_digit) {
            continue;
        }
        // Any token starting with a digit (e.g. `87`, `0`, `9412`, `1e5`, `0x10`, `50pct`)
        // or containing digits without any alphabetic identifier character (e.g. `_94`)
        // is treated as a numeric score/metric literal rather than an identifier token.
        let starts_with_digit = bytes[0].is_ascii_digit();
        let has_alpha = bytes.iter().any(u8::is_ascii_alphabetic);
        if starts_with_digit || !has_alpha {
            return true;
        }
    }
    false
}

/// Detects `_seal` references or assignments (`'_seal'`, `"_seal"`, `._seal`, `_seal = ...`,
/// `_seal: ...`) in stripped-lowercase text while ignoring benign words such as `is_sealed`.
fn has_seal_marker_in_text(clean_lower: &str) -> bool {
    if clean_lower.contains("'_seal'")
        || clean_lower.contains("\"_seal\"")
        || clean_lower.contains("._seal")
    {
        return true;
    }
    let bytes = clean_lower.as_bytes();
    let needle = b"_seal";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let prev_alnum = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
            if !prev_alnum {
                let mut j = i + needle.len();
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && matches!(bytes[j], b'=' | b':') {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Returns true for diagnostic protocol-certificate violation paths produced by
/// `arah_protocol_certify` (`$.violations[i].code` / `.channel` / `.message`) and
/// `synergy_proof_carrying_run` (`$.violations[i]`).
fn is_diagnostic_protocol_violation_path(location: &str) -> bool {
    let Some(rest) = location.strip_prefix("$.violations[") else {
        return false;
    };
    let Some(bracket_end) = rest.find(']') else {
        return false;
    };
    let idx_part = &rest[..bracket_end];
    if idx_part.is_empty() || !idx_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let tail = &rest[bracket_end + 1..];
    matches!(tail, "" | ".code" | ".channel" | ".message")
}

/// Returns true if `text` contains array/map payload syntax or numeric assignment syntax
/// (`=[`, `: [`, `=0.`, `: 0.`, `{`, `[`, etc.) that could carry actual leaked values.
fn has_numeric_or_container_leak_syntax(text: &str) -> bool {
    if text.contains('[') || text.contains('{') {
        return true;
    }
    let bytes = text.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'=' || b == b':' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() {
                let next = bytes[j];
                if next.is_ascii_digit()
                    || (matches!(next, b'-' | b'+' | b'.')
                        && j + 1 < bytes.len()
                        && (bytes[j + 1].is_ascii_digit() || bytes[j + 1] == b'.'))
                {
                    return true;
                }
                let rem = text[j..].to_ascii_lowercase();
                let is_nonfinite_token = |tok: &str| {
                    rem.strip_prefix(tok).is_some_and(|rest| {
                        rest.as_bytes()
                            .first()
                            .is_none_or(|c| !c.is_ascii_alphanumeric())
                    })
                };
                if is_nonfinite_token("nan")
                    || is_nonfinite_token("inf")
                    || is_nonfinite_token("-inf")
                    || is_nonfinite_token("+inf")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Recursively verifies that no forbidden Verifier-only or raw holdout key exists anywhere
/// in a JSON payload before it crosses to the Author actor.
pub fn assert_leak_free_for_author(value: &Value) -> Result<()> {
    scan_value(value, "$")
}

fn scan_value(value: &Value, path: &str) -> Result<()> {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let lower = strip_invisible_lowercase(k);
                let norm = normalize_for_leak_scan(k);
                let compact = compact_for_leak_scan(k);
                if lower != "is_sealed" && norm != "is_sealed" && compact != "issealed" {
                    for forbidden in FORBIDDEN_AUTHOR_KEYS {
                        let matched = if *forbidden == "_seal" {
                            lower == "_seal" || norm == "_seal"
                        } else {
                            let compact_forbidden: String =
                                forbidden.chars().filter(|&c| c != '_').collect();
                            lower == *forbidden
                                || lower.contains(forbidden)
                                || norm == *forbidden
                                || norm.contains(forbidden)
                                || compact == compact_forbidden
                                || compact.contains(&compact_forbidden)
                        };
                        if matched {
                            return Err(ArahError::Security(format!(
                                "ActorSandbox leak blocked: forbidden key '{k}' at '{path}.{k}' cannot cross from Verifier to Author"
                            )));
                        }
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
    let clean_lower = strip_invisible_lowercase(text);
    let ident_norm = normalize_ident_only(text);
    let compact_ident = compact_ident_only(text);
    let space_norm = normalize_for_leak_scan(text);
    let diag_protocol_ok = is_diagnostic_protocol_violation_path(location)
        && !has_numeric_or_container_leak_syntax(text)
        && !contains_numeric_score_token(text);
    let is_diag_message = diag_protocol_ok && location.ends_with(".message");

    for forbidden in FORBIDDEN_AUTHOR_KEYS {
        if *forbidden == "_seal" {
            if has_seal_marker_in_text(&clean_lower) {
                return Err(ArahError::Security(format!(
                    "ActorSandbox leak blocked: forbidden marker '_seal' in {location}"
                )));
            }
            continue;
        }

        let compact_forbidden: String = forbidden.chars().filter(|&c| c != '_').collect();
        let ident_hit = ident_norm.contains(forbidden);
        let compact_hit = compact_ident.contains(&compact_forbidden);
        let space_hit = space_norm.contains(forbidden);
        if !ident_hit && !compact_hit && !space_hit {
            continue;
        }

        if is_diag_message
            && !ident_hit
            && !compact_hit
            && matches!(
                *forbidden,
                "gate_raw"
                    | "raw_gate"
                    | "raw_gate_score"
                    | "raw_gate_scores"
                    | "raw_score"
                    | "raw_scores"
                    | "gate_score"
                    | "gate_scores"
            )
        {
            continue;
        }

        if ALWAYS_BLOCKED_SECRET_KEYS.contains(forbidden) {
            return Err(ArahError::Security(format!(
                "ActorSandbox leak blocked: forbidden marker '{forbidden}' in {location}"
            )));
        }

        if diag_protocol_ok && matches!(*forbidden, "gate_raw" | "raw_gate") {
            continue;
        }

        return Err(ArahError::Security(format!(
            "ActorSandbox leak blocked: forbidden marker '{forbidden}' in {location}"
        )));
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn protocol_certify_step_identifier_passes_while_real_numeric_leaks_are_blocked() {
        // Real `arah_protocol_certify` freeze-monotonicity diagnostic with default `step_1` ID
        let diagnostic_msg = "step 'step_1' violated freeze monotonicity (artifact_frozen=False, influences_future_proposal=True) after frozen gate_raw read";
        assert!(
            scan_text_for_leaks(diagnostic_msg, "$.violations[0].message").is_ok(),
            "benign identifier 'step_1' in diagnostic violation must not false-positive"
        );

        // Full structured protocol_certify payload with `step_1`, `v2`, `sha256`, `f16`
        let payload = json!({
            "passed": false,
            "certificate_finalized": true,
            "violations": [
                {
                    "step_id": "step_1",
                    "code": "protocol.freeze_monotonicity",
                    "channel": "gate_raw",
                    "message": diagnostic_msg
                },
                {
                    "step_id": "v2",
                    "code": "protocol.raw_gate_leak",
                    "channel": "gate_raw",
                    "message": "step 'v2' (sha256, f16) illegally read gate_raw"
                }
            ]
        });
        assert!(
            assert_leak_free_for_author(&payload).is_ok(),
            "diagnostic protocol_certify payload with identifier digits should pass cleanly"
        );

        // Real numeric score/metric leaks MUST remain strictly blocked even on diagnostic paths!
        for leaky in [
            "gate_raw accuracy=0.9412",
            "gate_raw score: 87",
            "gate_raw score=0.92",
            "gate_raw loss: 1.2",
            "gate_raw 0.9412",
            "gate_raw 87",
            "gate_raw -0.5",
            "gate_raw 1e-5",
            "gate_raw v0.94",
            "gate_raw _87",
            "gate_raw NaN",
            "gate_raw -inf",
            "gate_raw +infinity",
            "gate_raw 0\u{200b}.94",
            "gate_raw\n87",
        ] {
            assert!(
                scan_text_for_leaks(leaky, "$.violations[0].message").is_err(),
                "expected real leak '{leaky}' to be strictly blocked"
            );
        }

        // Non-diagnostic paths MUST still block `gate_raw` even without numeric literals!
        assert!(scan_text_for_leaks(diagnostic_msg, "verifier.stdout").is_err());
    }
}
