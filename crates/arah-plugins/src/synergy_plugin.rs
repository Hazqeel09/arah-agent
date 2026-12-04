//! `SynergyPlugin` (`id = "synergy"`): bridges `demotic` (`../openrose/.venv`, v0.15.0) and
//! `arah` (`../arah/.venv`, v1.2.0) through `arah-tape` (`TapeStore` + `TapeGraphIR` verification)
//! and OS-isolated Arah Verifier `bind_artifact_claim` -> `verify_artifact_claim` -> `ReportGuard`,
//! plus Proven-Claim Substrate auditing (`ProteinArchSpec`, `CANONICAL_DONOR_CATALOG`,
//! `audit_feature_leakage`, `audit_provenance_coverage`, `compile_theorem_to_arah_recipe`, and
//! `export_proven_claim_bundle` / `verify_proven_claim_bundle`).

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

use arah_config::Config;
use arah_core::{ToolSpec, TtsrRuleSpec, TtsrSeverity};
use arah_kernel::{KernelContext, Plugin};
use arah_tape::{
    ChainSpec, GrabSite, LeanVerifierBackend, NodeSpec, ProcessIsolationProof, ProofBundleBuilder,
    ProofCarryingBundle, ProofStage, TapeGraphIR, TapeSlot, TapeStore, verify_tape_graph,
};
use arah_types::{ArahError, ChainDeclaration, DeterminismClass, PluginManifest, Result, Variance};

use crate::arah_plugin::{ArahServiceHandle, resolve_audit_root, scan_donor_vendoring};
use crate::core_builtins::CoreServices;
use crate::demotic_plugin::{
    DemoticServiceHandle, build_demotic_oracle_python, drop_tape_receipt,
    format_demotic_worker_error, resolve_workspace_output_path, scan_handrolled_demotic,
    validate_certifier_name,
};

const PY_ARAH_SEAL_BRIDGE: &str = r#"
import arah
from arah.claim.artifact import bind_artifact_claim, verify_artifact_claim
from arah.claim.report import LedgerRecord

_req_ctrls = tuple(_b.get("required_controls", []))
_pres_ctrls = tuple(_b.get("controls_present", []))
_oracle_passed = bool(_b["artifact_payload"].get("passed", False))
_ctrl_rcpts = {
    c: {
        "passed": _oracle_passed,
        "config_digest": str(_b["config_digest"]),
        "receipt_digest": str(_b["artifact_digest"]),
    }
    for c in _req_ctrls if c in _pres_ctrls
}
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
globals()["_verifier_last_report_guard"] = _guard
_cid = str(_b["claim_id"])
_fpath = str(_b["field_path"])
_status_val = str(getattr(_ac.claim.status, "value", _ac.claim.status))
_eff_prefix = (
    _prefix
    if (_oracle_passed and _status_val == "checked")
    else "Synergy Oracle Record (unverified)"
)
_tpl = _eff_prefix + " " + _cid + ": {{" + "record:" + _cid + "." + _fpath + "}}"
_rendered = _guard.render(_tpl, declared_claims=[_cid])
{
    "verified": _verified,
    "claim_status": _status_val,
    "claim_id": _cid,
    "arah_artifact_digest": _ac.artifact_digest,
    "artifact_digest": _ac.artifact_digest,
    "demotic_artifact_digest": str(_b["artifact_digest"]),
    "observed_value": _ac.observed_value,
    "rendered_report": str(getattr(_rendered, "text", _rendered)),
}
"#;

const PY_ARAH_PROTOCOL: &str = r#"
from arah.claim import protocol as ap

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
        step_id=str(s.get("step_id", f"s_{i}")),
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
{
    "passed": bool(_cert.passed),
    "certificate_digest": str(_cert.certificate_digest),
    "transcript_digest": str(_cert.transcript_digest),
    "violations": [str(getattr(v, "code", v)) for v in _cert.violations],
}
"#;

const PY_ARAH_KERNEL_READINESS: &str = r#"
import json
import arah
from arah.arch import ArchSpec, make_bert_encoder_spec
from arah.tgt.kernel_verify import IndexRange, audit_arch_kernel_readiness

def _as_range_or_int(v):
    if v is None:
        return None
    if isinstance(v, list) and len(v) == 2:
        return IndexRange(int(v[0]), int(v[1]))
    if isinstance(v, dict) and "lo" in v and "hi" in v:
        return IndexRange(int(v["lo"]), int(v["hi"]))
    return int(v)

if isinstance(_inp.get("arch_spec_json"), str):
    _spec = ArchSpec.from_json(json.loads(_inp["arch_spec_json"]))
elif isinstance(_inp.get("arch_spec"), dict):
    _spec = ArchSpec.from_json(_inp["arch_spec"])
else:
    _spec = make_bert_encoder_spec(
        d_model=int(_inp.get("d_model", 128)),
        n_layers=int(_inp.get("n_layers", 2)),
        n_heads=int(_inp.get("n_heads", 4)),
        d_ff=int(_inp.get("d_ff", 256)),
        name=str(_inp.get("arch_name", "pce_arch")),
    )

_kw = {}
for _rk in (
    "batch", "seqlen_q", "seqlen_k", "page_size", "page_table_cols",
    "num_splits", "num_experts", "vocab_size",
):
    if _inp.get(_rk) is not None:
        _kw[_rk] = _as_range_or_int(_inp[_rk])
for _k in (
    "target", "input_format", "accum_format",
    "output_format", "scale_format", "operand_max_abs", "softmax_scale",
    "allow_all_masked_first_tile", "uses_fast_exp2_log2e", "index_bits",
    "signed_index", "vector_align_bytes", "predicated_tail",
    "base_ptr_offset_bytes", "uses_varlen_div", "allows_zero_context",
):
    if _inp.get(_k) is not None:
        _kw[_k] = _inp[_k]
if _inp.get("tile_shape") is not None:
    _ts = _inp["tile_shape"]
    _kw["tile_shape"] = (int(_ts[0]), int(_ts[1]), int(_ts[2]))
if _inp.get("scale_code_range") is not None:
    _sr = _inp["scale_code_range"]
    _kw["scale_code_range"] = (int(_sr[0]), int(_sr[1]))

_kr = audit_arch_kernel_readiness(_spec, **_kw)
_kr.to_json()
"#;

const PY_ARAH_EXPERIMENT_PLAN: &str = r#"
import numpy as np
from arah.eval.cache import PredictionCache
from arah.eval.sequential import CandidateStreamSpec, plan_next_experiment

_raw_base = _inp.get("baseline_errors")
if isinstance(_raw_base, dict):
    _base_errs = {str(k): np.asarray(v, dtype=np.float64) for k, v in _raw_base.items()}
else:
    _base_errs = _raw_base

_cands = [
    CandidateStreamSpec(
        name=str(c["name"]),
        hardware_tier=str(c.get("hardware_tier", "cpu")),
        estimated_cost_usd=float(c.get("estimated_cost_usd", 1.0)),
        estimated_wall_seconds=float(c.get("estimated_wall_seconds", 10.0)),
        pilot_errors=(
            np.asarray(c["pilot_errors"], dtype=np.float64)
            if c.get("pilot_errors") is not None
            else None
        ),
        prior_correlation_with_baseline=(
            float(c["prior_correlation_with_baseline"])
            if c.get("prior_correlation_with_baseline") is not None
            else None
        ),
        expected_error_std=(
            float(c["expected_error_std"])
            if c.get("expected_error_std") is not None
            else None
        ),
        stream_family=str(c.get("stream_family", "general")),
        recommended_lever=c.get("recommended_lever"),
        metadata=dict(c.get("metadata") or {}),
    )
    for c in _inp["candidates"]
]

_bkeys = _inp.get("baseline_cache_keys")
_caches = globals().setdefault("_arah_pred_caches", {})
_cache = _caches.get(_cache_dir)
if _cache is None:
    _cache = PredictionCache(_cache_dir)
    _caches[_cache_dir] = _cache

_kw = {
    "dataset_digest": str(_inp.get("dataset_digest", "pce_dataset")),
    "prediction_cache": (_cache if _bkeys is not None else None),
    "baseline_cache_keys": _bkeys,
    "ground_truth": _inp.get("ground_truth"),
    "primary_metric": str(_inp.get("primary_metric", "mse")),
    "value_per_unit_gain": float(_inp.get("value_per_unit_gain", 1.0)),
    "min_independence_ratio": float(_inp.get("min_independence_ratio", 0.15)),
    "min_voi_roi": float(_inp.get("min_voi_roi", 1.0)),
    "alpha": float(_inp.get("alpha", 0.05)),
    "preregistration_notes": str(_inp.get("preregistration_notes", "")),
}
if _inp.get("max_budget_usd") is not None:
    _kw["max_budget_usd"] = float(_inp["max_budget_usd"])
