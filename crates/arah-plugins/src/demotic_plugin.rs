//! `DemoticPlugin` (`id = "demotic"`): specialized bridge for `../demotic` / `../openrose` v0.15.0:
//! - Persistent `demotic` venv worker (`../demotic/.venv` or `../openrose/.venv`) with shared `_dm_tb`
//!   `AgentWorkspace` across tools and `demotic://` VFS reads
//! - 98-tool 8-category `AgentToolbox` router (`tb.mcp_tools()`, `tb.call(name, args_dict)`)
//! - 14 deterministic SHA-256 domain oracles (`dm_oracles.run_domain_oracle(...)` +
//!   `to_arah_artifact_claim_payload(...)`) stored directly onto `TapeStore`
//! - 56 formal Lean-4 proofs (54 `certify_*` theorem certifiers)
//! - Flagship v0.15.0 tools: OpenBox autopilot brief, capability manifest + warmup, CellGemma
//!   virtual-cell co-design, orthogonal multi-model reranker, pre-registered condition-parity
//!   evaluator, manuscript claim auditor, cryptographic publication figure minter/verifier, and
//!   MLIP/multimodal physics suite
//! - Monotonic `demotic.preflight_gate`, publication-figure & scientific-hygiene TTSR rules, and
//!   expanded 20-symbol anti-duplication scanner (`demotic_adoption_audit`)

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use uuid::Uuid;

use arah_config::Config;
use arah_core::{GuardVerdict, ToolSpec, TtsrRuleSpec, TtsrSeverity};
use arah_kernel::{KernelContext, Plugin};
use arah_runtime::{WorkerKernel, default_python_executable, detect_sibling_venv_python};
use arah_tape::{
    ChainSpec, NodeSpec, TapeExecutor, TapeGraphIR, TapeNodeRunner, TapeSlot, TapeStore,
};
use arah_types::{ArahError, ChainDeclaration, DeterminismClass, PluginManifest, Result, Variance};

use crate::arah_plugin::{resolve_audit_root, walk_py_files};
use crate::core_builtins::CoreServices;

const EXPENSIVE_DEMOTIC_TOOLS: &[&str] = &[
    "dock_pose",
    "relax_pose",
    "run_md_stability",
    "steer_pose",
    "repair_pose",
    "refine_structure_portfolio",
    "rerank_multimodel_candidates",
    "alanine_scan",
    "inverse_fold",
    "make_decoys",
    "score_interface_ensemble",
    "score_mlip",
    "mutate_pose",
];

const PREFLIGHT_DEMOTIC_TOOLS: &[&str] = &[
    "openbox_autopilot_brief",
    "guided_triage",
    "proof_carrying_audit",
    "plan_design_campaign",
    "discover_epitopes",
    "audit_design_spec",
    "check_glycan_shield",
    "check_epitope_reachability",
    "check_site_clearance",
    "evaluate_preregistered_comparison",
    "diagnose_scaling_and_msa",
    "codesign_virtual_cell_to_structure",
    "analyze_clinical_pk_window",
];

const HANDROLLED_DEMOTIC_METRICS_PATTERN: &str = concat!(
    r"def\s+(",
    "compute_ipsae_metrics|compute_packstat|compute_connolly_sc|check_glycan_shield|make_decoys|",
    "evaluate_ligand_posebusters|symmetry_corrected_ligand_rmsd|reweight_boltzmann_ensemble|",
    "screen_hla_immunogenicity|analyze_clinical_pk_window|evaluate_bindcraft_filters|",
    "analyze_electrostatics|analyze_spatial_tme|rerank_multimodel_candidates|",
    "audit_condition_parity|audit_manuscript_claims|codesign_virtual_cell_to_structure|",
    "evaluate_perturbation_benchmark|project_pose_backbone|refine_structure_portfolio",
    r")\b",
);

const PY_LIST_TOOLS: &str = r#"
from demotic.agent.toolbox import AgentToolbox
if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()
_tools = _dm_tb.mcp_tools()
_names = [t["name"] for t in _tools]
_CATEGORY_MAP = {
    "workspace_and_io": (
        "load_pose", "list_poses", "inspect_pose", "save_pose", "drop_pose",
        "save_workspace", "load_workspace", "reconcile_chain_numbering", "get_capability_manifest",
    ),
    "preflight_and_planning": (
        "openbox_autopilot_brief", "guided_triage", "proof_carrying_audit", "plan_design_campaign",
        "discover_epitopes", "audit_design_spec", "repair_design_spec", "check_glycan_shield",
        "check_epitope_reachability", "check_site_clearance", "discover_predictors",
        "diagnose_scaling_and_msa", "plan_funnel", "plan_next_action", "plan_confirmation_subset",
    ),
    "scoring_and_physics": (
        "score_pose", "diagnose_pose", "explain_diff", "analyze_interface", "analyze_ligand",
        "analyze_antibody", "analyze_stability", "analyze_solvation", "analyze_ph_switch",
        "analyze_electrostatics", "analyze_conformational_ensemble", "score_interface_ensemble",
        "score_mlip", "evaluate_ligand_posebusters", "evaluate_nucleic_acid",
        "evaluate_bindcraft_filters",
    ),
    "refinement_and_generation": (
        "repair_pose", "mutate_pose", "relax_pose", "dock_pose", "steer_pose",
        "run_md_stability", "alanine_scan", "inverse_fold", "make_decoys",
        "project_backbone_kinematics", "refine_structure_portfolio",
    ),
    "developability_and_translational": (
        "developability", "check_specificity", "aggregation_propensity", "self_similarity_screen",
        "screen_hla_immunogenicity", "analyze_clinical_pk_window", "analyze_epitope_usage",
        "probe_interface_counterfactuals", "reweight_boltzmann_ensemble",
    ),
    "virtual_cell_and_tme": (
        "predict_virtual_cell_shift", "codesign_virtual_cell_to_structure",
        "evaluate_perturbation_benchmark", "analyze_spatial_tme",
    ),
    "campaign_and_selection": (
        "campaign_rank", "shortlist_diverse", "select_hit_portfolio",
        "rerank_multimodel_candidates", "check_ranking_fragility", "screen_and_confirm",
        "dbtl_advise", "accept_improvement", "recommend_campaign_action",
        "attribute_cohort_failures", "preview_experimental_import",
        "build_candidate_evidence_report", "export_campaign_dossier",
        "optimize_draw_schedule", "route_to_assay", "check_bench_power",
    ),
    "certification_and_publication": (
        "run_domain_oracle", "certify_descriptor", "certify_fwer_draws",
        "certify_selectivity_barrier", "certify_goodhart_and_shift",
        "certify_anytime_sequential", "certify_epistasis_and_resistance",
        "certify_generator_vs_selector", "certify_frontier_barrier",
        "certify_biophysics_barrier", "certify_metrology_barrier",
        "analyze_icc_variance", "evaluate_preregistered_comparison",
        "audit_manuscript_claims", "mint_publication_figure", "verify_minted_figure",
        "run_reference_validation", "verify_reproduction_package",
    ),
}
_TOOL_TO_CAT = {tool_n: cat for cat, members in _CATEGORY_MAP.items() for tool_n in members}
_categories = {cat: [] for cat in _CATEGORY_MAP}
for _n in _names:
    _cat = _TOOL_TO_CAT.get(_n)
    if _cat is None:
        _cat = "certification_and_publication" if _n.startswith(("certify_", "audit_", "verify_")) else "scoring_and_physics"
    _categories[_cat].append(_n)
{
    "count": len(_names),
    "tool_names": _names,
    "categories": _categories,
    "phases": _categories,
}
"#;

const PY_DEMOTIC_CALL: &str = r#"
from demotic.agent.mcp_server import sanitize_json_value
from demotic.agent.toolbox import AgentToolbox
if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()
_resp = _dm_tb.call(_inp["tool_name"], dict(_inp.get("arguments") or {}))
_out = sanitize_json_value(_resp.to_dict())
_out["tool_name"] = _inp["tool_name"]
_out
"#;

const PY_RUN_ORACLE_BODY: &str = r#"
from pathlib import Path
from demotic.agent.mcp_server import sanitize_json_value
from demotic.agent.toolbox import AgentToolbox
from demotic.core.pose import Pose
from demotic.interop import oracles as dm_oracles

if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()

def _dm_resolve_pose_ref(ref):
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

_oid = str(_inp["oracle_id"])
_cfg = dict(_inp.get("config") or {})
_pose = None
if _inp.get("pose_id"):
    _pose = _dm_tb.workspace.get(str(_inp["pose_id"]))
elif _inp.get("pose_path"):
    _pose = Pose.from_file(str(_inp["pose_path"]), allow_chain_breaks=True)

_cand_ids = _inp.get("candidate_pose_ids")
if _cand_ids:
    if isinstance(_cand_ids, dict):
        _resolved = {str(k): _dm_resolve_pose_ref(v) for k, v in _cand_ids.items()}
    elif isinstance(_cand_ids, list):
        _resolved = {str(v): _dm_resolve_pose_ref(v) for v in _cand_ids}
    else:
        raise ValueError("candidate_pose_ids must be an object mapping labels to pose_ids/paths or a list of pose_ids")
    _cfg["candidates"] = _resolved
elif isinstance(_cfg.get("candidates"), dict):
    _existing_cands = {}
    for _ck, _cv in _cfg["candidates"].items():
        if isinstance(_cv, str):
            try:
                _existing_cands[str(_ck)] = _dm_resolve_pose_ref(_cv)
            except KeyError:
                _existing_cands[str(_ck)] = _cv
        else:
            _existing_cands[str(_ck)] = _cv
    _cfg["candidates"] = _existing_cands

_sealed = bool(_inp.get("sealed_holdout", False))
_seed = int(_inp.get("seed", 42))
_budget_limit = int(_inp["budget_limit"]) if _inp.get("budget_limit") is not None else None

_bundle = dm_oracles.run_domain_oracle(
    _oid,
    pose=_pose,
    config=_cfg,
    sealed_holdout=_sealed,
    seed=_seed,
    budget_limit=_budget_limit,
)

if _inp.get("_cache_bundle_key"):
    if "_dm_pce_oracles" not in globals():
        _dm_pce_oracles = {}
    _ckey = str(_inp["_cache_bundle_key"])
    _dm_pce_oracles.pop(_ckey, None)
    _dm_pce_oracles[_ckey] = _bundle
    while len(_dm_pce_oracles) > 16:
        _dm_pce_oracles.pop(next(iter(_dm_pce_oracles)))

