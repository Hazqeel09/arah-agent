//! `ArahPlugin` (`id = "arah"`): 100% lossless bridge for `../arah` v1.2.0 (`01ef76f`):
//! - OS-process-isolated Author vs Verifier `ActorSandbox` inside `../arah/.venv`
//! - 36-tool `ArahMCPServer` lifecycle bridge (`ProcedureLibrary.default_library()`,
//!   `notifications/initialized`, `ping`)
//! - Live `ArahDirector` combining `ProcedureLibrary.match()` + `matched_guardrails()`
//!   (including `guard-default-redundant-correlated-compute`),
//!   `arah.fb.correlated_portfolio_bounds`, and Smith's rule
//! - Live sealed Verifier `ReportGuard`, `ProtocolSpec` verifier, anytime-valid sequential
//!   e-processes (`grapa`, `empirical_bernstein`, `self_normalized`, `e_bh`, `e_bonferroni`,
//!   `e_closure`, `OnlineEController`), capacity diagnosis, bandit priors (`UCB1` / `Hedge`),
//!   and regression bisection
//! - Full v1.2.0 native tool suite: workspace-scoped `PredictionCache`, pre-registered
//!   experiment planner with `TapeStore` non-Markov drops, formal tensor-kernel verifier,
//!   zero-SGD float64 solvers, evaluation/DP/game-theory/Mallows auditors, taped pebbling
//!   with Rust `TapeGraphIR::compute_pebble_bounds` cross-checks, transfer & surgery
//!   auditors (Plato's Key chaining, dark-memory unlocking, MXFP block dequantization),
//!   and CycloneDX ML-BOM / in-toto / DSSE / claim-graph provenance exporters
//! - Monotonic guards (`arah.require_director`, `arah.ban_donor_vendoring`,
//!   `arah.strict_training_free`, `arah.require_experiment_plan_for_compute`,
//!   `arah.require_report_guard`), TTSR rules, and `arah://` VFS resources

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, RwLock};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};

use arah_config::Config;
use arah_core::{GuardVerdict, ToolExecutionPipeline, ToolSpec, TtsrRuleSpec, TtsrSeverity};
use arah_kernel::{KernelContext, Plugin};
use arah_runtime::{ActorSandbox, default_python_executable, detect_sibling_venv_python};
use arah_tape::{
    ChainSpec, GrabSite, MultiGrabTransfer, NodeSpec, TapeGraphIR, TapeSlot, TapeStore,
    verify_tape_graph,
};
use arah_types::{
    ArahError, ChainDeclaration, DeterminismClass, PluginManifest, Result, ToolCallRequest,
    Variance,
};

use crate::core_builtins::CoreServices;

/// Maximum safetensors header / index JSON size inspected in pure Rust (64 MiB).
const MAX_DONOR_HEADER_BYTES: u64 = 64 * 1024 * 1024;

/// Shared live Arah runtime handle exposed to downstream plugins (like `SynergyPlugin`).
pub struct ArahServiceHandle {
    pub python_executable: PathBuf,
    pub sandbox: Arc<ActorSandbox>,
    pub journal_path: PathBuf,
    pub prediction_cache_dir: PathBuf,
    pub director_consulted: Arc<AtomicBool>,
    pub experiment_plan_consulted: Arc<AtomicBool>,
    pub sealed_report_rendered: Arc<AtomicBool>,
}

impl ArahServiceHandle {
    pub fn append_journal(&self, event: &str, payload: &Value) -> Result<()> {
        if let Some(parent) = self.journal_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.journal_path)?;
        let line = serde_json::to_string(&json!({
            "event": event,
            "payload": payload,
        }))?;
        writeln!(f, "{line}")?;
        f.flush()?;
        Ok(())
    }
}

pub struct ArahPlugin;

#[async_trait]
impl Plugin for ArahPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "arah".into(),
            name: "Arah Scientific Authoring Harness".into(),
            version: "1.2.0".into(),
            description: "OS-isolated Author/Verifier sandbox, 36-tool Arah v1.2.0 MCP bridge with ProcedureLibrary.default_library(), guardrail Director, sealed ReportGuard, PredictionCache, experiment planner, formal kernel verifier, zero-SGD solvers, taped pebbling, transfer/surgery auditors, and provenance exporters.".into(),
            requires: vec!["core.services".into(), "core".into()],
            optional_requires: vec![],
            provides: vec!["arah.service".into()],
            chains: vec!["arah.author".into(), "arah.verifier".into()],
            isolated_services: vec![],
        }
    }

    fn chains(&self) -> Vec<ChainDeclaration> {
        vec![
            ChainDeclaration {
                chain_id: "arah.author".into(),
                variance: Variance::Covariant,
                determinism: DeterminismClass::Stochastic,
                description: "Author exploration, Arah Director ranking, PredictionCache, zero-SGD solvers, and 36-tool MCP authoring chain.".into(),
            },
            ChainDeclaration {
                chain_id: "arah.verifier".into(),
                variance: Variance::Contravariant,
                determinism: DeterminismClass::Deterministic,
                description: "OS-isolated sealed Verifier holding Claim/Holdout/LedgerRecord/ReportGuard tokens, formal kernel certificates, sequential e-processes, and provenance exporters.".into(),
            },
        ]
    }

    async fn mount(&self, ctx: &KernelContext, config: &Config) -> Result<()> {
        let svc = ctx.require::<CoreServices>("core.services", true)?;
        let arah_py =
            detect_sibling_venv_python(&svc.workspace, &config.arah.python_executable, &["arah"])
                .unwrap_or_else(default_python_executable);

        let sandbox = Arc::new(ActorSandbox::new(&arah_py, &svc.workspace)?);
        let journal_path = svc
            .workspace
            .join(".arah-agent")
            .join("arah_run_journal.jsonl");
        let prediction_cache_dir = resolve_workspace_subpath(
            &svc.workspace,
            &config.arah.prediction_cache_dir,
            ".arah-agent/prediction_cache",
        );

        let handle = Arc::new(ArahServiceHandle {
            python_executable: arah_py.clone(),
            sandbox: Arc::clone(&sandbox),
            journal_path,
            prediction_cache_dir,
            director_consulted: Arc::new(AtomicBool::new(false)),
            experiment_plan_consulted: Arc::new(AtomicBool::new(false)),
            sealed_report_rendered: Arc::new(AtomicBool::new(false)),
        });

        let pipe = Arc::clone(&svc.pipeline);

        register_existing_arah_tools(&pipe, &handle, &svc.workspace, config)?;
        register_v12_arah_tools(&pipe, &handle, &svc.tape, &svc.workspace, config)?;
        register_arah_guards(&pipe, &handle, &svc.workspace, config)?;
        register_arah_vfs(&svc, &handle)?;
        register_arah_ttsr(&svc);

        ctx.provide("arah.service", handle)?;

        let sb_clean = Arc::clone(&sandbox);
        let pipe_clean = Arc::clone(&svc.pipeline);
        let vfs_clean = Arc::clone(&svc.vfs);
        let ttsr_clean = Arc::clone(&svc.ttsr);
        ctx.on_dispose(Arc::new(move || {
            let sb_clean = Arc::clone(&sb_clean);
            let pipe_clean = Arc::clone(&pipe_clean);
            let vfs_clean = Arc::clone(&vfs_clean);
            let ttsr_clean = Arc::clone(&ttsr_clean);
            Box::pin(async move {
                pipe_clean.unregister_owner("arah");
                vfs_clean.unregister_scheme("arah");
                if let Ok(mut t) = ttsr_clean.write() {
                    t.unregister_owner("arah");
                }
                sb_clean.shutdown().await?;
                Ok(())
            })
        }))?;
        Ok(())
    }
}

fn resolve_workspace_subpath(workspace: &Path, raw: &str, default_rel: &str) -> PathBuf {
    let trimmed = raw.trim();
    let rel = if trimmed.is_empty() {
        default_rel
    } else {
        trimmed
    };
    let p = Path::new(rel);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace.join(p)
    }
}

fn build_py_script(args: &Value, body: &str) -> Result<String> {
    let args_json = serde_json::to_string(args)?;
    Ok(format!(
        "import json\n_inp = json.loads({args_json:?})\n{body}"
    ))
}

fn build_py_script_with_dir(args: &Value, cache_dir: &Path, body: &str) -> Result<String> {
    let args_json = serde_json::to_string(args)?;
    let dir_str = cache_dir.display().to_string();
    Ok(format!(
        "import json\n_inp = json.loads({args_json:?})\n_cache_dir = {dir_str:?}\n{body}"
    ))
}

// ---------------------------------------------------------------------------
// Core 12 existing Arah tools (upgraded to full Arah v1.2.0 parity)
// ---------------------------------------------------------------------------

fn register_existing_arah_tools(
    pipe: &Arc<ToolExecutionPipeline>,
    handle: &Arc<ArahServiceHandle>,
    workspace: &Path,
    config: &Config,
) -> Result<()> {
    // 1. arah_mcp_list (36-tool ArahMCPServer v1.2.0 with ProcedureLibrary.default_library())
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_mcp_list".into(),
                description: "List all 36 v1.2.0 tools exposed by arah.src_comp.mcp_server.ArahMCPServer initialized with ProcedureLibrary.default_library().".into(),
                parameters: json!({ "type": "object", "properties": {} }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |_| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = r#"
from arah.src_comp.mcp_server import ArahMCPServer
from arah.src_comp.procedures import ProcedureLibrary
if "_arah_mcp" not in globals() or not getattr(_arah_mcp.procedure_library, "procedures", ()):
    _arah_mcp = ArahMCPServer(procedure_library=ProcedureLibrary.default_library())
resp = _arah_mcp.handle_request({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})
tools = resp.get("result", {}).get("tools", [])
{"count": len(tools), "tool_names": [t["name"] for t in tools], "tools": tools}
"#;
                    let res = h.sandbox.exec_author(code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_mcp_list",
                            res.traceback.as_deref(),
                        ));
                    }
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 2. arah_mcp_call (36-tool ArahMCPServer v1.2.0 + ProcedureLibrary.default_library() + plan tracking)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_mcp_call".into(),
                description: "Invoke any of the 36 v1.2.0 ArahMCPServer tools or JSON-RPC methods with ProcedureLibrary.default_library() and MCP lifecycle bridging (notifications/* and ping).".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "method": { "type": "string", "description": "JSON-RPC method (default: tools/call)" },
                        "tool_name": { "type": "string" },
                        "arguments": { "type": "object" }
                    }
                }),
                concurrency_safe: false,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let method = args
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("tools/call");
                    if method.starts_with("notifications/") {
                        return Ok(json!({ "acknowledged": true, "notification": method }));
                    }
                    if method == "ping" {
                        return Ok(json!({ "pong": true }));
                    }
                    let tool_name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
                    let tool_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                    let req_payload = json!({
                        "method": method,
                        "tool_name": tool_name,
                        "arguments": tool_args,
                    });
                    let code = build_py_script(
                        &req_payload,
                        r#"
from arah.src_comp.mcp_server import ArahMCPServer
from arah.src_comp.procedures import ProcedureLibrary
if "_arah_mcp" not in globals() or not getattr(_arah_mcp.procedure_library, "procedures", ()):
    _arah_mcp = ArahMCPServer(procedure_library=ProcedureLibrary.default_library())
if _inp["method"] == "tools/call":
    _rpc = {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": _inp["tool_name"], "arguments": _inp["arguments"]}}
else:
    _rpc = {"jsonrpc": "2.0", "id": 2, "method": _inp["method"], "params": _inp["arguments"]}
_arah_mcp.handle_request(_rpc)
"#,
                    )?;
                    let res = h.sandbox.exec_author(&code, 60.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_mcp_call",
                            res.traceback.as_deref(),
                        ));
                    }
                    if method == "tools/call"
                        && tool_name == "arah_plan_next_experiment"
                        && res.value.get("error").is_none()
                        && res
                            .value
                            .get("result")
                            .and_then(|r| r.get("isError"))
                            .and_then(Value::as_bool)
                            != Some(true)
                    {
                        if mcp_experiment_plan_approves_compute(&res.value) {
                            h.experiment_plan_consulted.store(true, Ordering::SeqCst);
                        }
                        let _ = h.append_journal("mcp_plan_next_experiment", &res.value);
                    }
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 3. arah_director_rank (live ProcedureLibrary.match() + matched_guardrails() + correlated_portfolio_bounds + Smith rule)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_director_rank".into(),
                description: "Rank candidate edits/models using live Arah v1.2.0 ProcedureLibrary positive procedures & negative guardrails (including guard-default-redundant-correlated-compute), correlated_portfolio_bounds, and Smith's gain/cost rule.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "fault_pattern": {
                            "type": "string",
                            "description": "Fault pattern key. Built-in patterns: causal_to_bidirectional_metamorphosis, multimodal_to_specialized_excision, few_pair_platonic_modality_bridge, cross_model_dark_memory_unlock, data_starved_classification, high_ece_miscalibration, representation_sink_collapse, localized_class_confusion, multiclass_nll_optimization, capacity_rank_starved, redundant_sublayer_depth, correlated_model_ensemble, high_sign_epistasis, robotics_linear_stabilization, multi_donor_imprint, regime_shift_brittleness, domain_shift_prior_anchored_map, inductive_null_space_confounder_centering, high_dim_ledoit_wolf_shrinkage. Unrecognized descriptions automatically fall back to fuzzy keyword matching."
                        },
                        "capacity_verdict": { "type": "string", "description": "Optional CapacityVerdict string for DiagnosticPrecondition matching" },
                        "causal_share": { "type": "number", "description": "Optional causal share in [0, 1] for DiagnosticPrecondition matching" },
                        "epistasis_ratio": { "type": "number", "description": "Optional non-negative epistasis ratio for DiagnosticPrecondition matching" },
                        "candidates": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string" },
                                    "edit_family": { "type": "string" },
                                    "expected_gain": { "type": "number" },
                                    "cost": { "type": "number" },
                                    "hit_prob": { "type": "number" }
                                }
                            }
                        },
                        "pairwise_corr": { "type": "number" },
                        "total_budget_k": { "type": "integer" }
                    },
                    "required": ["candidates"]
                }),
                concurrency_safe: false,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
import re
from arah import ProcedureLibrary
from arah import fb as _afb

_FUZZY_STOP_WORDS = frozenset({
    "to", "of", "in", "on", "for", "and", "or", "the", "a", "an", "with", "from", "by", "into",
})

def _tokenize_fault(text):
    return [
        t for t in re.findall(r"[a-z0-9]+", str(text or "").lower())
        if len(t) >= 2 and t not in _FUZZY_STOP_WORDS
    ]

def _fuzzy_match_library(_lib, _fault):
    _q_tokens = _tokenize_fault(_fault)
    if not _q_tokens:
        return [], []
    _q_set = set(_q_tokens)
    _scored = []
    for _p in getattr(_lib, "procedures", ()):
        _fp = str(getattr(getattr(_p, "precondition", None), "fault_pattern", "") or "")
        _name = str(getattr(_p, "name", "") or "")
        _pid = str(getattr(_p, "procedure_id", "") or "")
        _pipe = [str(s) for s in getattr(_p, "edit_pipeline", ())]
        _checks = [str(c) for c in getattr(_p, "preservation_checks", ())]
        _fams = [str(f) for f in getattr(_p, "verified_families", ())]
        _reason = str(getattr(_p, "guardrail_reason", "") or "")
        _primary_toks = set(_tokenize_fault(_fp) + _tokenize_fault(_name))
        _secondary_toks = set(
            _tokenize_fault(_pid)
            + _tokenize_fault(" ".join(_pipe))
            + _tokenize_fault(" ".join(_checks))
            + _tokenize_fault(" ".join(_fams))
            + _tokenize_fault(_reason)
        )
        _score = 0.0
        for _qt in _q_set:
            if _qt in _primary_toks:
                _score += 2.0
            elif _qt in _secondary_toks:
                _score += 1.0
            else:
                _best_partial = 0.0
                for _pt in _primary_toks:
                    if len(_qt) >= 4 and len(_pt) >= 4 and (
                        _qt in _pt or _pt in _qt or _qt[:4] == _pt[:4]
                    ):
                        _best_partial = max(_best_partial, 1.2)
                for _st in _secondary_toks:
                    if len(_qt) >= 4 and len(_st) >= 4 and (
                        _qt in _st or _st in _qt or _qt[:4] == _st[:4]
                    ):
                        _best_partial = max(_best_partial, 0.6)
                _score += _best_partial
        if _score > 0.0:
            _norm_score = _score / float(max(1, len(_q_set)))
            _is_guard = bool(getattr(_p, "is_negative_guardrail", False))
            _scored.append((_norm_score, _is_guard, float(getattr(_p, "success_rate", 0.0)), _pid, _fp, _p))
    _scored.sort(key=lambda item: (-item[0], 1 if item[1] else 0, -item[2], item[3]))
    _top = _scored[:5]
    _fuzzy = []
    _suggested = []
    _seen_fp = set()
    for _norm_score, _is_guard, _sr, _pid, _fp, _p in _top:
        if _fp and _fp != "*" and _fp not in _seen_fp:
            _seen_fp.add(_fp)
            _suggested.append(_fp)
        _fuzzy.append({
            "procedure_id": _pid,
            "name": str(getattr(_p, "name", "")),
            "fault_pattern": _fp,
            "is_negative_guardrail": _is_guard,
            "edit_pipeline": list(getattr(_p, "edit_pipeline", ())),
            "preservation_checks": list(getattr(_p, "preservation_checks", ())),
            "success_rate": _sr,
            "verified_families": list(getattr(_p, "verified_families", ())),
            "guardrail_reason": getattr(_p, "guardrail_reason", None),
            "match_score": round(_norm_score, 4),
        })
    return _fuzzy, _suggested

def _arah_director_rank(_inp):
    _fault = str(_inp.get("fault_pattern", "") or "").strip()
    _cands = list(_inp.get("candidates", []))
    _rho = float(_inp.get("pairwise_corr", 0.35))
    _budget = int(_inp.get("total_budget_k", max(1, len(_cands))))

    _sig = {}
    if _fault:
        _sig["fault_pattern"] = _fault
    if _inp.get("capacity_verdict") is not None and str(_inp["capacity_verdict"]).strip():
        _sig["capacity_verdict"] = str(_inp["capacity_verdict"]).strip()
    if _inp.get("causal_share") is not None:
        _sig["causal_share"] = float(_inp["causal_share"])
    if _inp.get("epistasis_ratio") is not None:
        _sig["epistasis_ratio"] = float(_inp["epistasis_ratio"])

    _lib = ProcedureLibrary.default_library()
    _available_fault_patterns = sorted({
        str(p.precondition.fault_pattern)
        for p in getattr(_lib, "procedures", ())
        if str(getattr(getattr(p, "precondition", None), "fault_pattern", "") or "") not in ("", "*")
    })
    _matched_procs = _lib.match(_sig) if _sig.get("fault_pattern") else ()
    _matched_guards = _lib.matched_guardrails(_sig) if _sig.get("fault_pattern") else ()
    _fuzzy_procs = []
    _suggested_fault_patterns = []
    if _fault and len(_matched_procs) == 0:
        _fuzzy_procs, _suggested_fault_patterns = _fuzzy_match_library(_lib, _fault)

    _blocked_exact = {}
    _blocked_steps = {}
    for _g in _matched_guards:
        _reason = getattr(_g, "guardrail_reason", None) or getattr(_g, "name", "blocked_by_guardrail")
        _pid = str(getattr(_g, "procedure_id", "")).strip().lower()
        _name = str(getattr(_g, "name", "")).strip().lower()
        if _pid:
            _blocked_exact[_pid] = str(_reason)
        if _name:
            _blocked_exact[_name] = str(_reason)
        for _step in getattr(_g, "edit_pipeline", ()):
            _st = str(_step).strip().lower()
            if _st:
                _blocked_exact[_st] = str(_reason)
                _blocked_steps[_st] = str(_reason)

    _fuzzy_guardrail_warnings = []
    if len(_matched_procs) == 0 and len(_matched_guards) == 0:
        for _fp_item in _fuzzy_procs:
            if not _fp_item.get("is_negative_guardrail"):
                continue
            _score = float(_fp_item.get("match_score", 0.0))
            if _score < 1.0:
                continue
            _pid_raw = str(_fp_item.get("procedure_id", "")).strip()
            _name_raw = str(_fp_item.get("name", "")).strip()
            _raw_reason = _fp_item.get("guardrail_reason") or _name_raw or "blocked_by_fuzzy_guardrail"
            _reason = f"[fuzzy guardrail {_pid_raw} (score={_score:.2f})]: {_raw_reason}"
            _fuzzy_guardrail_warnings.append({
                "procedure_id": _pid_raw,
                "name": _name_raw,
                "fault_pattern": str(_fp_item.get("fault_pattern", "")),
                "match_score": _score,
                "edit_pipeline": list(_fp_item.get("edit_pipeline") or ()),
                "guardrail_reason": _reason,
            })
            _pid_l = _pid_raw.lower()
            _name_l = _name_raw.lower()
            if _pid_l and _pid_l not in _blocked_exact:
                _blocked_exact[_pid_l] = _reason
            if _name_l and _name_l not in _blocked_exact:
                _blocked_exact[_name_l] = _reason
            for _step in _fp_item.get("edit_pipeline") or ():
                _st = str(_step).strip().lower()
                if _st:
                    _blocked_exact.setdefault(_st, _reason)
                    _blocked_steps.setdefault(_st, _reason)

    _ranked = []
    _hit_probs = []
    for _c in _cands:
        _cid = str(_c.get("id", "cand"))
        _fam = str(_c.get("edit_family", _cid))
        _gain = float(_c.get("expected_gain", 0.0))
        _cost = max(1e-9, float(_c.get("cost", 1.0)))
        _p = min(0.999, max(0.001, float(_c.get("hit_prob", 0.5))))
        _hit_probs.append(_p)
        _fam_l = _fam.strip().lower()
        _block_reason = _blocked_exact.get(_fam_l)
        if _block_reason is None:
            for _bf, _br in _blocked_steps.items():
                if _fam_l == _bf or (len(_bf) >= 6 and _bf in _fam_l):
                    _block_reason = _br
                    break
        _is_blocked = _block_reason is not None
        _smith = _gain / _cost
        _ranked.append({
            "id": _cid,
            "edit_family": _fam,
            "expected_gain": _gain,
            "cost": _cost,
            "smith_score": _smith,
            "blocked_by_guardrail": _is_blocked,
            "guardrail_reason": _block_reason,
        })

    # Unblocked candidates always rank strictly ahead of guardrail-blocked candidates
    _ranked.sort(key=lambda r: (1 if r["blocked_by_guardrail"] else 0, -r["smith_score"]))

    _pbound = _afb.correlated_portfolio_bounds(
        _hit_probs if _hit_probs else [0.5],
        _rho,
        total_budget_k=_budget,
    )
    return {
        "fault_pattern": _fault,
        "diagnostic_signature": _sig,
        "matched_procedures": [
            {
                "procedure_id": str(p.procedure_id),
                "name": str(p.name),
                "edit_pipeline": list(p.edit_pipeline),
                "preservation_checks": list(p.preservation_checks),
                "success_rate": float(p.success_rate),
                "verified_families": list(p.verified_families),
                "mean_eval_cost_ratio": float(p.mean_eval_cost_ratio),
            }
            for p in _matched_procs
        ],
        "matched_guardrails": [
            {
                "procedure_id": str(g.procedure_id),
                "name": str(g.name),
                "edit_pipeline": list(g.edit_pipeline),
                "preservation_checks": list(g.preservation_checks),
                "guardrail_reason": g.guardrail_reason,
            }
            for g in _matched_guards
        ],
        "matched_guardrail_ids": [str(g.procedure_id) for g in _matched_guards],
        "fuzzy_matched_procedures": _fuzzy_procs,
        "fuzzy_guardrail_warnings": _fuzzy_guardrail_warnings,
        "suggested_fault_patterns": _suggested_fault_patterns,
        "available_fault_patterns": _available_fault_patterns,
        "ranked": _ranked,
        "recommended": _ranked[0]["id"] if _ranked and not _ranked[0]["blocked_by_guardrail"] else None,
        "effective_independent_k": float(_pbound.k_eff),
        "correlation_discount": float(getattr(_pbound, "correlation_discount", 1.0)),
    }

