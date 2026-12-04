//! `arah-tape`: Taped compositional dataflow IR, `OneProducer` UID store, dual canonical
//! ARAH / Ordered-JSON codecs, structural graph verifier, and Lean 4 axiom auditor.

pub mod codec;
pub mod ir;
pub mod lean_bridge;
pub mod uid;
pub mod verify;

pub use codec::{
    DecimalNumber, OrderedValue, TERM_DOCUMENT_SCHEMA_VERSION, TermDocument, arah_canonical_dumps,
    arah_canonical_sha256, format_py_float_hex,
};
pub use ir::{
    ChainSpec, GrabSite, MultiGrabTransfer, NodeSpec, RewriteEdge, TapeGraphIR, TapeSlot,
    VerificationLevel, VerificationReceipt,
};
pub use lean_bridge::{
    ALLOWED_AXIOMS, LeanCheckReport, LeanToolchainInfo, LeanVerifierBackend, find_lean_toolchain,
};
pub use uid::{TapeEntry, TapeStore, UidAllocator, sha256_hex};
pub use verify::verify_tape_graph;

#[cfg(test)]
mod tests {
    use super::*;
    use arah_types::{DeterminismClass, Variance};
    use tempfile::TempDir;

    #[test]
    fn one_producer_and_non_markov_drop_protection() {
        let tmp = TempDir::new().unwrap();
        let mut store = TapeStore::new(tmp.path().join("blobs"), 32);
        let e = store
            .put_value(
                Some("tape:slot:1".into()),
                "node_a",
                "chain_fwd",
                "Tensor",
                serde_json::json!({"weights": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]}),
                false,
            )
            .unwrap();
        assert!(e.spilled_path.is_some());

        // Duplicate UID must fail OneProducer
        let dup = store.put_value(
            Some("tape:slot:1".into()),
            "node_b",
            "chain_fwd",
            "Tensor",
            serde_json::json!(1),
            false,
        );
        assert!(dup.is_err());