if _inp.get("min_detectable_effect") is not None:
    _kw["min_detectable_effect"] = float(_inp["min_detectable_effect"])

_rep = plan_next_experiment(_base_errs, _cands, **_kw)
_require_selected = bool(_inp.get("require_selected", False))
_passed = bool(_rep.digest) and (not _require_selected or _rep.selected_candidate is not None)
{
    "passed": _passed,
    "selected_candidate": _rep.selected_candidate,
    "selected_verdict": str(_rep.selected_verdict),
    "should_escalate_compute": bool(_rep.should_escalate_compute),
    "cached_streams_preserved": (
        list(_rep.cached_streams_preserved)
        if isinstance(_rep.cached_streams_preserved, (list, tuple, set))
        else bool(_rep.cached_streams_preserved)
    ),
    "baseline_k_eff": float(_rep.baseline_k_eff),
    "baseline_gls_variance": float(_rep.baseline_gls_variance),
    "panel_size": int(_rep.panel_size),
    "ranked_execution_order": list(_rep.ranked_execution_order),
    "digest": str(_rep.digest),
}
"#;

const PY_DEMOTIC_PCE_PREREGISTERED: &str = r#"
from demotic.agent.mcp_server import sanitize_json_value
from demotic.validation.preregistered_audit import (
    BenchmarkProtocolSpec,
    BenchmarkRunCondition,
    audit_condition_parity,
    evaluate_preregistered_comparison,
)

def _mk_cond(d):
    extra_raw = d.get("extra") or ()
    if isinstance(extra_raw, dict):
        extra = tuple((str(k), str(v)) for k, v in sorted(extra_raw.items()))
    else:
        extra = tuple((str(pair[0]), str(pair[1])) for pair in extra_raw)
    return BenchmarkRunCondition(
        msa_mode=str(d["msa_mode"]),
        n_samples=int(d["n_samples"]),
        n_recycles=int(d["n_recycles"]),
        metric_name=str(d.get("metric_name", "tm_score")),
        seed_policy=str(d.get("seed_policy", "fixed_paired")),
        extra=extra,
    )

_req_c = _mk_cond(_inp["required_condition"])
_base_c = _mk_cond(_inp["baseline_condition"])
_cand_c = _mk_cond(_inp["candidate_condition"])
_case_ids = tuple(str(c) for c in _inp["case_ids"])
_spec = BenchmarkProtocolSpec(
    panel_name=str(_inp.get("panel_name", "sealed_panel")),
    case_ids=_case_ids,
    required_condition=_req_c,
    alpha=float(_inp.get("alpha", 0.05)),
    min_meaningful_delta=float(_inp.get("min_meaningful_delta", 0.005)),
    prior_exposures=int(_inp.get("prior_exposures", 0)),
)
_mode = str(_inp.get("mode") or ("full" if (_inp.get("baseline_scores") and _inp.get("candidate_scores")) else "parity_only")).strip().lower()
if _mode == "parity_only":
    _prep = audit_condition_parity(
        _spec,
        baseline_condition=_base_c,
        candidate_condition=_cand_c,
        baseline_case_ids=tuple(_inp.get("baseline_case_ids") or _case_ids),
        candidate_case_ids=tuple(_inp.get("candidate_case_ids") or _case_ids),
    )
    _out = sanitize_json_value(_prep.to_dict())
    _out["passed"] = bool(_prep.parity_ok)
    _out["mode"] = "parity_only"
else:
    _rep = evaluate_preregistered_comparison(
        _spec,
        baseline_scores={str(k): float(v) for k, v in _inp["baseline_scores"].items()},
        candidate_scores={str(k): float(v) for k, v in _inp["candidate_scores"].items()},
        baseline_condition=_base_c,
        candidate_condition=_cand_c,
        n_bootstrap=int(_inp.get("n_bootstrap", 2000)),
        seed=int(_inp.get("seed", 42)),
    )
    _out = sanitize_json_value(_rep.to_dict())
    _out["passed"] = bool(_rep.can_claim_generalization)
    _out["mode"] = "full"
_out
"#;

const PY_DEMOTIC_PCE_CLAIM_AUDIT: &str = r#"
import demotic
from demotic.agent.mcp_server import sanitize_json_value

_explicit = _inp.get("explicit_claims")
if isinstance(_explicit, dict):
    _explicit = {str(k): float(v) for k, v in _explicit.items()}
_rep = demotic.audit_manuscript_claims(
    report_text=_inp.get("report_text"),
    explicit_claims=_explicit,
    artifacts=_inp.get("artifacts") or {},
    rel_tol=float(_inp.get("rel_tol", 0.01)),
    abs_tol=float(_inp.get("abs_tol", 0.001)),
)
_out = sanitize_json_value(_rep.to_dict())
_out["passed"] = bool(_rep.all_verified)
_out
"#;

const PY_DEMOTIC_PCE_EXPORT_BUNDLE: &str = r#"
from demotic.agent.mcp_server import sanitize_json_value
from demotic.interop.arch import ProteinArchBlock, ProteinArchSpec
from demotic.interop.bundle import export_proven_claim_bundle, verify_proven_claim_bundle
from demotic.interop.donors import CANONICAL_DONOR_CATALOG

_key = str(_inp["bundle_id"])
_oracle_map = globals().get("_dm_pce_oracles", {})
_cert_map = globals().get("_dm_pce_certs", {})
_ob = _oracle_map.pop(_key, None)
_tc = _cert_map.pop(_key, None)
_oracles = [_ob] if _ob is not None else []
_certs = [_tc] if _tc is not None else []

_donors = []
for _did in (_inp.get("donor_ids") or []):
    _dkey = str(_did)
    if _dkey not in CANONICAL_DONOR_CATALOG:
        raise ValueError(f"Unknown canonical donor {_dkey!r}; available: {sorted(CANONICAL_DONOR_CATALOG)}")
    _donors.append(CANONICAL_DONOR_CATALOG[_dkey])

_arch_spec = None
if isinstance(_inp.get("arch_spec"), dict):
    _as = _inp["arch_spec"]
    _blocks = tuple(
        ProteinArchBlock(
            block_id=str(b["block_id"]),
            kind=str(b["kind"]),
            origin_class=str(b["origin_class"]),
            n_params=int(b["n_params"]),
            inputs=tuple(b.get("inputs") or ()),
            outputs=tuple(b.get("outputs") or ()),
            train_only=bool(b.get("train_only", False)),
            external_teacher=bool(b.get("external_teacher", False)),
            config=dict(b.get("config") or {}),
        )
        for b in _as["blocks"]
    )
    _arch_spec = ProteinArchSpec(
        arch_name=str(_as["arch_name"]),
        version=str(_as.get("version", "1.0.0")),
        blocks=_blocks,
        modalities=tuple(_as.get("modalities") or ("protein",)),
        notes=str(_as.get("notes", "")),
    )

_exp = export_proven_claim_bundle(
    str(_inp["output_dir"]),
    bundle_id=_key,
    oracle_bundles=_oracles,
    theorem_certificates=_certs,
    donors=_donors,
    arch_spec=_arch_spec,
    benchmark_config=_inp.get("benchmark_config"),
)
_ver = verify_proven_claim_bundle(str(_inp["output_dir"]))
sanitize_json_value({
    "passed": bool(_ver.verified and (_exp.all_oracles_passed if _oracles else True)),
    "export": _exp.to_dict(),
    "verification": _ver.to_dict(),
})
"#;

const PY_AUDIT_ARCH_AND_DONORS: &str = r#"
import torch
import torch.nn as nn
from demotic import theorems as _dm_thms
from demotic.agent.mcp_server import sanitize_json_value
from demotic.interop.arch import ProteinArchBlock, ProteinArchSpec, compare_arch_specs
from demotic.interop.donors import CANONICAL_DONOR_CATALOG, audit_feature_leakage
from demotic.interop.recipes import (
    ParameterProvenanceSpec,
    audit_provenance_coverage,
    compile_theorem_to_arah_recipe,
)

def _build_arch(d):
    blocks = tuple(
        ProteinArchBlock(
            block_id=str(b["block_id"]),
            kind=str(b["kind"]),
            origin_class=str(b["origin_class"]),
            n_params=int(b["n_params"]),
            inputs=tuple(b.get("inputs") or ()),
            outputs=tuple(b.get("outputs") or ()),
            train_only=bool(b.get("train_only", False)),
            external_teacher=bool(b.get("external_teacher", False)),
            config=dict(b.get("config") or {}),
        )
        for b in d["blocks"]
    )
    return ProteinArchSpec(
        arch_name=str(d["arch_name"]),
        version=str(d.get("version", "1.0.0")),
        blocks=blocks,
        modalities=tuple(d.get("modalities") or ("protein",)),
        notes=str(d.get("notes", "")),
    )

_enforce_zt = bool(_inp.get("_enforce_zero_teacher", True))
_out = {}
_checks_passed = []
_violations = []

