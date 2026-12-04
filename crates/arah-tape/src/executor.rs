//! Executable multi-chain `TapeExecutor`:
//! 1. Verifies `TapeGraphIR` structurally FIRST (`verify_tape_graph`) — fails closed on any
//!    cycle, `PhasesShareDirection`, `CopyDiscard`, `BroadcastDeterminism`, or `OneProducer` fault.
//! 2. Computes Kahn topological waves so all independent nodes in the same wave run concurrently.
//! 3. Memoizes `DeterminismClass::Deterministic` node outputs by canonical content-addressed key
//!    `sha256(cut_digest || node_id || op_name || canonical_inputs)` — never caching stochastic/effectful ops.
//! 4. Persists every produced slot onto `TapeStore` with `OneProducer` and non-Markov `Drop != Discard`.
//! 5. Supports optional live Lean 4 formal proof promotion (`VerificationLevel::Formal`).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use arah_types::{ArahError, DeterminismClass, Result};

use crate::codec::arah_canonical_dumps;
use crate::ir::{NodeSpec, TapeGraphIR, TapeSlot, VerificationLevel, VerificationReceipt};
use crate::lean_bridge::{LeanCheckReport, LeanVerifierBackend};
use crate::uid::{TapeStore, sha256_hex};
use crate::verify::verify_tape_graph;

/// Pluggable async node runner invoked by `TapeExecutor` for each verified `NodeSpec`.
#[async_trait]
pub trait TapeNodeRunner: Send + Sync {
    async fn run_node(
        &self,
        node: &NodeSpec,
        grabbed_inputs: BTreeMap<String, Value>,
    ) -> Result<BTreeMap<String, Value>>;

    /// Optional extra deterministic cache salt (e.g. per-node tool arguments) so distinct
    /// invocations of the same `TapeGraphIR` with different arguments never collide in cache.
    fn node_cache_salt(&self, _node: &NodeSpec) -> Option<Value> {
        None
    }
}

/// Execution report produced by `TapeExecutor::execute`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TapeExecutionReport {
    pub graph_id: String,
    pub receipt: VerificationReceipt,
    pub waves: Vec<Vec<String>>,
    pub cache_hits: Vec<String>,
    pub node_outputs: BTreeMap<String, BTreeMap<String, Value>>,
    pub dropped_slots: Vec<String>,
    pub formal_promoted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lean_report: Option<LeanCheckReport>,
}

const MAX_DET_CACHE_ENTRIES: usize = 1024;

type WaveNodeOutcome = (String, Option<String>, BTreeMap<String, Value>, bool);

struct BoundedDetCache {
    entries: HashMap<String, BTreeMap<String, Value>>,
    order: VecDeque<String>,
}

impl BoundedDetCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, key: &str) -> Option<BTreeMap<String, Value>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: String, value: BTreeMap<String, Value>) {
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.entries.entry(key.clone())
        {
            e.insert(value);
            return;
        }
        while self.entries.len() >= MAX_DET_CACHE_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                self.entries.clear();
                break;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }
}

/// Verified, wave-parallel, deterministically memoized multi-chain Tape executor.
pub struct TapeExecutor {
    tape: Arc<RwLock<TapeStore>>,
    det_cache: Mutex<BoundedDetCache>,
}

impl TapeExecutor {
    pub fn new(tape: Arc<RwLock<TapeStore>>) -> Self {
        Self {
            tape,
            det_cache: Mutex::new(BoundedDetCache::new()),
        }
    }

