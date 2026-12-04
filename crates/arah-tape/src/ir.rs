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

    /// Computes taped-category pebbling memory bounds and a greedy minimum-live-set topological
    /// execution schedule (mirroring Arah v1.2.0 `arah.arch.taped.pebble_memory_schedule`).
    pub fn compute_pebble_bounds(
        &self,
        slot_bytes: &std::collections::BTreeMap<String, u64>,
        memory_budget_bytes: Option<u64>,
    ) -> PebbleBoundsReport {
        use std::collections::{BTreeMap, BTreeSet};

        let mut producer_of: BTreeMap<String, String> = BTreeMap::new();
        let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut consumers_of_slot: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut node_outputs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut node_inputs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for s in &self.slots {
            producer_of.insert(s.slot_id.clone(), s.producer_node.clone());
            node_outputs
                .entry(s.producer_node.clone())
                .or_default()
                .insert(s.slot_id.clone());
        }
        for n in &self.nodes {
            deps.entry(n.node_id.clone()).or_default();
            let outs = node_outputs.entry(n.node_id.clone()).or_default();
            for o in &n.outputs {
                outs.insert(o.clone());
                producer_of
                    .entry(o.clone())
                    .or_insert_with(|| n.node_id.clone());
            }
        }
        for n in &self.nodes {
            let ins = node_inputs.entry(n.node_id.clone()).or_default();
            for inp in &n.inputs {
                ins.insert(inp.clone());
                consumers_of_slot
                    .entry(inp.clone())
                    .or_default()
                    .insert(n.node_id.clone());
                if let Some(prod) = producer_of.get(inp)
                    && prod != &n.node_id
                {
                    deps.entry(n.node_id.clone())
                        .or_default()
                        .insert(prod.clone());
                }
            }
        }
        for g in &self.grabs {
            node_inputs
                .entry(g.consumer_node.clone())
                .or_default()
                .insert(g.slot_id.clone());
            consumers_of_slot
                .entry(g.slot_id.clone())
                .or_default()
                .insert(g.consumer_node.clone());
            if let Some(prod) = producer_of.get(&g.slot_id)
                && prod != &g.consumer_node
            {
                deps.entry(g.consumer_node.clone())
                    .or_default()
                    .insert(prod.clone());
            }
        }
        for mg in &self.multi_grabs {
            for c in &mg.consumers {
                node_inputs
                    .entry(c.clone())
                    .or_default()
                    .insert(mg.slot_id.clone());
                consumers_of_slot
                    .entry(mg.slot_id.clone())
                    .or_default()
                    .insert(c.clone());
                if let Some(prod) = producer_of.get(&mg.slot_id)
                    && prod != c
                {
                    deps.entry(c.clone()).or_default().insert(prod.clone());
                }
            }
        }

        let mut remaining_consumers: BTreeMap<String, usize> = consumers_of_slot
            .iter()
            .map(|(k, v)| (k.clone(), v.len()))
            .collect();
        let non_markov_slots: BTreeSet<String> = self
            .slots
            .iter()
            .filter(|s| s.non_markov_drop)
            .map(|s| s.slot_id.clone())
            .collect();

        // Greedy minimum-net-memory topological order
        let mut scheduled = Vec::with_capacity(self.nodes.len());
        let mut done: BTreeSet<String> = BTreeSet::new();
        let mut live_slots: BTreeSet<String> = BTreeSet::new();
        let mut peak_live_slots = 0usize;
        let mut peak_live_bytes = 0u64;

        let all_node_ids: Vec<String> = self.nodes.iter().map(|n| n.node_id.clone()).collect();
        while done.len() < all_node_ids.len() {
            let mut ready: Vec<&String> = all_node_ids
                .iter()
                .filter(|nid| {
                    !done.contains(*nid)
                        && deps
                            .get(*nid)
                            .is_none_or(|d| d.iter().all(|p| done.contains(p)))
                })
                .collect();
            if ready.is_empty() {
                break; // cyclic graph; verify_tape_graph catches cycles separately
            }
            // Prefer nodes that release more live bytes than they allocate
            ready.sort_by_key(|nid| {
                let alloc: i128 = node_outputs
                    .get(*nid)
                    .map(|outs| {
                        outs.iter()
                            .map(|s| i128::from(*slot_bytes.get(s).unwrap_or(&1)))
                            .sum()
                    })
                    .unwrap_or(0);
                let free: i128 = node_inputs
                    .get(*nid)
                    .map(|ins| {
                        ins.iter()
                            .filter(|s| {
                                !non_markov_slots.contains(*s)
                                    && remaining_consumers.get(*s).copied().unwrap_or(0) <= 1
                            })
                            .map(|s| i128::from(*slot_bytes.get(s).unwrap_or(&1)))
                            .sum()
                    })
                    .unwrap_or(0);
                (alloc - free, (*nid).clone())
            });
            let pick = ready[0].clone();
            if let Some(outs) = node_outputs.get(&pick) {
                for s in outs {
                    live_slots.insert(s.clone());
                }
            }
            let cur_bytes: u64 = live_slots
                .iter()
                .map(|s| *slot_bytes.get(s).unwrap_or(&1))
                .sum();
            peak_live_slots = peak_live_slots.max(live_slots.len());
            peak_live_bytes = peak_live_bytes.max(cur_bytes);

            // Evict produced outputs with zero consumers (NEVER release non-Markov drops!)
            if let Some(outs) = node_outputs.get(&pick) {
                for s in outs {
                    if !non_markov_slots.contains(s)
                        && remaining_consumers.get(s).copied().unwrap_or(0) == 0
                    {
                        live_slots.remove(s);
                    }
                }
            }

            // Release slots whose final consumer just executed (NEVER release non-Markov drops!)
            if let Some(ins) = node_inputs.get(&pick) {
                for s in ins {
                    if let Some(rem) = remaining_consumers.get_mut(s) {
                        *rem = rem.saturating_sub(1);
                        if *rem == 0 && !non_markov_slots.contains(s) {
                            live_slots.remove(s);
                        }
                    }
                }
            }
            done.insert(pick.clone());
            scheduled.push(pick);
        }

        let all_scheduled = done.len() == all_node_ids.len();
        let min_pebble_floor = non_markov_slots.len();
        let fits_budget = all_scheduled && memory_budget_bytes.is_none_or(|b| peak_live_bytes <= b);
        PebbleBoundsReport {
            graph_id: self.graph_id.clone(),
            schedule: scheduled,
            peak_live_slots,
            peak_live_bytes,
            min_pebble_floor,
            non_markov_pinned_slots: non_markov_slots.len(),
            memory_budget_bytes,
            fits_budget,
        }
    }
}

/// Pebbling memory schedule & lower-bound report for a [`TapeGraphIR`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PebbleBoundsReport {
    pub graph_id: String,
    pub schedule: Vec<String>,
    pub peak_live_slots: usize,
    pub peak_live_bytes: u64,
    pub min_pebble_floor: usize,
    pub non_markov_pinned_slots: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_budget_bytes: Option<u64>,
    pub fits_budget: bool,
}