_out = sanitize_json_value({
    "oracle_id": _oid,
    "passed": bool(_bundle.passed),
    "verdict": str(_bundle.verdict),
    "artifact_digest": str(_bundle.artifact_digest),
    "input_digest": str(_bundle.input_digest),
    "config_digest": str(_bundle.config_digest),
    "sealed_holdout": bool(_bundle.sealed_holdout),
    "deterministic_seed": int(_bundle.deterministic_seed),
    "budget_used": int(_bundle.budget_used),
    "budget_limit": _bundle.budget_limit,
    "metrics": dict(_bundle.metrics),
    "certificates": list(_bundle.certificates),
    "warnings": list(_bundle.warnings),
    "controls_present": list(_bundle.controls_present),
    "required_controls": list(_bundle.required_controls),
    "summary": str(getattr(_bundle, "summary", "")),
    "available_oracles": sorted(dm_oracles.ORACLE_REGISTRY.keys()),
})

if _inp.get("claim_id"):
    _bridge = sanitize_json_value(
        _bundle.to_arah_artifact_claim_payload(
            claim_id=str(_inp["claim_id"]),
            statement=str(_inp.get("statement") or _inp.get("claim_statement") or f"Demotic oracle {_oid} verified"),
            field_path=str(_inp.get("field_path") or _inp.get("claim_field_path") or "verdict"),
            cited_weights=tuple(_inp.get("cited_weights") or ()),
        )
    )
    if _inp.get("_include_bridge_key"):
        _out["bridge_payload"] = _bridge
    else:
        _out["arah_claim_payload"] = _bridge
_out
"#;

const PY_OPENBOX_BRIEF: &str = r#"
from demotic.agent.mcp_server import sanitize_json_value
from demotic.agent.toolbox import AgentToolbox
if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()

_pose_id = _inp.get("pose_id")
_early_out = None
if not _pose_id and _inp.get("pose_path"):
    _load_resp = _dm_tb.call(
        "load_pose",
        {"path": str(_inp["pose_path"])},
    )
    if not _load_resp.ok:
        _early_out = sanitize_json_value(_load_resp.to_dict())
        _early_out["tool_name"] = "load_pose"
    else:
        _pose_id = _load_resp.pose_id

if _early_out is not None:
    _out = _early_out
else:
    if not _pose_id:
        raise ValueError("demotic_openbox_brief requires 'pose_id' or 'pose_path'")
    _call_args = {"pose_id": str(_pose_id)}
    if _inp.get("interface") is not None:
        _call_args["interface"] = str(_inp["interface"])
    if _inp.get("preset") is not None:
        _call_args["preset"] = str(_inp["preset"])
    if _inp.get("ph") is not None:
        _call_args["ph"] = float(_inp["ph"])
    _resp = _dm_tb.call("openbox_autopilot_brief", _call_args)
    _out = sanitize_json_value(_resp.to_dict())
    _out["tool_name"] = "openbox_autopilot_brief"
_out
"#;

const PY_CAPABILITY_MANIFEST: &str = r#"
import demotic
from demotic.agent.mcp_server import sanitize_json_value
from demotic.agent.toolbox import AgentToolbox
if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()

_manifest = sanitize_json_value(
    _dm_tb.capability_manifest(include_tool_schemas=bool(_inp.get("include_tool_schemas", False)))
)
_out = {"manifest": _manifest}
if bool(_inp.get("run_warmup", False)):
    _out["warmup"] = sanitize_json_value(
        demotic.warmup_demotic(device=str(_inp.get("device", "auto")))
    )
_out
"#;

const PY_VIRTUAL_CELL_CODESIGN: &str = r#"
from demotic.agent.mcp_server import sanitize_json_value
from demotic.agent.toolbox import AgentToolbox
from demotic.design.cellgemma import (
    PerturbationSpec,
    discover_cellgemma_backend,
    encode_cell_sentence,
    screen_combinatorial_perturbations,
)

if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()

_mode = str(_inp.get("mode") or "codesign").strip().lower()
_params = dict(_inp.get("params") or {})
for _k, _v in _inp.items():
    if _k not in ("mode", "params") and _k not in _params:
        _params[_k] = _v

if _mode == "codesign":
    if not _params.get("pose_id") and _params.get("pose_path"):
        _lr = _dm_tb.call(
            "load_pose",
            {"path": str(_params["pose_path"])},
        )
        if not _lr.ok:
            raise RuntimeError(f"Failed to load pose_path: {_lr.error_message}")
        _params["pose_id"] = _lr.pose_id
    _allowed = {
        "target_gene", "tumor_expression_tpm", "healthy_vital_expression_tpm",
        "priming_name", "priming_class", "priming_smiles", "priming_target_genes",
        "priming_dose_uM", "pose_id", "interface", "binder_chain",
        "preferred_modality", "median_vessel_distance_um", "min_engageable_tpm",
    }
    _call_args = {k: v for k, v in _params.items() if k in _allowed and v is not None}
    _resp = _dm_tb.call("codesign_virtual_cell_to_structure", _call_args)
    _out = sanitize_json_value(_resp.to_dict())
    _out["mode"] = _mode
elif _mode == "predict_shift":
    _allowed = {
        "expression_tpm", "perturbation_name", "perturbation_class", "smiles",
        "target_genes", "edit_mode", "dose_uM", "duration_h", "cell_type",
        "tissue", "ppi_neighbors",
    }
    _call_args = {k: v for k, v in _params.items() if k in _allowed and v is not None}
    _resp = _dm_tb.call("predict_virtual_cell_shift", _call_args)
    _out = sanitize_json_value(_resp.to_dict())
    _out["mode"] = _mode
elif _mode == "benchmark":
    _allowed = {
        "observed_deltas", "predicted_deltas", "population_mean_delta",
        "donor_or_cellline_cluster_sizes", "top_k",
    }
    _call_args = {k: v for k, v in _params.items() if k in _allowed and v is not None}
    _resp = _dm_tb.call("evaluate_perturbation_benchmark", _call_args)
    _out = sanitize_json_value(_resp.to_dict())
    _out["mode"] = _mode
elif _mode == "screen_combinations":
    _tumor_cs = encode_cell_sentence(
        _params["tumor_expression_tpm"],
        cell_type=str(_params.get("tumor_cell_type", "solid_tumor")),
        tissue="tumor",
    )
    _healthy_map = {
        str(org): encode_cell_sentence(expr, cell_type=f"healthy_{org}", tissue=str(org))
        for org, expr in _params["healthy_vital_expression_tpm"].items()
    }
    _top_ppi = _params.get("ppi_neighbors")
    def _norm_ppi(raw):
        if not isinstance(raw, dict):
            return {}
        return {str(k): tuple(str(x) for x in (v or ())) for k, v in raw.items()}
    _specs = [
        PerturbationSpec(
            name=str(p["name"]),
            perturbation_class=str(p.get("perturbation_class", "small_molecule")),
            smiles=p.get("smiles"),
            target_genes=tuple(p.get("target_genes") or ()),
            edit_mode=str(p.get("edit_mode", "inhibition")),
            dose_uM=float(p["dose_uM"]) if p.get("dose_uM") is not None else None,
            duration_h=float(p.get("duration_h", 24.0)),
            ppi_neighbors=_norm_ppi(
                p.get("ppi_neighbors") if p.get("ppi_neighbors") is not None else _top_ppi
            ),
        )
        for p in (_params.get("candidate_perturbations") or [])
    ]
    _res = screen_combinatorial_perturbations(
        target_gene=str(_params["target_gene"]),
        tumor_cell=_tumor_cs,
        healthy_vital_cells=_healthy_map,
        candidate_perturbations=_specs,
        include_pairwise_combinations=bool(_params.get("include_pairwise_combinations", True)),
        preferred_modality=str(_params.get("preferred_modality", "miniprotein")),
        median_vessel_distance_um=float(_params.get("median_vessel_distance_um", 110.0)),
    )
    _out = sanitize_json_value({
        "ok": True,
        "mode": _mode,
        "target_gene": str(_params["target_gene"]),
        "n_candidates": len(_res),
        "candidates": [c.to_dict() for c in _res],
    })
elif _mode == "discover_backend":
    _info = (
        discover_cellgemma_backend(model_id=str(_params["model_id"]))
        if _params.get("model_id")
        else discover_cellgemma_backend()
    )
    _out = sanitize_json_value({
        "ok": True,
        "mode": _mode,
        "backend": _info,
    })
else:
    raise ValueError(
        f"Unsupported mode {_mode!r}; expected one of codesign, predict_shift, benchmark, screen_combinations, discover_backend"
    )
_out
"#;

const PY_RERANK_MULTIMODEL: &str = r#"
from pathlib import Path
import demotic
from demotic.agent.mcp_server import sanitize_json_value
from demotic.agent.toolbox import AgentToolbox
from demotic.core.pose import Pose

if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()

def _resolve_struct(val):
    if isinstance(val, Pose):
        return val
    s = str(val)
    try:
        return _dm_tb.workspace.get(s)
    except KeyError:
        p = Path(s)
        if p.is_file():
            return Pose.from_file(p, allow_chain_breaks=True)
        raise

_cands = {}
_raw_ids = _inp.get("candidate_pose_ids")
if isinstance(_raw_ids, dict):
    for _k, _v in _raw_ids.items():
        _cands[str(_k)] = _resolve_struct(_v)
elif isinstance(_raw_ids, list):
    for _v in _raw_ids:
        _cands[str(_v)] = _resolve_struct(_v)

for _field in ("candidates", "candidate_paths"):
    _m = _inp.get(_field)
    if isinstance(_m, dict):
        for _k, _v in _m.items():
            _cands[str(_k)] = _resolve_struct(_v)

if len(_cands) < 2:
    raise ValueError("demotic_rerank_multimodel requires at least 2 candidates via candidate_pose_ids, candidates, or candidate_paths")

_rep = demotic.rerank_multimodel_candidates(
    _cands,
    neural_confidences=_inp.get("neural_confidences"),
    source_models=_inp.get("source_models"),
    interface=_inp.get("interface"),
    physics_weight=float(_inp.get("physics_weight", 0.65)),
    use_openmm=bool(_inp.get("use_openmm", False)),
    max_bond_rmsd_A=float(_inp.get("max_bond_rmsd_A", 0.12)),
    min_l_chirality=float(_inp.get("min_l_chirality", 0.99)),
    max_severe_clashes=int(_inp.get("max_severe_clashes", 2)),
    max_rama_outlier_pct=float(_inp.get("max_rama_outlier_pct", 8.0)),
    device=str(_inp.get("device", "cpu")),
)
sanitize_json_value(_rep.to_dict())
"#;