if bool(_inp.get("include_donor_catalog", True)):
    _out["canonical_donors"] = {
        k: v.to_dict() for k, v in sorted(CANONICAL_DONOR_CATALOG.items())
    }

if isinstance(_inp.get("arch_spec"), dict):
    _spec = _build_arch(_inp["arch_spec"])
    _exported = _spec.to_arah_arch_spec()
    _out["arch_spec"] = _exported
    _zt_ok = bool(_spec.zero_teacher_standalone)
    _out["zero_teacher_standalone"] = _zt_ok
    if _enforce_zt and not _zt_ok:
        _checks_passed.append(False)
        _violations.append(
            f"arch_spec '{_spec.arch_name}' has non-train-only external teacher params ({_spec.external_teacher_params}); violates enforce_zero_teacher_standalone_audit"
        )
    else:
        _checks_passed.append(True)

if isinstance(_inp.get("baseline_arch"), dict) and isinstance(_inp.get("candidate_arch"), dict):
    _base = _build_arch(_inp["baseline_arch"])
    _cand = _build_arch(_inp["candidate_arch"])
    _cmp = compare_arch_specs(
        _base,
        _cand,
        capacity_tolerance_pct=float(_inp.get("capacity_tolerance_pct", 10.0)),
    )
    _out["baseline_arch"] = _base.to_arah_arch_spec()
    _out["candidate_arch"] = _cand.to_arah_arch_spec()
    _out["arch_comparison"] = _cmp.to_dict()
    _checks_passed.append(bool(_cmp.matched_capacity))
    if not _cmp.matched_capacity:
        _violations.append(f"arch_comparison failed matched_capacity check: {_cmp.summary}")
    if _enforce_zt and not _cand.zero_teacher_standalone:
        _checks_passed.append(False)
        _violations.append(
            f"candidate_arch '{_cand.arch_name}' uses external teacher at inference ({_cand.external_teacher_params} params)"
        )

if isinstance(_inp.get("retrieved_sequences"), dict) and isinstance(_inp.get("holdout_sequences"), dict):
    _leak = audit_feature_leakage(
        {str(k): str(v) for k, v in _inp["retrieved_sequences"].items()},
        {str(k): str(v) for k, v in _inp["holdout_sequences"].items()},
        max_allowed_identity=float(_inp.get("max_allowed_identity", 0.30)),
        kmer_size=int(_inp.get("kmer_size", 5)),
    )
    _out["feature_leakage"] = _leak.to_dict()
    _checks_passed.append(bool(_leak.passed))
    if not _leak.passed:
        _violations.append(f"feature_leakage failed: {_leak.summary}")

if isinstance(_inp.get("parameter_values"), dict) and isinstance(_inp.get("provenance_specs"), list):
    class _AuditedCircuit(nn.Module):
        def __init__(self, pmap, bmap):
            super().__init__()
            def _get_parent_and_leaf(full_name):
                parts = str(full_name).split(".")
                parent = self
                for seg in parts[:-1]:
                    if not seg:
                        raise ValueError(f"invalid dotted tensor name {full_name!r}")
                    sub = parent._modules.get(seg)
                    if sub is None:
                        sub = nn.Module()
                        parent.add_module(seg, sub)
                    parent = sub
                leaf = parts[-1]
                if not leaf:
                    raise ValueError(f"invalid dotted tensor name {full_name!r}")
                return parent, leaf
            for pname, vals in pmap.items():
                _parent, _leaf = _get_parent_and_leaf(pname)
                _parent.register_parameter(_leaf, nn.Parameter(torch.tensor(vals, dtype=torch.float64)))
            for bname, vals in bmap.items():
                _parent, _leaf = _get_parent_and_leaf(bname)
                _parent.register_buffer(_leaf, torch.tensor(vals, dtype=torch.float64))

    _mod = _AuditedCircuit(
        _inp["parameter_values"],
        dict(_inp.get("buffer_values") or {}),
    )
    _specs = [
        ParameterProvenanceSpec(
            name=str(s["name"]),
            basis=str(s["basis"]),
            why=str(s["why"]),
            author=str(s["author"]),
            role=str(s.get("role", "authored_weight")),
            citation=s.get("citation"),
            derivation=s.get("derivation"),
            units=str(s.get("units", "dimensionless")),
            expected_bounds=(
                (float(s["expected_bounds"][0]), float(s["expected_bounds"][1]))
                if s.get("expected_bounds") is not None
                else None
            ),
            region=str(s.get("region", ":")),
            theorem_id=s.get("theorem_id"),
        )
        for s in _inp["provenance_specs"]
    ]
    _cov = audit_provenance_coverage(
        _mod,
        _specs,
        require_buffers=bool(_inp.get("require_buffers", False)),
        fail_on_incomplete=bool(_inp.get("fail_on_incomplete", False)),
    )
    _out["provenance_coverage"] = _cov.to_dict()
    _checks_passed.append(bool(_cov.passed))
    if not _cov.passed:
        _violations.append(f"provenance_coverage failed: {_cov.summary}")

if isinstance(_inp.get("compile_theorem"), dict):
    _ct = _inp["compile_theorem"]
    _cname = str(_ct["certifier"])
    _fn = getattr(_dm_thms, _cname, None)
    if not callable(_fn):
        raise ValueError(f"Unknown Demotic theorem certifier {_cname!r}")
    _cert = _fn(**dict(_ct.get("kwargs") or {}))
    _recipe = compile_theorem_to_arah_recipe(
        _cert,
        tensor_name=str(_ct["tensor_name"]),
        values=_ct["values"],
        why=str(_ct["why"]),
        author=str(_ct.get("author", "demotic.theorem_compiler")),
        dtype=str(_ct.get("dtype", "float64")),
        units=str(_ct.get("units", "dimensionless")),
    )
    _out["compiled_theorem_recipe"] = _recipe.to_dict()
    _checks_passed.append(True)

_out["passed"] = all(_checks_passed) if _checks_passed else True
_out["enforce_zero_teacher_standalone_audit"] = _enforce_zt
_out["violations"] = _violations
sanitize_json_value(_out)
"#;

const PY_PROVEN_CLAIM_BUNDLE: &str = r#"
from pathlib import Path
from demotic import theorems as _dm_thms
from demotic.agent.mcp_server import sanitize_json_value
from demotic.agent.toolbox import AgentToolbox
from demotic.core.pose import Pose
from demotic.interop import oracles as dm_oracles
from demotic.interop.arch import ProteinArchBlock, ProteinArchSpec
from demotic.interop.bundle import export_proven_claim_bundle, verify_proven_claim_bundle
from demotic.interop.donors import CANONICAL_DONOR_CATALOG, DonorProvenanceRecord
from demotic.interop.recipes import compile_theorem_to_arah_recipe

if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()

def _resolve_pose_ref(ref):
    if isinstance(ref, Pose):
        return ref
    s = str(ref)
    try:
        return _dm_tb.workspace.get(s)
    except KeyError:
        p = Path(s)
        if p.is_file():
            return Pose.from_file(p, allow_chain_breaks=True)
        raise

_mode = str(_inp["mode"]).strip().lower()
if _mode == "verify":
    _ver = verify_proven_claim_bundle(str(_inp["resolved_bundle_dir"]))
    _out = sanitize_json_value(_ver.to_dict())
    _out["mode"] = "verify"
