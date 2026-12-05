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
    ContinualHarness, EntryKind, EntryScope, GoalCriterion, GoalRecord, GoalStatus, GoalStore,
    GuardVerdict, HashlineEditOp, HashlineEditor, InternalVFS, LlmProvider, SubagentState,
    SubagentSupervisor, SwarmCoordinator, SwarmEntryKind, SwarmWorkerRole, ToolExecutionPipeline,
    ToolSpec, TtsrEngine, TtsrRuleSpec, TtsrSeverity, build_provider, compute_line_tag,
    current_swarm_actor, current_workspace_override, make_swarm_protocol_guard,
    status_snapshot_to_json,
};
use arah_kernel::{KernelContext, Plugin};
use arah_runtime::{
    ComputeDriver, ComputeWatchdog, LocalComputeDriver, MultiVenvKernelPool, OrchestrationDAG,
    WorkerKernel, default_python_executable, swarm_worktree::canonicalize_within_root,
};
use arah_tape::{
    NodeSpec, TapeExecutor, TapeGraphIR, TapeNodeRunner, TapeStore, verify_tape_graph,
};
use arah_types::{
    ArahError, ChainDeclaration, DeterminismClass, PluginManifest, Result, ToolCallRequest,
    Variance,
};

/// Live provider factory closure allowing child subagents to pick up runtime `/login` / `/model` / BYOS changes.
pub type ProviderFactory = Arc<dyn Fn() -> Result<Arc<dyn LlmProvider>> + Send + Sync>;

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
    pub goal_store: Arc<RwLock<GoalStore>>,
    pub provider_factory: Option<ProviderFactory>,
    pub default_python_override: Option<PathBuf>,
    pub swarm: Option<Arc<SwarmCoordinator>>,
}

fn effective_workspace(svc: &CoreServices) -> PathBuf {
    current_workspace_override().unwrap_or_else(|| svc.workspace.clone())
}