const PY_PREREGISTERED_EVAL: &str = r#"
from demotic.agent.mcp_server import sanitize_json_value
from demotic.validation.preregistered_audit import (
    BenchmarkProtocolSpec,
    BenchmarkRunCondition,
    audit_condition_parity,
    evaluate_preregistered_comparison,
)

def _build_cond(d):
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

_mode = str(_inp.get("mode") or "full").strip().lower()
_req_c = _build_cond(_inp["required_condition"])
_base_c = _build_cond(_inp["baseline_condition"])
_cand_c = _build_cond(_inp["candidate_condition"])
_case_ids = tuple(str(c) for c in _inp["case_ids"])
_spec = BenchmarkProtocolSpec(
    panel_name=str(_inp.get("panel_name", "sealed_panel")),
    case_ids=_case_ids,
    required_condition=_req_c,
    alpha=float(_inp.get("alpha", 0.05)),
    min_meaningful_delta=float(_inp.get("min_meaningful_delta", 0.005)),
    prior_exposures=int(_inp.get("prior_exposures", 0)),
)

if _mode == "parity_only":
    _b_ids = tuple(str(c) for c in (_inp.get("baseline_case_ids") or list((_inp.get("baseline_scores") or {}).keys()) or _case_ids))
    _c_ids = tuple(str(c) for c in (_inp.get("candidate_case_ids") or list((_inp.get("candidate_scores") or {}).keys()) or _case_ids))
    _prep = audit_condition_parity(
        _spec,
        baseline_condition=_base_c,
        candidate_condition=_cand_c,
        baseline_case_ids=_b_ids,
        candidate_case_ids=_c_ids,
    )
    _out = sanitize_json_value(_prep.to_dict())
    _out["mode"] = "parity_only"
    _out["protocol_sha256"] = _spec.protocol_sha256
elif _mode == "full":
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
    _out["mode"] = "full"
else:
    raise ValueError(f"Unsupported mode {_mode!r}; expected 'full' or 'parity_only'")
_out
"#;

const PY_AUDIT_CLAIMS: &str = r#"
import demotic
from demotic.agent.mcp_server import sanitize_json_value

_artifacts = _inp.get("artifacts")
if _artifacts is None:
    _artifacts = _inp.get("artifact_paths") or {}
_explicit = _inp.get("explicit_claims")
if isinstance(_explicit, dict):
    _explicit = {str(k): float(v) for k, v in _explicit.items()}

_rep = demotic.audit_manuscript_claims(
    report_text=_inp.get("report_text"),
    explicit_claims=_explicit,
    artifacts=_artifacts,
    rel_tol=float(_inp.get("rel_tol", 0.01)),
    abs_tol=float(_inp.get("abs_tol", 0.001)),
)
sanitize_json_value(_rep.to_dict())
"#;

const PY_MINT_FIGURE: &str = r#"
import demotic
from demotic.agent.mcp_server import sanitize_json_value

_mode = str(_inp["mode"]).strip().lower()
if _mode == "mint":
    _claims = _inp.get("caption_claims")
    if isinstance(_claims, dict):
        _claims = {str(k): float(v) for k, v in _claims.items()}
    _rep = demotic.mint_publication_figure(
        data=dict(_inp["data"]),
        output_dir=str(_inp["resolved_output_dir"]),
        figure_id=str(_inp["figure_id"]),
        kind=str(_inp["kind"]),
        title=str(_inp["title"]),
        subtitle=str(_inp.get("subtitle", "Demotic Proof-Carrying Scientific Figure")),
        journal_style=str(_inp.get("journal_style", "nature_single")),
        caption_claims=_claims,
        claim_tolerance=float(_inp.get("claim_tolerance", 0.001)),
        source_artifact_path=_inp.get("resolved_source_artifact_path"),
    )
    _out = sanitize_json_value(_rep.to_dict())
    _out["mode"] = "mint"
elif _mode == "verify":
    _rep = demotic.verify_minted_figure(str(_inp["resolved_sidecar_path"]))
    _out = sanitize_json_value(_rep.to_dict())
    _out["mode"] = "verify"
else:
    raise ValueError(f"Unsupported mode {_mode!r}; expected 'mint' or 'verify'")
_out
"#;

const PY_MLIP_MULTIMODAL: &str = r#"
from pathlib import Path
import numpy as np
import demotic
from demotic.agent.mcp_server import sanitize_json_value
from demotic.agent.toolbox import AgentToolbox
from demotic.core.pose import Pose
from demotic.scoring.mlip import AnalyticalNonbondedBackend, _pose_to_atomic_arrays

if "_dm_tb" not in globals():
    _dm_tb = AgentToolbox()

_mode = str(_inp["mode"]).strip().lower()
_params = dict(_inp.get("params") or {})
for _k, _v in _inp.items():
    if _k not in ("mode", "params") and _k not in _params:
        _params[_k] = _v

def _get_pose(p_dict):
    if p_dict.get("pose_id"):
        return _dm_tb.workspace.get(str(p_dict["pose_id"]))
    if p_dict.get("pose_path"):
        return Pose.from_file(str(p_dict["pose_path"]), allow_chain_breaks=True)
    raise ValueError("This mode requires 'pose_id' or 'pose_path'")

if _mode == "discover_mlip":
    _out = sanitize_json_value({
        "mode": _mode,
        "backends": demotic.discover_mlip_backends(),
    })
elif _mode == "audit_forces":
    if _params.get("atomic_numbers") is not None and _params.get("coords_A") is not None:
        _zs = np.asarray(_params["atomic_numbers"], dtype=np.int64)
        _coords = np.asarray(_params["coords_A"], dtype=np.float64)
    else:
        _zs, _coords = _pose_to_atomic_arrays(_get_pose(_params))
    _backend = AnalyticalNonbondedBackend(
        cutoff_A=float(_params.get("cutoff_A", 9.0)),
        softcore_delta_A=float(_params.get("softcore_delta_A", 0.35)),
        device=str(_params.get("device", "cpu")),
    )
    _rep = demotic.audit_conservative_forces(
        _backend,
        _zs,
        _coords,
        total_charge=int(_params.get("total_charge", 0)),
        step_A=float(_params.get("step_A", 1e-4)),
        tolerance_kcal_mol_A=float(_params.get("tolerance_kcal_mol_A", 1e-2)),
        max_atoms_to_check=int(_params.get("max_atoms_to_check", 6)),
    )
    _out = sanitize_json_value(_rep.to_dict())
    _out["mode"] = _mode
elif _mode == "multifidelity":
    _rep = demotic.evaluate_multifidelity_mlip(
        [float(x) for x in _params["low_paired"]],
        [float(x) for x in _params["high_paired"]],
        cost_low=float(_params["cost_low"]),
        cost_high=float(_params["cost_high"]),
        low_all=[float(x) for x in _params["low_all"]] if _params.get("low_all") is not None else None,
        corr_treatment_surrogate=(
            float(_params["corr_treatment_surrogate"])
            if _params.get("corr_treatment_surrogate") is not None
            else None
        ),
    )
    _out = sanitize_json_value(_rep.to_dict())
    _out["mode"] = _mode
elif _mode == "ion_coordination":
    _rep = demotic.evaluate_ion_coordination(
        np.asarray(_params["pred_ion_coord"], dtype=np.float64),
        np.asarray(_params["pred_donor_coords"], dtype=np.float64),
        np.asarray(_params["ref_ion_coord"], dtype=np.float64),
        np.asarray(_params["ref_donor_coords"], dtype=np.float64),
        coordination_cutoff_A=float(_params.get("coordination_cutoff_A", 3.0)),
    )
    _out = sanitize_json_value(_rep.to_dict())
    _out["mode"] = _mode
elif _mode == "clean_vs_contaminated":
    _rep = demotic.summarize_clean_vs_contaminated(
        list(_params["per_case_rows"]),
        list(_params["contaminated_case_ids"]),
        metric_key=str(_params.get("metric_key", "dockq")),
        cluster_sizes=(
            [int(x) for x in _params["cluster_sizes"]]
            if _params.get("cluster_sizes") is not None
            else None
        ),
        seed=int(_params.get("seed", 42)),
        n_boot=int(_params.get("n_boot", 1000)),
    )
    _out = sanitize_json_value(_rep)
    _out["mode"] = _mode
elif _mode == "electrostatics":
    _pose = _get_pose(_params)
    _rep = demotic.analyze_electrostatics(
        _pose,
        interface=_params.get("interface"),
        ph=float(_params.get("ph", 7.4)),
        ionic_strength_M=float(_params.get("ionic_strength_M", 0.15)),
        dielectric_eff=float(_params.get("dielectric_eff", 16.0)),
        cutoff_A=float(_params.get("cutoff_A", 14.0)),
        thole_damping_a=float(_params.get("thole_damping_a", 0.39)),
        polyelectrolyte_charge_spacing_A=(
            float(_params["polyelectrolyte_charge_spacing_A"])
            if _params.get("polyelectrolyte_charge_spacing_A") is not None
            else None
        ),
        top_k=int(_params.get("top_k", 8)),
    )
    _out = sanitize_json_value(_rep.to_dict())
    _out["mode"] = _mode
elif _mode == "spatial_tme":
    _rep = demotic.analyze_spatial_tme(
        _params["cell_coords_um"],
        list(_params["cell_types"]),
        modality=str(_params.get("modality", "miniprotein")),
        immune_labels=tuple(_params.get("immune_labels", ("t_cell", "nk_cell", "macrophage", "immune"))),
        tumor_label=str(_params.get("tumor_label", "tumor")),
        vessel_label=str(_params.get("vessel_label", "vessel")),
        infiltration_radius_um=float(_params.get("infiltration_radius_um", 35.0)),
        internalization_rate_per_s=float(_params.get("internalization_rate_per_s", 1e-4)),
        antigen_density_nM=float(_params.get("antigen_density_nM", 100.0)),
        plasma_conc_nM=float(_params.get("plasma_conc_nM", 50.0)),
        oral_fa=float(_params["oral_fa"]) if _params.get("oral_fa") is not None else None,
        oral_fg=float(_params["oral_fg"]) if _params.get("oral_fg") is not None else None,
        hepatic_eh=float(_params["hepatic_eh"]) if _params.get("hepatic_eh") is not None else None,
    )
    _out = sanitize_json_value(_rep.to_dict())
    _out["mode"] = _mode
