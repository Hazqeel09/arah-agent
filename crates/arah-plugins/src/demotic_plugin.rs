//! `DemoticPlugin` (`id = "demotic"`): specialized bridge for `../demotic` / `../openrose` v0.14+:
//! - Persistent `demotic` venv worker (`../demotic/.venv` or `../openrose/.venv`)
//! - 85-tool 5-phase `AgentToolbox` router (`tb.mcp_tools()`, `tb.call(name, args_dict)`)
//! - 10 deterministic SHA-256 oracles (`dm_oracles.run_domain_oracle(id, config=...)` +
//!   `to_arah_artifact_claim_payload(...)`) stored directly onto `TapeStore`
//! - Monotonic `demotic.preflight_gate` blocking expensive GPU tools before preflight audit
//! - Anti-duplication scanner (`demotic_adoption_audit`) + `REU` vs `kcal/mol` unit-discipline TTSR

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};

use arah_config::Config;
use arah_core::{GuardVerdict, ToolSpec, TtsrRuleSpec, TtsrSeverity};
use arah_kernel::{KernelContext, Plugin};
use arah_runtime::{WorkerKernel, default_python_executable, detect_sibling_venv_python};
use arah_tape::{ChainSpec, NodeSpec, TapeExecutor, TapeGraphIR, TapeNodeRunner, TapeSlot};
use arah_types::{ArahError, ChainDeclaration, DeterminismClass, PluginManifest, Result, Variance};

use crate::arah_plugin::walk_py_files;
use crate::core_builtins::CoreServices;

const EXPENSIVE_DEMOTIC_TOOLS: &[&str] = &[
    "relax_pose",
    "dock_pose",
    "run_md_stability",
    "run_boltz",
    "run_chai",
    "run_protenix",
    "generate_backbones",
];

const PREFLIGHT_DEMOTIC_TOOLS: &[&str] = &[
    "proof_carrying_audit",
    "plan_design_campaign",
    "analyze_clinical_pk_window",
    "check_designability_preflight",
];

/// Shared live Demotic worker handle exposed to `SynergyPlugin`.
pub struct DemoticServiceHandle {
    pub python_executable: PathBuf,
    pub worker: Arc<WorkerKernel>,
    pub preflight_completed: Arc<AtomicBool>,
}

pub struct DemoticPlugin;

