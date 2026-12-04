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

fn push_display_section(out: &mut String, section: &str) {
    if section.is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(section);
}

fn format_match_item(item: &serde_json::Value) -> String {
    match item {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(m) => {
            let path = m
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let anchor = m.get("anchor").and_then(serde_json::Value::as_str);
            let line_no = m.get("line").and_then(serde_json::Value::as_u64);
            let text = m.get("text").and_then(serde_json::Value::as_str);
            if !path.is_empty() {
                if let (Some(a), Some(t)) = (anchor, text) {
                    return format!("{path}:{a} {t}");
                }
                if let (Some(n), Some(t)) = (line_no, text) {
                    return format!("{path}:{n}: {t}");
                }
                if let Some(t) = text {
                    return format!("{path}: {t}");
                }
            }
            serde_json::to_string(item).unwrap_or_else(|_| item.to_string())
        }
        other => other.to_string(),
    }
}

/// Formats structured tool output into readable multiline text for UI display.
pub fn format_tool_output_for_display(
    tool_name: &str,
    output: &serde_json::Value,
    error: Option<&str>,
) -> String {
    let _ = tool_name;
    if let Some(err) = error.filter(|e| !e.trim().is_empty()) {
        if let serde_json::Value::Object(map) = output {
            let stdout = map
                .get("stdout")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let stderr = map
                .get("stderr")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty());
            if stdout.is_some() || stderr.is_some() {
                let mut out = err.to_string();
                if let Some(s) = stdout {
                    push_display_section(&mut out, &format!("[stdout]\n{s}"));
                }
                if let Some(s) = stderr {
                    push_display_section(&mut out, &format!("[stderr]\n{s}"));
                }
                return out;
            }
        }
        return err.to_string();
    }

    match output {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => String::new(),
        serde_json::Value::Array(_) => serde_json::to_string_pretty(output).unwrap_or_default(),
        serde_json::Value::Object(map) => {
            if map.get("ok").and_then(serde_json::Value::as_bool) == Some(false)
                && let Some(err) = map
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .filter(|e| !e.trim().is_empty())
            {
                let inner = map.get("output").unwrap_or(output);
                return format_tool_output_for_display(tool_name, inner, Some(err));
            }

            if map.contains_key("stdout") || map.contains_key("stderr") {
                let mut out = String::new();
                if let Some(s) = map
                    .get("stdout")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    push_display_section(&mut out, s);
                }
                if let Some(s) = map
                    .get("stderr")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    push_display_section(&mut out, &format!("[stderr]\n{s}"));
                }
                if let Some(tb) = map
                    .get("traceback")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    push_display_section(&mut out, &format!("[traceback]\n{tb}"));
                }
                let exit_code = map.get("exit_code").and_then(serde_json::Value::as_i64);
                let timed_out = map
                    .get("timed_out")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if timed_out {
                    match exit_code {
                        Some(code) => {
                            push_display_section(
                                &mut out,
                                &format!("[exit_code: {code}] [timed_out]"),
                            );
                        }
                        None => push_display_section(&mut out, "[timed_out]"),
                    }
                } else if let Some(code) = exit_code
                    && code != 0
                {
                    push_display_section(&mut out, &format!("[exit_code: {code}]"));
                }
                if let Some(val) = map
                    .get("result")
                    .or_else(|| map.get("value"))
                    .filter(|v| !v.is_null())
                {
                    let rendered = match val {
                        serde_json::Value::String(s) => s.clone(),
                        other => serde_json::to_string_pretty(other)
                            .unwrap_or_else(|_| other.to_string()),
                    };
                    if !rendered.is_empty() {
                        if out.is_empty() {
                            out = rendered;
                        } else {
                            push_display_section(&mut out, &format!("[result]\n{rendered}"));
                        }
                    }
                }
                return out;
            }

            if let Some(tagged) = map.get("tagged").and_then(serde_json::Value::as_str) {
                return tagged.to_string();
            }
            if let Some(content) = map.get("content").and_then(serde_json::Value::as_str) {
                return content.to_string();
            }
            if let Some(diff) = map
                .get("diff")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return diff.to_string();
            }
            if let Some(matches) = map.get("matches").and_then(serde_json::Value::as_array) {
                if matches.is_empty() {
                    return "(no matches)".to_string();
                }
                return matches
                    .iter()
                    .map(format_match_item)
                    .collect::<Vec<_>>()
                    .join("\n");
            }

            serde_json::to_string_pretty(output).unwrap_or_else(|_| output.to_string())
        }
        other => other.to_string(),
    }
}

/// Formats a persisted tool-result string (from `SessionStore`) into readable multiline text.
pub fn format_stored_tool_text_for_display(tool_name: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return raw.to_string();
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && matches!(
            val,
            serde_json::Value::Object(_) | serde_json::Value::Array(_)
        )
    {
        return format_tool_output_for_display(tool_name, &val, None);
    }
    raw.to_string()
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

    #[test]
    fn tool_display_formatter_renders_multiline_shell_grep_and_stored_errors() {
        let stdout_50 = (1..=50)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let shell_val = serde_json::json!({
            "exit_code": 0,
            "stdout": stdout_50,
            "stderr": "",
            "timed_out": false
        });
        let formatted = format_tool_output_for_display("shell_run", &shell_val, None);
        assert_eq!(formatted.lines().count(), 50);

        let err_shell = serde_json::json!({
            "exit_code": 2,
            "stdout": "partial",
            "stderr": "boom\ntrace",
            "timed_out": false
        });
        let err_fmt = format_tool_output_for_display("shell_run", &err_shell, None);
        assert!(err_fmt.contains("partial"));
        assert!(err_fmt.contains("[stderr]\nboom\ntrace"));
        assert!(err_fmt.contains("[exit_code: 2]"));

        let grep_val = serde_json::json!({
            "matches": [
                {"path": "src/lib.rs", "line": 12, "anchor": "[12#abcd]", "text": "fn main() {}"}
            ]
        });
        assert_eq!(
            format_tool_output_for_display("grep_search", &grep_val, None),
            "src/lib.rs:[12#abcd] fn main() {}"
        );

        let stored_err =
            r#"{"ok":false,"error":"blocked by guard","output":{"stdout":"a","stderr":"b"}}"#;
        let stored_fmt = format_stored_tool_text_for_display("shell_run", stored_err);
        assert!(stored_fmt.contains("blocked by guard"));
        assert!(stored_fmt.contains("[stderr]\nb"));

        assert_eq!(
            format_stored_tool_text_for_display("vfs_read", "plain text\nline 2"),
            "plain text\nline 2"
        );
    }
}