elif _mode == "conformational_ensemble":
    if _params.get("pose_ids"):
        _frames = [_dm_tb.workspace.get(str(pid)) for pid in _params["pose_ids"]]
    elif _params.get("pose_paths"):
        _frames = [Pose.from_file(Path(str(p)), allow_chain_breaks=True) for p in _params["pose_paths"]]
    elif _params.get("ca_frames"):
        _frames = _params["ca_frames"]
    else:
        raise ValueError("conformational_ensemble requires 'pose_ids', 'pose_paths', or 'ca_frames'")
    _rep = demotic.analyze_conformational_ensemble(
        _frames,
        energies_kcal_mol=_params.get("energies_kcal_mol"),
        log_proposal_densities=_params.get("log_proposal_densities"),
        temperature_K=float(_params.get("temperature_K", 300.0)),
        cluster_cutoff_A=float(_params.get("cluster_cutoff_A", 2.0)),
        constrained_indices_0based=_params.get("constrained_indices_0based"),
        max_constraint_rmsd_A=float(_params.get("max_constraint_rmsd_A", 1.0)),
        target_tv_eps=float(_params.get("target_tv_eps", 0.05)),
    )
    _out = sanitize_json_value(_rep.to_dict())
    _out["mode"] = _mode
else:
    raise ValueError(
        f"Unsupported mode {_mode!r}; expected one of discover_mlip, audit_forces, multifidelity, "
        "ion_coordination, clean_vs_contaminated, electrostatics, spatial_tme, conformational_ensemble"
    )
_out
"#;

/// Shared live Demotic worker handle exposed to `SynergyPlugin`.
pub struct DemoticServiceHandle {
    pub python_executable: PathBuf,
    pub worker: Arc<WorkerKernel>,
    pub preflight_completed: Arc<AtomicBool>,
    pub minted_figure_verified: Arc<AtomicBool>,
}

pub struct DemoticPlugin;