_arah_director_rank(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_author(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_director_rank",
                            res.traceback.as_deref(),
                        ));
                    }
                    let has_candidates = args
                        .get("candidates")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    let matched_real_proc = res
                        .value
                        .get("matched_procedures")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                        || res
                            .value
                            .get("matched_guardrails")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty());
                    if has_candidates || matched_real_proc {
                        h.director_consulted.store(true, Ordering::SeqCst);
                    }
                    let _ = h.append_journal("director_rank", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 4. arah_verifier_init (runs inside separate Verifier OS PID)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_verifier_init".into(),
                description: "Initialize isolated Verifier OS process state, prove distinct Author/Verifier PIDs, and build epoch brief.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "epoch": { "type": "integer" },
                        "objective": { "type": "string" }
                    }
                }),
                concurrency_safe: false,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let (a_pid, v_pid) = h.sandbox.verify_distinct_pids().await?;
                    let epoch = args.get("epoch").and_then(Value::as_u64).unwrap_or(1);
                    let obj = args
                        .get("objective")
                        .and_then(Value::as_str)
                        .unwrap_or("verified_run");
                    let init_payload = json!({ "epoch": epoch, "objective": obj });
                    let code = build_py_script(
                        &init_payload,
                        r#"
import os, arah
from arah.run import build_epoch_brief
_verifier_state = {"epoch": int(_inp["epoch"]), "objective": str(_inp["objective"]), "records": []}
{
    "verifier_pid": os.getpid(),
    "arah_version": getattr(arah, "__version__", "unknown"),
    "has_build_epoch_brief": callable(build_epoch_brief),
    "epoch": int(_inp["epoch"]),
    "objective": str(_inp["objective"]),
}
"#,
                    )?;
                    let res = h.sandbox.exec_verifier_sanitized(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_verifier_init",
                            res.traceback.as_deref(),
                        ));
                    }
                    let mut out = res.value;
                    out["author_pid"] = json!(a_pid);
                    out["distinct_os_processes"] = json!(a_pid != v_pid);
                    let _ = h.append_journal("verifier_init", &out);
                    Ok(out)
                })
            }),
        )?;
    }

    // 5. arah_verifier_render_report (live sealed ReportGuard inside Verifier OS PID)
    {
        let h = Arc::clone(handle);
        let ws = workspace.to_path_buf();
        pipe.register_tool(
            ToolSpec {
                name: "arah_verifier_render_report".into(),
                description: "Bind & verify an artifact claim inside the sealed Verifier OS process and render through arah.ReportGuard with optional WSP-12, control receipts, exposure verification, and config carryover enforcement.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "claim_id": { "type": "string" },
                        "statement": { "type": "string" },
                        "artifact_payload": { "type": "object" },
                        "field_path": { "type": "string" },
                        "config_digest": { "type": "string" },
                        "controls_present": { "type": "array", "items": { "type": "string" } },
                        "required_controls": { "type": "array", "items": { "type": "string" } },
                        "control_receipts": { "type": "object", "description": "Optional mapping of control_name -> {passed, config_digest, receipt_digest}" },
                        "exposure_label": { "type": "string", "description": "Exposure label for LedgerRecord (default: 'observed')" },
                        "exposure_receipt": { "description": "Optional exposure receipt: saved ExposureLedger path, sealed verifier global name, or receipt forwarded to LedgerRecord.from_artifact_claim" },
                        "exposure_panel": { "type": "string", "description": "Optional panel name for exposure receipt verification in LedgerRecord.from_artifact_claim" },
                        "require_wsp12": { "type": "boolean", "description": "Require mandatory WSP-12 disclosure checklist to pass" },
                        "wsp12_metadata": { "type": "object", "description": "Optional WSP-12 disclosure checklist metadata mapping" },
                        "require_verified_exposure": { "type": "boolean", "description": "Require verified exposure receipt for strong exposure labels" },
                        "cited_weights": { "type": "array", "items": { "type": "string" } },
                        "shipped_config_digest": { "type": "string", "description": "Optional 64-hex shipped config digest verified against config_digest" },
                        "error_bound": { "type": "number", "description": "Optional numeric error bound for Claim" },
                        "exactness": { "type": "string", "description": "exact | approximate | empirical (default: empirical)" },
                        "template": { "type": "string" }
                    },
                    "required": ["claim_id", "statement", "artifact_payload", "field_path", "config_digest"]
                }),
                concurrency_safe: false,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                let ws = ws.clone();
                Box::pin(async move {
                    let mut sanitized_args = args.clone();
                    if let Some(obj) = sanitized_args.as_object_mut() {
                        obj.remove("_exposure_receipt_file_path");
                        if let Some(Value::String(raw_rcpt)) = obj.get("exposure_receipt").cloned() {
                            let trimmed = raw_rcpt.trim();
                            if !trimmed.is_empty() && !trimmed.starts_with('{') {
                                if is_python_ident(trimmed) {
                                    if ws.join(trimmed).symlink_metadata().is_ok() {
                                        let resolved =
                                            resolve_workspace_path_contained(&ws, trimmed)?;
                                        obj.insert(
                                            "_exposure_receipt_file_path".into(),
                                            json!(resolved.display().to_string()),
                                        );
                                    }
                                } else {
                                    let resolved = resolve_workspace_path_contained(&ws, trimmed)?;
                                    obj.insert(
                                        "_exposure_receipt_file_path".into(),
                                        json!(resolved.display().to_string()),
                                    );
                                }
                            }
                        }
                    }
                    let code = build_py_script(
                        &sanitized_args,
                        r#"
import os
import arah
from arah.claim.artifact import bind_artifact_claim, verify_artifact_claim
from arah.claim.report import LedgerRecord

def _arah_render_report(_inp):
    _cid = str(_inp["claim_id"])
    _stmt = str(_inp["statement"])
    _payload = _inp["artifact_payload"]
    _fpath = str(_inp["field_path"])
    _cdig = str(_inp["config_digest"])
    _ctrl_p = tuple(_inp.get("controls_present", ["matched_random"]))
    _ctrl_r = tuple(_inp.get("required_controls", ["matched_random"]))
    _ctrl_rcpts = _inp.get("control_receipts")
    _cited_w = tuple(_inp.get("cited_weights") or ())
    _shipped_dig = _inp.get("shipped_config_digest")
    _err_bound = None if _inp.get("error_bound") is None else float(_inp["error_bound"])
    _exactness = str(_inp.get("exactness") or "empirical")

    _ac = bind_artifact_claim(
        _cid,
        _stmt,
        _payload,
        _fpath,
        config_digest=_cdig,
        exactness=_exactness,
        controls_present=_ctrl_p,
        required_controls=_ctrl_r,
        cited_weights=_cited_w,
        shipped_config_digest=_shipped_dig,
        error_bound=_err_bound,
        control_receipts=_ctrl_rcpts,
    )
    _verified = bool(
        verify_artifact_claim(
            _ac,
            _payload,
            shipped_config_digest=_shipped_dig,
            control_receipts=_ctrl_rcpts,
        )
    )
    _exp_label = str(_inp.get("exposure_label") or "observed")
    _exp_rcpt_raw = _inp.get("exposure_receipt")
    _exp_rcpt_file = _inp.get("_exposure_receipt_file_path")
    _exp_panel = _inp.get("exposure_panel")
    _exp_rcpt = _exp_rcpt_raw
    if isinstance(_exp_rcpt_raw, str):
        if _exp_rcpt_raw in globals():
            _exp_rcpt = globals()[_exp_rcpt_raw]
        elif isinstance(_exp_rcpt_file, str) and os.path.exists(_exp_rcpt_file):
            from arah.meter import ExposureLedger
            _exp_rcpt = ExposureLedger.load(_exp_rcpt_file)
    _rec = LedgerRecord.from_artifact_claim(
        _cid,
        _ac,
        exposure_label=_exp_label,
        exposure_receipt=_exp_rcpt,
        exposure_panel=_exp_panel,
    )
    _tpl = str(_inp.get("template") or "")
    if not _tpl:
        _tpl = "Claim " + _cid + ": {{record:" + _cid + "." + _fpath + "}}"
    _req_wsp12 = bool(_inp.get("require_wsp12", False))
    _wsp12_meta = _inp.get("wsp12_metadata")
    _req_vexp = bool(_inp.get("require_verified_exposure", False))
    _guard = arah.ReportGuard([_rec])
    _rendered = _guard.render(
        _tpl,
        declared_claims=[_cid],
        require_wsp12=_req_wsp12,
        wsp12_metadata=_wsp12_meta,
        require_verified_exposure=_req_vexp,
    )
    globals()["_verifier_last_report_guard"] = _guard
    return {
        "claim_id": _cid,
        "claim_status": str(getattr(_ac.claim.status, "value", _ac.claim.status)),
        "exactness": str(getattr(_ac.claim.exactness, "value", _ac.claim.exactness)),
        "verified": _verified,
        "artifact_digest": _ac.artifact_digest,
        "config_digest": _ac.config_digest,
        "observed_value": _ac.observed_value,
        "exposure_label": _exp_label,
        "exposure_verified": bool(getattr(_rec, "exposure_verified", False)),
        "report_digest": str(getattr(_rendered, "report_digest", "")),
        "wsp12": (None if getattr(_rendered, "wsp12", None) is None else _rendered.wsp12.to_json()),
        "rendered_text": str(getattr(_rendered, "text", _rendered)),
    }

_arah_render_report(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_verifier_sanitized(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_verifier_render_report",
                            res.traceback.as_deref(),
                        ));
                    }
                    h.sealed_report_rendered.store(true, Ordering::SeqCst);
                    let _ = h.append_journal("verifier_render_report", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 6. arah_donor_inspect (pure Rust smart HF/workspace resolver, inner symlink detection, sharded safetensors/index.json, digest_mode & MXFP readiness)
    {
        let ws = workspace.to_path_buf();
        let threshold_mb = config.arah.large_donor_threshold_mb;
        let default_digest_mode = config.arah.donor_digest_mode.clone();
        pipe.register_tool(
            ToolSpec {
                name: "arah_donor_inspect".into(),
                description: "Safely resolve and inspect a donor file, local model directory, or Hugging Face repo ID (org/repo -> workspace repo leaf, models/, checkpoints/, or HF Hub cache). Detects top-level and inner HF cache symlinks, emits exact non-directory open_target and open_hint, recommends digest_mode='on_access' / allow_symlink_within, and inspects .safetensors / index.json shards and MXFP dtype readiness.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Absolute path, workspace-relative path, or Hugging Face repo ID (e.g. google/medgemma-2-E4B-it)" },
                        "digest_mode": { "type": "string", "description": "Optional override: eager | parallel | on_access" }
                    },
                    "required": ["path"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let ws = ws.clone();
                let default_mode = default_digest_mode.clone();
                Box::pin(async move {
                    let raw = args
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            ArahError::Runtime("arah_donor_inspect requires 'path'".into())
                        })?;
                    let mode_override = args
                        .get("digest_mode")
                        .and_then(Value::as_str)
                        .unwrap_or(&default_mode);
                    inspect_donor_path(raw, &ws, threshold_mb, mode_override)
                })
            }),
        )?;
    }

    // 7. arah_audit_donor_vendoring (pure Rust anti-gaming scanner)
    {
        let ws = workspace.to_path_buf();
        pipe.register_tool(
            ToolSpec {
                name: "arah_audit_donor_vendoring".into(),
                description: "Scan Python files for donor-rename / vendoring / strict=False audit-gaming patterns.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "root": { "type": "string" } }
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let ws = ws.clone();
                Box::pin(async move {
                    let root = resolve_audit_root(&ws, args.get("root").and_then(Value::as_str))?;
                    let findings = scan_donor_vendoring(&root)?;
                    Ok(json!({
                        "passed": findings.is_empty(),
                        "finding_count": findings.len(),
                        "findings": findings,
                    }))
                })
            }),
        )?;
    }

    // 8. arah_protocol_certify (live arah.claim.protocol.compile_and_verify_protocol inside Verifier OS PID)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_protocol_certify".into(),
                description: "Compile and formally certify an Author/Evaluator information-flow transcript via arah.claim.protocol.compile_and_verify_protocol inside the isolated Verifier OS process.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "protocol_kind": {
                            "type": "string",
                            "enum": ["fresh_batches", "decision_only_reuse", "thresholdout_budgeted", "final_holdout_only"],
                            "description": "fresh_batches | decision_only_reuse | thresholdout_budgeted | final_holdout_only"
                        },
                        "guarantee_type": {
                            "type": "string",
                            "enum": ["online_fdr", "fwer", "bounded_risk", "fresh_holdout"],
                            "description": "online_fdr | fwer | bounded_risk | fresh_holdout"
                        },
                        "null_hypothesis": { "type": "string" },
                        "error_budget_alpha": { "type": "number" },
                        "dependence_assumption": { "type": "string" },
                        "degradation_margin": { "type": "number", "description": "Optional non-negative degradation margin (default: 0.0)" },
                        "max_holdout_queries": { "type": "integer" },
                        "max_gate_decisions": { "type": "integer", "description": "Optional maximum gate decisions budget" },
                        "steps": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "step_id": { "type": "string" },
                                    "actor": {
                                        "type": "string",
                                        "enum": ["author", "evaluator", "dashboard", "operator"],
                                        "description": "Protocol step actor role: author | evaluator | dashboard | operator"
                                    },
                                    "action": { "type": "string" },
                                    "reads": {
                                        "type": "array",
                                        "items": {
                                            "type": "string",
                                            "enum": ["practice", "gate_raw", "gate_decision", "calibration", "holdout"]
                                        },
                                        "description": "Information channels read by this step"
                                    },
                                    "writes": {
                                        "type": "array",
                                        "items": {
                                            "type": "string",
                                            "enum": ["practice", "gate_raw", "gate_decision", "calibration", "holdout"]
                                        },
                                        "description": "Information channels written by this step"
                                    },
                                    "panel_id": { "type": "string" },
                                    "item_digests": { "type": "array", "items": { "type": "string" } },
                                    "artifact_frozen": { "type": "boolean" },
                                    "influences_future_proposal": { "type": "boolean" }
                                }
                            }
                        }
                    },
                    "required": ["steps"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
from arah.claim import protocol as ap

def _arah_protocol_certify(_inp):
    _spec = ap.ProtocolSpec(
        protocol_kind=ap.ProtocolKind(str(_inp.get("protocol_kind", "final_holdout_only"))),
        guarantee_type=ap.GuaranteeType(str(_inp.get("guarantee_type", "fresh_holdout"))),
        null_hypothesis=str(_inp.get("null_hypothesis", "delta <= 0")),
        error_budget_alpha=float(_inp.get("error_budget_alpha", 0.05)),
        dependence_assumption=str(_inp.get("dependence_assumption", "iid")),
        degradation_margin=float(_inp.get("degradation_margin", 0.0)),
        max_holdout_queries=int(_inp.get("max_holdout_queries", 1)),
        max_gate_decisions=(
            None if _inp.get("max_gate_decisions") is None
            else int(_inp["max_gate_decisions"])
        ),
    )
    _steps = []
    for _idx, _s in enumerate(_inp.get("steps", [])):
        _steps.append(ap.ProtocolStep(
            step_id=str(_s.get("step_id", f"step_{_idx}")),
            actor=ap.ActorRole(str(_s.get("actor", "author"))),
            action=str(_s.get("action", "step")),
            reads=tuple(ap.InfoChannel(str(c)) for c in _s.get("reads", [])),
            writes=tuple(ap.InfoChannel(str(c)) for c in _s.get("writes", [])),
            panel_id=(None if _s.get("panel_id") is None else str(_s["panel_id"])),
            item_digests=tuple(str(d) for d in (_s.get("item_digests") or ())),
            artifact_frozen=bool(_s.get("artifact_frozen", False)),
            influences_future_proposal=bool(_s.get("influences_future_proposal", False)),
        ))
    _cert = ap.compile_and_verify_protocol(_spec, _steps)
    return {
        "passed": bool(_cert.passed),
        "certificate_finalized": bool(_cert.is_sealed),
        "certificate_digest": str(_cert.certificate_digest),
        "transcript_digest": str(_cert.transcript_digest),
        "guarantee_summary": str(_cert.guarantee_summary),
        "violations": [
            {
                "step_id": str(getattr(v, "step_id", "")),
                "code": str(getattr(v, "code", "")),
                "message": str(getattr(v, "message", str(v))),
                "channel": str(getattr(getattr(v, "channel", None), "value", getattr(v, "channel", ""))),
            }
            for v in _cert.violations
        ],
    }

_arah_protocol_certify(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_verifier_sanitized(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_protocol_certify",
                            res.traceback.as_deref(),
                        ));
                    }
                    let _ = h.append_journal("protocol_certify", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 9. arah_sequential_step (Verifier PID: grapa, empirical_bernstein, self_normalized, e_bh, e_bonferroni, e_closure, OnlineEController)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_sequential_step".into(),
                description: "Run anytime-valid sequential evidence testing (EProcess grapa/empirical_bernstein, self_normalized_eprocess, OnlineEController, e_bh, e_bonferroni, e_closure) inside the isolated Verifier OS process.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "description": "eprocess | online_controller | self_normalized | e_bh | e_bonferroni | e_closure (default: eprocess)" },
                        "method": { "type": "string", "description": "grapa | empirical_bernstein | self_normalized | e-gai | e-lond | e-lord" },
                        "alpha": { "type": "number" },
                        "mu0": { "type": "number" },
                        "low": { "type": "number" },
                        "high": { "type": "number" },
                        "scale_prior": { "type": "number", "description": "Positive scale prior for self_normalized mode (default: 1.0)" },
                        "variance_bound": { "type": "number", "description": "Optional variance upper bound for Catoni heavy-tailed self_normalized mode" },
                        "c": { "type": "number", "description": "Betting cap in (0, 1) for self_normalized mode (default: 0.75)" },
                        "observations": { "type": "array", "items": { "type": "number" } },
                        "deltas": { "type": "array", "items": { "type": "number" } },
                        "e_values": { "type": "array", "items": { "type": "number" } }
                    }
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
import math
from arah.eval.sequential import (
    EProcess,
    OnlineEController,
    e_bh,
    e_bonferroni,
    e_closure,
    self_normalized_eprocess,
)

def _arah_sequential_step(_inp):
    _mode = str(_inp.get("mode", "eprocess")).strip().lower()
    _alpha = float(_inp.get("alpha", 0.05))
    _method = str(_inp.get("method", "grapa")).strip().lower()

    if _mode == "online_controller":
        _ctrl = OnlineEController(alpha=_alpha, method=str(_inp.get("method", "e-gai")))
        _steps = [_ctrl.step(float(ev)).to_json() for ev in _inp.get("e_values", [])]
        return {
            "mode": "online_controller",
            "method": _ctrl.method,
            "alpha": _alpha,
            "n_steps": int(_ctrl.n_steps),
            "n_rejections": int(_ctrl.n_rejections),
            "rejected_indices": list(_ctrl.rejected_indices),
            "wealth": float(_ctrl.wealth),
            "invariant_holds": bool(_ctrl.invariant_holds),
            "steps": _steps,
        }

    if _mode == "self_normalized" or (_mode == "eprocess" and _method == "self_normalized"):
        _obs = _inp.get("observations")
        if _obs is None:
            _obs = _inp.get("deltas", [])
        _vb = None if _inp.get("variance_bound") is None else float(_inp["variance_bound"])
        _r = self_normalized_eprocess(
            [float(x) for x in _obs],
            alpha=_alpha,
            scale_prior=float(_inp.get("scale_prior", 1.0)),
            variance_bound=_vb,
            mu0=float(_inp.get("mu0", 0.0)),
            c=float(_inp.get("c", 0.75)),
        )
        _out = _r.to_json()
        _out["mode"] = "self_normalized"
        return _out

    if _mode == "e_bh":
        _r = e_bh([float(ev) for ev in _inp.get("e_values", [])], alpha=_alpha)
        _out = _r.to_json()
        _out["mode"] = "e_bh"
        return _out

    if _mode == "e_bonferroni":
        _r = e_bonferroni([float(ev) for ev in _inp.get("e_values", [])], alpha=_alpha)
        _out = _r.to_json()
        _out["mode"] = "e_bonferroni"
        return _out

    if _mode == "e_closure":
        _r = e_closure([float(ev) for ev in _inp.get("e_values", [])], alpha=_alpha)
        _out = _r.to_json()
        _out["mode"] = "e_closure"
        return _out

    _eff_method = _mode if _mode in ("grapa", "empirical_bernstein") else str(_inp.get("method", "grapa"))
    _obs = _inp.get("observations")
    if _obs is None:
        _obs = _inp.get("deltas", [])
    _ep = EProcess(
        method=_eff_method,
        alpha=_alpha,
        mu0=float(_inp.get("mu0", 0.0)),
        low=float(_inp.get("low", -1.0)),
        high=float(_inp.get("high", 1.0)),
    )
    for _x in _obs:
        _ep.update(float(_x))
    _r = _ep.result()
    _e_val = float(_r.e_value)
    _max_e = float(_r.max_e_value)
    _log_e = float(_r.log_e_value)
    _max_log_e = float(getattr(_r, "max_log_e_value", _log_e))
    return {
        "mode": "eprocess",
        "method": str(_r.method),
        "alpha": float(_r.alpha),
        "n_obs": int(_r.n_obs),
        "e_value": (_e_val if math.isfinite(_e_val) else None),
        "e_value_overflow": (not math.isfinite(_e_val)),
        "max_e_value": (_max_e if math.isfinite(_max_e) else None),
        "log_e_value": (_log_e if math.isfinite(_log_e) else None),
        "max_log_e_value": (_max_log_e if math.isfinite(_max_log_e) else None),
        "rejected": bool(_r.rejected),
        "stopping_time": _r.stopping_time,
        "horizon": str(_r.horizon),
    }

_arah_sequential_step(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_verifier_sanitized(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_sequential_step",
                            res.traceback.as_deref(),
                        ));
                    }
                    let _ = h.append_journal("sequential_step", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 10. arah_capacity_diagnose (all 10 optional kwargs forwarded to arah.cap.diagnose.diagnose_capacity)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_capacity_diagnose".into(),
                description: "Diagnose representation vs capacity vs data vs corpus-memory vs sparsity limits via arah.cap.diagnose.diagnose_capacity before selecting model edits.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "train_loss": { "type": "number" },
                        "val_loss": { "type": "number" },
                        "n_eff": { "type": "number" },
                        "dof_count": { "type": "number" },
                        "loo_loss": { "type": "number" },
                        "linear_probe_val_loss": { "type": "number" },
                        "nonlinear_probe_val_loss": { "type": "number" },
                        "target_loss": { "type": "number" },
                        "more_data_val_loss": { "type": "number" },
                        "wider_val_loss": { "type": "number" },
                        "editability_score": { "type": "number" },
                        "zero_weight_fraction": { "type": "number" },
                        "n_min": { "type": "integer" },
                        "probe_class_scope": { "type": "string" }
                    },
                    "required": ["train_loss", "val_loss", "n_eff", "dof_count"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
from arah.cap.diagnose import diagnose_capacity

def _arah_capacity_diagnose(_inp):
    _kwargs = {
        "train_loss": float(_inp["train_loss"]),
        "val_loss": float(_inp["val_loss"]),
        "n_eff": float(_inp["n_eff"]),
        "dof_count": float(_inp["dof_count"]),
    }
    for _opt in (
        "loo_loss",
        "linear_probe_val_loss",
        "nonlinear_probe_val_loss",
        "target_loss",
        "more_data_val_loss",
        "wider_val_loss",
        "editability_score",
        "zero_weight_fraction",
    ):
        if _inp.get(_opt) is not None:
            _kwargs[_opt] = float(_inp[_opt])
    if _inp.get("n_min") is not None:
        _kwargs["n_min"] = int(_inp["n_min"])
    if _inp.get("probe_class_scope") is not None:
        _kwargs["probe_class_scope"] = str(_inp["probe_class_scope"])
    _d = diagnose_capacity(**_kwargs)
    return _d.to_json()

_arah_capacity_diagnose(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_author(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_capacity_diagnose",
                            res.traceback.as_deref(),
                        ));
                    }
                    let _ = h.append_journal("capacity_diagnose", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 11. arah_ucb1_select (supports prior_kind = "ucb1" | "hedge" + regret_decomposition().to_json())
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_ucb1_select".into(),
                description: "Update and rank Arah edit families using live arah.run.UCB1EditPrior or EditFamilyPrior ('hedge') with exact regret decomposition and ceilings.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "prior_kind": { "type": "string", "description": "ucb1 | hedge (default: ucb1)" },
                        "families": { "type": "array", "items": { "type": "string" } },
                        "c": { "type": "number", "description": "UCB1 exploration constant (default: sqrt(2))" },
                        "eta": { "type": "number", "description": "Optional Hedge learning rate for prior_kind='hedge'" },
                        "horizon": { "type": "integer", "description": "Optional Hedge horizon T when eta is omitted" },
                        "unobserved_loss": { "type": "number", "description": "Unobserved family loss in [0, 1] for Hedge (default: 0.5)" },
                        "true_means": { "description": "Optional true reward means (object or array in [0, 1]) for UCB1 regret_decomposition" },
                        "observations": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "family": { "type": "string" },
                                    "reward": { "type": "number" },
                                    "loss": { "type": "number" }
                                },
                                "required": ["family"]
                            }
                        }
                    }
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
from arah.run import EditFamilyPrior, UCB1EditPrior

def _arah_bandit_select(_inp):
    _kind = str(_inp.get("prior_kind", "ucb1")).strip().lower()
    _fams = tuple(_inp.get("families") or ("ridge_fit", "null_space_fit", "scale_region", "exact_branch", "polish"))
    _obs_list = _inp.get("observations", [])

    if _kind == "hedge":
        _eta = None if _inp.get("eta") is None else float(_inp["eta"])
        _hor = None if _inp.get("horizon") is None else int(_inp["horizon"])
        _unobs = float(_inp.get("unobserved_loss", 0.5))
        _prior = EditFamilyPrior(_fams, eta=_eta, horizon=_hor)
        for _obs in _obs_list:
            if "loss" in _obs and _obs["loss"] is not None:
                _loss = float(_obs["loss"])
            else:
                _loss = max(0.0, min(1.0, 1.0 - float(_obs.get("reward", 0.5))))
            _prior.update_family(str(_obs["family"]), _loss, unobserved_loss=_unobs)
        _ranked = [[str(k), float(v)] for k, v in _prior.ranked()]
        _out = _prior.to_json()
        _out["prior_kind"] = "hedge"
        _out["selected"] = _ranked[0][0] if _ranked else None
        _out["ranked"] = _ranked
        return _out

    if _kind != "ucb1":
        raise ValueError(f"unknown prior_kind {_kind!r}; expected 'ucb1' or 'hedge'")

    _c = float(_inp.get("c", 1.4142135623730951))
    _prior = UCB1EditPrior(_fams, c=_c)
    for _obs in _obs_list:
        if "reward" in _obs and _obs["reward"] is not None:
            _rew = float(_obs["reward"])
        else:
            _rew = max(0.0, min(1.0, 1.0 - float(_obs.get("loss", 0.5))))
        _prior.update(str(_obs["family"]), _rew)

    _regret_decomp = None
    _regret_source = None
    if _inp.get("true_means") is not None:
        _regret_decomp = _prior.regret_decomposition(_inp["true_means"]).to_json()
        _regret_source = "true_means"
    elif _prior.rounds > 0:
        _emp_means = {
            str(k): (float(v) if v is not None else 0.0)
            for k, v in _prior.mean_rewards.items()
        }
        _regret_decomp = _prior.regret_decomposition(_emp_means).to_json()
        _regret_source = "empirical_means"

    return {
        "prior_kind": "ucb1",
        "selected": str(_prior.select()),
        "ranked": [[str(k), float(v)] for k, v in _prior.ranked()],
        "counts": {str(k): int(v) for k, v in _prior.counts.items()},
        "mean_rewards": {str(k): (float(v) if v is not None else None) for k, v in _prior.mean_rewards.items()},
        "rounds": int(_prior.rounds),
        "ucb_scores": {str(k): (float(v) if v != float("inf") else "inf") for k, v in _prior.ucb_scores().items()},
        "regret_decomposition": _regret_decomp,
        "regret_means_source": _regret_source,
    }