fn resolve_candidate_against(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

fn validate_path_for_active_actor(svc: &CoreServices, raw_path: &str) -> Result<()> {
    if let Some(actor_ctx) = current_swarm_actor() {
        let base = effective_workspace(svc);
        let cand = resolve_candidate_against(&base, raw_path);
        let _ = canonicalize_within_root(&actor_ctx.worktree_root, &cand)?;
    }
    Ok(())
}

fn evaluate_extra_worktree_guard(svc: &CoreServices, req: &ToolCallRequest) -> GuardVerdict {
    let Some(actor_ctx) = current_swarm_actor() else {
        return GuardVerdict::Allow;
    };
    let base = effective_workspace(svc);
    match req.name.as_str() {
        "shell_run" => {
            if let Some(raw_cwd) = req
                .arguments
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let cand = resolve_candidate_against(&base, raw_cwd);
                if let Err(err) = canonicalize_within_root(&actor_ctx.worktree_root, &cand) {
                    return GuardVerdict::Block(format!(
                        "worktree containment denied for worker '{}' on shell_run cwd '{raw_cwd}': {err}",
                        actor_ctx.actor
                    ));
                }
            }
        }
        "grep_search" | "glob_find" => {
            for key in ["subdir", "path"] {
                if let Some(raw_sub) = req
                    .arguments
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let cand = resolve_candidate_against(&base, raw_sub);
                    if let Err(err) = canonicalize_within_root(&actor_ctx.worktree_root, &cand) {
                        return GuardVerdict::Block(format!(
                            "worktree containment denied for worker '{}' on {} {key} '{raw_sub}': {err}",
                            actor_ctx.actor, req.name
                        ));
                    }
                }
            }
        }
        "batch_read" => {
            if let Some(reqs) = req.arguments.get("requests").and_then(Value::as_array) {
                for item in reqs {
                    if let Some(raw_path) = item
                        .get("path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let cand = resolve_candidate_against(&base, raw_path);
                        if let Err(err) = canonicalize_within_root(&actor_ctx.worktree_root, &cand)
                        {
                            return GuardVerdict::Block(format!(
                                "worktree containment denied for worker '{}' on batch_read path '{raw_path}': {err}",
                                actor_ctx.actor
                            ));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    GuardVerdict::Allow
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
        let worktree_kernels: Arc<
            tokio::sync::Mutex<BTreeMap<(PathBuf, String), Arc<WorkerKernel>>>,
        > = Arc::new(tokio::sync::Mutex::new(BTreeMap::new()));

        // Monotonic swarm.protocol_guard: enforces role isolation, read-only verifier/explorer
        // immutability, symlink-aware worktree path containment, and SQLite exclusive file leases
        // across every tool call (including tool_invoke).
        if let Some(swarm) = &svc.swarm
            && !pipe
                .guard_ids()
                .iter()
                .any(|id| id == "swarm.protocol_guard")
        {
            let inner_guard = make_swarm_protocol_guard(Arc::clone(swarm.dag()));
            let svc_guard = Arc::clone(&svc);
            pipe.add_monotonic_guard(
                "swarm.protocol_guard",
                Arc::new(move |req| {
                    let inner_fut = inner_guard(req);
                    let extra = evaluate_extra_worktree_guard(&svc_guard, req);
                    Box::pin(async move {
                        let base_verdict = inner_fut.await?;
                        if matches!(base_verdict, GuardVerdict::Block(_)) {
                            return Ok(base_verdict);
                        }
                        Ok(extra)
                    })
                }),
            )?;
        }

        // 1. vfs_read (supports line/byte slicing capped strictly below 128 KiB spill threshold!)
        {
            let vfs = Arc::clone(&svc.vfs);
            pipe.register_tool(
                ToolSpec {
                    name: "vfs_read".into(),
                    description: "Read a URI from the Internal VFS (file://, tape://, session://, arah://, demotic://) with optional line/byte range slicing.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "uri": { "type": "string", "description": "Internal URI to read" },
                            "start_line": { "type": "integer", "description": "Optional 1-based start line" },
                            "end_line": { "type": "integer", "description": "Optional 1-based inclusive end line" },
                            "offset_bytes": { "type": "integer", "description": "Optional 0-based byte offset for large blobs" },
                            "max_bytes": { "type": "integer", "description": "Maximum bytes to return (default 20000, max 48000)" }
                        },
                        "required": ["uri"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let vfs = Arc::clone(&vfs);
                    Box::pin(async move {
                        const DEFAULT_VFS_READ_BYTES: usize = 20_000;
                        const MAX_VFS_READ_BYTES: usize = 48_000;
                        let uri = args
                            .get("uri")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("vfs_read requires string 'uri'".into()))?;
                        let full = vfs.read(uri).await?;
                        let total_bytes = full.len();
                        let start_line = args
                            .get("start_line")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok());
                        let end_line = args
                            .get("end_line")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok());
                        let offset_bytes = args
                            .get("offset_bytes")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok());
                        let max_bytes = args
                            .get("max_bytes")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok())
                            .map(|n| n.clamp(256, MAX_VFS_READ_BYTES));

                        if start_line.is_some() || end_line.is_some() {
                            let lines: Vec<&str> = full.lines().collect();
                            let total_lines = lines.len();
                            let s = start_line.unwrap_or(1).max(1);
                            let requested_end = end_line.unwrap_or(total_lines).min(total_lines);
                            let cap = max_bytes.unwrap_or(DEFAULT_VFS_READ_BYTES);
                            let mut slice = String::new();
                            let mut actual_end_line = 0usize;
                            let mut hit_cap = false;

                            if s <= requested_end && s <= total_lines {
                                for (offset, line) in lines[(s - 1)..requested_end].iter().enumerate() {
                                    let lineno = s + offset;
                                    let sep_len = usize::from(!slice.is_empty());
                                    if !slice.is_empty() && slice.len() + sep_len + line.len() > cap {
                                        hit_cap = true;
                                        break;
                                    }
                                    if slice.is_empty() && line.len() > cap {
                                        let mut cut = cap;
                                        while cut > 0 && !line.is_char_boundary(cut) {
                                            cut -= 1;
                                        }
                                        slice.push_str(&line[..cut]);
                                        actual_end_line = lineno;
                                        hit_cap = true;
                                        break;
                                    }
                                    if !slice.is_empty() {
                                        slice.push('\n');
                                    }
                                    slice.push_str(line);
                                    actual_end_line = lineno;
                                }
                            }
                            let has_more_lines =
                                s <= total_lines && actual_end_line > 0 && actual_end_line < total_lines;
                            let truncated = hit_cap || has_more_lines;
                            let next_start_line = if has_more_lines {
                                Some(actual_end_line + 1)
                            } else {
                                None
                            };
                            return Ok(json!({
                                "uri": uri,
                                "content": slice,
                                "start_line": s,
                                "end_line": actual_end_line,
                                "total_lines": total_lines,
                                "total_bytes": total_bytes,
                                "truncated": truncated,
                                "next_start_line": next_start_line,
                            }));
                        }

                        if offset_bytes.is_some()
                            || max_bytes.is_some()
                            || total_bytes > DEFAULT_VFS_READ_BYTES
                        {
                            let off = offset_bytes.unwrap_or(0).min(total_bytes);
                            let mut start = off;
                            while start < total_bytes && !full.is_char_boundary(start) {
                                start += 1;
                            }
                            let cap = max_bytes.unwrap_or(DEFAULT_VFS_READ_BYTES);
                            let mut end = start.saturating_add(cap).min(total_bytes);
                            while end > start && !full.is_char_boundary(end) {
                                end -= 1;
                            }
                            let slice = &full[start..end];
                            let truncated = end < total_bytes;
                            return Ok(json!({
                                "uri": uri,
                                "content": slice,
                                "offset_bytes": start,
                                "returned_bytes": slice.len(),
                                "total_bytes": total_bytes,
                                "truncated": truncated,
                                "next_offset_bytes": if truncated { Some(end) } else { None },
                            }));
                        }

                        Ok(json!({ "uri": uri, "content": full }))
                    })
                }),
            )?;
        }

        // 2. hashline_read
        {
            let svc_ref = Arc::clone(&svc);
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
                    let svc_ref = Arc::clone(&svc_ref);
                    let ed = Arc::clone(&ed);
                    Box::pin(async move {
                        let path = args.get("path").and_then(Value::as_str).ok_or_else(|| {
                            ArahError::Edit("hashline_read requires 'path'".into())
                        })?;
                        validate_path_for_active_actor(&svc_ref, path)?;
                        let s = args
                            .get("start_line")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok());
                        let e = args
                            .get("end_line")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok());
                        let mut guard = ed
                            .lock()
                            .map_err(|_| ArahError::Edit("editor lock poisoned".into()))?;
                        let tagged = guard.read_tagged(path, s, e)?;
                        let file_tag = guard.seen_file_tag(path);
                        let eff_ws = effective_workspace(&svc_ref);
                        let display_path = Path::new(path)
                            .strip_prefix(&eff_ws)
                            .map(|p| p.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_else(|_| path.to_string());
                        Ok(json!({ "path": display_path, "tagged": tagged, "file_tag": file_tag }))
                    })
                }),
            )?;
        }

        // 3. hashline_edit
        {
            let svc_ref = Arc::clone(&svc);
            let ed = Arc::clone(&svc.editor);
            let enforce_seen = config.security.enforce_seen_lines_on_edit;
            pipe.register_tool(
                ToolSpec {
                    name: "hashline_edit".into(),
                    description: "Apply stale-anchor-verified Hashline edits atomically and return unified diff, updated file_tag, and updated_anchors for follow-up edits without re-reading.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Workspace-relative file path" },
                            "file_tag": { "type": "string", "description": "Optional 4-hex whole-file tag from hashline_read, write_file, or a prior hashline_edit (verifies the file unchanged and allows omitting per-line start_tag)" },
                            "edits": {
                                "type": "array",
                                "description": "Non-overlapping line-range edits anchored by [N#TAG] tags from hashline_read/grep_search or top-level file_tag",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "start_line": { "type": "integer", "description": "1-based start line number" },
                                        "start_tag": { "type": "string", "description": "4-hex BLAKE2s tag for start_line (optional only when top-level file_tag verifies the file)" },
                                        "end_line": { "type": "integer", "description": "Optional 1-based inclusive end line (defaults to start_line)" },
                                        "end_tag": { "type": "string", "description": "Optional 4-hex tag for end_line" },
                                        "new_lines": {
                                            "type": "array",
                                            "items": { "type": "string" },
                                            "description": "Replacement lines (empty array deletes the span)"
                                        }
                                    },
                                    "required": ["start_line", "new_lines"]
                                }
                            }
                        },
                        "required": ["path", "edits"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let svc_ref = Arc::clone(&svc_ref);
                    let ed = Arc::clone(&ed);
                    Box::pin(async move {
                        let path = args
                            .get("path")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Edit("hashline_edit requires 'path'".into()))?;
                        validate_path_for_active_actor(&svc_ref, path)?;
                        let edits_val = args
                            .get("edits")
                            .ok_or_else(|| ArahError::Edit("hashline_edit requires 'edits'".into()))?;
                        let file_tag = args
                            .get("file_tag")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let ops: Vec<HashlineEditOp> = serde_json::from_value(edits_val.clone())?;
                        let out = ed
                            .lock()
                            .map_err(|_| ArahError::Edit("editor lock poisoned".into()))?
                            .apply_edits_with_file_tag(path, &ops, file_tag, enforce_seen)?;
                        Ok(serde_json::to_value(out)?)
                    })
                }),
            )?;
        }

        // 3b. write_file (atomic workspace-contained creation/overwrite populating seen_lines)
        {
            let svc_ref = Arc::clone(&svc);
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
                    let svc_ref = Arc::clone(&svc_ref);
                    let ed = Arc::clone(&ed);
                    Box::pin(async move {
                        let path = args
                            .get("path")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Edit("write_file requires 'path'".into()))?;
                        validate_path_for_active_actor(&svc_ref, path)?;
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
                        let hint = "Pass file_tag (or [N#TAG] from hashline_read) to hashline_edit without re-reading.";
                        if out.is_new_file {
                            Ok(json!({
                                "path": out.path,
                                "created": true,
                                "lines_before": out.lines_before,
                                "lines_after": out.lines_after,
                                "file_tag": out.file_tag,
                                "hint": hint,
                            }))
                        } else {
                            Ok(json!({
                                "path": out.path,
                                "created": false,
                                "lines_before": out.lines_before,
                                "lines_after": out.lines_after,
                                "diff": out.diff,
                                "file_tag": out.file_tag,
                                "hint": hint,
                            }))
                        }
                    })
                }),
            )?;
        }

        // 3c. batch_read (concurrency-safe multi-file Hashline read in 1 tool turn)
        {
            let svc_ref = Arc::clone(&svc);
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
                    let svc_ref = Arc::clone(&svc_ref);
                    let ed = Arc::clone(&ed);
                    Box::pin(async move {
                        let reqs = args
                            .get("requests")
                            .and_then(Value::as_array)
                            .ok_or_else(|| ArahError::Edit("batch_read requires 'requests' array".into()))?;
                        let eff_ws = effective_workspace(&svc_ref);
                        for item in reqs {
                            let path = item
                                .get("path")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if !path.trim().is_empty() {
                                validate_path_for_active_actor(&svc_ref, path)?;
                            }
                        }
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
                            let display_path = Path::new(path)
                                .strip_prefix(&eff_ws)
                                .map(|p| p.to_string_lossy().replace('\\', "/"))
                                .unwrap_or_else(|_| path.to_string());
                            match guard.read_tagged(path, s, e) {
                                Ok(tagged) => {
                                    let file_tag = guard.seen_file_tag(path);
                                    results.push(json!({"path": display_path, "ok": true, "tagged": tagged, "file_tag": file_tag}));
                                }
                                Err(err) => results.push(json!({"path": display_path, "ok": false, "error": err.to_string()})),
                            }
                        }
                        Ok(json!({ "files": results }))
                    })
                }),
            )?;
        }

        // 3d. grep_search (native Rust concurrency-safe regex search returning & recording Hashline-ready [N#TAG] hits)
        {
            let svc_ref = Arc::clone(&svc);
            let ed = Arc::clone(&svc.editor);
            pipe.register_tool(
                ToolSpec {
                    name: "grep_search".into(),
                    description: "Fast native Rust concurrency-safe regex search across workspace files returning Hashline-tagged [line#TAG] matches recorded as seen for immediate hashline_edit.".into(),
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
                    let svc_ref = Arc::clone(&svc_ref);
                    let ed = Arc::clone(&ed);
                    Box::pin(async move {
                        let pat = args
                            .get("pattern")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("grep_search requires 'pattern'".into()))?;
                        let re = Regex::new(pat)
                            .map_err(|e| ArahError::Runtime(format!("invalid regex '{pat}': {e}")))?;
                        let ext_filter = args
                            .get("extension")
                            .or_else(|| args.get("ext"))
                            .and_then(Value::as_str)
                            .map(|s| s.trim_start_matches('.').to_ascii_lowercase());
                        let max_matches = args
                            .get("max_matches")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok())
                            .unwrap_or(100)
                            .clamp(1, 500);
                        let ws_raw = effective_workspace(&svc_ref);
                        let ws = fs::canonicalize(&ws_raw).unwrap_or(ws_raw);
                        let actor_ctx = current_swarm_actor();
                        let raw_sub = args
                            .get("subdir")
                            .or_else(|| args.get("path"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let search_root = match raw_sub {
                            Some(sub) => {
                                let cand = resolve_candidate_against(&ws, sub);
                                let validated = if let Some(ref actor) = actor_ctx {
                                    canonicalize_within_root(&actor.worktree_root, &cand)?
                                } else {
                                    canonicalize_within_root(&ws, &cand)?
                                };
                                if !validated.exists() {
                                    return Err(ArahError::Runtime(format!(
                                        "grep_search subdir does not exist: '{sub}'"
                                    )));
                                }
                                validated
                            }
                            None => {
                                if let Some(ref actor) = actor_ctx {
                                    canonicalize_within_root(&actor.worktree_root, &ws)?
                                } else {
                                    ws.clone()
                                }
                            }
                        };

                        let mut matches = Vec::new();
                        let mut seen_records: Vec<(String, usize, String)> = Vec::new();
                        let mut truncated = false;
                        let mut scan_file = |path: &Path| {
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
                                .to_string_lossy()
                                .replace('\\', "/");
                            for (idx, raw_line) in text.lines().enumerate() {
                                let line = if idx == 0 {
                                    raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
                                } else {
                                    raw_line
                                };
                                if re.is_match(line) {
                                    let lineno = idx + 1;
                                    let tag = compute_line_tag(line);
                                    seen_records.push((rel.clone(), lineno, tag.clone()));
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
                        };
                        if search_root.is_file() {
                            scan_file(&search_root);
                        } else {
                            walk_workspace_files(&search_root, &mut scan_file);
                        }
                        if let Ok(mut guard) = ed.lock() {
                            for (rel, lineno, tag) in seen_records {
                                let _ = guard.record_seen_line(&rel, lineno, &tag);
                            }
                        }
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
            let svc_ref = Arc::clone(&svc);
            pipe.register_tool(
                ToolSpec {
                    name: "glob_find".into(),
                    description: "Find files in the workspace matching a glob pattern (e.g. '*.rs', 'src/**/*.py') without shell overhead.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string" },
                            "subdir": { "type": "string", "description": "Optional workspace-relative subdirectory to search" },
                            "max_results": { "type": "integer" }
                        },
                        "required": ["pattern"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let svc_ref = Arc::clone(&svc_ref);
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
                        let ws_raw = effective_workspace(&svc_ref);
                        let ws = fs::canonicalize(&ws_raw).unwrap_or(ws_raw);
                        let actor_ctx = current_swarm_actor();
                        let raw_sub = args
                            .get("subdir")
                            .or_else(|| args.get("path"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let search_root = match raw_sub {
                            Some(sub) => {
                                let cand = resolve_candidate_against(&ws, sub);
                                let validated = if let Some(ref actor) = actor_ctx {
                                    canonicalize_within_root(&actor.worktree_root, &cand)?
                                } else {
                                    canonicalize_within_root(&ws, &cand)?
                                };
                                if !validated.exists() {
                                    return Err(ArahError::Runtime(format!(
                                        "glob_find subdir does not exist: '{sub}'"
                                    )));
                                }
                                validated
                            }
                            None => {
                                if let Some(ref actor) = actor_ctx {
                                    canonicalize_within_root(&actor.worktree_root, &ws)?
                                } else {
                                    ws.clone()
                                }
                            }
                        };
                        let mut paths = Vec::new();
                        let mut truncated = false;
                        walk_workspace_files(&search_root, &mut |path| {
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
            let svc_ref = Arc::clone(&svc);
            let workers = Arc::clone(&svc.workers);
            let wt_kernels = Arc::clone(&worktree_kernels);
            let default_py = svc.default_python_override.clone();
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
                    let svc_ref = Arc::clone(&svc_ref);
                    let workers = Arc::clone(&workers);
                    let wt_kernels = Arc::clone(&wt_kernels);
                    let default_py = default_py.clone();
                    Box::pin(async move {
                        let code = args
                            .get("code")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("python_repl requires 'code'".into()))?;
                        let raw_name = args
                            .get("kernel")
                            .and_then(Value::as_str)
                            .unwrap_or("default")
                            .trim();
                        let name = if raw_name.is_empty() {
                            "default"
                        } else {
                            raw_name
                        };
                        let lower = name.to_ascii_lowercase();
                        if lower == "demotic" || lower.starts_with("demotic_") {
                            return Err(ArahError::Security(format!(
                                "kernel '{name}' is reserved for DemoticPlugin; use demotic_* tools instead of python_repl"
                            )));
                        }
                        if lower == "arah" || lower.starts_with("arah_") || lower == "verifier" {
                            return Err(ArahError::Security(format!(
                                "kernel '{name}' is reserved for ArahPlugin/Verifier; use arah_* tools instead of python_repl"
                            )));
                        }
                        let timeout_s = args
                            .get("timeout_s")
                            .and_then(Value::as_f64)
                            .unwrap_or(30.0);
                        let actor_ctx = current_swarm_actor();
                        let in_scoped_workspace =
                            current_workspace_override().is_some() || actor_ctx.is_some();
                        let k = if in_scoped_workspace {
                            let eff_ws_raw = effective_workspace(&svc_ref);
                            let eff_ws = if let Some(ref actor) = actor_ctx {
                                canonicalize_within_root(&actor.worktree_root, &eff_ws_raw)?
                            } else {
                                fs::canonicalize(&eff_ws_raw).unwrap_or(eff_ws_raw)
                            };
                            let scoped_name = match actor_ctx {
                                Some(ref actor) => {
                                    format!("swarm:{}:{}:{name}", actor.swarm_id, actor.actor)
                                }
                                None => format!("wt:{name}"),
                            };
                            let mut map = wt_kernels.lock().await;
                            let stale_keys: Vec<(PathBuf, String)> = map
                                .keys()
                                .filter(|(dir, _)| !dir.is_dir())
                                .cloned()
                                .collect();
                            for stale in stale_keys {
                                if let Some(old) = map.remove(&stale) {
                                    let _ = old.shutdown().await;
                                }
                            }
                            let key = (eff_ws.clone(), scoped_name.clone());
                            if let Some(existing) = map.get(&key) {
                                Arc::clone(existing)
                            } else {
                                let py = default_py
                                    .clone()
                                    .unwrap_or_else(default_python_executable);
                                let kernel = Arc::new(WorkerKernel::new(
                                    &scoped_name,
                                    &py,
                                    &eff_ws,
                                    BTreeMap::new(),
                                )?);
                                map.insert(key, Arc::clone(&kernel));
                                kernel
                            }
                        } else {
                            workers
                                .get_or_spawn(name, default_py.as_deref(), BTreeMap::new())
                                .await?
                        };
                        let res = k.exec(code, timeout_s).await?;
                        Ok(serde_json::to_value(res)?)
                    })
                }),
            )?;
        }

        // 5. shell_run (FreeHand model-set timeout 1..=86400s, UI description, 40K middle-truncate spill)
        {
            let svc_ref = Arc::clone(&svc);
            let allow_shell = config.security.allow_shell_tool;
            let blocked = config.security.blocked_shell_patterns.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "shell_run".into(),
                    description: "Run a shell command in workspace with model-set timeout (1..86400s, default 120s). Long output is middle-truncated with full log saved on disk.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "command": { "type": "string", "description": "Shell command to execute" },
                            "cwd": { "type": "string", "description": "Optional working directory (relative to workspace or within active worktree)" },
                            "timeout_s": { "type": "number", "description": "Seconds before kill (1..=86400, default 120)" },
                            "description": { "type": "string", "description": "Short 5-10 word UI activity summary" }
                        },
                        "required": ["command"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let svc_ref = Arc::clone(&svc_ref);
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
                        let base_ws = effective_workspace(&svc_ref);
                        let raw_cwd = args
                            .get("cwd")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let resolved_cwd = match raw_cwd {
                            Some(cwd_str) => {
                                let cand = resolve_candidate_against(&base_ws, cwd_str);
                                if let Some(actor_ctx) = current_swarm_actor() {
                                    canonicalize_within_root(&actor_ctx.worktree_root, &cand)?
                                } else {
                                    cand
                                }
                            }
                            None => {
                                if let Some(actor_ctx) = current_swarm_actor() {
                                    canonicalize_within_root(&actor_ctx.worktree_root, &base_ws)?
                                } else {
                                    base_ws.clone()
                                }
                            }
                        };
                        if !resolved_cwd.is_dir() {
                            return Err(ArahError::Runtime(format!(
                                "shell_run cwd is not an existing directory: '{}'",
                                resolved_cwd.display()
                            )));
                        }
                        let timeout_s = args
                            .get("timeout_s")
                            .and_then(Value::as_f64)
                            .unwrap_or(120.0)
                            .clamp(1.0, 86_400.0);
                        let mut out = LocalComputeDriver
                            .run_command(cmd, &resolved_cwd, timeout_s)
                            .await?;
                        let mut saved_output_path: Option<String> = None;
                        const MAX_SHELL_COMBINED_CHARS: usize = 32_000;
                        let stdout_chars = out.stdout.chars().count();
                        let stderr_chars = out.stderr.chars().count();
                        if stdout_chars.saturating_add(stderr_chars) > MAX_SHELL_COMBINED_CHARS {
                            let out_dir = base_ws.join(".arah-agent").join("outputs");
                            if fs::create_dir_all(&out_dir).is_ok() {
                                let ts = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis())
                                    .unwrap_or(0);
                                let log_path = out_dir.join(format!(
                                    "shell_{ts}_{}.log",
                                    uuid::Uuid::new_v4().simple()
                                ));
                                let combined = format!(
                                    "=== STDOUT ===\n{}\n=== STDERR ===\n{}\n",
                                    out.stdout, out.stderr
                                );
                                if fs::write(&log_path, combined).is_ok() {
                                    saved_output_path = Some(log_path.display().to_string());
                                }
                            }
                            let hint = saved_output_path
                                .as_deref()
                                .unwrap_or("(output truncated)");
                            let half = MAX_SHELL_COMBINED_CHARS / 2;
                            let (stdout_budget, stderr_budget) = if stdout_chars <= half {
                                (
                                    stdout_chars,
                                    MAX_SHELL_COMBINED_CHARS.saturating_sub(stdout_chars),
                                )
                            } else if stderr_chars <= half {
                                (
                                    MAX_SHELL_COMBINED_CHARS.saturating_sub(stderr_chars),
                                    stderr_chars,
                                )
                            } else {
                                (half, MAX_SHELL_COMBINED_CHARS - half)
                            };
                            if stdout_chars > stdout_budget {
                                out.stdout =
                                    middle_truncate_text(&out.stdout, stdout_budget, hint);
                            }
                            if stderr_chars > stderr_budget {
                                out.stderr =
                                    middle_truncate_text(&out.stderr, stderr_budget, hint);
                            }
                        }
                        let mut val = serde_json::to_value(&out)?;
                        if let Some(p) = saved_output_path
                            && let Some(obj) = val.as_object_mut()
                        {
                            obj.insert("full_output_path".into(), Value::String(p));
                        }
                        Ok(val)
                    })
                }),
            )?;
        }

        // 5b. tool_search (Zero-prefix-bust progressive tool discovery across all plugins!)
        {
            let pipe_ref = Arc::clone(&svc.pipeline);
            pipe.register_tool(
                ToolSpec {
                    name: "tool_search".into(),
                    description: "Search all registered tools (core, Arah v1.2.0, Demotic v0.15.0, Synergy, external plugins) by keyword or plugin name and return schemas without busting prompt cache.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "query": { "type": "string", "description": "Keywords or tool name fragment (empty lists top tools)" },
                            "owner": { "type": "string", "description": "Optional plugin filter: core | arah | demotic | synergy" },
                            "include_schemas": { "type": "boolean", "description": "Include full JSON parameter schemas (default true)" },
                            "limit": { "type": "integer", "description": "Max tools to return (default 12, max 50)" }
                        }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let pipe_ref = Arc::clone(&pipe_ref);
                    Box::pin(async move {
                        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                        let owner = args.get("owner").and_then(Value::as_str);
                        let include_schemas = args
                            .get("include_schemas")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let limit = args
                            .get("limit")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok())
                            .unwrap_or(12)
                            .clamp(1, 50);
                        let found = pipe_ref.search_specs(query, owner, limit);
                        let total = pipe_ref.list_specs().len();
                        let items: Vec<Value> = found
                            .into_iter()
                            .map(|s| {
                                if include_schemas {
                                    json!({
                                        "name": s.name,
                                        "owner": s.owner_plugin,
                                        "concurrency_safe": s.concurrency_safe,
                                        "description": s.description,
                                        "parameters": s.parameters,
                                    })
                                } else {
                                    json!({
                                        "name": s.name,
                                        "owner": s.owner_plugin,
                                        "description": s.description,
                                    })
                                }
                            })
                            .collect();
                        Ok(json!({
                            "total_registered_tools": total,
                            "returned": items.len(),
                            "tools": items,
                            "hint": "Call any discovered tool via tool_invoke(name=..., arguments={...}). All monotonic guards and sandboxes apply identically."
                        }))
                    })
                }),
            )?;
        }

        // 5c. tool_invoke (Dispatches any discovered tool through the SAME monotonic-guarded pipeline!)
        {
            let pipe_ref = Arc::clone(&svc.pipeline);
            pipe.register_tool(
                ToolSpec {
                    name: "tool_invoke".into(),
                    description: "Invoke any registered tool discovered via tool_search by name and JSON arguments, enforcing all monotonic guards and Verifier sandboxes.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Exact registered tool name" },
                            "arguments": { "type": "object", "description": "JSON arguments object for the target tool" }
                        },
                        "required": ["name"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let pipe_ref = Arc::clone(&pipe_ref);
                    Box::pin(async move {
                        let name = args
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("tool_invoke requires string 'name'".into()))?
                            .trim()
                            .to_string();
                        if name == "tool_invoke" {
                            return Err(ArahError::Security("recursive tool_invoke is disallowed".into()));
                        }
                        let inner_args = args
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let snap = pipe_ref.snapshot();
                        if !snap.has_tool(&name) {
                            return Err(ArahError::Runtime(format!(
                                "unknown tool '{name}'; call tool_search to discover registered tools"
                            )));
                        }
                        let req = ToolCallRequest {
                            call_id: format!("inv_{}", uuid::Uuid::new_v4().simple()),
                            name: name.clone(),
                            arguments: inner_args,
                        };
                        let res = pipe_ref.execute_one(&snap, req).await;
                        if res.ok {
                            Ok(res.output)
                        } else if let Some(guard) = res.blocked_by {
                            Err(ArahError::Security(format!(
                                "blocked by monotonic guard '{guard}': {}",
                                res.error.unwrap_or_default()
                            )))
                        } else {
                            Err(ArahError::Runtime(
                                res.error.unwrap_or_else(|| format!("tool '{name}' failed")),
                            ))
                        }
                    })
                }),
            )?;
        }

        // 5d. context_manage (FreeHand model-owned context inspection & Tape-safe checkpoint compaction)
        {
            let vfs = Arc::clone(&svc.vfs);
            let tape = Arc::clone(&svc.tape);
            let swarm_opt = svc.swarm.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "context_manage".into(),
                    description: "Inspect or compact your active session context (preserving live non-Markov Tape UIDs and KV-cache prefix stability).".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "action": {
                                "type": "string",
                                "enum": ["status", "inspect", "compact_now"],
                                "description": "status: sizes & working_context.json path; inspect: message index/token table; compact_now: persist a Tape-safe compaction checkpoint"
                            },
                            "summary": {
                                "type": "string",
                                "description": "Optional model-authored summary for action='compact_now'"
                            }
                        },
                        "required": ["action"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let vfs = Arc::clone(&vfs);
                    let tape = Arc::clone(&tape);
                    let swarm_opt = swarm_opt.clone();
                    Box::pin(async move {
                        let action = args
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or("status");
                        let Some(sess_arc) = arah_core::loop_engine::CURRENT_SESSION
                            .try_with(Arc::clone)
                            .ok()
                            .or_else(|| vfs.primary_session())
                        else {
                            return Ok(json!({ "ok": false, "note": "no active session attached" }));
                        };
                        let live_uids: Vec<String> = tape
                            .read()
                            .map(|t| t.live_drop_uids().into_iter().collect())
                            .unwrap_or_default();
                        match action {
                            "status" => {
                                let s = sess_arc
                                    .read()
                                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                                let msgs = s.derive_model_messages(None)?;
                                let est_tokens: usize = msgs
                                    .iter()
                                    .map(arah_core::ContextManager::estimate_message_tokens)
                                    .sum();
                                let wc_path = arah_core::WorkingContextBridge::new(
                                    s.session_dir(),
                                    s.session_id(),
                                )
                                .path()
                                .display()
                                .to_string();
                                Ok(json!({
                                    "session_id": s.session_id(),
                                    "message_count": msgs.len(),
                                    "estimated_tokens": est_tokens,
                                    "live_tape_uids": live_uids,
                                    "working_context_path": wc_path,
                                }))
                            }
                            "inspect" => {
                                let s = sess_arc
                                    .read()
                                    .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
                                let msgs = s.derive_model_messages(None)?;
                                let rows: Vec<Value> = msgs
                                    .iter()
                                    .enumerate()
                                    .map(|(idx, m)| {
                                        let preview: String = m
                                            .content
                                            .replace('\n', " ")
                                            .chars()
                                            .take(96)
                                            .collect();
                                        json!({
                                            "index": idx,
                                            "role": m.role,
                                            "tool_name": m.tool_name,
                                            "est_tokens": arah_core::ContextManager::estimate_message_tokens(m),
                                            "preview": preview,
                                        })
                                    })
                                    .collect();
                                Ok(json!({
                                    "message_count": rows.len(),
                                    "live_tape_uids": live_uids,
                                    "messages": rows,
                                }))
                            }
                            "compact_now" => {
                                let in_agent_loop = arah_core::loop_engine::CURRENT_SESSION
                                    .try_with(|_| ())
                                    .is_ok();
                                let user_summary = args
                                    .get("summary")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|v| !v.is_empty());
                                let swarm_anchor = swarm_opt
                                    .as_ref()
                                    .and_then(|s| s.render_active_swarm_anchor());
                                let build_payload = |before_len: usize,
                                                     before_tokens: usize,
                                                     uids: &[String]|
                                 -> (String, usize) {
                                    let mut summary = user_summary
                                        .map(ToString::to_string)
                                        .unwrap_or_else(|| {
                                            format!(
                                                "[COMPACTION CHECKPOINT] Condensed {before_len} prior messages (~{before_tokens} est tokens)."
                                            )
                                        });
                                    if !uids.is_empty()
                                        && !uids.iter().all(|u| summary.contains(u))
                                    {
                                        summary.push_str(&format!(
                                            "\nLive non-Markov tape UIDs: {}",
                                            uids.join(", ")
                                        ));
                                    }
                                    if let Some(ref anchor) = swarm_anchor
                                        && !summary.contains(anchor.as_str())
                                    {
                                        summary.push('\n');
                                        summary.push_str(anchor);
                                    }
                                    let after_tokens =
                                        arah_core::ContextManager::estimate_tokens(&summary) + 4;
                                    (summary, after_tokens)
                                };
                                if in_agent_loop {
                                    // Inside `AgentLoop::run_turn`: never append a compaction
                                    // checkpoint mid-turn inside an in-flight tool handler (would
                                    // orphan the closing `role == "tool"` messages). Return
                                    // deferred payload so `AgentLoop` appends it cleanly strictly
                                    // AFTER all `role == "tool"` results of this batch are persisted!
                                    let s = sess_arc.read().map_err(|_| {
                                        ArahError::Runtime("session lock poisoned".into())
                                    })?;
                                    let before = s.derive_model_messages(None)?;
                                    let before_tokens: usize = before
                                        .iter()
                                        .map(arah_core::ContextManager::estimate_message_tokens)
                                        .sum();
                                    let (summary, after_tokens) =
                                        build_payload(before.len(), before_tokens, &live_uids);
                                    Ok(json!({
                                        "deferred_compaction": true,
                                        "summary": summary,
                                        "before_messages": before.len(),
                                        "after_messages": 1,
                                        "before_tokens": before_tokens,
                                        "after_tokens": after_tokens,
                                        "preserved_tape_uids": live_uids,
                                    }))
                                } else {
                                    // Outside `AgentLoop` (e.g. `arah-agent tool context_manage`,
                                    // MCP `tools/call`, Remote RPC): commit the checkpoint directly
                                    // under write lock!
                                    let mut s = sess_arc.write().map_err(|_| {
                                        ArahError::Runtime("session lock poisoned".into())
                                    })?;
                                    let before = s.derive_model_messages(None)?;
                                    let before_tokens: usize = before
                                        .iter()
                                        .map(arah_core::ContextManager::estimate_message_tokens)
                                        .sum();
                                    let (summary, after_tokens) =
                                        build_payload(before.len(), before_tokens, &live_uids);
                                    s.append_compaction_checkpoint(&summary, &live_uids)?;
                                    Ok(json!({
                                        "compacted": true,
                                        "deferred_compaction": false,
                                        "summary": summary,
                                        "before_messages": before.len(),
                                        "after_messages": 1,
                                        "before_tokens": before_tokens,
                                        "after_tokens": after_tokens,
                                        "preserved_tape_uids": live_uids,
                                    }))
                                }
                            }
                            other => Err(ArahError::Runtime(format!(
                                "unknown context_manage action '{other}' (expected status|inspect|compact_now)"
                            ))),
                        }
                    })
                }),
            )?;
        }

        // 5e. goal (explicit durable /goal state machine tool: get/set/update_checklist/complete/block/pause/resume)
        {
            let goal_store = Arc::clone(&svc.goal_store);
            let default_max_rounds = config.loop_cfg.goal_max_rounds;
            pipe.register_tool(
                ToolSpec {
                    name: "goal".into(),
                    description: "Manage durable /goal runs explicitly: inspect status, set objective, update verification checklist, mark completed with verified evidence, mark blocked with a concrete reason, or pause/resume.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "action": {
                                "type": "string",
                                "enum": ["get", "set", "update_checklist", "set_checklist", "complete", "block", "pause", "resume"],
                                "description": "Goal state action to perform ('set_checklist' is an alias for 'update_checklist')"
                            },
                            "objective": {
                                "type": "string",
                                "description": "Objective statement for action='set'"
                            },
                            "max_rounds": {
                                "type": "integer",
                                "description": "Optional maximum autonomous continuation rounds for action='set' (1..=100)"
                            },
                            "checklist": {
                                "type": "array",
                                "description": "Acceptance checklist items for action='update_checklist' (alias: 'set_checklist')",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "id": { "type": "string" },
                                        "description": { "type": "string" },
                                        "done": { "type": "boolean" },
                                        "evidence": { "type": "string" }
                                    },
                                    "required": ["id", "description"]
                                }
                            },
                            "summary": {
                                "type": "string",
                                "description": "Required non-empty completion summary citing direct verification evidence for action='complete'"
                            },
                            "reason": {
                                "type": "string",
                                "description": "Required non-empty blocker reason for action='block'"
                            }
                        },
                        "required": ["action"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let goal_store = Arc::clone(&goal_store);
                    Box::pin(async move {
                        let action = args
                            .get("action")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("goal requires string 'action'".into()))?
                            .trim()
                            .to_ascii_lowercase();
                        let wrap_record = |rec: &GoalRecord| -> Result<Value> {
                            let mut val = serde_json::to_value(rec)?;
                            if let Some(obj) = val.as_object_mut() {
                                obj.insert("active".into(), json!(rec.status == GoalStatus::Active));
                            }
                            Ok(val)
                        };
                        match action.as_str() {
                            "get" => {
                                let store = goal_store
                                    .read()
                                    .map_err(|_| ArahError::Runtime("goal_store lock poisoned".into()))?;
                                match store.current() {
                                    Some(rec) => wrap_record(rec),
                                    None => Ok(json!({ "active": false })),
                                }
                            }
                            "set" => {
                                let objective = args
                                    .get("objective")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Runtime(
                                            "goal action='set' requires non-empty 'objective'".into(),
                                        )
                                    })?;
                                let max_rounds = args
                                    .get("max_rounds")
                                    .and_then(Value::as_u64)
                                    .and_then(|v| usize::try_from(v).ok())
                                    .unwrap_or(default_max_rounds);
                                let mut store = goal_store
                                    .write()
                                    .map_err(|_| ArahError::Runtime("goal_store lock poisoned".into()))?;
                                let rec = store.set_objective(objective, max_rounds)?;
                                wrap_record(&rec)
                            }
                            "update_checklist" | "set_checklist" => {
                                let list_val = args.get("checklist").ok_or_else(|| {
                                    ArahError::Runtime(
                                        "goal action='update_checklist' requires 'checklist' array"
                                            .into(),
                                    )
                                })?;
                                let items: Vec<GoalCriterion> =
                                    serde_json::from_value(list_val.clone())?;
                                let mut store = goal_store
                                    .write()
                                    .map_err(|_| ArahError::Runtime("goal_store lock poisoned".into()))?;
                                let rec = store.update_checklist(items)?;
                                wrap_record(&rec)
                            }
                            "complete" => {
                                let summary = args
                                    .get("summary")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Runtime(
                                            "goal action='complete' requires a non-empty 'summary' with direct verification evidence".into(),
                                        )
                                    })?;
                                let mut store = goal_store
                                    .write()
                                    .map_err(|_| ArahError::Runtime("goal_store lock poisoned".into()))?;
                                let rec = store.mark_completed(summary)?;
                                wrap_record(&rec)
                            }
                            "block" => {
                                let reason = args
                                    .get("reason")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Runtime(
                                            "goal action='block' requires a non-empty 'reason'"
                                                .into(),
                                        )
                                    })?;
                                let mut store = goal_store
                                    .write()
                                    .map_err(|_| ArahError::Runtime("goal_store lock poisoned".into()))?;
                                let rec = store.mark_blocked(reason)?;
                                wrap_record(&rec)
                            }
                            "pause" => {
                                let mut store = goal_store
                                    .write()
                                    .map_err(|_| ArahError::Runtime("goal_store lock poisoned".into()))?;
                                match store.pause()? {
                                    Some(rec) => wrap_record(&rec),
                                    None => Ok(json!({ "active": false, "note": "no goal set" })),
                                }
                            }
                            "resume" => {
                                let mut store = goal_store
                                    .write()
                                    .map_err(|_| ArahError::Runtime("goal_store lock poisoned".into()))?;
                                match store.resume()? {
                                    Some(rec) => wrap_record(&rec),
                                    None => Err(ArahError::Runtime(
                                        "no goal set to resume; use action='set' first".into(),
                                    )),
                                }
                            }
                            other => Err(ArahError::Runtime(format!(
                                "unknown goal action '{other}' (expected get|set|update_checklist|set_checklist|complete|block|pause|resume)"
                            ))),
                        }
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
            let svc_ref = Arc::clone(&svc);
            let cont = Arc::clone(&svc.continual);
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
                    let svc_ref = Arc::clone(&svc_ref);
                    let cont = Arc::clone(&cont);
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
                            let ws = effective_workspace(&svc_ref);
                            let run_dir = if let Some(actor_ctx) = current_swarm_actor() {
                                canonicalize_within_root(&actor_ctx.worktree_root, &ws)?
                            } else {
                                ws
                            };
                            // Run async & env-scrubbed OUTSIDE the ContinualHarness RwLock!
                            let out = LocalComputeDriver.run_command(cmd, &run_dir, 60.0).await?;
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
            let prov_factory = svc.provider_factory.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "subagent_spawn".into(),
                    description: "Spawn a bounded-depth parallel child subagent with its own isolated session, shared TapeStore, live provider config, and optional max_turns/timeout_s caps.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "role": { "type": "string" },
                            "prompt": { "type": "string" },
                            "goal": { "type": "string" },
                            "parent_depth": { "type": "integer" },
                            "max_turns": { "type": "integer", "description": "Optional turn cap for the child subagent (1..=200)" },
                            "timeout_s": { "type": "number", "description": "Optional wall-clock timeout in seconds for the child subagent" }
                        },
                        "required": ["role", "prompt"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let subs = Arc::clone(&subs);
                    let prov_cfg = prov_cfg.clone();
                    let prov_factory = prov_factory.clone();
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
                        let max_turns = args
                            .get("max_turns")
                            .and_then(Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok());
                        let timeout_s = args
                            .get("timeout_s")
                            .and_then(Value::as_f64)
                            .filter(|s| s.is_finite() && *s > 0.0);
                        let provider = match &prov_factory {
                            Some(factory) => factory()?,
                            None => build_provider(&prov_cfg, None)?,
                        };
                        let sum = subs
                            .spawn_with_options(
                                role,
                                prompt,
                                goal,
                                depth,
                                provider,
                                max_turns,
                                timeout_s,
                            )
                            .await?;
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
                    description: "Await completion of one subagent (subagent_id) or multiple subagents (subagent_ids with optional wait_any) with non-destructive timeout_s (default 120s). On timeout while still running, returns live state, active_tool, turns_executed, and guard_blocks without cancelling the child.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "subagent_id": { "type": "string", "description": "Single subagent ID to collect" },
                            "subagent_ids": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Multiple subagent IDs to collect together"
                            },
                            "timeout_s": { "type": "number", "description": "Wait timeout in seconds (default: 120.0; non-destructive on timeout)" },
                            "wait_any": { "type": "boolean", "description": "With subagent_ids, return as soon as any child completes (default: false)" }
                        }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let subs = Arc::clone(&subs);
                    Box::pin(async move {
                        const DEFAULT_COLLECT_TIMEOUT_S: f64 = 120.0;
                        let timeout_s = args
                            .get("timeout_s")
                            .and_then(Value::as_f64)
                            .filter(|s| s.is_finite() && *s >= 0.0)
                            .unwrap_or(DEFAULT_COLLECT_TIMEOUT_S);
                        if let Some(ids_val) = args.get("subagent_ids").and_then(Value::as_array) {
                            let ids: Vec<String> = ids_val
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                                .collect();
                            if ids.is_empty() {
                                return Err(ArahError::Runtime(
                                    "subagent_collect requires non-empty 'subagent_ids' or 'subagent_id'".into(),
                                ));
                            }
                            let wait_any = args
                                .get("wait_any")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let summaries =
                                subs.collect_many(&ids, Some(timeout_s), wait_any).await?;
                            let timed_out = summaries.iter().any(|s| s.timed_out);
                            let all_finished = summaries
                                .iter()
                                .all(|s| s.state != SubagentState::Running);
                            return Ok(json!({
                                "subagents": summaries,
                                "wait_any": wait_any,
                                "all_finished": all_finished,
                                "timed_out": timed_out,
                            }));
                        }
                        let id = args
                            .get("subagent_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                ArahError::Runtime(
                                    "subagent_collect requires 'subagent_id' or 'subagent_ids'"
                                        .into(),
                                )
                            })?;
                        let sum = subs.collect_with_timeout(id, Some(timeout_s)).await?;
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

        // 12. swarm (unified stigmergic proof-carrying multi-agent swarm orchestrator)
        {
            let swarm_opt = svc.swarm.clone();
            let prov_cfg = config.provider.clone();
            let prov_factory = svc.provider_factory.clone();
            let wt_kernels = Arc::clone(&worktree_kernels);
            pipe.register_tool(
                ToolSpec {
                    name: "swarm".into(),
                    description: "Stigmergic proof-carrying multi-agent swarm orchestrator (init, spawn, post, read, status, wait, diff, verify, merge, stop). Author workers run in isolated worktrees/leases and settle to finished_unverified with a host-computed receipt; an independent verifier must record verify(passed=true) before merge.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "action": {
                                "type": "string",
                                "enum": ["init", "spawn", "post", "read", "status", "wait", "diff", "verify", "merge", "stop"],
                                "description": "Swarm lifecycle or coordination action to execute"
                            },
                            "swarm_id": {
                                "type": "string",
                                "description": "Optional swarm ID (defaults to active swarm)"
                            },
                            "goal": {
                                "type": "string",
                                "description": "Swarm objective statement (for action='init')"
                            },
                            "use_worktrees": {
                                "type": "boolean",
                                "description": "Isolate workers in git worktrees when inside a git repo (for action='init', default true)"
                            },
                            "max_workers": {
                                "type": "integer",
                                "description": "Maximum workers allowed in this swarm (for action='init', default 4, max 6)"
                            },
                            "max_cost_usd": {
                                "type": "number",
                                "description": "Optional total USD cost cap for this swarm (for action='init')"
                            },
                            "name": {
                                "type": "string",
                                "description": "Lowercase roster name matching [a-z0-9][a-z0-9_-]{0,23} (for action='spawn')"
                            },
                            "role": {
                                "type": "string",
                                "enum": ["author", "verifier", "explorer", "reviewer"],
                                "description": "Worker role (for action='spawn')"
                            },
                            "brief": {
                                "type": "string",
                                "description": "Focused task brief for the worker (for action='spawn')"
                            },
                            "leased_paths": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Relative paths or globs owned by this worker (for action='spawn')"
                            },
                            "target_worker": {
                                "type": "string",
                                "description": "Author worker name whose worktree a verifier or reviewer should inspect (for action='spawn')"
                            },
                            "model": {
                                "type": "string",
                                "description": "Optional model override for heterogeneous worker spawning (for action='spawn')"
                            },
                            "max_turns": {
                                "type": "integer",
                                "description": "Optional maximum turns for the worker (for action='spawn')"
                            },
                            "timeout_s": {
                                "type": "number",
                                "description": "Optional wall-clock timeout in seconds (for action='spawn' or action='wait', default 120.0 for wait)"
                            },
                            "kind": {
                                "type": "string",
                                "enum": ["post", "status", "decision", "escalation"],
                                "description": "Board entry classification (for action='post', default 'post')"
                            },
                            "body": {
                                "type": "string",
                                "description": "Message body to append to the swarm board (for action='post')"
                            },
                            "mentions": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Optional roster names to mention (for action='post'; workers cannot mention @all)"
                            },
                            "after_seq": {
                                "type": "integer",
                                "description": "Return board entries strictly after this sequence number (for action='read')"
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum board entries to return (for action='read', default 50)"
                            },
                            "names": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Optional worker names to wait for (for action='wait'; defaults to active workers)"
                            },
                            "wait_any": {
                                "type": "boolean",
                                "description": "Return as soon as any targeted worker finishes (for action='wait', default false)"
                            },
                            "worker": {
                                "type": "string",
                                "description": "Target worker name (for action='diff', 'verify', or 'merge')"
                            },
                            "passed": {
                                "type": "boolean",
                                "description": "Verification verdict (for action='verify')"
                            },
                            "notes": {
                                "type": "string",
                                "description": "Factual verification evidence and findings (for action='verify')"
                            },
                            "cleanup_worktrees": {
                                "type": "boolean",
                                "description": "Remove non-rescue git worktrees on stop (for action='stop', default true)"
                            },
                            "request_id": {
                                "type": "string",
                                "description": "Optional idempotency key (for action='init', 'spawn', 'post', or 'merge')"
                            }
                        },
                        "required": ["action"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "core".into(),
                },
                Arc::new(move |args| {
                    let swarm_opt = swarm_opt.clone();
                    let prov_cfg = prov_cfg.clone();
                    let prov_factory = prov_factory.clone();
                    let wt_kernels = Arc::clone(&wt_kernels);
                    Box::pin(async move {
                        let Some(swarm) = swarm_opt.as_ref() else {
                            return Err(ArahError::Orchestration(
                                "swarm coordinator is not initialized in this runtime".into(),
                            ));
                        };
                        let action = args
                            .get("action")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ArahError::Orchestration("swarm requires string 'action'".into())
                            })?
                            .trim()
                            .to_ascii_lowercase();
                        let swarm_id = args
                            .get("swarm_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let request_id = args
                            .get("request_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());

                        match action.as_str() {
                            "init" => {
                                let goal = args
                                    .get("goal")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Orchestration(
                                            "swarm action='init' requires non-empty 'goal'".into(),
                                        )
                                    })?;
                                let use_worktrees = args
                                    .get("use_worktrees")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true);
                                let max_workers = args
                                    .get("max_workers")
                                    .and_then(Value::as_u64)
                                    .and_then(|v| usize::try_from(v).ok());
                                let max_cost_usd = args
                                    .get("max_cost_usd")
                                    .and_then(Value::as_f64);
                                let manifest = swarm
                                    .init_swarm(
                                        goal,
                                        use_worktrees,
                                        max_workers,
                                        max_cost_usd,
                                        request_id,
                                    )
                                    .await?;
                                Ok(serde_json::to_value(manifest)?)
                            }
                            "spawn" => {
                                let name = args
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Orchestration(
                                            "swarm action='spawn' requires non-empty 'name'".into(),
                                        )
                                    })?;
                                let role_raw = args
                                    .get("role")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Orchestration(
                                            "swarm action='spawn' requires 'role' (author|verifier|explorer|reviewer)".into(),
                                        )
                                    })?;
                                let role = SwarmWorkerRole::parse(role_raw).ok_or_else(|| {
                                    ArahError::Orchestration(format!(
                                        "unknown swarm worker role '{role_raw}' (expected author|verifier|explorer|reviewer)"
                                    ))
                                })?;
                                if role == SwarmWorkerRole::Coordinator {
                                    return Err(ArahError::Security(
                                        "cannot spawn a worker with the reserved 'coordinator' role".into(),
                                    ));
                                }
                                let brief = args
                                    .get("brief")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Orchestration(
                                            "swarm action='spawn' requires non-empty 'brief'".into(),
                                        )
                                    })?;
                                let leased_paths: Vec<String> = args
                                    .get("leased_paths")
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(Value::as_str)
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .map(ToString::to_string)
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let target_worker = args
                                    .get("target_worker")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty());
                                let model_override = args
                                    .get("model")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string);
                                let max_turns = args
                                    .get("max_turns")
                                    .and_then(Value::as_u64)
                                    .and_then(|v| usize::try_from(v).ok());
                                let timeout_s = args
                                    .get("timeout_s")
                                    .and_then(Value::as_f64)
                                    .filter(|s| s.is_finite() && *s > 0.0);
                                // `CoreServices::provider_factory` is a 0-arg factory without a
                                // live mutable `ProviderConfig` handle, so explicit `model`
                                // overrides clone the mounted `config.provider` and apply the
                                // requested model name, while default spawns call
                                // `provider_factory` to pick up live `/login`, `/model`, and
                                // BYOS state.
                                let provider = if let Some(ref model_name) = model_override {
                                    let mut override_cfg = prov_cfg.clone();
                                    override_cfg.model = model_name.clone();
                                    build_provider(&override_cfg, None)?
                                } else {
                                    match &prov_factory {
                                        Some(factory) => factory()?,
                                        None => build_provider(&prov_cfg, None)?,
                                    }
                                };
                                let record = swarm
                                    .spawn_worker_for_target(
                                        swarm_id,
                                        name,
                                        role,
                                        brief,
                                        leased_paths,
                                        target_worker,
                                        model_override,
                                        provider,
                                        max_turns,
                                        timeout_s,
                                        request_id,
                                    )
                                    .await?;
                                Ok(serde_json::to_value(record)?)
                            }
                            "post" => {
                                // Security invariant: ALWAYS derive author from task-local actor
                                // context (never trust a caller-supplied author parameter).
                                let author = current_swarm_actor()
                                    .map(|c| c.actor)
                                    .unwrap_or_else(|| "coordinator".to_string());
                                let kind_raw = args
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or("post")
                                    .trim()
                                    .to_ascii_lowercase();
                                let kind = match kind_raw.as_str() {
                                    "post" => SwarmEntryKind::Post,
                                    "status" => SwarmEntryKind::Status,
                                    "decision" => SwarmEntryKind::Decision,
                                    "escalation" => SwarmEntryKind::Escalation,
                                    other => {
                                        return Err(ArahError::Orchestration(format!(
                                            "unsupported swarm post kind '{other}' (expected post|status|decision|escalation)"
                                        )));
                                    }
                                };
                                let body = args
                                    .get("body")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Orchestration(
                                            "swarm action='post' requires non-empty 'body'".into(),
                                        )
                                    })?;
                                let mentions: Vec<String> = args
                                    .get("mentions")
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(Value::as_str)
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .map(ToString::to_string)
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let entry = swarm
                                    .post_message(
                                        swarm_id,
                                        &author,
                                        kind,
                                        body,
                                        mentions,
                                        request_id,
                                    )
                                    .await?;
                                Ok(serde_json::to_value(entry)?)
                            }
                            "read" => {
                                let after_seq = args.get("after_seq").and_then(Value::as_u64);
                                let limit = args
                                    .get("limit")
                                    .and_then(Value::as_u64)
                                    .and_then(|v| usize::try_from(v).ok())
                                    .unwrap_or(50)
                                    .clamp(1, 500);
                                let entries = swarm
                                    .read_board(swarm_id, after_seq, Some(limit))
                                    .await?;
                                let last_seq = entries
                                    .last()
                                    .map(|e| e.seq)
                                    .unwrap_or_else(|| after_seq.unwrap_or(0));
                                Ok(json!({
                                    "count": entries.len(),
                                    "last_seq": last_seq,
                                    "entries": entries,
                                }))
                            }
                            "status" => match swarm.status(swarm_id).await? {
                                Some(snap) => Ok(status_snapshot_to_json(&snap)),
                                None => Ok(json!({ "active": false, "note": "no active swarm" })),
                            },
                            "wait" => {
                                const DEFAULT_WAIT_TIMEOUT_S: f64 = 120.0;
                                let names: Option<Vec<String>> = args
                                    .get("names")
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(Value::as_str)
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .map(ToString::to_string)
                                            .collect::<Vec<_>>()
                                    })
                                    .filter(|v| !v.is_empty());
                                let timeout_s = args
                                    .get("timeout_s")
                                    .and_then(Value::as_f64)
                                    .filter(|s| s.is_finite() && *s >= 0.0)
                                    .unwrap_or(DEFAULT_WAIT_TIMEOUT_S);
                                let wait_any = args
                                    .get("wait_any")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let res = swarm
                                    .wait_workers(swarm_id, names, timeout_s, wait_any)
                                    .await?;
                                Ok(serde_json::to_value(res)?)
                            }
                            "diff" => {
                                let worker = args
                                    .get("worker")
                                    .or_else(|| args.get("worker_name"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Orchestration(
                                            "swarm action='diff' requires non-empty 'worker'".into(),
                                        )
                                    })?;
                                let diff = swarm.diff_worker(swarm_id, worker).await?;
                                Ok(serde_json::to_value(diff)?)
                            }
                            "verify" => {
                                // Security invariant: ALWAYS derive verifier identity from
                                // task-local actor context (never trust caller-supplied verifier
                                // parameters) AND prevent Coordinator LLM self-rubber-stamping.
                                // Only an independent read-only Verifier or Reviewer worker may
                                // call `swarm(action="verify")` through the LLM tool (humans can
                                // still verify explicitly via CLI/RPC `swarm.verify`).
                                let worker_hint = args
                                    .get("worker")
                                    .or_else(|| args.get("worker_name"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("<author>");
                                let verifier_actor = match current_swarm_actor() {
                                    Some(ctx)
                                        if matches!(
                                            ctx.role,
                                            SwarmWorkerRole::Verifier | SwarmWorkerRole::Reviewer
                                        ) =>
                                    {
                                        ctx.actor
                                    }
                                    Some(ctx) => {
                                        return Err(ArahError::Security(format!(
                                            "swarm action='verify' is restricted to independent verifier/reviewer workers (caller '{}' has role '{}'): spawn an independent read-only verifier worker with swarm(action=\"spawn\", role=\"verifier\", target_worker=\"{worker_hint}\", brief=...) to inspect the diff, run checks, and call swarm(action=\"verify\").",
                                            ctx.actor,
                                            ctx.role.as_str()
                                        )));
                                    }
                                    None => {
                                        return Err(ArahError::Security(format!(
                                            "swarm action='verify' cannot be called directly by the coordinator LLM: spawn an independent read-only verifier worker (e.g. swarm(action=\"spawn\", role=\"verifier\", target_worker=\"{worker_hint}\", brief=...)) to inspect the diff, run checks, and call swarm(action=\"verify\")."
                                        )));
                                    }
                                };
                                let worker = args
                                    .get("worker")
                                    .or_else(|| args.get("worker_name"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Orchestration(
                                            "swarm action='verify' requires non-empty 'worker'".into(),
                                        )
                                    })?;
                                let passed = args
                                    .get("passed")
                                    .and_then(Value::as_bool)
                                    .ok_or_else(|| {
                                        ArahError::Orchestration(
                                            "swarm action='verify' requires boolean 'passed'".into(),
                                        )
                                    })?;
                                let notes = args
                                    .get("notes")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or("");
                                let receipt = swarm
                                    .record_verification(
                                        swarm_id,
                                        worker,
                                        &verifier_actor,
                                        passed,
                                        notes,
                                    )
                                    .await?;
                                Ok(serde_json::to_value(receipt)?)
                            }
                            "merge" => {
                                let worker = args
                                    .get("worker")
                                    .or_else(|| args.get("worker_name"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .ok_or_else(|| {
                                        ArahError::Orchestration(
                                            "swarm action='merge' requires non-empty 'worker'".into(),
                                        )
                                    })?;
                                // Security invariant: LLM tool NEVER bypasses proof-carrying verification.
                                let outcome = swarm
                                    .merge_worker(swarm_id, worker, false, request_id)
                                    .await?;
                                Ok(serde_json::to_value(outcome)?)
                            }
                            "stop" => {
                                let cleanup_worktrees = args
                                    .get("cleanup_worktrees")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true);
                                let snap = swarm
                                    .stop_swarm(swarm_id, false, cleanup_worktrees)
                                    .await?;
                                let stopped_prefix = format!("swarm:{}:", snap.manifest.swarm_id);
                                let to_shutdown: Vec<Arc<WorkerKernel>> = {
                                    let mut map = wt_kernels.lock().await;
                                    let remove_keys: Vec<(PathBuf, String)> = map
                                        .keys()
                                        .filter(|(dir, scoped)| {
                                            scoped.starts_with(&stopped_prefix) || !dir.is_dir()
                                        })
                                        .cloned()
                                        .collect();
                                    let mut removed = Vec::with_capacity(remove_keys.len());
                                    for key in remove_keys {
                                        if let Some(kernel) = map.remove(&key) {
                                            removed.push(kernel);
                                        }
                                    }
                                    removed
                                };
                                for kernel in to_shutdown {
                                    let _ = kernel.shutdown().await;
                                }
                                Ok(status_snapshot_to_json(&snap))
                            }
                            other => Err(ArahError::Orchestration(format!(
                                "unknown swarm action '{other}' (expected init|spawn|post|read|status|wait|diff|verify|merge|stop)"
                            ))),
                        }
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
        let wt_kernels_clean = Arc::clone(&worktree_kernels);
        ctx.on_dispose(Arc::new(move || {
            let pipe_clean = Arc::clone(&pipe_clean);
            let ttsr_clean = Arc::clone(&ttsr_clean);
            let wt_kernels_clean = Arc::clone(&wt_kernels_clean);
            Box::pin(async move {
                pipe_clean.unregister_owner("core");
                if let Ok(mut t) = ttsr_clean.write() {
                    t.unregister_owner("core");
                }
                let kernels: Vec<Arc<WorkerKernel>> = {
                    let mut map = wt_kernels_clean.lock().await;
                    let vals = map.values().cloned().collect();
                    map.clear();
                    vals
                };
                for k in kernels {
                    let _ = k.shutdown().await;
                }
                Ok(())
            })
        }))?;
        Ok(())
    }
}

