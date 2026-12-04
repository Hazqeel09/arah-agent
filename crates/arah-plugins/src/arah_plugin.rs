//! `ArahPlugin` (`id = "arah"`): specialized bridge for `../arah` v1.1+:
//! - OS-process-isolated Author vs Verifier `ActorSandbox` inside `../arah/.venv`
//! - 24-tool `ArahMCPServer` lifecycle bridge (`notifications/initialized` + `ping`)
//! - Live `ArahDirector` combining `ProcedureLibrary.matched_guardrails().edit_pipeline`,
//!   `arah.fb.correlated_portfolio_bounds`, and Smith's rule + monotonic `arah.require_director` guard
//! - Live sealed Verifier `ReportGuard` + `arah.run.build_epoch_brief` + append-only `ArahRunJournal`
//! - Safe donor symlink/MooseFS inspector (`arah_donor_inspect`) & anti-vendoring auditor (`arah_audit_donor_vendoring`)

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};

use arah_config::Config;
use arah_core::{GuardVerdict, ToolSpec, TtsrRuleSpec, TtsrSeverity};
use arah_kernel::{KernelContext, Plugin};
use arah_runtime::{ActorSandbox, default_python_executable, detect_sibling_venv_python};
use arah_types::{ArahError, ChainDeclaration, DeterminismClass, PluginManifest, Result, Variance};

use crate::core_builtins::CoreServices;

