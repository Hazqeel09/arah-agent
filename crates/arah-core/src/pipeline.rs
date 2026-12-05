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

const MAX_TOOL_RECURSION_DEPTH: usize = 4;

tokio::task_local! {
    static CURRENT_TOOL_DEPTH: usize;
}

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

/// Rock-stable minimal core tools advertised in `frontier` progressive-disclosure mode.
/// Keeping this list fixed and small (~10 schemas vs 45-150) cuts per-turn schema tokens by ~75-85%
/// AND keeps `tools[]` byte-identical across turns for 90%+ KV-cache hit rates!
/// Every remaining tool (Arah v1.2.0, Demotic v0.15.0, Synergy, external plugins) stays 100%
/// discoverable via `tool_search` and callable via `tool_invoke` (through the same monotonic guards!).
pub const FRONTIER_CORE_TOOLS: &[&str] = &[
    "shell_run",
    "hashline_read",
    "hashline_edit",
    "write_file",
    "grep_search",
    "glob_find",
    "vfs_read",
    "python_repl",
    "tool_search",
    "tool_invoke",
    "context_manage",
    "goal",
    "swarm",
];

/// Static Arah domain core tools automatically promoted into `active_specs(true)` when the
/// `arah` plugin is mounted (kept 100% static & sorted identically across every turn for KV cache).
pub const FRONTIER_ARAH_CORE_TOOLS: &[&str] = &[
    "arah_director_rank",
    "arah_donor_inspect",
    "arah_prediction_cache",
    "arah_plan_experiment",
    "arah_xfer_and_surgery_audit",
    "arah_zero_sgd_solve",
    "arah_verifier_render_report",
];

/// Static Demotic core tools promoted into `active_specs(true)` when `demotic` is mounted without `arah`.
pub const FRONTIER_DEMOTIC_CORE_TOOLS: &[&str] = &["demotic_openbox_brief", "demotic_call"];