fn middle_truncate_text(s: &str, max_chars: usize, saved_hint: &str) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    let marker_overhead = saved_hint.chars().count().saturating_add(56);
    let keep = max_chars.saturating_sub(marker_overhead);
    let half = keep / 2;
    let head: String = s.chars().take(half).collect();
    let tail: String = s.chars().skip(total.saturating_sub(half)).collect();
    let omitted = total.saturating_sub(half * 2);
    format!("{head}\n...[omitted {omitted} chars; full output: {saved_hint}]...\n{tail}")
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

#[cfg(test)]
mod tests {
    use super::*;

    use arah_core::{MockProvider, ModelResponse, SwarmActorContext, scope_swarm_execution};
    use arah_kernel::PluginLoader;
    use arah_runtime::IsolationMode;
    use tempfile::TempDir;

    async fn mount_core_builtins(
        ws: &Path,
        with_swarm: bool,
        provider_factory: Option<ProviderFactory>,
    ) -> (KernelContext, Arc<CoreServices>) {
        let cfg = Config::default();
        let state_dir = ws.join(".arah-agent");
        fs::create_dir_all(&state_dir).unwrap();

        let root_ctx = KernelContext::new_root();
        let pipeline = Arc::new(ToolExecutionPipeline::new(None));
        let tape = Arc::new(RwLock::new(TapeStore::new(
            state_dir.join("blobs"),
            64 * 1024,
        )));
        let vfs = Arc::new(InternalVFS::new(ws, Arc::clone(&tape)));
        let ttsr = Arc::new(RwLock::new(TtsrEngine::new()));
        let editor = Arc::new(Mutex::new(HashlineEditor::new(ws).unwrap()));
        let workers = Arc::new(MultiVenvKernelPool::new(ws));
        let dag = Arc::new(OrchestrationDAG::open(state_dir.join("dag.sqlite")).unwrap());
        let continual = Arc::new(RwLock::new(ContinualHarness::open(&state_dir).unwrap()));
        let subagents = Arc::new(
            SubagentSupervisor::new(
                cfg.clone(),
                state_dir.join("sessions"),
                Arc::clone(&pipeline),
                Arc::clone(&tape),
                Arc::clone(&ttsr),
                Some(Arc::clone(&continual)),
            )
            .with_workspace(ws.to_path_buf()),
        );
        let goal_store = Arc::new(RwLock::new(GoalStore::open(ws)));
        let swarm = if with_swarm {
            Some(Arc::new(SwarmCoordinator::new(
                ws,
                Arc::clone(&dag),
                Arc::clone(&subagents),
                Arc::clone(&tape),
                Arc::new(RwLock::new(None)),
            )))
        } else {
            None
        };

        let services = Arc::new(CoreServices {
            workspace: ws.to_path_buf(),
            pipeline,
            vfs,
            tape,
            ttsr,
            editor,
            workers,
            dag,
            continual,
            subagents,
            goal_store,
            provider_factory,
            default_python_override: None,
            swarm,
        });
        root_ctx
            .provide("core.services", Arc::clone(&services))
            .unwrap();

        let mut loader = PluginLoader::new(root_ctx.clone());
        loader.register(Arc::new(CoreBuiltinsPlugin)).unwrap();
        loader.load_selected(&["core".into()], &cfg).await.unwrap();
        (root_ctx, services)
    }