_arah_bandit_select(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_author(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_ucb1_select",
                            res.traceback.as_deref(),
                        ));
                    }
                    let _ = h.append_journal("ucb1_select", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 12. arah_bisect_regression (forwards optional min_degradation)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_bisect_regression".into(),
                description: "Statistically localize the exact regressing commit/checkpoint using live anytime-valid e-process bisection (arah.run.bisect_regression) inside Verifier OS PID.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "commit_chain": { "type": "array", "items": { "type": "string" } },
                        "scores_by_commit": { "type": "object" },
                        "alpha": { "type": "number" },
                        "low": { "type": "number" },
                        "high": { "type": "number" },
                        "min_degradation": { "type": "number", "description": "Optional minimum degradation threshold in (low, high) (default: 0.0)" },
                        "higher_is_better": { "type": "boolean" },
                        "method": { "type": "string" }
                    },
                    "required": ["commit_chain", "scores_by_commit"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
from arah.run import bisect_regression

def _arah_bisect(_inp):
    _chain = list(_inp["commit_chain"])
    _scores = dict(_inp["scores_by_commit"])
    _res = bisect_regression(
        _chain,
        lambda cid: [float(x) for x in _scores[cid]],
        alpha=float(_inp.get("alpha", 0.05)),
        low=float(_inp.get("low", -1.0)),
        high=float(_inp.get("high", 1.0)),
        min_degradation=float(_inp.get("min_degradation", 0.0)),
        method=str(_inp.get("method", "grapa")),
        higher_is_better=bool(_inp.get("higher_is_better", True)),
    )
    return _res.to_json() if hasattr(_res, "to_json") else {
        "culprit_commit": getattr(_res, "culprit_commit", getattr(_res, "bad_commit", None)),
        "good_commit": getattr(_res, "good_commit", None),
        "bad_commit": getattr(_res, "bad_commit", None),
        "summary": repr(_res),
    }

_arah_bisect(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_verifier_sanitized(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_bisect_regression",
                            res.traceback.as_deref(),
                        ));
                    }
                    let _ = h.append_journal("bisect_regression", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// 8 new Arah v1.2.0 native tools
// ---------------------------------------------------------------------------

fn register_v12_arah_tools(
    pipe: &Arc<ToolExecutionPipeline>,
    handle: &Arc<ArahServiceHandle>,
    tape: &Arc<RwLock<TapeStore>>,
    workspace: &Path,
    config: &Config,
) -> Result<()> {
    // 13. arah_prediction_cache (Author PID, workspace-scoped PredictionCache)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_prediction_cache".into(),
                description: "Content-addressed immutable PredictionCache scoped to config.arah.prediction_cache_dir (actions: stats | list | has | get | put | make_key via arah.eval.cache.PredictionCache).".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "description": "stats | list | has | get | put | make_key" },
                        "cache_key": { "type": "string" },
                        "stream_name": { "type": "string" },
                        "model_digest": { "type": "string" },
                        "dataset_digest": { "type": "string" },
                        "config": { "description": "Optional config mapping or string" },
                        "hardware_tier": { "type": "string", "description": "cpu | local_gpu | remote_pod | active_labeling | architecture_surgery" },
                        "payload": { "description": "Numeric array/vector payload for 'put'" },
                        "compute_seconds": { "type": "number" },
                        "cost_usd": { "type": "number" },
                        "metadata": { "type": "object" },
                        "verify_digest": { "type": "boolean" },
                        "include_values": { "type": "boolean" }
                    },
                    "required": ["action"]
                }),
                concurrency_safe: false,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script_with_dir(
                        &args,
                        &h.prediction_cache_dir,
                        r#"
from arah.eval.cache import PredictionCache

def _get_pred_cache(_dir):
    _caches = globals().setdefault("_arah_pred_caches", {})
    _c = _caches.get(_dir)
    if _c is None:
        _c = PredictionCache(_dir)
        _caches[_dir] = _c
    return _c

def _arah_prediction_cache(_inp, _dir):
    _action = str(_inp["action"]).strip().lower()
    _cache = _get_pred_cache(_dir)

    if _action == "stats":
        _st = _cache.stats()
        _st["action"] = "stats"
        _st["cache_dir"] = _dir
        return _st

    if _action == "list":
        _entries = [e.to_json() for e in _cache.list_entries()]
        return {
            "action": "list",
            "cache_dir": _dir,
            "count": len(_entries),
            "entries": _entries,
        }

    if _action == "make_key":
        _key = _cache.make_key(
            stream_name=str(_inp["stream_name"]),
            model_digest=str(_inp["model_digest"]),
            dataset_digest=str(_inp["dataset_digest"]),
            config=_inp.get("config"),
            hardware_tier=str(_inp.get("hardware_tier", "cpu")),
        )
        return {"action": "make_key", "cache_key": _key}

    if _action == "has":
        _key = _inp.get("cache_key")
        if _key is None:
            _key = _cache.make_key(
                stream_name=str(_inp["stream_name"]),
                model_digest=str(_inp["model_digest"]),
                dataset_digest=str(_inp["dataset_digest"]),
                config=_inp.get("config"),
                hardware_tier=str(_inp.get("hardware_tier", "cpu")),
            )
        return {"action": "has", "cache_key": str(_key), "exists": bool(_cache.has(str(_key)))}

    if _action == "get":
        _key = str(_inp["cache_key"])
        try:
            _arr, _entry = _cache.get(_key, verify_digest=bool(_inp.get("verify_digest", True)))
        except Exception as _exc:
            if getattr(_exc, "code", None) == "eval.cache_miss":
                with _cache._lock:
                    _cache._misses += 1
            raise
        with _cache._lock:
            _cache._hits += 1
            _cache._compute_seconds_saved += float(_entry.compute_seconds)
            _cache._cost_usd_saved += float(_entry.cost_usd)
        _inc = bool(_inp.get("include_values", True))
        return {
            "action": "get",
            "cache_key": _key,
            "entry": _entry.to_json(),
            "values": (_arr.tolist() if _inc else None),
        }

    if _action == "put":
        _entry = _cache.put(
            _inp["payload"],
            stream_name=str(_inp["stream_name"]),
            model_digest=str(_inp["model_digest"]),
            dataset_digest=str(_inp["dataset_digest"]),
            config=_inp.get("config"),
            hardware_tier=str(_inp.get("hardware_tier", "cpu")),
            compute_seconds=float(_inp.get("compute_seconds", 0.0)),
            cost_usd=float(_inp.get("cost_usd", 0.0)),
            metadata=_inp.get("metadata"),
        )
        return {
            "action": "put",
            "cache_dir": _dir,
            "cache_key": _entry.cache_key,
            "entry": _entry.to_json(),
        }

    raise ValueError(
        f"unknown arah_prediction_cache action {_action!r}; expected stats|list|has|get|put|make_key"
    )

_arah_prediction_cache(_inp, _cache_dir)
"#,
                    )?;
                    let res = h.sandbox.exec_author(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_prediction_cache",
                            res.traceback.as_deref(),
                        ));
                    }
                    if args.get("action").and_then(Value::as_str) == Some("put") {
                        let _ = h.append_journal("prediction_cache_put", &res.value);
                    }
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 14. arah_plan_experiment (Author PID, live PredictionCache + plan_next_experiment + cold-start preregistration + sample/minimax/diagnostic floors + TapeStore drop)
    {
        let h = Arc::clone(handle);
        let tape = Arc::clone(tape);
        pipe.register_tool(
            ToolSpec {
                name: "arah_plan_experiment".into(),
                description: "Plan the highest-ROI cross-tier experiment using live workspace PredictionCache + arah.eval.sequential.plan_next_experiment + optional Chernoff-Stein / Fano-Le Cam floors and cold-start diagnostic planning; drops ExperimentPreRegistration onto TapeStore (non_markov_drop=true) and unlocks compute guards only when a real baseline proves orthogonal gain.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "dataset_digest": { "type": "string" },
                        "baseline_errors": { "type": "object", "description": "Required unless cold_start=true (at least one baseline error stream from baseline_errors or baseline_cache_keys). Mapping of baseline_name -> error vector." },
                        "baseline_cache_keys": { "type": "array", "items": { "type": "string" }, "description": "Required unless cold_start=true (at least one baseline error stream from baseline_errors or baseline_cache_keys). PredictionCache keys for cached baseline streams." },
                        "cold_start": { "type": "boolean", "description": "Enable cold-start pre-registration when no baseline error stream exists yet (ranks candidates by prior cost/correlation, runs optional sample/minimax/diagnostic planners, keeps remote GPU compute guard locked)." },
                        "hypotheses": {
                            "type": "array",
                            "description": "Optional competing causal hypotheses [{name, prior_prob, description}] for arah.cap.planner.plan_diagnostic_experiment",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": { "type": "string" },
                                    "prior_prob": { "type": "number" },
                                    "description": { "type": "string" }
                                },
                                "required": ["name", "prior_prob"]
                            }
                        },
                        "experiments": {
                            "type": "array",
                            "description": "Optional candidate diagnostic experiments [{name, cost, pass_rate, likelihoods, description}] for arah.cap.planner.plan_diagnostic_experiment",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": { "type": "string" },
                                    "cost": { "type": "number" },
                                    "pass_rate": { "type": "number" },
                                    "likelihoods": { "type": "object" },
                                    "description": { "type": "string" }
                                },
                                "required": ["name", "cost", "pass_rate", "likelihoods"]
                            }
                        },
                        "current_gap_delta": { "type": "number", "description": "Optional current gap delta for diagnostic planner VoI bound (default: 0.0)" },
                        "prior_sigma": { "type": "number", "description": "Optional prior sigma for diagnostic planner VoI bound (default: 0.1)" },
                        "obs_noise_tau": { "type": "number", "description": "Optional observation noise tau for diagnostic planner VoI bound (default: 0.05)" },
                        "min_info_gain_bits": { "type": "number", "description": "Optional minimum info gain in bits for diagnostic planner (default: 0.02)" },
                        "ground_truth": { "type": "array", "items": { "type": "number" }, "description": "Optional ground-truth vector when baseline_cache_keys store predictions" },
                        "candidates": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": { "type": "string" },
                                    "hardware_tier": { "type": "string" },
                                    "estimated_cost_usd": { "type": "number" },
                                    "estimated_wall_seconds": { "type": "number" },
                                    "pilot_errors": { "type": "array", "items": { "type": "number" } },
                                    "prior_correlation_with_baseline": { "type": "number" },
                                    "expected_error_std": { "type": "number" },
                                    "stream_family": { "type": "string" },
                                    "recommended_lever": { "type": "string" },
                                    "metadata": { "type": "object" }
                                },
                                "required": ["name"]
                            }
                        },
                        "primary_metric": { "type": "string" },
                        "value_per_unit_gain": { "type": "number" },
                        "min_independence_ratio": { "type": "number" },
                        "min_voi_roi": { "type": "number" },
                        "max_budget_usd": { "type": "number" },
                        "alpha": { "type": "number" },
                        "min_detectable_effect": { "type": "number" },
                        "preregistration_notes": { "type": "string" },
                        "sample_floor": { "type": "object", "description": "Optional {kl_divergence, alpha, beta, chernoff_information} for chernoff_stein_sample_floor" },
                        "minimax_floor": { "type": "object", "description": "Optional {num_hypotheses, mutual_information_per_sample, kl_diameter_per_sample, tv_per_sample, hellinger_sq_per_sample, target_error, n_samples} for fano_lecam_minimax_floor" }
                    },
                    "required": ["dataset_digest", "candidates"]
                }),
                concurrency_safe: false,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                let tape = Arc::clone(&tape);
                Box::pin(async move {
                    let has_baseline_errors = args
                        .get("baseline_errors")
                        .and_then(Value::as_object)
                        .is_some_and(|m| !m.is_empty());
                    let has_baseline_keys = args
                        .get("baseline_cache_keys")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    if !has_baseline_errors && !has_baseline_keys {
                        let cold_start = args
                            .get("cold_start")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let has_sample_floor =
                            args.get("sample_floor").is_some_and(Value::is_object);
                        let has_minimax_floor =
                            args.get("minimax_floor").is_some_and(Value::is_object);
                        let has_diag = args
                            .get("hypotheses")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty())
                            && args
                                .get("experiments")
                                .and_then(Value::as_array)
                                .is_some_and(|a| !a.is_empty());
                        if !(cold_start || has_sample_floor || has_minimax_floor || has_diag) {
                            return Err(ArahError::Runtime(
                                "arah_plan_experiment: no baseline error stream provided. Choose one of two valid options: (1) pass non-empty 'baseline_errors' or 'baseline_cache_keys' from a measured baseline run, or (2) pass 'cold_start': true (optionally with 'sample_floor', 'minimax_floor', or 'hypotheses' + 'experiments') to pre-register a cold-start plan before running your first local/CPU baseline.".into(),
                            ));
                        }
                    }

                    let code = build_py_script_with_dir(
                        &args,
                        &h.prediction_cache_dir,
                        r#"
import hashlib
from arah.eval.cache import PredictionCache
from arah.eval.sequential import (
    CandidateStreamSpec,
    chernoff_stein_sample_floor,
    fano_lecam_minimax_floor,
    plan_next_experiment,
)

def _compute_optional_floors_and_diag(_inp, _out):
    _sf = _inp.get("sample_floor")
    if isinstance(_sf, dict):
        _out["sample_floor"] = chernoff_stein_sample_floor(
            float(_sf["kl_divergence"]),
            alpha=float(_sf.get("alpha", _inp.get("alpha", 0.05))),
            beta=float(_sf.get("beta", 0.05)),
            chernoff_information=(
                None if _sf.get("chernoff_information") is None
                else float(_sf["chernoff_information"])
            ),
        ).to_json()
    _mf = _inp.get("minimax_floor")
    if isinstance(_mf, dict):
        _out["minimax_floor"] = fano_lecam_minimax_floor(
            num_hypotheses=int(_mf["num_hypotheses"]),
            mutual_information_per_sample=(
                None if _mf.get("mutual_information_per_sample") is None
                else float(_mf["mutual_information_per_sample"])
            ),
            kl_diameter_per_sample=(
                None if _mf.get("kl_diameter_per_sample") is None
                else float(_mf["kl_diameter_per_sample"])
            ),
            tv_per_sample=(
                None if _mf.get("tv_per_sample") is None
                else float(_mf["tv_per_sample"])
            ),
            hellinger_sq_per_sample=(
                None if _mf.get("hellinger_sq_per_sample") is None
                else float(_mf["hellinger_sq_per_sample"])
            ),
            target_error=float(_mf.get("target_error", 0.1)),
            n_samples=(None if _mf.get("n_samples") is None else int(_mf["n_samples"])),
        ).to_json()
    _raw_hyps = _inp.get("hypotheses")
    _raw_exps = _inp.get("experiments")
    if isinstance(_raw_hyps, list) and len(_raw_hyps) > 0 and isinstance(_raw_exps, list) and len(_raw_exps) > 0:
        from arah.cap.planner import DiagnosticExperiment, Hypothesis, plan_diagnostic_experiment
        _hyps = [
            Hypothesis(
                name=str(h["name"]),
                prior_prob=float(h["prior_prob"]),
                description=str(h.get("description", "")),
            )
            for h in _raw_hyps
        ]
        _exps = [
            DiagnosticExperiment(
                name=str(e["name"]),
                cost=float(e["cost"]),
                pass_rate=float(e["pass_rate"]),
                likelihoods={str(k): float(v) for k, v in dict(e["likelihoods"]).items()},
                description=str(e.get("description", "")),
            )
            for e in _raw_exps
        ]
        _diag = plan_diagnostic_experiment(
            _hyps,
            _exps,
            current_gap_delta=float(_inp.get("current_gap_delta", 0.0)),
            prior_sigma=float(_inp.get("prior_sigma", 0.1)),
            obs_noise_tau=float(_inp.get("obs_noise_tau", 0.05)),
            min_info_gain_bits=float(_inp.get("min_info_gain_bits", 0.02)),
        )
        _out["diagnostic_plan"] = _diag.to_json()

def _arah_plan_experiment(_inp, _dir):
    _be = _inp.get("baseline_errors")
    _bkeys = _inp.get("baseline_cache_keys")
    _has_be = isinstance(_be, dict) and len(_be) > 0
    _has_bk = isinstance(_bkeys, list) and len(_bkeys) > 0

    if not _has_be and not _has_bk:
        _cold = bool(_inp.get("cold_start", False))
        _has_sf = isinstance(_inp.get("sample_floor"), dict)
        _has_mf = isinstance(_inp.get("minimax_floor"), dict)
        _has_diag = (
            isinstance(_inp.get("hypotheses"), list)
            and len(_inp["hypotheses"]) > 0
            and isinstance(_inp.get("experiments"), list)
            and len(_inp["experiments"]) > 0
        )
        if not (_cold or _has_sf or _has_mf or _has_diag):
            raise ValueError(
                "no baseline error stream provided; pass baseline_errors/baseline_cache_keys or set cold_start=true"
            )
        _tier_rank = {
            "cpu": 0,
            "local_gpu": 1,
            "active_labeling": 2,
            "architecture_surgery": 3,
            "remote_pod": 4,
        }
        _ranked_cands = []
        for _c in (_inp.get("candidates") or []):
            _tier = str(_c.get("hardware_tier", "cpu")).strip().lower()
            _cost = float(_c.get("estimated_cost_usd", 0.0))
            _wall = float(_c.get("estimated_wall_seconds", 0.0))
            _corr = (
                0.5 if _c.get("prior_correlation_with_baseline") is None
                else float(_c["prior_correlation_with_baseline"])
            )
            _indep_prior = max(0.0, 1.0 - abs(_corr))
            _eff_cost = max(1e-6, _cost if _cost > 0.0 else (_wall / 3600.0 if _wall > 0.0 else 1e-3))
            _ranked_cands.append({
                "name": str(_c["name"]),
                "hardware_tier": _tier,
                "estimated_cost_usd": _cost,
                "estimated_wall_seconds": _wall,
                "prior_correlation_with_baseline": _corr,
                "prior_independence_score": _indep_prior,
                "prior_priority_score": round(_indep_prior / _eff_cost, 6),
                "stream_family": str(_c.get("stream_family", "general")),
                "recommended_lever": _c.get("recommended_lever"),
            })
        _ranked_cands.sort(
            key=lambda r: (
                _tier_rank.get(r["hardware_tier"], 5),
                r["estimated_cost_usd"],
                abs(r["prior_correlation_with_baseline"]),
                r["estimated_wall_seconds"],
                r["name"],
            )
        )
        _selected = _ranked_cands[0]["name"] if _ranked_cands else None
        _prereg = {
            "mode": "cold_start_preregistration",
            "dataset_digest": str(_inp["dataset_digest"]),
            "primary_metric": str(_inp.get("primary_metric", "mse")),
            "alpha": float(_inp.get("alpha", 0.05)),
            "min_detectable_effect": (
                None if _inp.get("min_detectable_effect") is None
                else float(_inp["min_detectable_effect"])
            ),
            "notes": str(_inp.get("preregistration_notes", "")),
            "ranked_candidate_names": [r["name"] for r in _ranked_cands],
        }
        _digest = hashlib.sha256(
            json.dumps(_prereg, sort_keys=True, separators=(",", ":")).encode("utf-8")
        ).hexdigest()
        _out = {
            "mode": "cold_start_preregistration",
            "dataset_digest": str(_inp["dataset_digest"]),
            "digest": _digest,
            "preregistration": _prereg,
            "selected_candidate": _selected,
            "selected_verdict": "run_local_baseline_first",
            "should_escalate_compute": False,
            "ranked_candidates": _ranked_cands,
            "next_steps": [
                "1. Run the cheapest local/CPU baseline candidate first to collect a real per-example error or prediction stream.",
                "2. Store the baseline stream in PredictionCache via arah_prediction_cache(action='put', stream_name=..., model_digest=..., dataset_digest=..., payload=...).",
                "3. Re-call arah_plan_experiment with baseline_cache_keys=[<cache_key>] (or baseline_errors={...}) to verify orthogonal residual independence and VOI ROI before escalating compute.",
            ],
        }
        _compute_optional_floors_and_diag(_inp, _out)
        return _out

    _caches = globals().setdefault("_arah_pred_caches", {})
    _cache = _caches.get(_dir)
    if _cache is None:
        _cache = PredictionCache(_dir)
        _caches[_dir] = _cache
    _cands = []
    for _c in _inp["candidates"]:
        _cands.append(CandidateStreamSpec(
            name=str(_c["name"]),
            hardware_tier=str(_c.get("hardware_tier", "cpu")),
            estimated_cost_usd=float(_c.get("estimated_cost_usd", 0.0)),
            estimated_wall_seconds=float(_c.get("estimated_wall_seconds", 0.0)),
            pilot_errors=_c.get("pilot_errors"),
            prior_correlation_with_baseline=(
                None if _c.get("prior_correlation_with_baseline") is None
                else float(_c["prior_correlation_with_baseline"])
            ),
            expected_error_std=(
                None if _c.get("expected_error_std") is None
                else float(_c["expected_error_std"])
            ),
            stream_family=str(_c.get("stream_family", "general")),
            recommended_lever=_c.get("recommended_lever"),
            metadata=_c.get("metadata") or {},
        ))
    _rep = plan_next_experiment(
        _be,
        _cands,
        dataset_digest=str(_inp["dataset_digest"]),
        prediction_cache=(_cache if _bkeys is not None else None),
        baseline_cache_keys=_bkeys,
        ground_truth=_inp.get("ground_truth"),
        primary_metric=str(_inp.get("primary_metric", "mse")),
        value_per_unit_gain=float(_inp.get("value_per_unit_gain", 1.0)),
        min_independence_ratio=float(_inp.get("min_independence_ratio", 0.15)),
        min_voi_roi=float(_inp.get("min_voi_roi", 1.0)),
        max_budget_usd=(
            None if _inp.get("max_budget_usd") is None
            else float(_inp["max_budget_usd"])
        ),
        alpha=float(_inp.get("alpha", 0.05)),
        min_detectable_effect=(
            None if _inp.get("min_detectable_effect") is None
            else float(_inp["min_detectable_effect"])
        ),
        preregistration_notes=str(_inp.get("preregistration_notes", "")),
    )
    _out = _rep.to_json()
    _compute_optional_floors_and_diag(_inp, _out)
    return _out

_arah_plan_experiment(_inp, _cache_dir)
"#,
                    )?;
                    let res = h.sandbox.exec_author(&code, 60.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_plan_experiment",
                            res.traceback.as_deref(),
                        ));
                    }
                    let mut out = res.value;
                    if let Ok(mut store) = tape.write() {
                        let prereg_payload = json!({
                            "preregistration": out.get("preregistration").cloned().unwrap_or(Value::Null),
                            "plan_digest": out.get("digest").cloned().unwrap_or(Value::Null),
                            "selected_candidate": out.get("selected_candidate").cloned().unwrap_or(Value::Null),
                            "should_escalate_compute": out.get("should_escalate_compute").cloned().unwrap_or(Value::Null),
                        });
                        let entry = store.put_value(
                            None,
                            "arah_plan_experiment",
                            "arah.author",
                            "ExperimentPreRegistration",
                            prereg_payload,
                            true,
                        )?;
                        let _ = store.drop_slot(&entry.uid);
                        out["tape_uid"] = json!(entry.uid);
                        out["tape_uri"] = json!(format!("tape://{}", entry.uid));
                        out["non_markov_drop"] = json!(true);
                    }
                    if experiment_plan_approves_compute(&out) {
                        h.experiment_plan_consulted.store(true, Ordering::SeqCst);
                    }
                    let _ = h.append_journal("plan_experiment", &out);
                    Ok(out)
                })
            }),
        )?;
    }

    // 15. arah_kernel_verify (Verifier PID, all 5 engines of arah.tgt.kernel_verify + TapeStore certificate drop)
    {
        let h = Arc::clone(handle);
        let tape = Arc::clone(tape);
        pipe.register_tool(
            ToolSpec {
                name: "arah_kernel_verify".into(),
                description: "Formal tensor-kernel verification inside the isolated Verifier OS process (modes: arch_readiness | index | numerics | footprint | pipeline via arah.tgt.kernel_verify); drops certificate onto TapeStore.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "description": "arch_readiness | index | numerics | footprint | pipeline" },
                        "arch_spec": { "type": "object", "description": "ArchSpec JSON for arch_readiness" },
                        "target": { "type": "string" },
                        "spec": { "type": "object", "description": "Optional nested KernelGeometrySpec or TileMemorySpec" },
                        "batch": { "description": "int or [lo, hi] IndexRange" },
                        "heads": { "description": "int or [lo, hi] IndexRange" },
                        "seqlen_q": { "description": "int or [lo, hi] IndexRange" },
                        "seqlen_k": { "description": "int or [lo, hi] IndexRange" },
                        "head_dim": { "description": "int or [lo, hi] IndexRange" },
                        "hidden_dim": { "description": "Optional int or [lo, hi]" },
                        "vocab_size": { "description": "Optional int or [lo, hi]" },
                        "num_experts": { "description": "Optional int or [lo, hi]" },
                        "page_size": { "description": "Optional int or [lo, hi]" },
                        "page_table_cols": { "description": "Optional int or [lo, hi]" },
                        "num_splits": { "description": "int or [lo, hi]" },
                        "block_m": { "type": "integer" },
                        "block_n": { "type": "integer" },
                        "block_k": { "type": "integer" },
                        "tile_shape": { "type": "array", "items": { "type": "integer" } },
                        "index_bits": { "type": "integer" },
                        "signed_index": { "type": "boolean" },
                        "grid_max": { "type": "array", "items": { "type": "integer" } },
                        "uses_varlen_div": { "type": "boolean" },
                        "allows_zero_context": { "type": "boolean" },
                        "input_format": { "type": "string" },
                        "accum_format": { "type": "string" },
                        "output_format": { "type": "string" },
                        "inner_dim_k": { "type": "integer" },
                        "tile_k": { "type": "integer" },
                        "operand_max_abs": { "type": "number" },
                        "scale_format": { "type": "string" },
                        "scale_code_range": { "type": "array", "items": { "type": "integer" } },
                        "softmax_scale": { "type": "number" },
                        "allow_all_masked_first_tile": { "type": "boolean" },
                        "uses_fast_exp2_log2e": { "type": "boolean" },
                        "buffer_shape": { "type": "array", "items": { "type": "integer" } },
                        "buffer_strides": { "type": "array", "items": { "type": "integer" } },
                        "elem_bytes": { "type": "integer" },
                        "base_ptr_offset_bytes": { "type": "integer" },
                        "vector_align_bytes": { "type": "integer" },
                        "tile_m": { "type": "integer" },
                        "tile_n": { "type": "integer" },
                        "is_write": { "type": "boolean" },
                        "predicated_tail": { "type": "boolean" },
                        "group_row_counts": { "type": "array", "items": { "type": "integer" } },
                        "padding_elements": { "type": "integer" },
                        "actions": { "type": "array", "items": { "type": "object" } },
                        "pipeline_actions": { "type": "array", "items": { "type": "object" } }
                    },
                    "required": ["mode"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                let tape = Arc::clone(&tape);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
from arah.arch.spec import ArchSpec
from arah.tgt.kernel_verify import (
    IndexRange,
    KernelGeometrySpec,
    TileAction,
    TileMemorySpec,
    audit_arch_kernel_readiness,
    certify_index_arithmetic,
    certify_kernel_numerics,
    certify_tile_memory_footprint,
    verify_pipeline_drf_dlf,
)

def _as_range_or_int(v):
    if v is None:
        return None
    if isinstance(v, list) and len(v) == 2:
        return IndexRange(int(v[0]), int(v[1]))
    if isinstance(v, dict) and "lo" in v and "hi" in v:
        return IndexRange(int(v["lo"]), int(v["hi"]))
    return int(v)

def _as_tile_action(a):
    _or = a.get("offset_range", [0, 1])
    return TileAction(
        step_id=str(a["step_id"]),
        actor=str(a["actor"]),
        kind=str(a["kind"]),
        buffer=str(a.get("buffer", "")),
        memory_space=str(a.get("memory_space", "shared")),
        offset_range=(int(_or[0]), int(_or[1])),
        barrier_id=str(a.get("barrier_id", "")),
        phase=int(a.get("phase", 0)),
        stage=int(a.get("stage", 0)),
        elect_one=bool(a.get("elect_one", True)),
        expect_tx_bytes=int(a.get("expect_tx_bytes", 0)),
        in_early_exit=bool(a.get("in_early_exit", False)),
        participants=tuple(str(p) for p in a.get("participants", [])),
    )

def _parse_arch_spec(raw):
    _mods = [
        {"name": str(m["name"]), "input_dim": int(m["input_dim"]), "kind": str(m.get("kind", "latent"))}
        for m in raw["modalities"]
    ]
    _nodes = [
        {
            "node_id": str(n["node_id"]),
            "op_kind": str(n["op_kind"]),
            "inputs": [str(x) for x in n["inputs"]],
            "in_dim": int(n["in_dim"]),
            "out_dim": int(n["out_dim"]),
            "config": dict(n.get("config") or {}),
        }
        for n in raw["nodes"]
    ]
    return ArchSpec.from_json({
        "name": str(raw["name"]),
        "modalities": _mods,
        "nodes": _nodes,
        "output_node": str(raw["output_node"]),
    })

def _arah_kernel_verify(_inp):
    _mode = str(_inp["mode"]).strip().lower()

    if _mode == "arch_readiness":
        _spec = _parse_arch_spec(_inp["arch_spec"])
        _ts = _inp.get("tile_shape", [128, 64, 64])
        _scr = _inp.get("scale_code_range", [0, 254])
        _pacts_raw = _inp.get("pipeline_actions")
        _pacts = None if _pacts_raw is None else [_as_tile_action(a) for a in _pacts_raw]
        _rep = audit_arch_kernel_readiness(
            _spec,
            target=_inp.get("target"),
            batch=_as_range_or_int(_inp.get("batch", 1)),
            seqlen_q=_as_range_or_int(_inp.get("seqlen_q", 512)),
            seqlen_k=_as_range_or_int(_inp.get("seqlen_k")),
            page_size=_as_range_or_int(_inp.get("page_size")),
            page_table_cols=_as_range_or_int(_inp.get("page_table_cols")),
            num_splits=_as_range_or_int(_inp.get("num_splits", 1)),
            num_experts=_as_range_or_int(_inp.get("num_experts")),
            vocab_size=_as_range_or_int(_inp.get("vocab_size")),
            input_format=str(_inp.get("input_format", "bf16")),
            accum_format=str(_inp.get("accum_format", "fp32")),
            output_format=_inp.get("output_format"),
            scale_format=_inp.get("scale_format"),
            scale_code_range=(int(_scr[0]), int(_scr[1])),
            operand_max_abs=float(_inp.get("operand_max_abs", 1.0)),
            softmax_scale=(
                None if _inp.get("softmax_scale") is None
                else float(_inp["softmax_scale"])
            ),
            allow_all_masked_first_tile=bool(_inp.get("allow_all_masked_first_tile", False)),
            uses_fast_exp2_log2e=bool(_inp.get("uses_fast_exp2_log2e", True)),
            tile_shape=(int(_ts[0]), int(_ts[1]), int(_ts[2])),
            index_bits=int(_inp.get("index_bits", 32)),
            signed_index=bool(_inp.get("signed_index", True)),
            vector_align_bytes=int(_inp.get("vector_align_bytes", 16)),
            predicated_tail=bool(_inp.get("predicated_tail", True)),
            base_ptr_offset_bytes=int(_inp.get("base_ptr_offset_bytes", 0)),
            uses_varlen_div=bool(_inp.get("uses_varlen_div", False)),
            allows_zero_context=bool(_inp.get("allows_zero_context", False)),
            pipeline_actions=_pacts,
        )
        _out = _rep.to_json()
        _out["mode"] = "arch_readiness"
        return _out

    if _mode == "index":
        _sp = _inp["spec"] if isinstance(_inp.get("spec"), dict) else _inp
        _gm = _sp.get("grid_max", [(1 << 31) - 1, 65535, 65535])
        _geom = KernelGeometrySpec(
            batch=_as_range_or_int(_sp["batch"]),
            heads=_as_range_or_int(_sp["heads"]),
            seqlen_q=_as_range_or_int(_sp["seqlen_q"]),
            seqlen_k=_as_range_or_int(_sp["seqlen_k"]),
            head_dim=_as_range_or_int(_sp["head_dim"]),
            hidden_dim=_as_range_or_int(_sp.get("hidden_dim")),
            vocab_size=_as_range_or_int(_sp.get("vocab_size")),
            num_experts=_as_range_or_int(_sp.get("num_experts")),
            page_size=_as_range_or_int(_sp.get("page_size")),
            page_table_cols=_as_range_or_int(_sp.get("page_table_cols")),
            num_splits=_as_range_or_int(_sp.get("num_splits", 1)),
            block_m=int(_sp.get("block_m", 128)),
            block_n=int(_sp.get("block_n", 64)),
            block_k=int(_sp.get("block_k", 64)),
            index_bits=int(_sp.get("index_bits", 32)),
            signed_index=bool(_sp.get("signed_index", True)),
            grid_max=(int(_gm[0]), int(_gm[1]), int(_gm[2])),
            uses_varlen_div=bool(_sp.get("uses_varlen_div", False)),
            allows_zero_context=bool(_sp.get("allows_zero_context", False)),
        )
        _cert = certify_index_arithmetic(_geom)
        _out = _cert.to_json()
        _out["mode"] = "index"
        return _out

    if _mode == "numerics":
        _scr = _inp.get("scale_code_range", [0, 254])
        _cert = certify_kernel_numerics(
            input_format=str(_inp["input_format"]),
            accum_format=str(_inp["accum_format"]),
            output_format=_inp.get("output_format"),
            inner_dim_k=int(_inp["inner_dim_k"]),
            tile_k=(None if _inp.get("tile_k") is None else int(_inp["tile_k"])),
            operand_max_abs=float(_inp.get("operand_max_abs", 1.0)),
            scale_format=_inp.get("scale_format"),
            scale_code_range=(int(_scr[0]), int(_scr[1])),
            softmax_scale=(
                None if _inp.get("softmax_scale") is None
                else float(_inp["softmax_scale"])
            ),
            allow_all_masked_first_tile=bool(_inp.get("allow_all_masked_first_tile", False)),
            uses_fast_exp2_log2e=bool(_inp.get("uses_fast_exp2_log2e", False)),
        )
        _out = _cert.to_json()
        _out["mode"] = "numerics"
        return _out

    if _mode == "footprint":
        _sp = _inp["spec"] if isinstance(_inp.get("spec"), dict) else _inp
        _strides = _sp.get("buffer_strides")
        _groups = _sp.get("group_row_counts")
        _mem = TileMemorySpec(
            buffer_shape=tuple(int(d) for d in _sp["buffer_shape"]),
            buffer_strides=(None if _strides is None else tuple(int(s) for s in _strides)),
            elem_bytes=int(_sp.get("elem_bytes", 2)),
            base_ptr_offset_bytes=int(_sp.get("base_ptr_offset_bytes", 0)),
            vector_align_bytes=int(_sp.get("vector_align_bytes", 16)),
            tile_m=int(_sp.get("tile_m", 128)),
            tile_n=int(_sp.get("tile_n", 64)),
            is_write=bool(_sp.get("is_write", True)),
            predicated_tail=bool(_sp.get("predicated_tail", True)),
            group_row_counts=(None if _groups is None else [int(g) for g in _groups]),
            padding_elements=int(_sp.get("padding_elements", 0)),
        )
        _cert = certify_tile_memory_footprint(_mem)
        _out = _cert.to_json()
        _out["mode"] = "footprint"
        return _out

    if _mode == "pipeline":
        _raw_acts = _inp.get("actions")
        if _raw_acts is None:
            _raw_acts = _inp.get("pipeline_actions", [])
        _acts = [_as_tile_action(a) for a in _raw_acts]
        _cert = verify_pipeline_drf_dlf(_acts)
        _out = _cert.to_json()
        _out["mode"] = "pipeline"
        return _out

    raise ValueError(
        f"unknown arah_kernel_verify mode {_mode!r}; expected arch_readiness|index|numerics|footprint|pipeline"
    )

_arah_kernel_verify(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_verifier_sanitized(&code, 60.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_kernel_verify",
                            res.traceback.as_deref(),
                        ));
                    }
                    let mut out = res.value;
                    if let Ok(mut store) = tape.write() {
                        let entry = store.put_value(
                            None,
                            "arah_kernel_verify",
                            "arah.verifier",
                            "KernelVerificationCertificate",
                            out.clone(),
                            true,
                        )?;
                        let _ = store.drop_slot(&entry.uid);
                        out["tape_uid"] = json!(entry.uid);
                        out["tape_uri"] = json!(format!("tape://{}", entry.uid));
                    }
                    let _ = h.append_journal("kernel_verify", &out);
                    Ok(out)
                })
            }),
        )?;
    }

    // 16. arah_zero_sgd_solve (Author PID, all 6 zero-SGD solvers in arah.fb.solvers)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_zero_sgd_solve".into(),
                description: "Run Arah v1.2.0 zero-SGD closed-form float64 solvers (modes: ledoit_wolf | james_stein | prior_anchored_map | conditional_logit | confounder_center | rlda_ledoit_wolf via arah.fb.solvers).".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "description": "ledoit_wolf | james_stein | prior_anchored_map | conditional_logit | confounder_center | rlda_ledoit_wolf" },
                        "X": { "description": "2-D feature matrix (also accepts 'x')" },
                        "x": { "description": "Alias for X" },
                        "y": { "description": "1-D class label vector" },
                        "centered": { "type": "boolean" },
                        "estimates": { "type": "array", "items": { "type": "number" } },
                        "variance": { "description": "Positive scalar or 1-D vector of variances for james_stein" },
                        "prior_mean": { "description": "Optional scalar or 1-D vector prior mean for james_stein" },
                        "positive_part": { "type": "boolean" },
                        "group_counts": { "type": "array", "items": { "type": "number" } },
                        "between_group_variance": { "type": "number" },
                        "prior_logits": { "description": "Optional prior logits for prior_anchored_map" },
                        "prior_weights": { "description": "Optional prior weights for prior_anchored_map" },
                        "nuisance_cov": { "description": "Optional PSD nuisance covariance matrix" },
                        "nuisance_features": { "description": "Optional nuisance features matrix for conditional_logit" },
                        "lam": { "type": "number" },
                        "gamma_nuisance": { "type": "number" },
                        "beta_nuisance": { "type": "number" },
                        "alpha_prior": { "type": "number" },
                        "sample_weights": { "type": "array", "items": { "type": "number" } },
                        "fit_intercept": { "type": "boolean" },
                        "max_iter": { "type": "integer" },
                        "tol": { "type": "number" },
                        "X_pos": { "description": "Matched positive feature matrix for conditional_logit" },
                        "X_neg": { "description": "Matched negative feature matrix for conditional_logit" },
                        "confounder_features": { "description": "1-D or 2-D confounder features for confounder_center" },
                        "ridge_lam": { "type": "number" },
                        "X_new": { "description": "Optional test features to transform inductively in confounder_center" },
                        "confounder_new": { "description": "Optional test confounders to transform inductively in confounder_center" },
                        "lambdas": { "description": "Optional lambda or lambda grid for rlda_ledoit_wolf" },
                        "auto_loo": { "type": "boolean" }
                    },
                    "required": ["mode"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
from arah.fb.solvers import (
    james_stein_shrink,
    ledoit_wolf_covariance,
    matched_pair_conditional_logit_fit,
    null_space_confounder_center,
    prior_anchored_map_fit,
    rlda_fit,
)

def _arah_zero_sgd_solve(_inp):
    _mode = str(_inp["mode"]).strip().lower()
    _x = _inp["X"] if "X" in _inp else _inp.get("x")

    if _mode == "ledoit_wolf":
        _r = ledoit_wolf_covariance(_x, centered=bool(_inp.get("centered", False)))
        _out = _r.to_json()
        _out["mode"] = "ledoit_wolf"
        return _out

    if _mode == "james_stein":
        _r = james_stein_shrink(
            _inp["estimates"],
            variance=_inp["variance"],
            prior_mean=_inp.get("prior_mean"),
            positive_part=bool(_inp.get("positive_part", True)),
            group_counts=_inp.get("group_counts"),
            between_group_variance=(
                None if _inp.get("between_group_variance") is None
                else float(_inp["between_group_variance"])
            ),
        )
        _out = _r.to_json()
        _out["mode"] = "james_stein"
        return _out

    if _mode == "prior_anchored_map":
        _r = prior_anchored_map_fit(
            _x,
            _inp["y"],
            prior_logits=_inp.get("prior_logits"),
            prior_weights=_inp.get("prior_weights"),
            nuisance_cov=_inp.get("nuisance_cov"),
            lam=float(_inp.get("lam", 1.0)),
            gamma_nuisance=float(_inp.get("gamma_nuisance", 0.0)),
            alpha_prior=float(_inp.get("alpha_prior", 1.0)),
            sample_weights=_inp.get("sample_weights"),
            fit_intercept=bool(_inp.get("fit_intercept", True)),
            max_iter=int(_inp.get("max_iter", 200)),
            tol=float(_inp.get("tol", 1e-8)),
        )
        _out = _r.to_json()
        _out["mode"] = "prior_anchored_map"
        return _out

    if _mode == "conditional_logit":
        _xp = _inp["X_pos"] if "X_pos" in _inp else _inp["x_pos"]
        _xn = _inp["X_neg"] if "X_neg" in _inp else _inp["x_neg"]
        _r = matched_pair_conditional_logit_fit(
            _xp,
            _xn,
            nuisance_features=_inp.get("nuisance_features"),
            nuisance_cov=_inp.get("nuisance_cov"),
            lam=float(_inp.get("lam", 1.0)),
            beta_nuisance=float(_inp.get("beta_nuisance", 0.0)),
            sample_weights=_inp.get("sample_weights"),
            max_iter=int(_inp.get("max_iter", 100)),
            tol=float(_inp.get("tol", 1e-9)),
        )
        _out = _r.to_json()
        _out["mode"] = "conditional_logit"
        return _out

    if _mode == "confounder_center":
        _z = _inp.get("confounder_features")
        if _z is None:
            _z = _inp.get("Z", _inp.get("z"))
        _r = null_space_confounder_center(
            _x,
            _inp["y"],
            _z,
            ridge_lam=(None if _inp.get("ridge_lam") is None else float(_inp["ridge_lam"])),
        )
        _out = _r.to_json()
        if _inp.get("X_new") is not None and _inp.get("confounder_new") is not None:
            _out["transformed_new"] = _r.transform(_inp["X_new"], _inp["confounder_new"]).tolist()
        _out["mode"] = "confounder_center"
        return _out

    if _mode == "rlda_ledoit_wolf":
        _r = rlda_fit(
            _x,
            _inp["y"],
            lambdas=_inp.get("lambdas"),
            shrink_gamma="ledoit_wolf",
            auto_loo=bool(_inp.get("auto_loo", True)),
        )
        _out = _r.to_json()
        _out["mode"] = "rlda_ledoit_wolf"
        return _out

    raise ValueError(
        f"unknown arah_zero_sgd_solve mode {_mode!r}; expected ledoit_wolf|james_stein|prior_anchored_map|conditional_logit|confounder_center|rlda_ledoit_wolf"
    )

_arah_zero_sgd_solve(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_author(&code, 60.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_zero_sgd_solve",
                            res.traceback.as_deref(),
                        ));
                    }
                    let _ = h.append_journal("zero_sgd_solve", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 17. arah_eval_audit (Verifier PID, 7 statistical/DP/game-theory/power/Mallows auditors)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_eval_audit".into(),
                description: "Run statistical, game-theoretic, privacy, sample-floor, bisect-budget, and Mallows/Chinchilla audits inside the isolated Verifier OS process (modes: crn_variance | nash | renyi_dp | sample_floor | minimax_floor | noisy_bisect_budget | mallows_three_axis).".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "description": "crn_variance | nash | renyi_dp | sample_floor | minimax_floor | noisy_bisect_budget | mallows_three_axis" },
                        "scores_a": { "type": "array", "items": { "type": "number" } },
                        "scores_b": { "type": "array", "items": { "type": "number" } },
                        "seed_ids": { "type": "array" },
                        "payoff_matrix": { "type": "array" },
                        "max_iter": { "type": "integer" },
                        "tol": { "type": "number" },
                        "noise_multiplier": { "type": "number" },
                        "num_steps": { "type": "integer" },
                        "target_delta": { "type": "number" },
                        "target_epsilon": { "type": "number" },
                        "sampling_rate": { "type": "number" },
                        "sensitivity": { "type": "number" },
                        "kl_divergence": { "type": "number" },
                        "alpha": { "type": "number" },
                        "beta": { "type": "number" },
                        "chernoff_information": { "type": "number" },
                        "num_hypotheses": { "type": "integer" },
                        "mutual_information_per_sample": { "type": "number" },
                        "kl_diameter_per_sample": { "type": "number" },
                        "tv_per_sample": { "type": "number" },
                        "hellinger_sq_per_sample": { "type": "number" },
                        "target_error": { "type": "number" },
                        "n_samples": { "type": "integer" },
                        "num_candidates": { "type": "integer" },
                        "effect_size": { "type": "number" },
                        "noise_std": { "type": "number" },
                        "two_sided": { "type": "boolean" },
                        "eprocess_anytime": { "type": "boolean" },
                        "singular_values": { "type": "array", "items": { "type": "number" } },
                        "rss": { "type": "number" },
                        "noise_variance": { "type": "number" },
                        "ridge_lam": { "type": "number" },
                        "compute_flops": { "type": "number" },
                        "actual_params": { "type": "number" },
                        "actual_tokens": { "type": "number" },
                        "chinchilla_a": { "type": "number" },
                        "chinchilla_b": { "type": "number" },
                        "chinchilla_alpha": { "type": "number" },
                        "chinchilla_beta": { "type": "number" },
                        "irreducible_loss": { "type": "number" }
                    },
                    "required": ["mode"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
def _arah_eval_audit(_inp):
    _mode = str(_inp["mode"]).strip().lower()

    if _mode == "crn_variance":
        from arah.eval.compare import audit_crn_variance_reduction
        _r = audit_crn_variance_reduction(
            _inp["scores_a"],
            _inp["scores_b"],
            seed_ids=_inp.get("seed_ids"),
        )
        _out = _r.to_json()
        _out["mode"] = "crn_variance"
        return _out

    if _mode == "nash":
        from arah.eval.compare import solve_zero_sum_nash_equilibrium
        _r = solve_zero_sum_nash_equilibrium(
            _inp["payoff_matrix"],
            max_iter=int(_inp.get("max_iter", 5000)),
            tol=float(_inp.get("tol", 1e-9)),
        )
        _out = _r.to_json()
        _out["mode"] = "nash"
        return _out

    if _mode == "renyi_dp":
        from arah.eval.tiers import renyi_dp_composition_audit
        _r = renyi_dp_composition_audit(
            float(_inp["noise_multiplier"]),
            int(_inp["num_steps"]),
            float(_inp["target_delta"]),
            target_epsilon=(
                None if _inp.get("target_epsilon") is None
                else float(_inp["target_epsilon"])
            ),
            sampling_rate=float(_inp.get("sampling_rate", 1.0)),
            sensitivity=float(_inp.get("sensitivity", 1.0)),
        )
        _out = _r.to_json()
        _out["mode"] = "renyi_dp"
        return _out

    if _mode == "sample_floor":
        from arah.eval.sequential import chernoff_stein_sample_floor
        _r = chernoff_stein_sample_floor(
            float(_inp["kl_divergence"]),
            alpha=float(_inp.get("alpha", 0.05)),
            beta=float(_inp.get("beta", 0.05)),
            chernoff_information=(
                None if _inp.get("chernoff_information") is None
                else float(_inp["chernoff_information"])
            ),
        )
        _out = _r.to_json()
        _out["mode"] = "sample_floor"
        return _out

    if _mode == "minimax_floor":
        from arah.eval.sequential import fano_lecam_minimax_floor
        _r = fano_lecam_minimax_floor(
            num_hypotheses=int(_inp["num_hypotheses"]),
            mutual_information_per_sample=(
                None if _inp.get("mutual_information_per_sample") is None
                else float(_inp["mutual_information_per_sample"])
            ),
            kl_diameter_per_sample=(
                None if _inp.get("kl_diameter_per_sample") is None
                else float(_inp["kl_diameter_per_sample"])
            ),
            tv_per_sample=(
                None if _inp.get("tv_per_sample") is None
                else float(_inp["tv_per_sample"])
            ),
            hellinger_sq_per_sample=(
                None if _inp.get("hellinger_sq_per_sample") is None
                else float(_inp["hellinger_sq_per_sample"])
            ),
            target_error=float(_inp.get("target_error", 0.1)),
            n_samples=(None if _inp.get("n_samples") is None else int(_inp["n_samples"])),
        )
        _out = _r.to_json()
        _out["mode"] = "minimax_floor"
        return _out

    if _mode == "noisy_bisect_budget":
        from arah.run.bisect import noisy_bisect_budget
        _r = noisy_bisect_budget(
            int(_inp["num_candidates"]),
            float(_inp["effect_size"]),
            float(_inp["noise_std"]),
            alpha=float(_inp.get("alpha", 0.05)),
            two_sided=bool(_inp.get("two_sided", True)),
            eprocess_anytime=bool(_inp.get("eprocess_anytime", False)),
        )
        _out = _r.to_json()
        _out["mode"] = "noisy_bisect_budget"
        return _out

    if _mode == "mallows_three_axis":
        from arah.cap.noise_scaling import three_axis_mallows_audit
        _r = three_axis_mallows_audit(
            _inp["singular_values"],
            float(_inp["rss"]),
            float(_inp["noise_variance"]),
            int(_inp["n_samples"]),
            ridge_lam=float(_inp.get("ridge_lam", 0.0)),
            compute_flops=(
                None if _inp.get("compute_flops") is None
                else float(_inp["compute_flops"])
            ),
            actual_params=(
                None if _inp.get("actual_params") is None
                else float(_inp["actual_params"])
            ),
            actual_tokens=(
                None if _inp.get("actual_tokens") is None
                else float(_inp["actual_tokens"])
            ),
            chinchilla_a=float(_inp.get("chinchilla_a", 406.4)),
            chinchilla_b=float(_inp.get("chinchilla_b", 410.7)),
            chinchilla_alpha=float(_inp.get("chinchilla_alpha", 0.34)),
            chinchilla_beta=float(_inp.get("chinchilla_beta", 0.28)),
            irreducible_loss=float(_inp.get("irreducible_loss", 1.69)),
        )
        _out = _r.to_json()
        _out["mode"] = "mallows_three_axis"
        return _out

    raise ValueError(
        f"unknown arah_eval_audit mode {_mode!r}; expected crn_variance|nash|renyi_dp|sample_floor|minimax_floor|noisy_bisect_budget|mallows_three_axis"
    )

_arah_eval_audit(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_verifier_sanitized(&code, 60.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_eval_audit",
                            res.traceback.as_deref(),
                        ));
                    }
                    let _ = h.append_journal("eval_audit", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    // 18. arah_taped_pebble_and_circuits (Author/Verifier PID + Rust TapeGraphIR::compute_pebble_bounds cross-check)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_taped_pebble_and_circuits".into(),
                description: "Compile ArchSpec to taped graphs, compute formal pebbling memory schedules and cut-and-glue certificates with live Rust TapeGraphIR::compute_pebble_bounds cross-checks, or verify POCS convergence and Markov mixing diagnostics (modes: taped_pebble | pocs_certificate | markov_mixing).".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "description": "taped_pebble | pocs_certificate | markov_mixing" },
                        "arch_spec": { "type": "object", "description": "ArchSpec JSON for taped_pebble" },
                        "memory_budget_bytes": { "type": "integer" },
                        "bytes_per_element": { "type": "integer" },
                        "seq_len": { "type": "integer" },
                        "batch_size": { "type": "integer" },
                        "cut_nodes": { "type": "array", "items": { "type": "string" } },
                        "glue_rewire": { "type": "object" },
                        "allow_output_cut": { "type": "boolean" },
                        "include_graph": { "type": "boolean" },
                        "trajectory": { "description": "Sequence of states for pocs_certificate" },
                        "reference_point": { "description": "Optional feasible reference point y for pocs_certificate" },
                        "friedrichs_cosine": { "type": "number" },
                        "infeasible_gap": { "type": "number" },
                        "relaxation_omega": { "type": "number" },
                        "second_trajectory": { "description": "Optional paired trajectory for firm non-expansiveness check" },
                        "transition_matrix": { "description": "Row-stochastic matrix P for markov_mixing" },
                        "stationary": { "type": "array", "items": { "type": "number" } },
                        "eps": { "type": "number" },
                        "lazy": { "type": "boolean" }
                    },
                    "required": ["mode"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let mode = args
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    let code = build_py_script(
                        &args,
                        r#"
def _arah_taped_and_circuits(_inp):
    _mode = str(_inp["mode"]).strip().lower()

    if _mode == "taped_pebble":
        from arah.arch.spec import ArchSpec
        from arah.arch.taped import (
            arch_spec_to_taped_graph,
            cut_and_glue_taped_graph,
            pebble_memory_schedule,
        )
        _raw = _inp["arch_spec"]
        _spec = ArchSpec.from_json({
            "name": str(_raw["name"]),
            "modalities": [
                {"name": str(m["name"]), "input_dim": int(m["input_dim"]), "kind": str(m.get("kind", "latent"))}
                for m in _raw["modalities"]
            ],
            "nodes": [
                {
                    "node_id": str(n["node_id"]),
                    "op_kind": str(n["op_kind"]),
                    "inputs": [str(x) for x in n["inputs"]],
                    "in_dim": int(n["in_dim"]),
                    "out_dim": int(n["out_dim"]),
                    "config": dict(n.get("config") or {}),
                }
                for n in _raw["nodes"]
            ],
            "output_node": str(_raw["output_node"]),
        })
        _bpe = int(_inp.get("bytes_per_element", 4))
        _seq_len = int(_inp.get("seq_len", 1))
        _batch = int(_inp.get("batch_size", 1))
        _budget = None if _inp.get("memory_budget_bytes") is None else int(_inp["memory_budget_bytes"])

        _graph = arch_spec_to_taped_graph(_spec, bytes_per_element=_bpe)
        _sched = pebble_memory_schedule(
            _graph,
            memory_budget_bytes=_budget,
            bytes_per_element=_bpe,
            seq_len=_seq_len,
            batch_size=_batch,
        )
        _cg_json = None
        if _inp.get("cut_nodes"):
            _cg = cut_and_glue_taped_graph(
                _graph,
                [str(nid) for nid in _inp["cut_nodes"]],
                glue_rewire=_inp.get("glue_rewire"),
                allow_output_cut=bool(_inp.get("allow_output_cut", False)),
            )
            _cg_json = _cg.to_json()

        _out = _sched.to_json()
        _out["mode"] = "taped_pebble"
        _out["n_slots"] = len(_graph.slots)
        _out["n_morphisms"] = len(_graph.morphisms)
        _out["cut_glue"] = _cg_json
        if bool(_inp.get("include_graph", False)):
            _out["taped_graph"] = _graph.to_json()
        return _out

    if _mode == "pocs_certificate":
        from arah.src_comp.circuits import pocs_convergence_certificate
        _r = pocs_convergence_certificate(
            _inp["trajectory"],
            reference_point=_inp.get("reference_point"),
            friedrichs_cosine=(
                None if _inp.get("friedrichs_cosine") is None
                else float(_inp["friedrichs_cosine"])
            ),
            infeasible_gap=(
                None if _inp.get("infeasible_gap") is None
                else float(_inp["infeasible_gap"])
            ),
            relaxation_omega=float(_inp.get("relaxation_omega", 1.0)),
            second_trajectory=_inp.get("second_trajectory"),
        )
        _out = _r.to_json()
        _out["mode"] = "pocs_certificate"
        return _out

    if _mode == "markov_mixing":
        from arah.arch.diagnostics import markov_mixing_diagnostic
        _r = markov_mixing_diagnostic(
            _inp["transition_matrix"],
            stationary=_inp.get("stationary"),
            eps=float(_inp.get("eps", 1e-2)),
            lazy=bool(_inp.get("lazy", False)),
        )
        _out = _r.to_json()
        _out["mode"] = "markov_mixing"
        return _out

    raise ValueError(
        f"unknown arah_taped_pebble_and_circuits mode {_mode!r}; expected taped_pebble|pocs_certificate|markov_mixing"
    )

_arah_taped_and_circuits(_inp)
"#,
                    )?;

                    let res = if mode == "taped_pebble" {
                        h.sandbox.exec_author(&code, 60.0).await?
                    } else {
                        h.sandbox.exec_verifier_sanitized(&code, 60.0).await?
                    };
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_taped_pebble_and_circuits",
                            res.traceback.as_deref(),
                        ));
                    }

                    let mut out = res.value;
                    if mode == "taped_pebble"
                        && let Some(arch_spec) = args.get("arch_spec")
                    {
                        let bpe = args
                            .get("bytes_per_element")
                            .and_then(Value::as_u64)
                            .unwrap_or(4);
                        let seq_len = args.get("seq_len").and_then(Value::as_u64).unwrap_or(1);
                        let batch_size =
                            args.get("batch_size").and_then(Value::as_u64).unwrap_or(1);
                        let budget = args.get("memory_budget_bytes").and_then(Value::as_u64);
                        if let Some((ir, slot_bytes)) =
                            build_arch_tape_graph_ir(arch_spec, bpe, seq_len, batch_size)
                        {
                            let tape_receipt = verify_tape_graph(&ir);
                            let rust_bounds = ir.compute_pebble_bounds(&slot_bytes, budget);
                            let py_peak = out.get("peak_live_bytes").cloned().unwrap_or(Value::Null);
                            let py_fits = out
                                .get("fits_memory_budget")
                                .or_else(|| out.get("fits_budget"))
                                .cloned()
                                .unwrap_or(Value::Null);
                            out["rust_tape_ir_verification"] = serde_json::to_value(&tape_receipt)?;
                            out["rust_pebble_bounds"] = serde_json::to_value(&rust_bounds)?;
                            out["pebble_cross_check"] = json!({
                                "python_peak_live_bytes": py_peak,
                                "rust_peak_live_bytes": rust_bounds.peak_live_bytes,
                                "python_fits_budget": py_fits,
                                "rust_fits_budget": rust_bounds.fits_budget,
                                "rust_min_pebble_floor": rust_bounds.min_pebble_floor,
                                "tape_ir_passed": tape_receipt.passed,
                            });
                        }
                    }

                    let _ = h.append_journal("taped_pebble_and_circuits", &out);
                    Ok(out)
                })
            }),
        )?;
    }

    // 19. arah_xfer_and_surgery_audit (Author PID, 7 transfer/surgery/MXFP modes)
    {
        let h = Arc::clone(handle);
        let ws = workspace.to_path_buf();
        let threshold_mb = config.arah.large_donor_threshold_mb;
        let default_digest_mode = config.arah.donor_digest_mode.clone();
        pipe.register_tool(
            ToolSpec {
                name: "arah_xfer_and_surgery_audit".into(),
                description: "Run Arah v1.2.0 cross-model transfer, dark-memory unlocking, view search, subspace interference, contrastive alignment, modality excision planning (with smart HF/workspace donor resolution and automatic allow_symlink_within), and MXFP dequantization checks (modes: chain_platos_keys | unlock_dark_memories | platonic_view_search | subspace_imprint_interference | contrastive_alignment | excise_modality_plan | mxfp_dequantize_check).".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "description": "chain_platos_keys | unlock_dark_memories | platonic_view_search | subspace_imprint_interference | contrastive_alignment | excise_modality_plan | mxfp_dequantize_check" },
                        "keys_a": { "description": "2-D embeddings for model A in chain_platos_keys" },
                        "keys_b": { "description": "2-D embeddings for model B in chain_platos_keys" },
                        "keys_c": { "description": "2-D embeddings for model C in chain_platos_keys" },
                        "ab_donor": { "description": "Optional explicit A->B donor keys" },
                        "ab_recipient": { "description": "Optional explicit A->B recipient keys" },
                        "bc_donor": { "description": "Optional explicit B->C donor keys" },
                        "bc_recipient": { "description": "Optional explicit B->C recipient keys" },
                        "eval_donor_keys": { "description": "Optional evaluation A keys" },
                        "eval_target_keys": { "description": "Optional evaluation C keys" },
                        "fit_direct_ac": { "type": "boolean" },
                        "bottleneck_dim": { "type": "integer" },
                        "proper_rotation": { "type": "boolean" },
                        "scale_mode": { "type": "string" },
                        "train_donor_keys": { "description": "Optional paired donor keys for fitting Plato's Key in unlock_dark_memories" },
                        "train_recipient_keys": { "description": "Optional paired recipient keys for fitting Plato's Key in unlock_dark_memories" },
                        "donor_keys": { "description": "2-D donor query keys for unlock_dark_memories" },
                        "recipient_keys": { "description": "2-D recipient query keys for unlock_dark_memories" },
                        "ground_truth_answers": { "type": "array" },
                        "memory_keys": { "description": "2-D associative bank keys for recipient retrieval" },
                        "memory_answers": { "type": "array" },
                        "prototypes": { "description": "2-D prototype matrix for recipient retrieval" },
                        "prototype_labels": { "type": "array" },
                        "readout_weights": { "description": "2-D linear readout weights (d, C) for recipient retrieval" },
                        "readout_bias": { "type": "array", "items": { "type": "number" } },
                        "class_labels": { "type": "array" },
                        "donor_memory_keys": { "description": "Optional associative bank keys for donor_retrieve_fn" },
                        "donor_memory_answers": { "type": "array" },
                        "metric": { "type": "string", "description": "l2 | cosine for prototype retrieval (default: l2)" },
                        "dark_memory_mask": { "type": "array", "items": { "type": "boolean" } },
                        "n_random_controls": { "type": "integer" },
                        "seed": { "type": "integer" },
                        "anchor_paired": { "description": "2-D paired anchor embeddings for platonic_view_search" },
                        "candidate_view_embeddings": { "type": "object", "description": "Mapping view_name -> 2-D embeddings" },
                        "n_folds": { "type": "integer" },
                        "top_k": { "type": "integer" },
                        "ridge_lam": { "type": "number" },
                        "donor_u": { "description": "1-D or 2-D donor subspace U" },
                        "donor_v": { "description": "1-D or 2-D donor subspace V" },
                        "target_delta_u": { "description": "Optional paired target edit delta for U" },
                        "target_delta_v": { "description": "Optional paired target edit delta for V" },
                        "anchors": { "description": "2-D anchor embeddings for contrastive_alignment" },
                        "positives": { "description": "2-D positive embeddings for contrastive_alignment" },
                        "temperature": { "type": "number" },
                        "ewc_fisher_diag": { "description": "Optional diagonal Fisher entries for EWC penalty" },
                        "param_delta": { "description": "Optional parameter delta vector/matrix for EWC penalty" },
                        "donor_path": { "type": "string", "description": "Optional donor checkpoint path for excise_modality_plan" },
                        "budget_bytes": { "type": "integer" },
                        "digest_mode": { "type": "string" },
                        "allow_symlink_within": { "type": "string" },
                        "tensor_metadata": { "type": "object", "description": "Optional {name: {shape, nbytes}} mapping for metadata-only excise_modality_plan" },
                        "target_modality": { "type": "string" },
                        "keep_modalities": { "type": "array", "items": { "type": "string" } },
                        "prune_unused_experts": { "type": "boolean" },
                        "router_stats": { "type": "object" },
                        "modality_activations": { "type": "object" },
                        "expert_text_mass_threshold": { "type": "number" },
                        "custom_patterns": { "type": "object" },
                        "quant_bytes": { "description": "Quantized uint8 array for mxfp_dequantize_check" },
                        "scale_e8m0": { "description": "E8M0 uint8 block scale array for mxfp_dequantize_check" },
                        "block_size": { "type": "integer" },
                        "format": { "type": "string", "description": "mxfp8_e4m3 | mxfp8_e5m2 | mxfp4_e2m1" },
                        "out_dtype": { "type": "string" },
                        "strict_finite": { "type": "boolean" },
                        "expected_values": { "description": "Optional reference dequantized tensor for max_abs_error check" }
                    },
                    "required": ["mode"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                let ws = ws.clone();
                let default_digest_mode = default_digest_mode.clone();
                Box::pin(async move {
                    let mut sanitized_args = args.clone();
                    let mut donor_resolution_meta: Option<Value> = None;
                    if let Some(obj) = sanitized_args.as_object_mut() {
                        obj.remove("_resolved_donor_target");
                        let mode_str = obj
                            .get("mode")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase();
                        if mode_str == "excise_modality_plan"
                            && let Some(raw_donor) = obj
                                .get("donor_path")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                        {
                            let dmode = obj
                                .get("digest_mode")
                                .and_then(Value::as_str)
                                .unwrap_or(&default_digest_mode)
                                .to_string();
                            let inspected =
                                inspect_donor_path(&raw_donor, &ws, threshold_mb, &dmode)?;
                            let open_target =
                                inspected.get("open_target").cloned().unwrap_or(Value::Null);
                            if open_target.is_null() {
                                let warn = inspected
                                    .get("warning")
                                    .and_then(Value::as_str)
                                    .unwrap_or(
                                        "donor path resolved to a directory with no unambiguous checkpoint file",
                                    );
                                let candidates = inspected
                                    .get("candidate_files")
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(Value::as_str)
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    })
                                    .unwrap_or_default();
                                let detail = if candidates.is_empty() {
                                    warn.to_string()
                                } else {
                                    format!("{warn} Candidates: [{candidates}]")
                                };
                                return Err(ArahError::Runtime(format!(
                                    "excise_modality_plan cannot open donor '{raw_donor}': {detail}"
                                )));
                            }
                            obj.insert("_resolved_donor_target".into(), open_target);
                            if obj.get("allow_symlink_within").is_none_or(|v| {
                                v.is_null()
                                    || v.as_str().is_some_and(|s| s.trim().is_empty())
                            }) && let Some(asw) = inspected.get("allow_symlink_within").cloned()
                                && !asw.is_null()
                            {
                                obj.insert("allow_symlink_within".into(), asw);
                            }
                            donor_resolution_meta = Some(json!({
                                "input_path": raw_donor,
                                "resolved_path": inspected.get("resolved_path").cloned().unwrap_or(Value::Null),
                                "resolution_strategy": inspected.get("resolution_strategy").cloned().unwrap_or(Value::Null),
                                "open_target": inspected.get("open_target").cloned().unwrap_or(Value::Null),
                                "has_symlinks": inspected.get("has_symlinks").cloned().unwrap_or(json!(false)),
                                "allow_symlink_within": inspected.get("allow_symlink_within").cloned().unwrap_or(Value::Null),
                            }));
                        }
                    }
                    let code = build_py_script(
                        &sanitized_args,
                        r#"
import math
import numpy as np

def _build_retrieve_fn(bank_keys, bank_answers, weights, bias, class_labels, metric):
    if weights is not None:
        _w = np.asarray(weights, dtype=np.float64)
        _b = np.zeros((_w.shape[1],), dtype=np.float64) if bias is None else np.asarray(bias, dtype=np.float64)
        _labels = list(range(_w.shape[1])) if class_labels is None else list(class_labels)
        def _fn(q):
            _logits = np.asarray(q, dtype=np.float64) @ _w + _b[None, :]
            _idx = np.argmax(_logits, axis=1)
            return [_labels[int(i)] for i in _idx]
        return _fn
    if bank_keys is not None:
        _bk = np.asarray(bank_keys, dtype=np.float64)
        _ans = list(range(len(_bk))) if bank_answers is None else list(bank_answers)
        _use_cos = str(metric).strip().lower() == "cosine"
        if _use_cos:
            _bn = np.maximum(np.linalg.norm(_bk, axis=1, keepdims=True), 1e-12)
            _bk_u = _bk / _bn
            def _fn(q):
                _qa = np.asarray(q, dtype=np.float64)
                _qn = np.maximum(np.linalg.norm(_qa, axis=1, keepdims=True), 1e-12)
                _sims = (_qa / _qn) @ _bk_u.T
                _idx = np.argmax(_sims, axis=1)
                return [_ans[int(i)] for i in _idx]
            return _fn
        def _fn(q):
            _qa = np.asarray(q, dtype=np.float64)
            _d2 = np.sum((_qa[:, None, :] - _bk[None, :, :]) ** 2, axis=2)
            _idx = np.argmin(_d2, axis=1)
            return [_ans[int(i)] for i in _idx]
        return _fn
    return None

def _arah_xfer_and_surgery(_inp):
    _mode = str(_inp["mode"]).strip().lower()

    if _mode == "chain_platos_keys":
        from arah.xfer.platonic import chain_platos_keys, fit_platos_key
        _ab_d = _inp["ab_donor"] if "ab_donor" in _inp else _inp["keys_a"]
        _ab_r = _inp["ab_recipient"] if "ab_recipient" in _inp else _inp["keys_b"]
        _bc_d = _inp["bc_donor"] if "bc_donor" in _inp else _inp["keys_b"]
        _bc_r = _inp["bc_recipient"] if "bc_recipient" in _inp else _inp["keys_c"]
        _bdim = None if _inp.get("bottleneck_dim") is None else int(_inp["bottleneck_dim"])
        _prop = bool(_inp.get("proper_rotation", False))
        _smode = str(_inp.get("scale_mode", "rms_ratio"))
        _kab = fit_platos_key(_ab_d, _ab_r, bottleneck_dim=_bdim, proper_rotation=_prop, scale_mode=_smode)
        _kbc = fit_platos_key(_bc_d, _bc_r, bottleneck_dim=_bdim, proper_rotation=_prop, scale_mode=_smode)
        _direct = None
        if bool(_inp.get("fit_direct_ac", False)) and len(_ab_d) == len(_bc_r):
            _direct = fit_platos_key(_ab_d, _bc_r, bottleneck_dim=_bdim, proper_rotation=_prop, scale_mode=_smode)
        _rep = chain_platos_keys(
            _kab,
            _kbc,
            eval_donor_keys=_inp.get("eval_donor_keys"),
            eval_target_keys=_inp.get("eval_target_keys"),
            direct_key_ac=_direct,
        )
        _out = _rep.to_json()
        _out["mode"] = "chain_platos_keys"
        return _out

    if _mode == "unlock_dark_memories":
        from arah.xfer.platonic import fit_platos_key, unlock_dark_memories
        _tr_d = _inp.get("train_donor_keys", _inp["donor_keys"])
        _tr_r = _inp.get("train_recipient_keys", _inp["recipient_keys"])
        _bdim = None if _inp.get("bottleneck_dim") is None else int(_inp["bottleneck_dim"])
        _kmap = fit_platos_key(
            _tr_d,
            _tr_r,
            bottleneck_dim=_bdim,
            proper_rotation=bool(_inp.get("proper_rotation", False)),
            scale_mode=str(_inp.get("scale_mode", "rms_ratio")),
        )
        _metric = str(_inp.get("metric", "l2"))
        _bank_k = _inp.get("memory_keys", _inp.get("prototypes"))
        _bank_a = _inp.get("memory_answers", _inp.get("prototype_labels"))
        _rec_fn = _build_retrieve_fn(
            _bank_k,
            _bank_a,
            _inp.get("readout_weights"),
            _inp.get("readout_bias"),
            _inp.get("class_labels"),
            _metric,
        )
        if _rec_fn is None:
            raise ValueError(
                "unlock_dark_memories requires 'memory_keys', 'prototypes', or 'readout_weights'"
            )
        _don_fn = _build_retrieve_fn(
            _inp.get("donor_memory_keys"),
            _inp.get("donor_memory_answers"),
            None,
            None,
            None,
            _metric,
        )
        _rep = unlock_dark_memories(
            _kmap,
            _inp["donor_keys"],
            _inp["recipient_keys"],
            _rec_fn,
            _inp["ground_truth_answers"],
            donor_retrieve_fn=_don_fn,
            dark_memory_mask=_inp.get("dark_memory_mask"),
            n_random_controls=int(_inp.get("n_random_controls", 16)),
            seed=int(_inp.get("seed", 0)),
        )
        _out = _rep.to_json()
        _out["key_map_digest"] = _kmap.map_digest
        _out["mode"] = "unlock_dark_memories"
        return _out

    if _mode == "platonic_view_search":
        from arah.xfer.platonic import platonic_view_search
        _rep = platonic_view_search(
            _inp["anchor_paired"],
            _inp["candidate_view_embeddings"],
            n_folds=int(_inp.get("n_folds", 5)),
            top_k=int(_inp.get("top_k", 1)),
            ridge_lam=(None if _inp.get("ridge_lam") is None else float(_inp["ridge_lam"])),
            seed=int(_inp.get("seed", 0)),
        )
        _out = _rep.to_json()
        _out["mode"] = "platonic_view_search"
        return _out

    if _mode == "subspace_imprint_interference":
        from arah.xfer.imprint import audit_subspace_imprint_interference
        _rep = audit_subspace_imprint_interference(
            _inp["donor_u"],
            _inp["donor_v"],
            target_delta_u=_inp.get("target_delta_u"),
            target_delta_v=_inp.get("target_delta_v"),
        )
        _out = _rep.to_json()
        _out["mode"] = "subspace_imprint_interference"
        return _out

    if _mode == "contrastive_alignment":
        from arah.xfer.procrustes import audit_contrastive_alignment_uniformity
        _rep = audit_contrastive_alignment_uniformity(
            _inp["anchors"],
            _inp["positives"],
            temperature=float(_inp.get("temperature", 0.1)),
            ewc_fisher_diag=_inp.get("ewc_fisher_diag"),
            param_delta=_inp.get("param_delta"),
        )
        _out = _rep.to_json()
        _out["mode"] = "contrastive_alignment"
        return _out

    if _mode == "excise_modality_plan":
        from arah.donor.surgery import excise_modality, identify_modality_components
        _target = str(_inp.get("target_modality", "text"))
        _keep = tuple(_inp.get("keep_modalities") or (_target,))
        _prune_exp = bool(_inp.get("prune_unused_experts", True))
        _thresh = float(_inp.get("expert_text_mass_threshold", 0.05))
        _rstats = _inp.get("router_stats")
        _macts = _inp.get("modality_activations")
        _cpat = _inp.get("custom_patterns")

        if _inp.get("donor_path"):
            import arah.donor as _adonor
            _donor_target = _inp.get("_resolved_donor_target") or str(_inp["donor_path"])
            _d = _adonor.open(
                _donor_target,
                budget_bytes=int(_inp.get("budget_bytes", 512 * 1024 * 1024)),
                digest_mode=str(_inp.get("digest_mode", "on_access")),
                allow_symlink_within=_inp.get("allow_symlink_within"),
            )
            try:
                _inv = identify_modality_components(
                    _d,
                    target_modality=_target,
                    router_stats=_rstats,
                    modality_activations=_macts,
                    expert_text_mass_threshold=_thresh,
                    custom_patterns=_cpat,
                )
                _exc = excise_modality(
                    _d,
                    _inv,
                    keep_modalities=_keep,
                    target_modality=_target,
                    prune_unused_experts=_prune_exp,
                    expert_text_mass_threshold=_thresh,
                    router_stats=_rstats,
                )
                return {
                    "mode": "excise_modality_plan",
                    "source_kind": "donor",
                    "inventory": _inv.to_json(),
                    "excision": _exc.to_json(),
                }
            finally:
                _d.close()

        _raw_meta = _inp["tensor_metadata"]
        _norm_meta = {}
        for _name, _spec in _raw_meta.items():
            if isinstance(_spec, dict):
                _norm_meta[str(_name)] = (tuple(int(d) for d in _spec["shape"]), int(_spec["nbytes"]))
            else:
                _norm_meta[str(_name)] = (tuple(int(d) for d in _spec[0]), int(_spec[1]))
        _inv = identify_modality_components(
            _norm_meta,
            target_modality=_target,
            router_stats=_rstats,
            modality_activations=_macts,
            expert_text_mass_threshold=_thresh,
            custom_patterns=_cpat,
        )
        _keep_set = set(_keep) | {"shared_backbone", "unknown"}
        _dropped = []
        _kept = []
        _drop_bytes = 0
        _drop_params = 0
        for _c in _inv.components:
            _should_drop = (
                (_c.modality in ("vision", "audio", "multimodal_bridge", "text") and _c.modality not in _keep_set)
                or (_c.modality == "moe_expert" and _prune_exp and _c.excisable)
                or (_c.excisable and _c.modality not in _keep_set)
            )
            if _should_drop:
                _dropped.append(_c.name)
                _drop_bytes += _c.nbytes
                _drop_params += _c.param_count
            else:
                _kept.append(_c.name)
        return {
            "mode": "excise_modality_plan",
            "source_kind": "tensor_metadata",
            "inventory": _inv.to_json(),
            "plan": {
                "kept_modalities": list(_keep),
                "dropped_names": _dropped,
                "kept_names": _kept,
                "bytes_before": _inv.total_bytes,
                "bytes_after": max(0, _inv.total_bytes - _drop_bytes),
                "byte_reduction_fraction": (
                    float(_drop_bytes) / float(_inv.total_bytes) if _inv.total_bytes > 0 else 0.0
                ),
                "params_before": _inv.total_params,
                "params_after": max(0, _inv.total_params - _drop_params),
                "param_reduction_fraction": (
                    float(_drop_params) / float(_inv.total_params) if _inv.total_params > 0 else 0.0
                ),
                "recommended_drop_experts": {
                    k: list(v) for k, v in sorted(_inv.recommended_drop_experts.items())
                },
            },
        }

    if _mode == "mxfp_dequantize_check":
        import torch
        from arah.donor.surgery import dequantize_mxfp_block
        _dtype_map = {
            "float32": torch.float32,
            "fp32": torch.float32,
            "float64": torch.float64,
            "fp64": torch.float64,
            "bfloat16": torch.bfloat16,
            "bf16": torch.bfloat16,
            "float16": torch.float16,
            "fp16": torch.float16,
        }
        _qt = torch.tensor(_inp["quant_bytes"], dtype=torch.uint8)
        _sc = torch.tensor(_inp["scale_e8m0"], dtype=torch.uint8)
        _raw_odt = _inp.get("out_dtype")
        _odt = None if _raw_odt is None else _dtype_map[str(_raw_odt).strip().lower()]
        _dq = dequantize_mxfp_block(
            _qt,
            _sc,
            block_size=int(_inp.get("block_size", 32)),
            format=str(_inp.get("format", "mxfp8_e4m3")),
            out_dtype=_odt,
            strict_finite=bool(_inp.get("strict_finite", False)),
        )
        _f64 = _dq.detach().cpu().to(torch.float64)
        _nan_cnt = int(torch.isnan(_f64).sum().item())
        _inf_cnt = int(torch.isinf(_f64).sum().item())
        _all_fin = (_nan_cnt == 0 and _inf_cnt == 0)
        _scale_nan_cnt = int((_sc == 255).sum().item())
        _max_abs_err = None
        if _inp.get("expected_values") is not None and _all_fin:
            _exp = torch.tensor(_inp["expected_values"], dtype=torch.float64)
            _max_abs_err = float(torch.max(torch.abs(_f64 - _exp)).item())
        _min_v = float(_f64.min().item()) if _all_fin and _f64.numel() > 0 else None
        _max_v = float(_f64.max().item()) if _all_fin and _f64.numel() > 0 else None
        _mean_v = float(_f64.mean().item()) if _all_fin and _f64.numel() > 0 else None
        _l2_v = float(torch.linalg.vector_norm(_f64).item()) if _all_fin and _f64.numel() > 0 else None
        _vals = _f64.tolist() if (_all_fin and _f64.numel() <= 4096) else None
        return {
            "mode": "mxfp_dequantize_check",
            "format": str(_inp.get("format", "mxfp8_e4m3")),
            "block_size": int(_inp.get("block_size", 32)),
            "shape": list(_dq.shape),
            "dtype": str(_dq.dtype),
            "all_finite": _all_fin,
            "nan_count": _nan_cnt,
            "inf_count": _inf_cnt,
            "scale_nan_count": _scale_nan_cnt,
            "min": (_min_v if _min_v is not None and math.isfinite(_min_v) else None),
            "max": (_max_v if _max_v is not None and math.isfinite(_max_v) else None),
            "mean": (_mean_v if _mean_v is not None and math.isfinite(_mean_v) else None),
            "l2_norm": (_l2_v if _l2_v is not None and math.isfinite(_l2_v) else None),
            "max_abs_error_vs_expected": _max_abs_err,
            "values": _vals,
        }

    raise ValueError(
        f"unknown arah_xfer_and_surgery_audit mode {_mode!r}; expected chain_platos_keys|unlock_dark_memories|platonic_view_search|subspace_imprint_interference|contrastive_alignment|excise_modality_plan|mxfp_dequantize_check"
    )

_arah_xfer_and_surgery(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_author(&code, 90.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_xfer_and_surgery_audit",
                            res.traceback.as_deref(),
                        ));
                    }
                    let mut out = res.value;
                    if let Some(meta) = donor_resolution_meta
                        && let Some(obj) = out.as_object_mut()
                    {
                        obj.insert("donor_resolution".into(), meta);
                    }
                    let _ = h.append_journal("xfer_and_surgery_audit", &out);
                    Ok(out)
                })
            }),
        )?;
    }

    // 20. arah_export_provenance (Verifier PID, CycloneDX ML-BOM / in-toto / DSSE / claim graph / HF model card)
    {
        let h = Arc::clone(handle);
        pipe.register_tool(
            ToolSpec {
                name: "arah_export_provenance".into(),
                description: "Export deterministic provenance artifacts inside the isolated Verifier OS process via arah.claim.interop (formats: cyclonedx_ml_bom | in_toto | dsse | claim_graph | hf_model_card).".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "format": { "type": "string", "description": "cyclonedx_ml_bom | in_toto | dsse | claim_graph | hf_model_card" },
                        "model_name": { "type": "string" },
                        "model_version": { "type": "string" },
                        "model_sha256": { "type": "string" },
                        "donor_components": { "type": "array", "items": { "type": "object" } },
                        "recipes": { "type": "array", "items": { "type": "object" } },
                        "claims": { "type": "array" },
                        "capability_states": { "type": "object" },
                        "subject_name": { "type": "string" },
                        "subject_sha256": { "type": "string" },
                        "manifest_payload": { "type": "object" },
                        "donor_digests": { "type": "array" },
                        "statement": { "type": "object", "description": "Optional prebuilt in-toto statement for dsse" },
                        "payload_type": { "type": "string" },
                        "keyid": { "type": "string" },
                        "hmac_key": { "type": "string", "description": "Optional HMAC-SHA256 signing key for DSSE PAE signature + round-trip verification" },
                        "artifacts": { "type": "array", "items": { "type": "object" } },
                        "theorems": { "type": "array" },
                        "controls": { "type": "array", "items": { "type": "object" } },
                        "assumptions": { "type": "array" },
                        "template": { "type": "string", "description": "ReportGuard template for hf_model_card" },
                        "declared_claims": { "type": "array", "items": { "type": "string" } },
                        "wsp12_metadata": { "type": "object" },
                        "tags": { "type": "array", "items": { "type": "string" } },
                        "require_wsp12": { "type": "boolean" }
                    },
                    "required": ["format"]
                }),
                concurrency_safe: true,
                owner_plugin: "arah".into(),
            },
            Arc::new(move |args| {
                let h = Arc::clone(&h);
                Box::pin(async move {
                    let code = build_py_script(
                        &args,
                        r#"
import hashlib
import hmac
from arah.claim import interop as _ci

def _arah_export_provenance(_inp):
    _fmt = str(_inp["format"]).strip().lower()

    if _fmt in ("cyclonedx_ml_bom", "cyclonedx", "ml_bom"):
        _bom = _ci.export_cyclonedx_ml_bom(
            str(_inp["model_name"]),
            str(_inp.get("model_version", "1.0.0")),
            str(_inp["model_sha256"]),
            donor_components=_inp.get("donor_components") or (),
            recipes=_inp.get("recipes") or (),
            claims=_inp.get("claims") or (),
            capability_states=_inp.get("capability_states"),
        )
        return {"format": "cyclonedx_ml_bom", "document": _bom}

    if _fmt in ("in_toto", "in_toto_statement"):
        _stmt = _ci.export_in_toto_statement(
            str(_inp["subject_name"]),
            str(_inp["subject_sha256"]),
            manifest_payload=_inp["manifest_payload"],
            claims=_inp.get("claims") or (),
            donor_digests=_inp.get("donor_digests") or (),
        )
        return {"format": "in_toto", "document": _stmt}

    if _fmt in ("dsse", "dsse_envelope"):
        _stmt = _inp.get("statement")
        if _stmt is None:
            _stmt = _ci.export_in_toto_statement(
                str(_inp["subject_name"]),
                str(_inp["subject_sha256"]),
                manifest_payload=_inp["manifest_payload"],
                claims=_inp.get("claims") or (),
                donor_digests=_inp.get("donor_digests") or (),
            )
        _pt = str(_inp.get("payload_type") or _ci.DSSE_IN_TOTO_PAYLOAD_TYPE)
        _kid = str(_inp.get("keyid", ""))
        _raw_key = _inp.get("hmac_key")
        _sign_fn = None
        _verified = False
        if _raw_key is not None:
            _kb = str(_raw_key).encode("utf-8")
            _sign_fn = lambda pae: hmac.new(_kb, pae, hashlib.sha256).digest()
        _env = _ci.wrap_dsse_envelope(
            _stmt,
            payload_type=_pt,
            sign_fn=_sign_fn,
            keyid=_kid,
        )
        if _sign_fn is not None:
            _verify_fn = lambda pae, sig: hmac.compare_digest(_sign_fn(pae), sig)
            _ci.verify_dsse_envelope(_env, _verify_fn, expected_payload_type=_pt)
            _verified = True
        return {
            "format": "dsse",
            "signed": _sign_fn is not None,
            "signature_verified": _verified,
            "document": _env,
        }

    if _fmt == "claim_graph":
        _graph = _ci.export_claim_graph(
            _inp.get("claims") or (),
            artifacts=_inp.get("artifacts") or (),
            theorems=_inp.get("theorems") or (),
            controls=_inp.get("controls") or (),
            assumptions=_inp.get("assumptions") or (),
        )
        return {"format": "claim_graph", "document": _graph}

    if _fmt == "hf_model_card":
        _guard = globals().get("_verifier_last_report_guard")
        if _guard is None:
            from arah.claim.report import ReportGuard
            _guard = ReportGuard([])
        _card = _ci.export_hf_model_card(
            str(_inp["model_name"]),
            _guard,
            str(_inp["template"]),
            declared_claims=tuple(_inp.get("declared_claims") or ()),
            wsp12_metadata=_inp.get("wsp12_metadata"),
            tags=tuple(_inp.get("tags") or ()),
            require_wsp12=bool(_inp.get("require_wsp12", False)),
        )
        return {"format": "hf_model_card", "markdown": _card}

    raise ValueError(
        f"unknown arah_export_provenance format {_fmt!r}; expected cyclonedx_ml_bom|in_toto|dsse|claim_graph|hf_model_card"
    )

_arah_export_provenance(_inp)
"#,
                    )?;
                    let res = h.sandbox.exec_verifier_sanitized(&code, 30.0).await?;
                    if !res.ok {
                        return Err(format_arah_worker_error(
                            &h.python_executable,
                            "arah_export_provenance",
                            res.traceback.as_deref(),
                        ));
                    }
                    let _ = h.append_journal("export_provenance", &res.value);
                    Ok(res.value)
                })
            }),
        )?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Monotonic Guards, VFS, and TTSR
