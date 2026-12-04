//! Structural & compositional verifier for [`TapeGraphIR`]:
//! - `OneProducer` slot discipline
//! - `HeterogeneousLink` cross-chain type checking
//! - `CopyDiscard` multi-grab fanout checking
//! - Non-Markov `Drop != Discard` preservation checking
//! - Tarjan SCC `PhasesShareDirection` variance check
//! - Kahn global glued hypergraph acyclicity check
//! - Outer-vs-inner broadcast determinism check

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use arah_types::{DeterminismClass, Variance};

use crate::ir::{TapeGraphIR, VerificationLevel, VerificationReceipt};

pub fn verify_tape_graph(ir: &TapeGraphIR) -> VerificationReceipt {
    let mut violations = Vec::new();

    let mut chain_map = BTreeMap::new();
    for ch in &ir.chains {
        if chain_map.insert(ch.chain_id.clone(), ch).is_some() {
            violations.push(format!("duplicate chain_id '{}'", ch.chain_id));
        }
    }

    let mut node_map = BTreeMap::new();
    for node in &ir.nodes {
        if !chain_map.contains_key(&node.chain_id) {
            violations.push(format!(
                "node '{}' references undeclared chain '{}'",
                node.node_id, node.chain_id
            ));
        }
        if node_map.insert(node.node_id.clone(), node).is_some() {
            violations.push(format!("duplicate node_id '{}'", node.node_id));
        }
        // Outer-vs-inner broadcast determinism check
        if let Some(scope) = &node.broadcast_scope
            && (node.determinism != DeterminismClass::Deterministic || node.inner_stochastic)
        {
            violations.push(format!(
                    "BroadcastDeterminism violation on node '{}': cannot hoist {:?} / inner_stochastic={} op across broadcast scope '{}'",
                    node.node_id, node.determinism, node.inner_stochastic, scope
                ));
        }
    }

    // 1. OneProducer check for slots
    let mut slot_map = BTreeMap::new();
    for slot in &ir.slots {
        if !chain_map.contains_key(&slot.chain_id) {
            violations.push(format!(
                "slot '{}' references undeclared chain '{}'",
                slot.slot_id, slot.chain_id
            ));
        }
        if let Some(prod) = node_map.get(&slot.producer_node) {
            if prod.chain_id != slot.chain_id {
                violations.push(format!(
                    "OneProducer chain mismatch: slot '{}' declares chain '{}' but producer '{}' belongs to '{}'",
                    slot.slot_id, slot.chain_id, prod.node_id, prod.chain_id
                ));
            }
        } else {
            violations.push(format!(
                "OneProducer violation: slot '{}' references unknown producer_node '{}'",
                slot.slot_id, slot.producer_node
            ));
        }
        if slot_map.insert(slot.slot_id.clone(), slot).is_some() {
            violations.push(format!(
                "OneProducer violation: duplicate slot_id '{}'",
                slot.slot_id
            ));
        }
    }

    // 2. HeterogeneousLink & Grab accounting
    let mut grabs_by_slot: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for grab in &ir.grabs {
        let Some(slot) = slot_map.get(&grab.slot_id) else {
            violations.push(format!(
                "HeterogeneousLink violation: grab references unknown slot '{}'",
                grab.slot_id
            ));
            continue;
        };
        if !node_map.contains_key(&grab.consumer_node) {
            violations.push(format!(
                "HeterogeneousLink violation: grab of '{}' references unknown consumer '{}'",
                grab.slot_id, grab.consumer_node
            ));
        }
        if !grab.expected_type.is_empty() && grab.expected_type != slot.value_type {
            violations.push(format!(
                "HeterogeneousLink type mismatch on slot '{}': produced '{}', consumer '{}' expected '{}'",
                slot.slot_id, slot.value_type, grab.consumer_node, grab.expected_type
            ));
        }
        grabs_by_slot
            .entry(grab.slot_id.clone())
            .or_default()
            .push(grab.consumer_node.clone());
    }

    // 3. CopyDiscard multi-grab check
    let mut multi_map: BTreeMap<String, &crate::ir::MultiGrabTransfer> = BTreeMap::new();
    for mg in &ir.multi_grabs {
        if !slot_map.contains_key(&mg.slot_id) {
            violations.push(format!(
                "CopyDiscard violation: MultiGrabTransfer references unknown slot '{}'",
                mg.slot_id
            ));
        }
        multi_map.insert(mg.slot_id.clone(), mg);
    }
    for (slot_id, consumers) in &grabs_by_slot {
        if consumers.len() > 1 {
            match multi_map.get(slot_id) {
                Some(mg) if mg.allow_copy_discard => {
                    let declared: BTreeSet<&String> = mg.consumers.iter().collect();
                    for c in consumers {
                        if !declared.is_empty() && !declared.contains(c) {
                            violations.push(format!(
                                "CopyDiscard violation: consumer '{}' grabs slot '{}' outside MultiGrabTransfer allowlist",
                                c, slot_id
                            ));
                        }
                    }
                }
                _ => {
                    violations.push(format!(
                        "CopyDiscard violation: slot '{}' has {} consumers ({:?}) without allow_copy_discard MultiGrabTransfer",
                        slot_id,
                        consumers.len(),
                        consumers
                    ));
                }
            }
        }
    }

    // 4. Non-Markov drop preservation check
    for slot in &ir.slots {
        if slot.non_markov_drop && !slot.must_preserve {
            let live_count = grabs_by_slot
                .get(&slot.slot_id)
                .map_or(0, std::vec::Vec::len);
            if live_count > 0 {
                violations.push(format!(
                    "NonMarkovDrop violation: slot '{}' is marked non_markov_drop with {} live grab(s) but must_preserve=false",
                    slot.slot_id, live_count
                ));
            }
        }
    }

    // 5. Phase-group direction consistency
    let mut phase_variances: BTreeMap<String, BTreeSet<Variance>> = BTreeMap::new();
    for node in &ir.nodes {
        if let Some(pg) = &node.phase_group
            && let Some(ch) = chain_map.get(&node.chain_id)
        {
            phase_variances
                .entry(pg.clone())
                .or_default()
                .insert(ch.variance);
        }
    }
    for (pg, vars) in &phase_variances {
        if vars.len() > 1 {
            violations.push(format!(
                "PhasesShareDirection violation: phase_group '{pg}' mixes Covariant and Contravariant chains"
            ));
        }
    }

    // Build full glued directed adjacency graph over nodes:
    // - intra-chain edges from node.inputs (referencing either slot IDs or node IDs)
    // - cross-chain edges from GrabSite (slot.producer_node -> grab.consumer_node)
    let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for nid in node_map.keys() {
        adj.insert(nid.clone(), BTreeSet::new());
    }
    for node in &ir.nodes {
        for inp in &node.inputs {
            if let Some(slot) = slot_map.get(inp) {
                if let Some(targets) = adj.get_mut(&slot.producer_node) {
                    targets.insert(node.node_id.clone());
                }
            } else if node_map.contains_key(inp)
                && let Some(targets) = adj.get_mut(inp)
            {
                targets.insert(node.node_id.clone());
            }
        }
    }
    for grab in &ir.grabs {
        if let Some(slot) = slot_map.get(&grab.slot_id)
            && node_map.contains_key(&grab.consumer_node)
            && let Some(targets) = adj.get_mut(&slot.producer_node)
        {
            targets.insert(grab.consumer_node.clone());
        }
    }
    for mg in &ir.multi_grabs {
        if let Some(slot) = slot_map.get(&mg.slot_id)
            && let Some(targets) = adj.get_mut(&slot.producer_node)
        {
            for consumer in &mg.consumers {
                if node_map.contains_key(consumer) {
                    targets.insert(consumer.clone());
                }
            }
        }
    }

    // 6. Tarjan SCC -> PhasesShareDirection on coupled components
    let sccs = tarjan_scc(&adj);
    for comp in &sccs {
        let is_cycle = comp.len() > 1
            || (comp.len() == 1 && adj.get(&comp[0]).is_some_and(|s| s.contains(&comp[0])));
        if is_cycle {
            let mut vars = BTreeSet::new();
            for nid in comp {
                if let Some(node) = node_map.get(nid)
                    && let Some(ch) = chain_map.get(&node.chain_id)
                {
                    vars.insert(ch.variance);
                }
            }
            if vars.len() > 1 {
                violations.push(format!(
                    "PhasesShareDirection SCC violation: strongly connected component {:?} mixes Covariant and Contravariant phases",
                    comp
                ));
            }
        }
    }

    // 7. Global glued hypergraph acyclicity (Kahn's topological sort)
    if let Err(cyclic_nodes) = kahn_acyclic_check(&adj) {
        violations.push(format!(
            "GlobalGluedAcyclicity violation: cycle detected among glued nodes {:?}",
            cyclic_nodes
        ));
    }

    let cut_digest = ir.compute_cut_digest().unwrap_or_default();
    let glue_digest = ir.compute_glue_digest().unwrap_or_default();
    let passed = violations.is_empty();

    VerificationReceipt {
        graph_id: ir.graph_id.clone(),
        cut_digest,
        glue_digest,
        level: if passed {
            VerificationLevel::Structural
        } else {
            VerificationLevel::Unverified
        },
        passed,
        violations,
        lean_axioms: Vec::new(),
        lean_toolchain: None,
    }
}