    /// Computes exact Kahn topological waves for a verified `TapeGraphIR`.
    pub fn compute_waves(ir: &TapeGraphIR) -> Result<Vec<Vec<String>>> {
        let mut slot_producer: HashMap<&str, &str> = HashMap::new();
        for s in &ir.slots {
            slot_producer.insert(s.slot_id.as_str(), s.producer_node.as_str());
        }

        let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
        let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for n in &ir.nodes {
            indegree.insert(n.node_id.clone(), 0);
            adj.insert(n.node_id.clone(), BTreeSet::new());
        }

        let mut add_edge = |u: &str, v: &str| {
            if u == v {
                return;
            }
            if let Some(nbrs) = adj.get_mut(u)
                && nbrs.insert(v.to_string())
                && let Some(deg) = indegree.get_mut(v)
            {
                *deg += 1;
            }
        };

        for n in &ir.nodes {
            for inp in &n.inputs {
                if let Some(&prod) = slot_producer.get(inp.as_str()) {
                    add_edge(prod, &n.node_id);
                }
            }
        }
        for g in &ir.grabs {
            if let Some(&prod) = slot_producer.get(g.slot_id.as_str()) {
                add_edge(prod, &g.consumer_node);
            }
        }
        for mg in &ir.multi_grabs {
            if let Some(&prod) = slot_producer.get(mg.slot_id.as_str()) {
                for c in &mg.consumers {
                    add_edge(prod, c);
                }
            }
        }

        let mut waves: Vec<Vec<String>> = Vec::new();
        let mut visited = 0usize;
        let total = ir.nodes.len();

        while visited < total {
            let mut ready: Vec<String> = indegree
                .iter()
                .filter_map(|(nid, &deg)| if deg == 0 { Some(nid.clone()) } else { None })
                .collect();
            if ready.is_empty() {
                return Err(ArahError::Tape(
                    "TapeExecutor cannot schedule cyclic TapeGraphIR".into(),
                ));
            }
            ready.sort();
            for nid in &ready {
                indegree.remove(nid);
                visited += 1;
            }
            for nid in &ready {
                if let Some(nbrs) = adj.get(nid) {
                    for nbr in nbrs {
                        if let Some(deg) = indegree.get_mut(nbr) {
                            *deg = deg.saturating_sub(1);
                        }
                    }
                }
            }
            waves.push(ready);
        }

        Ok(waves)
    }