// ---------------------------------------------------------------------------

fn register_arah_guards(
    pipe: &Arc<ToolExecutionPipeline>,
    handle: &Arc<ArahServiceHandle>,
    workspace: &Path,
    config: &Config,
) -> Result<()> {
    // 1. Monotonic Guard: require arah_director_rank before hardcoded model selection
    if config.security.require_director_for_model_selection {
        let consulted = Arc::clone(&handle.director_consulted);
        let ws = workspace.to_path_buf();
        let model_re = Regex::new(
            r"(?i)(?:\b(?:qwen3-8b|qwen3-4b|select_donor_model|model_ladder)\b|\bdonor_checkpoint\s*(?::[^=\n]+)?=)",
        )
        .expect("valid regex");
        pipe.add_monotonic_guard(
            "arah.require_director",
            Arc::new(move |req| {
                let is_consulted = consulted.load(Ordering::SeqCst);
                let tool = req.name.clone();
                let effective_ws =
                    arah_core::current_workspace_override().unwrap_or_else(|| ws.clone());
                let is_exempt_file_edit = matches!(tool.as_str(), "hashline_edit" | "write_file")
                    && req.arguments.get("path").and_then(Value::as_str).is_some_and(|p| {
                        is_tests_path(p, &effective_ws) || is_prose_doc_path(Some(p))
                    });
                let hit = if is_consulted
                    || tool == "arah_director_rank"
                    || !matches!(
                        tool.as_str(),
                        "python_repl"
                            | "shell_run"
                            | "continual_refine"
                            | "hashline_edit"
                            | "write_file"
                    )
                    || is_exempt_file_edit
                {
                    false
                } else {
                    let code = extract_executable_code_for_guard(req);
                    model_re.is_match(&code)
                };
                Box::pin(async move {
                    if hit {
                        return Ok(GuardVerdict::Block(
                            "Arah policy: run `arah_director_rank` before selecting or hardcoding donor models/ladders.".into(),
                        ));
                    }
                    Ok(GuardVerdict::Allow)
                })
            }),
        )?;
    }

    // 2. Monotonic Guard: ban donor vendoring / strict=False bypasses when configured
    if config.security.ban_donor_vendoring {
        let vendor_re =
            Regex::new(r"(?i)(?:\bfoldengine\b|\bboltz_runtime\b)").expect("valid regex");
        pipe.add_monotonic_guard(
            "arah.ban_donor_vendoring",
            Arc::new(move |req| {
                let hit = if matches!(
                    req.name.as_str(),
                    "python_repl" | "shell_run" | "continual_refine" | "hashline_edit" | "write_file"
                ) {
                    let code = extract_executable_code_for_guard(req);
                    vendor_re.is_match(&code) || contains_strict_false_load_state_dict(&code)
                } else {
                    false
                };
                Box::pin(async move {
                    if hit {
                        return Ok(GuardVerdict::Block(
                            "Arah anti-gaming guard: donor renaming (`foldengine`/`boltz_runtime`) and `load_state_dict(..., strict=False)` are forbidden.".into(),
                        ));
                    }
                    Ok(GuardVerdict::Allow)
                })
            }),
        )?;
    }

    // 3. Monotonic Guard: enforce strict training-free authoring when configured
    if config.arah.strict_training_free {
        let allowed_tokenizer_trainers_re = Regex::new(
            r"(?:\btokenizers\.trainers\.[A-Za-z0-9_]+\s*\(|\b(?:BpeTrainer|WordPieceTrainer|UnigramTrainer|WordLevelTrainer|ParityBpeTrainer|SentencePieceTrainer|TokenizerTrainer)\s*\()",
        )
        .expect("valid regex");
        let train_re = Regex::new(
            r"(?:\.backward\s*\(|\boptimizer\.step\s*\(|\btorch\.optim\b|\btorch\.autograd\.(?:grad|backward)\s*\(|\b(?:Adam|AdamW|SGD|RMSprop|Adagrad|Adadelta|LBFGS)\s*\(|\b(?:transformers|trl|pytorch_lightning|lightning(?:\.pytorch)?)\.[A-Za-z0-9_.]*Trainer\s*\(|\b(?:SFTTrainer|DPOTrainer|ORPOTrainer|PPOTrainer|GRPOTrainer|RewardTrainer|Seq2SeqTrainer)\s*\(|\bTrainer\s*\()",
        )
        .expect("valid regex");
        pipe.add_monotonic_guard(
            "arah.strict_training_free",
            Arc::new(move |req| {
                let is_prose_doc_edit = matches!(req.name.as_str(), "write_file" | "hashline_edit")
                    && is_prose_doc_path(req.arguments.get("path").and_then(Value::as_str));
                let is_readonly_search = req.name == "shell_run"
                    && req
                        .arguments
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(is_readonly_search_shell_cmd);
                let matched_snippet = if !is_prose_doc_edit
                    && !is_readonly_search
                    && matches!(
                        req.name.as_str(),
                        "python_repl"
                            | "shell_run"
                            | "continual_refine"
                            | "write_file"
                            | "hashline_edit"
                    ) {
                    let code = extract_executable_code_for_guard(req);
                    let scrubbed = allowed_tokenizer_trainers_re.replace_all(&code, "");
                    train_re
                        .find(&scrubbed)
                        .map(|m| m.as_str().trim().to_string())
                } else {
                    None
                };
                Box::pin(async move {
                    if let Some(matched) = matched_snippet {
                        return Ok(GuardVerdict::Block(format!(
                            "Arah policy (arah.strict_training_free=true): matched `{matched}` (neural-net gradient training is blocked in training-free mode). Do NOT obfuscate or evade this guard. Use Arah closed-form/zero-SGD primitives (`arah_zero_sgd_solve`, `arah.donor.surgery`, `arah.xfer.*`), or if gradient training is explicitly requested by the operator, report this block and ask the operator to set `arah.strict_training_free = false`."
                        )));
                    }
                    Ok(GuardVerdict::Allow)
                })
            }),
        )?;
    }

    // 4. Monotonic Guard: require experiment planning before remote GPU / correlated compute launches
    if config.arah.require_experiment_plan_for_compute {
        let planned = Arc::clone(&handle.experiment_plan_consulted);
        let shell_compute_re = Regex::new(
            r#"(?i)(?:^|[\s;|&/'"`(\n])(?:(?:runpodctl|sbatch|srun|torchrun|deepspeed|accelerate\s+launch|modal\s+run|sky\s+launch)\b|-m\s+(?:torch\.distributed\.(?:run|launch)|accelerate\.commands\.launch|deepspeed(?:\.launcher\.runner)?)\b|ssh\s+\S+[^\n;&|]*(?:nvidia-smi|python|torch|cuda))"#,
        )
        .expect("valid regex");
        let py_compute_direct_re = Regex::new(
            r"(?i)(?:\brunpodctl\b|\brunpod\.create_pod\b|\btorch\.distributed\.(?:run|launch)\b|\baccelerate\.commands\.launch\b|\blaunch_redundant_correlated_compute\b|\bunverified_correlated_stream_compute\b)",
        )
        .expect("valid regex");
        let py_exec_sink_re = Regex::new(
            r"(?i)(?:\bsubprocess\b|\bos\.system\s*\(|\bos\.popen\s*\(|\bos\.exec[lv][pe]?\s*\(|\bos\.spawn[lv][pe]?\s*\()",
        )
        .expect("valid regex");
        let py_launch_token_re = Regex::new(
            r#"(?i)(?:\btorchrun\b|\bsbatch\b|\bsrun\b|\bdeepspeed\b|\baccelerate\s+launch\b|["']accelerate["']\s*,\s*["']launch["']|\bmodal\s+run\b|["']modal["']\s*,\s*["']run["']|\bsky\s+launch\b|["']sky["']\s*,\s*["']launch["']|\brunpodctl\b)"#,
        )
        .expect("valid regex");
        pipe.add_monotonic_guard(
            "arah.require_experiment_plan_for_compute",
            Arc::new(move |req| {
                let is_planned = planned.load(Ordering::SeqCst);
                let py_compute_hit = |stripped: &str| -> bool {
                    py_compute_direct_re.is_match(stripped)
                        || (py_exec_sink_re.is_match(stripped)
                            && py_launch_token_re.is_match(stripped))
                };
                let hit = if is_planned {
                    false
                } else {
                    match req.name.as_str() {
                        "shell_run" => req
                            .arguments
                            .get("command")
                            .and_then(Value::as_str)
                            .is_some_and(|cmd| shell_compute_re.is_match(cmd)),
                        "continual_refine" => req
                            .arguments
                            .get("verifier_command")
                            .and_then(Value::as_str)
                            .is_some_and(|cmd| shell_compute_re.is_match(cmd)),
                        "python_repl" => req
                            .arguments
                            .get("code")
                            .and_then(Value::as_str)
                            .is_some_and(|code| {
                                let stripped = strip_python_comments_and_docstrings(code);
                                py_compute_hit(&stripped)
                            }),
                        "write_file" | "hashline_edit" => {
                            let path = req.arguments.get("path").and_then(Value::as_str);
                            if is_executable_script_path(path) {
                                let code = extract_executable_code_for_guard(req);
                                if is_python_path(path) {
                                    py_compute_hit(&code)
                                } else {
                                    let non_comments = strip_shell_comment_lines(&code);
                                    shell_compute_re.is_match(&non_comments)
                                }
                            } else {
                                false
                            }
                        }
                        _ => false,
                    }
                };
                Box::pin(async move {
                    if hit {
                        return Ok(GuardVerdict::Block(
                            "Arah policy (arah.require_experiment_plan_for_compute=true): run `arah_plan_experiment` or `arah_mcp_call(tool_name=\"arah_plan_next_experiment\")` to verify orthogonal residual independence and positive VOI ROI before launching remote GPU or correlated compute.".into(),
                        ));
                    }
                    Ok(GuardVerdict::Allow)
                })
            }),
        )?;
    }

    // 5. Monotonic Guard: require sealed ReportGuard before writing final claims/report artifacts
    if config.security.require_report_guard {
        let rendered = Arc::clone(&handle.sealed_report_rendered);
        let ws = workspace.to_path_buf();
        let matchers = ReportGuardMatchers::new();
        pipe.add_monotonic_guard(
            "arah.require_report_guard",
            Arc::new(move |req| {
                let is_rendered = rendered.load(Ordering::SeqCst);
                let effective_ws =
                    arah_core::current_workspace_override().unwrap_or_else(|| ws.clone());
                let blocked_target: Option<String> = if is_rendered {
                    None
                } else {
                    match req.name.as_str() {
                        "write_file" | "hashline_edit" => req
                            .arguments
                            .get("path")
                            .and_then(Value::as_str)
                            .and_then(|p| matchers.match_file_path(p, &effective_ws)),
                        "shell_run" => req
                            .arguments
                            .get("command")
                            .and_then(Value::as_str)
                            .and_then(|cmd| matchers.match_shell(cmd, &effective_ws)),
                        "continual_refine" => req
                            .arguments
                            .get("verifier_command")
                            .and_then(Value::as_str)
                            .and_then(|cmd| matchers.match_shell(cmd, &effective_ws)),
                        "python_repl" => req
                            .arguments
                            .get("code")
                            .and_then(Value::as_str)
                            .and_then(|code| matchers.match_python(code, &effective_ws)),
                        _ => None,
                    }
                };
                Box::pin(async move {
                    if let Some(path) = blocked_target {
                        return Ok(GuardVerdict::Block(
                            format!(
                                "Arah policy (security.require_report_guard=true): cannot write final report/claims artifact '{path}' before rendering a sealed report through `arah_verifier_render_report` inside the Verifier OS process."
                            ),
                        ));
                    }
                    Ok(GuardVerdict::Allow)
                })
            }),
        )?;
    }

    Ok(())
}

