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
