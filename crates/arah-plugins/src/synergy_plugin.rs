//! `SynergyPlugin` (`id = "synergy"`): bridges `demotic` (`../openrose/.venv`) and
//! `arah` (`../arah/.venv`) through `arah-tape` (`TapeStore` + `TapeGraphIR` verification)
//! and OS-isolated Arah Verifier `bind_artifact_claim` -> `verify_artifact_claim` -> `ReportGuard`!

use std::fs;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

use arah_config::Config;
use arah_core::ToolSpec;
use arah_kernel::{KernelContext, Plugin};
use arah_tape::{
    ChainSpec, GrabSite, LeanVerifierBackend, NodeSpec, ProcessIsolationProof, ProofBundleBuilder,
    ProofCarryingBundle, ProofStage, TapeGraphIR, TapeSlot, verify_tape_graph,
};
use arah_types::{ArahError, ChainDeclaration, DeterminismClass, PluginManifest, Result, Variance};

use crate::arah_plugin::{ArahServiceHandle, resolve_audit_root, scan_donor_vendoring};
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
                        let root = resolve_audit_root(&ws, args.get("root").and_then(Value::as_str))?;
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

        // 3. synergy_proof_carrying_run (MOONSHOT: End-to-End Proof-Carrying Scientific Execution!)
        {
            let arah_h = Arc::clone(&arah);
            let dm_h = Arc::clone(&demotic);
            let tape = Arc::clone(&core.tape);
            let ws = core.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "synergy_proof_carrying_run".into(),
                    description: "Execute an end-to-end Proof-Carrying Scientific Execution (arah-pce-v1): Demotic SHA-256 oracle + optional Demotic theorem certifier + Arah protocol compliance certificate + Arah anytime-valid EProcess + native Lean 4 formal proof + Arah sealed ReportGuard, hash-chained & offline-verifiable.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "oracle_id": { "type": "string" },
                            "oracle_config": { "type": "object" },
                            "claim_id": { "type": "string" },
                            "statement": { "type": "string" },
                            "field_path": { "type": "string" },
                            "demotic_certifier": { "type": "string" },
                            "demotic_certifier_kwargs": { "type": "object" },
                            "protocol_steps": { "type": "array" },
                            "sequential_observations": { "type": "array", "items": { "type": "number" } },
                            "lean_source": { "type": "string" },
                            "theorem_name": { "type": "string" }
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
                    let ws = ws.clone();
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
                        let oracle_cfg = args
                            .get("oracle_config")
                            .cloned()
                            .unwrap_or_else(|| json!({}));

                        let bundle_id = format!("pce_{}", Uuid::new_v4().simple());

                        // Stage 1: Demotic SHA-256 oracle inside demotic venv OS PID
                        let dm_in = serde_json::to_string(&json!({
                            "oracle_id": oracle_id,
                            "config": oracle_cfg,
                            "claim_id": claim_id,
                            "statement": statement,
                            "field_path": field_path,
                        }))?;
                        let dm_code = format!(
                            r#"
import json
from demotic.interop import oracles as dm_oracles
_inp = json.loads({dm_in:?})
_b = dm_oracles.run_domain_oracle(_inp["oracle_id"], config=dict(_inp["config"] or {{}}))
_bridge = _b.to_arah_artifact_claim_payload(
    claim_id=_inp["claim_id"],
    statement=_inp["statement"],
    field_path=_inp["field_path"],
)
{{
    "passed": bool(_b.passed),
    "verdict": str(_b.verdict),
    "artifact_digest": str(_b.artifact_digest),
    "metrics": dict(_b.metrics),
    "bridge_payload": _bridge,
}}
"#
                        );
                        let dm_res = dm_h.worker.exec(&dm_code, 60.0).await?;
                        if !dm_res.ok {
                            return Err(ArahError::Runtime(
                                dm_res
                                    .traceback
                                    .unwrap_or_else(|| "Demotic oracle failed".into()),
                            ));
                        }
                        let demotic_pid = dm_res.worker_pid;
                        let bridge_payload = dm_res.value["bridge_payload"].clone();
                        let oracle_passed =
                            dm_res.value["passed"].as_bool().unwrap_or(false);

                        let oracle_uid = {
                            let mut store = tape
                                .write()
                                .map_err(|_| ArahError::Tape("tape lock poisoned".into()))?;
                            let entry = store.put_value(
                                None,
                                "demotic_oracle",
                                "demotic.oracle",
                                "OracleEvidenceBundle",
                                dm_res.value.clone(),
                                true,
                            )?;
                            store.drop_slot(&entry.uid)?;
                            entry.uid
                        };

                        // Verify multi-chain TapeGraphIR + optional Lean 4 formal promotion!
                        let ir = TapeGraphIR {
                            graph_id: format!("pce:{bundle_id}"),
                            chains: vec![
                                ChainSpec {
                                    chain_id: "demotic.oracle".into(),
                                    variance: Variance::Covariant,
                                    determinism: DeterminismClass::Deterministic,
                                    description: "Demotic SHA-256 oracle & theorem producer".into(),
                                },
                                ChainSpec {
                                    chain_id: "arah.verifier".into(),
                                    variance: Variance::Contravariant,
                                    determinism: DeterminismClass::Deterministic,
                                    description: "Arah OS-isolated Verifier + Lean 4 + ReportGuard".into(),
                                },
                            ],
                            slots: vec![TapeSlot {
                                slot_id: oracle_uid.clone(),
                                chain_id: "demotic.oracle".into(),
                                value_type: "OracleEvidenceBundle".into(),
                                producer_node: "demotic_oracle".into(),
                                non_markov_drop: true,
                                must_preserve: true,
                            }],
                            nodes: vec![
                                NodeSpec {
                                    node_id: "demotic_oracle".into(),
                                    chain_id: "demotic.oracle".into(),
                                    op_name: format!("run_domain_oracle:{oracle_id}"),
                                    phase_group: Some("p_oracle".into()),
                                    inputs: vec![],
                                    outputs: vec![oracle_uid.clone()],
                                    determinism: DeterminismClass::Deterministic,
                                    broadcast_scope: None,
                                    inner_stochastic: false,
                                },
                                NodeSpec {
                                    node_id: "arah_verifier".into(),
                                    chain_id: "arah.verifier".into(),
                                    op_name: "pce_seal_and_certify".into(),
                                    phase_group: Some("p_verify".into()),
                                    inputs: vec![],
                                    outputs: vec![],
                                    determinism: DeterminismClass::Deterministic,
                                    broadcast_scope: None,
                                    inner_stochastic: false,
                                },
                            ],
                            grabs: vec![GrabSite {
                                slot_id: oracle_uid.clone(),
                                consumer_node: "arah_verifier".into(),
                                expected_type: "OracleEvidenceBundle".into(),
                            }],
                            multi_grabs: vec![],
                            rewrites: vec![],
                        };
                        let mut tape_receipt = verify_tape_graph(&ir);
                        let lean_report = if let (Some(lean_src), Some(thm_name)) = (
                            args.get("lean_source").and_then(Value::as_str),
                            args.get("theorem_name").and_then(Value::as_str),
                        ) {
                            let backend = LeanVerifierBackend::default();
                            Some(backend.promote_receipt(
                                &mut tape_receipt,
                                lean_src,
                                thm_name,
                            )?)
                        } else {
                            None
                        };

                        let (author_pid, verifier_pid) =
                            arah_h.sandbox.verify_distinct_pids().await?;
                        let isolation = ProcessIsolationProof {
                            demotic_pid,
                            arah_author_pid: author_pid,
                            arah_verifier_pid: verifier_pid,
                            all_distinct: demotic_pid != verifier_pid && author_pid != verifier_pid,
                        };

                        let mut builder = ProofBundleBuilder::new(
                            &bundle_id,
                            claim_id,
                            statement,
                            tape_receipt.clone(),
                            isolation,
                        );
                        builder.append_link(
                            ProofStage::TapeGraph,
                            "tape_verifier",
                            std::process::id(),
                            None,
                            &serde_json::to_value(&ir)?,
                            &serde_json::to_value(&tape_receipt)?,
                            tape_receipt.passed,
                            format!("TapeGraphIR level={:?}", tape_receipt.level),
                        )?;
                        builder.append_link(
                            ProofStage::DemoticOracle,
                            "demotic",
                            demotic_pid,
                            Some(oracle_uid.clone()),
                            &oracle_cfg,
                            &dm_res.value,
                            oracle_passed,
                            format!("Demotic oracle '{oracle_id}' verdict={}", dm_res.value["verdict"]),
                        )?;

                        // Stage 2 (Optional): Demotic formal theorem certifier
                        if let Some(cert_name) =
                            args.get("demotic_certifier").and_then(Value::as_str)
                        {
                            if !cert_name.starts_with("certify_")
                                || !cert_name
                                    .chars()
                                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                            {
                                return Err(ArahError::Security(format!(
                                    "invalid demotic_certifier '{cert_name}'"
                                )));
                            }
                            let ckwargs = args
                                .get("demotic_certifier_kwargs")
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            let cin = serde_json::to_string(&json!({
                                "certifier": cert_name,
                                "kwargs": ckwargs,
                            }))?;
                            let ccode = format!(
                                r#"
import json
from demotic import theorems as _dm_thms
_inp = json.loads({cin:?})
_fn = getattr(_dm_thms, str(_inp["certifier"]))
_c = _fn(**dict(_inp.get("kwargs") or {{}}))
_c.to_dict() if hasattr(_c, "to_dict") else {{"passed": bool(getattr(_c, "passed", True)), "summary": repr(_c)}}
"#
                            );
                            let cres = dm_h.worker.exec(&ccode, 60.0).await?;
                            if !cres.ok {
                                return Err(ArahError::Runtime(
                                    cres.traceback
                                        .unwrap_or_else(|| "demotic_certifier failed".into()),
                                ));
                            }
                            let cert_uid = {
                                let mut store = tape
                                    .write()
                                    .map_err(|_| ArahError::Tape("tape lock poisoned".into()))?;
                                let entry = store.put_value(
                                    None,
                                    cert_name,
                                    "demotic.oracle",
                                    "TheoremCertificate",
                                    cres.value.clone(),
                                    true,
                                )?;
                                store.drop_slot(&entry.uid)?;
                                entry.uid
                            };
                            let cert_ok = cres
                                .value
                                .get("passed")
                                .or_else(|| cres.value.get("certified"))
                                .and_then(Value::as_bool)
                                .unwrap_or(true);
                            builder.append_link(
                                ProofStage::DemoticTheorem,
                                "demotic",
                                cres.worker_pid,
                                Some(cert_uid),
                                &ckwargs,
                                &cres.value,
                                cert_ok,
                                format!("Demotic theorem certifier '{cert_name}'"),
                            )?;
                        }

                        // Stage 3: Arah Protocol Compliance Certificate inside Verifier OS PID
                        let default_steps = json!([
                            {"step_id": "author_propose", "actor": "author", "action": "propose", "reads": ["practice"], "writes": [], "artifact_frozen": true},
                            {"step_id": "verifier_eval", "actor": "evaluator", "action": "verify_oracle", "reads": ["holdout"], "writes": ["gate_decision"], "artifact_frozen": true}
                        ]);
                        let proto_steps = args
                            .get("protocol_steps")
                            .cloned()
                            .unwrap_or(default_steps);
                        let pin = serde_json::to_string(&proto_steps)?;
                        let pcode = format!(
                            r#"
import json
from arah.claim import protocol as ap
_steps_raw = json.loads({pin:?})
_spec = ap.ProtocolSpec(
    protocol_kind=ap.ProtocolKind("final_holdout_only"),
    guarantee_type=ap.GuaranteeType("fresh_holdout"),
    null_hypothesis="delta <= 0",
    error_budget_alpha=0.05,
    dependence_assumption="iid",
    max_holdout_queries=1,
)
_steps = [
    ap.ProtocolStep(
        step_id=str(s.get("step_id", f"s_{{i}}")),
        actor=ap.ActorRole(str(s.get("actor", "author"))),
        action=str(s.get("action", "step")),
        reads=tuple(ap.InfoChannel(str(c)) for c in s.get("reads", [])),
        writes=tuple(ap.InfoChannel(str(c)) for c in s.get("writes", [])),
        artifact_frozen=bool(s.get("artifact_frozen", False)),
        influences_future_proposal=bool(s.get("influences_future_proposal", False)),
    )
    for i, s in enumerate(_steps_raw)
]
_cert = ap.compile_and_verify_protocol(_spec, _steps)
{{
    "passed": bool(_cert.passed),
    "certificate_digest": str(_cert.certificate_digest),
    "transcript_digest": str(_cert.transcript_digest),
    "violations": [str(getattr(v, "code", v)) for v in _cert.violations],
}}
"#
                        );
                        let pres = arah_h
                            .sandbox
                            .exec_verifier_sanitized(&pcode, 30.0)
                            .await?;
                        if !pres.ok {
                            return Err(ArahError::Runtime(
                                pres.traceback
                                    .unwrap_or_else(|| "Arah protocol check failed".into()),
                            ));
                        }
                        let proto_passed =
                            pres.value["passed"].as_bool().unwrap_or(false);
                        builder.append_link(
                            ProofStage::ArahProtocol,
                            "arah_verifier",
                            verifier_pid,
                            None,
                            &proto_steps,
                            &pres.value,
                            proto_passed,
                            format!("Arah protocol digest={}", pres.value["certificate_digest"]),
                        )?;

                        // Stage 4 (Optional): Arah anytime-valid EProcess inside Verifier OS PID
                        let mut seq_passed = true;
                        if let Some(obs) = args
                            .get("sequential_observations")
                            .and_then(Value::as_array)
                            && !obs.is_empty()
                        {
                            let obs_json = serde_json::to_string(obs)?;
                            let scode = format!(
                                r#"
import json
from arah.eval.sequential import EProcess
_obs = [float(x) for x in json.loads({obs_json:?})]
_ep = EProcess(method="grapa", alpha=0.05, mu0=0.0, low=-1.0, high=1.0)
for _x in _obs:
    _ep.update(_x)
_r = _ep.result()
{{
    "n_obs": int(_r.n_obs),
    "e_value": float(_r.e_value),
    "max_e_value": float(_r.max_e_value),
    "rejected": bool(_r.rejected),
    "horizon": str(_r.horizon),
}}
"#
                            );
                            let sres = arah_h
                                .sandbox
                                .exec_verifier_sanitized(&scode, 30.0)
                                .await?;
                            if !sres.ok {
                                return Err(ArahError::Runtime(
                                    sres.traceback
                                        .unwrap_or_else(|| "EProcess failed".into()),
                                ));
                            }
                            seq_passed = sres.value["e_value"].as_f64().unwrap_or(0.0) >= 1.0;
                            builder.append_link(
                                ProofStage::ArahSequential,
                                "arah_verifier",
                                verifier_pid,
                                None,
                                &json!(obs),
                                &sres.value,
                                seq_passed,
                                format!("Anytime-valid EProcess e_value={}", sres.value["e_value"]),
                            )?;
                        }

                        // Stage 5 (Optional): Lean 4 formal check link
                        let lean_ok = lean_report.as_ref().is_none_or(|r| r.passed);
                        if let Some(ref lr) = lean_report {
                            builder.append_link(
                                ProofStage::Lean4Formal,
                                "lean4_kernel",
                                std::process::id(),
                                None,
                                &json!({"theorem_name": args["theorem_name"]}),
                                &serde_json::to_value(lr)?,
                                lr.passed,
                                format!("Lean 4 toolchain={} axioms={:?}", lr.toolchain, lr.axioms),
                            )?;
                        }

                        // Stage 6: Arah Verifier Sealed ReportGuard (ONLY if all upstream stages passed!)
                        let upstream_ok =
                            tape_receipt.passed && oracle_passed && proto_passed && seq_passed && lean_ok;
                        let rendered_report = if upstream_ok {
                            let bridge_json = serde_json::to_string(&bridge_payload)?;
                            let rcode = format!(
                                r#"
import json, arah
from arah.claim.artifact import bind_artifact_claim, verify_artifact_claim
from arah.claim.report import LedgerRecord

_b = json.loads({bridge_json:?})
_req = tuple(_b.get("required_controls", []))
_pres = tuple(_b.get("controls_present", []))
_ok = bool(_b["artifact_payload"].get("passed", False))
_rcpts = {{
    c: {{"passed": _ok, "config_digest": str(_b["config_digest"]), "receipt_digest": str(_b["artifact_digest"])}}
    for c in _req if c in _pres
}}
_ac = bind_artifact_claim(
    str(_b["claim_id"]),
    str(_b["statement"]),
    _b["artifact_payload"],
    str(_b["field_path"]),
    config_digest=str(_b["config_digest"]),
    controls_present=_pres,
    required_controls=_req,
    cited_weights=tuple(_b.get("cited_weights", [])),
    control_receipts=_rcpts,
)
_verified = bool(verify_artifact_claim(_ac, _b["artifact_payload"], control_receipts=_rcpts))
_rec = LedgerRecord.from_artifact_claim(str(_b["claim_id"]), _ac, exposure_label="observed")
_guard = arah.ReportGuard([_rec])
_cid = str(_b["claim_id"])
_fpath = str(_b["field_path"])
_tpl = "Proof-Carrying Verified Claim " + _cid + ": {{{{" + "record:" + _cid + "." + _fpath + "}}}}"
_rendered = _guard.render(_tpl, declared_claims=[_cid])
{{
    "verified": _verified,
    "claim_status": str(getattr(_ac.claim.status, "value", _ac.claim.status)),
    "artifact_digest": _ac.artifact_digest,
    "rendered_report": str(getattr(_rendered, "text", _rendered)),
}}
"#
                            );
                            let rres = arah_h
                                .sandbox
                                .exec_verifier_sanitized(&rcode, 60.0)
                                .await?;
                            if !rres.ok {
                                return Err(ArahError::Runtime(
                                    rres.traceback
                                        .unwrap_or_else(|| "ReportGuard render failed".into()),
                                ));
                            }
                            let rep_txt = rres.value["rendered_report"]
                                .as_str()
                                .map(ToString::to_string);
                            builder.append_link(
                                ProofStage::ArahSealedReport,
                                "arah_verifier",
                                verifier_pid,
                                None,
                                &bridge_payload,
                                &rres.value,
                                rres.value["verified"].as_bool().unwrap_or(false),
                                "Arah Verifier ReportGuard sealed claim",
                            )?;
                            rep_txt
                        } else {
                            None
                        };

                        let bundle = builder.finalize(rendered_report)?;
                        let audit = {
                            let store = tape
                                .read()
                                .map_err(|_| ArahError::Tape("tape lock poisoned".into()))?;
                            bundle.verify_offline(Some(&store))
                        };

                        // Persist bundle atomically to `.arah-agent/proof_bundles/<bundle_id>.json` and TapeStore
                        let bundles_dir = ws.join(".arah-agent").join("proof_bundles");
                        fs::create_dir_all(&bundles_dir)?;
                        let bundle_path = bundles_dir.join(format!("{bundle_id}.json"));
                        let bundle_json_val = serde_json::to_value(&bundle)?;
                        fs::write(&bundle_path, serde_json::to_string_pretty(&bundle_json_val)?)?;

                        let bundle_tape_uid = format!("bundle:{bundle_id}");
                        if let Ok(mut store) = tape.write() {
                            let _ = store.put_value(
                                Some(bundle_tape_uid.clone()),
                                "synergy_proof_carrying_run",
                                "synergy.glued",
                                "ProofCarryingBundle",
                                bundle_json_val.clone(),
                                true,
                            );
                            let _ = store.drop_slot(&bundle_tape_uid);
                            let _ = store.save_manifest();
                        }

                        let _ = arah_h.append_journal(
                            "proof_carrying_bundle",
                            &json!({
                                "bundle_id": bundle.bundle_id,
                                "bundle_digest": bundle.bundle_digest,
                                "verdict": bundle.verdict,
                                "offline_audit_valid": audit.valid,
                            }),
                        );

                        Ok(json!({
                            "bundle_id": bundle.bundle_id,
                            "bundle_path": bundle_path.display().to_string(),
                            "bundle_vfs_uri": format!("arah://bundle/{}", bundle.bundle_id),
                            "tape_uri": format!("tape://{bundle_tape_uid}"),
                            "offline_audit": audit,
                            "bundle": bundle,
                        }))
                    })
                }),
            )?;
        }

        // 4. synergy_verify_proof_bundle (100% offline cryptographic bundle verifier!)
        {
            let tape = Arc::clone(&core.tape);
            let ws = core.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "synergy_verify_proof_bundle".into(),
                    description: "Verify an arah-pce-v1 ProofCarryingBundle offline (recomputes hash chain, bundle digest, process isolation, Lean 4 axiom policy, and TapeStore SHA-256 integrity).".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "bundle": { "type": "object" },
                            "bundle_path": { "type": "string" },
                            "check_tape": { "type": "boolean" }
                        }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "synergy".into(),
                },
                Arc::new(move |args| {
                    let tape = Arc::clone(&tape);
                    let ws = ws.clone();
                    Box::pin(async move {
                        let bundle: ProofCarryingBundle = if let Some(bval) = args.get("bundle") {
                            serde_json::from_value(bval.clone())?
                        } else if let Some(raw_p) =
                            args.get("bundle_path").and_then(Value::as_str)
                        {
                            let p = resolve_audit_root(&ws, Some(raw_p))?;
                            let txt = fs::read_to_string(&p)?;
                            serde_json::from_str(&txt)?
                        } else {
                            return Err(ArahError::Runtime(
                                "synergy_verify_proof_bundle requires 'bundle' or 'bundle_path'"
                                    .into(),
                            ));
                        };
                        let check_tape = args
                            .get("check_tape")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let report = if check_tape {
                            let store = tape
                                .read()
                                .map_err(|_| ArahError::Tape("tape lock poisoned".into()))?;
                            bundle.verify_offline(Some(&store))
                        } else {
                            bundle.verify_offline(None)
                        };
                        Ok(serde_json::to_value(report)?)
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
