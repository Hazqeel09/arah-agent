//! Heterogeneous multi-chain taped dataflow IR with decoupled `cut_digest` and `glue_digest`.

use serde::{Deserialize, Serialize};

use arah_types::{DeterminismClass, Result, Variance};

use crate::codec::arah_canonical_sha256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainSpec {
    pub chain_id: String,
    pub variance: Variance,
    pub determinism: DeterminismClass,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TapeSlot {
    pub slot_id: String,
    pub chain_id: String,
    pub value_type: String,
    pub producer_node: String,
    #[serde(default)]
    pub non_markov_drop: bool,
    #[serde(default = "default_true")]
    pub must_preserve: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrabSite {
    pub slot_id: String,
    pub consumer_node: String,
    #[serde(default)]
    pub expected_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiGrabTransfer {
    pub slot_id: String,
    pub consumers: Vec<String>,
    #[serde(default)]
    pub allow_copy_discard: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSpec {
    pub node_id: String,
    pub chain_id: String,
    pub op_name: String,
    #[serde(default)]
    pub phase_group: Option<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(default = "default_det")]
    pub determinism: DeterminismClass,
    #[serde(default)]
    pub broadcast_scope: Option<String>,
    #[serde(default)]
    pub inner_stochastic: bool,
}

fn default_det() -> DeterminismClass {
    DeterminismClass::Deterministic
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewriteEdge {
    pub from_digest: String,
    pub to_digest: String,
    pub rule_name: String,
    pub preserves_semantics: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationLevel {
    Unverified,
    Structural,
    Heuristic,
    Formal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationReceipt {
    pub graph_id: String,
    pub cut_digest: String,
    pub glue_digest: String,
    pub level: VerificationLevel,
    pub passed: bool,
    #[serde(default)]
    pub violations: Vec<String>,
    #[serde(default)]
    pub lean_axioms: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lean_toolchain: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TapeGraphIR {
    pub graph_id: String,
    #[serde(default)]
    pub chains: Vec<ChainSpec>,
    #[serde(default)]
    pub slots: Vec<TapeSlot>,
    #[serde(default)]
    pub nodes: Vec<NodeSpec>,
    #[serde(default)]
    pub grabs: Vec<GrabSite>,
    #[serde(default)]
    pub multi_grabs: Vec<MultiGrabTransfer>,
    #[serde(default)]
    pub rewrites: Vec<RewriteEdge>,
}

impl TapeGraphIR {
    /// Digest of the *cut* (local per-chain definitions: chains, nodes, and slots),
    /// deliberately independent of cross-chain gluing (`grabs` / `multi_grabs`).
    pub fn compute_cut_digest(&self) -> Result<String> {
        let payload = serde_json::json!({
            "graph_id": self.graph_id,
            "chains": self.chains,
            "nodes": self.nodes,
            "slots": self.slots,
        });
        arah_canonical_sha256(&payload)
    }

    /// Digest of the *glued* whole graph: combines `cut_digest` with cross-chain
    /// `grabs`, `multi_grabs`, and recorded `rewrites`.
    pub fn compute_glue_digest(&self) -> Result<String> {
        let cut = self.compute_cut_digest()?;
        let payload = serde_json::json!({
            "cut_digest": cut,
            "grabs": self.grabs,
            "multi_grabs": self.multi_grabs,
            "rewrites": self.rewrites,
        });
        arah_canonical_sha256(&payload)
    }
}
