//! `CoreBuiltinsPlugin` (`id = "core"`): mounts standard harness tools, TTSR rules, and
//! VFS/Hashline/Python/Shell/Tape/Watchdog/Continual/Fleet capabilities without any
//! dependency on `arah` or `demotic`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};

use arah_config::Config;
use arah_core::{
    ContinualHarness, EntryKind, EntryScope, HashlineEditOp, HashlineEditor, InternalVFS,
    SubagentSupervisor, ToolExecutionPipeline, ToolSpec, TtsrEngine, TtsrRuleSpec, TtsrSeverity,
    build_provider, compute_line_tag,
};
use arah_kernel::{KernelContext, Plugin};
use arah_runtime::{
    ComputeDriver, ComputeWatchdog, LocalComputeDriver, MultiVenvKernelPool, OrchestrationDAG,
};
use arah_tape::{
    NodeSpec, TapeExecutor, TapeGraphIR, TapeNodeRunner, TapeStore, verify_tape_graph,
};
use arah_types::{
    ArahError, ChainDeclaration, DeterminismClass, PluginManifest, Result, ToolCallRequest,
    Variance,
};

/// Shared base services registered by the host app in `"default"` realm.
pub struct CoreServices {
    pub workspace: PathBuf,
    pub pipeline: Arc<ToolExecutionPipeline>,
    pub vfs: Arc<InternalVFS>,
    pub tape: Arc<RwLock<TapeStore>>,
    pub ttsr: Arc<RwLock<TtsrEngine>>,
    pub editor: Arc<Mutex<HashlineEditor>>,
    pub workers: Arc<MultiVenvKernelPool>,
    pub dag: Arc<OrchestrationDAG>,
    pub continual: Arc<RwLock<ContinualHarness>>,
    pub subagents: Arc<SubagentSupervisor>,
}

pub struct CoreBuiltinsPlugin;

