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
                            "path": { "type": "string", "description": "Workspace-relative file path" },
                            "edits": {
                                "type": "array",
                                "description": "Non-overlapping line-range edits anchored by [N#TAG] tags from hashline_read or grep_search",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "start_line": { "type": "integer", "description": "1-based start line number" },
                                        "start_tag": { "type": "string", "description": "4-hex BLAKE2s tag for start_line" },
                                        "end_line": { "type": "integer", "description": "Optional 1-based inclusive end line (defaults to start_line)" },
                                        "end_tag": { "type": "string", "description": "Optional 4-hex tag for end_line" },
                                        "new_lines": {
                                            "type": "array",
                                            "items": { "type": "string" },
                                            "description": "Replacement lines (empty array deletes the span)"
                                        }
                                    },
                                    "required": ["start_line", "start_tag", "new_lines"]
                                }
                            }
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

        // 3d. grep_search (native Rust concurrency-safe regex search returning & recording Hashline-ready [N#TAG] hits)
        {
            let ws = svc.workspace.clone();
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
                    let ws = ws.clone();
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
                        let mut seen_records: Vec<(String, usize, String)> = Vec::new();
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
                        });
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
                        let k = workers.get_or_spawn(name, None, BTreeMap::new()).await?;
                        let res = k.exec(code, timeout_s).await?;
                        Ok(serde_json::to_value(res)?)
                    })
                }),
            )?;
        }

        // 5. shell_run (FreeHand model-set timeout 1..=86400s, UI description, 40K middle-truncate spill)
        {
            let ws = svc.workspace.clone();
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
                            "timeout_s": { "type": "number", "description": "Seconds before kill (1..=86400, default 120)" },
                            "description": { "type": "string", "description": "Short 5-10 word UI activity summary" }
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
                            .unwrap_or(120.0)
                            .clamp(1.0, 86_400.0);
                        let mut out = LocalComputeDriver.run_command(cmd, &ws, timeout_s).await?;
                        let mut saved_output_path: Option<String> = None;
                        const MAX_SHELL_COMBINED_CHARS: usize = 32_000;
                        let stdout_chars = out.stdout.chars().count();
                        let stderr_chars = out.stderr.chars().count();
                        if stdout_chars.saturating_add(stderr_chars) > MAX_SHELL_COMBINED_CHARS {
                            let out_dir = ws.join(".arah-agent").join("outputs");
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