    /// Executes `ir` after passing structural verification, running each topological wave
    /// concurrently and optionally promoting the receipt to `VerificationLevel::Formal` via Lean 4.
    pub async fn execute(
        &self,
        ir: &TapeGraphIR,
        runner: Arc<dyn TapeNodeRunner>,
        lean_promotion: Option<(&str, &str)>,
    ) -> Result<TapeExecutionReport> {
        let mut receipt = verify_tape_graph(ir);
        if !receipt.passed {
            return Err(ArahError::Tape(format!(
                "TapeExecutor refused unverified graph '{}': {:?}",
                ir.graph_id, receipt.violations
            )));
        }

        let waves = Self::compute_waves(ir)?;
        let node_map: HashMap<&str, &NodeSpec> =
            ir.nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
        let slot_map: HashMap<&str, &TapeSlot> =
            ir.slots.iter().map(|s| (s.slot_id.as_str(), s)).collect();

        // Map each consumer node -> all slot_ids it reads via inputs, grabs, or multi_grabs
        let mut consumer_slots: HashMap<String, BTreeSet<String>> = HashMap::new();
        for n in &ir.nodes {
            let entry = consumer_slots.entry(n.node_id.clone()).or_default();
            for inp in &n.inputs {
                entry.insert(inp.clone());
            }
        }
        for g in &ir.grabs {
            consumer_slots
                .entry(g.consumer_node.clone())
                .or_default()
                .insert(g.slot_id.clone());
        }
        for mg in &ir.multi_grabs {
            for c in &mg.consumers {
                consumer_slots
                    .entry(c.clone())
                    .or_default()
                    .insert(mg.slot_id.clone());
            }
        }

        let mut produced_values: BTreeMap<String, Value> = BTreeMap::new();
        let mut node_outputs: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        let mut cache_hits: Vec<String> = Vec::new();
        let mut dropped_slots: Vec<String> = Vec::new();

        for wave in &waves {
            let mut join_set: JoinSet<Result<WaveNodeOutcome>> = JoinSet::new();

            for nid in wave {
                let node = (*node_map
                    .get(nid.as_str())
                    .ok_or_else(|| ArahError::Tape(format!("missing node '{nid}'")))?)
                .clone();

                let mut grabbed_inputs = BTreeMap::new();
                if let Some(sids) = consumer_slots.get(nid) {
                    for sid in sids {
                        if let Some(val) = produced_values.get(sid) {
                            grabbed_inputs.insert(sid.clone(), val.clone());
                        } else if let Ok(store) = self.tape.read()
                            && let Ok(val) = store.get_value(sid)
                        {
                            grabbed_inputs.insert(sid.clone(), val);
                        }
                    }
                }

                let is_det = node.determinism == DeterminismClass::Deterministic;
                let cache_key = if is_det {
                    let salt = runner.node_cache_salt(&node).unwrap_or(Value::Null);
                    let canon = arah_canonical_dumps(&serde_json::json!({
                        "inputs": grabbed_inputs,
                        "salt": salt,
                    }))?;
                    Some(sha256_hex(
                        format!(
                            "{}|{}|{}|{}",
                            receipt.cut_digest, node.node_id, node.op_name, canon
                        )
                        .as_bytes(),
                    ))
                } else {
                    None
                };

                if let Some(ck) = &cache_key
                    && let Some(cached) = self.det_cache.lock().await.get(ck)
                {
                    let nid_c = nid.clone();
                    let ck_c = Some(ck.clone());
                    join_set.spawn(async move { Ok((nid_c, ck_c, cached, true)) });
                    continue;
                }

                let runner_c = Arc::clone(&runner);
                let nid_c = nid.clone();
                let ck_c = cache_key.clone();
                join_set.spawn(async move {
                    let out = runner_c.run_node(&node, grabbed_inputs).await?;
                    Ok((nid_c, ck_c, out, false))
                });
            }

            let mut wave_results: Vec<WaveNodeOutcome> = Vec::new();
            while let Some(res) = join_set.join_next().await {
                let item = res.map_err(|e| {
                    ArahError::Tape(format!("TapeExecutor task join failed: {e}"))
                })??;
                wave_results.push(item);
            }
            // Sort by node_id for deterministic post-wave TapeStore writes
            wave_results.sort_by(|a, b| a.0.cmp(&b.0));

            for (nid, cache_key, out_map, was_hit) in wave_results {
                if was_hit {
                    cache_hits.push(nid.clone());
                } else if let Some(ck) = cache_key {
                    self.det_cache.lock().await.insert(ck, out_map.clone());
                }

                // Persist declared output slots onto TapeStore with OneProducer & non-Markov protection
                if let Some(node) = node_map.get(nid.as_str()) {
                    let mut store = self
                        .tape
                        .write()
                        .map_err(|_| ArahError::Tape("tape lock poisoned".into()))?;
                    for sid in &node.outputs {
                        let val = out_map.get(sid).cloned().unwrap_or(Value::Null);
                        produced_values.insert(sid.clone(), val.clone());
                        if let Some(slot) = slot_map.get(sid.as_str()) {
                            // Only write to TapeStore if not already written (allows deterministic replay runs)
                            if store.get_entry(sid).is_none() {
                                store.put_value(
                                    Some(sid.clone()),
                                    &node.node_id,
                                    &slot.chain_id,
                                    &slot.value_type,
                                    val,
                                    slot.must_preserve,
                                )?;
                            }
                            if slot.non_markov_drop {
                                let _ = store.drop_slot(sid);
                                dropped_slots.push(sid.clone());
                            }
                        }
                    }
                    // Record grabs for audit trail
                    if let Some(sids) = consumer_slots.get(&nid) {
                        for sid in sids {
                            if store.get_entry(sid).is_some() {
                                let _ = store.grab(sid, &nid);
                            }
                        }
                    }
                }
                node_outputs.insert(nid, out_map);
            }
        }

        let mut formal_promoted = false;
        let mut lean_report = None;
        if let Some((lean_src, theorem_name)) = lean_promotion {
            let backend = LeanVerifierBackend::default();
            let report = backend.promote_receipt(&mut receipt, lean_src, theorem_name)?;
            formal_promoted = receipt.level == VerificationLevel::Formal && report.passed;
            lean_report = Some(report);
            if !receipt.passed {
                return Err(ArahError::Tape(format!(
                    "Lean 4 formal promotion failed for '{theorem_name}': {:?}",
                    receipt.violations
                )));
            }
        }

        Ok(TapeExecutionReport {
            graph_id: ir.graph_id.clone(),
            receipt,
            waves,
            cache_hits,
            node_outputs,
            dropped_slots,
            formal_promoted,
            lean_report,
        })
    }
}