#[async_trait]
impl Plugin for DemoticPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "demotic".into(),
            name: "Demotic Bio-Design & Verification Harness".into(),
            version: "0.15.0".into(),
            description: "Persistent Demotic v0.15.0 AgentToolbox (98 tools, 8 categories), 14 deterministic SHA-256 oracles, 56 Lean-4 proofs (54 certify_* certifiers), OpenBox brief, CellGemma co-design, orthogonal reranker, pre-registered parity guard, minted publication figures, preflight GPU gate, and 20-symbol anti-duplication scanner.".into(),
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
                description:
                    "Demotic v0.15.0 8-category protein/binder/virtual-cell design toolbox chain."
                        .into(),
            },
            ChainDeclaration {
                chain_id: "demotic.oracle".into(),
                variance: Variance::Contravariant,
                determinism: DeterminismClass::Deterministic,
                description: "Deterministic SHA-256 Demotic v0.15.0 domain oracle (14 oracles) & 56 Lean-4 proof certification chain."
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

        let mut dm_env = BTreeMap::new();
        dm_env.insert("ARAH_ACTOR_ROLE".to_string(), "demotic".to_string());
        let worker = Arc::new(WorkerKernel::new(
            "demotic_private",
            &dm_py,
            &svc.workspace,
            dm_env,
        )?);
        let preflight_completed = Arc::new(AtomicBool::new(false));
        let minted_figure_verified = Arc::new(AtomicBool::new(false));
        let handle = Arc::new(DemoticServiceHandle {
            python_executable: dm_py,
            worker: Arc::clone(&worker),
            preflight_completed: Arc::clone(&preflight_completed),
            minted_figure_verified,
        });

        let pipe = Arc::clone(&svc.pipeline);

        // 1. demotic_list_tools (live AgentToolbox.mcp_tools() — 98 tools across 8 explicit categories)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_list_tools".into(),
                    description: "List all 98 Demotic v0.15.0 AgentToolbox tools routed into 8 explicit scientific categories.".into(),
                    parameters: json!({ "type": "object", "properties": {} }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |_| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let res = h.worker.exec(PY_LIST_TOOLS, 30.0).await?;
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

        // 2. demotic_call (lossless sanitize_json_value(_resp.to_dict()) + shared _dm_tb!)
        {
            let h = Arc::clone(&handle);
            let ws = svc.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_call".into(),
                    description: "Invoke any of Demotic v0.15.0's 98 AgentToolbox tools on the persistent AgentWorkspace, preserving full ToolResponse guardrails, pose_id, next_suggested_tools, and recovery_hint.".into(),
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
                    let ws = ws.clone();
                    Box::pin(async move {
                        let tool_name =
                            args.get("tool_name")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    ArahError::Runtime("demotic_call requires 'tool_name'".into())
                                })?;
                        let mut call_args =
                            args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                        sanitize_demotic_call_output_paths(&ws, tool_name, &mut call_args)?;
                        let payload = serde_json::to_string(&json!({
                            "tool_name": tool_name,
                            "arguments": call_args,
                        }))?;
                        let code =
                            format!("import json\n_inp = json.loads({payload:?})\n{PY_DEMOTIC_CALL}");
                        let res = h.worker.exec(&code, 60.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_call",
                                res.traceback.as_deref(),
                            ));
                        }
                        let resp_ok = res.value.get("ok").and_then(Value::as_bool) == Some(true);
                        if resp_ok && PREFLIGHT_DEMOTIC_TOOLS.contains(&tool_name) {
                            let preflight_ok = if tool_name == "evaluate_preregistered_comparison" {
                                res.value.pointer("/data/parity_ok").and_then(Value::as_bool)
                                    == Some(true)
                                    || res
                                        .value
                                        .pointer("/data/parity_report/parity_ok")
                                        .and_then(Value::as_bool)
                                        == Some(true)
                                    || res
                                        .value
                                        .pointer("/data/parity/parity_ok")
                                        .and_then(Value::as_bool)
                                        == Some(true)
                            } else {
                                true
                            };
                            if preflight_ok {
                                h.preflight_completed.store(true, Ordering::SeqCst);
                            }
                        }
                        if resp_ok
                            && tool_name == "verify_minted_figure"
                            && res
                                .value
                                .get("data")
                                .and_then(|d| d.get("verified"))
                                .and_then(Value::as_bool)
                                == Some(true)
                        {
                            h.minted_figure_verified.store(true, Ordering::SeqCst);
                        }
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // 3. demotic_run_oracle (all 14 SHA-256 domain oracles + pose_id/pose_path/candidate_pose_ids/sealed_holdout/seed/budget_limit + TapeStore drop)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_run_oracle".into(),
                    description: "Run any of Demotic v0.15.0's 14 deterministic SHA-256 domain oracles (including pose-based, orthogonal_selector, preregistered_comparison, manuscript_claim_audit, and virtual_cell_codesign), drop onto TapeStore, and optionally emit an Arah ArtifactClaim payload.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "oracle_id": { "type": "string" },
                            "config": { "type": "object" },
                            "pose_id": { "type": "string" },
                            "pose_path": { "type": "string" },
                            "candidate_pose_ids": {
                                "description": "Mapping of candidate_label -> pose_id/path (or list of pose_ids) resolved into config['candidates'] for orthogonal_selector."
                            },
                            "sealed_holdout": { "type": "boolean" },
                            "seed": { "type": "integer" },
                            "budget_limit": { "type": "integer" },
                            "claim_id": { "type": "string" },
                            "statement": { "type": "string" },
                            "field_path": { "type": "string" },
                            "cited_weights": { "type": "array", "items": { "type": "string" } }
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
                        let code = build_demotic_oracle_python(&args, false, None)?;
                        let res = h.worker.exec(&code, 90.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_run_oracle",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        drop_tape_receipt(
                            &tape,
                            "demotic_run_oracle",
                            "demotic.oracle",
                            "OracleEvidenceBundle",
                            &mut out,
                        )?;
                        Ok(out)
                    })
                }),
            )?;
        }

        // 4. demotic_adoption_audit (pure Rust 20-symbol hand-rolled metric detector)
        {
            let ws = svc.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_adoption_audit".into(),
                    description: "Scan workspace Python scripts for hand-rolled Demotic v0.15.0 biophysical, statistical, and virtual-cell metrics (20 certified functions) that duplicate certified Demotic tools.".into(),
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
                        let root =
                            resolve_audit_root(&ws, args.get("root").and_then(Value::as_str))?;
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

        // 5. demotic_list_theorems (exposes all 56 formal Lean-4 proofs in demotic.theorems.THEOREM_REGISTRY)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_list_theorems".into(),
                    description: "List Demotic v0.15.0's 56 formally proven Lean-4 theorems in THEOREM_REGISTRY (optionally filtered by domain).".into(),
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
from demotic.agent.mcp_server import sanitize_json_value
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
sanitize_json_value({{"count": len(_items), "theorems": _items}})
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
from demotic.agent.mcp_server import sanitize_json_value
from demotic.planning.voi import check_ranking_fragility

_inp = json.loads({args_json:?})
_rep = check_ranking_fragility(
    _inp["scores_by_condition"],
    top_k=int(_inp.get("top_k", 5)),
    higher_is_better=bool(_inp.get("higher_is_better", True)),
)
sanitize_json_value(_rep.to_dict() if hasattr(_rep, "to_dict") else {{
    "top_k": int(_rep.top_k),
    "mean_pairwise_kendall_tau": float(_rep.mean_pairwise_kendall_tau),
    "mean_top_k_jaccard": float(_rep.mean_top_k_jaccard),
    "most_disruptive_condition": _rep.most_disruptive_condition,
    "robust_core_candidates": list(_rep.robust_core_candidates),
    "fragile_candidates": list(_rep.fragile_candidates),
}})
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
from demotic.agent.mcp_server import sanitize_json_value
from demotic.predict.backends import discover_predictors
_raw = discover_predictors()
sanitize_json_value({
    k: {
        "name": v.name,
        "family": str(v.family),
        "available": bool(v.available),
        "supports_monomer": bool(v.supports_monomer),
        "supports_complex": bool(v.supports_complex),
        "detail": str(v.detail),
    }
    for k, v in _raw.items()
})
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

        // 8. demotic_batch_oracles (runs multiple of the 14 Demotic oracles via verified TapeExecutor wave parallelism)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            let ws = svc.workspace.clone();
            let executor = Arc::new(TapeExecutor::new(Arc::clone(&tape)));
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_batch_oracles".into(),
                    description: "Execute multiple Demotic v0.15.0 SHA-256 domain oracles (any of the 14 oracles, with optional pose_id/pose_path/candidate_pose_ids/sealed_holdout/seed/budget_limit) through a structurally verified wave-parallel TapeGraphIR and persist every receipt onto TapeStore.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "oracles": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "oracle_id": { "type": "string" },
                                        "config": { "type": "object" },
                                        "pose_id": { "type": "string" },
                                        "pose_path": { "type": "string" },
                                        "candidate_pose_ids": {},
                                        "sealed_holdout": { "type": "boolean" },
                                        "seed": { "type": "integer" },
                                        "budget_limit": { "type": "integer" }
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
                    let ws = ws.clone();
                    let executor = Arc::clone(&executor);
                    Box::pin(async move {
                        let items = args
                            .get("oracles")
                            .and_then(Value::as_array)
                            .ok_or_else(|| {
                                ArahError::Runtime(
                                    "demotic_batch_oracles requires array 'oracles'".into(),
                                )
                            })?;
                        if items.is_empty() {
                            return Err(ArahError::Runtime(
                                "demotic_batch_oracles requires at least one oracle".into(),
                            ));
                        }

                        let mutable_nonce = Uuid::new_v4().simple().to_string();
                        let mut nodes = Vec::new();
                        let mut slots = Vec::new();
                        let mut specs: BTreeMap<String, Value> = BTreeMap::new();
                        let mut salts: BTreeMap<String, Value> = BTreeMap::new();
                        let mut slot_ids_for_graph: Vec<String> = Vec::with_capacity(items.len());
                        for (idx, item) in items.iter().enumerate() {
                            let oid = item
                                .get("oracle_id")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    ArahError::Runtime("oracle entry missing 'oracle_id'".into())
                                })?;
                            let nid = format!("oracle_{idx}_{oid}");
                            let salt = compute_oracle_cache_salt(&ws, item, &mutable_nonce);
                            let spec_digest = arah_tape::arah_canonical_sha256(&salt)?;
                            let sid = format!("slot_{idx}_{oid}_{}", &spec_digest[..12]);
                            slot_ids_for_graph.push(sid.clone());
                            specs.insert(nid.clone(), item.clone());
                            salts.insert(nid.clone(), salt);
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

                        let batch_digest =
                            arah_tape::arah_canonical_sha256(&json!(slot_ids_for_graph))?;
                        let ir = TapeGraphIR {
                            graph_id: format!(
                                "demotic_batch_{}_{}",
                                nodes.len(),
                                &batch_digest[..12]
                            ),
                            chains: vec![ChainSpec {
                                chain_id: "demotic.oracle".into(),
                                variance: Variance::Contravariant,
                                determinism: DeterminismClass::Deterministic,
                                description: "Batch Demotic v0.15.0 SHA-256 oracles".into(),
                            }],
                            slots,
                            nodes,
                            grabs: vec![],
                            multi_grabs: vec![],
                            rewrites: vec![],
                        };

                        struct BatchOracleRunner {
                            h: Arc<DemoticServiceHandle>,
                            specs: BTreeMap<String, Value>,
                            salts: BTreeMap<String, Value>,
                        }
                        #[async_trait]
                        impl TapeNodeRunner for BatchOracleRunner {
                            async fn run_node(
                                &self,
                                node: &NodeSpec,
                                _grabbed: BTreeMap<String, Value>,
                            ) -> Result<BTreeMap<String, Value>> {
                                let spec = self.specs.get(&node.node_id).ok_or_else(|| {
                                    ArahError::Runtime(format!(
                                        "missing oracle spec for '{}'",
                                        node.node_id
                                    ))
                                })?;
                                let code = build_demotic_oracle_python(spec, false, None)?;
                                let res = self.h.worker.exec(&code, 90.0).await?;
                                if !res.ok {
                                    return Err(format_demotic_worker_error(
                                        &self.h.python_executable,
                                        "demotic_batch_oracles",
                                        res.traceback.as_deref(),
                                    ));
                                }
                                let mut out = BTreeMap::new();
                                for sid in &node.outputs {
                                    out.insert(sid.clone(), res.value.clone());
                                }
                                Ok(out)
                            }

                            fn node_cache_salt(&self, node: &NodeSpec) -> Option<Value> {
                                self.salts.get(&node.node_id).cloned()
                            }
                        }

                        let runner = Arc::new(BatchOracleRunner { h, specs, salts });
                        let report = executor.execute(&ir, runner, None).await?;
                        Ok(serde_json::to_value(report)?)
                    })
                }),
            )?;
        }

        // 9. demotic_certify_theorem (invokes ANY of Demotic v0.15.0's 54 live `certify_*` certifiers & drops onto TapeStore)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_certify_theorem".into(),
                    description: "Invoke any of Demotic v0.15.0's 54 formal Lean-4-backed `certify_*` theorem certifiers (spanning 56 proven theorems) and drop the certificate onto TapeStore.".into(),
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
                                ArahError::Runtime(
                                    "demotic_certify_theorem requires 'certifier'".into(),
                                )
                            })?;
                        validate_certifier_name(certifier)?;
                        let kwargs = args.get("kwargs").cloned().unwrap_or_else(|| json!({}));
                        let payload = serde_json::to_string(&json!({
                            "certifier": certifier,
                            "kwargs": kwargs,
                        }))?;
                        let code = format!(
                            r#"
import json
from demotic import theorems as _dm_thms
from demotic.agent.mcp_server import sanitize_json_value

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
sanitize_json_value(_out)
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
                        drop_tape_receipt(
                            &tape,
                            "demotic_certify_theorem",
                            "demotic.oracle",
                            "TheoremCertificate",
                            &mut out,
                        )?;
                        Ok(out)
                    })
                }),
            )?;
        }

        // 10. demotic_plan_next_action (live demotic.planning.voi.plan_next_action VoI/USD budget optimizer)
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
from demotic.agent.mcp_server import sanitize_json_value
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
sanitize_json_value(_rep.to_dict() if hasattr(_rep, "to_dict") else {{
    "current_best_candidate": str(_rep.current_best_candidate),
    "current_best_utility": float(_rep.current_best_utility),
    "remaining_budget_usd": float(_rep.remaining_budget_usd),
    "should_stop": bool(_rep.should_stop),
    "stop_reason": _rep.stop_reason,
    "recommended_action_id": getattr(_rep.recommended_action, "action_id", None) if _rep.recommended_action else None,
}})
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

        // 11. demotic_openbox_brief (v0.15.0 openbox_autopilot_brief — satisfies demotic.preflight_gate!)
        {
            let h = Arc::clone(&handle);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_openbox_brief".into(),
                    description: "Run Demotic v0.15.0's compact OpenBox autopilot brief (`openbox_autopilot_brief`) on a workspace pose_id or pose_path; satisfies `demotic.preflight_gate`.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "pose_id": { "type": "string" },
                            "pose_path": { "type": "string" },
                            "interface": { "type": "string" },
                            "preset": {
                                "type": "string",
                                "enum": [
                                    "miniprotein_default",
                                    "peptide_strict",
                                    "peptide_relaxed",
                                    "challenging_glycoprotein",
                                    "antibody_vhh"
                                ]
                            },
                            "ph": { "type": "number" },
                            "allow_chain_breaks": { "type": "boolean" }
                        }
                    }),
                    concurrency_safe: false,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    Box::pin(async move {
                        let payload = serde_json::to_string(&args)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_OPENBOX_BRIEF}"
                        );
                        let res = h.worker.exec(&code, 90.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_openbox_brief",
                                res.traceback.as_deref(),
                            ));
                        }
                        if res.value.get("ok").and_then(Value::as_bool) == Some(true) {
                            h.preflight_completed.store(true, Ordering::SeqCst);
                        }
                        Ok(res.value)
                    })
                }),
            )?;
        }

        // 12. demotic_capability_manifest (get_capability_manifest + optional warmup_demotic + lean_toolchain info)
        {
            let h = Arc::clone(&handle);
            let lean_toolchain = config.demotic.lean_toolchain.clone();
            let predictor_venvs = config.demotic.predictor_venvs.clone();
            let require_minted_figures = config.demotic.require_minted_figures;
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_capability_manifest".into(),
                    description: "Emit Demotic v0.15.0's SHA-256-fingerprinted capability manifest (98 tools, 14 SHA-256 oracles, 56 Lean-4 proofs, canonical donors), optional `warmup_demotic`, and configured Lean-4 toolchain metadata.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "include_tool_schemas": { "type": "boolean" },
                            "run_warmup": { "type": "boolean" },
                            "device": { "type": "string" }
                        }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let lean_tc = lean_toolchain.clone();
                    let pvenvs = predictor_venvs.clone();
                    Box::pin(async move {
                        let payload = serde_json::to_string(&args)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_CAPABILITY_MANIFEST}"
                        );
                        let res = h.worker.exec(&code, 60.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_capability_manifest",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        out["configured_lean_toolchain"] = json!(lean_tc);
                        out["configured_predictor_venvs"] = json!(pvenvs);
                        out["require_minted_figures"] = json!(require_minted_figures);
                        out["preflight_completed"] =
                            json!(h.preflight_completed.load(Ordering::SeqCst));
                        out["minted_figure_verified"] =
                            json!(h.minted_figure_verified.load(Ordering::SeqCst));
                        Ok(out)
                    })
                }),
            )?;
        }

        // 13. demotic_virtual_cell_codesign (modes: codesign | predict_shift | benchmark | screen_combinations | discover_backend; TapeStore drop)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_virtual_cell_codesign".into(),
                    description: "Run Demotic v0.15.0 CellGemma virtual-cell-to-structure workflows (modes: codesign, predict_shift, benchmark, screen_combinations, discover_backend) and persist the receipt onto TapeStore.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "mode": {
                                "type": "string",
                                "enum": [
                                    "codesign",
                                    "predict_shift",
                                    "benchmark",
                                    "screen_combinations",
                                    "discover_backend"
                                ]
                            },
                            "params": { "type": "object" },
                            "target_gene": { "type": "string" },
                            "tumor_expression_tpm": { "type": "object" },
                            "healthy_vital_expression_tpm": { "type": "object" },
                            "priming_name": { "type": "string" },
                            "priming_class": { "type": "string" },
                            "priming_smiles": { "type": "string" },
                            "priming_target_genes": { "type": "array", "items": { "type": "string" } },
                            "priming_dose_uM": { "type": "number" },
                            "pose_id": { "type": "string" },
                            "pose_path": { "type": "string" },
                            "interface": { "type": "string" },
                            "binder_chain": { "type": "string" },
                            "preferred_modality": { "type": "string" },
                            "median_vessel_distance_um": { "type": "number" },
                            "min_engageable_tpm": { "type": "number" },
                            "expression_tpm": { "type": "object" },
                            "perturbation_name": { "type": "string" },
                            "perturbation_class": { "type": "string" },
                            "observed_deltas": { "type": "object" },
                            "predicted_deltas": { "type": "object" },
                            "population_mean_delta": { "type": "object" },
                            "donor_or_cellline_cluster_sizes": { "type": "array", "items": { "type": "integer" } },
                            "top_k": { "type": "integer" },
                            "candidate_perturbations": { "type": "array", "items": { "type": "object" } },
                            "include_pairwise_combinations": { "type": "boolean" },
                            "ppi_neighbors": { "type": "object" },
                            "model_id": { "type": "string" }
                        }
                    }),
                    concurrency_safe: false,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let tape = Arc::clone(&tape);
                    Box::pin(async move {
                        let mode = args
                            .get("mode")
                            .and_then(Value::as_str)
                            .unwrap_or("codesign")
                            .trim()
                            .to_ascii_lowercase();
                        let payload = serde_json::to_string(&args)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_VIRTUAL_CELL_CODESIGN}"
                        );
                        let res = h.worker.exec(&code, 90.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_virtual_cell_codesign",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        if mode == "codesign"
                            && out.get("ok").and_then(Value::as_bool) == Some(true)
                        {
                            h.preflight_completed.store(true, Ordering::SeqCst);
                        }
                        drop_tape_receipt(
                            &tape,
                            "demotic_virtual_cell_codesign",
                            "demotic.oracle",
                            "VirtualCellCoDesignReceipt",
                            &mut out,
                        )?;
                        Ok(out)
                    })
                }),
            )?;
        }

        // 14. demotic_rerank_multimodel (rerank_multimodel_candidates supporting candidate_pose_ids & paths; TapeStore drop)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_rerank_multimodel".into(),
                    description: "Rerank multi-model structural candidates using Demotic v0.15.0's orthogonal all-atom physics selector (`rerank_multimodel_candidates`) from workspace pose IDs or structure paths and persist the receipt onto TapeStore.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "candidate_pose_ids": {
                                "description": "Mapping of candidate_label -> workspace pose_id/path (or list of pose_ids)."
                            },
                            "candidates": {
                                "type": "object",
                                "description": "Optional mapping of candidate_label -> workspace pose_id or structure file path."
                            },
                            "candidate_paths": {
                                "type": "object",
                                "description": "Optional mapping of candidate_label -> structure file path."
                            },
                            "neural_confidences": { "type": "object" },
                            "source_models": { "type": "object" },
                            "interface": { "type": "string" },
                            "physics_weight": { "type": "number" },
                            "use_openmm": { "type": "boolean" },
                            "max_bond_rmsd_A": { "type": "number" },
                            "min_l_chirality": { "type": "number" },
                            "max_severe_clashes": { "type": "integer" },
                            "max_rama_outlier_pct": { "type": "number" },
                            "device": { "type": "string" }
                        }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let tape = Arc::clone(&tape);
                    Box::pin(async move {
                        let payload = serde_json::to_string(&args)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_RERANK_MULTIMODEL}"
                        );
                        let res = h.worker.exec(&code, 120.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_rerank_multimodel",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        drop_tape_receipt(
                            &tape,
                            "demotic_rerank_multimodel",
                            "demotic.oracle",
                            "OrthogonalSelectionReport",
                            &mut out,
                        )?;
                        Ok(out)
                    })
                }),
            )?;
        }

        // 15. demotic_preregistered_eval (evaluate_preregistered_comparison + audit_condition_parity; TapeStore drop)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_preregistered_eval".into(),
                    description: "Run Demotic v0.15.0 pre-registered condition-parity and paired benchmark evaluation (`evaluate_preregistered_comparison` / `audit_condition_parity`) with CRN variance, minimax sample wall, and anytime e-process, dropping the receipt onto TapeStore.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "mode": { "type": "string", "enum": ["full", "parity_only"] },
                            "panel_name": { "type": "string" },
                            "case_ids": { "type": "array", "items": { "type": "string" } },
                            "required_condition": { "type": "object" },
                            "baseline_condition": { "type": "object" },
                            "candidate_condition": { "type": "object" },
                            "baseline_scores": { "type": "object" },
                            "candidate_scores": { "type": "object" },
                            "baseline_case_ids": { "type": "array", "items": { "type": "string" } },
                            "candidate_case_ids": { "type": "array", "items": { "type": "string" } },
                            "alpha": { "type": "number" },
                            "min_meaningful_delta": { "type": "number" },
                            "prior_exposures": { "type": "integer" },
                            "n_bootstrap": { "type": "integer" },
                            "seed": { "type": "integer" }
                        },
                        "required": [
                            "case_ids",
                            "required_condition",
                            "baseline_condition",
                            "candidate_condition"
                        ]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let tape = Arc::clone(&tape);
                    Box::pin(async move {
                        let payload = serde_json::to_string(&args)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_PREREGISTERED_EVAL}"
                        );
                        let res = h.worker.exec(&code, 60.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_preregistered_eval",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        let parity_ok = out.get("parity_ok").and_then(Value::as_bool) == Some(true)
                            || out
                                .pointer("/parity_report/parity_ok")
                                .and_then(Value::as_bool)
                                == Some(true)
                            || out.pointer("/parity/parity_ok").and_then(Value::as_bool)
                                == Some(true);
                        if parity_ok {
                            h.preflight_completed.store(true, Ordering::SeqCst);
                        }
                        drop_tape_receipt(
                            &tape,
                            "demotic_preregistered_eval",
                            "demotic.oracle",
                            "PreRegisteredComparisonReport",
                            &mut out,
                        )?;
                        Ok(out)
                    })
                }),
            )?;
        }

        // 16. demotic_audit_claims (audit_manuscript_claims; TapeStore drop)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_audit_claims".into(),
                    description: "Audit numeric claims in markdown/text reports or explicit claim maps against sealed Demotic JSON artifacts via `audit_manuscript_claims` and drop the receipt onto TapeStore.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "report_text": { "type": "string" },
                            "explicit_claims": { "type": "object" },
                            "artifacts": {
                                "description": "Mapping of artifact names to JSON dicts, or array of JSON artifact paths."
                            },
                            "artifact_paths": { "type": "array", "items": { "type": "string" } },
                            "rel_tol": { "type": "number" },
                            "abs_tol": { "type": "number" }
                        }
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let tape = Arc::clone(&tape);
                    Box::pin(async move {
                        let payload = serde_json::to_string(&args)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_AUDIT_CLAIMS}"
                        );
                        let res = h.worker.exec(&code, 60.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_audit_claims",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        drop_tape_receipt(
                            &tape,
                            "demotic_audit_claims",
                            "demotic.oracle",
                            "ManuscriptClaimAuditReport",
                            &mut out,
                        )?;
                        Ok(out)
                    })
                }),
            )?;
        }

        // 17. demotic_mint_figure (modes: mint | verify; tracks minted_figure_verified flag; TapeStore drop)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            let ws = svc.workspace.clone();
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_mint_figure".into(),
                    description: "Mint cryptographically signed SVG/PNG publication figures with `.mint.json` SHA-256 sidecars (`mint_publication_figure`) or independently verify them (`verify_minted_figure`), tracking `minted_figure_verified`.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "mode": { "type": "string", "enum": ["mint", "verify"] },
                            "data": { "type": "object" },
                            "output_dir": { "type": "string" },
                            "figure_id": { "type": "string" },
                            "kind": {
                                "type": "string",
                                "enum": [
                                    "pareto_front",
                                    "calibration_reliability",
                                    "boltzmann_landscape",
                                    "pk_dosing_window",
                                    "benchmark_shootout",
                                    "hla_immunogenicity_profile"
                                ]
                            },
                            "title": { "type": "string" },
                            "subtitle": { "type": "string" },
                            "journal_style": {
                                "type": "string",
                                "enum": [
                                    "nature_single",
                                    "nature_double",
                                    "science_single",
                                    "cell_double",
                                    "neurips_full"
                                ]
                            },
                            "caption_claims": { "type": "object" },
                            "claim_tolerance": { "type": "number" },
                            "source_artifact_path": { "type": "string" },
                            "sidecar_path": { "type": "string" }
                        }
                    }),
                    concurrency_safe: false,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let tape = Arc::clone(&tape);
                    let ws = ws.clone();
                    Box::pin(async move {
                        let inferred_mode = args
                            .get("mode")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| {
                                if args.get("sidecar_path").is_some() && args.get("data").is_none()
                                {
                                    "verify".to_string()
                                } else {
                                    "mint".to_string()
                                }
                            });
                        let mut enriched = args.clone();
                        if let Some(obj) = enriched.as_object_mut() {
                            obj.insert("mode".into(), json!(inferred_mode.as_str()));
                            if inferred_mode == "mint" {
                                let raw_out = obj
                                    .get("output_dir")
                                    .and_then(Value::as_str)
                                    .unwrap_or(".arah-agent/minted_figures")
                                    .to_string();
                                let resolved_out = resolve_workspace_output_path(&ws, &raw_out)?;
                                let raw_fig_id = obj
                                    .get("figure_id")
                                    .and_then(Value::as_str)
                                    .ok_or_else(|| {
                                        ArahError::Runtime(
                                            "demotic_mint_figure(mode='mint') requires 'figure_id'"
                                                .into(),
                                        )
                                    })?
                                    .to_string();
                                let safe_fig_id = validate_safe_figure_id(&raw_fig_id)?;
                                verify_minted_figure_outputs_in_workspace(
                                    &ws,
                                    &resolved_out,
                                    &safe_fig_id,
                                )?;
                                obj.insert("figure_id".into(), json!(safe_fig_id));
                                obj.insert(
                                    "resolved_output_dir".into(),
                                    json!(resolved_out.display().to_string()),
                                );
                                if let Some(src_raw) = obj
                                    .get("source_artifact_path")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string)
                                {
                                    let resolved_src =
                                        resolve_workspace_output_path(&ws, &src_raw)?;
                                    obj.insert(
                                        "resolved_source_artifact_path".into(),
                                        json!(resolved_src.display().to_string()),
                                    );
                                }
                            } else if inferred_mode == "verify" {
                                let raw_sc = obj
                                    .get("sidecar_path")
                                    .and_then(Value::as_str)
                                    .ok_or_else(|| {
                                        ArahError::Runtime(
                                            "demotic_mint_figure(mode='verify') requires 'sidecar_path'"
                                                .into(),
                                        )
                                    })?
                                    .to_string();
                                let resolved_sc = resolve_workspace_output_path(&ws, &raw_sc)?;
                                obj.insert(
                                    "resolved_sidecar_path".into(),
                                    json!(resolved_sc.display().to_string()),
                                );
                            }
                        }
                        let payload = serde_json::to_string(&enriched)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_MINT_FIGURE}"
                        );
                        let res = h.worker.exec(&code, 90.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_mint_figure",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        if inferred_mode == "verify"
                            && out.get("verified").and_then(Value::as_bool) == Some(true)
                        {
                            h.minted_figure_verified.store(true, Ordering::SeqCst);
                        }
                        out["minted_figure_verified"] =
                            json!(h.minted_figure_verified.load(Ordering::SeqCst));
                        drop_tape_receipt(
                            &tape,
                            "demotic_mint_figure",
                            "demotic.oracle",
                            "MintedFigureReceipt",
                            &mut out,
                        )?;
                        Ok(out)
                    })
                }),
            )?;
        }

        // 18. demotic_mlip_and_multimodal (8 physics & multimodal validation modes; TapeStore drop)
        {
            let h = Arc::clone(&handle);
            let tape = Arc::clone(&svc.tape);
            pipe.register_tool(
                ToolSpec {
                    name: "demotic_mlip_and_multimodal".into(),
                    description: "Run Demotic v0.15.0 MLIP & multimodal physics utilities (modes: discover_mlip, audit_forces, multifidelity, ion_coordination, clean_vs_contaminated, electrostatics, spatial_tme, conformational_ensemble) and drop receipts onto TapeStore.".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "mode": {
                                "type": "string",
                                "enum": [
                                    "discover_mlip",
                                    "audit_forces",
                                    "multifidelity",
                                    "ion_coordination",
                                    "clean_vs_contaminated",
                                    "electrostatics",
                                    "spatial_tme",
                                    "conformational_ensemble"
                                ]
                            },
                            "params": { "type": "object" },
                            "pose_id": { "type": "string" },
                            "pose_path": { "type": "string" },
                            "pose_ids": { "type": "array", "items": { "type": "string" } },
                            "pose_paths": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["mode"]
                    }),
                    concurrency_safe: true,
                    owner_plugin: "demotic".into(),
                },
                Arc::new(move |args| {
                    let h = Arc::clone(&h);
                    let tape = Arc::clone(&tape);
                    Box::pin(async move {
                        let payload = serde_json::to_string(&args)?;
                        let code = format!(
                            "import json\n_inp = json.loads({payload:?})\n{PY_MLIP_MULTIMODAL}"
                        );
                        let res = h.worker.exec(&code, 90.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic_mlip_and_multimodal",
                                res.traceback.as_deref(),
                            ));
                        }
                        let mut out = res.value;
                        drop_tape_receipt(
                            &tape,
                            "demotic_mlip_and_multimodal",
                            "demotic.oracle",
                            "MlipMultimodalReceipt",
                            &mut out,
                        )?;
                        Ok(out)
                    })
                }),
            )?;
        }

        // Monotonic Guard: demotic.preflight_gate blocks expensive compute calls before preflight audit
        if config.demotic.require_preflight_audit {
            let done = Arc::clone(&preflight_completed);
            pipe.add_monotonic_guard(
                "demotic.preflight_gate",
                Arc::new(move |req| {
                    let is_done = done.load(Ordering::SeqCst);
                    let is_dm_call = req.name == "demotic_call";
                    let is_rerank = req.name == "demotic_rerank_multimodel";
                    let target = req
                        .arguments
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Box::pin(async move {
                        if !is_done
                            && (is_rerank
                                || (is_dm_call
                                    && EXPENSIVE_DEMOTIC_TOOLS.contains(&target.as_str())))
                        {
                            let blocked_name = if is_rerank {
                                "demotic_rerank_multimodel"
                            } else {
                                target.as_str()
                            };
                            return Ok(GuardVerdict::Block(format!(
                                "Demotic preflight gate: run `demotic_openbox_brief` (`openbox_autopilot_brief`), `proof_carrying_audit`, or `plan_design_campaign` before expensive compute tool '{blocked_name}'."
                            )));
                        }
                        Ok(GuardVerdict::Allow)
                    })
                }),
            )?;
        }

        // demotic:// VFS scheme (always reuses shared persistent `_dm_tb`!)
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
                                "from demotic.agent.toolbox import AgentToolbox\nif '_dm_tb' not in globals():\n    _dm_tb = AgentToolbox()\nlist(_dm_tb.tool_names)"
                            }
                            "poses" | "workspace/poses" => {
                                "from demotic.agent.mcp_server import sanitize_json_value\nfrom demotic.agent.toolbox import AgentToolbox\nif '_dm_tb' not in globals():\n    _dm_tb = AgentToolbox()\nsanitize_json_value(_dm_tb.workspace.list_poses())"
                            }
                            "ledger" | "workspace/ledger" => {
                                "from demotic.agent.mcp_server import sanitize_json_value\nfrom demotic.agent.toolbox import AgentToolbox\nif '_dm_tb' not in globals():\n    _dm_tb = AgentToolbox()\nsanitize_json_value(_dm_tb.workspace.ledger())"
                            }
                            "capabilities" => {
                                "from demotic.agent.mcp_server import sanitize_json_value\nfrom demotic.agent.toolbox import AgentToolbox\nif '_dm_tb' not in globals():\n    _dm_tb = AgentToolbox()\nsanitize_json_value(_dm_tb.capability_manifest())"
                            }
                            "theorems" => {
                                "from demotic.agent.mcp_server import sanitize_json_value\nfrom demotic.theorems import THEOREM_REGISTRY\n_items = [ref.to_dict() if hasattr(ref, 'to_dict') else {'theorem_id': str(getattr(ref, 'theorem_id', k))} for k, ref in sorted(THEOREM_REGISTRY.items())]\nsanitize_json_value({'count': len(_items), 'theorems': _items})"
                            }
                            "donors" => {
                                "from demotic.agent.mcp_server import sanitize_json_value\nfrom demotic.interop.donors import CANONICAL_DONOR_CATALOG\nsanitize_json_value({k: v.to_dict() for k, v in sorted(CANONICAL_DONOR_CATALOG.items())})"
                            }
                            other => {
                                return Err(ArahError::Runtime(format!(
                                    "unknown demotic:// resource '{other}' (expected oracles, tools, poses, workspace/poses, ledger, workspace/ledger, capabilities, theorems, or donors)"
                                )));
                            }
                        };
                        let res = h.worker.exec(code, 30.0).await?;
                        if !res.ok {
                            return Err(format_demotic_worker_error(
                                &h.python_executable,
                                "demotic://",
                                res.traceback.as_deref(),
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
            if config.demotic.require_minted_figures {
                let _ = ttsr.register_rule(TtsrRuleSpec {
                    id: "demotic.minted_figures".into(),
                    pattern: r"(?i)(matplotlib\.pyplot\.savefig|\bplt\.savefig|\bfig\.savefig)\s*\(".into(),
                    reminder: "Demotic publication hygiene: use `demotic_mint_figure` / `mint_publication_figure` (with `.mint.json` SHA-256 sidecar & `verify_minted_figure`) instead of raw `plt.savefig` exports.".into(),
                    severity: TtsrSeverity::Warn,
                    max_triggers_per_session: 4,
                    owner_plugin: "demotic".into(),
                });
            }
            let _ = ttsr.register_rule(TtsrRuleSpec {
                id: "demotic.posebusters_separation".into(),
                pattern: r"(?i)(rmsd\s*[<≤]=?\s*2(\.0)?\s*(?:a|angstrom)?\b.*(?:valid|success|pass|pose)|posebusters\s*(?:==|=|same\s+as)\s*rmsd|skip(?:ping)?\s+posebusters)".into(),
                reminder: "Demotic PoseBusters separation: ligand RMSD <= 2 A alone does NOT establish chemical/steric validity. Always separate symmetry-corrected ligand RMSD from PoseBusters physical checks via `evaluate_ligand_posebusters`.".into(),
                severity: TtsrSeverity::Warn,
                max_triggers_per_session: 4,
                owner_plugin: "demotic".into(),
            });
            let _ = ttsr.register_rule(TtsrRuleSpec {
                id: "demotic.claim_drift_guard".into(),
                pattern: r"(?i)(hardcod(?:e|ed|ing)\s+(?:metric|table|number|result|claim)|manuscript\s+table.*(?:manual|hand[- ]?typed)|unverified\s+(?:numeric\s+)?claim|bypass(?:ing)?\s+audit_manuscript_claims)".into(),
                reminder: "Demotic claim-drift guard: never hand-transcribe unverified metrics into reports or manuscripts. Verify every numeric claim against sealed JSON artifacts via `demotic_audit_claims` / `audit_manuscript_claims`.".into(),
                severity: TtsrSeverity::Warn,
                max_triggers_per_session: 4,
                owner_plugin: "demotic".into(),
            });
            let _ = ttsr.register_rule(TtsrRuleSpec {
                id: "demotic.condition_parity".into(),
                pattern: r"(?i)(different\s+(?:msa|recycle|sample|seed)\s+(?:mode|count|budget)|unmatched\s+(?:msa|condition|budget)|paired\s+msa\s+vs\s+single[- ]?sequence|n_recycles\s*!=|n_samples\s*!=|skip(?:ping)?\s+(?:condition_)?parity)".into(),
                reminder: "Demotic condition-parity rule: baseline and candidate benchmarks MUST match MSA mode, n_samples, n_recycles, metric, and case IDs under a pre-registered protocol. Run `demotic_preregistered_eval` / `audit_condition_parity` before claiming wins.".into(),
                severity: TtsrSeverity::Warn,
                max_triggers_per_session: 4,
                owner_plugin: "demotic".into(),
            });
            let _ = ttsr.register_rule(TtsrRuleSpec {
                id: "demotic.bsb_trojan_horse".into(),
                pattern: r"(?i)(priming\s+(?:drug|cytokine|agent).*?(?:igg|antibody)|antigen\s+sensitization.*?(?:igg|antibody)|trojan[- ]?horse\s+(?:toxicity|off[- ]?tumor)|binding[- ]?site\s+barrier|bsb\s+collapse)".into(),
                reminder: "Demotic BSB / Trojan-horse guard: priming regimens can upregulate targets in healthy vital organs (Trojan-horse off-tumor toxicity) and induce Binding-Site Barrier (BSB) penetration collapse for large IgG modalities. Audit via `demotic_virtual_cell_codesign` before selecting modality.".into(),
                severity: TtsrSeverity::Warn,
                max_triggers_per_session: 4,
                owner_plugin: "demotic".into(),
            });
            let _ = ttsr.register_rule(TtsrRuleSpec {
                id: "demotic.no_handrolled_metrics".into(),
                pattern: HANDROLLED_DEMOTIC_METRICS_PATTERN.into(),
                reminder: "Do not hand-roll certified Demotic v0.15.0 biophysical, statistical, or virtual-cell metrics; invoke Demotic's AgentToolbox via `demotic_call` or the dedicated Demotic plugin tools.".into(),
                severity: TtsrSeverity::Interrupt,
                max_triggers_per_session: 4,
                owner_plugin: "demotic".into(),
            });
        }

        ctx.provide("demotic.service", handle)?;

        let worker_clean = Arc::clone(&worker);
        let pipe_clean = Arc::clone(&svc.pipeline);
        let vfs_clean = Arc::clone(&svc.vfs);
        let ttsr_clean = Arc::clone(&svc.ttsr);
        ctx.on_dispose(Arc::new(move || {
            let worker_clean = Arc::clone(&worker_clean);
            let pipe_clean = Arc::clone(&pipe_clean);
            let vfs_clean = Arc::clone(&vfs_clean);
            let ttsr_clean = Arc::clone(&ttsr_clean);
            Box::pin(async move {
                pipe_clean.unregister_owner("demotic");
                vfs_clean.unregister_scheme("demotic");
                if let Ok(mut t) = ttsr_clean.write() {
                    t.unregister_owner("demotic");
                }
                worker_clean.shutdown().await?;
                Ok(())
            })
        }))?;
        Ok(())
    }
}