    async fn call_tool(
        pipe: &ToolExecutionPipeline,
        name: &str,
        arguments: Value,
    ) -> arah_types::ToolExecutionResult {
        let snap = pipe.snapshot();
        pipe.execute_one(
            &snap,
            ToolCallRequest {
                call_id: format!("tc_{}", uuid::Uuid::new_v4().simple()),
                name: name.to_string(),
                arguments,
            },
        )
        .await
    }

    #[tokio::test]
    async fn swarm_tool_protocol_guard_worktree_containment_and_e2e_lifecycle() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("workspace");
        let wt = tmp.path().join("worktree_a");
        fs::create_dir_all(ws.join("sub")).unwrap();
        fs::create_dir_all(wt.join("sub")).unwrap();
        fs::write(ws.join("parent_only.txt"), "PARENT_ONLY_TOKEN\n").unwrap();
        fs::write(wt.join("wt_only.txt"), "WORKTREE_ONLY_TOKEN\n").unwrap();
        fs::write(
            wt.join("sub/nested.rs"),
            "pub fn inside_wt() -> i32 { 7 }\n",
        )
        .unwrap();

        let (root_ctx, svc) = mount_core_builtins(&ws, true, None).await;
        let snap = svc.pipeline.snapshot();

        // 1. Unified `swarm` tool is registered with concurrency_safe=false and included in frontier specs.
        let spec = snap
            .get_spec("swarm")
            .expect("swarm tool must be registered");
        assert!(!spec.concurrency_safe);
        assert!(snap.active_specs(true).iter().any(|s| s.name == "swarm"));
        assert!(
            svc.pipeline
                .guard_ids()
                .iter()
                .any(|id| id == "swarm.protocol_guard")
        );