fn tarjan_scc(adj: &BTreeMap<String, BTreeSet<String>>) -> Vec<Vec<String>> {
    struct State<'a> {
        adj: &'a BTreeMap<String, BTreeSet<String>>,
        index: usize,
        indices: BTreeMap<String, usize>,
        lowlink: BTreeMap<String, usize>,
        stack: Vec<String>,
        on_stack: BTreeSet<String>,
        sccs: Vec<Vec<String>>,
    }

    fn strongconnect(v: &str, st: &mut State<'_>) {
        let cur = st.index;
        st.index += 1;
        st.indices.insert(v.to_string(), cur);
        st.lowlink.insert(v.to_string(), cur);
        st.stack.push(v.to_string());
        st.on_stack.insert(v.to_string());

        let neighbors: Vec<String> = st
            .adj
            .get(v)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();

        for w in neighbors {
            if !st.indices.contains_key(&w) {
                strongconnect(&w, st);
                let low_v = st.lowlink[v];
                let low_w = st.lowlink[&w];
                st.lowlink.insert(v.to_string(), low_v.min(low_w));
            } else if st.on_stack.contains(&w) {
                let low_v = st.lowlink[v];
                let idx_w = st.indices[&w];
                st.lowlink.insert(v.to_string(), low_v.min(idx_w));
            }
        }

        if st.lowlink[v] == st.indices[v] {
            let mut comp = Vec::new();
            while let Some(w) = st.stack.pop() {
                st.on_stack.remove(&w);
                comp.push(w.clone());
                if w == v {
                    break;
                }
            }
            comp.sort();
            st.sccs.push(comp);
        }
    }

    let mut st = State {
        adj,
        index: 0,
        indices: BTreeMap::new(),
        lowlink: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        sccs: Vec::new(),
    };
    let nodes: Vec<String> = adj.keys().cloned().collect();
    for v in nodes {
        if !st.indices.contains_key(&v) {
            strongconnect(&v, &mut st);
        }
    }
    st.sccs
}

fn kahn_acyclic_check(
    adj: &BTreeMap<String, BTreeSet<String>>,
) -> Result<Vec<String>, Vec<String>> {
    let mut indeg: BTreeMap<String, usize> = adj.keys().map(|k| (k.clone(), 0)).collect();
    for targets in adj.values() {
        for t in targets {
            if let Some(d) = indeg.get_mut(t) {
                *d += 1;
            }
        }
    }
    let mut q: VecDeque<String> = indeg
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(k, _)| k.clone())
        .collect();
    let mut order = Vec::with_capacity(adj.len());
    while let Some(n) = q.pop_front() {
        order.push(n.clone());
        if let Some(targets) = adj.get(&n) {
            for t in targets {
                if let Some(d) = indeg.get_mut(t) {
                    *d = d.saturating_sub(1);
                    if *d == 0 {
                        q.push_back(t.clone());
                    }
                }
            }
        }
    }
    if order.len() == adj.len() {
        Ok(order)
    } else {
        let visited: BTreeSet<&String> = order.iter().collect();
        let cyclic: Vec<String> = adj
            .keys()
            .filter(|k| !visited.contains(k))
            .cloned()
            .collect();
        Err(cyclic)
    }
}
