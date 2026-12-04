//! Fail-closed `ToolExecutionPipeline`:
//! - `ToolStepSnapshot` pinning so mid-turn reloads never mutate in-flight tools
//! - Fail-closed `concurrency_safe: false` default with rolling parallel/barrier batches
//! - Pre/post `EventBus` waterfalls (`tool.before`, `tool.after`)
//! - Append-only un-reorderable monotonic `guard()` hooks
//! - Tools-as-Commands `--help` formatter

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use arah_kernel::{BoxFuture, EventBus, WaterfallDecision};
use arah_types::{ArahError, Result, ToolCallRequest, ToolExecutionResult};

pub type ToolHandler = Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value>> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardVerdict {
    Allow,
    Block(String),
}

pub type MonotonicGuard =
    Arc<dyn Fn(&ToolCallRequest) -> BoxFuture<'static, Result<GuardVerdict>> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    /// Fail-closed default: `false` (runs as a strict serial barrier unless explicitly safe).
    #[serde(default)]
    pub concurrency_safe: bool,
    pub owner_plugin: String,
}

impl ToolSpec {
    /// Tools-as-Commands CLI-style `--help` summary derived directly from JSON Schema.
    pub fn format_cli_help(&self) -> String {
        let mut lines = vec![
            format!("USAGE: {} [OPTIONS]", self.name),
            format!("  {}", self.description),
            format!(
                "  concurrency_safe: {}  owner: {}",
                self.concurrency_safe, self.owner_plugin
            ),
        ];
        if let Some(props) = self.parameters.get("properties").and_then(Value::as_object) {
            let required: Vec<&str> = self
                .parameters
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !props.is_empty() {
                lines.push("OPTIONS:".to_string());
                for (k, schema) in props {
                    let ty = schema.get("type").and_then(Value::as_str).unwrap_or("any");
                    let desc = schema
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let req = if required.contains(&k.as_str()) {
                        " (required)"
                    } else {
                        ""
                    };
                    lines.push(format!("  --{k} <{ty}>{req}  {desc}"));
                }
            }
        }
        lines.join("\n")
    }
}

#[derive(Clone)]
struct RegisteredTool {
    spec: ToolSpec,
    handler: ToolHandler,
}

#[derive(Clone)]
struct GuardEntry {
    id: String,
    guard: MonotonicGuard,
}

/// Immutable per-step snapshot preventing mid-turn plugin mutations from tearing execution.
#[derive(Clone)]
pub struct ToolStepSnapshot {
    tools: BTreeMap<String, RegisteredTool>,
    guards: Vec<GuardEntry>,
}

impl ToolStepSnapshot {
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec.clone()).collect()
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }
}

pub struct ToolExecutionPipeline {
    tools: RwLock<BTreeMap<String, RegisteredTool>>,
    /// Append-only monotonic guards: once registered, cannot be removed or reordered.
    guards: RwLock<Vec<GuardEntry>>,
    events: Option<Arc<EventBus>>,
}

impl Default for ToolExecutionPipeline {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ToolExecutionPipeline {
    pub fn new(events: Option<Arc<EventBus>>) -> Self {
        Self {
            tools: RwLock::new(BTreeMap::new()),
            guards: RwLock::new(Vec::new()),
            events,
        }
    }

    pub fn register_tool(&self, spec: ToolSpec, handler: ToolHandler) -> Result<()> {
        if spec.name.trim().is_empty() {
            return Err(ArahError::Runtime("tool name cannot be empty".into()));
        }
        let mut map = self
            .tools
            .write()
            .map_err(|_| ArahError::Runtime("tools lock poisoned".into()))?;
        map.insert(spec.name.clone(), RegisteredTool { spec, handler });
        Ok(())
    }

    pub fn unregister_tool(&self, name: &str) {
        if let Ok(mut map) = self.tools.write() {
            map.remove(name);
        }
    }

    pub fn unregister_owner(&self, owner_plugin: &str) {
        if let Ok(mut map) = self.tools.write() {
            map.retain(|_, t| t.spec.owner_plugin != owner_plugin);
        }
    }

    /// Registers an append-only monotonic security/policy guard.
    /// Deliberately has NO unregister or reorder method.
    pub fn add_monotonic_guard(&self, id: impl Into<String>, guard: MonotonicGuard) -> Result<()> {
        let mut list = self
            .guards
            .write()
            .map_err(|_| ArahError::Runtime("guards lock poisoned".into()))?;
        let id = id.into();
        if list.iter().any(|g| g.id == id) {
            return Err(ArahError::Security(format!(
                "monotonic guard '{id}' is already registered and cannot be replaced"
            )));
        }
        list.push(GuardEntry { id, guard });
        Ok(())
    }

    pub fn guard_ids(&self) -> Vec<String> {
        self.guards
            .read()
            .ok()
            .map(|g| g.iter().map(|e| e.id.clone()).collect())
            .unwrap_or_default()
    }

    pub fn list_specs(&self) -> Vec<ToolSpec> {
        self.tools
            .read()
            .ok()
            .map(|m| m.values().map(|t| t.spec.clone()).collect())
            .unwrap_or_default()
    }

    pub fn help_for(&self, tool_name: &str) -> Option<String> {
        self.tools
            .read()
            .ok()
            .and_then(|m| m.get(tool_name).map(|t| t.spec.format_cli_help()))
    }

    /// Pins tools + guards for one atomic agent step.
    pub fn snapshot(&self) -> ToolStepSnapshot {
        let tools = self.tools.read().map(|m| m.clone()).unwrap_or_default();
        let guards = self.guards.read().map(|g| g.clone()).unwrap_or_default();
        ToolStepSnapshot { tools, guards }
    }