impl ToolStepSnapshot {
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec.clone()).collect()
    }

    /// Returns either the full registered catalog (`progressive == false`) or the rock-stable
    /// plugin-aware minimal frontier core subset (`progressive == true` when `tool_search` + `tool_invoke` exist).
    pub fn active_specs(&self, progressive: bool) -> Vec<ToolSpec> {
        if !progressive
            || !self.tools.contains_key("tool_search")
            || !self.tools.contains_key("tool_invoke")
        {
            return self.specs();
        }
        let has_arah = self.tools.values().any(|t| t.spec.owner_plugin == "arah");
        let has_demotic = self
            .tools
            .values()
            .any(|t| t.spec.owner_plugin == "demotic");
        let filtered: Vec<ToolSpec> = self
            .tools
            .values()
            .filter(|t| {
                let name = t.spec.name.as_str();
                FRONTIER_CORE_TOOLS.contains(&name)
                    || (has_arah && FRONTIER_ARAH_CORE_TOOLS.contains(&name))
                    || (!has_arah && has_demotic && FRONTIER_DEMOTIC_CORE_TOOLS.contains(&name))
            })
            .map(|t| t.spec.clone())
            .collect();
        if filtered.is_empty() {
            self.specs()
        } else {
            filtered
        }
    }

    /// Conservative token estimate for the serialized tool catalog included in LLM requests.
    pub fn estimate_schema_tokens(specs: &[ToolSpec]) -> usize {
        specs
            .iter()
            .map(|t| {
                let bytes =
                    t.name.len() + t.description.len() + t.parameters.to_string().len() + 48;
                bytes.div_ceil(4)
            })
            .sum()
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn get_spec(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.get(name).map(|t| &t.spec)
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

    /// Ranked weighted partial-match search over all registered tools (name, owner, description,
    /// parameter property keys, and parameter enum values) for zero-prefix-bust `tool_search`.
    pub fn search_specs(&self, query: &str, owner: Option<&str>, limit: usize) -> Vec<ToolSpec> {
        let q = query.trim().to_ascii_lowercase();
        let mut terms: Vec<&str> = Vec::new();
        for tok in q.split(|c: char| !c.is_ascii_alphanumeric()) {
            if tok.len() >= 2 && !SEARCH_STOPWORDS.contains(&tok) && !terms.contains(&tok) {
                terms.push(tok);
            }
        }
        if terms.is_empty() {
            for tok in q.split_whitespace() {
                if !tok.is_empty() && !terms.contains(&tok) {
                    terms.push(tok);
                }
            }
        }
        let owner_lc = owner.map(|o| o.trim().to_ascii_lowercase());
        let cap = limit.clamp(1, 100);
        let Ok(map) = self.tools.read() else {
            return Vec::new();
        };
        let total_terms = terms.len();
        let mut scored: Vec<(i32, ToolSpec)> = map
            .values()
            .filter_map(|rt| {
                let spec = &rt.spec;
                if let Some(ref o) = owner_lc
                    && !o.is_empty()
                    && !spec.owner_plugin.eq_ignore_ascii_case(o)
                {
                    return None;
                }
                if total_terms == 0 {
                    return Some((1, spec.clone()));
                }
                let name_lc = spec.name.to_ascii_lowercase();
                let name_tokens: Vec<&str> = name_lc.split('_').filter(|t| !t.is_empty()).collect();
                let desc_lc = spec.description.to_ascii_lowercase();
                let desc_tokens = split_search_tokens(&desc_lc);
                let owner_l = spec.owner_plugin.to_ascii_lowercase();
                let mut param_key_parts = Vec::new();
                let mut param_desc_parts = Vec::new();
                collect_param_search_tokens(
                    &spec.parameters,
                    &mut param_key_parts,
                    &mut param_desc_parts,
                );
                let param_key_text = param_key_parts.join(" ");
                let param_key_tokens = split_search_tokens(&param_key_text);
                let param_desc_text = param_desc_parts.join(" ");
                let param_desc_tokens = split_search_tokens(&param_desc_text);

                let mut score = 0i32;
                let mut matched_terms = 0usize;
                if name_lc == q {
                    score += 100;
                }
                for term in &terms {
                    if name_lc == *term {
                        score += 100;
                        matched_terms += 1;
                    } else if name_tokens.iter().any(|nt| token_matches_term(nt, term)) {
                        score += 40;
                        matched_terms += 1;
                    } else if owner_l == *term || token_matches_term(&owner_l, term) {
                        score += 25;
                        matched_terms += 1;
                    } else if param_key_tokens
                        .iter()
                        .any(|pt| token_matches_term(pt, term))
                    {
                        score += 20;
                        matched_terms += 1;
                    } else if desc_tokens.iter().any(|dt| token_matches_term(dt, term)) {
                        score += 15;
                        matched_terms += 1;
                    } else if param_desc_tokens
                        .iter()
                        .any(|pd| token_matches_term(pd, term))
                    {
                        score += 10;
                        matched_terms += 1;
                    }
                }
                if matched_terms == 0 {
                    return None;
                }
                score += ((matched_terms * 30) / total_terms) as i32;
                if matched_terms == total_terms {
                    score += 50;
                }
                Some((score, spec.clone()))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        scored.into_iter().take(cap).map(|(_, s)| s).collect()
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

    /// Evaluates every append-only monotonic guard in `snapshot` in exact registration order.
    /// Returns `Err((guard_id, reason))` on the first blocking or errored guard, or `Ok(())`
    /// if all guards allow the request.
    pub async fn evaluate_guards(
        &self,
        snapshot: &ToolStepSnapshot,
        req: &ToolCallRequest,
    ) -> std::result::Result<(), (String, String)> {
        for g in &snapshot.guards {
            match (g.guard)(req).await {
                Ok(GuardVerdict::Allow) => {}
                Ok(GuardVerdict::Block(reason)) => {
                    return Err((g.id.clone(), reason));
                }
                Err(err) => {
                    return Err((g.id.clone(), format!("guard '{}' errored: {err}", g.id)));
                }
            }
        }
        Ok(())
    }

    pub async fn execute_one(
        &self,
        snapshot: &ToolStepSnapshot,
        req: ToolCallRequest,
    ) -> ToolExecutionResult {
        self.execute_one_boxed(snapshot, req).await
    }

    fn execute_one_boxed<'a>(
        &'a self,
        snapshot: &'a ToolStepSnapshot,
        req: ToolCallRequest,
    ) -> BoxFuture<'a, ToolExecutionResult> {
        Box::pin(async move {
            let depth = CURRENT_TOOL_DEPTH.try_with(|d| *d).unwrap_or(0);
            if depth >= MAX_TOOL_RECURSION_DEPTH {
                return ToolExecutionResult {
                    call_id: req.call_id,
                    name: req.name,
                    ok: false,
                    output: Value::Null,
                    error: Some(format!(
                        "tool recursion depth limit ({MAX_TOOL_RECURSION_DEPTH}) exceeded"
                    )),
                    blocked_by: Some("pipeline.recursion_depth".to_string()),
                    conclude_turn: false,
                    elapsed_ms: 0,
                };
            }
            CURRENT_TOOL_DEPTH
                .scope(depth + 1, self.execute_one_inner(snapshot, req))
                .await
        })
    }

    async fn execute_one_inner(
        &self,
        snapshot: &ToolStepSnapshot,
        mut req: ToolCallRequest,
    ) -> ToolExecutionResult {
        let t0 = std::time::Instant::now();
        // 1. Evaluate append-only monotonic guards in exact registration order.
        if let Err((guard_id, reason)) = self.evaluate_guards(snapshot, &req).await {
            return ToolExecutionResult {
                call_id: req.call_id,
                name: req.name,
                ok: false,
                output: Value::Null,
                error: Some(reason),
                blocked_by: Some(guard_id),
                conclude_turn: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
            };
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

        // 4. Execute pinned handler (with native step-pinned `tool_invoke` dispatch preserving
        //    `blocked_by`, `conclude_turn`, and `output` with 100% fidelity!)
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

        if req.name == "tool_invoke" {
            let Some(target_name) = req
                .arguments
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
            else {
                return ToolExecutionResult {
                    call_id: req.call_id,
                    name: req.name,
                    ok: false,
                    output: Value::Null,
                    error: Some("tool_invoke requires string 'name'".into()),
                    blocked_by: None,
                    conclude_turn: false,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                };
            };
            if target_name == "tool_invoke" {
                return ToolExecutionResult {
                    call_id: req.call_id,
                    name: req.name,
                    ok: false,
                    output: Value::Null,
                    error: Some("recursive tool_invoke is disallowed".into()),
                    blocked_by: Some("pipeline.recursion_depth".to_string()),
                    conclude_turn: false,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                };
            }
            if !snapshot.has_tool(&target_name) {
                return ToolExecutionResult {
                    call_id: req.call_id,
                    name: req.name,
                    ok: false,
                    output: Value::Null,
                    error: Some(format!(
                        "unknown tool '{target_name}'; call tool_search to discover registered tools"
                    )),
                    blocked_by: None,
                    conclude_turn: false,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                };
            }
            let inner_args = req
                .arguments
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let inner_req = ToolCallRequest {
                call_id: req.call_id.clone(),
                name: target_name,
                arguments: inner_args,
            };
            let mut inner_res = self.execute_one_boxed(snapshot, inner_req).await;
            inner_res.call_id = req.call_id;
            inner_res.name = req.name;
            inner_res.elapsed_ms = t0.elapsed().as_millis() as u64;
            return inner_res;
        }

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

const SEARCH_STOPWORDS: &[&str] = &[
    "in", "on", "to", "of", "or", "an", "at", "as", "by", "is", "it", "for", "the", "and", "with",
    "from", "into",
];

fn split_search_tokens(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Exact token match OR >=4-char prefix/stem match (e.g. `plan`/`planner`, `select`/`selection`,
/// `excis`/`excise`/`excision`) while rejecting noisy 2-char substring false hits.
fn token_matches_term(token: &str, term: &str) -> bool {
    if token == term {
        return true;
    }
    let min_len = token.len().min(term.len());
    if min_len >= 4 && (token.starts_with(term) || term.starts_with(token)) {
        return true;
    }
    if min_len >= 5 {
        let shared = token
            .bytes()
            .zip(term.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        if shared >= 5 && shared * 10 >= min_len * 7 {
            return true;
        }
    }
    false
}

fn collect_param_search_tokens(
    schema: &Value,
    key_enum_out: &mut Vec<String>,
    desc_out: &mut Vec<String>,
) {
    let Some(obj) = schema.as_object() else {
        return;
    };
    if let Some(desc) = obj.get("description").and_then(Value::as_str) {
        let trimmed = desc.trim();
        if !trimmed.is_empty() {
            desc_out.push(trimmed.to_ascii_lowercase());
        }
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        for (prop_name, prop_schema) in props {
            key_enum_out.push(prop_name.to_ascii_lowercase());
            collect_param_search_tokens(prop_schema, key_enum_out, desc_out);
        }
    }
    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array) {
        for item in enum_vals {
            if let Some(s) = item.as_str() {
                key_enum_out.push(s.to_ascii_lowercase());
            }
        }
    }
    if let Some(items) = obj.get("items") {
        collect_param_search_tokens(items, key_enum_out, desc_out);
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for sub in arr {
                collect_param_search_tokens(sub, key_enum_out, desc_out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn search_specs_indexes_param_descriptions_stems_and_filters_stopwords() {
        let pipe = ToolExecutionPipeline::new(None);
        let noop: ToolHandler = Arc::new(|_| Box::pin(async { Ok(json!({})) }));

        let specs = [
            ToolSpec {
                name: "arah_plan_experiment".into(),
                description: "Build a structured next-step scientific experiment proposal.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "strategy": {
                            "type": "string",
                            "description": "Experiment planner mode for correlated compute schedules."
                        }
                    }
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            ToolSpec {
                name: "arah_director_rank".into(),
                description: "Rank candidate structural interventions by fault diagnosis.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "fault_pattern": {
                            "type": "string",
                            "description": "Fault pattern such as spectral_collapse, attention_sink_drift, or layer_excision_gap."
                        }
                    }
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            ToolSpec {
                name: "arah_donor_inspect".into(),
                description: "Inspect donor checkpoint tensors, encoder hidden shapes, and distillation readiness.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "digest_mode": {"type": "string", "enum": ["eager", "parallel", "on_access"]}
                    }
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            ToolSpec {
                name: "arah_xfer_and_surgery_audit".into(),
                description: "Audit cross-architecture layer transfer, surgery mapping, and donor layer selection.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "transfer_strategy": {"type": "string", "enum": ["cka_layer_selection"]}
                    }
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            ToolSpec {
                name: "arah_ucb1_select".into(),
                description: "UCB1 multi-armed bandit layer and donor transfer selection policy.".into(),
                parameters: json!({"type": "object"}),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            ToolSpec {
                name: "write_file".into(),
                description: "Write a file into the workspace.".into(),
                parameters: json!({"type": "object"}),
                concurrency_safe: false,
                owner_plugin: "core".into(),
            },
        ];

        for spec in specs {
            pipe.register_tool(spec, Arc::clone(&noop)).unwrap();
        }

        // "planner" matches `arah_plan_experiment` via both `plan` stem and param description!
        let planner_hits = pipe.search_specs("planner", None, 10);
        assert!(
            planner_hits
                .first()
                .is_some_and(|s| s.name == "arah_plan_experiment"),
            "expected arah_plan_experiment first for 'planner', got {:?}",
            planner_hits.iter().map(|s| &s.name).collect::<Vec<_>>()
        );

        // Parameter description fault_pattern matches `arah_director_rank`
        let fault_hits = pipe.search_specs("spectral_collapse", None, 10);
        assert!(
            fault_hits.iter().any(|s| s.name == "arah_director_rank"),
            "expected arah_director_rank for param description fault_pattern"
        );

        // Stem matching: excise / excision matches `layer_excision_gap`
        let excise_hits = pipe.search_specs("excise", None, 10);
        assert!(excise_hits.iter().any(|s| s.name == "arah_director_rank"));

        // Multi-word domain query ranks donor/transfer/ucb1_select cleanly at the top
        let xfer_hits = pipe.search_specs(
            "distillation encoder donor transfer layer selection",
            None,
            10,
        );
        let top3: Vec<&str> = xfer_hits.iter().take(3).map(|s| s.name.as_str()).collect();
        assert!(
            top3.contains(&"arah_donor_inspect")
                && top3.contains(&"arah_xfer_and_surgery_audit")
                && top3.contains(&"arah_ucb1_select"),
            "expected all 3 domain tools in top 3, got {top3:?}"
        );

        // Stopwords in query do NOT pull in unrelated tools like `write_file` ("into the")
        let stop_hits = pipe.search_specs("planner in the workspace", None, 10);
        assert_eq!(stop_hits[0].name, "arah_plan_experiment");
    }
}