pub(crate) fn build_demotic_oracle_python(
    args: &Value,
    include_bridge_key: bool,
    cache_bundle_key: Option<&str>,
) -> Result<String> {
    let mut payload_val = args.clone();
    if let Some(obj) = payload_val.as_object_mut() {
        if include_bridge_key {
            obj.insert("_include_bridge_key".into(), json!(true));
        }
        if let Some(key) = cache_bundle_key {
            obj.insert("_cache_bundle_key".into(), json!(key));
        }
    }
    let payload = serde_json::to_string(&payload_val)?;
    Ok(format!(
        "import json\n_inp = json.loads({payload:?})\n{PY_RUN_ORACLE_BODY}"
    ))
}

pub(crate) fn drop_tape_receipt(
    tape: &RwLock<TapeStore>,
    producer: &str,
    chain: &str,
    value_type: &str,
    out: &mut Value,
) -> Result<()> {
    if let Ok(mut store) = tape.write() {
        let entry = store.put_value(None, producer, chain, value_type, out.clone(), true)?;
        let _ = store.drop_slot(&entry.uid);
        out["tape_uid"] = json!(entry.uid);
        out["tape_uri"] = json!(format!("tape://{}", entry.uid));
    }
    Ok(())
}

pub(crate) fn validate_certifier_name(certifier: &str) -> Result<()> {
    if !certifier.starts_with("certify_")
        || !certifier
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(ArahError::Security(format!(
            "invalid Demotic certifier name '{certifier}' (must match certify_*)"
        )));
    }
    Ok(())
}