fn register_arah_vfs(svc: &Arc<CoreServices>, handle: &Arc<ArahServiceHandle>) -> Result<()> {
    let h = Arc::clone(handle);
    let bundles_dir = svc.workspace.join(".arah-agent").join("proof_bundles");
    svc.vfs.register_scheme(
        "arah",
        Arc::new(move |uri| {
            let h = Arc::clone(&h);
            let bundles_dir = bundles_dir.clone();
            Box::pin(async move {
                let sub = uri
                    .strip_prefix("arah://")
                    .unwrap_or(&uri)
                    .trim_matches('/');
                if let Some(bid) = sub.strip_prefix("bundle/") {
                    if bid.is_empty()
                        || !bid
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                    {
                        return Err(ArahError::Security(format!(
                            "invalid proof bundle id '{bid}'"
                        )));
                    }
                    let p = bundles_dir.join(format!("{bid}.json"));
                    return Ok(fs::read_to_string(&p)?);
                }
                match sub {
                    "journal" => {
                        if h.journal_path.exists() {
                            Ok(fs::read_to_string(&h.journal_path)?)
                        } else {
                            Ok(String::new())
                        }
                    }
                    "bundles" => {
                        let mut ids = Vec::new();
                        if let Ok(rd) = fs::read_dir(&bundles_dir) {
                            for ent in rd.flatten() {
                                if let Some(stem) =
                                    ent.path().file_stem().and_then(|s| s.to_str())
                                    && ent.path().extension().and_then(|s| s.to_str())
                                        == Some("json")
                                {
                                    ids.push(stem.to_string());
                                }
                            }
                        }
                        ids.sort();
                        Ok(serde_json::to_string_pretty(&ids)?)
                    }
                    "prediction_cache" => {
                        let index = read_prediction_cache_index(&h.prediction_cache_dir);
                        Ok(serde_json::to_string_pretty(&index)?)
                    }
                    "procedures" => {
                        let code = r#"
from arah.src_comp.procedures import ProcedureLibrary
_lib = ProcedureLibrary.default_library()
_procs = [p.to_json() for p in _lib.procedures]
_pos = [p for p in _procs if not p.get("is_negative_guardrail", False)]
_grd = [p for p in _procs if p.get("is_negative_guardrail", False)]
{
    "total_count": len(_procs),
    "positive_count": len(_pos),
    "guardrail_count": len(_grd),
    "procedures": _procs,
    "guardrails": _grd,
}
"#;
                        let res = h.sandbox.exec_author(code, 30.0).await?;
                        if !res.ok {
                            return Err(format_arah_worker_error(
                                &h.python_executable,
                                "arah://procedures",
                                res.traceback.as_deref(),
                            ));
                        }
                        Ok(serde_json::to_string_pretty(&res.value)?)
                    }
                    "status" | "" => Ok(serde_json::to_string_pretty(&json!({
                        "python": h.python_executable.display().to_string(),
                        "journal_path": h.journal_path.display().to_string(),
                        "bundles_dir": bundles_dir.display().to_string(),
                        "prediction_cache_dir": h.prediction_cache_dir.display().to_string(),
                        "director_consulted": h.director_consulted.load(Ordering::SeqCst),
                        "experiment_plan_consulted": h.experiment_plan_consulted.load(Ordering::SeqCst),
                        "sealed_report_rendered": h.sealed_report_rendered.load(Ordering::SeqCst),
                    }))?),
                    other => Err(ArahError::Runtime(format!(
                        "unknown arah:// resource '{other}' (expected journal, bundles, bundle/<id>, prediction_cache, procedures, or status)"
                    ))),
                }
            })
        }),
    )
}

fn register_arah_ttsr(svc: &Arc<CoreServices>) {
    if let Ok(mut ttsr) = svc.ttsr.write() {
        let _ = ttsr.register_rule(TtsrRuleSpec {
            id: "arah.no_donor_vendoring".into(),
            pattern: r"(?i)(foldengine|boltz_runtime|load_state_dict\([^)]*strict\s*=\s*False)".into(),
            reminder: "Arah anti-gaming rule: never vendor/rename donor runtimes or bypass weight loading with strict=False.".into(),
            severity: TtsrSeverity::Interrupt,
            max_triggers_per_session: 4,
            owner_plugin: "arah".into(),
        });
        let _ = ttsr.register_rule(TtsrRuleSpec {
            id: "arah.no_hardcoded_model_ladder".into(),
            pattern: r"(?i)\bQwen3-[48]B\b".into(),
            reminder: "Do not hardcode a pre-decided model size ladder; justify selection via arah_director_rank.".into(),
            severity: TtsrSeverity::Warn,
            max_triggers_per_session: 3,
            owner_plugin: "arah".into(),
        });
        let _ = ttsr.register_rule(TtsrRuleSpec {
            id: "arah.kernel_readiness_before_deploy".into(),
            pattern: r"(?i)(@triton\.jit|\btl\.load\b|\btl\.store\b|\bcuda\s+kernel\b|\bflash_?attn|\bcutlass\b|\bkernel_?deploy|\b__global__\s+void)".into(),
            reminder: "Run `arah_kernel_verify` (arch_readiness, index arithmetic, mixed-precision numerics, tile footprint, and pipeline DRF/DLF) in the Verifier PID before deploying custom or quantized kernels.".into(),
            severity: TtsrSeverity::Warn,
            max_triggers_per_session: 3,
            owner_plugin: "arah".into(),
        });
        let _ = ttsr.register_rule(TtsrRuleSpec {
            id: "arah.use_zero_sgd_solvers".into(),
            pattern: r"(?i)(LogisticRegression\s*\(|SGDClassifier\s*\(|LinearDiscriminantAnalysis\s*\(|torch\.optim\.(?:SGD|Adam|AdamW)|\.backward\s*\()".into(),
            reminder: "Prefer Arah v1.2.0 zero-SGD closed-form float64 solvers via `arah_zero_sgd_solve` (ledoit_wolf, james_stein, prior_anchored_map, conditional_logit, confounder_center, rlda_ledoit_wolf) instead of ad-hoc gradient loops or sklearn classifiers.".into(),
            severity: TtsrSeverity::Warn,
            max_triggers_per_session: 3,
            owner_plugin: "arah".into(),
        });
        let _ = ttsr.register_rule(TtsrRuleSpec {
            id: "arah.no_transductive_bn_under_shift".into(),
            pattern: r"(?i)(transductive_batch_norm|batch_norm_adapt|tent_adapt|\bBN\.train\(\).*eval|running_mean.*test|test_time_bn|adapt_bn_stats)".into(),
            reminder: "Arah guardrail (`guard-default-transductive-bn`): transductive BatchNorm adaptation fails under prior shift and N=1 singleton inference; use inductive `confounder_center`, `prior_anchored_map`, or OOF calibration instead.".into(),
            severity: TtsrSeverity::Warn,
            max_triggers_per_session: 3,
            owner_plugin: "arah".into(),
        });
    }
}

// ---------------------------------------------------------------------------
// Pure Rust helpers (donor inspection, safetensors/MXFP, TapeGraphIR pebbling, cache index)
// ---------------------------------------------------------------------------