#[async_trait]
impl Plugin for DemoticPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "demotic".into(),
            name: "Demotic Bio-Design & Verification Harness".into(),
            version: "0.1.0".into(),
            description: "Persistent Demotic AgentToolbox (85 tools), 10 deterministic SHA-256 oracles, preflight GPU gate, unit-discipline TTSR, and anti-duplication scanner.".into(),
            requires: vec!["core.services".into(), "core".into()],
            optional_requires: vec![],
            provides: vec!["demotic.service".into()],
            chains: vec!["demotic.design".into(), "demotic.oracle".into()],
            isolated_services: vec![],
        }
    }

    fn chains(&self) -> Vec<ChainDeclaration> {
        vec![
            ChainDeclaration {
                chain_id: "demotic.design".into(),
                variance: Variance::Covariant,
                determinism: DeterminismClass::Stochastic,
                description: "Demotic 5-phase protein/binder design toolbox chain.".into(),
            },
            ChainDeclaration {
                chain_id: "demotic.oracle".into(),
                variance: Variance::Contravariant,
                determinism: DeterminismClass::Deterministic,
                description: "Deterministic SHA-256 Demotic domain oracle certification chain."
                    .into(),
            },
        ]
    }

    async fn mount(&self, ctx: &KernelContext, config: &Config) -> Result<()> {
        let svc = ctx.require::<CoreServices>("core.services", true)?;
        let dm_py = detect_sibling_venv_python(
            &svc.workspace,
            &config.demotic.python_executable,
            &["demotic", "openrose"],
        )
        .unwrap_or_else(default_python_executable);

        let worker = svc
            .workers
            .get_or_spawn("demotic", Some(&dm_py), BTreeMap::new())
            .await?;
        let preflight_completed = Arc::new(AtomicBool::new(false));
        let handle = Arc::new(DemoticServiceHandle {
            python_executable: dm_py.clone(),
            worker: Arc::clone(&worker),
            preflight_completed: Arc::clone(&preflight_completed),
        });

        let pipe = Arc::clone(&svc.pipeline);

        // 1. demotic_list_tools (live AgentToolbox.mcp_tools() — 85 tools grouped into 5 phases)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_list_tools".into(),
                    description: "List all Demotic AgentToolbox tools grouped by campaign phase.".into(),
                    parameters: json!({ "type": "object", "properties": {} }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |_| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let code = r#"
from demotic.agent.toolbox import AgentToolbox
if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()
_tools = _dm_tb.mcp_tools()
_names = [t["name"] for t in _tools]
_phases = {"preflight": [], "generation": [], "scoring": [], "refinement": [], "certification": []}
for n in _names:
    nl = n.lower()
    if any(k in nl for k in ("preflight", "plan_", "audit", "pk_window", "clearance")):
        _phases["preflight"].append(n)
    elif any(k in nl for k in ("gen", "design", "sample", "boltz", "chai", "protenix", "mpnn")):
        _phases["generation"].append(n)
    elif any(k in nl for k in ("score", "ipsae", "pack", "sc", "glycan", "interface", "eval", "icc")):
        _phases["scoring"].append(n)
    elif any(k in nl for k in ("relax", "dock", "md", "mutate", "opt")):
        _phases["refinement"].append(n)
    else:
        _phases["certification"].append(n)
{"count": len(_names), "tool_names": _names, "phases": _phases}
"#;
                        let res = h.worker.exec(code, 30.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_list_tools",
                                res.traceback.as_deref(),
                            ));
                        }
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // 2. demotic_call (exact tb.call(tool_name, arguments_dict)!)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_call".into(),
                    description:
                        "Invoke any Demotic AgentToolbox tool by name with an arguments object."
                            .into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "tool_name": { "type": "string" },
                            "arguments": { "type": "object" }
                        },
                        "required": ["tool_name"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let tool_name =
                            args.get("tool_name")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    ArahError::Runtime("demotic_call requires 'tool_name'".into())
                                })?;
                        let call_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                        let payload = serde_json::to_string(&json!({
                            "tool_name": tool_name,
                            "arguments": call_args,
                        }))?;
                        let code = format!(
                            r#"
import json
from demotic.agent.toolbox import AgentToolbox
if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()
_inp = json.loads({payload:?})
_resp = _dm_tb.call(_inp["tool_name"], _inp["arguments"])
{{
    "tool_name": _inp["tool_name"],
    "ok": bool(getattr(_resp, "ok", True)),
    "summary": str(getattr(_resp, "summary", "")),
    "data": getattr(_resp, "data", None),
    "error": getattr(_resp, "error", None),
}}
"#
                        );
                        let res = h.worker.exec(&code, 60.0).await?;
                        if !res.ok {
                            return Err(ArahError::Runtime(
                                res.traceback
                                    .unwrap_or_else(|| "demotic_call failed".into()),
                            ));
                        }
                        if PREFLIGHT_DEMOTIC_TOOLS.contains(&tool_name)
                            && res.value.get("ok").and_then(Value::as_bool) == Some(true)
                        {
                            h.preflight_completed.store(true, Ordering::SeqCst);
                        }
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // 3. demotic_run_oracle (live run_domain_oracle(id, config=...) + TapeStore drop)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_run_oracle".into(),
                    description: "Run one of Demotic's 10 deterministic SHA-256 domain oracles, drop onto TapeStore, and optionally emit an Arah ArtifactClaim payload.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "oracle_id": { "type": "string" },
                            "config": { "type": "object" },
                            "claim_id": { "type": "string" },
                            "statement": { "type": "string" },
                            "field_path": { "type": "string" }
                        },
                        "required": ["oracle_id"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let tape = Arc::clone(&tape);
                    Box::pin(async move {
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json
from demotic.interop import oracles as dm_oracles

_inp = json.loads({args_json:?})
_oid = str(_inp["oracle_id"])
_cfg = dict(_inp.get("config") or {{}})
_bundle = dm_oracles.run_domain_oracle(_oid, config=_cfg)
_out = {{
    "oracle_id": _oid,
    "passed": bool(_bundle.passed),
    "verdict": str(_bundle.verdict),
    "artifact_digest": str(_bundle.artifact_digest),
    "metrics": dict(_bundle.metrics),
    "summary": str(getattr(_bundle, "summary", "")),
    "available_oracles": sorted(dm_oracles.ORACLE_REGISTRY.keys()),
}}
if _inp.get("claim_id"):
    _out["arah_claim_payload"] = _bundle.to_arah_artifact_claim_payload(
        claim_id=str(_inp["claim_id"]),
        statement=str(_inp.get("statement") or f"Demotic oracle {{_oid}} verified"),
        field_path=str(_inp.get("field_path") or "verdict"),
    )
_out
"#
                        );
                        let res = h.worker.exec(&code, 60.0).await?;
                        if !res.ok {
                            return Err(ArahError::Runtime(
                                res.traceback
                                    .unwrap_or_else(|| "demotic_run_oracle failed".into()),
                            ));
                        }
                        let mut out = res.value;
                        if let Ok(mut store) = tape.write() {
                            let entry = store.put_value(
                                None,
                                "demotic_run_oracle",
                                "demotic.oracle",
                                "OracleEvidenceBundle",
                                out.clone(),
                                true,
                            )?;
                            let _ = store.drop_slot(&entry.uid);
                            out["tape_uid"] = json!(entry.uid);
                            out["tape_uri"] = json!(format!("tape://{}", entry.uid));
                        }
                        Ok(out)
                    })
                }),
            )?;
        }

        // 4. demotic_adoption_audit (pure Rust hand-rolled metric detector)
        {
            let ws = svc.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_adoption_audit".into(),
                    description: "Scan workspace Python scripts for hand-rolled Demotic metrics (compute_ipsae_metrics, compute_packstat, etc.) that duplicate certified Demotic tools.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "root": { "type": "string" } }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let ws = ws.clone();
                    Box::pin(async move {
                        let root = args
                            .get("root")
                            .and_then(Value::as_str)
                            .map(PathBuf::from)
                            .unwrap_or(ws);
                        let findings = scan_handrolled_demotic(&root)?;
                        Ok(json!({
                            "passed": findings.is_empty(),
                            "finding_count": findings.len(),
                            "findings": findings,
                        }))
                    })
                }),
            )?;
        }

        // 5. demotic_list_theorems (exposes all 40 formal Lean 4 theorems in demotic.theorems.THEOREM_REGISTRY)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_list_theorems".into(),
                    description: "List Demotic's formally proven Lean 4 theorems in THEOREM_REGISTRY (optionally filtered by domain).".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "domain": { "type": "string" } }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let domain = args
                            .get("domain")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let code = format!(
                            r#"
from demotic.theorems import THEOREM_REGISTRY
_dom = {domain:?}.strip().lower()
_items = []
for _k, _ref in sorted(THEOREM_REGISTRY.items()):
    _d = _ref.to_dict() if hasattr(_ref, "to_dict") else {{
        "theorem_id": str(getattr(_ref, "theorem_id", _k)),
        "lean_module": str(getattr(_ref, "lean_module", "")),
        "title": str(getattr(_ref, "title", "")),
        "domain": str(getattr(_ref, "domain", "")),
    }}
    if not _dom or _dom in str(_d.get("domain", "")).lower():
        _items.append(_d)
{{"count": len(_items), "theorems": _items}}
"#
                        );
                        let res = h.worker.exec(&code, 30.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_list_theorems",
                                res.traceback.as_deref(),
                            ));
                        }
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // 6. demotic_check_fragility (live demotic.planning.voi.check_ranking_fragility)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_check_fragility".into(),
                    description: "Audit candidate ranking stability across predictors/conditions via demotic.planning.voi.check_ranking_fragility before spending GPU compute.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "scores_by_condition": { "type": "object" },
                            "top_k": { "type": "integer" },
                            "higher_is_better": { "type": "boolean" }
                        },
                        "required": ["scores_by_condition"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json
from demotic.planning.voi import check_ranking_fragility

_inp = json.loads({args_json:?})
_rep = check_ranking_fragility(
    _inp["scores_by_condition"],
    top_k=int(_inp.get("top_k", 5)),
    higher_is_better=bool(_inp.get("higher_is_better", True)),
)
_rep.to_dict() if hasattr(_rep, "to_dict") else {{
    "top_k": int(_rep.top_k),
    "mean_pairwise_kendall_tau": float(_rep.mean_pairwise_kendall_tau),
    "mean_top_k_jaccard": float(_rep.mean_top_k_jaccard),
    "most_disruptive_condition": _rep.most_disruptive_condition,
    "robust_core_candidates": list(_rep.robust_core_candidates),
    "fragile_candidates": list(_rep.fragile_candidates),
}}
"#
                        );
                        let res = h.worker.exec(&code, 30.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_check_fragility",
                                res.traceback.as_deref(),
                            ));
                        }
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // 7. demotic_discover_predictors (live discover_predictors + configured predictor_venvs routing)
        {
            let h = Arc::clone(&handle);
            let predictor_venvs = config.demotic.predictor_venvs.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_discover_predictors".into(),
                    description: "Inspect available structure-prediction backends (Boltz/Chai/Protenix/ESMFold) and configured isolated predictor_venvs.".into(),
                    parameters: json!({ "type": "object", "properties": {} }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |_| {
                    let h = Arc::clone(&h);
                    let pvenvs = predictor_venvs.clone();
                    Box::pin(async move {
                        let code = r#"
from demotic.predict.backends import discover_predictors
_raw = discover_predictors()
{
    k: {
        "name": v.name,
        "family": str(v.family),
        "available": bool(v.available),
        "supports_monomer": bool(v.supports_monomer),
        "supports_complex": bool(v.supports_complex),
        "detail": str(v.detail),
    }
    for k, v in _raw.items()
}
"#;
                        let res = h.worker.exec(code, 30.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_discover_predictors",
                                res.traceback.as_deref(),
                            ));
                        }
                        Ok(json!({
                            "discovered": res.value,
                            "configured_predictor_venvs": pvenvs,
                        }))
                    })
                }),
            )?;
        }

        // 8. demotic_batch_oracles (runs multiple Demotic oracles via verified TapeExecutor wave parallelism!)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            let executor = Arc::new(TapeExecutor::new(Arc::clone(&tape)));
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_batch_oracles".into(),
                    description: "Execute multiple Demotic SHA-256 domain oracles through a structurally verified wave-parallel TapeGraphIR and persist every receipt onto TapeStore.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "oracles": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "oracle_id": { "type": "string" },
                                        "config": { "type": "object" }
                                    },
                                    "required": ["oracle_id"]
                                }
                            }
                        },
                        "required": ["oracles"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let executor = Arc::clone(&executor);
                    Box::pin(async move {
                        let items = args
                            .get("oracles")
                            .and_then(Value::as_array)
                            .ok_or_else(|| {
                                ArahError::Runtime("demotic_batch_oracles requires array 'oracles'".into())
                            })?;
                        if items.is_empty() {
                            return Err(ArahError::Runtime(
                                "demotic_batch_oracles requires at least one oracle".into(),
                            ));
                        }

                        let mut nodes = Vec::new();
                        let mut slots = Vec::new();
                        let mut cfgs: BTreeMap<String, (String, Value)> = BTreeMap::new();
                        for (idx, item) in items.iter().enumerate() {
                            let oid = item
                                .get("oracle_id")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    ArahError::Runtime("oracle entry missing 'oracle_id'".into())
                                })?;
                            let nid = format!("oracle_{idx}_{oid}");
                            let sid = format!("slot_{idx}_{oid}");
                            cfgs.insert(
                                nid.clone(),
                                (
                                    oid.to_string(),
                                    item.get("config").cloned().unwrap_or_else(|| json!({})),
                                ),
                            );
                            slots.push(TapeSlot {
                                slot_id: sid.clone(),
                                chain_id: "demotic.oracle".into(),
                                value_type: "OracleEvidenceBundle".into(),
                                producer_node: nid.clone(),
                                non_markov_drop: true,
                                must_preserve: true,
                            });
                            nodes.push(NodeSpec {
                                node_id: nid,
                                chain_id: "demotic.oracle".into(),
                                op_name: oid.to_string(),
                                phase_group: Some("oracle_wave".into()),
                                inputs: vec![],
                                outputs: vec![sid],
                                determinism: DeterminismClass::Deterministic,
                                broadcast_scope: None,
                                inner_stochastic: false,
                            });
                        }

                        let ir = TapeGraphIR {
                            graph_id: format!("demotic_batch_{}", nodes.len()),
                            chains: vec![ChainSpec {
                                chain_id: "demotic.oracle".into(),
                                variance: Variance::Contravariant,
                                determinism: DeterminismClass::Deterministic,
                                description: "Batch Demotic SHA-256 oracles".into(),
                            }],
                            slots,
                            nodes,
                            grabs: vec![],
                            multi_grabs: vec![],
                            rewrites: vec![],
                        };

                        struct BatchOracleRunner {
                            h: Arc<DemoticServiceHandle>,
                            cfgs: BTreeMap<String, (String, Value)>,
                        }
                        #[async_trait]
                        impl TapeNodeRunner for BatchOracleRunner {
                            async fn run_node(
                                &self,
                                node: &NodeSpec,
                                _grabbed: BTreeMap<String, Value>,
                            ) -> Result<BTreeMap<String, Value>> {
                                let (oid, cfg) = self.cfgs.get(&node.node_id).ok_or_else(|| {
                                    ArahError::Runtime(format!("missing config for '{}'", node.node_id))
                                })?;
                                let payload = serde_json::to_string(&json!({
                                    "oracle_id": oid,
                                    "config": cfg,
                                }))?;
                                let code = format!(
                                    r#"
import json
from demotic.interop import oracles as dm_oracles
_inp = json.loads({payload:?})
_b = dm_oracles.run_domain_oracle(_inp["oracle_id"], config=dict(_inp.get("config") or {{}}))
{{
    "oracle_id": _inp["oracle_id"],
    "passed": bool(_b.passed),
    "verdict": str(_b.verdict),
    "artifact_digest": str(_b.artifact_digest),
    "metrics": dict(_b.metrics),
}}
"#
                                );
                                let res = self.h.worker.exec(&code, 60.0).await?;
                                if !res.ok {
                                    return Err(ArahError::Runtime(
                                        res.traceback
                                            .unwrap_or_else(|| "batch oracle failed".into()),
                                    ));
                                }
                                let mut out = BTreeMap::new();
                                for sid in &node.outputs {
                                    out.insert(sid.clone(), res.value.clone());
                                }
                                Ok(out)
                            }
                        }

                        let runner = Arc::new(BatchOracleRunner { h, cfgs });
                        let report = executor.execute(&ir, runner, None).await?;
                        Ok(serde_json::to_value(report)?)
                    })
                }),
            )?;
        }

        // 9. demotic_certify_theorem (invokes ANY of Demotic's 38 live `certify_*` formal theorem certifiers & drops onto TapeStore!)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_certify_theorem".into(),
                    description: "Invoke any of Demotic's 38 formal Lean-backed `certify_*` theorem certifiers (e.g. certify_consensus_scoring, certify_conformal_shift, certify_d_optimal_batch) and drop the certificate onto TapeStore.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "certifier": { "type": "string", "description": "Name starting with certify_ (e.g. certify_consensus_scoring)" },
                            "kwargs": { "type": "object" }
                        },
                        "required": ["certifier"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let tape = Arc::clone(&tape);
                    Box::pin(async move {
                        let certifier = args
                            .get("certifier")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ArahError::Runtime("demotic_certify_theorem requires 'certifier'".into())
                            })?;
                        if !certifier.starts_with("certify_")
                            || !certifier
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '_')
                        {
                            return Err(ArahError::Security(format!(
                                "invalid Demotic certifier name '{certifier}' (must match certify_*)"
                            )));
                        }
                        let kwargs = args.get("kwargs").cloned().unwrap_or_else(|| json!({}));
                        let payload = serde_json::to_string(&json!({
                            "certifier": certifier,
                            "kwargs": kwargs,
                        }))?;
                        let code = format!(
                            r#"
import json
from demotic import theorems as _dm_thms

_inp = json.loads({payload:?})
_fn_name = str(_inp["certifier"])
_fn = getattr(_dm_thms, _fn_name, None)
if not callable(_fn):
    _avail = sorted(a for a in dir(_dm_thms) if a.startswith("certify_"))
    raise ValueError(f"Unknown Demotic certifier '{{_fn_name}}'. Available: {{_avail[:12]}} ({{len(_avail)}} total)")
_cert = _fn(**dict(_inp.get("kwargs") or {{}}))
_out = _cert.to_dict() if hasattr(_cert, "to_dict") else {{
    "certifier": _fn_name,
    "passed": bool(getattr(_cert, "passed", getattr(_cert, "certified", True))),
    "summary": str(getattr(_cert, "summary", repr(_cert))),
    "theorem_ref": str(getattr(_cert, "theorem_ref", "")),
}}
_out["certifier"] = _fn_name
_out
"#
                        );
                        let res = h.worker.exec(&code, 60.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_certify_theorem",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        if let Ok(mut store) = tape.write() {
                            let entry = store.put_value(
                                None,
                                "demotic_certify_theorem",
                                "demotic.oracle",
                                "TheoremCertificate",
                                out.clone(),
                                true,
                            )?;
                            let _ = store.drop_slot(&entry.uid);
                            out["tape_uid"] = json!(entry.uid);
                            out["tape_uri"] = json!(format!("tape://{}", entry.uid));
                        }
                        Ok(out)
                    })
                }),
            )?;
        }

        // 10. demotic_plan_next_action (live demotic.planning.voi.plan_next_action VoI/USD budget optimizer!)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_plan_next_action".into(),
                    description: "Optimize next bio-design experiment or compute run by Expected Value of Information per USD/hour via demotic.planning.voi.plan_next_action.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "candidates": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "candidate_id": { "type": "string" },
                                        "mean_utility": { "type": "number" },
                                        "std_utility": { "type": "number" },
                                        "is_vetoed": { "type": "boolean" }
                                    },
                                    "required": ["candidate_id", "mean_utility", "std_utility"]
                                }
                            },
                            "actions": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "action_id": { "type": "string" },
                                        "action_kind": { "type": "string" },
                                        "candidate_id": { "type": "string" },
                                        "cost_usd": { "type": "number" },
                                        "turnaround_hours": { "type": "number" },
                                        "measurement_noise_std": { "type": "number" },
                                        "description": { "type": "string" }
                                    },
                                    "required": ["action_id", "action_kind", "candidate_id", "cost_usd"]
                                }
                            },
                            "budget_usd": { "type": "number" },
                            "time_cost_per_hour_usd": { "type": "number" }
                        },
                        "required": ["candidates", "actions"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let args_json = serde_json::to_string(&args)?;
                        let code = format!(
                            r#"
import json
from demotic.planning.voi import CandidateBelief, ActionSpec, plan_next_action

_inp = json.loads({args_json:?})
_cands = [
    CandidateBelief(
        candidate_id=str(c["candidate_id"]),
        mean_utility=float(c["mean_utility"]),
        std_utility=float(c["std_utility"]),
        is_vetoed=bool(c.get("is_vetoed", False)),
    )
    for c in _inp["candidates"]
]
_acts = [
    ActionSpec(
        action_id=str(a["action_id"]),
        action_kind=str(a["action_kind"]),
        candidate_id=str(a["candidate_id"]),
        cost_usd=float(a["cost_usd"]),
        turnaround_hours=float(a.get("turnaround_hours", 1.0)),
        measurement_noise_std=float(a.get("measurement_noise_std", 0.05)),
        description=str(a.get("description", "")),
    )
    for a in _inp["actions"]
]
_rep = plan_next_action(
    _cands,
    _acts,
    budget_usd=float(_inp.get("budget_usd", 1000.0)),
    time_cost_per_hour_usd=float(_inp.get("time_cost_per_hour_usd", 0.0)),
)
_rep.to_dict() if hasattr(_rep, "to_dict") else {{
    "current_best_candidate": str(_rep.current_best_candidate),
    "current_best_utility": float(_rep.current_best_utility),
    "remaining_budget_usd": float(_rep.remaining_budget_usd),
    "should_stop": bool(_rep.should_stop),
    "stop_reason": _rep.stop_reason,
    "recommended_action_id": getattr(_rep.recommended_action, "action_id", None) if _rep.recommended_action else None,
}}
"#
                        );
                        let res = h.worker.exec(&code, 30.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_plan_next_action",
                                res.traceback.as_deref(),
                            ));
                        }
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // Monotonic Guard: demotic.preflight_gate blocks expensive GPU calls before preflight audit
        if config.demotic.require_preflight_audit {
            let done = Arc::clone(&preflight_completed);
            pipe.add_monotonic_guard(
                "demotic.preflight_gate",
                Arc::new(move |req| {
                    let is_done = done.load(Ordering::SeqCst);
                    let is_dm_call = req.name == "demotic_call";
                    let target = req
                        .arguments
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Box::pin(async move {
                        if !is_done
                            && is_dm_call
                            && EXPENSIVE_DEMOTIC_TOOLS.contains(&target.as_str())
                        {
                            return Ok(GuardVerdict::Block(format!(
                                "Demotic preflight gate: run `proof_carrying_audit` or `plan_design_campaign` before expensive GPU tool '{target}'."
                            )));
                        }
                        Ok(GuardVerdict::Allow)
                    })
                }),
            )?;
        }

        // demotic:// VFS scheme
        {
            let h = Arc::clone(&handle);
            svc.vfs.register_scheme(
                "demotic",
                Arc::new(move |uri| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let sub = uri
                            .strip_prefix("demotic://")
                            .unwrap_or(&uri)
                            .trim_matches('/');
                        let code = match sub {
                            "oracles" => {
                                "from demotic.interop import oracles as o; sorted(o.ORACLE_REGISTRY.keys())"
                            }
                            "tools" => {
                                "from demotic.agent.toolbox import AgentToolbox; AgentToolbox().tool_names"
                            }
                            "poses" => {
                                "from demotic.agent.toolbox import AgentToolbox; AgentToolbox().workspace.list_poses()"
                            }
                            other => {
                                return Err(ArahError::Runtime(format!(
                                    "unknown demotic:// resource '{other}' (expected oracles, tools, or poses)"
                                )));
                            }
                        };
                        let res = h.worker.exec(code, 30.0).await?;
                        if !res.ok {
                            return Err(ArahError::Runtime(
                                res.traceback.unwrap_or_else(|| "demotic:// read failed".into()),
                            ));
                        }
                        Ok(serde_json::to_string_pretty(&res.value)?)
                    })
                }),
            )?;
        }

        // Demotic TTSR rules
        if let Ok(mut ttsr) = svc.ttsr.write() {
            if config.demotic.enforce_unit_discipline {
                let _ = ttsr.register_rule(TtsrRuleSpec {
                    id: "demotic.unit_discipline".into(),
                    pattern: r"(?i)(REU\s*(==|=|is|equals)\s*kcal/mol|dG\s+in\s+REU\s+as\s+kcal/mol)".into(),
                    reminder: "Demotic unit discipline: Rosetta Energy Units (REU) are NOT kcal/mol. Never conflate REU with thermodynamic kcal/mol.".into(),
                    severity: TtsrSeverity::Interrupt,
                    max_triggers_per_session: 4,
                    owner_plugin: "demotic".into(),
                });
            }
            if config.demotic.enforce_multi_draw_confirmation {
                let _ = ttsr.register_rule(TtsrRuleSpec {
                    id: "demotic.multi_draw_confirmation".into(),
                    pattern: r"(?i)\b(single[- ]seed|one[- ]draw|n_seeds\s*=\s*1|num_samples\s*=\s*1)\b".into(),
                    reminder: "Demotic confirmation rule: single-seed structure/binding predictions are noisy; confirm top candidates across multiple independent draws or predictors (check_ranking_fragility).".into(),
                    severity: TtsrSeverity::Warn,
                    max_triggers_per_session: 4,
                    owner_plugin: "demotic".into(),
                });
            }
            let _ = ttsr.register_rule(TtsrRuleSpec {
                id: "demotic.no_handrolled_metrics".into(),
                pattern: r"def\s+(compute_ipsae_metrics|compute_packstat|compute_connolly_sc|check_glycan_shield|make_decoys)\b".into(),
                reminder: "Do not hand-roll certified Demotic biophysical metrics; invoke Demotic's AgentToolbox via demotic_call.".into(),
                severity: TtsrSeverity::Interrupt,
                max_triggers_per_session: 4,
                owner_plugin: "demotic".into(),
            });
        }

        ctx.provide("demotic.service", handle)?;

        let pipe_clean = Arc::clone(&svc.pipeline);
        let vfs_clean = Arc::clone(&svc.vfs);
        let ttsr_clean = Arc::clone(&svc.ttsr);
        ctx.on_dispose(Arc::new(move || {
            let pipe_clean = Arc::clone(&pipe_clean);
            let vfs_clean = Arc::clone(&vfs_clean);
            let ttsr_clean = Arc::clone(&ttsr_clean);
            Box::pin(async move {
                pipe_clean.unregister_owner("demotic");
                vfs_clean.unregister_scheme("demotic");
                if let Ok(mut t) = ttsr_clean.write() {
                    t.unregister_owner("demotic");
                }
                Ok(())
            })
        }))?;
        Ok(())
    }
}

