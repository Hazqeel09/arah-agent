//! End-to-End Proof-Carrying Scientific Execution (`ProofCarryingBundle`, schema `arah-pce-v1`):
//! Cryptographically hash-chains every cross-process stage (TapeGraphIR verification, Demotic
//! SHA-256 oracle & formal theorem certification, Arah protocol compliance certificate, Arah
//! anytime-valid sequential e-process, native Lean 4 axiom-checked theorem proof, and Arah
//! sealed ReportGuard output) into a tamper-evident bundle verifiable 100% offline!

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use arah_types::Result;

use crate::codec::arah_canonical_sha256;
use crate::ir::{VerificationLevel, VerificationReceipt};
use crate::lean_bridge::ALLOWED_AXIOMS;
use crate::uid::TapeStore;

pub const PROOF_BUNDLE_SCHEMA_VERSION: &str = "arah-pce-v1";
pub const GENESIS_LINK_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofStage {
    TapeGraph,
    DemoticOracle,
    DemoticTheorem,
    DemoticFragility,
    ArahProtocol,
    ArahSequential,
    Lean4Formal,
    ArahSealedReport,
    // Arah v1.2.0 formal & statistical certificate stages
    ArahKernelReadiness,
    ArahTapedPebble,
    ArahExperimentPlan,
    ArahPocsCertificate,
    ArahMarkovMixing,
    ArahArgmaxMargin,
    ArahRenyiDp,
    ArahSupplyChainBom,
    // Demotic v0.15.0 formal, physics & claim-hygiene stages
    DemoticParityGuard,
    DemoticClaimAudit,
    DemoticMintFigure,
    DemoticVirtualCell,
    DemoticOrthogonalRerank,
    DemoticProvenClaimBundle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIsolationProof {
    pub demotic_pid: u32,
    pub arah_author_pid: u32,
    pub arah_verifier_pid: u32,
    pub all_distinct: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptLink {
    pub step_index: usize,
    pub stage: ProofStage,
    pub actor_role: String,
    pub worker_pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tape_uid: Option<String>,
    pub input_digest: String,
    pub output_digest: String,
    pub prev_link_hash: String,
    pub link_hash: String,
    pub passed: bool,
    pub summary: String,
}

impl ReceiptLink {
    pub fn canonical_hash_input(&self) -> Value {
        json!({
            "step_index": self.step_index,
            "stage": self.stage,
            "actor_role": self.actor_role,
            "worker_pid": self.worker_pid,
            "tape_uid": self.tape_uid,
            "input_digest": self.input_digest,
            "output_digest": self.output_digest,
            "prev_link_hash": self.prev_link_hash,
            "passed": self.passed,
            "summary": self.summary,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ProofVerdict {
    FormallyCertified,
    VerifiedEmpirical,
    Rejected { failed_stages: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofAuditReport {
    pub valid: bool,
    pub verified_links: usize,
    pub violations: Vec<String>,
}

/// Cryptographically tamper-evident scientific execution bundle (`arah-pce-v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProofCarryingBundle {
    pub schema_version: String,
    pub bundle_id: String,
    pub claim_id: String,
    pub statement: String,
    pub tape_receipt: VerificationReceipt,
    pub process_isolation: ProcessIsolationProof,
    pub links: Vec<ReceiptLink>,
    pub chain_head_hash: String,
    pub bundle_digest: String,
    pub verdict: ProofVerdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rendered_report: Option<String>,
}

/// Incremental hash-chain builder for [`ProofCarryingBundle`].
pub struct ProofBundleBuilder {
    bundle_id: String,
    claim_id: String,
    statement: String,
    tape_receipt: VerificationReceipt,
    process_isolation: ProcessIsolationProof,
    links: Vec<ReceiptLink>,
    prev_hash: String,
}

impl ProofBundleBuilder {
    pub fn new(
        bundle_id: impl Into<String>,
        claim_id: impl Into<String>,
        statement: impl Into<String>,
        tape_receipt: VerificationReceipt,
        process_isolation: ProcessIsolationProof,
    ) -> Self {
        Self {
            bundle_id: bundle_id.into(),
            claim_id: claim_id.into(),
            statement: statement.into(),
            tape_receipt,
            process_isolation,
            links: Vec::new(),
            prev_hash: GENESIS_LINK_HASH.to_string(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_link(
        &mut self,
        stage: ProofStage,
        actor_role: impl Into<String>,
        worker_pid: u32,
        tape_uid: Option<String>,
        input_payload: &Value,
        output_payload: &Value,
        passed: bool,
        summary: impl Into<String>,
    ) -> Result<&ReceiptLink> {
        let input_digest = arah_canonical_sha256(input_payload)?;
        let output_digest = arah_canonical_sha256(output_payload)?;
        let mut link = ReceiptLink {
            step_index: self.links.len(),
            stage,
            actor_role: actor_role.into(),
            worker_pid,
            tape_uid,
            input_digest,
            output_digest,
            prev_link_hash: self.prev_hash.clone(),
            link_hash: String::new(),
            passed,
            summary: summary.into(),
        };
        link.link_hash = arah_canonical_sha256(&link.canonical_hash_input())?;
        self.prev_hash = link.link_hash.clone();
        self.links.push(link);
        Ok(self.links.last().expect("just pushed"))
    }

    pub fn finalize(self, rendered_report: Option<String>) -> Result<ProofCarryingBundle> {
        let mut failed_stages: Vec<String> = self
            .links
            .iter()
            .filter(|l| !l.passed)
            .map(|l| format!("{:?}#{}", l.stage, l.step_index))
            .collect();
        if !self.tape_receipt.passed {
            failed_stages.push("tape_receipt".to_string());
        }
        let pids_distinct = self.process_isolation.demotic_pid != 0
            && self.process_isolation.arah_author_pid != 0
            && self.process_isolation.arah_verifier_pid != 0
            && self.process_isolation.demotic_pid != self.process_isolation.arah_verifier_pid
            && self.process_isolation.arah_author_pid != self.process_isolation.arah_verifier_pid
            && self.process_isolation.demotic_pid != self.process_isolation.arah_author_pid;
        if !self.process_isolation.all_distinct || !pids_distinct {
            failed_stages.push("process_isolation".to_string());
        }
        if self.links.is_empty() {
            failed_stages.push("empty_links".to_string());
        }

        let has_lean_toolchain = self
            .tape_receipt
            .lean_toolchain
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_tape_graph_stage = self.links.iter().any(|l| l.stage == ProofStage::TapeGraph);
        let has_passing_lean_link = self
            .links
            .iter()
            .any(|l| l.stage == ProofStage::Lean4Formal && l.passed);

        let verdict = if !failed_stages.is_empty() {
            ProofVerdict::Rejected { failed_stages }
        } else if self.tape_receipt.level == VerificationLevel::Formal
            && has_lean_toolchain
            && (!has_tape_graph_stage || has_passing_lean_link)
        {
            ProofVerdict::FormallyCertified
        } else {
            ProofVerdict::VerifiedEmpirical
        };

        let chain_head_hash = self.prev_hash;
        let bundle_digest = compute_bundle_digest(
            PROOF_BUNDLE_SCHEMA_VERSION,
            &self.bundle_id,
            &self.claim_id,
            &self.statement,
            &self.tape_receipt,
            &self.process_isolation,
            &chain_head_hash,
            &verdict,
            rendered_report.as_deref(),
        )?;

        Ok(ProofCarryingBundle {
            schema_version: PROOF_BUNDLE_SCHEMA_VERSION.to_string(),
            bundle_id: self.bundle_id,
            claim_id: self.claim_id,
            statement: self.statement,
            tape_receipt: self.tape_receipt,
            process_isolation: self.process_isolation,
            links: self.links,
            chain_head_hash,
            bundle_digest,
            verdict,
            rendered_report,
        })
    }
}

impl ProofCarryingBundle {
    /// Pure-Rust 100% offline tamper-evident auditor. Recomputes every link hash, chain head,
    /// bundle digest, process-isolation invariant, Lean 4 axiom policy, and (when `tape` is
    /// supplied) verifies every referenced `tape_uid` directly against SHA-256-verified `TapeStore`!
    pub fn verify_offline(&self, tape: Option<&TapeStore>) -> ProofAuditReport {
        let mut violations = Vec::new();

        if self.schema_version != PROOF_BUNDLE_SCHEMA_VERSION {
            violations.push(format!(
                "unsupported schema_version '{}' (expected '{PROOF_BUNDLE_SCHEMA_VERSION}')",
                self.schema_version
            ));
        }

        if !self.tape_receipt.passed {
            violations.push(format!(
                "tape_receipt did not pass: {:?}",
                self.tape_receipt.violations
            ));
        }

        let expected_distinct = self.process_isolation.demotic_pid != 0
            && self.process_isolation.arah_author_pid != 0
            && self.process_isolation.arah_verifier_pid != 0
            && self.process_isolation.demotic_pid != self.process_isolation.arah_verifier_pid
            && self.process_isolation.arah_author_pid != self.process_isolation.arah_verifier_pid
            && self.process_isolation.demotic_pid != self.process_isolation.arah_author_pid;
        if !self.process_isolation.all_distinct || !expected_distinct {
            violations.push(
                "process_isolation violated: Demotic, Arah Author, and Arah Verifier PIDs must be distinct non-zero OS processes"
                    .into(),
            );
        }

        if self.links.is_empty() {
            violations.push("proof bundle contains no receipt links".into());
        }

        for ax in &self.tape_receipt.lean_axioms {
            if !ALLOWED_AXIOMS.contains(&ax.as_str()) {
                violations.push(format!("forbidden Lean 4 axiom '{ax}' in tape_receipt"));
            }
        }

        let mut expected_prev = GENESIS_LINK_HASH.to_string();
        for (idx, link) in self.links.iter().enumerate() {
            if link.step_index != idx {
                violations.push(format!(
                    "link {idx} step_index mismatch: got {}",
                    link.step_index
                ));
            }
            if link.prev_link_hash != expected_prev {
                violations.push(format!(
                    "link {idx} ({:?}) broken hash chain: expected prev {}, got {}",
                    link.stage, expected_prev, link.prev_link_hash
                ));
            }
            match arah_canonical_sha256(&link.canonical_hash_input()) {
                Ok(recomputed) => {
                    if recomputed != link.link_hash {
                        violations.push(format!(
                            "link {idx} ({:?}) tampered: expected link_hash {}, got {}",
                            link.stage, recomputed, link.link_hash
                        ));
                    }
                }
                Err(e) => violations.push(format!("link {idx} canonicalization failed: {e}")),
            }
            if !link.passed {
                violations.push(format!("link {idx} ({:?}) did not pass", link.stage));
            }
            if link.worker_pid == 0 {
                violations.push(format!(
                    "link {idx} ({:?}) has invalid worker_pid 0 (must be a live OS process)",
                    link.stage
                ));
            }
            match link.actor_role.as_str() {
                "demotic" if link.worker_pid != self.process_isolation.demotic_pid => {
                    violations.push(format!(
                        "link {idx} ({:?}) actor_role='demotic' worker_pid {} does not match process_isolation.demotic_pid {}",
                        link.stage, link.worker_pid, self.process_isolation.demotic_pid
                    ));
                }
                "arah_verifier" if link.worker_pid != self.process_isolation.arah_verifier_pid => {
                    violations.push(format!(
                        "link {idx} ({:?}) actor_role='arah_verifier' worker_pid {} does not match process_isolation.arah_verifier_pid {}",
                        link.stage, link.worker_pid, self.process_isolation.arah_verifier_pid
                    ));
                }
                "arah_author" if link.worker_pid != self.process_isolation.arah_author_pid => {
                    violations.push(format!(
                        "link {idx} ({:?}) actor_role='arah_author' worker_pid {} does not match process_isolation.arah_author_pid {}",
                        link.stage, link.worker_pid, self.process_isolation.arah_author_pid
                    ));
                }
                _ => {}
            }
            if let (Some(store), Some(uid)) = (tape, link.tape_uid.as_deref()) {
                match store.get_value(uid) {
                    Ok(val) => match arah_canonical_sha256(&val) {
                        Ok(tape_hash) if tape_hash != link.output_digest => {
                            violations.push(format!(
                                "link {idx} tape slot '{uid}' digest mismatch: tape has {tape_hash}, link recorded {}",
                                link.output_digest
                            ));
                        }
                        Err(e) => {
                            violations.push(format!("link {idx} tape slot '{uid}' hash error: {e}"))
                        }
                        Ok(_) => {}
                    },
                    Err(e) => violations.push(format!(
                        "link {idx} tape slot '{uid}' unreadable or corrupted: {e}"
                    )),
                }
            }
            expected_prev = link.link_hash.clone();
        }

        if self.chain_head_hash != expected_prev {
            violations.push(format!(
                "chain_head_hash mismatch: expected {expected_prev}, got {}",
                self.chain_head_hash
            ));
        }

        match compute_bundle_digest(
            &self.schema_version,
            &self.bundle_id,
            &self.claim_id,
            &self.statement,
            &self.tape_receipt,
            &self.process_isolation,
            &self.chain_head_hash,
            &self.verdict,
            self.rendered_report.as_deref(),
        ) {
            Ok(recomputed) => {
                if recomputed != self.bundle_digest {
                    violations.push(format!(
                        "bundle_digest tampered: expected {recomputed}, got {}",
                        self.bundle_digest
                    ));
                }
            }
            Err(e) => violations.push(format!("bundle_digest recomputation failed: {e}")),
        }

        if matches!(self.verdict, ProofVerdict::FormallyCertified) {
            if self.tape_receipt.level != VerificationLevel::Formal {
                violations.push(
                    "verdict claims FormallyCertified but tape_receipt.level is not Formal".into(),
                );
            }
            let has_lean_toolchain = self
                .tape_receipt
                .lean_toolchain
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            if !has_lean_toolchain {
                violations.push(
                    "verdict claims FormallyCertified but tape_receipt.lean_toolchain is missing or empty"
                        .into(),
                );
            }
            let has_tape_graph_stage = self.links.iter().any(|l| l.stage == ProofStage::TapeGraph);
            let has_passing_lean_link = self
                .links
                .iter()
                .any(|l| l.stage == ProofStage::Lean4Formal && l.passed);
            if has_tape_graph_stage && !has_passing_lean_link {
                violations.push(
                    "verdict claims FormallyCertified without a passing Lean4Formal link".into(),
                );
            }
        }
        if matches!(self.verdict, ProofVerdict::Rejected { .. }) {
            violations.push("bundle verdict is Rejected".into());
        }

        ProofAuditReport {
            valid: violations.is_empty(),
            verified_links: self.links.len(),
            violations,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_bundle_digest(
    schema_version: &str,
    bundle_id: &str,
    claim_id: &str,
    statement: &str,
    tape_receipt: &VerificationReceipt,
    process_isolation: &ProcessIsolationProof,
    chain_head_hash: &str,
    verdict: &ProofVerdict,
    rendered_report: Option<&str>,
) -> Result<String> {
    arah_canonical_sha256(&json!({
        "schema_version": schema_version,
        "bundle_id": bundle_id,
        "claim_id": claim_id,
        "statement": statement,
        "tape_receipt": tape_receipt,
        "process_isolation": process_isolation,
        "chain_head_hash": chain_head_hash,
        "verdict": verdict,
        "rendered_report": rendered_report,
    }))
}