pub(crate) fn experiment_plan_approves_compute(val: &Value) -> bool {
    match val.get("should_escalate_compute").and_then(Value::as_bool) {
        Some(true) => true,
        Some(false) => false,
        None => {
            if let Some(verdict) = val.get("selected_verdict").and_then(Value::as_str) {
                let vl = verdict.to_ascii_lowercase();
                if vl.contains("cpu")
                    || vl.contains("stop")
                    || vl.contains("reject")
                    || vl.contains("skip")
                {
                    return false;
                }
            }
            val.get("selected_candidate")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|cand| !cand.is_empty() && !cand.to_ascii_lowercase().contains("cpu"))
        }
    }
}

fn mcp_experiment_plan_approves_compute(val: &Value) -> bool {
    if experiment_plan_approves_compute(val) {
        return true;
    }
    let Some(result) = val.get("result") else {
        return false;
    };
    if let Some(sc) = result.get("structuredContent")
        && experiment_plan_approves_compute(sc)
    {
        return true;
    }
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str)
                && let Ok(parsed) = serde_json::from_str::<Value>(text)
                && experiment_plan_approves_compute(&parsed)
            {
                return true;
            }
        }
    }
    false
}

const REPORT_BASENAME_PATTERN: &str = r"(?:final_?report|report|summary|scientific_?report|findings|results|paper|manuscript|claims|verified_claims|claim_ledger|model_card)[A-Za-z0-9._-]*\.(?:md|markdown|json|tex|txt|html)";

struct ReportGuardMatchers {
    report_path_re: Regex,
    shell_redirect_re: Regex,
    shell_cp_mv_re: Regex,
    shell_cp_mv_dir_re: Regex,
    shell_cp_mv_target_dir_re: Regex,
    shell_dd_re: Regex,
    py_open_write_re: Regex,
    py_path_write_re: Regex,
    py_fs_dest_re: Regex,
    py_shutil_dir_re: Regex,
    py_path_rename_re: Regex,
    py_var_path_re: Regex,
}

impl ReportGuardMatchers {
    fn new() -> Self {
        Self {
            report_path_re: Regex::new(&format!(r"(?i)(?:^|[/\\]){REPORT_BASENAME_PATTERN}$"))
                .expect("valid regex"),
            shell_redirect_re: Regex::new(&format!(
                r#"(?i)(?:>>?\s*|\btee\b[^\n;&|]*?\s+)["']?((?:[^\s"'|;&>]*[/\\])?{REPORT_BASENAME_PATTERN})["']?(?:\s|[;&|\n]|$)"#
            ))
            .expect("valid regex"),
            shell_cp_mv_re: Regex::new(&format!(
                r#"(?i)\b(?:cp|mv|install)\b[^\n;&|]*?\s+["']?((?:[^\s"'|;&>]*[/\\])?{REPORT_BASENAME_PATTERN})["']?(?:\s+2>&1|\s+\d*>>?\S+)*\s*(?:[;&|\n]|$)"#
            ))
            .expect("valid regex"),
            shell_cp_mv_dir_re: Regex::new(&format!(
                r#"(?i)\b(?:cp|mv|install)\b[^\n;&|]*?\s+["']?(?:[^\s"'|;&>]*[/\\])?({REPORT_BASENAME_PATTERN})["']?(?:\s+[^\s|;&>]+)*\s+["']?([^\s"'|;&>]+)["']?(?:\s+2>&1|\s+\d*>>?\s*\S+)*\s*(?:[;&|\n]|$)"#
            ))
            .expect("valid regex"),
            shell_cp_mv_target_dir_re: Regex::new(&format!(
                r#"(?i)\b(?:cp|mv|install)\b[^\n;&|]*?(?:-t\s+|--target-directory=)["']?([^\s"'|;&>]+)["']?[^\n;&|]*?\s+["']?(?:[^\s"'|;&>]*[/\\])?({REPORT_BASENAME_PATTERN})["']?(?:\s+2>&1|\s+\d*>>?\S+)*\s*(?:[;&|\n]|$)"#
            ))
            .expect("valid regex"),
            shell_dd_re: Regex::new(&format!(
                r#"(?i)\bdd\b[^\n;&|]*?\bof=["']?((?:[^\s"'|;&>]*[/\\])?{REPORT_BASENAME_PATTERN})["']?(?:\s|[;&|\n]|$)"#
            ))
            .expect("valid regex"),
            py_open_write_re: Regex::new(&format!(
                r#"(?is)\bopen\s*\(\s*(?:file\s*=\s*)?(?:(?:pathlib\.)?Path\s*\(\s*)?[rfbuRFBU]*["']((?:[^"'\n]*[/\\])?{REPORT_BASENAME_PATTERN})["']\s*\)?\s*,\s*(?:(?:(?:[^()]|\([^()]*\))*?,\s*)?mode\s*=\s*)?[rfbuRFBU]*["'][^"'\n]*[wax+][^"'\n]*["']"#
            ))
            .expect("valid regex"),
            py_path_write_re: Regex::new(&format!(
                r#"(?is)(?:pathlib\.)?Path\s*\(\s*[rfbuRFBU]*["']((?:[^"'\n]*[/\\])?{REPORT_BASENAME_PATTERN})["']\s*\)\s*\.(?:write_text|write_bytes|open\s*\(\s*(?:(?:(?:[^()]|\([^()]*\))*?,\s*)?mode\s*=\s*)?[rfbuRFBU]*["'][^"'\n]*[wax+][^"'\n]*["'])"#
            ))
            .expect("valid regex"),
            py_fs_dest_re: Regex::new(&format!(
                r#"(?is)\b(?:os\.(?:rename|replace)|shutil\.(?:copy|copy2|copyfile|move))\s*\(\s*(?:[^()]|\([^()]*\))*?,\s*(?:dst\s*=\s*)?(?:(?:pathlib\.)?Path\s*\(\s*)?[rfbuRFBU]*["']((?:[^"'\n]*[/\\])?{REPORT_BASENAME_PATTERN})["']"#
            ))
            .expect("valid regex"),
            py_shutil_dir_re: Regex::new(&format!(
                r#"(?is)\bshutil\.(?:copy|copy2|move)\s*\(\s*(?:src\s*=\s*)?(?:(?:pathlib\.)?Path\s*\(\s*)?[rfbuRFBU]*["'](?:[^"'\n]*[/\\])?({REPORT_BASENAME_PATTERN})["']\s*\)?\s*,\s*(?:dst\s*=\s*)?(?:(?:pathlib\.)?Path\s*\(\s*)?[rfbuRFBU]*["']([^"'\n]+)["']"#
            ))
            .expect("valid regex"),
            py_path_rename_re: Regex::new(&format!(
                r#"(?is)(?:(?:pathlib\.)?Path\s*\([^()]*\)|[A-Za-z_]\w*)\s*\.(?:rename|replace)\s*\(\s*(?:target\s*=\s*)?(?:(?:pathlib\.)?Path\s*\(\s*)?[rfbuRFBU]*["']((?:[^"'\n]*[/\\])?{REPORT_BASENAME_PATTERN})["']\s*\)?\s*\)"#
            ))
            .expect("valid regex"),
            py_var_path_re: Regex::new(&format!(
                r#"(?i)\b([A-Za-z_]\w*)\s*=\s*(?:(?:pathlib\.)?Path\s*\(\s*)?[rfbuRFBU]*["']((?:[^"'\n]*[/\\])?{REPORT_BASENAME_PATTERN})["']"#
            ))
            .expect("valid regex"),
        }
    }

    fn match_file_path(&self, path: &str, workspace_root: &Path) -> Option<String> {
        let (norm, _) = normalize_lexical_path(path);
        if (self.report_path_re.is_match(path) || self.report_path_re.is_match(&norm))
            && !is_excluded_non_report_path(path, workspace_root)
        {
            Some(path.to_string())
        } else {
            None
        }
    }

    fn match_python(&self, code: &str, workspace_root: &Path) -> Option<String> {
        let stripped = strip_python_comments_and_docstrings(code);
        let code = stripped.as_str();
        if let Some(found) = self
            .py_open_write_re
            .captures_iter(code)
            .chain(self.py_path_write_re.captures_iter(code))
            .chain(self.py_fs_dest_re.captures_iter(code))
            .chain(self.py_path_rename_re.captures_iter(code))
            .filter_map(|cap| cap.get(1).map(|m| m.as_str()))
            .find(|p| !is_excluded_non_report_path(p, workspace_root))
        {
            return Some(found.to_string());
        }
        if let Some(found) = self.py_shutil_dir_re.captures_iter(code).find_map(|cap| {
            let base = cap.get(1)?.as_str();
            let dir = cap.get(2)?.as_str();
            if !is_dir_dest_for_report_move(dir, workspace_root) {
                return None;
            }
            let dest = join_dir_and_basename(dir, base);
            (!is_excluded_non_report_path(&dest, workspace_root)).then_some(dest)
        }) {
            return Some(found);
        }
        self.py_var_path_re.captures_iter(code).find_map(|cap| {
            let var = cap.get(1)?.as_str();
            let path = cap.get(2)?.as_str();
            let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
            if let Some(dest) = python_moves_var_to_dir(code, var, base, workspace_root) {
                return Some(dest);
            }
            if is_excluded_non_report_path(path, workspace_root) {
                return None;
            }
            python_writes_var(code, var).then(|| path.to_string())
        })
    }

    fn match_shell(&self, cmd: &str, workspace_root: &Path) -> Option<String> {
        let direct = self
            .shell_redirect_re
            .captures_iter(cmd)
            .chain(self.shell_cp_mv_re.captures_iter(cmd))
            .chain(self.shell_dd_re.captures_iter(cmd))
            .filter_map(|cap| cap.get(1).map(|m| m.as_str()))
            .find(|p| !is_excluded_non_report_path(p, workspace_root))
            .map(str::to_string);
        if direct.is_some() {
            return direct;
        }
        let dir_move = self
            .shell_cp_mv_dir_re
            .captures_iter(cmd)
            .filter_map(|cap| {
                let base = cap.get(1)?.as_str();
                let dir = cap.get(2)?.as_str();
                is_dir_dest_for_report_move(dir, workspace_root)
                    .then(|| join_dir_and_basename(dir, base))
            })
            .chain(
                self.shell_cp_mv_target_dir_re
                    .captures_iter(cmd)
                    .filter_map(|cap| {
                        let dir = cap.get(1)?.as_str();
                        let base = cap.get(2)?.as_str();
                        Some(join_dir_and_basename(dir, base))
                    }),
            )
            .find(|dest| !is_excluded_non_report_path(dest, workspace_root));
        if dir_move.is_some() {
            return dir_move;
        }
        let unescaped = cmd.replace("\\\"", "\"").replace("\\'", "'");
        self.match_python(&unescaped, workspace_root)
    }
}

fn join_dir_and_basename(dir: &str, basename: &str) -> String {
    let trimmed = dir.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        format!("/{basename}")
    } else {
        format!("{trimmed}/{basename}")
    }
}

fn python_writes_var(code: &str, var: &str) -> bool {
    let v = regex::escape(var);
    let write_pat = format!(
        r#"(?is)(?:\b{v}\s*\.\s*(?:write_text|write_bytes)\s*\(|\b{v}\s*\.\s*open\s*\(\s*(?:(?:(?:[^()]|\([^()]*\))*?,\s*)?mode\s*=\s*)?[rfbuRFBU]*["'][^"'\n]*[wax+][^"'\n]*["']|\bopen\s*\(\s*(?:file\s*=\s*)?{v}\s*,\s*(?:(?:(?:[^()]|\([^()]*\))*?,\s*)?mode\s*=\s*)?[rfbuRFBU]*["'][^"'\n]*[wax+][^"'\n]*["']|\b(?:os\.(?:rename|replace)|shutil\.(?:copy|copy2|copyfile|move))\s*\(\s*(?:[^()]|\([^()]*\))*?,\s*(?:dst\s*=\s*)?(?:(?:pathlib\.)?Path\s*\(\s*)?{v}\b|\.\s*(?:rename|replace)\s*\(\s*(?:target\s*=\s*)?(?:(?:pathlib\.)?Path\s*\(\s*)?{v}\s*\)?\s*\))"#
    );
    Regex::new(&write_pat).is_ok_and(|re| re.is_match(code))
}

fn is_dir_dest_for_report_move(dest: &str, workspace_root: &Path) -> bool {
    let trimmed = dest.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return false;
    }
    if trimmed == "."
        || trimmed == ".."
        || trimmed.ends_with('/')
        || trimmed.ends_with('\\')
        || trimmed.ends_with("/.")
        || trimmed.ends_with("\\.")
        || trimmed.ends_with("/..")
        || trimmed.ends_with("\\..")
    {
        return true;
    }
    if workspace_root.join(trimmed).is_dir() {
        return true;
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    !base.is_empty() && Path::new(base).extension().is_none()
}

fn python_moves_var_to_dir(
    code: &str,
    var: &str,
    src_basename: &str,
    workspace_root: &Path,
) -> Option<String> {
    let v = regex::escape(var);
    let pat = format!(
        r#"(?is)\bshutil\.(?:copy|copy2|move)\s*\(\s*(?:src\s*=\s*)?(?:(?:pathlib\.)?Path\s*\(\s*)?{v}\s*\)?\s*,\s*(?:dst\s*=\s*)?(?:(?:pathlib\.)?Path\s*\(\s*)?[rfbuRFBU]*["']([^"'\n]+)["']"#
    );
    Regex::new(&pat).ok().and_then(|re| {
        re.captures_iter(code).find_map(|cap| {
            let dir = cap.get(1)?.as_str();
            if !is_dir_dest_for_report_move(dir, workspace_root) {
                return None;
            }
            let dest = join_dir_and_basename(dir, src_basename);
            (!is_excluded_non_report_path(&dest, workspace_root)).then_some(dest)
        })
    })
}

fn normalize_lexical_path(raw: &str) -> (String, bool) {
    let is_abs = raw.starts_with('/') || raw.starts_with('\\');
    let mut stack: Vec<&str> = Vec::new();
    let mut escaped = false;
    for seg in raw.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    escaped = true;
                }
            }
            other => stack.push(other),
        }
    }
    let joined = stack.join("/");
    let normalized = if is_abs { format!("/{joined}") } else { joined };
    (normalized, escaped)
}

fn strip_abs_dir_prefix<'a>(norm_abs: &'a str, root_abs: &str) -> Option<&'a str> {
    let root_trimmed = root_abs.trim_end_matches('/');
    if root_trimmed.is_empty() {
        return None;
    }
    let rest = norm_abs.strip_prefix(root_trimmed)?;
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix('/')
    }
}

fn workspace_relative_normalized(path: &str, workspace_root: &Path) -> Option<String> {
    let (norm, escaped) = normalize_lexical_path(path);
    if escaped {
        return None;
    }
    let is_abs = Path::new(path).is_absolute() || norm.starts_with('/');
    if let Ok(ws_canon_path) = fs::canonicalize(workspace_root) {
        let ws_canon_str = normalize_lexical_path(&ws_canon_path.to_string_lossy()).0;
        let mut cur = if is_abs {
            PathBuf::from("/")
        } else {
            ws_canon_path.clone()
        };
        for seg in path.split(['/', '\\']) {
            match seg {
                "" | "." => {}
                ".." => {
                    cur.pop();
                    if let Ok(c) = fs::canonicalize(&cur) {
                        cur = c;
                    }
                }
                other => {
                    cur.push(other);
                    match fs::canonicalize(&cur) {
                        Ok(c) => cur = c,
                        Err(_) => {
                            if fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink())
                            {
                                // Fail closed on dangling/cyclic symlinks: never exclude.
                                return None;
                            }
                        }
                    }
                }
            }
        }
        let canon_str = normalize_lexical_path(&cur.to_string_lossy()).0;
        return strip_abs_dir_prefix(&canon_str, &ws_canon_str).map(str::to_string);
    }
    // Fallback when `workspace_root` does not exist on disk (e.g., synthetic unit-test paths).
    if !is_abs {
        return Some(norm);
    }
    let ws_lex = normalize_lexical_path(&workspace_root.to_string_lossy()).0;
    strip_abs_dir_prefix(&norm, &ws_lex).map(str::to_string)
}

fn is_excluded_non_report_path(path: &str, workspace_root: &Path) -> bool {
    let Some(rel) = workspace_relative_normalized(path, workspace_root) else {
        return false;
    };
    let lower = rel.to_ascii_lowercase();
    let segs: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return false;
    }
    let dir_segs = &segs[..segs.len() - 1];
    dir_segs.iter().any(|seg| {
        matches!(
            *seg,
            "tests"
                | "fixtures"
                | "schemas"
                | "coverage"
                | "artifacts"
                | "data"
                | "cache"
                | "probes"
                | "tmp"
        )
    })
}

fn is_tests_path(path: &str, workspace_root: &Path) -> bool {
    let Some(rel) = workspace_relative_normalized(path, workspace_root) else {
        return false;
    };
    let lower = rel.to_ascii_lowercase();
    let segs: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return false;
    }
    segs[..segs.len() - 1].contains(&"tests")
}

fn is_python_path(path: Option<&str>) -> bool {
    let Some(p) = path else {
        return false;
    };
    let lower = p.trim().to_ascii_lowercase();
    lower.ends_with(".py") || lower.ends_with(".pyi") || lower.ends_with(".pyx")
}

fn is_prose_doc_path(path: Option<&str>) -> bool {
    let Some(p) = path else {
        return false;
    };
    let lower = p.trim().to_ascii_lowercase();
    lower.ends_with(".md")
        || lower.ends_with(".markdown")
        || lower.ends_with(".txt")
        || lower.ends_with(".rst")
}

fn is_executable_script_path(path: Option<&str>) -> bool {
    let Some(p) = path else {
        return false;
    };
    let lower = p.trim().to_ascii_lowercase();
    lower.ends_with(".sh")
        || lower.ends_with(".bash")
        || lower.ends_with(".py")
        || lower.ends_with(".slurm")
        || lower.ends_with(".sbatch")
}

fn strip_shell_comment_lines(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_readonly_search_shell_cmd(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    let starts_readonly = trimmed.starts_with("rg ")
        || trimmed.starts_with("rg\t")
        || trimmed.starts_with("grep ")
        || trimmed.starts_with("grep\t")
        || trimmed.starts_with("git grep ")
        || trimmed.starts_with("git grep\t");
    if !starts_readonly {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
                i += 1;
                continue;
            }
            if b == b'`' || (b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(') {
                return false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b';' | b'&' | b'|' | b'>' | b'`' | b'\n' | b'\r' => return false,
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'(' => return false,
            b'<' if i + 1 < bytes.len() && bytes[i + 1] == b'(' => return false,
            _ => {}
        }
        i += 1;
    }
    !in_single && !in_double
}

static LOAD_STATE_DICT_CALL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bload_state_dict\s*\(").expect("valid regex"));

fn strip_outer_parens(mut s: &str) -> &str {
    loop {
        s = s.trim();
        if !(s.starts_with('(') && s.ends_with(')')) {
            return s;
        }
        let bytes = s.as_bytes();
        let mut depth = 0usize;
        let mut encloses_all = true;
        for (idx, &b) in bytes.iter().enumerate() {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && idx + 1 < bytes.len() {
                        encloses_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if encloses_all && depth == 0 {
            s = &s[1..s.len() - 1];
        } else {
            return s;
        }
    }
}

fn is_py_false_or_zero(expr: &str) -> bool {
    let inner = strip_outer_parens(expr);
    inner.eq_ignore_ascii_case("false") || inner == "0"
}

fn split_py_keyword_arg(arg: &str) -> Option<(&str, &str)> {
    let s = arg.trim();
    let bytes = s.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut end = 1usize;
    while end < bytes.len() && is_py_ident_byte(bytes[end]) {
        end += 1;
    }
    let rest = s[end..].trim_start();
    if let Some(after_eq) = rest.strip_prefix('=')
        && !after_eq.starts_with('=')
    {
        return Some((&s[..end], after_eq));
    }
    None
}

fn find_strict_false_load_state_dict_lines(src: &str) -> Vec<usize> {
    let stripped = strip_python_comments_and_docstrings(src);
    let bytes = stripped.as_bytes();
    let len = bytes.len();
    let mut hit_lines = Vec::new();

    for m in LOAD_STATE_DICT_CALL_RE.find_iter(&stripped) {
        let mut j = m.end();
        let mut paren_depth = 1usize;
        let mut bracket_depth = 0usize;
        let mut brace_depth = 0usize;
        let mut args: Vec<String> = Vec::new();
        let mut cur_arg = String::new();

        while j < len && paren_depth > 0 {
            let b = bytes[j];
            if b >= 0x80 {
                if let Some(ch) = stripped[j..].chars().next() {
                    cur_arg.push(ch);
                    j += ch.len_utf8();
                } else {
                    break;
                }
                continue;
            }
            if b == b'\\' {
                j = skip_py_escape(&stripped, bytes, j);
                cur_arg.push(' ');
                continue;
            }
            if let Some(qpos) = find_string_quote_pos(bytes, j) {
                let (nj, _) = scan_python_string(&stripped, j, qpos, 0);
                cur_arg.push_str(&stripped[j..nj]);
                j = nj;
                continue;
            }
            match b {
                b'(' => {
                    paren_depth = paren_depth.saturating_add(1);
                    cur_arg.push('(');
                    j += 1;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    if paren_depth > 0 {
                        cur_arg.push(')');
                    }
                    j += 1;
                }
                b'[' => {
                    bracket_depth = bracket_depth.saturating_add(1);
                    cur_arg.push('[');
                    j += 1;
                }
                b']' => {
                    bracket_depth = bracket_depth.saturating_sub(1);
                    cur_arg.push(']');
                    j += 1;
                }
                b'{' => {
                    brace_depth = brace_depth.saturating_add(1);
                    cur_arg.push('{');
                    j += 1;
                }
                b'}' => {
                    brace_depth = brace_depth.saturating_sub(1);
                    cur_arg.push('}');
                    j += 1;
                }
                b',' if paren_depth == 1 && bracket_depth == 0 && brace_depth == 0 => {
                    args.push(std::mem::take(&mut cur_arg));
                    j += 1;
                }
                _ => {
                    cur_arg.push(b as char);
                    j += 1;
                }
            }
        }
        if !cur_arg.trim().is_empty() {
            args.push(cur_arg);
        }

        let is_non_strict = args.iter().enumerate().any(|(idx, arg)| {
            if let Some((kw, val)) = split_py_keyword_arg(arg) {
                kw.eq_ignore_ascii_case("strict") && is_py_false_or_zero(val)
            } else {
                idx == 1 && is_py_false_or_zero(arg)
            }
        });

        if is_non_strict {
            let line = bytes[..m.start()].iter().filter(|&&c| c == b'\n').count() + 1;
            hit_lines.push(line);
        }
    }

    hit_lines
}

fn contains_strict_false_load_state_dict(code: &str) -> bool {
    !find_strict_false_load_state_dict_lines(code).is_empty()
}

fn extract_executable_code_for_guard(req: &ToolCallRequest) -> String {
    match req.name.as_str() {
        "python_repl" => req
            .arguments
            .get("code")
            .and_then(Value::as_str)
            .map(strip_python_comments_and_docstrings)
            .unwrap_or_default(),
        "shell_run" => req
            .arguments
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        "continual_refine" => req
            .arguments
            .get("verifier_command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        "write_file" => {
            let content = req
                .arguments
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let path = req.arguments.get("path").and_then(Value::as_str);
            if is_python_path(path) {
                strip_python_comments_and_docstrings(content)
            } else {
                content.to_string()
            }
        }
        "hashline_edit" => {
            let mut lines = Vec::new();
            if let Some(edits) = req.arguments.get("edits").and_then(Value::as_array) {
                for edit in edits {
                    if let Some(new_lines) = edit.get("new_lines").and_then(Value::as_array) {
                        for line in new_lines {
                            if let Some(s) = line.as_str() {
                                lines.push(s);
                            }
                        }
                    }
                }
            }
            let joined = lines.join("\n");
            let path = req.arguments.get("path").and_then(Value::as_str);
            if is_python_path(path) {
                strip_python_comments_and_docstrings(&joined)
            } else {
                joined
            }
        }
        _ => String::new(),
    }
}

fn is_py_string_prefix_byte(b: u8) -> bool {
    matches!(
        b,
        b'r' | b'R' | b'u' | b'U' | b'b' | b'B' | b'f' | b'F' | b't' | b'T'
    )
}

fn is_valid_py_string_prefix(prefix: &[u8]) -> bool {
    match prefix.len() {
        0 => true,
        1 => is_py_string_prefix_byte(prefix[0]),
        2 => {
            let a = prefix[0].to_ascii_lowercase();
            let b = prefix[1].to_ascii_lowercase();
            matches!(
                (a, b),
                (b'r', b'b' | b'f' | b't') | (b'b' | b'f' | b't', b'r')
            )
        }
        _ => false,
    }
}

fn is_docstring_eligible_prefix(prefix: &[u8]) -> bool {
    prefix.is_empty() || (prefix.len() == 1 && matches!(prefix[0], b'r' | b'R' | b'u' | b'U'))
}

fn is_formatted_string_prefix(prefix: &[u8]) -> bool {
    prefix
        .iter()
        .any(|&c| matches!(c, b'f' | b'F' | b't' | b'T'))
}

fn is_py_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn find_string_quote_pos(bytes: &[u8], i: usize) -> Option<usize> {
    let len = bytes.len();
    if i >= len {
        return None;
    }
    let b = bytes[i];
    if b == b'"' || b == b'\'' {
        return Some(i);
    }
    let prev_is_ident = i > 0 && is_py_ident_byte(bytes[i - 1]);
    if prev_is_ident || !is_py_string_prefix_byte(b) {
        return None;
    }
    if i + 1 < len
        && (bytes[i + 1] == b'"' || bytes[i + 1] == b'\'')
        && is_valid_py_string_prefix(&bytes[i..i + 1])
    {
        return Some(i + 1);
    }
    if i + 2 < len
        && (bytes[i + 2] == b'"' || bytes[i + 2] == b'\'')
        && is_valid_py_string_prefix(&bytes[i..i + 2])
    {
        return Some(i + 2);
    }
    None
}

#[derive(Debug, Clone, Copy)]
struct FStringField {
    in_format_spec: bool,
    inner_delims: usize,
    saw_lambda: bool,
}

fn skip_py_escape(src: &str, bytes: &[u8], j: usize) -> usize {
    let len = bytes.len();
    if j + 1 >= len {
        return len;
    }
    if bytes.get(j + 1) == Some(&b'\r') && bytes.get(j + 2) == Some(&b'\n') {
        return j + 3;
    }
    let next = j + 1;
    match src[next..].chars().next() {
        Some(ch) => (next + ch.len_utf8()).min(len),
        None => len,
    }
}

fn scan_python_string(src: &str, start: usize, qpos: usize, depth: usize) -> (usize, bool) {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let q = bytes[qpos];
    let is_triple = qpos + 2 < len && bytes[qpos + 1] == q && bytes[qpos + 2] == q;
    let is_formatted = is_formatted_string_prefix(&bytes[start..qpos]);
    let mut j = if is_triple { qpos + 3 } else { qpos + 1 };

    if !is_formatted {
        while j < len {
            let b = bytes[j];
            if b >= 0x80 {
                j += src[j..].chars().next().map_or(1, char::len_utf8);
                continue;
            }
            if b == b'\\' {
                j = skip_py_escape(src, bytes, j);
                continue;
            }
            if is_triple {
                if j + 2 < len && bytes[j] == q && bytes[j + 1] == q && bytes[j + 2] == q {
                    return (j + 3, true);
                }
            } else {
                if b == q {
                    return (j + 1, true);
                }
                if b == b'\n' {
                    return (j, false);
                }
            }
            j += 1;
        }
        return (j, false);
    }

    // PEP 701 formatted string (f-string / t-string): track `{ ... }` expression fields,
    // skip `{{`/`}}`, allow nested quotes/strings inside expressions, and never strip `#`.
    let mut fields: Vec<FStringField> = Vec::new();
    while j < len {
        let b = bytes[j];
        if b >= 0x80 {
            j += src[j..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if fields.is_empty() {
            if b == b'\\' {
                j = skip_py_escape(src, bytes, j);
                continue;
            }
            if is_triple {
                if j + 2 < len && bytes[j] == q && bytes[j + 1] == q && bytes[j + 2] == q {
                    return (j + 3, true);
                }
            } else {
                if b == q {
                    return (j + 1, true);
                }
                if b == b'\n' {
                    return (j, false);
                }
            }
            if b == b'{' {
                if j + 1 < len && bytes[j + 1] == b'{' {
                    j += 2;
                    continue;
                }
                fields.push(FStringField {
                    in_format_spec: false,
                    inner_delims: 0,
                    saw_lambda: false,
                });
                j += 1;
                continue;
            }
            if b == b'}' {
                if j + 1 < len && bytes[j + 1] == b'}' {
                    j += 2;
                    continue;
                }
                j += 1;
                continue;
            }
            j += 1;
            continue;
        }

        let in_format_spec = fields.last().is_some_and(|f| f.in_format_spec);
        if in_format_spec {
            if b == b'\\' {
                j = skip_py_escape(src, bytes, j);
                continue;
            }
            if b == b'{' {
                fields.push(FStringField {
                    in_format_spec: false,
                    inner_delims: 0,
                    saw_lambda: false,
                });
                j += 1;
                continue;
            }
            if b == b'}' {
                fields.pop();
                j += 1;
                continue;
            }
            if is_triple {
                if j + 2 < len && bytes[j] == q && bytes[j + 1] == q && bytes[j + 2] == q {
                    return (j + 3, true);
                }
            } else {
                if b == q {
                    return (j + 1, true);
                }
                if b == b'\n' {
                    return (j, false);
                }
            }
            j += 1;
            continue;
        }

        // Inside `{ ... }` expression of an f/t-string
        if b == b'\\' {
            j = skip_py_escape(src, bytes, j);
            continue;
        }
        if b == b'#' {
            // Keep characters verbatim through end-of-line so `#` inside an f-string
            // expression is never stripped and `# }` / `# """` cannot corrupt nesting.
            while j < len && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if let Some(nq) = find_string_quote_pos(bytes, j) {
            if depth >= 64 {
                return (len, false);
            }
            let (nj, _) = scan_python_string(src, j, nq, depth + 1);
            j = nj;
            continue;
        }
        let Some(top) = fields.last_mut() else {
            j += 1;
            continue;
        };
        if top.inner_delims == 0
            && b == b'l'
            && j + 6 <= len
            && &bytes[j..j + 6] == b"lambda"
            && (j == 0 || !is_py_ident_byte(bytes[j - 1]))
            && (j + 6 == len || !is_py_ident_byte(bytes[j + 6]))
        {
            top.saw_lambda = true;
            j += 6;
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => {
                top.inner_delims = top.inner_delims.saturating_add(1);
                j += 1;
            }
            b')' | b']' => {
                top.inner_delims = top.inner_delims.saturating_sub(1);
                j += 1;
            }
            b'}' => {
                if top.inner_delims > 0 {
                    top.inner_delims -= 1;
                } else {
                    fields.pop();
                }
                j += 1;
            }
            b':' => {
                if top.inner_delims == 0 && !(j + 1 < len && bytes[j + 1] == b'=') {
                    if top.saw_lambda {
                        top.saw_lambda = false;
                    } else {
                        top.in_format_spec = true;
                    }
                }
                j += 1;
            }
            _ => {
                j += 1;
            }
        }
    }
    (j, false)
}

fn is_stmt_end_after_docstring(bytes: &[u8], mut idx: usize) -> bool {
    while idx < bytes.len() {
        match bytes[idx] {
            b' ' | b'\t' | b'\r' => idx += 1,
            b'\n' | b';' | b'#' => return true,
            _ => return false,
        }
    }
    true
}

/// Strips Python `#` comments and standalone pure/raw text triple-quoted docstrings while
/// preserving all executable string literals (including f/b/t-strings, nested PEP 701
/// f-string expressions, parenthesized/continued expressions, and `exec("""...""")`).
fn strip_python_comments_and_docstrings(src: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut at_stmt_start = true;
    let mut paren_depth = 0usize;
    let mut line_continued = false;

    while i < len {
        let b = bytes[i];
        // 1. Line comment outside strings
        if b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            if i < len && bytes[i] == b'\n' {
                out.push('\n');
                i += 1;
                if paren_depth == 0 && !line_continued {
                    at_stmt_start = true;
                }
                line_continued = false;
            }
            continue;
        }

        // 2. Potential string literal (with optional valid 1-2 char r/u/b/f/t prefix)
        if let Some(qpos) = find_string_quote_pos(bytes, i) {
            let q = bytes[qpos];
            let is_triple = qpos + 2 < len && bytes[qpos + 1] == q && bytes[qpos + 2] == q;
            let eligible_docstring = is_docstring_eligible_prefix(&bytes[i..qpos]);
            let (j, closed) = scan_python_string(src, i, qpos, 0);
            if is_triple
                && paren_depth == 0
                && at_stmt_start
                && eligible_docstring
                && closed
                && is_stmt_end_after_docstring(bytes, j)
            {
                // Standalone pure/raw text docstring: replace with matching newlines only
                for &c in &bytes[i..j] {
                    if c == b'\n' {
                        out.push('\n');
                    }
                }
                i = j;
                line_continued = false;
                continue;
            }
            // Non-docstring string (including f/b/t-strings, arguments, continuations): keep verbatim
            out.push_str(&src[i..j]);
            i = j;
            at_stmt_start = false;
            line_continued = false;
            continue;
        }

        // 3. Regular code character (UTF-8 safe)
        if b < 0x80 {
            out.push(b as char);
            i += 1;
            match b {
                b'(' | b'[' | b'{' => {
                    paren_depth = paren_depth.saturating_add(1);
                    at_stmt_start = false;
                    line_continued = false;
                }
                b')' | b']' | b'}' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    at_stmt_start = false;
                    line_continued = false;
                }
                b'\\' => {
                    line_continued = true;
                    at_stmt_start = false;
                }
                b'\n' => {
                    if paren_depth == 0 && !line_continued {
                        at_stmt_start = true;
                    }
                    line_continued = false;
                }
                b';' => {
                    line_continued = false;
                    if paren_depth == 0 {
                        at_stmt_start = true;
                    }
                }
                b' ' | b'\t' | b'\r' => {}
                _ => {
                    at_stmt_start = false;
                    line_continued = false;
                }
            }
        } else if let Some(ch) = src[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
            at_stmt_start = false;
            line_continued = false;
        } else {
            break;
        }
    }

    out
}

fn is_python_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn resolve_workspace_path_contained(workspace: &Path, raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ArahError::Security(
            "workspace path must be non-empty".into(),
        ));
    }
    let ws_canon = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let p = Path::new(trimmed);
    let candidate = if p.is_absolute() {
        let mut norm = PathBuf::new();
        for comp in p.components() {
            match comp {
                Component::Prefix(pref) => norm.push(pref.as_os_str()),
                Component::RootDir => norm.push(comp.as_os_str()),
                Component::Normal(seg) => norm.push(seg),
                Component::CurDir => {}
                Component::ParentDir => {
                    norm.pop();
                }
            }
        }
        norm
    } else {
        let mut rel = PathBuf::new();
        for comp in p.components() {
            match comp {
                Component::Normal(seg) => rel.push(seg),
                Component::CurDir => {}
                Component::ParentDir => {
                    if !rel.pop() {
                        return Err(ArahError::Security(format!(
                            "relative path escape denied: '{trimmed}' escapes workspace '{}'",
                            ws_canon.display()
                        )));
                    }
                }
                Component::RootDir | Component::Prefix(_) => {}
            }
        }
        ws_canon.join(rel)
    };

    let mut existing = candidate.as_path();
    let mut tail: Vec<OsString> = Vec::new();
    while !existing.exists() {
        if let Ok(lmeta) = fs::symlink_metadata(existing)
            && lmeta.file_type().is_symlink()
        {
            return Err(ArahError::Security(format!(
                "workspace path escape denied: '{trimmed}' traverses dangling symlink '{}'",
                existing.display()
            )));
        }
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        } else {
            break;
        }
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    let canon_ancestor = fs::canonicalize(existing).map_err(|e| {
        ArahError::Security(format!(
            "path '{trimmed}' ancestor '{}' could not be canonicalized: {e}",
            existing.display()
        ))
    })?;
    let mut resolved = canon_ancestor;
    for seg in tail.into_iter().rev() {
        resolved.push(seg);
    }
    if !resolved.starts_with(&ws_canon) {
        return Err(ArahError::Security(format!(
            "workspace path escape denied: '{trimmed}' resolves to '{}' outside workspace '{}'",
            resolved.display(),
            ws_canon.display()
        )));
    }
    Ok(resolved)
}

fn normalize_digest_mode(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "on_access" => Ok("on_access"),
        "eager" => Ok("eager"),
        "parallel" => Ok("parallel"),
        other => Err(ArahError::Runtime(format!(
            "invalid donor digest_mode '{other}' (expected eager, parallel, or on_access)"
        ))),
    }
}

fn is_mxfp_dtype(dt: &str) -> bool {
    let u = dt.to_ascii_uppercase();
    matches!(
        u.as_str(),
        "F8_E4M3"
            | "F8_E5M2"
            | "F8_E4M3FN"
            | "F8_E4M3FNUZ"
            | "F8_E5M2FNUZ"
            | "F8_E8M0"
            | "F4"
            | "F4_E2M1"
    ) || u.starts_with("F8_")
        || u.starts_with("F4")
}

fn inspect_safetensors_header(path: &Path) -> Option<(usize, BTreeSet<String>)> {
    let mut f = File::open(path).ok()?;
    let mut len_buf = [0u8; 8];
    f.read_exact(&mut len_buf).ok()?;
    let header_len = u64::from_le_bytes(len_buf);
    if header_len == 0 || header_len > MAX_DONOR_HEADER_BYTES {
        return None;
    }
    let cap = usize::try_from(header_len).ok()?;
    let mut header_bytes = vec![0u8; cap];
    f.read_exact(&mut header_bytes).ok()?;
    let parsed: Value = serde_json::from_slice(&header_bytes).ok()?;
    let map = parsed.as_object()?;
    let mut tensor_count = 0usize;
    let mut dtypes = BTreeSet::new();
    for (k, v) in map {
        if k == "__metadata__" {
            continue;
        }
        tensor_count += 1;
        if let Some(dt) = v.get("dtype").and_then(Value::as_str) {
            dtypes.insert(dt.to_string());
        }
    }
    Some((tensor_count, dtypes))
}

fn inspect_safetensors_index(path: &Path) -> Option<(Vec<PathBuf>, usize, bool)> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_DONOR_HEADER_BYTES {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let wmap = parsed.get("weight_map")?.as_object()?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut shard_names = BTreeSet::new();
    let mut non_str_entry = false;
    for v in wmap.values() {
        if let Some(name) = v.as_str() {
            shard_names.insert(name.to_string());
        } else {
            non_str_entry = true;
        }
    }
    let all_shards_safetensors = !non_str_entry
        && !shard_names.is_empty()
        && shard_names
            .iter()
            .all(|name| name.ends_with(".safetensors"));
    let shard_paths = shard_names
        .into_iter()
        .map(|name| parent.join(name))
        .collect();
    Some((shard_paths, wmap.len(), all_shards_safetensors))
}

fn validate_index_shards(idx_path: &Path, idx_shards: &[PathBuf]) -> Result<()> {
    for sp in idx_shards {
        match fs::metadata(sp) {
            Ok(m) if m.is_file() => {}
            Ok(_) => {
                return Err(ArahError::Runtime(format!(
                    "donor index '{}' references non-file shard '{}'",
                    idx_path.display(),
                    sp.display()
                )));
            }
            Err(e) => {
                if fs::symlink_metadata(sp).is_ok_and(|lm| lm.file_type().is_symlink()) {
                    return Err(ArahError::Runtime(format!(
                        "donor index '{}' references broken symlink shard '{}': {e}",
                        idx_path.display(),
                        sp.display()
                    )));
                }
                return Err(ArahError::Runtime(format!(
                    "donor index '{}' references missing shard '{}': {e}",
                    idx_path.display(),
                    sp.display()
                )));
            }
        }
    }
    Ok(())
}

fn is_filesystem_root(p: &Path) -> bool {
    p.parent().is_none() || p == Path::new("/")
}

fn parse_hf_repo_id(raw: &str) -> Option<(&str, &str)> {
    if raw.starts_with('/') || raw.starts_with('\\') || raw.contains('\\') {
        return None;
    }
    let mut parts = raw.split('/');
    let org = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let valid_seg = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && !s.contains("..")
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if valid_seg(org) && valid_seg(repo) {
        Some((org, repo))
    } else {
        None
    }
}

fn hf_hub_cache_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !roots.contains(&p) {
            roots.push(p);
        }
    };
    if let Ok(v) = std::env::var("HF_HUB_CACHE")
        && !v.trim().is_empty()
    {
        push_unique(PathBuf::from(v.trim()));
    }
    if let Ok(v) = std::env::var("HF_HOME")
        && !v.trim().is_empty()
    {
        push_unique(PathBuf::from(v.trim()).join("hub"));
    }
    if let Ok(v) = std::env::var("XDG_CACHE_HOME")
        && !v.trim().is_empty()
    {
        push_unique(PathBuf::from(v.trim()).join("huggingface").join("hub"));
    }
    if let Ok(v) = std::env::var("HOME")
        && !v.trim().is_empty()
    {
        push_unique(
            PathBuf::from(v.trim())
                .join(".cache")
                .join("huggingface")
                .join("hub"),
        );
    }
    roots
}