elif _mode == "export":
    _oracle_bundles = []
    for _ospec in (_inp.get("oracles") or []):
        _oid = str(_ospec["oracle_id"])
        _ocfg = dict(_ospec.get("config") or {})
        _pose = None
        if _ospec.get("pose_id"):
            _pose = _dm_tb.workspace.get(str(_ospec["pose_id"]))
        elif _ospec.get("pose_path"):
            _pose = Pose.from_file(str(_ospec["pose_path"]), allow_chain_breaks=True)
        _cids = _ospec.get("candidate_pose_ids")
        if isinstance(_cids, dict):
            _ocfg["candidates"] = {str(k): _resolve_pose_ref(v) for k, v in _cids.items()}
        elif isinstance(_cids, list):
            _ocfg["candidates"] = {str(v): _resolve_pose_ref(v) for v in _cids}
        elif isinstance(_ocfg.get("candidates"), dict):
            _existing_cands = {}
            for _ck, _cv in _ocfg["candidates"].items():
                if isinstance(_cv, str):
                    try:
                        _existing_cands[str(_ck)] = _resolve_pose_ref(_cv)
                    except KeyError:
                        _existing_cands[str(_ck)] = _cv
                else:
                    _existing_cands[str(_ck)] = _cv
            _ocfg["candidates"] = _existing_cands
        _ob = dm_oracles.run_domain_oracle(
            _oid,
            pose=_pose,
            config=_ocfg,
            sealed_holdout=bool(_ospec.get("sealed_holdout", False)),
            seed=int(_ospec.get("seed", 42)),
            budget_limit=int(_ospec["budget_limit"]) if _ospec.get("budget_limit") is not None else None,
        )
        _oracle_bundles.append(_ob)

    _thm_certs = []
    for _cspec in (_inp.get("theorem_certifiers") or []):
        _cname = str(_cspec["certifier"])
        _fn = getattr(_dm_thms, _cname, None)
        if not callable(_fn):
            raise ValueError(f"Unknown Demotic certifier {_cname!r}")
        _thm_certs.append(_fn(**dict(_cspec.get("kwargs") or {})))

    _thm_recipes = []
    for _rspec in (_inp.get("theorem_recipes") or []):
        _cname = str(_rspec["certifier"])
        _fn = getattr(_dm_thms, _cname, None)
        if not callable(_fn):
            raise ValueError(f"Unknown Demotic certifier {_cname!r}")
        _cert = _fn(**dict(_rspec.get("kwargs") or {}))
        _thm_recipes.append(
            compile_theorem_to_arah_recipe(
                _cert,
                tensor_name=str(_rspec["tensor_name"]),
                values=_rspec["values"],
                why=str(_rspec["why"]),
                author=str(_rspec.get("author", "demotic.theorem_compiler")),
                dtype=str(_rspec.get("dtype", "float64")),
                units=str(_rspec.get("units", "dimensionless")),
            )
        )

    _donors = []
    for _did in (_inp.get("donor_ids") or []):
        _dk = str(_did)
        if _dk not in CANONICAL_DONOR_CATALOG:
            raise ValueError(f"Unknown canonical donor {_dk!r}; available: {sorted(CANONICAL_DONOR_CATALOG)}")
        _donors.append(CANONICAL_DONOR_CATALOG[_dk])
    for _dd in (_inp.get("donors") or []):
        _donors.append(
            DonorProvenanceRecord(
                donor_id=str(_dd["donor_id"]),
                origin_class=str(_dd["origin_class"]),
                version=str(_dd.get("version", "1.0.0")),
                license=str(_dd.get("license", "unspecified")),
                total_params=int(_dd["total_params"]),
                active_params=int(_dd["active_params"]),
                train_only_params=int(_dd.get("train_only_params", 0)),
                external_teacher_params=int(_dd.get("external_teacher_params", 0)),
                artifact_sha256=_dd.get("artifact_sha256"),
                modalities=tuple(_dd.get("modalities") or ("protein",)),
                requires_msa_for_high_accuracy=bool(_dd.get("requires_msa_for_high_accuracy", False)),
                single_sequence_caveat=_dd.get("single_sequence_caveat"),
                known_failure_modes=tuple(_dd.get("known_failure_modes") or ()),
            )
        )

    _arch_spec = None
    if isinstance(_inp.get("arch_spec"), dict):
        _as = _inp["arch_spec"]
        _blocks = tuple(
            ProteinArchBlock(
                block_id=str(b["block_id"]),
                kind=str(b["kind"]),
                origin_class=str(b["origin_class"]),
                n_params=int(b["n_params"]),
                inputs=tuple(b.get("inputs") or ()),
                outputs=tuple(b.get("outputs") or ()),
                train_only=bool(b.get("train_only", False)),
                external_teacher=bool(b.get("external_teacher", False)),
                config=dict(b.get("config") or {}),
            )
            for b in _as["blocks"]
        )
        _arch_spec = ProteinArchSpec(
            arch_name=str(_as["arch_name"]),
            version=str(_as.get("version", "1.0.0")),
            blocks=_blocks,
            modalities=tuple(_as.get("modalities") or ("protein",)),
            notes=str(_as.get("notes", "")),
        )

    _rep = export_proven_claim_bundle(
        str(_inp["resolved_bundle_dir"]),
        bundle_id=str(_inp["bundle_id"]),
        oracle_bundles=_oracle_bundles,
        theorem_certificates=_thm_certs,
        theorem_recipes=_thm_recipes,
        donors=_donors,
        arch_spec=_arch_spec,
        benchmark_config=_inp.get("benchmark_config"),
    )
    _out = sanitize_json_value(_rep.to_dict())
    _out["mode"] = "export"
    if bool(_inp.get("auto_verify", True)):
        _ver = verify_proven_claim_bundle(str(_inp["resolved_bundle_dir"]))
        _out["verification"] = sanitize_json_value(_ver.to_dict())
        _out["verified"] = bool(_ver.verified)
else:
    raise ValueError(f"Unsupported mode {_mode!r}; expected 'export' or 'verify'")
_out
"#;

pub struct SynergyPlugin;