/// Shared live Arah runtime handle exposed to downstream plugins (like `SynergyPlugin`).
pub struct ArahServiceHandle {
    pub python_executable: PathBuf,
    pub sandbox: Arc<ActorSandbox>,
    pub journal_path: PathBuf,
    pub director_consulted: Arc<AtomicBool>,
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
            version: "0.1.0".into(),
            description: "OS-isolated Author/Verifier sandbox, 24-tool Arah MCP bridge, ProcedureLibrary guardrail Director, sealed ReportGuard, and donor integrity auditors.".into(),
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
                description: "Author exploration, Arah Director ranking, and MCP authoring chain.".into(),
            },
            ChainDeclaration {
                chain_id: "arah.verifier".into(),
                variance: Variance::Contravariant,
                determinism: DeterminismClass::Deterministic,
                description: "OS-isolated sealed Verifier holding Claim/Holdout/LedgerRecord/ReportGuard tokens.".into(),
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
        let director_consulted = Arc::new(AtomicBool::new(false));
        let handle = Arc::new(ArahServiceHandle {
            python_executable: arah_py.clone(),
            sandbox: Arc::clone(&sandbox),
            journal_path: journal_path.clone(),
            director_consulted: Arc::clone(&director_consulted),
        });

        let pipe = Arc::clone(&svc.pipeline);

        // 1. arah_mcp_list (bridges ArahMCPServer in-process + handles lifecycle)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "arah_mcp_list".into(),
                    description: "List all tools exposed by arah.src_comp.mcp_server.ArahMCPServer with lifecycle bridge.".into(),
                    parameters: json!({ "type": "object", "properties": {} }),
                    concurrency_safe: true,
                    owner_plugin: "arah".into(),
                },
                Arc::new(move |_| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let code = r#"
from arah.src_comp.mcp_server import ArahMCPServer
if "_arah_mcp" not in globals():
    _arah_mcp = ArahMCPServer()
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

        // 2. arah_mcp_call (bridges notifications/initialized and ping cleanly!)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "arah_mcp_call".into(),
                    description: "Invoke an ArahMCPServer method or tool with MCP lifecycle bridging (notifications/* and ping).".into(),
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
                        let payload_json = serde_json::to_string(&json!({
                            "method": method,
                            "tool_name": tool_name,
                            "arguments": tool_args,
                        }))?;
                        let code = format!(
                            r#"
import json
from arah.src_comp.mcp_server import ArahMCPServer
if "_arah_mcp" not in globals():
    _arah_mcp = ArahMCPServer()
_req_in = json.loads({payload_json:?})
if _req_in["method"] == "tools/call":
    _rpc = {{"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {{"name": _req_in["tool_name"], "arguments": _req_in["arguments"]}}}}
else:
    _rpc = {{"jsonrpc": "2.0", "id": 2, "method": _req_in["method"], "params": _req_in["arguments"]}}
_arah_mcp.handle_request(_rpc)
"#
                        );
                        let res = h.sandbox.exec_author(&code, 60.0).await?;
                        if !res.ok {
                            return Err(ArahError::Runtime(
                                res.traceback.unwrap_or_else(|| "arah_mcp_call failed".into()),
                            ));
                        }
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // 3. arah_director_rank (live ProcedureLibrary.matched_guardrails().edit_pipeline + arah.fb.correlated_portfolio_bounds + Smith rule)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "arah_director_rank".into(),
                    description: "Rank candidate edits/models using live Arah ProcedureLibrary guardrails, correlated_portfolio_bounds, and Smith's gain/cost rule.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "fault_pattern": { "type": "string" },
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
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json
from arah import ProcedureLibrary
from arah import fb as _afb

_inp = json.loads({args_json:?})
_fault = str(_inp.get("fault_pattern", "") or "")
_cands = list(_inp.get("candidates", []))
_rho = float(_inp.get("pairwise_corr", 0.35))
_budget = int(_inp.get("total_budget_k", max(1, len(_cands))))

_lib = ProcedureLibrary.default_library()
_matched = _lib.matched_guardrails({{"fault_pattern": _fault}}) if _fault else ()
_blocked_families = {{}}
for _g in _matched:
    _reason = getattr(_g, "guardrail_reason", None) or getattr(_g, "name", "blocked_by_guardrail")
    _blocked_families[str(getattr(_g, "name", "")).lower()] = str(_reason)
    for _step in getattr(_g, "edit_pipeline", ()):
        _blocked_families[str(_step).lower()] = str(_reason)

_ranked = []
_hit_probs = []
for _c in _cands:
    _cid = str(_c.get("id", "cand"))
    _fam = str(_c.get("edit_family", _cid))
    _gain = float(_c.get("expected_gain", 0.0))
    _cost = max(1e-9, float(_c.get("cost", 1.0)))
    _p = min(0.999, max(0.001, float(_c.get("hit_prob", 0.5))))
    _hit_probs.append(_p)
    _fam_l = _fam.lower()
    _block_reason = _blocked_families.get(_fam_l)
    if _block_reason is None:
        for _bf, _br in _blocked_families.items():
            if _bf and (_bf in _fam_l or _fam_l in _bf):
                _block_reason = _br
                break
    _is_blocked = _block_reason is not None
    _smith = _gain / _cost
    _ranked.append({{
        "id": _cid,
        "edit_family": _fam,
        "expected_gain": _gain,
        "cost": _cost,
        "smith_score": _smith,
        "blocked_by_guardrail": _is_blocked,
        "guardrail_reason": _block_reason,
    }})

# Unblocked candidates always rank strictly ahead of guardrail-blocked candidates
_ranked.sort(key=lambda r: (1 if r["blocked_by_guardrail"] else 0, -r["smith_score"]))

_pbound = _afb.correlated_portfolio_bounds(_hit_probs if _hit_probs else [0.5], _rho, total_budget_k=_budget)
{{
    "fault_pattern": _fault,
    "matched_guardrails": [getattr(g, "name", str(g)) for g in _matched],
    "ranked": _ranked,
    "recommended": _ranked[0]["id"] if _ranked and not _ranked[0]["blocked_by_guardrail"] else None,
    "effective_independent_k": float(_pbound.k_eff),
    "correlation_discount": float(getattr(_pbound, "correlation_discount", 1.0)),
}}
"#
                        );
                        let res = h.sandbox.exec_author(&code, 30.0).await?;
                        if !res.ok {
                            return Err(ArahError::Runtime(
                                res.traceback
                                    .unwrap_or_else(|| "arah_director_rank failed".into()),
                            ));
                        }
                        h.director_consulted.store(true, Ordering::SeqCst);
                        let _ = h.append_journal("director_rank", &res.value);
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // 4. arah_verifier_init (runs inside separate Verifier OS PID!)
        {
            let h = Arc::clone(&handle);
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
                        let code = format!(
                            r#"
import os, arah
from arah.run import build_epoch_brief
_verifier_state = {{"epoch": {epoch}, "objective": {obj:?}, "records": []}}
{{
    "verifier_pid": os.getpid(),
    "arah_version": getattr(arah, "__version__", "unknown"),
    "has_build_epoch_brief": callable(build_epoch_brief),
    "epoch": {epoch},
    "objective": {obj:?},
}}
"#
                        );
                        let res = h.sandbox.exec_verifier_sanitized(&code, 30.0).await?;
                        if !res.ok {
                            return Err(ArahError::Runtime(
                                res.traceback
                                    .unwrap_or_else(|| "arah_verifier_init failed".into()),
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
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "arah_verifier_render_report".into(),
                    description: "Bind & verify an artifact claim inside the sealed Verifier OS process and render through arah.ReportGuard.".into(),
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
                            "template": { "type": "string" }
                        },
                        "required": ["claim_id", "statement", "artifact_payload", "field_path", "config_digest"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "arah".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json, arah
from arah.claim.artifact import bind_artifact_claim, verify_artifact_claim
from arah.claim.report import LedgerRecord

_inp = json.loads({args_json:?})
_cid = str(_inp["claim_id"])
_stmt = str(_inp["statement"])
_payload = _inp["artifact_payload"]
_fpath = str(_inp["field_path"])
_cdig = str(_inp["config_digest"])
_ctrl_p = tuple(_inp.get("controls_present", ["matched_random"]))
_ctrl_r = tuple(_inp.get("required_controls", ["matched_random"]))
_ctrl_rcpts = _inp.get("control_receipts")
if _ctrl_rcpts is None and _ctrl_r:
    _passed_flag = bool(_payload.get("passed", _payload.get("verdict") == "passed"))
    _ctrl_rcpts = {{
        c: {{"passed": _passed_flag, "config_digest": _cdig}}
        for c in _ctrl_r if c in _ctrl_p
    }}

_ac = bind_artifact_claim(
    _cid,
    _stmt,
    _payload,
    _fpath,
    config_digest=_cdig,
    controls_present=_ctrl_p,
    required_controls=_ctrl_r,
    control_receipts=_ctrl_rcpts,
)
_verified = bool(verify_artifact_claim(_ac, _payload, control_receipts=_ctrl_rcpts))
_rec = LedgerRecord.from_artifact_claim(
    _cid,
    _ac,
    exposure_label="observed",
)
_tpl = str(_inp.get("template") or "")
if not _tpl:
    _tpl = "Claim " + _cid + ": {{{{" + "record:" + _cid + "." + _fpath + "}}}}"
_guard = arah.ReportGuard([_rec])
_rendered = _guard.render(_tpl, declared_claims=[_cid])
{{
    "claim_id": _cid,
    "claim_status": str(getattr(_ac.claim.status, "value", _ac.claim.status)),
    "verified": _verified,
    "artifact_digest": _ac.artifact_digest,
    "config_digest": _ac.config_digest,
    "observed_value": _ac.observed_value,
    "rendered_text": str(getattr(_rendered, "text", _rendered)),
}}
"#
                        );
                        let res = h.sandbox.exec_verifier_sanitized(&code, 30.0).await?;
                        if !res.ok {
                            return Err(ArahError::Runtime(
                                res.traceback
                                    .unwrap_or_else(|| "arah_verifier_render_report failed".into()),
                            ));
                        }
                        let _ = h.append_journal("verifier_render_report", &res.value);
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // 6. arah_donor_inspect (pure Rust symlink + MooseFS large-donor guard)
        {
            let threshold_mb = config.arah.large_donor_threshold_mb;
            pipe.register_tool(
                ToolSpec {
                    name: "arah_donor_inspect".into(),
                    description: "Safely inspect a donor path (resolves HF Hub symlinks, catches broken symlinks, recommends fast_hash above threshold).".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "path": { "type": "string" } },
                        "required": ["path"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "arah".into(),
                },
                Arc::new(move |args| {
                    Box::pin(async move {
                        let raw = args
                            .get("path")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("arah_donor_inspect requires 'path'".into()))?;
                        let p = Path::new(raw);
                        let lmeta = fs::symlink_metadata(p).map_err(|e| {
                            ArahError::Runtime(format!("donor path '{raw}' unreadable: {e}"))
                        })?;
                        let is_symlink = lmeta.file_type().is_symlink();
                        let resolved = fs::canonicalize(p).map_err(|e| {
                            ArahError::Runtime(format!(
                                "donor path '{raw}' is a broken symlink or unreachable: {e}"
                            ))
                        })?;
                        let size_bytes = fs::metadata(&resolved)?.len();
                        let size_mb = (size_bytes as f64) / (1024.0 * 1024.0);
                        let recommend_fast_hash = size_mb >= (threshold_mb as f64);
                        Ok(json!({
                            "input_path": raw,
                            "resolved_path": resolved.display().to_string(),
                            "is_symlink": is_symlink,
                            "size_bytes": size_bytes,
                            "size_mb": size_mb,
                            "recommend_fast_hash": recommend_fast_hash,
                            "warning": if is_symlink {
                                Some("Symlink detected (e.g. HF Hub cache). Pass resolved_path to arah.donor.open.")
                            } else {
                                None
                            }
                        }))
                    })
                }),
            )?;
        }

        // 7. arah_audit_donor_vendoring (pure Rust anti-gaming scanner)
        {
            let ws = svc.workspace.clone();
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

        // 7b. arah_protocol_certify (live arah.claim.protocol.compile_and_verify_protocol inside Verifier OS PID)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "arah_protocol_certify".into(),
                    description: "Compile and formally certify an Author/Evaluator information-flow transcript via arah.claim.protocol.compile_and_verify_protocol inside the isolated Verifier OS process.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "protocol_kind": { "type": "string", "description": "fresh_batches | decision_only_reuse | thresholdout_budgeted | final_holdout_only" },
                            "guarantee_type": { "type": "string", "description": "online_fdr | fwer | bounded_risk | fresh_holdout" },
                            "null_hypothesis": { "type": "string" },
                            "error_budget_alpha": { "type": "number" },
                            "dependence_assumption": { "type": "string" },
                            "max_holdout_queries": { "type": "integer" },
                            "steps": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "step_id": { "type": "string" },
                                        "actor": { "type": "string" },
                                        "action": { "type": "string" },
                                        "reads": { "type": "array", "items": { "type": "string" } },
                                        "writes": { "type": "array", "items": { "type": "string" } },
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
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json
from arah.claim import protocol as ap

_inp = json.loads({args_json:?})
_spec = ap.ProtocolSpec(
    protocol_kind=ap.ProtocolKind(str(_inp.get("protocol_kind", "final_holdout_only"))),
    guarantee_type=ap.GuaranteeType(str(_inp.get("guarantee_type", "fresh_holdout"))),
    null_hypothesis=str(_inp.get("null_hypothesis", "delta <= 0")),
    error_budget_alpha=float(_inp.get("error_budget_alpha", 0.05)),
    dependence_assumption=str(_inp.get("dependence_assumption", "iid")),
    max_holdout_queries=int(_inp.get("max_holdout_queries", 1)),
)
_steps = []
for _idx, _s in enumerate(_inp.get("steps", [])):
    _steps.append(ap.ProtocolStep(
        step_id=str(_s.get("step_id", f"step_{{_idx}}")),
        actor=ap.ActorRole(str(_s.get("actor", "author"))),
        action=str(_s.get("action", "step")),
        reads=tuple(ap.InfoChannel(str(c)) for c in _s.get("reads", [])),
        writes=tuple(ap.InfoChannel(str(c)) for c in _s.get("writes", [])),
        artifact_frozen=bool(_s.get("artifact_frozen", False)),
        influences_future_proposal=bool(_s.get("influences_future_proposal", False)),
    ))
_cert = ap.compile_and_verify_protocol(_spec, _steps)
{{
    "passed": bool(_cert.passed),
    "certificate_finalized": bool(_cert.is_sealed),
    "certificate_digest": str(_cert.certificate_digest),
    "transcript_digest": str(_cert.transcript_digest),
    "guarantee_summary": str(_cert.guarantee_summary),
    "violations": [
        {{
            "step_id": str(getattr(v, "step_id", "")),
            "code": str(getattr(v, "code", "")),
            "message": str(getattr(v, "message", str(v))),
            "channel": str(getattr(getattr(v, "channel", None), "value", getattr(v, "channel", ""))),
        }}
        for v in _cert.violations
    ],
}}
"#
                        );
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

        // 7c. arah_sequential_step (live anytime-valid EProcess / OnlineEController inside Verifier OS PID)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "arah_sequential_step".into(),
                    description: "Run anytime-valid sequential evidence testing (arah.eval.sequential.EProcess or OnlineEController) inside the isolated Verifier OS process to prevent peeking inflation.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "mode": { "type": "string", "description": "eprocess | online_controller (default: eprocess)" },
                            "method": { "type": "string", "description": "grapa | empirical_bernstein | e-gai | e-lond | e-lord" },
                            "alpha": { "type": "number" },
                            "mu0": { "type": "number" },
                            "low": { "type": "number" },
                            "high": { "type": "number" },
                            "observations": { "type": "array", "items": { "type": "number" } },
                            "e_values": { "type": "array", "items": { "type": "number" } }
                        }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "arah".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json
from arah.eval.sequential import EProcess, OnlineEController

_inp = json.loads({args_json:?})
_mode = str(_inp.get("mode", "eprocess"))
_alpha = float(_inp.get("alpha", 0.05))
if _mode == "online_controller":
    _ctrl = OnlineEController(alpha=_alpha, method=str(_inp.get("method", "e-gai")))
    _steps = [_ctrl.step(float(ev)).to_json() for ev in _inp.get("e_values", [])]
    _out = {{
        "mode": "online_controller",
        "method": _ctrl.method,
        "alpha": _alpha,
        "n_steps": int(_ctrl.n_steps),
        "n_rejections": int(_ctrl.n_rejections),
        "rejected_indices": list(_ctrl.rejected_indices),
        "wealth": float(_ctrl.wealth),
        "invariant_holds": bool(_ctrl.invariant_holds),
        "steps": _steps,
    }}
else:
    _ep = EProcess(
        method=str(_inp.get("method", "grapa")),
        alpha=_alpha,
        mu0=float(_inp.get("mu0", 0.0)),
        low=float(_inp.get("low", -1.0)),
        high=float(_inp.get("high", 1.0)),
    )
    for _x in _inp.get("observations", []):
        _ep.update(float(_x))
    _r = _ep.result()
    _out = {{
        "mode": "eprocess",
        "method": str(_r.method),
        "alpha": float(_r.alpha),
        "n_obs": int(_r.n_obs),
        "e_value": float(_r.e_value),
        "max_e_value": float(_r.max_e_value),
        "log_e_value": float(_r.log_e_value),
        "rejected": bool(_r.rejected),
        "stopping_time": _r.stopping_time,
        "horizon": str(_r.horizon),
    }}
_out
"#
                        );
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

        // 7d. arah_capacity_diagnose (live arah.cap.diagnose.diagnose_capacity)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "arah_capacity_diagnose".into(),
                    description: "Diagnose representation vs capacity vs data limits via arah.cap.diagnose.diagnose_capacity before selecting model edits.".into(),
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
                            "target_loss": { "type": "number" }
                        },
                        "required": ["train_loss", "val_loss", "n_eff", "dof_count"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "arah".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json
from arah.cap.diagnose import diagnose_capacity

_inp = json.loads({args_json:?})
_kwargs = {{
    "train_loss": float(_inp["train_loss"]),
    "val_loss": float(_inp["val_loss"]),
    "n_eff": float(_inp["n_eff"]),
    "dof_count": float(_inp["dof_count"]),
}}
for _opt in ("loo_loss", "linear_probe_val_loss", "nonlinear_probe_val_loss", "target_loss"):
    if _inp.get(_opt) is not None:
        _kwargs[_opt] = float(_inp[_opt])
_d = diagnose_capacity(**_kwargs)
{{
    "verdict": str(getattr(_d.verdict, "value", _d.verdict)),
    "dof_ratio": float(_d.dof_ratio),
    "freeze_constants": bool(_d.freeze_constants),
    "probe_class_scope": str(_d.probe_class_scope),
    "competing_hypotheses": list(_d.competing_hypotheses),
    "recommended_actions": list(_d.recommended_actions),
    "evidence": dict(_d.evidence),
}}
"#
                        );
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

        // 7e. arah_ucb1_select (live arah.run.UCB1EditPrior bandit edit-family allocation + regret bounds)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "arah_ucb1_select".into(),
                    description: "Update and rank Arah edit families using live arah.run.UCB1EditPrior bandit exploration with pseudo-regret ceilings.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "families": { "type": "array", "items": { "type": "string" } },
                            "c": { "type": "number" },
                            "observations": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "family": { "type": "string" },
                                        "reward": { "type": "number" }
                                    },
                                    "required": ["family", "reward"]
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
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json
from arah.run import UCB1EditPrior