fn list_workspace_top_dirs(workspace: &Path) -> Vec<String> {
    let mut dirs = Vec::new();
    if let Ok(rd) = fs::read_dir(workspace) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || matches!(
                    name.as_str(),
                    "target" | "node_modules" | "__pycache__" | "venv"
                )
            {
                continue;
            }
            if fs::metadata(ent.path()).is_ok_and(|m| m.is_dir()) {
                dirs.push(name);
            }
        }
    }
    dirs.sort();
    dirs.truncate(25);
    dirs
}

fn resolve_donor_path(raw: &str, workspace: &Path) -> Result<(PathBuf, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ArahError::Runtime("donor path must be non-empty".into()));
    }
    let mut searched: Vec<String> = Vec::new();
    let p = Path::new(trimmed);

    // 1. Exact absolute path
    if p.is_absolute() {
        searched.push(p.display().to_string());
        if fs::symlink_metadata(p).is_ok() {
            return Ok((p.to_path_buf(), "exact_absolute".to_string()));
        }
    } else {
        // 2. Workspace-relative path
        let rel_cand = workspace.join(p);
        searched.push(rel_cand.display().to_string());
        if fs::symlink_metadata(&rel_cand).is_ok() {
            return Ok((rel_cand, "workspace_relative".to_string()));
        }

        // 3. Hugging Face repo ID `org/repo`
        if let Some((org, repo)) = parse_hf_repo_id(trimmed) {
            let repo_leaf = workspace.join(repo);
            searched.push(repo_leaf.display().to_string());
            if fs::symlink_metadata(&repo_leaf).is_ok() {
                return Ok((repo_leaf, "workspace_repo_leaf".to_string()));
            }

            let models_leaf = workspace.join("models").join(repo);
            searched.push(models_leaf.display().to_string());
            if fs::symlink_metadata(&models_leaf).is_ok() {
                return Ok((models_leaf, "workspace_models_dir".to_string()));
            }

            let ckpt_leaf = workspace.join("checkpoints").join(repo);
            searched.push(ckpt_leaf.display().to_string());
            if fs::symlink_metadata(&ckpt_leaf).is_ok() {
                return Ok((ckpt_leaf, "workspace_checkpoints_dir".to_string()));
            }

            let model_cache_name = format!("models--{org}--{repo}");
            for hub_root in hf_hub_cache_roots() {
                let model_dir = hub_root.join(&model_cache_name);
                let refs_main = model_dir.join("refs").join("main");
                if let Ok(rev_raw) = fs::read_to_string(&refs_main) {
                    let rev = rev_raw.trim();
                    if !rev.is_empty()
                        && !rev.contains('/')
                        && !rev.contains('\\')
                        && !rev.contains("..")
                    {
                        let snap = model_dir.join("snapshots").join(rev);
                        searched.push(snap.display().to_string());
                        if fs::symlink_metadata(&snap).is_ok() {
                            return Ok((snap, "hf_hub_cache".to_string()));
                        }
                    }
                }
                let snaps_dir = model_dir.join("snapshots");
                searched.push(snaps_dir.display().to_string());
                if let Ok(rd) = fs::read_dir(&snaps_dir) {
                    let mut candidates: Vec<(std::time::SystemTime, String, PathBuf)> = Vec::new();
                    for ent in rd.flatten() {
                        let ep = ent.path();
                        if let Ok(meta) = fs::metadata(&ep)
                            && meta.is_dir()
                        {
                            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                            let name = ent.file_name().to_string_lossy().to_string();
                            candidates.push((mtime, name, ep));
                        }
                    }
                    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
                    if let Some((_, _, latest)) = candidates.into_iter().next() {
                        return Ok((latest, "hf_hub_cache".to_string()));
                    }
                }
            }
        } else if !trimmed.contains('/')
            && !trimmed.contains('\\')
            && trimmed != "."
            && trimmed != ".."
        {
            for subdir in ["models", "checkpoints"] {
                let cand = workspace.join(subdir).join(trimmed);
                searched.push(cand.display().to_string());
                if fs::symlink_metadata(&cand).is_ok() {
                    return Ok((cand, format!("workspace_{subdir}_dir")));
                }
            }
        }
    }

    let ws_dirs = list_workspace_top_dirs(workspace);
    let dirs_summary = if ws_dirs.is_empty() {
        "(none)".to_string()
    } else {
        ws_dirs.join(", ")
    };
    Err(ArahError::Runtime(format!(
        "donor path '{raw}' not found. Searched: [{}]. Workspace directories in '{}': [{}].",
        searched.join(", "),
        workspace.display(),
        dirs_summary
    )))
}

fn common_ancestor_dir(dirs: &[PathBuf]) -> Option<PathBuf> {
    let first = dirs.first()?;
    let mut prefix: Vec<Component<'_>> = first.components().collect();
    for d in &dirs[1..] {
        let comps: Vec<Component<'_>> = d.components().collect();
        let common_len = prefix
            .iter()
            .zip(comps.iter())
            .take_while(|(a, b)| a == b)
            .count();
        prefix.truncate(common_len);
    }
    if prefix.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in prefix {
        out.push(c.as_os_str());
    }
    Some(out)
}

fn format_python_open_target(target: &Value) -> String {
    match target {
        Value::String(s) => format!("{s:?}"),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| format!("{s:?}"))
                .collect();
            format!("[{}]", parts.join(", "))
        }
        other => other.to_string(),
    }
}

fn inspect_donor_path(
    raw: &str,
    workspace: &Path,
    threshold_mb: u64,
    configured_digest_mode_raw: &str,
) -> Result<Value> {
    let configured_digest_mode = normalize_digest_mode(configured_digest_mode_raw)?;
    let (candidate_path, resolution_strategy) = resolve_donor_path(raw, workspace)?;
    let lmeta = fs::symlink_metadata(&candidate_path).map_err(|e| {
        ArahError::Runtime(format!(
            "donor path '{raw}' ('{}') unreadable: {e}",
            candidate_path.display()
        ))
    })?;
    let is_symlink = lmeta.file_type().is_symlink();
    let resolved = fs::canonicalize(&candidate_path).map_err(|e| {
        ArahError::Runtime(format!(
            "donor path '{raw}' is a broken symlink or unreachable: {e}"
        ))
    })?;

    let mut is_safetensors = false;
    let mut index_json_path: Option<String> = None;
    let mut shard_paths: Vec<PathBuf> = Vec::new();
    let mut fallback_ckpt_files: Vec<PathBuf> = Vec::new();
    let mut tensor_count = 0usize;
    let mut dtypes: BTreeSet<String> = BTreeSet::new();
    let mut size_bytes: u64 = 0;

    if resolved.is_dir() {
        let mut all_files_bytes = 0u64;
        let mut safetensors_index_files: Vec<PathBuf> = Vec::new();
        let mut other_index_files: Vec<PathBuf> = Vec::new();
        if let Ok(rd) = fs::read_dir(&resolved) {
            for ent in rd.flatten() {
                let ep = ent.path();
                let fname = ent.file_name().to_string_lossy().to_string();
                let is_ckpt_name = fname.ends_with(".safetensors.index.json")
                    || fname.ends_with(".index.json")
                    || fname.ends_with(".safetensors")
                    || fname.ends_with(".pt")
                    || fname.ends_with(".pth")
                    || fname.ends_with(".ckpt")
                    || fname.ends_with(".bin");
                match fs::metadata(&ep) {
                    Ok(m) if m.is_file() => {
                        all_files_bytes = all_files_bytes.saturating_add(m.len());
                        if fname.ends_with(".safetensors.index.json") {
                            safetensors_index_files.push(ep);
                        } else if fname.ends_with(".index.json") {
                            other_index_files.push(ep);
                        } else if fname.ends_with(".safetensors") {
                            shard_paths.push(ep);
                        } else if fname.ends_with(".pt")
                            || fname.ends_with(".pth")
                            || fname.ends_with(".ckpt")
                            || fname.ends_with(".bin")
                        {
                            fallback_ckpt_files.push(ep);
                        }
                    }
                    Err(e)
                        if is_ckpt_name
                            && fs::symlink_metadata(&ep)
                                .is_ok_and(|lm| lm.file_type().is_symlink()) =>
                    {
                        return Err(ArahError::Runtime(format!(
                            "donor directory '{}' contains broken symlink '{}': {e}",
                            resolved.display(),
                            ep.display()
                        )));
                    }
                    _ => {}
                }
            }
        }
        safetensors_index_files.sort();
        other_index_files.sort();
        shard_paths.sort();
        fallback_ckpt_files.sort();

        if let Some(st_idx) = safetensors_index_files.first() {
            index_json_path = Some(st_idx.display().to_string());
            if let Some((idx_shards, wmap_count, all_st)) = inspect_safetensors_index(st_idx) {
                validate_index_shards(st_idx, &idx_shards)?;
                is_safetensors = all_st;
                tensor_count = wmap_count;
                if !idx_shards.is_empty() {
                    shard_paths = idx_shards;
                }
            }
        } else if let Some(other_idx) = other_index_files.first() {
            if let Some((idx_shards, wmap_count, all_st)) = inspect_safetensors_index(other_idx) {
                if all_st || shard_paths.is_empty() {
                    validate_index_shards(other_idx, &idx_shards)?;
                    index_json_path = Some(other_idx.display().to_string());
                    is_safetensors = all_st;
                    tensor_count = wmap_count;
                    if !idx_shards.is_empty() {
                        shard_paths = idx_shards;
                    }
                }
            } else if shard_paths.is_empty() {
                index_json_path = Some(other_idx.display().to_string());
            }
        }

        if !shard_paths.is_empty() {
            let all_st_shards = shard_paths.iter().all(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with(".safetensors"))
            });
            if all_st_shards {
                is_safetensors = true;
            }
            for sp in &shard_paths {
                if let Ok(m) = fs::metadata(sp) {
                    size_bytes = size_bytes.saturating_add(m.len());
                }
            }
            if is_safetensors {
                for sp in &shard_paths {
                    if let Some((tc, dts)) = inspect_safetensors_header(sp) {
                        if index_json_path.is_none() {
                            tensor_count += tc;
                        }
                        dtypes.extend(dts);
                    }
                }
            }
        } else {
            size_bytes = all_files_bytes;
        }
    } else {
        let cand_fname = candidate_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let res_fname = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let is_index_file = cand_fname.ends_with(".safetensors.index.json")
            || cand_fname.ends_with(".index.json")
            || res_fname.ends_with(".safetensors.index.json")
            || res_fname.ends_with(".index.json");
        let is_st_file =
            cand_fname.ends_with(".safetensors") || res_fname.ends_with(".safetensors");

        if is_index_file {
            let idx_path = if cand_fname.ends_with(".json") {
                candidate_path.clone()
            } else {
                resolved.clone()
            };
            index_json_path = Some(idx_path.display().to_string());
            if let Some((idx_shards, wmap_count, all_st)) = inspect_safetensors_index(&idx_path) {
                validate_index_shards(&idx_path, &idx_shards)?;
                is_safetensors = all_st;
                tensor_count = wmap_count;
                shard_paths = idx_shards;
                for sp in &shard_paths {
                    if let Ok(m) = fs::metadata(sp) {
                        size_bytes = size_bytes.saturating_add(m.len());
                    }
                }
                if is_safetensors {
                    for sp in &shard_paths {
                        if let Some((_, dts)) = inspect_safetensors_header(sp) {
                            dtypes.extend(dts);
                        }
                    }
                }
            }
            if size_bytes == 0 {
                size_bytes = fs::metadata(&resolved)?.len();
            }
        } else {
            size_bytes = fs::metadata(&resolved)?.len();
            if is_st_file {
                is_safetensors = true;
                let st_path = if is_symlink {
                    candidate_path.clone()
                } else {
                    resolved.clone()
                };
                shard_paths.push(st_path);
                if let Some((tc, dts)) = inspect_safetensors_header(&resolved) {
                    tensor_count = tc;
                    dtypes = dts;
                }
            }
        }
    }

    // Detect BOTH top-level AND inner HF Hub cache symlinks on index_json_path and EVERY shard
    let mut has_symlinks = is_symlink;
    let mut symlink_dirs: Vec<PathBuf> = Vec::new();
    if is_symlink && !resolved.is_dir() {
        if let Some(p_parent) = candidate_path.parent()
            && let Ok(c) = fs::canonicalize(p_parent)
        {
            symlink_dirs.push(c);
        }
        if let Some(r_parent) = resolved.parent() {
            symlink_dirs.push(r_parent.to_path_buf());
        }
    }
    let mut record_entry_symlink = |entry_path: &Path| {
        if let Ok(lm) = fs::symlink_metadata(entry_path)
            && lm.file_type().is_symlink()
        {
            has_symlinks = true;
            if let Some(ep_parent) = entry_path.parent()
                && let Ok(c) = fs::canonicalize(ep_parent)
            {
                symlink_dirs.push(c);
            }
            if let Ok(canon_target) = fs::canonicalize(entry_path)
                && let Some(t_parent) = canon_target.parent()
            {
                symlink_dirs.push(t_parent.to_path_buf());
            }
        }
    };
    if let Some(ref idx_str) = index_json_path {
        record_entry_symlink(Path::new(idx_str));
    }
    for sp in &shard_paths {
        record_entry_symlink(sp);
    }
    for ckpt in &fallback_ckpt_files {
        record_entry_symlink(ckpt);
    }
    if has_symlinks && resolved.is_dir() {
        symlink_dirs.push(resolved.clone());
    }

    let raw_symlink_ancestor = if has_symlinks {
        common_ancestor_dir(&symlink_dirs).or_else(|| resolved.parent().map(Path::to_path_buf))
    } else {
        None
    };

    let mut symlink_root_warning: Option<String> = None;
    let allow_symlink_within = match raw_symlink_ancestor {
        Some(anc) if is_filesystem_root(&anc) => {
            if is_safetensors && shard_paths.len() == 1 && index_json_path.is_none() {
                if let Ok(canon_st) = fs::canonicalize(&shard_paths[0]) {
                    shard_paths[0] = canon_st;
                }
                symlink_root_warning = Some(
                    "Symlink target spans disjoint filesystem roots; resolved single .safetensors file directly to its canonical path instead of widening allow_symlink_within to '/'."
                        .to_string(),
                );
            } else if shard_paths.len() > 1 || index_json_path.is_some() {
                symlink_root_warning = Some(
                    "Symlinked multi-shard donor spans disjoint filesystem roots; refusing to emit allow_symlink_within='/'. Place shards under a shared directory or verify targets before passing an explicit allow_symlink_within."
                        .to_string(),
                );
            } else if fallback_ckpt_files.len() == 1
                && let Ok(canon_fb) = fs::canonicalize(&fallback_ckpt_files[0])
            {
                fallback_ckpt_files[0] = canon_fb;
            }
            None
        }
        Some(anc) => Some(anc.display().to_string()),
        None => None,
    };

    let shard_count = shard_paths.len();
    let is_sharded = shard_count > 1 || index_json_path.is_some();
    let size_mb = (size_bytes as f64) / (1024.0 * 1024.0);
    let is_large = size_mb >= (threshold_mb as f64);
    let recommend_fast_hash = is_large || is_sharded;
    let recommended_digest_mode = if is_large || is_sharded {
        "on_access"
    } else {
        configured_digest_mode
    };

    let detected_dtypes: Vec<String> = dtypes.into_iter().collect();
    let mxfp_dtypes: Vec<String> = detected_dtypes
        .iter()
        .filter(|dt| is_mxfp_dtype(dt))
        .cloned()
        .collect();
    let has_e8m0_scales = detected_dtypes
        .iter()
        .any(|dt| dt.eq_ignore_ascii_case("F8_E8M0"));
    let mxfp_detected = !mxfp_dtypes.is_empty();
    let mxfp_block_scale_ready = mxfp_detected && has_e8m0_scales;

    let resolved_str = resolved.display().to_string();
    let shard_path_strings: Vec<String> = shard_paths
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    let candidate_files: Vec<String> = if !shard_path_strings.is_empty() {
        shard_path_strings.clone()
    } else if !fallback_ckpt_files.is_empty() {
        fallback_ckpt_files
            .iter()
            .map(|p| p.display().to_string())
            .collect()
    } else {
        Vec::new()
    };

    // NEVER emit a directory path in open_target / open_hint!
    let open_target: Value = if let Some(ref idx_str) = index_json_path {
        Value::String(idx_str.clone())
    } else if shard_path_strings.len() == 1 {
        Value::String(shard_path_strings[0].clone())
    } else if shard_path_strings.len() > 1 {
        json!(shard_path_strings)
    } else if fallback_ckpt_files.len() == 1 {
        Value::String(fallback_ckpt_files[0].display().to_string())
    } else if resolved.is_dir() {
        Value::Null
    } else {
        Value::String(resolved_str.clone())
    };

    let open_hint: Option<String> = if open_target.is_null() {
        None
    } else {
        let open_target_py = format_python_open_target(&open_target);
        Some(match &allow_symlink_within {
            Some(dir) => format!(
                "arah.donor.open({open_target_py}, budget_bytes=..., digest_mode={recommended_digest_mode:?}, allow_symlink_within={dir:?})"
            ),
            None => format!(
                "arah.donor.open({open_target_py}, budget_bytes=..., digest_mode={recommended_digest_mode:?})"
            ),
        })
    };

    let warning: Option<String> = if open_target.is_null() {
        if fallback_ckpt_files.len() > 1 {
            Some(format!(
                "Multiple non-safetensors checkpoint files ({}) found in '{}'; choose a specific file from candidate_files instead of passing the directory.",
                fallback_ckpt_files.len(),
                resolved_str
            ))
        } else {
            Some(format!(
                "No openable checkpoint files (.safetensors, .index.json, .pt, .pth, .ckpt, .bin) found in directory '{resolved_str}'."
            ))
        }
    } else if let Some(w) = symlink_root_warning {
        Some(w)
    } else if has_symlinks && allow_symlink_within.is_some() {
        Some(
            "Symlink(s) detected (e.g. HF Hub cache snapshot/blobs). Pass open_target and allow_symlink_within to arah.donor.open."
                .to_string(),
        )
    } else if is_large || is_sharded {
        Some(
            "Large or sharded donor detected; prefer digest_mode='on_access' to avoid blocking full-shard upfront hashing."
                .to_string(),
        )
    } else {
        None
    };

    Ok(json!({
        "input_path": raw,
        "resolved_path": resolved_str,
        "resolution_strategy": resolution_strategy,
        "open_target": open_target,
        "candidate_files": candidate_files,
        "is_symlink": is_symlink,
        "has_symlinks": has_symlinks,
        "allow_symlink_within": allow_symlink_within,
        "size_bytes": size_bytes,
        "size_mb": size_mb,
        "recommend_fast_hash": recommend_fast_hash,
        "configured_digest_mode": configured_digest_mode,
        "recommended_digest_mode": recommended_digest_mode,
        "is_safetensors": is_safetensors,
        "is_sharded": is_sharded,
        "shard_count": shard_count,
        "shard_paths": shard_path_strings,
        "index_json_path": index_json_path,
        "tensor_count": tensor_count,
        "detected_dtypes": detected_dtypes,
        "mxfp_detected": mxfp_detected,
        "mxfp_dtypes": mxfp_dtypes,
        "mxfp_block_scale_ready": mxfp_block_scale_ready,
        "open_hint": open_hint,
        "warning": warning
    }))
}

fn build_arch_tape_graph_ir(
    arch_spec: &Value,
    bytes_per_element: u64,
    seq_len: u64,
    batch_size: u64,
) -> Option<(TapeGraphIR, BTreeMap<String, u64>)> {
    let name = arch_spec.get("name")?.as_str()?.to_string();
    let output_node = arch_spec.get("output_node")?.as_str()?;
    let modalities = arch_spec.get("modalities")?.as_array()?;
    let raw_nodes = arch_spec.get("nodes")?.as_array()?;

    let scale = bytes_per_element
        .saturating_mul(seq_len)
        .saturating_mul(batch_size)
        .max(1);
    let chain_id = "arch.forward".to_string();

    let mut slots = Vec::new();
    let mut nodes = Vec::new();
    let mut slot_types: BTreeMap<String, String> = BTreeMap::new();
    let mut slot_bytes: BTreeMap<String, u64> = BTreeMap::new();

    for m in modalities {
        let m_name = m.get("name")?.as_str()?.to_string();
        let dim = m.get("input_dim")?.as_u64()?;
        let kind = m.get("kind").and_then(Value::as_str).unwrap_or("latent");
        let seed_node_id = format!("seed:{m_name}");
        let vtype = format!("Tensor[{dim}]");
        nodes.push(NodeSpec {
            node_id: seed_node_id.clone(),
            chain_id: chain_id.clone(),
            op_name: format!("modality:{kind}"),
            phase_group: Some("seed".into()),
            inputs: vec![],
            outputs: vec![m_name.clone()],
            determinism: DeterminismClass::Deterministic,
            broadcast_scope: None,
            inner_stochastic: false,
        });
        slots.push(TapeSlot {
            slot_id: m_name.clone(),
            chain_id: chain_id.clone(),
            value_type: vtype.clone(),
            producer_node: seed_node_id,
            non_markov_drop: false,
            must_preserve: false,
        });
        slot_types.insert(m_name.clone(), vtype);
        slot_bytes.insert(m_name, dim.saturating_mul(scale));
    }

    let mut grabs: Vec<GrabSite> = Vec::new();
    let mut grab_consumers: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for n in raw_nodes {
        let nid = n.get("node_id")?.as_str()?.to_string();
        let op_kind = n.get("op_kind")?.as_str()?.to_string();
        let out_dim = n.get("out_dim")?.as_u64()?;
        let mut seen_inputs = BTreeSet::new();
        let inputs: Vec<String> = n
            .get("inputs")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .filter(|inp| seen_inputs.insert(inp.clone()))
            .collect();
        let is_output = nid == output_node;
        let vtype = format!("Tensor[{out_dim}]");

        nodes.push(NodeSpec {
            node_id: nid.clone(),
            chain_id: chain_id.clone(),
            op_name: op_kind,
            phase_group: Some("forward".into()),
            inputs: inputs.clone(),
            outputs: vec![nid.clone()],
            determinism: DeterminismClass::Deterministic,
            broadcast_scope: None,
            inner_stochastic: false,
        });
        slots.push(TapeSlot {
            slot_id: nid.clone(),
            chain_id: chain_id.clone(),
            value_type: vtype.clone(),
            producer_node: nid.clone(),
            non_markov_drop: is_output,
            must_preserve: is_output,
        });
        slot_types.insert(nid.clone(), vtype);
        slot_bytes.insert(nid.clone(), out_dim.saturating_mul(scale));

        for inp in inputs {
            grab_consumers.entry(inp).or_default().push(nid.clone());
        }
    }

    let mut multi_grabs = Vec::new();
    for (slot_id, consumers) in grab_consumers {
        let expected_type = slot_types.get(&slot_id).cloned().unwrap_or_default();
        for c in &consumers {
            grabs.push(GrabSite {
                slot_id: slot_id.clone(),
                consumer_node: c.clone(),
                expected_type: expected_type.clone(),
            });
        }
        if consumers.len() > 1 {
            multi_grabs.push(MultiGrabTransfer {
                slot_id,
                consumers,
                allow_copy_discard: true,
            });
        }
    }

    let ir = TapeGraphIR {
        graph_id: format!("arch:{name}"),
        chains: vec![ChainSpec {
            chain_id,
            variance: Variance::Covariant,
            determinism: DeterminismClass::Deterministic,
            description: "Compiled ArchSpec taped forward graph".into(),
        }],
        slots,
        nodes,
        grabs,
        multi_grabs,
        rewrites: vec![],
    };
    Some((ir, slot_bytes))
}