#[async_trait]
impl Plugin for CoreBuiltinsPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "core".into(),
            name: "Core Builtins".into(),
            version: "0.1.0".into(),
            description: "Bare harness tools: VFS, Hashline, persistent Python REPL, shell, TapeStore, Watchdog, Continual /refine, and SQLite Fleet DAG.".into(),
            requires: vec!["core.services".into()],
            optional_requires: vec![],
            provides: vec!["core.builtins".into()],
            chains: vec!["core.exec".into(), "core.verify".into()],
            isolated_services: vec![],
        }
    }

    fn chains(&self) -> Vec<ChainDeclaration> {
        vec![
            ChainDeclaration {
                chain_id: "core.exec".into(),
                variance: Variance::Covariant,
                determinism: DeterminismClass::Effectful,
                description: "Core workspace edit, REPL, and shell execution chain.".into(),
            },
            ChainDeclaration {
                chain_id: "core.verify".into(),
                variance: Variance::Contravariant,
                determinism: DeterminismClass::Deterministic,
                description:
                    "Structural tape verification, watchdog, and continual refinement gate.".into(),
            },
        ]
    }

    async fn mount(&self, ctx: &KernelContext, config: &Config) -> Result<()> {
        let svc = ctx.require::<CoreServices>("core.services", true)?;
        let pipe = Arc::clone(&svc.pipeline);

        // 1. vfs_read
        {
            let vfs = Arc::clone(&svc.vfs);
            pipe.register_tool(
                ToolSpec {
                    name: "vfs_read".into(),
                    description: "Read a URI from the Internal VFS (file://, tape://, session://, or plugin scheme).".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "uri": { "type": "string", "description": "Internal URI to read" } },
                        "required": ["uri"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let vfs = Arc::clone(&vfs);
                    Box::pin(async move {
                        let uri = args
                            .get("uri")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("vfs_read requires string 'uri'".into()))?;
                        let content = vfs.read(uri).await?;
                        Ok(json!({ "uri": uri, "content": content }))
                    })
                }),
            )?;
        }

        // 2. hashline_read
        {
            let ed = Arc::clone(&svc.editor);
            pipe.register_tool(
                ToolSpec {
                    name: "hashline_read".into(),
                    description:
                        "Read workspace file with [N#TAG] BLAKE2s anchors and record seen lines."
                            .into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "start_line": { "type": "integer" },
                            "end_line": { "type": "integer" }
                        },
                        "required": ["path"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let ed = Arc::clone(&ed);
                    Box::pin(async move {
                        let path = args.get("path").and_then(Value::as_str).ok_or_else(|| {
                            ArahError::Edit("hashline_read requires 'path'".into())
                        })?;
                        let s = args
                            .get("start_line")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok());
                        let e = args
                            .get("end_line")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok());
                        let tagged = ed
                            .lock()
                            .map_err(|_| ArahError::Edit("editor lock poisoned".into()))?
                            .read_tagged(path, s, e)?;
                        Ok(json!({ "path": path, "tagged": tagged }))
                    })
                }),
            )?;
        }

        // 3. hashline_edit
        {
            let ed = Arc::clone(&svc.editor);
            let enforce_seen = config.security.enforce_seen_lines_on_edit;
            pipe.register_tool(
                ToolSpec {
                    name: "hashline_edit".into(),
                    description: "Apply stale-anchor-verified Hashline edits atomically and return unified diff.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "edits": { "type": "array" }
                        },
                        "required": ["path", "edits"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let ed = Arc::clone(&ed);
                    Box::pin(async move {
                        let path = args
                            .get("path")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Edit("hashline_edit requires 'path'".into()))?;
                        let edits_val = args
                            .get("edits")
                            .ok_or_else(|| ArahError::Edit("hashline_edit requires 'edits'".into()))?;
                        let ops: Vec<HashlineEditOp> = serde_json::from_value(edits_val.clone())?;
                        let out = ed
                            .lock()
                            .map_err(|_| ArahError::Edit("editor lock poisoned".into()))?
                            .apply_edits(path, &ops, enforce_seen)?;
                        Ok(serde_json::to_value(out)?)
                    })
                }),
            )?;
        }

        // 3b. write_file (atomic workspace-contained creation/overwrite populating seen_lines)
        {
            let ed = Arc::clone(&svc.editor);
            pipe.register_tool(
                ToolSpec {
                    name: "write_file".into(),
                    description: "Create or atomically overwrite a workspace-contained file and record its Hashline anchors.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "content": { "type": "string" },
                            "create_parents": { "type": "boolean" }
                        },
                        "required": ["path", "content"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let ed = Arc::clone(&ed);
                    Box::pin(async move {
                        let path = args
                            .get("path")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Edit("write_file requires 'path'".into()))?;
                        let content = args
                            .get("content")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Edit("write_file requires 'content'".into()))?;
                        let create_parents = args
                            .get("create_parents")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let out = ed
                            .lock()
                            .map_err(|_| ArahError::Edit("editor lock poisoned".into()))?
                            .write_file_atomic(path, content, create_parents)?;
                        Ok(serde_json::to_value(out)?)
                    })
                }),
            )?;
        }

        // 3c. batch_read (concurrency-safe multi-file Hashline read in 1 tool turn)
        {
            let ed = Arc::clone(&svc.editor);
            pipe.register_tool(
                ToolSpec {
                    name: "batch_read".into(),
                    description: "Read multiple workspace files with [N#TAG] Hashline anchors in a single concurrency-safe turn.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "requests": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "path": { "type": "string" },
                                        "start_line": { "type": "integer" },
                                        "end_line": { "type": "integer" }
                                    },
                                    "required": ["path"]
                                }
                            }
                        },
                        "required": ["requests"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let ed = Arc::clone(&ed);
                    Box::pin(async move {
                        let reqs = args
                            .get("requests")
                            .and_then(Value::as_array)
                            .ok_or_else(|| ArahError::Edit("batch_read requires 'requests' array".into()))?;
                        let mut guard = ed
                            .lock()
                            .map_err(|_| ArahError::Edit("editor lock poisoned".into()))?;
                        let mut results = Vec::with_capacity(reqs.len());
                        for item in reqs {
                            let path = item
                                .get("path")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let s = item
                                .get("start_line")
                                .and_then(Value::as_u64)
                                .and_then(|v| usize::try_from(v).ok());
                            let e = item
                                .get("end_line")
                                .and_then(Value::as_u64)
                                .and_then(|v| usize::try_from(v).ok());
                            match guard.read_tagged(path, s, e) {
                                Ok(tagged) => results.push(json!({"path": path, "ok": true, "tagged": tagged})),
                                Err(err) => results.push(json!({"path": path, "ok": false, "error": err.to_string()})),
                            }
                        }
                        Ok(json!({ "files": results }))
                    })
                }),
            )?;
        }

        // 3d. grep_search (native Rust concurrency-safe regex search returning Hashline-ready [N#TAG] hits)
        {
            let ws = svc.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "grep_search".into(),
                    description: "Fast native Rust concurrency-safe regex search across workspace files returning Hashline-tagged [line#TAG] matches.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string" },
                            "subdir": { "type": "string" },
                            "extension": { "type": "string" },
                            "max_matches": { "type": "integer" }
                        },
                        "required": ["pattern"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let ws = ws.clone();
                    Box::pin(async move {
                        let pat = args
                            .get("pattern")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("grep_search requires 'pattern'".into()))?;
                        let re = Regex::new(pat)
                            .map_err(|e| ArahError::Runtime(format!("invalid regex '{pat}': {e}")))?;
                        let ext_filter = args
                            .get("extension")
                            .and_then(Value::as_str)
                            .map(|s| s.trim_start_matches('.').to_ascii_lowercase());
                        let max_matches = args
                            .get("max_matches")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok())
                            .unwrap_or(100)
                            .clamp(1, 500);
                        let search_root = match args.get("subdir").and_then(Value::as_str) {
                            Some(sub) if !sub.trim().is_empty() => {
                                let cand = fs::canonicalize(ws.join(sub))?;
                                if !cand.starts_with(&ws) {
                                    return Err(ArahError::Security("grep_search subdir escapes workspace".into()));
                                }
                                cand
                            }
                            _ => ws.clone(),
                        };

                        let mut matches = Vec::new();
                        let mut truncated = false;
                        walk_workspace_files(&search_root, &mut |path| {
                            if matches.len() >= max_matches {
                                truncated = true;
                                return;
                            }
                            if let Some(ref ext) = ext_filter {
                                let actual = path
                                    .extension()
                                    .and_then(|s| s.to_str())
                                    .map(str::to_ascii_lowercase);
                                if actual.as_deref() != Some(ext.as_str()) {
                                    return;
                                }
                            }
                            let Ok(meta) = fs::metadata(path) else {
                                return;
                            };
                            if meta.len() > 2 * 1024 * 1024 {
                                return;
                            }
                            let Ok(text) = fs::read_to_string(path) else {
                                return;
                            };
                            let rel = path
                                .strip_prefix(&ws)
                                .unwrap_or(path)
                                .display()
                                .to_string();
                            for (idx, line) in text.lines().enumerate() {
                                if re.is_match(line) {
                                    let lineno = idx + 1;
                                    let tag = compute_line_tag(line);
                                    matches.push(json!({
                                        "path": rel,
                                        "line": lineno,
                                        "tag": tag,
                                        "anchor": format!("[{lineno}#{tag}]"),
                                        "text": line,
                                    }));
                                    if matches.len() >= max_matches {
                                        truncated = true;
                                        break;
                                    }
                                }
                            }
                        });
                        Ok(json!({
                            "pattern": pat,
                            "count": matches.len(),
                            "truncated": truncated,
                            "matches": matches,
                        }))
                    })
                }),
            )?;
        }

        // 3e. glob_find (native Rust concurrency-safe file finder skipping build/vcs dirs)
        {
            let ws = svc.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "glob_find".into(),
                    description: "Find files in the workspace matching a glob pattern (e.g. '*.rs', 'src/**/*.py') without shell overhead.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string" },
                            "max_results": { "type": "integer" }
                        },
                        "required": ["pattern"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let ws = ws.clone();
                    Box::pin(async move {
                        let pat = args
                            .get("pattern")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("glob_find requires 'pattern'".into()))?;
                        let re = glob_to_regex(pat)?;
                        let max_results = args
                            .get("max_results")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok())
                            .unwrap_or(200)
                            .clamp(1, 1000);
                        let mut paths = Vec::new();
                        let mut truncated = false;
                        walk_workspace_files(&ws, &mut |path| {
                            if paths.len() >= max_results {
                                truncated = true;
                                return;
                            }
                            let rel = path
                                .strip_prefix(&ws)
                                .unwrap_or(path)
                                .to_string_lossy()
                                .replace('\\', "/");
                            let name = path
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_default();
                            if re.is_match(&rel) || (!pat.contains('/') && re.is_match(&name)) {
                                paths.push(rel);
                            }
                        });
                        paths.sort();
                        Ok(json!({
                            "pattern": pat,
                            "count": paths.len(),
                            "truncated": truncated,
                            "paths": paths,
                        }))
                    })
                }),
            )?;
        }

        // 4. python_repl
        {
            let workers = Arc::clone(&svc.workers);
            pipe.register_tool(
                ToolSpec {
                    name: "python_repl".into(),
                    description: "Execute persistent Python code in an isolated NDJSON v3 worker.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "code": { "type": "string" },
                            "kernel": { "type": "string", "description": "Named kernel pool slot (default: 'default')" },
                            "timeout_s": { "type": "number" }
                        },
                        "required": ["code"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let workers = Arc::clone(&workers);
                    Box::pin(async move {
                        let code = args
                            .get("code")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("python_repl requires 'code'".into()))?;
                        let name = args
                            .get("kernel")
                            .and_then(Value::as_str)
                            .unwrap_or("default");
                        let timeout_s = args
                            .get("timeout_s")
                            .and_then(Value::as_f64)
                            .unwrap_or(30.0);
                        let k = workers.get_or_spawn(name, None, BTreeMap::new()).await?;
                        let res = k.exec(code, timeout_s).await?;
                        Ok(serde_json::to_value(res)?)
                    })
                }),
            )?;
        }

        // 5. shell_run
        {
            let ws = svc.workspace.clone();
            let allow_shell = config.security.allow_shell_tool;
            let blocked = config.security.blocked_shell_patterns.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "shell_run".into(),
                    description: "Execute a local shell command with timeout and automatic subprocess cleanup.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "command": { "type": "string" },
                            "timeout_s": { "type": "number" }
                        },
                        "required": ["command"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let ws = ws.clone();
                    let blocked = blocked.clone();
                    Box::pin(async move {
                        if !allow_shell {
                            return Err(ArahError::Security(
                                "shell_run disabled by security.allow_shell_tool=false".into(),
                            ));
                        }
                        let cmd = args
                            .get("command")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("shell_run requires 'command'".into()))?;
                        for pat in &blocked {
                            if !pat.is_empty() && cmd.contains(pat) {
                                return Err(ArahError::Security(format!(
                                    "shell command matched blocked pattern '{pat}'"
                                )));
                            }
                        }
                        let timeout_s = args
                            .get("timeout_s")
                            .and_then(Value::as_f64)
                            .unwrap_or(60.0);
                        let out = LocalComputeDriver.run_command(cmd, &ws, timeout_s).await?;
                        Ok(serde_json::to_value(out)?)
                    })
                }),
            )?;
        }

        // 6. tape_drop
        {
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "tape_drop".into(),
                    description: "Store a value onto the OneProducer TapeStore with non-Markov Drop != Discard protection.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "uid": { "type": "string" },
                            "producer_id": { "type": "string" },
                            "chain_id": { "type": "string" },
                            "value_type": { "type": "string" },
                            "value": {}
                        },
                        "required": ["value"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let tape = Arc::clone(&tape);
                    Box::pin(async move {
                        let uid = args
                            .get("uid")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        let producer = args
                            .get("producer_id")
                            .and_then(Value::as_str)
                            .unwrap_or("agent");
                        let chain = args
                            .get("chain_id")
                            .and_then(Value::as_str)
                            .unwrap_or("core.exec");
                        let vtype = args
                            .get("value_type")
                            .and_then(Value::as_str)
                            .unwrap_or("JSON");
                        let val = args.get("value").cloned().unwrap_or(Value::Null);
                        let mut store = tape
                            .write()
                            .map_err(|_| ArahError::Tape("tape lock poisoned".into()))?;
                        let entry = store.put_value(uid, producer, chain, vtype, val, true)?;
                        let dropped = store.drop_slot(&entry.uid)?;
                        Ok(serde_json::to_value(dropped)?)
                    })
                }),
            )?;
        }

        // 7. tape_verify_graph
        pipe.register_tool(
            ToolSpec {
                name: "tape_verify_graph".into(),
                description: "Structurally verify a multi-chain TapeGraphIR (Tarjan SCC, Kahn acyclicity, CopyDiscard, BroadcastDeterminism, cut vs glue digests).".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "graph": { "type": "object" } },
                    "required": ["graph"]
                }),
                concurrency_safe: true,
                owner_plugin: "core".into(),
            },
            Arc::new(|args| {
                Box::pin(async move {
                    let gval = args
                        .get("graph")
                        .ok_or_else(|| ArahError::Tape("tape_verify_graph requires 'graph'".into()))?;
                    let ir: TapeGraphIR = serde_json::from_value(gval.clone())?;
                    let receipt = verify_tape_graph(&ir);
                    Ok(serde_json::to_value(receipt)?)
                })
            }),
        )?;

        // 7b. tape_execute_graph (verified wave-parallel TapeExecutor with deterministic memoization + optional Lean 4 promotion)
        {
            let tape = Arc::clone(&svc.tape);
            let pipe_exec = Arc::clone(&svc.pipeline);
            let executor = Arc::new(TapeExecutor::new(tape));
            pipe.register_tool(
                ToolSpec {
                    name: "tape_execute_graph".into(),
                    description: "Verify and execute a multi-chain TapeGraphIR in concurrent Kahn waves with deterministic caching, TapeStore persistence, and optional Lean 4 formal promotion.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "graph": { "type": "object" },
                            "node_args": { "type": "object", "description": "Optional map of node_id -> tool arguments" },
                            "lean_source": { "type": "string" },
                            "theorem_name": { "type": "string" }
                        },
                        "required": ["graph"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let executor = Arc::clone(&executor);
                    let pipe_exec = Arc::clone(&pipe_exec);
                    Box::pin(async move {
                        struct PipelineNodeRunner {
                            pipe: Arc<ToolExecutionPipeline>,
                            node_args: BTreeMap<String, Value>,
                        }
                        #[async_trait]
                        impl TapeNodeRunner for PipelineNodeRunner {
                            fn node_cache_salt(&self, node: &NodeSpec) -> Option<Value> {
                                self.node_args.get(&node.node_id).cloned()
                            }

                            async fn run_node(
                                &self,
                                node: &NodeSpec,
                                grabbed_inputs: BTreeMap<String, Value>,
                            ) -> Result<BTreeMap<String, Value>> {
                                let snap = self.pipe.snapshot();
                                let value = if snap.has_tool(&node.op_name) {
                                    let mut call_args = self
                                        .node_args
                                        .get(&node.node_id)
                                        .cloned()
                                        .unwrap_or_else(|| json!({}));
                                    if let Some(obj) = call_args.as_object_mut()
                                        && !grabbed_inputs.is_empty()
                                    {
                                        obj.entry("_grabbed_inputs".to_string()).or_insert_with(
                                            || serde_json::to_value(&grabbed_inputs).unwrap_or(Value::Null),
                                        );
                                    }
                                    let res = self
                                        .pipe
                                        .execute_one(
                                            &snap,
                                            ToolCallRequest {
                                                call_id: format!("tape_{}", node.node_id),
                                                name: node.op_name.clone(),
                                                arguments: call_args,
                                            },
                                        )
                                        .await;
                                    if !res.ok {
                                        return Err(ArahError::Tape(format!(
                                            "TapeExecutor node '{}' (op '{}') failed: {}",
                                            node.node_id,
                                            node.op_name,
                                            res.error.unwrap_or_else(|| "unknown error".into())
                                        )));
                                    }
                                    res.output
                                } else {
                                    json!({
                                        "node_id": node.node_id,
                                        "op_name": node.op_name,
                                        "inputs": grabbed_inputs,
                                        "args": self.node_args.get(&node.node_id).cloned().unwrap_or(Value::Null),
                                    })
                                };

                                let mut out = BTreeMap::new();
                                for sid in &node.outputs {
                                    out.insert(sid.clone(), value.clone());
                                }
                                if out.is_empty() {
                                    out.insert(node.node_id.clone(), value);
                                }
                                Ok(out)
                            }
                        }

                        let gval = args
                            .get("graph")
                            .ok_or_else(|| ArahError::Tape("tape_execute_graph requires 'graph'".into()))?;
                        let ir: TapeGraphIR = serde_json::from_value(gval.clone())?;
                        let node_args: BTreeMap<String, Value> = args
                            .get("node_args")
                            .and_then(Value::as_object)
                            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                            .unwrap_or_default();
                        let lean_pair = match (
                            args.get("lean_source").and_then(Value::as_str),
                            args.get("theorem_name").and_then(Value::as_str),
                        ) {
                            (Some(src), Some(thm)) => Some((src, thm)),
                            _ => None,
                        };
                        let runner = Arc::new(PipelineNodeRunner {
                            pipe: pipe_exec,
                            node_args,
                        });
                        let report = executor.execute(&ir, runner, lean_pair).await?;
                        Ok(serde_json::to_value(report)?)
                    })
                }),
            )?;
        }

        // 8. watchdog_status
        {
            let wd_cfg = config.watchdog.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "watchdog_status".into(),
                    description: "Sample host CPU/RAM/GPU telemetry and evaluate Watchdog politeness & stall checks.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "gpu_job_active": { "type": "boolean" } }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let wd_cfg = wd_cfg.clone();
                    Box::pin(async move {
                        let gpu_active = args
                            .get("gpu_job_active")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let snap = ComputeWatchdog::sample_host();
                        let mut wd = ComputeWatchdog::new(wd_cfg);
                        let verdict = wd.evaluate(&snap, gpu_active);
                        Ok(json!({ "snapshot": snap, "verdict": verdict }))
                    })
                }),
            )?;
        }

        // 9. continual_refine (supports async timeout-bounded `verifier_command` honoring shell security policy)
        {
            let cont = Arc::clone(&svc.continual);
            let ws = svc.workspace.clone();
            let allow_shell = config.security.allow_shell_tool;
            let blocked_pats = config.security.blocked_shell_patterns.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "continual_refine".into(),
                    description: "Commit a verifier-gated continual harness /refine rule (optionally backed by an async timeout-bounded shell verifier_command) with atomic rollback history.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "key": { "type": "string" },
                            "value": { "type": "string" },
                            "kind": { "type": "string", "description": "prompt | memory | skill | subagent" },
                            "scope": { "type": "string", "description": "local | global" },
                            "verifier_command": { "type": "string", "description": "Shell command that must exit 0 to authorize commit" },
                            "verifier_passed": { "type": "boolean" },
                            "verifier_note": { "type": "string" }
                        },
                        "required": ["key", "value"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let cont = Arc::clone(&cont);
                    let ws = ws.clone();
                    let blocked_pats = blocked_pats.clone();
                    Box::pin(async move {
                        let key = args
                            .get("key")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("continual_refine requires 'key'".into()))?;
                        let value = args
                            .get("value")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("continual_refine requires 'value'".into()))?;
                        let kind = match args.get("kind").and_then(Value::as_str).unwrap_or("prompt") {
                            "memory" => EntryKind::Memory,
                            "skill" => EntryKind::Skill,
                            "subagent" => EntryKind::Subagent,
                            _ => EntryKind::Prompt,
                        };
                        let scope = match args.get("scope").and_then(Value::as_str).unwrap_or("local") {
                            "global" => EntryScope::Global,
                            _ => EntryScope::Local,
                        };
                        if let Some(cmd) = args
                            .get("verifier_command")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            if !allow_shell {
                                return Err(ArahError::Security(
                                    "continual_refine verifier_command blocked: security.allow_shell_tool=false".into(),
                                ));
                            }
                            for pat in &blocked_pats {
                                if !pat.is_empty() && cmd.contains(pat) {
                                    return Err(ArahError::Security(format!(
                                        "continual_refine verifier_command matched blocked pattern '{pat}'"
                                    )));
                                }
                            }
                            // Run async & env-scrubbed OUTSIDE the ContinualHarness RwLock!
                            let out = LocalComputeDriver.run_command(cmd, &ws, 60.0).await?;
                            let passed = !out.timed_out && out.exit_code == 0;
                            let note = format!("cmd `{cmd}` exit={}", out.exit_code);
                            let rev = cont
                                .write()
                                .map_err(|_| ArahError::Runtime("continual lock poisoned".into()))?
                                .refine_typed(key, value, kind, scope, passed, note)?;
                            return Ok(json!({
                                "revision": rev,
                                "verifier_output": format!("{}{}", out.stdout, out.stderr),
                            }));
                        }
                        let passed = args
                            .get("verifier_passed")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let note = args
                            .get("verifier_note")
                            .and_then(Value::as_str)
                            .unwrap_or("verifier");
                        let rev = cont
                            .write()
                            .map_err(|_| ArahError::Runtime("continual lock poisoned".into()))?
                            .refine_typed(key, value, kind, scope, passed, note)?;
                        Ok(serde_json::to_value(rev)?)
                    })
                }),
            )?;
        }

        // 10. fleet_create_task
        {
            let dag = Arc::clone(&svc.dag);
            pipe.register_tool(
                ToolSpec {
                    name: "fleet_create_task".into(),
                    description: "Create a task node in the SQLite WAL OrchestrationDAG.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "run_id": { "type": "string" },
                            "title": { "type": "string" },
                            "agent_id": { "type": "string" },
                            "depends_on": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["run_id", "title"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let dag = Arc::clone(&dag);
                    Box::pin(async move {
                        let run_id =
                            args.get("run_id").and_then(Value::as_str).ok_or_else(|| {
                                ArahError::Orchestration(
                                    "fleet_create_task requires 'run_id'".into(),
                                )
                            })?;
                        let title = args.get("title").and_then(Value::as_str).ok_or_else(|| {
                            ArahError::Orchestration("fleet_create_task requires 'title'".into())
                        })?;
                        let agent_id = args
                            .get("agent_id")
                            .and_then(Value::as_str)
                            .unwrap_or("arah-agent");
                        let deps: Vec<String> = args
                            .get("depends_on")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(ToString::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let task = dag.create_task(run_id, None, title, agent_id, &deps)?;
                        Ok(serde_json::to_value(task)?)
                    })
                }),
            )?;
        }

        // 11. subagent_spawn / subagent_list / subagent_collect / subagent_cancel
        {
            let subs = Arc::clone(&svc.subagents);
            let prov_cfg = config.provider.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "subagent_spawn".into(),
                    description: "Spawn a bounded-depth parallel child subagent with its own isolated session and shared TapeStore.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "role": { "type": "string" },
                            "prompt": { "type": "string" },
                            "goal": { "type": "string" },
                            "parent_depth": { "type": "integer" }
                        },
                        "required": ["role", "prompt"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let subs = Arc::clone(&subs);
                    let prov_cfg = prov_cfg.clone();
                    Box::pin(async move {
                        let role = args
                            .get("role")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("subagent_spawn requires 'role'".into()))?;
                        let prompt = args
                            .get("prompt")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("subagent_spawn requires 'prompt'".into()))?;
                        let goal = args
                            .get("goal")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        let depth = args
                            .get("parent_depth")
                            .and_then(Value::as_u64)
                            .and_then(|d| usize::try_from(d).ok())
                            .unwrap_or(0)
                            .max(arah_core::current_subagent_depth());
                        let provider = build_provider(&prov_cfg, None)?;
                        let sum = subs.spawn(role, prompt, goal, depth, provider).await?;
                        Ok(serde_json::to_value(sum)?)
                    })
                }),
            )?;
        }
        {
            let subs = Arc::clone(&svc.subagents);
            pipe.register_tool(
                ToolSpec {
                    name: "subagent_list".into(),
                    description: "List active and finished subagents and drain coalesced inbox notifications.".into(),
                    parameters: json!({ "type": "object", "properties": { "drain_inbox": { "type": "boolean" } } }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let subs = Arc::clone(&subs);
                    Box::pin(async move {
                        let drain = args
                            .get("drain_inbox")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let list = subs.list().await;
                        let inbox = if drain {
                            subs.drain_coalesced_inbox().await
                        } else {
                            None
                        };
                        Ok(json!({ "subagents": list, "inbox": inbox }))
                    })
                }),
            )?;
        }
        {
            let subs = Arc::clone(&svc.subagents);
            pipe.register_tool(
                ToolSpec {
                    name: "subagent_collect".into(),
                    description: "Await completion of a spawned subagent and return its summary."
                        .into(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "subagent_id": { "type": "string" } },
                        "required": ["subagent_id"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let subs = Arc::clone(&subs);
                    Box::pin(async move {
                        let id =
                            args.get("subagent_id")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    ArahError::Runtime(
                                        "subagent_collect requires 'subagent_id'".into(),
                                    )
                                })?;
                        let sum = subs.collect(id).await?;
                        Ok(serde_json::to_value(sum)?)
                    })
                }),
            )?;
        }
        {
            let subs = Arc::clone(&svc.subagents);
            pipe.register_tool(
                ToolSpec {
                    name: "subagent_cancel".into(),
                    description: "Cancel a running subagent cleanly.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "subagent_id": { "type": "string" } },
                        "required": ["subagent_id"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let subs = Arc::clone(&subs);
                    Box::pin(async move {
                        let id =
                            args.get("subagent_id")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    ArahError::Runtime(
                                        "subagent_cancel requires 'subagent_id'".into(),
                                    )
                                })?;
                        let sum = subs.cancel(id).await?;
                        Ok(serde_json::to_value(sum)?)
                    })
                }),
            )?;
        }

        // Core TTSR rule catching guessed metrics like `0.628?`
        if let Ok(mut ttsr) = svc.ttsr.write() {
            let _ = ttsr.register_rule(TtsrRuleSpec {
                id: "core.no_guessed_metrics".into(),
                pattern: r"\b0\.\d{2,}\?".into(),
                reminder: "Do not guess numerical metrics (e.g. '0.628?'). Execute a verifier/oracle and report measured receipts.".into(),
                severity: TtsrSeverity::Interrupt,
                max_triggers_per_session: 3,
                owner_plugin: "core".into(),
            });
        }

        ctx.provide("core.builtins", Arc::new(true))?;

        let pipe_clean = Arc::clone(&svc.pipeline);
        let ttsr_clean = Arc::clone(&svc.ttsr);
        ctx.on_dispose(Arc::new(move || {
            let pipe_clean = Arc::clone(&pipe_clean);
            let ttsr_clean = Arc::clone(&ttsr_clean);
            Box::pin(async move {
                pipe_clean.unregister_owner("core");
                if let Ok(mut t) = ttsr_clean.write() {
                    t.unregister_owner("core");
                }
                Ok(())
            })
        }))?;
        Ok(())
    }
}