#[async_trait]
impl Plugin for SynergyPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "synergy".into(),
            name: "Arah + Demotic Taped Synergy Bridge".into(),
            version: "0.15.0".into(),
            description: "Cross-venv taped pipeline linking Demotic v0.15.0 (14 SHA-256 oracles, 56 Lean-4 proofs, Proven-Claim Substrate) -> TapeStore -> TapeGraphIR verification -> sealed Arah v1.2.0 Verifier ReportGuard claims & offline-verifiable arah-pce-v1 bundles.".into(),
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
            description: "Cross-venv glued verification chain from Demotic v0.15.0 oracle receipts to sealed Arah v1.2.0 ReportGuard claims.".into(),
        }]
    }

    async fn mount(&self, ctx: &KernelContext, config: &Config) -> Result<()> {
        let core = ctx.require::<CoreServices>("core.services", true)?;
        let arah = ctx.require::<ArahServiceHandle>("arah.service", true)?;
        let demotic = ctx.require::<DemoticServiceHandle>("demotic.service", true)?;
        let pipe = Arc::clone(&core.pipeline);

        let auto_bridge = config.synergy.auto_bridge_oracle_claims;
        let enforce_zero_teacher = config.synergy.enforce_zero_teacher_standalone_audit;
        let wrap_kinematics_inf_only = config.synergy.wrap_kinematics_as_inference_only;
        let arch_donor_audited = Arc::new(AtomicBool::new(false));

        // Wire config.synergy.* TTSR guardrails
        if let Ok(mut ttsr) = core.ttsr.write() {
            if enforce_zero_teacher {
                let _ = ttsr.register_rule(TtsrRuleSpec {
                    id: "synergy.zero_teacher_standalone_audit".into(),
                    pattern: r"(?i)(external_teacher\s*=\s*True|\bteacher_model\b|\bstudent_distill|distill(?:ation|ed)?\s+from\s+(?:esm|boltz|chai|protenix|teacher)|\bteacher_logits\b|\bfrozen_teacher\b)".into(),
                    reminder: "Synergy zero-teacher standalone audit: external teacher or student-distillation dependency detected. Account for active_inference_params vs external_teacher_params and run `synergy_audit_architecture_and_donors` before making standalone or matched-capacity claims.".into(),
                    severity: TtsrSeverity::Warn,
                    max_triggers_per_session: 4,
                    owner_plugin: "synergy".into(),
                });
            }
            if wrap_kinematics_inf_only {
                let _ = ttsr.register_rule(TtsrRuleSpec {
                    id: "synergy.kinematics_inference_only".into(),
                    pattern: r"(?i)((?:BackboneKinematicsProjector|project_backbone_kinematics|project_pose_backbone)[\s\S]{0,160}(?:optimizer|AdamW?|SGD|backward\s*\(|requires_grad\s*=\s*True|\.train\s*\()|(?:optimizer|AdamW?|SGD|requires_grad\s*=\s*True)[\s\S]{0,160}(?:BackboneKinematicsProjector|project_backbone_kinematics|project_pose_backbone))".into(),
                    reminder: "Synergy kinematics discipline: `BackboneKinematicsProjector` / `project_backbone_kinematics` is a zero-parameter inference-only geometric circuit. Never wrap it inside a trainable optimizer loop or set `requires_grad=True`; keep it under `eval()` / `torch.no_grad()`.".into(),
                    severity: TtsrSeverity::Warn,
                    max_triggers_per_session: 4,
                    owner_plugin: "synergy".into(),
                });
            }
        }

        // 1. synergy_bridge_oracle_to_arah (upgraded for all 14 oracles + auto_bridge_oracle_claims metadata)
        {
            let arah_h = Arc::clone(&arah);
            let dm_h = Arc::clone(&demotic);
            let tape = Arc::clone(&core.tape);
            let audited = Arc::clone(&arch_donor_audited);
            pipe.register_tool(
                ToolSpec {
                    name: "synergy_bridge_oracle_to_arah".into(),
                    description: "Run any of Demotic v0.15.0's 14 deterministic SHA-256 oracles (with optional pose_id/pose_path/candidate_pose_ids/sealed_holdout/seed) in demotic venv, drop onto TapeStore, verify cross-chain TapeGraphIR, and seal inside Arah Verifier OS process via ReportGuard.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "oracle_id": { "type": "string" },
                            "config": { "type": "object" },
                            "pose_id": { "type": "string" },
                            "pose_path": { "type": "string" },
                            "candidate_pose_ids": {},
                            "sealed_holdout": { "type": "boolean" },
                            "seed": { "type": "integer" },
                            "budget_limit": { "type": "integer" },
                            "claim_id": { "type": "string" },
                            "statement": { "type": "string" },
                            "field_path": { "type": "string" },
                            "cited_weights": { "type": "array", "items": { "type": "string" } }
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
                    let audited = Arc::clone(&audited);
                    Box::pin(async move {
                        let oracle_id = args
                            .get("oracle_id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("missing 'oracle_id'".into()))?;
                        let claim_id = match args.get("claim_id").and_then(Value::as_str) {
                            Some(cid) => cid.to_string(),
                            None if auto_bridge => format!("auto_bridge_{oracle_id}"),
                            None => return Err(ArahError::Runtime("missing 'claim_id'".into())),
                        };
                        let statement = match args.get("statement").and_then(Value::as_str) {
                            Some(stmt) => stmt.to_string(),
                            None if auto_bridge => {
                                format!("Auto-bridged Demotic oracle '{oracle_id}' verified")
                            }
                            None => return Err(ArahError::Runtime("missing 'statement'".into())),
                        };
                        let field_path = args
                            .get("field_path")
                            .and_then(Value::as_str)
                            .unwrap_or("verdict");
                        let cfg_val = args.get("config").cloned().unwrap_or_else(|| json!({}));

                        // Step 1: Execute live Demotic deterministic oracle in Demotic venv!
                        let mut oracle_req = json!({
                            "oracle_id": oracle_id,
                            "config": cfg_val,
                            "claim_id": claim_id,
                            "statement": statement,
                            "field_path": field_path,
                            "sealed_holdout": args.get("sealed_holdout").and_then(Value::as_bool).unwrap_or(false),
                            "seed": args.get("seed").and_then(Value::as_i64).unwrap_or(42),
                        });
                        if let Some(obj) = oracle_req.as_object_mut() {
                            for key in [
                                "pose_id",
                                "pose_path",
                                "candidate_pose_ids",
                                "budget_limit",
                                "cited_weights",
                            ] {
                                if let Some(val) = args.get(key)
                                    && !val.is_null()
                                {
                                    obj.insert(key.into(), val.clone());
                                }
                            }
                        }
                        let dm_code = build_demotic_oracle_python(&oracle_req, true, None)?;
                        let dm_res = dm_h.worker.exec(&dm_code, 90.0).await?;
                        if !dm_res.ok {
                            return Err(format_demotic_worker_error(
                                &dm_h.python_executable,
                                "synergy_bridge_oracle_to_arah",
                                dm_res.traceback.as_deref(),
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
                            "import json\n_b = json.loads({bridge_json:?})\n_prefix = \"Synergy Verified Claim\"\n{PY_ARAH_SEAL_BRIDGE}"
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

                        if arah_res.value["verified"].as_bool() == Some(true) {
                            arah_h.sealed_report_rendered.store(true, Ordering::SeqCst);
                        }

                        let claim_bridge_metadata = build_claim_bridge_metadata(
                            auto_bridge,
                            oracle_id,
                            &claim_id,
                            field_path,
                            &dm_res.value,
                            &bridge_payload,
                        );
                        let mut combined = json!({
                            "ok": true,
                            "oracle_id": oracle_id,
                            "demotic_pid": demotic_pid,
                            "arah_author_pid": author_pid,
                            "arah_verifier_pid": verifier_pid,
                            "distinct_three_processes": demotic_pid != 0
                                && author_pid != 0
                                && verifier_pid != 0
                                && demotic_pid != verifier_pid
                                && author_pid != verifier_pid
                                && demotic_pid != author_pid,
                            "sealed_holdout": dm_res.value["sealed_holdout"],
                            "input_digest": dm_res.value["input_digest"],
                            "config_digest": dm_res.value["config_digest"],
                            "certificates": dm_res.value["certificates"],
                            "warnings": dm_res.value["warnings"],
                            "tape_uid": tape_uid,
                            "tape_uri": format!("tape://{tape_uid}"),
                            "tape_receipt": tape_receipt,
                            "arah_sealed": arah_res.value,
                            "claim_bridge_metadata": claim_bridge_metadata,
                        });
                        if enforce_zero_teacher && !audited.load(Ordering::SeqCst) {
                            combined["zero_teacher_audit_advisory"] = json!(
                                "Zero-teacher standalone audit not yet recorded in this session; run `synergy_audit_architecture_and_donors` before making standalone or matched-capacity claims."
                            );
                        }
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
                    description: "Run combined Arah donor-vendoring + Demotic v0.15.0 20-symbol hand-rolled-metric workspace integrity audit.".into(),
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
                        let root =
                            resolve_audit_root(&ws, args.get("root").and_then(Value::as_str))?;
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

        // 3. synergy_proof_carrying_run (End-to-End Proof-Carrying Scientific Execution with all 14 oracles + v1.2.0/v0.15.0 stages!)
        {
            let arah_h = Arc::clone(&arah);
            let dm_h = Arc::clone(&demotic);
            let tape = Arc::clone(&core.tape);
            let ws = core.workspace.clone();
            let audited = Arc::clone(&arch_donor_audited);
            pipe.register_tool(
                ToolSpec {
                    name: "synergy_proof_carrying_run".into(),
                    description: "Execute an end-to-end Proof-Carrying Scientific Execution (arah-pce-v1): any of Demotic v0.15.0's 14 SHA-256 oracles + optional Demotic theorem certifier + Arah protocol compliance certificate + Arah anytime-valid EProcess + native Lean 4 formal proof + optional v1.2.0 Arah kernel readiness & experiment plan + optional v0.15.0 Demotic parity guard, manuscript claim audit & proven-claim bundle export + Arah sealed ReportGuard, hash-chained & offline-verifiable.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "oracle_id": { "type": "string" },
                            "oracle_config": { "type": "object" },
                            "config": { "type": "object" },
                            "pose_id": { "type": "string" },
                            "pose_path": { "type": "string" },
                            "candidate_pose_ids": {},
                            "sealed_holdout": { "type": "boolean" },
                            "seed": { "type": "integer" },
                            "budget_limit": { "type": "integer" },
                            "claim_id": { "type": "string" },
                            "statement": { "type": "string" },
                            "field_path": { "type": "string" },
                            "cited_weights": { "type": "array", "items": { "type": "string" } },
                            "demotic_certifier": { "type": "string" },
                            "demotic_certifier_kwargs": { "type": "object" },
                            "protocol_steps": { "type": "array" },
                            "sequential_observations": { "type": "array", "items": { "type": "number" } },
                            "lean_source": { "type": "string" },
                            "theorem_name": { "type": "string" },
                            "kernel_readiness_args": { "type": "object" },
                            "experiment_plan_args": { "type": "object" },
                            "preregistered_args": { "type": "object" },
                            "manuscript_claim_audit_text": { "type": "string" },
                            "manuscript_claim_audit_artifacts": { "type": "object" },
                            "manuscript_explicit_claims": { "type": "object" },
                            "manuscript_rel_tol": { "type": "number" },
                            "manuscript_abs_tol": { "type": "number" },
                            "export_demotic_bundle_dir": { "type": "string" },
                            "export_demotic_donor_ids": { "type": "array", "items": { "type": "string" } },
                            "export_demotic_arch_spec": { "type": "object" }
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
                    let audited = Arc::clone(&audited);
                    Box::pin(async move {
                        let oracle_id = args
                            .get("oracle_id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ArahError::Runtime("missing 'oracle_id'".into()))?;
                        let claim_id = match args.get("claim_id").and_then(Value::as_str) {
                            Some(cid) => cid.to_string(),
                            None if auto_bridge => format!("auto_pce_{oracle_id}"),
                            None => return Err(ArahError::Runtime("missing 'claim_id'".into())),
                        };
                        let statement = match args.get("statement").and_then(Value::as_str) {
                            Some(stmt) => stmt.to_string(),
                            None if auto_bridge => {
                                format!("Auto-bridged PCE Demotic oracle '{oracle_id}' verified")
                            }
                            None => return Err(ArahError::Runtime("missing 'statement'".into())),
                        };
                        let field_path = args
                            .get("field_path")
                            .and_then(Value::as_str)
                            .unwrap_or("verdict");
                        let oracle_cfg = args
                            .get("oracle_config")
                            .or_else(|| args.get("config"))
                            .cloned()
                            .unwrap_or_else(|| json!({}));

                        let bundle_id = format!("pce_{}", Uuid::new_v4().simple());
                        let wants_demotic_bundle = args
                            .get("export_demotic_bundle_dir")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());

                        // Stage 1: Demotic SHA-256 oracle inside demotic venv OS PID
                        let mut oracle_req = json!({
                            "oracle_id": oracle_id,
                            "config": oracle_cfg,
                            "claim_id": claim_id,
                            "statement": statement,
                            "field_path": field_path,
                            "sealed_holdout": args.get("sealed_holdout").and_then(Value::as_bool).unwrap_or(false),
                            "seed": args.get("seed").and_then(Value::as_i64).unwrap_or(42),
                        });
                        if let Some(obj) = oracle_req.as_object_mut() {
                            for key in [
                                "pose_id",
                                "pose_path",
                                "candidate_pose_ids",
                                "budget_limit",
                                "cited_weights",
                            ] {
                                if let Some(val) = args.get(key)
                                    && !val.is_null()
                                {
                                    obj.insert(key.into(), val.clone());
                                }
                            }
                        }
                        let cache_key = wants_demotic_bundle.then_some(bundle_id.as_str());
                        let dm_code = build_demotic_oracle_python(&oracle_req, true, cache_key)?;
                        let dm_res = dm_h.worker.exec(&dm_code, 90.0).await?;
                        if !dm_res.ok {
                            return Err(format_demotic_worker_error(
                                &dm_h.python_executable,
                                "synergy_proof_carrying_run",
                                dm_res.traceback.as_deref(),
                            ));
                        }
                        let demotic_pid = dm_res.worker_pid;
                        let bridge_payload = dm_res.value["bridge_payload"].clone();
                        let oracle_passed = dm_res.value["passed"].as_bool().unwrap_or(false);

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
                                    description: "Arah OS-isolated Verifier + Lean 4 + ReportGuard"
                                        .into(),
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
                            all_distinct: demotic_pid != 0
                                && author_pid != 0
                                && verifier_pid != 0
                                && demotic_pid != verifier_pid
                                && author_pid != verifier_pid
                                && demotic_pid != author_pid,
                        };

                        let mut builder = ProofBundleBuilder::new(
                            &bundle_id,
                            &claim_id,
                            &statement,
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
                            Some(oracle_uid),
                            &oracle_cfg,
                            &dm_res.value,
                            oracle_passed,
                            format!(
                                "Demotic oracle '{oracle_id}' verdict={}",
                                dm_res.value["verdict"]
                            ),
                        )?;

                        // Stage 2 (Optional): Demotic formal theorem certifier
                        let mut extra_stages_ok = true;
                        if let Some(cert_name) =
                            args.get("demotic_certifier").and_then(Value::as_str)
                        {
                            validate_certifier_name(cert_name)?;
                            let ckwargs = args
                                .get("demotic_certifier_kwargs")
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            let cin = serde_json::to_string(&json!({
                                "certifier": cert_name,
                                "kwargs": ckwargs,
                                "cache_key": cache_key,
                            }))?;
                            let ccode = format!(
                                r#"
import json
from demotic import theorems as _dm_thms
from demotic.agent.mcp_server import sanitize_json_value
_inp = json.loads({cin:?})
_fn = getattr(_dm_thms, str(_inp["certifier"]))
_c = _fn(**dict(_inp.get("kwargs") or {{}}))
if _inp.get("cache_key"):
    if "_dm_pce_certs" not in globals():
        _dm_pce_certs = {{}}
    _ckey = str(_inp["cache_key"])
    _dm_pce_certs.pop(_ckey, None)
    _dm_pce_certs[_ckey] = _c
    while len(_dm_pce_certs) > 16:
        _dm_pce_certs.pop(next(iter(_dm_pce_certs)))
sanitize_json_value(_c.to_dict() if hasattr(_c, "to_dict") else {{"passed": bool(getattr(_c, "passed", True)), "summary": repr(_c)}})
"#
                            );
                            let cres = dm_h.worker.exec(&ccode, 60.0).await?;
                            if !cres.ok {
                                return Err(format_demotic_worker_error(
                                    &dm_h.python_executable,
                                    "demotic_certifier",
                                    cres.traceback.as_deref(),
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
                                .unwrap_or_else(|| {
                                    cres.value
                                        .get("verdict")
                                        .and_then(Value::as_str)
                                        .is_none_or(|v| v != "failed" && v != "violated")
                                });
                            extra_stages_ok &= cert_ok;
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
                            "import json\n_steps_raw = json.loads({pin:?})\n{PY_ARAH_PROTOCOL}"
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
                        let proto_passed = pres.value["passed"].as_bool().unwrap_or(false);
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
import math
from arah.eval.sequential import EProcess
_obs = [float(x) for x in json.loads({obs_json:?})]
_ep = EProcess(method="grapa", alpha=0.05, mu0=0.0, low=-1.0, high=1.0)
for _x in _obs:
    _ep.update(_x)
_r = _ep.result()
_ev = float(_r.e_value)
_mev = float(_r.max_e_value)
_lev = float(_r.log_e_value)
{{
    "n_obs": int(_r.n_obs),
    "e_value": (_ev if math.isfinite(_ev) else None),
    "e_value_overflow": (not math.isfinite(_ev)),
    "max_e_value": (_mev if math.isfinite(_mev) else None),
    "log_e_value": (_lev if math.isfinite(_lev) else None),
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
                            let seq_rejected = sres
                                .value
                                .get("rejected")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let seq_log_e = sres.value.get("log_e_value").and_then(Value::as_f64);
                            seq_passed = seq_rejected || seq_log_e.is_some_and(|le| le >= 0.0);
                            builder.append_link(
                                ProofStage::ArahSequential,
                                "arah_verifier",
                                verifier_pid,
                                None,
                                &json!(obs),
                                &sres.value,
                                seq_passed,
                                format!(
                                    "Anytime-valid EProcess e_value={} log_e_value={} rejected={seq_rejected}",
                                    sres.value["e_value"], sres.value["log_e_value"]
                                ),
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
                                format!(
                                    "Lean 4 toolchain={} axioms={:?}",
                                    lr.toolchain, lr.axioms
                                ),
                            )?;
                        }

                        // Optional v1.2.0 Stage: ArahKernelReadiness
                        if let Some(kr_args) =
                            args.get("kernel_readiness_args").filter(|v| v.is_object())
                        {
                            let kr_in = serde_json::to_string(kr_args)?;
                            let kr_code = format!(
                                "import json\n_inp = json.loads({kr_in:?})\n{PY_ARAH_KERNEL_READINESS}"
                            );
                            let kr_res = arah_h
                                .sandbox
                                .exec_verifier_sanitized(&kr_code, 60.0)
                                .await?;
                            if !kr_res.ok {
                                return Err(ArahError::Runtime(
                                    kr_res.traceback.unwrap_or_else(|| {
                                        "Arah kernel readiness check failed".into()
                                    }),
                                ));
                            }
                            let kr_uid = store_stage_receipt(
                                &tape,
                                "arah_kernel_readiness",
                                "arah.verifier",
                                "ArchKernelReadinessReport",
                                &kr_res.value,
                            )?;
                            let kr_ok = kr_res
                                .value
                                .get("ready_for_deployment")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            extra_stages_ok &= kr_ok;
                            builder.append_link(
                                ProofStage::ArahKernelReadiness,
                                "arah_verifier",
                                verifier_pid,
                                Some(kr_uid),
                                kr_args,
                                &kr_res.value,
                                kr_ok,
                                format!(
                                    "Arah kernel readiness ready={kr_ok} violations={}",
                                    kr_res.value["total_violations"]
                                ),
                            )?;
                        }

                        // Optional v1.2.0 Stage: ArahExperimentPlan
                        if let Some(ep_args) =
                            args.get("experiment_plan_args").filter(|v| v.is_object())
                        {
                            let ep_in = serde_json::to_string(ep_args)?;
                            let cache_dir_str = arah_h.prediction_cache_dir.display().to_string();
                            let ep_code = format!(
                                "import json\n_inp = json.loads({ep_in:?})\n_cache_dir = {cache_dir_str:?}\n{PY_ARAH_EXPERIMENT_PLAN}"
                            );
                            let ep_res = arah_h
                                .sandbox
                                .exec_verifier_sanitized(&ep_code, 60.0)
                                .await?;
                            if !ep_res.ok {
                                return Err(ArahError::Runtime(
                                    ep_res.traceback.unwrap_or_else(|| {
                                        "Arah experiment plan stage failed".into()
                                    }),
                                ));
                            }
                            if crate::arah_plugin::experiment_plan_approves_compute(&ep_res.value) {
                                arah_h
                                    .experiment_plan_consulted
                                    .store(true, Ordering::SeqCst);
                            }
                            let ep_uid = store_stage_receipt(
                                &tape,
                                "arah_experiment_plan",
                                "arah.verifier",
                                "ExperimentPlanReport",
                                &ep_res.value,
                            )?;
                            let ep_ok = ep_res
                                .value
                                .get("passed")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            extra_stages_ok &= ep_ok;
                            builder.append_link(
                                ProofStage::ArahExperimentPlan,
                                "arah_verifier",
                                verifier_pid,
                                Some(ep_uid),
                                ep_args,
                                &ep_res.value,
                                ep_ok,
                                format!(
                                    "Arah experiment plan verdict={}",
                                    ep_res.value["selected_verdict"]
                                ),
                            )?;
                        }

                        // Optional v0.15.0 Stage: DemoticParityGuard
                        if let Some(pr_args) =
                            args.get("preregistered_args").filter(|v| v.is_object())
                        {
                            let pr_in = serde_json::to_string(pr_args)?;
                            let pr_code = format!(
                                "import json\n_inp = json.loads({pr_in:?})\n{PY_DEMOTIC_PCE_PREREGISTERED}"
                            );
                            let pr_res = dm_h.worker.exec(&pr_code, 60.0).await?;
                            if !pr_res.ok {
                                return Err(format_demotic_worker_error(
                                    &dm_h.python_executable,
                                    "preregistered_args",
                                    pr_res.traceback.as_deref(),
                                ));
                            }
                            let pr_uid = store_stage_receipt(
                                &tape,
                                "demotic_parity_guard",
                                "demotic.oracle",
                                "DemoticParityGuardReport",
                                &pr_res.value,
                            )?;
                            let pr_ok = pr_res
                                .value
                                .get("passed")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            extra_stages_ok &= pr_ok;
                            builder.append_link(
                                ProofStage::DemoticParityGuard,
                                "demotic",
                                pr_res.worker_pid,
                                Some(pr_uid),
                                pr_args,
                                &pr_res.value,
                                pr_ok,
                                format!(
                                    "Demotic pre-registered parity guard passed={pr_ok} mode={}",
                                    pr_res.value["mode"]
                                ),
                            )?;
                        }

                        // Optional v0.15.0 Stage: DemoticClaimAudit
                        let claim_text_opt = args
                            .get("manuscript_claim_audit_text")
                            .and_then(Value::as_str);
                        let explicit_claims_opt = args
                            .get("manuscript_explicit_claims")
                            .filter(|v| v.is_object());
                        if claim_text_opt.is_some() || explicit_claims_opt.is_some() {
                            let mut merged_artifacts = serde_json::Map::new();
                            merged_artifacts.insert(
                                oracle_id.to_string(),
                                bridge_payload
                                    .get("artifact_payload")
                                    .cloned()
                                    .unwrap_or_else(|| dm_res.value.clone()),
                            );
                            if let Some(extra_arts) = args
                                .get("manuscript_claim_audit_artifacts")
                                .and_then(Value::as_object)
                            {
                                for (k, v) in extra_arts {
                                    merged_artifacts.insert(k.clone(), v.clone());
                                }
                            }
                            let ca_input = json!({
                                "report_text": claim_text_opt.map_or(Value::Null, Value::from),
                                "explicit_claims": explicit_claims_opt.cloned().unwrap_or(Value::Null),
                                "artifacts": Value::Object(merged_artifacts),
                                "rel_tol": args.get("manuscript_rel_tol").and_then(Value::as_f64).unwrap_or(0.01),
                                "abs_tol": args.get("manuscript_abs_tol").and_then(Value::as_f64).unwrap_or(0.001),
                            });
                            let ca_in = serde_json::to_string(&ca_input)?;
                            let ca_code = format!(
                                "import json\n_inp = json.loads({ca_in:?})\n{PY_DEMOTIC_PCE_CLAIM_AUDIT}"
                            );
                            let ca_res = dm_h.worker.exec(&ca_code, 60.0).await?;
                            if !ca_res.ok {
                                return Err(format_demotic_worker_error(
                                    &dm_h.python_executable,
                                    "manuscript_claim_audit",
                                    ca_res.traceback.as_deref(),
                                ));
                            }
                            let ca_uid = store_stage_receipt(
                                &tape,
                                "demotic_claim_audit",
                                "demotic.oracle",
                                "ManuscriptClaimAuditReport",
                                &ca_res.value,
                            )?;
                            let ca_ok = ca_res
                                .value
                                .get("passed")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            extra_stages_ok &= ca_ok;
                            builder.append_link(
                                ProofStage::DemoticClaimAudit,
                                "demotic",
                                ca_res.worker_pid,
                                Some(ca_uid),
                                &ca_input,
                                &ca_res.value,
                                ca_ok,
                                format!(
                                    "Demotic manuscript claim audit verified={}/{}",
                                    ca_res.value["n_verified"], ca_res.value["n_claims_checked"]
                                ),
                            )?;
                        }

                        // Optional v0.15.0 Stage: DemoticProvenClaimBundle
                        if let Some(raw_export_dir) = args
                            .get("export_demotic_bundle_dir")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            let resolved_dir = resolve_workspace_output_path(&ws, raw_export_dir)?;
                            let exp_input = json!({
                                "bundle_id": bundle_id,
                                "output_dir": resolved_dir.display().to_string(),
                                "donor_ids": args.get("export_demotic_donor_ids").cloned().unwrap_or_else(|| json!([])),
                                "arch_spec": args.get("export_demotic_arch_spec").cloned().unwrap_or(Value::Null),
                            });
                            let exp_in = serde_json::to_string(&exp_input)?;
                            let exp_code = format!(
                                "import json\n_inp = json.loads({exp_in:?})\n{PY_DEMOTIC_PCE_EXPORT_BUNDLE}"
                            );
                            let exp_res = dm_h.worker.exec(&exp_code, 60.0).await?;
                            if !exp_res.ok {
                                return Err(format_demotic_worker_error(
                                    &dm_h.python_executable,
                                    "export_demotic_bundle_dir",
                                    exp_res.traceback.as_deref(),
                                ));
                            }
                            let exp_uid = store_stage_receipt(
                                &tape,
                                "demotic_proven_claim_bundle",
                                "demotic.oracle",
                                "DemoticProvenClaimBundleReport",
                                &exp_res.value,
                            )?;
                            let exp_ok = exp_res
                                .value
                                .get("passed")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            extra_stages_ok &= exp_ok;
                            builder.append_link(
                                ProofStage::DemoticProvenClaimBundle,
                                "demotic",
                                exp_res.worker_pid,
                                Some(exp_uid),
                                &exp_input,
                                &exp_res.value,
                                exp_ok,
                                format!(
                                    "Demotic proven-claim bundle exported & verified={exp_ok} dir={}",
                                    resolved_dir.display()
                                ),
                            )?;
                        }

                        // Stage 6: Arah Verifier Sealed ReportGuard (ONLY if all upstream stages passed!)
                        let upstream_ok = tape_receipt.passed
                            && oracle_passed
                            && proto_passed
                            && seq_passed
                            && lean_ok
                            && extra_stages_ok;
                        let rendered_report = if upstream_ok {
                            let bridge_json = serde_json::to_string(&bridge_payload)?;
                            let rcode = format!(
                                "import json\n_b = json.loads({bridge_json:?})\n_prefix = \"Proof-Carrying Verified Claim\"\n{PY_ARAH_SEAL_BRIDGE}"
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
                            let report_verified = rres.value["verified"].as_bool().unwrap_or(false);
                            if report_verified {
                                arah_h.sealed_report_rendered.store(true, Ordering::SeqCst);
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
                                report_verified,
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

                        let claim_bridge_metadata = build_claim_bridge_metadata(
                            auto_bridge,
                            oracle_id,
                            &claim_id,
                            field_path,
                            &dm_res.value,
                            &bridge_payload,
                        );
                        let mut out = json!({
                            "bundle_id": bundle.bundle_id,
                            "bundle_path": bundle_path.display().to_string(),
                            "bundle_vfs_uri": format!("arah://bundle/{}", bundle.bundle_id),
                            "tape_uri": format!("tape://{bundle_tape_uid}"),
                            "offline_audit": audit,
                            "claim_bridge_metadata": claim_bridge_metadata,
                            "bundle": bundle,
                        });
                        if enforce_zero_teacher && !audited.load(Ordering::SeqCst) {
                            out["zero_teacher_audit_advisory"] = json!(
                                "Zero-teacher standalone audit not yet recorded in this session; run `synergy_audit_architecture_and_donors` to verify standalone parameter accounting."
                            );
                        }
                        Ok(out)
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

        // 5. synergy_audit_architecture_and_donors (Proven-Claim Substrate: arch specs, donors, leakage, provenance coverage, theorem recipes)
        {
            let arah_h = Arc::clone(&arah);
            let dm_h = Arc::clone(&demotic);
            let tape = Arc::clone(&core.tape);
            let audited = Arc::clone(&arch_donor_audited);
            pipe.register_tool(
                ToolSpec {
                    name: "synergy_audit_architecture_and_donors".into(),
                    description: "Audit protein architecture specs & matched-capacity accounting (`ProteinArchSpec`, `compare_arch_specs`), canonical donor catalog & sequence leakage (`CANONICAL_DONOR_CATALOG`, `audit_feature_leakage`), 100% parameter provenance coverage (`audit_provenance_coverage`), and Lean-4 theorem-to-Arah recipe compilation (`compile_theorem_to_arah_recipe`).".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "include_donor_catalog": { "type": "boolean" },
                            "arch_spec": { "type": "object" },
                            "baseline_arch": { "type": "object" },
                            "candidate_arch": { "type": "object" },
                            "capacity_tolerance_pct": { "type": "number" },
                            "retrieved_sequences": { "type": "object" },
                            "holdout_sequences": { "type": "object" },
                            "max_allowed_identity": { "type": "number" },
                            "kmer_size": { "type": "integer" },
                            "parameter_values": { "type": "object" },
                            "buffer_values": { "type": "object" },
                            "provenance_specs": { "type": "array", "items": { "type": "object" } },
                            "require_buffers": { "type": "boolean" },
                            "fail_on_incomplete": { "type": "boolean" },
                            "compile_theorem": {
                                "type": "object",
                                "properties": {
                                    "certifier": { "type": "string" },
                                    "kwargs": { "type": "object" },
                                    "tensor_name": { "type": "string" },
                                    "values": {},
                                    "why": { "type": "string" },
                                    "author": { "type": "string" },
                                    "dtype": { "type": "string", "enum": ["float64", "float32"] },
                                    "units": { "type": "string" }
                                },
                                "required": ["certifier", "tensor_name", "values", "why"]
                            }
                        }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "synergy".into(),
                },
                Arc::new(move |args| {
                    let arah_h = Arc::clone(&arah_h);
                    let dm_h = Arc::clone(&dm_h);
                    let tape = Arc::clone(&tape);
                    let audited = Arc::clone(&audited);
                    Box::pin(async move {
                        if let Some(cname) = args
                            .get("compile_theorem")
                            .and_then(|ct| ct.get("certifier"))
                            .and_then(Value::as_str)
                        {
                            validate_certifier_name(cname)?;
                        }
                        let mut enriched = args.clone();
                        if let Some(obj) = enriched.as_object_mut() {
                            obj.insert(
                                "_enforce_zero_teacher".into(),
                                json!(enforce_zero_teacher),
                            );
                        }
                        let payload = serde_json::to_string(&enriched)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_AUDIT_ARCH_AND_DONORS}"
                        );
                        let res = dm_h.worker.exec(&code, 90.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &dm_h.python_executable,
                                "synergy_audit_architecture_and_donors",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        if out.get("passed").and_then(Value::as_bool) == Some(true) {
                            audited.store(true, Ordering::SeqCst);
                        }
                        drop_tape_receipt(
                            &tape,
                            "synergy_audit_architecture_and_donors",
                            "synergy.glued",
                            "SynergyArchDonorAudit",
                            &mut out,
                        )?;
                        let _ = arah_h.append_journal("synergy_arch_donor_audit", &out);
                        Ok(out)
                    })
                }),
            )?;
        }

        // 6. synergy_proven_claim_bundle (Proven-Claim Substrate: export & verify Demotic proven-claim bundles)
        {
            let arah_h = Arc::clone(&arah);
            let dm_h = Arc::clone(&demotic);
            let tape = Arc::clone(&core.tape);
            let ws = core.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "synergy_proven_claim_bundle".into(),
                    description: "Export or independently verify a self-contained SHA-256-sealed Demotic Proven-Claim Bundle (`export_proven_claim_bundle` / `verify_proven_claim_bundle`) joining oracles, Lean-4 theorem certificates, compiled Arah recipes, canonical donors, and architecture specs.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "mode": { "type": "string", "enum": ["export", "verify"] },
                            "output_dir": { "type": "string" },
                            "bundle_dir": { "type": "string" },
                            "bundle_id": { "type": "string" },
                            "oracles": { "type": "array", "items": { "type": "object" } },
                            "theorem_certifiers": { "type": "array", "items": { "type": "object" } },
                            "theorem_recipes": { "type": "array", "items": { "type": "object" } },
                            "donor_ids": { "type": "array", "items": { "type": "string" } },
                            "donors": { "type": "array", "items": { "type": "object" } },
                            "arch_spec": { "type": "object" },
                            "benchmark_config": { "type": "object" },
                            "auto_verify": { "type": "boolean" }
                        }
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
                        let mode = args
                            .get("mode")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| {
                                if args.get("bundle_dir").is_some()
                                    && args.get("oracles").is_none()
                                    && args.get("bundle_id").is_none()
                                {
                                    "verify".to_string()
                                } else {
                                    "export".to_string()
                                }
                            });
                        if let Some(certs) = args.get("theorem_certifiers").and_then(Value::as_array)
                        {
                            for item in certs {
                                if let Some(cname) = item.get("certifier").and_then(Value::as_str) {
                                    validate_certifier_name(cname)?;
                                }
                            }
                        }
                        if let Some(recipes) = args.get("theorem_recipes").and_then(Value::as_array)
                        {
                            for item in recipes {
                                if let Some(cname) = item.get("certifier").and_then(Value::as_str) {
                                    validate_certifier_name(cname)?;
                                }
                            }
                        }

                        let bundle_id = args
                            .get("bundle_id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("dm_pcb_{}", Uuid::new_v4().simple()));
                        let default_dir = format!(".arah-agent/demotic_claim_bundles/{bundle_id}");
                        let raw_dir = args
                            .get("bundle_dir")
                            .or_else(|| args.get("output_dir"))
                            .and_then(Value::as_str)
                            .unwrap_or(&default_dir);
                        let resolved_dir = resolve_workspace_output_path(&ws, raw_dir)?;

                        let mut enriched = args.clone();
                        if let Some(obj) = enriched.as_object_mut() {
                            obj.insert("mode".into(), json!(mode));
                            obj.insert("bundle_id".into(), json!(bundle_id));
                            obj.insert(
                                "resolved_bundle_dir".into(),
                                json!(resolved_dir.display().to_string()),
                            );
                        }
                        let payload = serde_json::to_string(&enriched)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_PROVEN_CLAIM_BUNDLE}"
                        );
                        let res = dm_h.worker.exec(&code, 120.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &dm_h.python_executable,
                                "synergy_proven_claim_bundle",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        drop_tape_receipt(
                            &tape,
                            "synergy_proven_claim_bundle",
                            "synergy.glued",
                            "DemoticProvenClaimBundle",
                            &mut out,
                        )?;
                        let _ = arah_h.append_journal("synergy_proven_claim_bundle", &out);
                        Ok(out)
                    })
                }),
            )?;
        }

        ctx.provide("synergy.bridge", Arc::new(true))?;

        let pipe_clean = Arc::clone(&core.pipeline);
        let ttsr_clean = Arc::clone(&core.ttsr);
        ctx.on_dispose(Arc::new(move || {
            let pipe_clean = Arc::clone(&pipe_clean);
            let ttsr_clean = Arc::clone(&ttsr_clean);
            Box::pin(async move {
                pipe_clean.unregister_owner("synergy");
                if let Ok(mut t) = ttsr_clean.write() {
                    t.unregister_owner("synergy");
                }
                Ok(())
            })
        }))?;
        Ok(())
    }
}

fn build_claim_bridge_metadata(
    auto_bridge: bool,
    oracle_id: &str,
    claim_id: &str,
    field_path: &str,
    oracle_val: &Value,
    bridge_payload: &Value,
) -> Value {
    if !auto_bridge {
        return json!({ "auto_bridge_oracle_claims": false });
    }
    json!({
        "auto_bridge_oracle_claims": true,
        "schema_version": bridge_payload.get("schema_version").cloned().unwrap_or(Value::Null),
        "arah_pinned_commit": bridge_payload.get("arah_pinned_commit").cloned().unwrap_or(Value::Null),
        "oracle_id": oracle_id,
        "claim_id": claim_id,
        "field_path": field_path,
        "artifact_digest": oracle_val.get("artifact_digest").cloned().unwrap_or(Value::Null),
        "config_digest": oracle_val.get("config_digest").cloned().unwrap_or(Value::Null),
        "input_digest": oracle_val.get("input_digest").cloned().unwrap_or(Value::Null),
        "sealed_holdout": oracle_val.get("sealed_holdout").cloned().unwrap_or(Value::Bool(false)),
    })
}

fn store_stage_receipt(
    tape: &RwLock<TapeStore>,
    producer: &str,
    chain: &str,
    value_type: &str,
    value: &Value,
) -> Result<String> {
    let mut store = tape
        .write()
        .map_err(|_| ArahError::Tape("tape lock poisoned".into()))?;
    let entry = store.put_value(None, producer, chain, value_type, value.clone(), true)?;
    store.drop_slot(&entry.uid)?;
    Ok(entry.uid)
}