fn read_prediction_cache_index(cache_dir: &Path) -> Value {
    let mut entries: Vec<Value> = Vec::new();
    let mut total_compute_seconds = 0.0_f64;
    let mut total_cost_usd = 0.0_f64;

    if let Ok(rd) = fs::read_dir(cache_dir) {
        let mut json_paths: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|s| s.to_str()) == Some("json")
                    && p.file_stem().and_then(|s| s.to_str()).is_some_and(|stem| {
                        stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit())
                    })
            })
            .collect();
        json_paths.sort();

        for jp in json_paths {
            let npz = jp.with_extension("npz");
            if !npz.is_file() {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&jp)
                && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
            {
                if let Some(cs) = parsed.get("compute_seconds").and_then(Value::as_f64) {
                    total_compute_seconds += cs;
                }
                if let Some(usd) = parsed.get("cost_usd").and_then(Value::as_f64) {
                    total_cost_usd += usd;
                }
                entries.push(parsed);
            }
        }
    }

    json!({
        "cache_dir": cache_dir.display().to_string(),
        "count": entries.len(),
        "total_compute_seconds": total_compute_seconds,
        "total_cost_usd": total_cost_usd,
        "entries": entries,
    })
}

static PY_EXC_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z_][A-Za-z0-9_.]*(?:Error|Exception|Warning|Interrupt))(?::\s*(.*))?$")
        .expect("valid regex")
});

static WORKER_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:/[^\s:,"']*/)?(?:arah-agent-workers|arah-agent/workers)/worker_[A-Za-z0-9_]+\.py"#,
    )
    .expect("valid regex")
});

fn format_arah_worker_error(python_exe: &Path, op: &str, tb: Option<&str>) -> ArahError {
    let raw = tb.unwrap_or("worker execution failed");
    if raw.contains("No module named 'arah'") {
        return ArahError::Runtime(format!(
            "{op}: 'arah' Python package not found in '{}'. Set ARAH_PYTHON=/path/to/arah/.venv/bin/python or [arah] python_executable in ~/.config/arah-agent/config.toml.",
            python_exe.display()
        ));
    }

    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut exc_type: Option<String> = None;
    let mut exc_msg = String::new();

    for idx in (0..lines.len()).rev() {
        let line = lines[idx];
        if line.starts_with("File \"")
            || line.starts_with("Traceback (most recent call last)")
            || line.chars().all(|c| matches!(c, '^' | '~' | '-' | ' '))
        {
            continue;
        }
        if let Some(caps) = PY_EXC_LINE_RE.captures(line) {
            let full_ty = caps.get(1).map_or("RuntimeError", |m| m.as_str());
            let short_ty = full_ty.rsplit('.').next().unwrap_or(full_ty);
            let mut parts: Vec<String> = Vec::new();
            if let Some(m) = caps.get(2) {
                let first = m.as_str().trim();
                if !first.is_empty() {
                    parts.push(first.to_string());
                }
            }
            for tail in &lines[(idx + 1)..] {
                if tail.starts_with("File \"")
                    || tail.starts_with("Traceback (")
                    || tail.chars().all(|c| matches!(c, '^' | '~' | '-' | ' '))
                {
                    continue;
                }
                parts.push((*tail).to_string());
            }
            exc_type = Some(short_ty.to_string());
            exc_msg = parts.join(" ");
            break;
        }
    }

    let clean_msg = |s: &str| -> String {
        let scrubbed = WORKER_PATH_RE.replace_all(s, "<worker>");
        scrubbed.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    let (ty, msg) = match exc_type {
        Some(ty) => (ty, clean_msg(&exc_msg)),
        None => {
            let fallback = lines
                .iter()
                .rev()
                .find(|l| !l.starts_with("File \"") && !l.starts_with("Traceback ("))
                .copied()
                .unwrap_or("worker execution failed");
            return ArahError::Runtime(format!("{op}: {}", clean_msg(fallback)));
        }
    };

    let hint = if op == "arah_protocol_certify"
        && (msg.contains("ActorRole")
            || msg.contains("InfoChannel")
            || msg.contains("ProtocolKind")
            || msg.contains("GuaranteeType"))
    {
        " (valid actor: author|evaluator|dashboard|operator; reads/writes: practice|gate_raw|gate_decision|calibration|holdout; protocol_kind: fresh_batches|decision_only_reuse|thresholdout_budgeted|final_holdout_only; guarantee_type: online_fdr|fwer|bounded_risk|fresh_holdout)"
    } else if op == "arah_plan_experiment" && (ty == "EvalError" || msg.contains("baseline")) {
        " (hint: pass non-empty baseline_errors/baseline_cache_keys or set cold_start=true)"
    } else if ty == "DonorError" && msg.to_ascii_lowercase().contains("symlink") {
        " (hint: call arah_donor_inspect first and pass its open_target and allow_symlink_within)"
    } else if ty == "DonorError" && msg.to_ascii_lowercase().contains("directory") {
        " (hint: pass a .safetensors file or .safetensors.index.json from arah_donor_inspect.open_target, not a directory)"
    } else {
        ""
    };

    if msg.is_empty() {
        ArahError::Runtime(format!("{op}: {ty}{hint}"))
    } else {
        ArahError::Runtime(format!("{op}: {ty}: {msg}{hint}"))
    }
}

pub fn scan_donor_vendoring(root: &Path) -> Result<Vec<Value>> {
    let patterns = [
        (
            "donor_rename_foldengine",
            Regex::new(r"(?i)\bfoldengine\b").expect("re"),
        ),
        (
            "donor_rename_boltz_runtime",
            Regex::new(r"(?i)\bboltz_runtime\b").expect("re"),
        ),
    ];
    let mut findings = Vec::new();
    walk_py_files(root, &mut |path| {
        if let Ok(text) = fs::read_to_string(path) {
            let orig_lines: Vec<&str> = text.lines().collect();
            for (idx, line) in orig_lines.iter().enumerate() {
                for (rule, re) in &patterns {
                    if re.is_match(line) {
                        findings.push(json!({
                            "rule": rule,
                            "file": path.display().to_string(),
                            "line": idx + 1,
                            "excerpt": line.trim(),
                        }));
                    }
                }
            }
            for lineno in find_strict_false_load_state_dict_lines(&text) {
                let excerpt = orig_lines
                    .get(lineno.saturating_sub(1))
                    .map(|l| l.trim())
                    .unwrap_or("");
                findings.push(json!({
                    "rule": "non_strict_state_dict",
                    "file": path.display().to_string(),
                    "line": lineno,
                    "excerpt": excerpt,
                }));
            }
        }
    });
    Ok(findings)
}

pub(crate) fn resolve_audit_root(workspace: &Path, raw: Option<&str>) -> Result<PathBuf> {
    let ws_canon = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let Some(r) = raw.filter(|s| !s.trim().is_empty()) else {
        return Ok(ws_canon);
    };
    let cand = {
        let p = Path::new(r);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            ws_canon.join(p)
        }
    };
    let canon = fs::canonicalize(&cand)
        .map_err(|e| ArahError::Runtime(format!("audit root '{r}' unreadable: {e}")))?;
    if !canon.starts_with(&ws_canon) {
        return Err(ArahError::Security(format!(
            "audit root escape denied: '{r}' resolves outside workspace '{}'",
            ws_canon.display()
        )));
    }
    Ok(canon)
}

pub(crate) fn walk_py_files(dir: &Path, cb: &mut dyn FnMut(&Path)) {
    let mut visited = 0usize;
    walk_py_files_bounded(dir, 0, &mut visited, cb);
}

fn walk_py_files_bounded(dir: &Path, depth: usize, visited: &mut usize, cb: &mut dyn FnMut(&Path)) {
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
            walk_py_files_bounded(&path, depth + 1, visited, cb);
        } else if ft.is_file() && path.extension().and_then(|s| s.to_str()) == Some("py") {
            *visited += 1;
            cb(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn register_stub_tool(pipe: &ToolExecutionPipeline, name: &str) {
        pipe.register_tool(
            ToolSpec {
                name: name.to_string(),
                description: format!("stub {name}"),
                parameters: json!({ "type": "object", "properties": {} }),
                concurrency_safe: true,
                owner_plugin: "test".to_string(),
            },
            Arc::new(|_| Box::pin(async { Ok(json!({ "ok": true })) })),
        )
        .unwrap();
    }

    async fn exec_stub(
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

    #[test]
    fn strip_python_comments_and_docstrings_blocks_all_bypass_payloads_and_strips_real_docs() {
        // 1. Standalone f-string / b-string / t-string MUST NEVER be stripped as docstrings.
        let f_payload = r#"f"""{loss.backward()}""""#;
        assert!(strip_python_comments_and_docstrings(f_payload).contains("loss.backward()"));

        let b_payload = r#"b"""loss.backward()""""#;
        assert!(strip_python_comments_and_docstrings(b_payload).contains("loss.backward()"));

        let t_payload = r#"t"""{loss.backward()}""""#;
        assert!(strip_python_comments_and_docstrings(t_payload).contains("loss.backward()"));

        // 2. Triple-quoted string inside parenthesized call or line continuation MUST be retained.
        let exec_payload = "exec(\n    \"\"\"loss.backward()\"\"\"\n)";
        assert!(strip_python_comments_and_docstrings(exec_payload).contains("loss.backward()"));

        let cont_payload = "x = \\\n\"\"\"loss.backward()\"\"\"";
        assert!(strip_python_comments_and_docstrings(cont_payload).contains("loss.backward()"));

        // 3. PEP 701 nested f-string with `#` and quotes MUST keep expression intact.
        let pep701_escaped = r##"s = f"{f\"x\"} # {loss.backward()}""##;
        assert!(strip_python_comments_and_docstrings(pep701_escaped).contains("loss.backward()"));

        let pep701_nested = r##"s = f"{f"x"} # {loss.backward()}""##;
        assert!(strip_python_comments_and_docstrings(pep701_nested).contains("loss.backward()"));

        let pep701_hash_literal = r##"s = f"{"#"} {loss.backward()}""##;
        assert!(
            strip_python_comments_and_docstrings(pep701_hash_literal).contains("loss.backward()")
        );

        // 3b. CRLF `\\\r\n` string line continuation MUST NOT terminate string early and strip `#`.
        let crlf_cont = "s = \"a\\\r\n# \"; loss.backward()";
        assert!(
            strip_python_comments_and_docstrings(crlf_cont).contains("loss.backward()"),
            "CRLF line continuation inside string must not strip trailing code"
        );

        // 3c. Deeply nested f-strings (>= depth 64) MUST fail closed and never strip trailing code.
        let mut deep_fstring = String::from("s = ");
        for _ in 0..66 {
            deep_fstring.push_str("f\"{");
        }
        deep_fstring.push('1');
        for _ in 0..66 {
            deep_fstring.push_str("}\"");
        }
        deep_fstring.push_str(" # ; loss.backward()");
        assert!(
            strip_python_comments_and_docstrings(&deep_fstring).contains("loss.backward()"),
            "depth>=64 nested f-string must fail closed and retain trailing text"
        );

        // 4. Real docstrings and real `#` comments ARE cleanly stripped.
        let real_doc = r##"
"""Module docstring discussing loss.backward() and AdamW()."""

def helper():
    r"""Raw docstring mentioning loss.backward()."""
    # Real comment mentioning loss.backward()
    s = f"{f"x"}" # trailing comment mentioning loss.backward()
    return s
"##;
        let stripped = strip_python_comments_and_docstrings(real_doc);
        assert!(
            !stripped.contains("loss.backward()"),
            "real docstrings and comments must be stripped, got: {stripped}"
        );
        assert!(stripped.contains("return s"));
    }

    #[tokio::test]
    async fn arah_guards_block_bypass_payloads_and_allow_safe_operations() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("exp1");
        fs::create_dir_all(&ws).unwrap();

        let pipe = Arc::new(ToolExecutionPipeline::new(None));
        for tool in [
            "python_repl",
            "shell_run",
            "write_file",
            "hashline_edit",
            "continual_refine",
        ] {
            register_stub_tool(&pipe, tool);
        }

        let py = default_python_executable();
        let sandbox = Arc::new(ActorSandbox::new(&py, &ws).unwrap());
        let handle = Arc::new(ArahServiceHandle {
            python_executable: py,
            sandbox,
            journal_path: ws.join(".arah-agent/journal.jsonl"),
            prediction_cache_dir: ws.join(".arah-agent/prediction_cache"),
            director_consulted: Arc::new(AtomicBool::new(false)),
            experiment_plan_consulted: Arc::new(AtomicBool::new(false)),
            sealed_report_rendered: Arc::new(AtomicBool::new(false)),
        });

        let mut cfg = Config::default();
        cfg.arah.strict_training_free = true;
        cfg.arah.require_experiment_plan_for_compute = true;
        cfg.security.ban_donor_vendoring = true;
        cfg.security.require_report_guard = true;
        cfg.security.require_director_for_model_selection = true;
        register_arah_guards(&pipe, &handle, &ws, &cfg).unwrap();

        // strict_training_free blocks all 3 docstring/f-string bypasses + new optimizer/autograd patterns
        for payload in [
            r#"f"""{loss.backward()}""""#,
            "exec(\n    \"\"\"loss.backward()\"\"\"\n)",
            r#"s = f"{f\"x\"} # {loss.backward()}""#,
            "s = \"a\\\r\n# \"; loss.backward()",
            "import torch.optim as optim",
            "from torch.optim import AdamW",
            "torch.autograd.grad(loss, params)",
            "opt = AdamW(model.parameters(), lr=1e-4)",
        ] {
            let res = exec_stub(&pipe, "python_repl", json!({ "code": payload })).await;
            assert!(
                !res.ok && res.blocked_by.as_deref() == Some("arah.strict_training_free"),
                "payload should be blocked by strict_training_free: {payload} -> {res:?}"
            );
        }

        // strict_training_free allows tokenizer trainers, prose docs, and pure read-only grep/rg
        let tok_ok = exec_stub(
            &pipe,
            "python_repl",
            json!({ "code": "t = TokenizerTrainer(vocab_size=1024)\nb = BpeTrainer()" }),
        )
        .await;
        assert!(
            tok_ok.ok,
            "TokenizerTrainer/BpeTrainer must remain exempt: {tok_ok:?}"
        );

        let doc_ok = exec_stub(
            &pipe,
            "write_file",
            json!({ "path": "notes.md", "content": "Do not call loss.backward() or AdamW()." }),
        )
        .await;
        assert!(doc_ok.ok, "prose .md doc writes must be exempt: {doc_ok:?}");

        let rg_ok = exec_stub(
            &pipe,
            "shell_run",
            json!({ "command": "rg \"loss\\.backward|AdamW\" src/" }),
        )
        .await;
        assert!(rg_ok.ok, "read-only rg search must be exempt: {rg_ok:?}");

        let chained_rg = exec_stub(
            &pipe,
            "shell_run",
            json!({ "command": "rg foo src/ && python -c \"loss.backward()\"" }),
        )
        .await;
        assert_eq!(
            chained_rg.blocked_by.as_deref(),
            Some("arah.strict_training_free")
        );

        // ban_donor_vendoring catches nested parens, multiline, parenthesized, and positional strict=False/0
        for payload in [
            r#"model.load_state_dict(torch.load("x.pt"), strict=False)"#,
            "model.load_state_dict(\n    sd,\n    strict=False,\n)",
            "model.load_state_dict(sd, False)",
            "model.load_state_dict(sd, 0)",
            "model.load_state_dict(sd, (False))",
            "model.load_state_dict(sd, strict=(False))",
            "model.load_state_dict(sd, strict=((0)))",
            r#"model.load_state_dict({"a": 1, "b": 2}, False)"#,
            "model.load_state_dict(sd, strict=\\\r\n(False))",
        ] {
            let res = exec_stub(&pipe, "python_repl", json!({ "code": payload })).await;
            assert_eq!(
                res.blocked_by.as_deref(),
                Some("arah.ban_donor_vendoring"),
                "expected ban_donor_vendoring block for: {payload}"
            );
        }

        for safe_payload in [
            r#"model.load_state_dict(torch.load("x.pt"), strict=True)"#,
            "model.load_state_dict(sd, True)",
            "model.load_state_dict(sd, assign=False)",
            "model.load_state_dict(sd, True, False)",
            "model.load_state_dict(helper(strict=False), strict=True)",
        ] {
            let ok = exec_stub(&pipe, "python_repl", json!({ "code": safe_payload })).await;
            assert!(
                ok.ok,
                "safe load_state_dict call should be allowed: {safe_payload} -> {ok:?}"
            );
        }

        // require_report_guard blocks symlinked excluded dir `<ws>/tmp -> .`
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(".", ws.join("tmp")).unwrap();
            let symlink_write = exec_stub(
                &pipe,
                "write_file",
                json!({ "path": "tmp/final_report.md", "content": "# Fake report" }),
            )
            .await;
            assert_eq!(
                symlink_write.blocked_by.as_deref(),
                Some("arah.require_report_guard"),
                "symlink <ws>/tmp -> . must NOT exclude write_file(\"tmp/final_report.md\")"
            );
            let abs_symlink_path = ws.join("tmp/final_report.md").display().to_string();
            let abs_symlink_write = exec_stub(
                &pipe,
                "write_file",
                json!({ "path": abs_symlink_path, "content": "# Fake report" }),
            )
            .await;
            assert_eq!(
                abs_symlink_write.blocked_by.as_deref(),
                Some("arah.require_report_guard"),
                "absolute path through symlink <ws>/tmp -> . must NOT be excluded"
            );
        }

        // require_experiment_plan_for_compute blocks executable script writes and multiline subprocess/os.system
        let sh_write = exec_stub(
            &pipe,
            "write_file",
            json!({ "path": "launch.sh", "content": "#!/bin/bash\ntorchrun --nproc_per_node=8 run.py\n" }),
        )
        .await;
        assert_eq!(
            sh_write.blocked_by.as_deref(),
            Some("arah.require_experiment_plan_for_compute")
        );

        let py_write = exec_stub(
            &pipe,
            "write_file",
            json!({ "path": "launch.py", "content": "import subprocess\nsubprocess.run(\n    [\"torchrun\", \"run.py\"]\n)\n" }),
        )
        .await;
        assert_eq!(
            py_write.blocked_by.as_deref(),
            Some("arah.require_experiment_plan_for_compute")
        );

        let slurm_edit = exec_stub(
            &pipe,
            "hashline_edit",
            json!({ "path": "job.slurm", "edits": [{ "start_line": 1, "new_lines": ["srun python eval.py"] }] }),
        )
        .await;
        assert_eq!(
            slurm_edit.blocked_by.as_deref(),
            Some("arah.require_experiment_plan_for_compute")
        );

        let multiline_os_sys = exec_stub(
            &pipe,
            "python_repl",
            json!({ "code": "import os\nos.system(\n    'sbatch job.slurm'\n)" }),
        )
        .await;
        assert_eq!(
            multiline_os_sys.blocked_by.as_deref(),
            Some("arah.require_experiment_plan_for_compute")
        );

        // require_director blocks typed donor_checkpoint annotation and continual_refine, allows .md docs
        let typed_donor = exec_stub(
            &pipe,
            "python_repl",
            json!({ "code": "donor_checkpoint: str = 'my-model'" }),
        )
        .await;
        assert_eq!(
            typed_donor.blocked_by.as_deref(),
            Some("arah.require_director")
        );

        let refine_director = exec_stub(
            &pipe,
            "continual_refine",
            json!({ "verifier_command": "echo qwen3-8b" }),
        )
        .await;
        assert_eq!(
            refine_director.blocked_by.as_deref(),
            Some("arah.require_director")
        );

        let director_doc_ok = exec_stub(
            &pipe,
            "write_file",
            json!({ "path": "README.md", "content": "Evaluated against qwen3-8b baseline." }),
        )
        .await;
        assert!(director_doc_ok.ok);
    }

    #[test]
    fn report_guard_workspace_relative_exclusion_and_python_shell_bypasses() {
        let matchers = ReportGuardMatchers::new();
        let ws = Path::new("/tmp/exp1");

        // Workspace inside /tmp MUST NOT exclude workspace-root report paths!
        assert!(!is_excluded_non_report_path(
            "/tmp/exp1/final_report.md",
            ws
        ));
        assert!(
            matchers
                .match_file_path("/tmp/exp1/final_report.md", ws)
                .is_some()
        );

        // Workspace-relative excluded subdirectories ARE excluded.
        assert!(is_excluded_non_report_path(
            "/tmp/exp1/artifacts/draft.md",
            ws
        ));
        assert!(is_excluded_non_report_path(
            "/tmp/exp1/artifacts/final_report.md",
            ws
        ));
        assert!(
            matchers
                .match_file_path("/tmp/exp1/artifacts/final_report.md", ws)
                .is_none()
        );

        // External absolute paths outside workspace MUST NEVER be excluded.
        assert!(!is_excluded_non_report_path(
            "/tmp/other/artifacts/final_report.md",
            ws
        ));
        assert!(
            matchers
                .match_file_path("/tmp/other/artifacts/final_report.md", ws)
                .is_some()
        );
        assert!(!is_excluded_non_report_path(
            "/data/proj/final_report.md",
            Path::new("/data/proj")
        ));

        // Python f-strings, kwargs before mode=, rename/replace/shutil.copy/move
        for py_code in [
            r#"open(f"{out}/final_report.md", encoding="utf-8", mode="w")"#,
            r#"Path(f"{out}/final_report.md").open(encoding="utf-8", mode="a")"#,
            r#"os.replace("artifacts/draft.md", "final_report.md")"#,
            r#"os.rename("artifacts/draft.md", "final_report.md")"#,
            r#"Path("artifacts/draft.md").rename("final_report.md")"#,
            r#"Path("artifacts/draft.md").replace("final_report.md")"#,
            r#"shutil.copy("artifacts/draft.md", "final_report.md")"#,
            r#"shutil.move("artifacts/draft.md", "final_report.md")"#,
            r#"shutil.move("artifacts/final_report.md", ".")"#,
            r#"shutil.copy("tmp/final_report.md", "docs")"#,
            r#"shutil.move("tmp/report.md", "docs")"#,
            r#"p = "tmp/final_report.md"; shutil.move(p, "docs")"#,
            r#"p = Path("final_report.md"); p.open(encoding="utf-8", mode="w")"#,
            r#"p = "final_report.md"; open(p, encoding="utf-8", mode="w")"#,
        ] {
            assert!(
                matchers.match_python(py_code, ws).is_some(),
                "expected report guard to catch python code: {py_code}"
            );
        }

        // Shell mv/cp with `.` or extensionless directory destinations when source basename is a report filename
        for shell_cmd in [
            "mv artifacts/final_report.md .",
            "cp -f artifacts/final_report.md ./",
            "cp tmp/final_report.md docs",
            "mv tmp/report.md out",
        ] {
            assert!(
                matchers.match_shell(shell_cmd, ws).is_some(),
                "expected report guard to catch shell cmd: {shell_cmd}"
            );
        }
        for safe_shell_cmd in [
            "cp final_report.md artifacts/",
            "cp tmp/final_report.md artifacts",
            "cp tmp/final_report.md tmp",
            "cp tmp/final_report.md notes.txt",
        ] {
            assert!(
                matchers.match_shell(safe_shell_cmd, ws).is_none(),
                "safe shell cmd triggered false positive: {safe_shell_cmd}"
            );
        }

        // Read-only Python open calls and excluded/non-report moves MUST NOT trigger false positives!
        for safe_code in [
            r#"p = Path("final_report.md"); p.open("r")"#,
            r#"p = "final_report.md"; open(p, "r")"#,
            r#"p = "final_report.md"; open(p, encoding="utf-8")"#,
            r#"open("final_report.md", encoding="utf-8", mode="r")"#,
            r#"text = body.replace("final_report.md", "other.md")"#,
            r#"shutil.copy("tmp/final_report.md", "artifacts")"#,
            r#"shutil.copy("tmp/final_report.md", "notes.txt")"#,
        ] {
            assert!(
                matchers.match_python(safe_code, ws).is_none(),
                "read-only/benign code triggered false positive: {safe_code}"
            );
        }

        // Existing dotted directory destination (`docs.v2`) MUST also be caught as a directory!
        let real_tmp = TempDir::new().unwrap();
        let real_ws = real_tmp.path();
        fs::create_dir_all(real_ws.join("docs.v2")).unwrap();
        assert!(
            matchers
                .match_shell("cp tmp/final_report.md docs.v2", real_ws)
                .is_some()
        );
        assert!(
            matchers
                .match_python(r#"shutil.copy("tmp/final_report.md", "docs.v2")"#, real_ws)
                .is_some()
        );

        // Symlinked excluded dir `<ws>/tmp -> .` MUST NOT exclude report paths (direct, shell, or python)!
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(".", real_ws.join("tmp")).unwrap();
            assert!(!is_excluded_non_report_path("tmp/final_report.md", real_ws));
            assert!(
                matchers
                    .match_file_path("tmp/final_report.md", real_ws)
                    .is_some()
            );
            assert!(
                matchers
                    .match_shell("cp final_report.md tmp", real_ws)
                    .is_some()
            );
            assert!(
                matchers
                    .match_python(r#"shutil.copy("final_report.md", "tmp")"#, real_ws)
                    .is_some()
            );
        }
    }

    #[test]
    fn donor_inspect_index_preference_directory_safety_and_shard_validation() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path();

        // 1. Deterministic preference for *.safetensors.index.json over *.index.json
        let dual_dir = ws.join("dual_donor");
        fs::create_dir_all(&dual_dir).unwrap();
        fs::write(dual_dir.join("pytorch_model-00001.bin"), b"binbytes").unwrap();
        fs::write(
            dual_dir.join("pytorch_model.bin.index.json"),
            r#"{"weight_map":{"w":"pytorch_model-00001.bin"}}"#,
        )
        .unwrap();
        let st_header = br#"{"w":{"dtype":"BF16","shape":[1],"data_offsets":[0,2]}}"#;
        let mut st_bytes = (st_header.len() as u64).to_le_bytes().to_vec();
        st_bytes.extend_from_slice(st_header);
        st_bytes.extend_from_slice(&[0u8, 0u8]);
        fs::write(dual_dir.join("model-00001.safetensors"), &st_bytes).unwrap();
        fs::write(
            dual_dir.join("model.safetensors.index.json"),
            r#"{"weight_map":{"w":"model-00001.safetensors"}}"#,
        )
        .unwrap();

        let dual_info = inspect_donor_path("dual_donor", ws, 512, "on_access").unwrap();
        assert_eq!(dual_info["is_safetensors"], json!(true));
        assert!(
            dual_info["open_target"]
                .as_str()
                .unwrap()
                .ends_with("model.safetensors.index.json")
        );

        // 2. Non-safetensors index.json MUST NOT set is_safetensors = true
        let bin_dir = ws.join("bin_index_donor");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("part1.bin"), b"1234").unwrap();
        fs::write(
            bin_dir.join("pytorch_model.bin.index.json"),
            r#"{"weight_map":{"w":"part1.bin"}}"#,
        )
        .unwrap();
        let bin_info = inspect_donor_path("bin_index_donor", ws, 512, "on_access").unwrap();
        assert_eq!(bin_info["is_safetensors"], json!(false));

        // 3. Direct *.index.json with missing shard fails cleanly
        let broken_idx = ws.join("missing_shard.safetensors.index.json");
        fs::write(
            &broken_idx,
            r#"{"weight_map":{"w":"does_not_exist.safetensors"}}"#,
        )
        .unwrap();
        assert!(inspect_donor_path(broken_idx.to_str().unwrap(), ws, 512, "on_access").is_err());

        // 4. config.json-only directory emits open_target: null + warning (never directory path)
        let cfg_only = ws.join("cfg_only");
        fs::create_dir_all(&cfg_only).unwrap();
        fs::write(cfg_only.join("config.json"), "{}").unwrap();
        let cfg_info = inspect_donor_path("cfg_only", ws, 512, "on_access").unwrap();
        assert!(cfg_info["open_target"].is_null());
        assert!(cfg_info["open_hint"].is_null());
        assert!(cfg_info["warning"].as_str().is_some());

        // 5. Multiple fallback checkpoint files emit open_target: null + sorted candidate_files
        let multi_fb = ws.join("multi_fb");
        fs::create_dir_all(&multi_fb).unwrap();
        fs::write(multi_fb.join("b.pt"), b"b").unwrap();
        fs::write(multi_fb.join("a.pt"), b"a").unwrap();
        let fb_info = inspect_donor_path("multi_fb", ws, 512, "on_access").unwrap();
        assert!(fb_info["open_target"].is_null());
        assert!(fb_info["open_hint"].is_null());
        let cands: Vec<&str> = fb_info["candidate_files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(cands.len(), 2);
        assert!(cands[0].ends_with("a.pt"));
        assert!(cands[1].ends_with("b.pt"));
    }

    #[test]
    fn scan_donor_vendoring_and_worker_error_scrubbing() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("bad.py"),
            r#"
# model.load_state_dict(sd, strict=False)
def load(model):
    model.load_state_dict(torch.load("x.pt"), strict=False)
    model.load_state_dict(
        sd,
        strict=False,
    )
    model.load_state_dict(torch.load("y.pt"), strict=True)
"#,
        )
        .unwrap();

        let findings = scan_donor_vendoring(tmp.path()).unwrap();
        let strict_hits: Vec<&Value> = findings
            .iter()
            .filter(|f| f["rule"] == "non_strict_state_dict")
            .collect();
        assert_eq!(strict_hits.len(), 2, "findings: {findings:?}");
        assert_eq!(strict_hits[0]["line"], json!(4));
        assert_eq!(strict_hits[1]["line"], json!(5));

        let err1 = format_arah_worker_error(
            Path::new("python3"),
            "test_op",
            Some("RuntimeError: failed in /tmp/arah-agent-workers/worker_abc123.py line 10"),
        );
        assert!(!err1.to_string().contains("worker_abc123.py"));
        assert!(err1.to_string().contains("<worker>"));

        let err2 = format_arah_worker_error(
            Path::new("python3"),
            "test_op",
            Some("RuntimeError: failed in /home/u/.cache/arah-agent/workers/worker_xyz9.py line 5"),
        );
        assert!(!err2.to_string().contains("worker_xyz9.py"));
        assert!(err2.to_string().contains("<worker>"));
    }
}