fn walk_workspace_files(dir: &Path, cb: &mut dyn FnMut(&Path)) {
    let mut visited = 0usize;
    walk_workspace_files_bounded(dir, 0, &mut visited, cb);
}

fn walk_workspace_files_bounded(
    dir: &Path,
    depth: usize,
    visited: &mut usize,
    cb: &mut dyn FnMut(&Path),
) {
    if depth > 32 || *visited >= 50_000 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if *visited >= 50_000 {
            return;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        // Never follow symlinks: prevents infinite directory loops and workspace escapes!
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            ".git" | ".venv" | "venv" | "target" | "node_modules" | "__pycache__" | ".arah-agent"
        ) {
            continue;
        }
        if ft.is_dir() {
            walk_workspace_files_bounded(&path, depth + 1, visited, cb);
        } else if ft.is_file() {
            *visited += 1;
            cb(&path);
        }
    }
}

fn glob_to_regex(glob: &str) -> Result<Regex> {
    let mut rx = String::from("^");
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    rx.push_str(".*");
                    i += 2;
                    if i < chars.len() && chars[i] == '/' {
                        rx.push_str("/?");
                        i += 1;
                    }
                    continue;
                }
                rx.push_str("[^/]*");
            }
            '?' => rx.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
                rx.push('\\');
                rx.push(chars[i]);
            }
            c => rx.push(c),
        }
        i += 1;
    }
    rx.push('$');
    Regex::new(&rx).map_err(|e| ArahError::Runtime(format!("invalid glob '{glob}': {e}")))
}