pub(crate) fn validate_safe_figure_id(raw: &str) -> Result<String> {
    if raw.is_empty()
        || raw.len() > 128
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ArahError::Security(format!(
            "invalid figure_id '{raw}': must be 1..=128 ASCII characters matching ^[A-Za-z0-9_-]+$"
        )));
    }
    Ok(raw.to_string())
}

fn verify_minted_figure_outputs_in_workspace(
    workspace: &Path,
    resolved_out_dir: &Path,
    safe_figure_id: &str,
) -> Result<()> {
    for suffix in ["svg", "png", "mint.json"] {
        let candidate = resolved_out_dir.join(format!("{safe_figure_id}.{suffix}"));
        let candidate_str = candidate
            .to_str()
            .ok_or_else(|| ArahError::Security("minted figure path is not valid UTF-8".into()))?;
        let _ = resolve_workspace_output_path(workspace, candidate_str)?;
    }
    Ok(())
}

fn validate_call_arg_output_path(
    workspace: &Path,
    obj: &mut serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<PathBuf>> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let raw = val.as_str().ok_or_else(|| {
        ArahError::Security(format!(
            "demotic_call argument '{key}' must be a string path inside workspace"
        ))
    })?;
    let resolved = resolve_workspace_output_path(workspace, raw)?;
    obj.insert(key.to_string(), json!(resolved.display().to_string()));
    Ok(Some(resolved))
}