        // 2. End-to-end coordinator lifecycle: init -> post -> read -> status
        let init_res = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "init",
                "goal": "Verify unified swarm tool end-to-end",
                "use_worktrees": false,
                "max_workers": 4
            }),
        )
        .await;
        assert!(init_res.ok, "init failed: {:?}", init_res.error);
        let swarm_id = init_res.output["swarm_id"]
            .as_str()
            .expect("swarm_id string")
            .to_string();
        assert_eq!(init_res.output["status"], "active");

        // Spoofed `author` argument must be completely ignored.
        let post_res = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "post",
                "swarm_id": swarm_id,
                "author": "impersonated_actor",
                "kind": "post",
                "body": "Coordinator kickoff message"
            }),
        )
        .await;
        assert!(post_res.ok, "post failed: {:?}", post_res.error);
        assert_eq!(post_res.output["author"], "coordinator");

        let read_res = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "read",
                "after_seq": 0,
                "limit": 50
            }),
        )
        .await;
        assert!(read_res.ok, "read failed: {:?}", read_res.error);
        let entries = read_res.output["entries"].as_array().unwrap();
        assert!(entries.len() >= 2);
        assert!(
            entries
                .iter()
                .any(|e| e["body"] == "Coordinator kickoff message" && e["author"] == "coordinator")
        );

        let status_res = call_tool(&svc.pipeline, "swarm", json!({ "action": "status" })).await;
        assert!(status_res.ok, "status failed: {:?}", status_res.error);
        assert_eq!(status_res.output["manifest"]["swarm_id"], swarm_id);
        assert_eq!(status_res.output["manifest"]["status"], "active");
        assert!(
            status_res.output["anchor"]
                .as_str()
                .is_some_and(|a| a.contains("<active_swarm"))
        );

        // 3. Inside a scoped swarm worker, protocol_guard blocks privilege escalation & worktree escapes,
        //    while workspace tools transparently resolve against the active worktree.
        let actor_ctx = SwarmActorContext {
            swarm_id: swarm_id.clone(),
            actor: "builder_a".to_string(),
            role: SwarmWorkerRole::Author,
            read_only: false,
            worktree_root: wt.clone(),
            isolation: IsolationMode::GitWorktree,
        };
        let canon_wt = fs::canonicalize(&wt).unwrap();
        let pipe_w = Arc::clone(&svc.pipeline);
        let sid_w = swarm_id.clone();

        scope_swarm_execution(Some(wt.clone()), Some(actor_ctx), async move {
            // Worker blocked from calling coordinator-only swarm actions.
            let spawn_blocked = call_tool(
                &pipe_w,
                "swarm",
                json!({
                    "action": "spawn",
                    "name": "nested_w",
                    "role": "author",
                    "brief": "should be blocked"
                }),
            )
            .await;
            assert!(!spawn_blocked.ok);
            assert_eq!(
                spawn_blocked.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );

            let merge_blocked = call_tool(
                &pipe_w,
                "swarm",
                json!({
                    "action": "merge",
                    "worker": "builder_a"
                }),
            )
            .await;
            assert!(!merge_blocked.ok);
            assert_eq!(
                merge_blocked.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );

            // Even via tool_invoke, swarm.protocol_guard blocks swarm(action="spawn") with blocked_by preserved.
            let inv_blocked = call_tool(
                &pipe_w,
                "tool_invoke",
                json!({
                    "name": "swarm",
                    "arguments": {
                        "action": "spawn",
                        "name": "nested_inv",
                        "role": "author",
                        "brief": "bypass attempt"
                    }
                }),
            )
            .await;
            assert!(!inv_blocked.ok);
            assert_eq!(
                inv_blocked.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );

            // hashline_read / write_file / hashline_edit operate strictly inside the active worktree
            // and block any escape outside worktree_root.
            let hr_ok = call_tool(&pipe_w, "hashline_read", json!({ "path": "wt_only.txt" })).await;
            assert!(
                hr_ok.ok,
                "hashline_read inside wt failed: {:?}",
                hr_ok.error
            );
            assert!(
                hr_ok.output["tagged"]
                    .as_str()
                    .is_some_and(|s| s.contains("WORKTREE_ONLY_TOKEN"))
            );

            let hr_escape = call_tool(
                &pipe_w,
                "hashline_read",
                json!({ "path": "../workspace/parent_only.txt" }),
            )
            .await;
            assert!(!hr_escape.ok);
            assert_eq!(
                hr_escape.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );

            // Worker blocked from running shell_run outside worktree (cwd="/" or cwd="../../").
            let shell_root_escape = call_tool(
                &pipe_w,
                "shell_run",
                json!({
                    "command": "pwd",
                    "cwd": "/"
                }),
            )
            .await;
            assert!(!shell_root_escape.ok);
            assert_eq!(
                shell_root_escape.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );

            let shell_rel_escape = call_tool(
                &pipe_w,
                "shell_run",
                json!({
                    "command": "pwd",
                    "cwd": "../../"
                }),
            )
            .await;
            assert!(!shell_rel_escape.ok);
            assert_eq!(
                shell_rel_escape.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );

            // Worker shell_run default cwd and relative subdir resolve inside the worktree.
            let shell_ok = call_tool(&pipe_w, "shell_run", json!({ "command": "pwd" })).await;
            assert!(
                shell_ok.ok,
                "shell_run in worktree failed: {:?}",
                shell_ok.error
            );
            let pwd_out = fs::canonicalize(
                shell_ok.output["stdout"]
                    .as_str()
                    .unwrap_or_default()
                    .trim(),
            )
            .unwrap();
            assert_eq!(pwd_out, canon_wt);

            let shell_sub = call_tool(
                &pipe_w,
                "shell_run",
                json!({ "command": "pwd", "cwd": "sub" }),
            )
            .await;
            assert!(
                shell_sub.ok,
                "shell_run in sub failed: {:?}",
                shell_sub.error
            );
            let sub_out = fs::canonicalize(
                shell_sub.output["stdout"]
                    .as_str()
                    .unwrap_or_default()
                    .trim(),
            )
            .unwrap();
            assert_eq!(sub_out, canon_wt.join("sub"));

            // grep_search and glob_find automatically operate on the active worktree and block escapes.
            let grep_ok = call_tool(
                &pipe_w,
                "grep_search",
                json!({ "pattern": "WORKTREE_ONLY_TOKEN" }),
            )
            .await;
            assert!(grep_ok.ok, "grep_search failed: {:?}", grep_ok.error);
            assert_eq!(grep_ok.output["count"], 1);
            assert_eq!(grep_ok.output["matches"][0]["path"], "wt_only.txt");

            let grep_escape = call_tool(
                &pipe_w,
                "grep_search",
                json!({ "pattern": "PARENT_ONLY_TOKEN", "subdir": "../workspace" }),
            )
            .await;
            assert!(!grep_escape.ok);
            assert_eq!(
                grep_escape.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );

            let glob_ok = call_tool(&pipe_w, "glob_find", json!({ "pattern": "*.txt" })).await;
            assert!(glob_ok.ok, "glob_find failed: {:?}", glob_ok.error);
            let glob_paths: Vec<&str> = glob_ok.output["paths"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(glob_paths, vec!["wt_only.txt"]);

            let glob_escape = call_tool(
                &pipe_w,
                "glob_find",
                json!({ "pattern": "*.txt", "subdir": "../workspace" }),
            )
            .await;
            assert!(!glob_escape.ok);
            assert_eq!(
                glob_escape.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );

            // batch_read blocks worktree escapes cleanly.
            let batch_escape = call_tool(
                &pipe_w,
                "batch_read",
                json!({ "requests": [{ "path": "../workspace/parent_only.txt" }] }),
            )
            .await;
            assert!(!batch_escape.ok);
            assert_eq!(
                batch_escape.blocked_by.as_deref(),
                Some("swarm.protocol_guard")
            );

            // Worker board post derives author from task-local context, ignoring spoofed author.
            let w_post = call_tool(
                &pipe_w,
                "swarm",
                json!({
                    "action": "post",
                    "swarm_id": sid_w,
                    "author": "coordinator",
                    "kind": "status",
                    "body": "Worker update from worktree"
                }),
            )
            .await;
            assert!(w_post.ok, "worker post failed: {:?}", w_post.error);
            assert_eq!(w_post.output["author"], "builder_a");
        })
        .await;

        // 4. Stop swarm cleanly and verify structured snapshot output.
        let stop_res = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "stop",
                "cleanup_worktrees": true
            }),
        )
        .await;
        assert!(stop_res.ok, "stop failed: {:?}", stop_res.error);
        assert_eq!(stop_res.output["manifest"]["status"], "stopped");

        root_ctx.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn swarm_tool_errors_cleanly_when_uninitialized_and_merge_never_bypasses_verify() {
        let tmp = TempDir::new().unwrap();
        let ws_none = tmp.path().join("no_swarm_ws");
        fs::create_dir_all(&ws_none).unwrap();

        // 1. When svc.swarm is None, swarm tool returns the exact clean error and no protocol guard is added.
        let (ctx_none, svc_none) = mount_core_builtins(&ws_none, false, None).await;
        assert!(
            !svc_none
                .pipeline
                .guard_ids()
                .iter()
                .any(|id| id == "swarm.protocol_guard")
        );
        let uninit = call_tool(&svc_none.pipeline, "swarm", json!({ "action": "status" })).await;
        assert!(!uninit.ok);
        assert!(
            uninit
                .error
                .as_deref()
                .is_some_and(|e| e.contains("swarm coordinator is not initialized in this runtime"))
        );
        ctx_none.dispose().await.unwrap();

        // 2. With SwarmCoordinator initialized: spawn -> wait -> unverified merge blocked -> verify -> merge succeeds!
        let ws = tmp.path().join("swarm_ws");
        fs::create_dir_all(&ws).unwrap();
        let factory: ProviderFactory = Arc::new(|| {
            Ok(Arc::new(MockProvider::new(vec![ModelResponse::text_only(
                "Author completed task cleanly.",
            )])))
        });
        let (ctx, svc) = mount_core_builtins(&ws, true, Some(factory)).await;

        let init_res = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "init",
                "goal": "Prove merge never bypasses verification",
                "use_worktrees": false
            }),
        )
        .await;
        assert!(init_res.ok, "init failed: {:?}", init_res.error);

        let spawn_res = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "spawn",
                "name": "author_one",
                "role": "author",
                "brief": "Complete small task"
            }),
        )
        .await;
        assert!(spawn_res.ok, "spawn failed: {:?}", spawn_res.error);

        let wait_res = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "wait",
                "names": ["author_one"],
                "timeout_s": 30.0
            }),
        )
        .await;
        assert!(wait_res.ok, "wait failed: {:?}", wait_res.error);
        assert_eq!(
            wait_res.output["workers"][0]["status"],
            "finished_unverified"
        );

        // Even if the caller passes `allow_unverified_override: true`, merge MUST remain blocked!
        let merge_blocked = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "merge",
                "worker": "author_one",
                "allow_unverified_override": true
            }),
        )
        .await;
        assert!(!merge_blocked.ok);
        assert!(
            merge_blocked
                .error
                .as_deref()
                .is_some_and(|e| e.contains("proof-carrying merge gate blocked"))
        );

        // Coordinator LLM MUST NOT self-rubber-stamp `swarm(action="verify")` directly.
        let coord_verify_denied = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "verify",
                "worker": "author_one",
                "passed": true,
                "notes": "Coordinator self-approval attempt"
            }),
        )
        .await;
        assert!(!coord_verify_denied.ok);
        assert!(
            coord_verify_denied
                .error
                .as_deref()
                .is_some_and(|e| e.contains("spawn an independent read-only verifier worker")),
            "unexpected coordinator verify error: {:?}",
            coord_verify_denied.error
        );

        // An Author worker MUST ALSO be rejected from calling `swarm(action="verify")`.
        let author_ctx = SwarmActorContext {
            swarm_id: init_res.output["swarm_id"].as_str().unwrap().to_string(),
            actor: "author_two".to_string(),
            role: SwarmWorkerRole::Author,
            read_only: false,
            worktree_root: ws.clone(),
            isolation: IsolationMode::SharedWorkspaceWithLeases,
        };
        let pipe_a = Arc::clone(&svc.pipeline);
        let author_verify_denied =
            scope_swarm_execution(Some(ws.clone()), Some(author_ctx), async move {
                call_tool(
                    &pipe_a,
                    "swarm",
                    json!({
                        "action": "verify",
                        "worker": "author_one",
                        "passed": true,
                        "notes": "Peer author approval attempt"
                    }),
                )
                .await
            })
            .await;
        assert!(!author_verify_denied.ok);

        // Verify from independent verifier context (ignoring spoofed verifier parameter).
        let verifier_ctx = SwarmActorContext {
            swarm_id: init_res.output["swarm_id"].as_str().unwrap().to_string(),
            actor: "verifier_one".to_string(),
            role: SwarmWorkerRole::Verifier,
            read_only: true,
            worktree_root: ws.clone(),
            isolation: IsolationMode::SharedWorkspaceWithLeases,
        };
        let pipe_v = Arc::clone(&svc.pipeline);
        let verify_res = scope_swarm_execution(Some(ws.clone()), Some(verifier_ctx), async move {
            call_tool(
                &pipe_v,
                "swarm",
                json!({
                    "action": "verify",
                    "worker": "author_one",
                    "verifier": "spoofed_verifier",
                    "passed": true,
                    "notes": "Independent verification passed"
                }),
            )
            .await
        })
        .await;
        assert!(verify_res.ok, "verify failed: {:?}", verify_res.error);
        assert_eq!(verify_res.output["verified_by"], "verifier_one");
        assert_eq!(verify_res.output["verified_passed"], true);

        let merge_ok = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "merge",
                "worker": "author_one"
            }),
        )
        .await;
        assert!(
            merge_ok.ok,
            "merge after verify failed: {:?}",
            merge_ok.error
        );

        // Heterogeneous model override spawn records model_override metadata cleanly.
        let model_spawn = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "spawn",
                "name": "explorer_alt",
                "role": "explorer",
                "brief": "Inspect repository layout",
                "model": "mock-fast-tier"
            }),
        )
        .await;
        assert!(
            model_spawn.ok,
            "model override spawn failed: {:?}",
            model_spawn.error
        );
        assert_eq!(model_spawn.output["model_override"], "mock-fast-tier");

        let stop_res = call_tool(&svc.pipeline, "swarm", json!({ "action": "stop" })).await;
        assert!(stop_res.ok);
        ctx.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn python_repl_scopes_worktree_cwd_without_clobbering_parent_kernel() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("parent_ws");
        let wt = tmp.path().join("worker_wt");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&wt).unwrap();

        let (ctx, svc) = mount_core_builtins(&ws, true, None).await;
        let canon_ws = fs::canonicalize(&ws).unwrap();
        let canon_wt = fs::canonicalize(&wt).unwrap();

        let parent_res = call_tool(
            &svc.pipeline,
            "python_repl",
            json!({ "code": "import os; parent_marker = 111; os.path.realpath(os.getcwd())" }),
        )
        .await;
        assert!(
            parent_res.ok,
            "parent python_repl failed: {:?}",
            parent_res.error
        );
        assert_eq!(
            PathBuf::from(parent_res.output["value"].as_str().unwrap_or_default()),
            canon_ws
        );

        let actor_ctx = SwarmActorContext {
            swarm_id: "swarm_py_test".to_string(),
            actor: "builder_py".to_string(),
            role: SwarmWorkerRole::Author,
            read_only: false,
            worktree_root: wt.clone(),
            isolation: IsolationMode::GitWorktree,
        };
        let pipe_w = Arc::clone(&svc.pipeline);
        let wt_res = scope_swarm_execution(Some(wt.clone()), Some(actor_ctx), async move {
            call_tool(
                &pipe_w,
                "python_repl",
                json!({
                    "code": "import os; has_parent = 'parent_marker' in globals(); (os.path.realpath(os.getcwd()), has_parent)"
                }),
            )
            .await
        })
        .await;
        assert!(wt_res.ok, "worktree python_repl failed: {:?}", wt_res.error);
        assert_eq!(
            PathBuf::from(wt_res.output["value"][0].as_str().unwrap_or_default()),
            canon_wt
        );
        assert_eq!(wt_res.output["value"][1], false);

        // Parent kernel still has its variable and original cwd untouched.
        let parent_after = call_tool(
            &svc.pipeline,
            "python_repl",
            json!({ "code": "import os; (os.path.realpath(os.getcwd()), parent_marker)" }),
        )
        .await;
        assert!(parent_after.ok);
        assert_eq!(
            PathBuf::from(parent_after.output["value"][0].as_str().unwrap_or_default()),
            canon_ws
        );
        assert_eq!(parent_after.output["value"][1], 111);

        ctx.dispose().await.unwrap();
        svc.workers.shutdown_all().await.unwrap();
    }

    #[tokio::test]
    async fn goal_set_checklist_alias_grep_bom_and_context_compact_swarm_anchor() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("builtins_ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("bom_file.rs"),
            "\u{feff}pub fn bom_first_line() -> usize { 1 }\npub fn second_line() -> usize { 2 }\n",
        )
        .unwrap();

        let (ctx, svc) = mount_core_builtins(&ws, true, None).await;

        // 1. `goal(action="set_checklist")` works seamlessly as an alias for `update_checklist`.
        let set_goal = call_tool(
            &svc.pipeline,
            "goal",
            json!({ "action": "set", "objective": "Ship clean release" }),
        )
        .await;
        assert!(set_goal.ok, "goal set failed: {:?}", set_goal.error);
        let set_cl = call_tool(
            &svc.pipeline,
            "goal",
            json!({
                "action": "set_checklist",
                "checklist": [
                    { "id": "c1", "description": "Tests pass", "done": false }
                ]
            }),
        )
        .await;
        assert!(set_cl.ok, "goal set_checklist failed: {:?}", set_cl.error);
        assert_eq!(set_cl.output["checklist"][0]["id"], "c1");

        // 2. `grep_search` strips UTF-8 BOM on line 1 so line-1 tag matches HashlineEditor.
        let grep_res = call_tool(
            &svc.pipeline,
            "grep_search",
            json!({ "pattern": "^pub fn bom_first_line" }),
        )
        .await;
        assert!(grep_res.ok, "grep_search failed: {:?}", grep_res.error);
        assert_eq!(grep_res.output["count"], 1);
        let grep_tag = grep_res.output["matches"][0]["tag"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            grep_tag,
            compute_line_tag("pub fn bom_first_line() -> usize { 1 }")
        );

        let edit_res = call_tool(
            &svc.pipeline,
            "hashline_edit",
            json!({
                "path": "bom_file.rs",
                "edits": [{
                    "start_line": 1,
                    "start_tag": grep_tag,
                    "new_lines": ["pub fn bom_first_line() -> usize { 42 }"]
                }]
            }),
        )
        .await;
        assert!(
            edit_res.ok,
            "hashline_edit using grep_search BOM line-1 tag failed: {:?}",
            edit_res.error
        );

        // 3. `context_manage(action="compact_now")` appends `<active_swarm>` anchor when swarm active.
        let sess = Arc::new(RwLock::new(
            arah_core::SessionStore::open_or_create(
                ws.join(".arah-agent/sessions"),
                Some("sess_compact_anchor"),
                "Swarm compaction test",
            )
            .unwrap(),
        ));
        svc.vfs.attach_session(Arc::clone(&sess));

        let init_swarm = call_tool(
            &svc.pipeline,
            "swarm",
            json!({
                "action": "init",
                "goal": "Preserve swarm anchor across compaction",
                "use_worktrees": false
            }),
        )
        .await;
        assert!(init_swarm.ok, "swarm init failed: {:?}", init_swarm.error);

        let compact_res = call_tool(
            &svc.pipeline,
            "context_manage",
            json!({
                "action": "compact_now",
                "summary": "Condensed prior work."
            }),
        )
        .await;
        assert!(
            compact_res.ok,
            "context_manage compact_now failed: {:?}",
            compact_res.error
        );
        let persisted_summary = compact_res.output["summary"].as_str().unwrap_or_default();
        assert!(
            persisted_summary.contains("<active_swarm"),
            "compaction summary must preserve <active_swarm> anchor, got: {persisted_summary}"
        );
        assert!(
            persisted_summary.contains("Preserve swarm anchor across compaction"),
            "compaction summary must include active swarm goal, got: {persisted_summary}"
        );

        let stop_res = call_tool(&svc.pipeline, "swarm", json!({ "action": "stop" })).await;
        assert!(stop_res.ok);
        ctx.dispose().await.unwrap();
    }
}