fn format_demotic_worker_error(python_exe: &Path, op: &str, tb: Option<&str>) -> ArahError {
    let raw = tb.unwrap_or("worker execution failed");
    if raw.contains("No module named 'demotic'") {
        return ArahError::Runtime(format!(
            "{op}: 'demotic' Python package not found in '{}'. Set DEMOTIC_PYTHON=/path/to/demotic/.venv/bin/python or [demotic] python_executable in ~/.config/arah-agent/config.toml.",
            python_exe.display()
        ));
    }
    ArahError::Runtime(raw.to_string())
}

pub fn scan_handrolled_demotic(root: &Path) -> Result<Vec<Value>> {
    let re = Regex::new(
        r"def\s+(compute_ipsae_metrics|compute_packstat|compute_connolly_sc|check_glycan_shield|make_decoys)\b",
    )
    .expect("valid regex");
    let mut findings = Vec::new();
    walk_py_files(root, &mut |path| {
        if let Ok(text) = fs::read_to_string(path) {
            for (idx, line) in text.lines().enumerate() {
                if let Some(m) = re.find(line) {
                    findings.push(json!({
                        "symbol": m.as_str(),
                        "file": path.display().to_string(),
                        "line": idx + 1,
                        "excerpt": line.trim(),
                    }));
                }
            }
        }
    });
    Ok(findings)
}