fn sanitize_demotic_call_output_paths(
    workspace: &Path,
    tool_name: &str,
    call_args: &mut Value,
) -> Result<()> {
    let Some(obj) = call_args.as_object_mut() else {
        return Ok(());
    };
    match tool_name.trim() {
        "mint_publication_figure" => {
            let resolved_dir = validate_call_arg_output_path(workspace, obj, "output_dir")?;
            if let Some(fig_val) = obj.get("figure_id")
                && !fig_val.is_null()
            {
                let raw_id = fig_val.as_str().ok_or_else(|| {
                    ArahError::Security("demotic_call argument 'figure_id' must be a string".into())
                })?;
                let safe_id = validate_safe_figure_id(raw_id)?;
                if let Some(ref out_dir) = resolved_dir {
                    verify_minted_figure_outputs_in_workspace(workspace, out_dir, &safe_id)?;
                }
                obj.insert("figure_id".to_string(), json!(safe_id));
            }
        }
        "save_pose" => {
            validate_call_arg_output_path(workspace, obj, "output_path")?;
        }
        "save_workspace" => {
            validate_call_arg_output_path(workspace, obj, "directory")?;
        }
        "export_campaign_dossier" => {
            validate_call_arg_output_path(workspace, obj, "out_dir")?;
        }
        "build_candidate_evidence_report" => {
            validate_call_arg_output_path(workspace, obj, "html_output_path")?;
        }
        "repair_design_spec" => {
            validate_call_arg_output_path(workspace, obj, "yaml_output_path")?;
        }
        "plan_confirmation_subset" => {
            validate_call_arg_output_path(workspace, obj, "manifest_output_path")?;
        }
        _ => {}
    }
    Ok(())
}

fn read_pose_file_digest(workspace: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = Path::new(trimmed);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace.join(p)
    };
    if candidate.is_file() {
        fs::read(&candidate).ok().map(|b| arah_tape::sha256_hex(&b))
    } else {
        None
    }
}

fn compute_oracle_cache_salt(workspace: &Path, spec: &Value, mutable_nonce: &str) -> Value {
    let mut uses_mutable_workspace_pose = spec
        .get("pose_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    let pose_file_digest = spec
        .get("pose_path")
        .and_then(Value::as_str)
        .and_then(|pp| read_pose_file_digest(workspace, pp))
        .map(Value::String)
        .unwrap_or(Value::Null);

    let mut candidate_file_digests: BTreeMap<String, Value> = BTreeMap::new();
    match spec.get("candidate_pose_ids") {
        Some(Value::Object(map)) => {
            for (k, v) in map {
                if let Some(s) = v.as_str() {
                    if let Some(dig) = read_pose_file_digest(workspace, s) {
                        candidate_file_digests.insert(k.clone(), json!(dig));
                    } else {
                        uses_mutable_workspace_pose = true;
                    }
                }
            }
        }
        Some(Value::Array(arr)) => {
            for v in arr {
                if let Some(s) = v.as_str() {
                    if let Some(dig) = read_pose_file_digest(workspace, s) {
                        candidate_file_digests.insert(s.to_string(), json!(dig));
                    } else {
                        uses_mutable_workspace_pose = true;
                    }
                }
            }
        }
        _ => {}
    }

    let mut config_candidate_file_digests: BTreeMap<String, Value> = BTreeMap::new();
    if spec.get("candidate_pose_ids").is_none()
        && let Some(cands) = spec
            .get("config")
            .and_then(|c| c.get("candidates"))
            .and_then(Value::as_object)
    {
        let is_orth = spec.get("oracle_id").and_then(Value::as_str) == Some("orthogonal_selector");
        for (k, v) in cands {
            if let Some(s) = v.as_str() {
                if let Some(dig) = read_pose_file_digest(workspace, s) {
                    config_candidate_file_digests.insert(k.clone(), json!(dig));
                } else if is_orth {
                    uses_mutable_workspace_pose = true;
                }
            }
        }
    }

    let mut salt = json!({
        "oracle_id": spec.get("oracle_id").cloned().unwrap_or(Value::Null),
        "config": spec.get("config").cloned().unwrap_or(Value::Null),
        "pose_id": spec.get("pose_id").cloned().unwrap_or(Value::Null),
        "pose_path": spec.get("pose_path").cloned().unwrap_or(Value::Null),
        "pose_file_digest": pose_file_digest,
        "candidate_pose_ids": spec.get("candidate_pose_ids").cloned().unwrap_or(Value::Null),
        "candidate_file_digests": candidate_file_digests,
        "config_candidate_file_digests": config_candidate_file_digests,
        "sealed_holdout": spec.get("sealed_holdout").cloned().unwrap_or(Value::Null),
        "seed": spec.get("seed").cloned().unwrap_or(Value::Null),
        "budget_limit": spec.get("budget_limit").cloned().unwrap_or(Value::Null),
    });
    if uses_mutable_workspace_pose && let Some(obj) = salt.as_object_mut() {
        obj.insert("mutable_pose_nonce".into(), json!(mutable_nonce));
    }
    salt
}

pub(crate) fn resolve_workspace_output_path(workspace: &Path, raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ArahError::Runtime("output path must be non-empty".into()));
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
            "output path '{trimmed}' ancestor '{}' could not be canonicalized: {e}",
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

pub(crate) fn format_demotic_worker_error(
    python_exe: &Path,
    op: &str,
    tb: Option<&str>,
) -> ArahError {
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
    let re = Regex::new(HANDROLLED_DEMOTIC_METRICS_PATTERN).expect("valid regex");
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