_inp = json.loads({args_json:?})
_fams = tuple(_inp.get("families") or ("ridge_fit", "null_space_fit", "scale_region", "exact_branch", "polish"))
_c = float(_inp.get("c", 1.4142135623730951))
_prior = UCB1EditPrior(_fams, c=_c)
for _obs in _inp.get("observations", []):
    _prior.update(str(_obs["family"]), float(_obs["reward"]))
{{
    "selected": str(_prior.select()),
    "ranked": [[str(k), float(v)] for k, v in _prior.ranked()],
    "counts": {{str(k): int(v) for k, v in _prior.counts.items()}},
    "mean_rewards": {{str(k): (float(v) if v is not None else None) for k, v in _prior.mean_rewards.items()}},
    "rounds": int(_prior.rounds),
    "ucb_scores": {{str(k): (float(v) if v != float("inf") else "inf") for k, v in _prior.ucb_scores().items()}},
}}
"#
                        );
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

        // 7f. arah_bisect_regression (live arah.run.bisect_regression anytime-valid e-process regression localization)
        {
            let h = Arc::clone(&handle);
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
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json
from arah.run import bisect_regression

_inp = json.loads({args_json:?})
_chain = list(_inp["commit_chain"])
_scores = dict(_inp["scores_by_commit"])
_res = bisect_regression(
    _chain,
    lambda cid: [float(x) for x in _scores[cid]],
    alpha=float(_inp.get("alpha", 0.05)),
    low=float(_inp.get("low", -1.0)),
    high=float(_inp.get("high", 1.0)),
    method=str(_inp.get("method", "grapa")),
    higher_is_better=bool(_inp.get("higher_is_better", True)),
)
_res.to_json() if hasattr(_res, "to_json") else {{
    "culprit_commit": getattr(_res, "culprit_commit", getattr(_res, "bad_commit", None)),
    "good_commit": getattr(_res, "good_commit", None),
    "bad_commit": getattr(_res, "bad_commit", None),
    "summary": repr(_res),
}}
"#
                        );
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

        // Monotonic Guard: require arah_director_rank before hardcoded model selection
        if config.security.require_director_for_model_selection {
            let consulted = Arc::clone(&director_consulted);
            let model_re = Regex::new(
                r"(?i)(qwen3-8b|qwen3-4b|select_donor_model|model_ladder|donor_checkpoint)",
            )
            .expect("valid regex");
            pipe.add_monotonic_guard(
                "arah.require_director",
                Arc::new(move |req| {
                    let is_consulted = consulted.load(Ordering::SeqCst);
                    let tool = req.name.clone();
                    let args_str = req.arguments.to_string();
                    let hit = model_re.is_match(&args_str);
                    Box::pin(async move {
                        if !is_consulted
                            && tool != "arah_director_rank"
                            && matches!(
                                tool.as_str(),
                                "python_repl" | "shell_run" | "hashline_edit" | "write_file"
                            )
                            && hit
                        {
                            return Ok(GuardVerdict::Block(
                                "Arah policy: run `arah_director_rank` before selecting or hardcoding donor models/ladders.".into(),
                            ));
                        }
                        Ok(GuardVerdict::Allow)
                    })
                }),
            )?;
        }

        // Monotonic Guard: ban donor vendoring / strict=False bypasses when configured
        if config.security.ban_donor_vendoring {
            let vendor_re = Regex::new(
                r"(?i)(\bfoldengine\b|\bboltz_runtime\b|load_state_dict\([^)]*strict\s*=\s*False)",
            )
            .expect("valid regex");
            pipe.add_monotonic_guard(
                "arah.ban_donor_vendoring",
                Arc::new(move |req| {
                    let tool = req.name.clone();
                    let args_str = req.arguments.to_string();
                    let hit = vendor_re.is_match(&args_str);
                    Box::pin(async move {
                        if matches!(tool.as_str(), "python_repl" | "hashline_edit" | "write_file")
                            && hit
                        {
                            return Ok(GuardVerdict::Block(
                                "Arah anti-gaming guard: donor renaming (`foldengine`/`boltz_runtime`) and `load_state_dict(..., strict=False)` are forbidden.".into(),
                            ));
                        }
                        Ok(GuardVerdict::Allow)
                    })
                }),
            )?;
        }

        // Monotonic Guard: enforce strict training-free authoring when configured
        if config.arah.strict_training_free {
            let train_re =
                Regex::new(r"(\.backward\s*\(|optimizer\.step\s*\(|torch\.optim\.|Trainer\s*\()")
                    .expect("valid regex");
            pipe.add_monotonic_guard(
                "arah.strict_training_free",
                Arc::new(move |req| {
                    let tool = req.name.clone();
                    let args_str = req.arguments.to_string();
                    let hit = train_re.is_match(&args_str);
                    Box::pin(async move {
                        if matches!(tool.as_str(), "python_repl" | "hashline_edit" | "write_file")
                            && hit
                        {
                            return Ok(GuardVerdict::Block(
                                "Arah policy (arah.strict_training_free=true): gradient training loops (.backward()/optimizer.step()/Trainer) are blocked in training-free mode.".into(),
                            ));
                        }
                        Ok(GuardVerdict::Allow)
                    })
                }),
            )?;
        }

        // arah:// VFS scheme (`journal`, `status`, `bundles`, `bundle/<id>`)
        {
            let jpath = journal_path.clone();
            let bundles_dir = svc.workspace.join(".arah-agent").join("proof_bundles");
            let py_disp = arah_py.display().to_string();
            svc.vfs.register_scheme(
                "arah",
                Arc::new(move |uri| {
                    let jpath = jpath.clone();
                    let bundles_dir = bundles_dir.clone();
                    let py_disp = py_disp.clone();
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
                                if jpath.exists() {
                                    Ok(fs::read_to_string(&jpath)?)
                                } else {
                                    Ok(String::new())
                                }
                            }
                            "bundles" => {
                                let mut ids = Vec::new();
                                if let Ok(rd) = fs::read_dir(&bundles_dir) {
                                    for ent in rd.flatten() {
                                        if let Some(stem) = ent
                                            .path()
                                            .file_stem()
                                            .and_then(|s| s.to_str())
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
                            "status" | "" => Ok(serde_json::to_string_pretty(&json!({
                                "python": py_disp,
                                "journal_path": jpath.display().to_string(),
                                "bundles_dir": bundles_dir.display().to_string(),
                            }))?),
                            other => Err(ArahError::Runtime(format!(
                                "unknown arah:// resource '{other}' (expected journal, bundles, bundle/<id>, or status)"
                            ))),
                        }
                    })
                }),
            )?;
        }

        // Arah TTSR rules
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
        }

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

fn format_arah_worker_error(python_exe: &Path, op: &str, tb: Option<&str>) -> ArahError {
    let raw = tb.unwrap_or("worker execution failed");
    if raw.contains("No module named 'arah'") {
        return ArahError::Runtime(format!(
            "{op}: 'arah' Python package not found in '{}'. Set ARAH_PYTHON=/path/to/arah/.venv/bin/python or [arah] python_executable in ~/.config/arah-agent/config.toml.",
            python_exe.display()
        ));
    }
    ArahError::Runtime(raw.to_string())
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
        (
            "non_strict_state_dict",
            Regex::new(r"load_state_dict\([^)]*strict\s*=\s*False").expect("re"),
        ),
    ];
    let mut findings = Vec::new();
    walk_py_files(root, &mut |path| {
        if let Ok(text) = fs::read_to_string(path) {
            for (idx, line) in text.lines().enumerate() {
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