        // Drop != Discard: value remains readable and cannot be discarded silently
        store.drop_slot("tape:slot:1").unwrap();
        assert!(store.live_drop_uids().contains("tape:slot:1"));
        assert!(store.discard_slot("tape:slot:1", false).is_err());
        assert_eq!(
            store.get_value("tape:slot:1").unwrap()["weights"][2],
            serde_json::json!(3)
        );
    }

    #[test]
    fn arah_canonical_matches_python_float_hex() {
        assert_eq!(format_py_float_hex(0.0), "0x0.0p+0");
        assert_eq!(format_py_float_hex(-0.0), "-0x0.0p+0");
        assert_eq!(format_py_float_hex(1.5), "0x1.8000000000000p+0");
        assert_eq!(format_py_float_hex(0.1), "0x1.999999999999ap-4");
        assert_eq!(format_py_float_hex(f64::INFINITY), "inf");
        assert_eq!(format_py_float_hex(f64::NEG_INFINITY), "-inf");
        assert_eq!(format_py_float_hex(f64::NAN), "nan");

        let a = serde_json::json!({"b": 1.5, "a": 2});
        let b = serde_json::json!({"a": 2, "b": 1.5});
        assert_eq!(
            arah_canonical_dumps(&a).unwrap(),
            arah_canonical_dumps(&b).unwrap()
        );
        assert_eq!(
            arah_canonical_dumps(&a).unwrap(),
            r#"{"a":2,"b":{"$f":"0x1.8000000000000p+0"}}"#
        );
        assert_eq!(
            arah_canonical_sha256(&a).unwrap(),
            arah_canonical_sha256(&b).unwrap()
        );
    }

    #[test]
    fn ordered_json_preserves_order_neg_zero_and_term_compression_and_cycles() {
        let raw = r#"{"z":-0.0,"a":2,"b":2.0}"#;
        let parsed = OrderedValue::parse_ordered_json(raw).unwrap();
        assert_eq!(parsed.to_ordered_json(), raw);

        let shared_sub = OrderedValue::Object(vec![
            ("op".into(), OrderedValue::String("matmul".into())),
            ("k".into(), OrderedValue::Number(DecimalNumber::from_i64(4))),
        ]);
        let mut doc = TermDocument::new(OrderedValue::Array(vec![
            shared_sub.clone(),
            shared_sub.clone(),
        ]));
        doc.compress_shared_subterms();
        assert_eq!(doc.uid_repository.len(), 1);
        let serialized = doc.to_ordered_json();
        let reloaded = TermDocument::from_ordered_json(&serialized).unwrap();
        assert_eq!(
            reloaded.decompress().unwrap(),
            OrderedValue::Array(vec![shared_sub.clone(), shared_sub])
        );

        // Cycle detection in uid_repository
        let mut cyclic = TermDocument::new(OrderedValue::ref_node("u1"));
        cyclic
            .uid_repository
            .insert("u1".into(), OrderedValue::ref_node("u2"));
        cyclic
            .uid_repository
            .insert("u2".into(), OrderedValue::ref_node("u1"));
        assert!(cyclic.decompress().is_err());
    }

    #[test]
    fn verifier_catches_cycles_copy_discard_broadcast_and_decouples_cut_vs_glue() {
        let base_ir = TapeGraphIR {
            graph_id: "g1".into(),
            chains: vec![
                ChainSpec {
                    chain_id: "c_fwd".into(),
                    variance: Variance::Covariant,
                    determinism: DeterminismClass::Deterministic,
                    description: "forward".into(),
                },
                ChainSpec {
                    chain_id: "c_rev".into(),
                    variance: Variance::Contravariant,
                    determinism: DeterminismClass::Deterministic,
                    description: "verifier".into(),
                },
            ],
            slots: vec![TapeSlot {
                slot_id: "s_oracle".into(),
                chain_id: "c_fwd".into(),
                value_type: "OracleBundle".into(),
                producer_node: "n_oracle".into(),
                non_markov_drop: true,
                must_preserve: true,
            }],
            nodes: vec![
                NodeSpec {
                    node_id: "n_oracle".into(),
                    chain_id: "c_fwd".into(),
                    op_name: "run_oracle".into(),
                    phase_group: Some("p1".into()),
                    inputs: vec![],
                    outputs: vec!["s_oracle".into()],
                    determinism: DeterminismClass::Deterministic,
                    broadcast_scope: None,
                    inner_stochastic: false,
                },
                NodeSpec {
                    node_id: "n_claim".into(),
                    chain_id: "c_rev".into(),
                    op_name: "seal_claim".into(),
                    phase_group: Some("p2".into()),
                    inputs: vec![],
                    outputs: vec![],
                    determinism: DeterminismClass::Deterministic,
                    broadcast_scope: None,
                    inner_stochastic: false,
                },
            ],
            grabs: vec![GrabSite {
                slot_id: "s_oracle".into(),
                consumer_node: "n_claim".into(),
                expected_type: "OracleBundle".into(),
            }],
            multi_grabs: vec![],
            rewrites: vec![],
        };

        let r1 = verify_tape_graph(&base_ir);
        assert!(r1.passed, "violations: {:?}", r1.violations);
        assert_eq!(r1.level, VerificationLevel::Structural);

        // Changing gluing keeps cut_digest identical but alters glue_digest
        let mut reglued = base_ir.clone();
        reglued.grabs.clear();
        let r2 = verify_tape_graph(&reglued);
        assert_eq!(r1.cut_digest, r2.cut_digest);
        assert_ne!(r1.glue_digest, r2.glue_digest);

        // Glued cycle crossing covariant + contravariant chains fails both SCC & Kahn
        let mut cyclic = base_ir.clone();
        cyclic.slots.push(TapeSlot {
            slot_id: "s_back".into(),
            chain_id: "c_rev".into(),
            value_type: "Claim".into(),
            producer_node: "n_claim".into(),
            non_markov_drop: false,
            must_preserve: true,
        });
        cyclic.grabs.push(GrabSite {
            slot_id: "s_back".into(),
            consumer_node: "n_oracle".into(),
            expected_type: "Claim".into(),
        });
        let rc = verify_tape_graph(&cyclic);
        assert!(!rc.passed);
        assert!(
            rc.violations
                .iter()
                .any(|v| v.contains("PhasesShareDirection"))
        );
        assert!(
            rc.violations
                .iter()
                .any(|v| v.contains("GlobalGluedAcyclicity"))
        );

        // Broadcast determinism violation on stochastic hoisted node
        let mut bad_bcast = base_ir.clone();
        bad_bcast.nodes[0].broadcast_scope = Some("batch".into());
        bad_bcast.nodes[0].determinism = DeterminismClass::Stochastic;
        let rb = verify_tape_graph(&bad_bcast);
        assert!(!rb.passed);
        assert!(
            rb.violations
                .iter()
                .any(|v| v.contains("BroadcastDeterminism"))
        );

        // CopyDiscard violation when 2 grabs lack MultiGrabTransfer
        let mut bad_copy = base_ir;
        bad_copy.grabs.push(GrabSite {
            slot_id: "s_oracle".into(),
            consumer_node: "n_claim".into(),
            expected_type: "OracleBundle".into(),
        });
        let rcopy = verify_tape_graph(&bad_copy);
        assert!(!rcopy.passed);
        assert!(rcopy.violations.iter().any(|v| v.contains("CopyDiscard")));
    }

    #[test]
    fn live_lean4_verifier_promotes_clean_theorem_and_rejects_sorry() {
        let backend = LeanVerifierBackend::default();
        let tc = backend
            .resolve_toolchain()
            .expect("Lean 4 toolchain must be auto-discovered from ~/.elan/toolchains");
        assert!(tc.lean_bin.exists());

        let valid_lean =
            "theorem arah_tape_add_comm (a b : Nat) : a + b = b + a := Nat.add_comm a b\n";
        let ok_report = backend
            .verify_source(valid_lean, "arah_tape_add_comm")
            .unwrap();
        assert!(
            ok_report.passed,
            "expected valid theorem to pass: stdout={} stderr={}",
            ok_report.stdout, ok_report.stderr
        );
        assert!(ok_report.forbidden_axioms.is_empty());

        let sorry_lean = "theorem arah_tape_sorry (a b : Nat) : a + b = b + a := by sorry\n";
        let bad_report = backend
            .verify_source(sorry_lean, "arah_tape_sorry")
            .unwrap();
        assert!(!bad_report.passed);
        assert!(bad_report.forbidden_axioms.iter().any(|a| a == "sorryAx"));
    }
}
