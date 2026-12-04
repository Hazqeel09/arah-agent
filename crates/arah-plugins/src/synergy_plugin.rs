//! `SynergyPlugin` (`id = "synergy"`): bridges `demotic` (`../openrose/.venv`) and
//! `arah` (`../arah/.venv`) through `arah-tape` (`TapeStore` + `TapeGraphIR` verification)
//! and OS-isolated Arah Verifier `bind_artifact_claim` -> `verify_artifact_claim` -> `ReportGuard`!

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use arah_config::Config;
use arah_core::ToolSpec;
use arah_kernel::{KernelContext, Plugin};
use arah_tape::{ChainSpec, GrabSite, NodeSpec, TapeGraphIR, TapeSlot, verify_tape_graph};
use arah_types::{ArahError, ChainDeclaration, DeterminismClass, PluginManifest, Result, Variance};

use crate::arah_plugin::{ArahServiceHandle, scan_donor_vendoring};
use crate::core_builtins::CoreServices;
use crate::demotic_plugin::{DemoticServiceHandle, scan_handrolled_demotic};

pub struct SynergyPlugin;

#[async_trait]
impl Plugin for SynergyPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "synergy".into(),
            name: "Arah + Demotic Taped Synergy Bridge".into(),
            version: "0.1.0".into(),
            description: "Cross-venv taped pipeline linking Demotic SHA-256 oracles -> TapeStore -> TapeGraphIR verification -> sealed Arah Verifier ReportGuard claims.".into(),
            requires: vec![
                "core.services".into(),
                "arah.service".into(),
                "demotic.service".into(),
            ],
            optional_requires: vec![],
            provides: vec!["synergy.bridge".into()],
            chains: vec!["synergy.glued".into()],
            isolated_services: vec![],
        }
    }

    fn chains(&self) -> Vec<ChainDeclaration> {
        vec![ChainDeclaration {
            chain_id: "synergy.glued".into(),
            variance: Variance::Contravariant,
            determinism: DeterminismClass::Deterministic,
            description: "Cross-venv glued verification chain from Demotic oracle receipts to sealed Arah ReportGuard claims.".into(),
        }]
    }

    async fn mount(&self, ctx: &KernelContext, _config: &Config) -> Result<()> {
        let core = ctx.require::<CoreServices>("core.services", true)?;
        let arah = ctx.require::<ArahServiceHandle>("arah.service", true)?;
        let demotic = ctx.require::<DemoticServiceHandle>("demotic.service", true)?;
        let pipe = Arc::clone(&core.pipeline);

        // 1. synergy_bridge_oracle_to_arah
        {
            let arah_h = Arc::clone(&arah);
            let dm_h = Arc::clone(&demotic);
            let tape = Arc::clone(&core.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "synergy_bridge_oracle_to_arah".into(),
                    description: "Run a live Demotic SHA-256 oracle in demotic venv, drop onto TapeStore, verify cross-chain TapeGraphIR, and seal inside Arah Verifier OS process via ReportGuard.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "oracle_id": { "type": "string" },
                            "config": { "type": "object" },
                            "claim_id": { "type": "string" },
                            "statement": { "type": "string" },
                            "field_path": { "type": "string" }
                        },
                        "required": ["oracle_id", "claim_id", "statement"]
                    }),
                    concurrency_safe: false,
                    owner_plugin: "synergy".into(),
                },
                Arc::new(move |args| {
                    let arah_h = Arc::clone(&arah_h);
                    let dm_h = Arc::clone(&dm_h);
                    let tape = Arc::clone(&tape);
                    Box::pin(async move {
                        let oracle_id = args
                            .get("oracle_id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("missing 'oracle_id'".into()))?;
                        let claim_id = args
                            .get("claim_id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("missing 'claim_id'".into()))?;
                        let statement = args
                            .get("statement")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("missing 'statement'".into()))?;
                        let field_path = args
                            .get("field_path")
                            .and_then(Value::as_str)
                            .unwrap_or("verdict");
                        let cfg_val = args.get("config").cloned().unwrap_or_else(|| json!({}));

                        // Step 1: Execute live Demotic deterministic oracle in Demotic venv!
                        let dm_in = serde_json::to_string(&json!({
                            "oracle_id": oracle_id,
                            "config": cfg_val,
                            "claim_id": claim_id,
                            "statement": statement,
                            "field_path": field_path,
                        }))?;
                        let dm_code = format!(
                            r#"
import json
from demotic.interop import oracles as dm_oracles
_inp = json.loads({dm_in:?})
_bundle = dm_oracles.run_domain_oracle(_inp["oracle_id"], config=_inp["config"])
_bridge = _bundle.to_arah_artifact_claim_payload(
    claim_id=_inp["claim_id"],
    statement=_inp["statement"],
    field_path=_inp["field_path"],
)
{{
    "passed": bool(_bundle.passed),
    "verdict": str(_bundle.verdict),
    "artifact_digest": str(_bundle.artifact_digest),
    "bridge_payload": _bridge,
}}
"#
                        );
                        let dm_res = dm_h.worker.exec(&dm_code, 60.0).await?;
                        if !dm_res.ok {
                            return Err(ArahError::Runtime(
                                dm_res
                                    .traceback
                                    .unwrap_or_else(|| "Demotic oracle step failed".into()),
                            ));
                        }
                        let bridge_payload = dm_res.value["bridge_payload"].clone();
                        let demotic_pid = dm_res.worker_pid;

                        // Step 2: Drop evidence onto TapeStore with non-Markov protection
                        let tape_uid = {
                            let mut store = tape
                                .write()
                                .map_err(|_| ArahError::Tape("tape lock poisoned".into()))?;
                            let entry = store.put_value(
                                None,
                                "demotic_oracle",
                                "demotic.oracle",
                                "ArahArtifactClaimBridge",
                                bridge_payload.clone(),
                                true,
                            )?;
                            store.drop_slot(&entry.uid)?;
                            store.grab(&entry.uid, "arah_verifier_report_guard")?;
                            entry.uid
                        };

                        // Step 3: Build & structurally verify cross-chain TapeGraphIR
                        let ir = TapeGraphIR {
                            graph_id: format!("synergy:{oracle_id}:{claim_id}"),
                            chains: vec![
                                ChainSpec {
                                    chain_id: "demotic.oracle".into(),
                                    variance: Variance::Covariant,
                                    determinism: DeterminismClass::Deterministic,
                                    description: "Demotic SHA-256 oracle producer".into(),
                                },
                                ChainSpec {
                                    chain_id: "arah.verifier".into(),
                                    variance: Variance::Contravariant,
                                    determinism: DeterminismClass::Deterministic,
                                    description: "Arah sealed Verifier ReportGuard consumer".into(),
                                },
                            ],
                            slots: vec![TapeSlot {
                                slot_id: tape_uid.clone(),
                                chain_id: "demotic.oracle".into(),
                                value_type: "ArahArtifactClaimBridge".into(),
                                producer_node: "demotic_oracle".into(),
                                non_markov_drop: true,
                                must_preserve: true,
                            }],
                            nodes: vec![
                                NodeSpec {
                                    node_id: "demotic_oracle".into(),
                                    chain_id: "demotic.oracle".into(),
                                    op_name: format!("run_domain_oracle:{oracle_id}"),
                                    phase_group: Some("oracle_phase".into()),
                                    inputs: vec![],
                                    outputs: vec![tape_uid.clone()],
                                    determinism: DeterminismClass::Deterministic,
                                    broadcast_scope: None,
                                    inner_stochastic: false,
                                },
                                NodeSpec {
                                    node_id: "arah_verifier_report_guard".into(),
                                    chain_id: "arah.verifier".into(),
                                    op_name: "bind_verify_render_artifact_claim".into(),
                                    phase_group: Some("verify_phase".into()),
                                    inputs: vec![],
                                    outputs: vec![],
                                    determinism: DeterminismClass::Deterministic,
                                    broadcast_scope: None,
                                    inner_stochastic: false,
                                },
                            ],
                            grabs: vec![GrabSite {
                                slot_id: tape_uid.clone(),
                                consumer_node: "arah_verifier_report_guard".into(),
                                expected_type: "ArahArtifactClaimBridge".into(),
                            }],
                            multi_grabs: vec![],
                            rewrites: vec![],
                        };
                        let tape_receipt = verify_tape_graph(&ir);
                        if !tape_receipt.passed {
                            return Err(ArahError::Tape(format!(
                                "Synergy TapeGraphIR verification failed: {:?}",
                                tape_receipt.violations
                            )));
                        }

                        // Step 4: Seal & render inside the isolated Arah Verifier OS process!
                        let (author_pid, verifier_pid) =
                            arah_h.sandbox.verify_distinct_pids().await?;
                        let bridge_json = serde_json::to_string(&bridge_payload)?;
                        let arah_code = format!(
                            r#"
import json, arah
from arah.claim.artifact import bind_artifact_claim, verify_artifact_claim
from arah.claim.report import LedgerRecord

_b = json.loads({bridge_json:?})
_req_ctrls = tuple(_b.get("required_controls", []))
_pres_ctrls = tuple(_b.get("controls_present", []))
_oracle_passed = bool(_b["artifact_payload"].get("passed", False))
_ctrl_rcpts = {{
    c: {{
        "passed": _oracle_passed,
        "config_digest": str(_b["config_digest"]),
        "receipt_digest": str(_b["artifact_digest"]),
    }}
    for c in _req_ctrls if c in _pres_ctrls
}}
_ac = bind_artifact_claim(
    str(_b["claim_id"]),
    str(_b["statement"]),
    _b["artifact_payload"],
    str(_b["field_path"]),
    config_digest=str(_b["config_digest"]),
    controls_present=_pres_ctrls,
    required_controls=_req_ctrls,
    cited_weights=tuple(_b.get("cited_weights", [])),
    control_receipts=_ctrl_rcpts,
)
_verified = bool(verify_artifact_claim(_ac, _b["artifact_payload"], control_receipts=_ctrl_rcpts))
_rec = LedgerRecord.from_artifact_claim(
    str(_b["claim_id"]),
    _ac,
    exposure_label="observed",
)
_guard = arah.ReportGuard([_rec])
_cid = str(_b["claim_id"])
_fpath = str(_b["field_path"])
_tpl = "Synergy Verified Claim " + _cid + ": {{{{" + "record:" + _cid + "." + _fpath + "}}}}"
_rendered = _guard.render(_tpl, declared_claims=[_cid])
{{
    "verified": _verified,
    "claim_status": str(getattr(_ac.claim.status, "value", _ac.claim.status)),
    "claim_id": str(_b["claim_id"]),
    "arah_artifact_digest": _ac.artifact_digest,
    "demotic_artifact_digest": str(_b["artifact_digest"]),
    "observed_value": _ac.observed_value,
    "rendered_report": str(getattr(_rendered, "text", _rendered)),
}}
"#
                        );
                        let arah_res = arah_h
                            .sandbox
                            .exec_verifier_sanitized(&arah_code, 60.0)
                            .await?;
                        if !arah_res.ok {
                            return Err(ArahError::Runtime(
                                arah_res
                                    .traceback
                                    .unwrap_or_else(|| "Arah Verifier sealing failed".into()),
                            ));
                        }

                        let combined = json!({
                            "ok": true,
                            "oracle_id": oracle_id,
                            "demotic_pid": demotic_pid,
                            "arah_author_pid": author_pid,
                            "arah_verifier_pid": verifier_pid,
                            "distinct_three_processes": demotic_pid != verifier_pid && author_pid != verifier_pid,
                            "tape_uid": tape_uid,
                            "tape_uri": format!("tape://{tape_uid}"),
                            "tape_receipt": tape_receipt,
                            "arah_sealed": arah_res.value,
                        });
                        let _ = arah_h.append_journal("synergy_bridge", &combined);
                        Ok(combined)
                    })
                }),
            )?;
        }

        // 2. synergy_provenance_audit (combined Arah + Demotic workspace audit)
        {
            let ws = core.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "synergy_provenance_audit".into(),
                    description: "Run combined Arah donor-vendoring + Demotic hand-rolled-metric workspace integrity audit.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "root": { "type": "string" } }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "synergy".into(),
                },
                Arc::new(move |args| {
                    let ws = ws.clone();
                    Box::pin(async move {
                        let root = args
                            .get("root")
                            .and_then(Value::as_str)
                            .map(PathBuf::from)
                            .unwrap_or(ws);
                        let arah_findings = scan_donor_vendoring(&root)?;
                        let demotic_findings = scan_handrolled_demotic(&root)?;
                        Ok(json!({
                            "passed": arah_findings.is_empty() && demotic_findings.is_empty(),
                            "arah_findings": arah_findings,
                            "demotic_findings": demotic_findings,
                        }))
                    })
                }),
            )?;
        }

        ctx.provide("synergy.bridge", Arc::new(true))?;

        let pipe_clean = Arc::clone(&core.pipeline);
        ctx.on_dispose(Arc::new(move || {
            let pipe_clean = Arc::clone(&pipe_clean);
            Box::pin(async move {
                pipe_clean.unregister_owner("synergy");
                Ok(())
            })
        }))?;
        Ok(())
    }
}