    /// Executes a batch of tool calls with rolling parallel execution for consecutive
    /// `concurrency_safe == true` calls and strict serial barriers for every unsafe call.
    pub async fn execute_batch(
        &self,
        snapshot: &ToolStepSnapshot,
        calls: Vec<ToolCallRequest>,
    ) -> Vec<ToolExecutionResult> {
        let mut results = Vec::with_capacity(calls.len());
        let mut parallel_buf: Vec<ToolCallRequest> = Vec::new();

        for call in calls {
            let is_safe = snapshot
                .tools
                .get(&call.name)
                .is_some_and(|t| t.spec.concurrency_safe);
            if is_safe {
                parallel_buf.push(call);
            } else {
                if !parallel_buf.is_empty() {
                    let batch = std::mem::take(&mut parallel_buf);
                    let futs = batch.into_iter().map(|c| self.execute_one(snapshot, c));
                    results.extend(join_all(futs).await);
                }
                results.push(self.execute_one(snapshot, call).await);
            }
        }

        if !parallel_buf.is_empty() {
            let futs = parallel_buf
                .into_iter()
                .map(|c| self.execute_one(snapshot, c));
            results.extend(join_all(futs).await);
        }

        results
    }

    pub async fn execute_one(
        &self,
        snapshot: &ToolStepSnapshot,
        mut req: ToolCallRequest,
    ) -> ToolExecutionResult {
        let t0 = std::time::Instant::now();
        // 1. Evaluate append-only monotonic guards in exact registration order.
        for g in &snapshot.guards {
            match (g.guard)(&req).await {
                Ok(GuardVerdict::Allow) => {}
                Ok(GuardVerdict::Block(reason)) => {
                    return ToolExecutionResult {
                        call_id: req.call_id,
                        name: req.name,
                        ok: false,
                        output: Value::Null,
                        error: Some(reason),
                        blocked_by: Some(g.id.clone()),
                        conclude_turn: false,
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                    };
                }
                Err(err) => {
                    return ToolExecutionResult {
                        call_id: req.call_id,
                        name: req.name,
                        ok: false,
                        output: Value::Null,
                        error: Some(format!("guard '{}' errored: {err}", g.id)),
                        blocked_by: Some(g.id.clone()),
                        conclude_turn: false,
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                    };
                }
            }
        }

        // 2. Tools-as-Commands `--help` shortcut
        if req.arguments.get("help").and_then(Value::as_bool) == Some(true)
            && let Some(tool) = snapshot.tools.get(&req.name)
        {
            return ToolExecutionResult {
                call_id: req.call_id,
                name: req.name,
                ok: true,
                output: serde_json::json!({ "help": tool.spec.format_cli_help() }),
                error: None,
                blocked_by: None,
                conclude_turn: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
            };
        }

        // 3. Pre-execution EventBus waterfall
        if let Some(bus) = &self.events {
            let wf_in = serde_json::json!({
                "call_id": req.call_id,
                "name": req.name,
                "arguments": req.arguments,
            });
            match bus.waterfall("tool.before", wf_in).await {
                Ok(WaterfallDecision::Continue(mut next)) => {
                    if let Some(args) = next.get_mut("arguments").map(Value::take) {
                        req.arguments = args;
                    }
                }
                Ok(WaterfallDecision::Veto { reason, .. }) => {
                    return ToolExecutionResult {
                        call_id: req.call_id,
                        name: req.name,
                        ok: false,
                        output: Value::Null,
                        error: Some(reason),
                        blocked_by: Some("event:tool.before".to_string()),
                        conclude_turn: false,
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                    };
                }
                Err(err) => {
                    return ToolExecutionResult {
                        call_id: req.call_id,
                        name: req.name,
                        ok: false,
                        output: Value::Null,
                        error: Some(err.to_string()),
                        blocked_by: Some("event:tool.before".to_string()),
                        conclude_turn: false,
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                    };
                }
            }
        }

        // 4. Execute pinned handler
        let Some(tool) = snapshot.tools.get(&req.name) else {
            return ToolExecutionResult {
                call_id: req.call_id,
                name: req.name.clone(),
                ok: false,
                output: Value::Null,
                error: Some(format!("unknown tool '{}'", req.name)),
                blocked_by: None,
                conclude_turn: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
            };
        };

        let mut outcome = match (tool.handler)(req.arguments.clone()).await {
            Ok(output) => ToolExecutionResult {
                call_id: req.call_id.clone(),
                name: req.name.clone(),
                ok: true,
                output,
                error: None,
                blocked_by: None,
                conclude_turn: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
            },
            Err(err) => ToolExecutionResult {
                call_id: req.call_id.clone(),
                name: req.name.clone(),
                ok: false,
                output: Value::Null,
                error: Some(err.to_string()),
                blocked_by: None,
                conclude_turn: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
            },
        };

        // 5. Post-execution EventBus waterfall
        if let Some(bus) = &self.events {
            let wf_in = serde_json::json!({
                "call_id": outcome.call_id,
                "name": outcome.name,
                "ok": outcome.ok,
                "output": outcome.output,
            });
            if let Ok(WaterfallDecision::Continue(mut next)) =
                bus.waterfall("tool.after", wf_in).await
                && let Some(out) = next.get_mut("output").map(Value::take)
            {
                outcome.output = out;
            }
        }

        outcome.elapsed_ms = t0.elapsed().as_millis() as u64;
        outcome
    }
}
