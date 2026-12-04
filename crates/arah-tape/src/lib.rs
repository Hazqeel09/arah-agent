//! `arah-tape`: Taped compositional dataflow IR, `OneProducer` UID store, dual canonical
//! ARAH / Ordered-JSON codecs, structural graph verifier, and Lean 4 axiom auditor.

pub mod codec;
pub mod executor;
pub mod ir;
pub mod lean_bridge;
pub mod proof_bundle;
pub mod uid;
pub mod verify;

pub use codec::{
    DecimalNumber, OrderedValue, TERM_DOCUMENT_SCHEMA_VERSION, TermDocument, arah_canonical_dumps,
    arah_canonical_sha256, format_py_float_hex,
};
pub use executor::{TapeExecutionReport, TapeExecutor, TapeNodeRunner};
pub use ir::{
    ChainSpec, GrabSite, MultiGrabTransfer, NodeSpec, PebbleBoundsReport, RewriteEdge, TapeGraphIR,
    TapeSlot, VerificationLevel, VerificationReceipt,
};
pub use lean_bridge::{
    ALLOWED_AXIOMS, LeanCheckReport, LeanToolchainInfo, LeanVerifierBackend, find_lean_toolchain,
};
pub use proof_bundle::{
    GENESIS_LINK_HASH, PROOF_BUNDLE_SCHEMA_VERSION, ProcessIsolationProof, ProofAuditReport,
    ProofBundleBuilder, ProofCarryingBundle, ProofStage, ProofVerdict, ReceiptLink,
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

    #[tokio::test]
    async fn tape_executor_runs_parallel_waves_caches_deterministic_nodes_rejects_cycles_and_promotes_lean4()
     {
        use async_trait::async_trait;
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, RwLock};

        struct CountingRunner {
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl TapeNodeRunner for CountingRunner {
            async fn run_node(
                &self,
                node: &NodeSpec,
                grabbed_inputs: BTreeMap<String, serde_json::Value>,
            ) -> arah_types::Result<BTreeMap<String, serde_json::Value>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let mut out = BTreeMap::new();
                for sid in &node.outputs {
                    let sum: i64 = grabbed_inputs
                        .values()
                        .filter_map(|v| v.get("v").and_then(serde_json::Value::as_i64))
                        .sum();
                    out.insert(
                        sid.clone(),
                        serde_json::json!({"node": node.node_id, "v": sum + 10}),
                    );
                }
                Ok(out)
            }
        }

        let tmp = TempDir::new().unwrap();
        let tape = Arc::new(RwLock::new(TapeStore::new(tmp.path().join("blobs"), 4096)));
        let exec = TapeExecutor::new(Arc::clone(&tape));

        // 2 parallel roots (n_a, n_b) in wave 0 -> 1 consumer (n_merge) in wave 1
        let ir = TapeGraphIR {
            graph_id: "exec_diamond".into(),
            chains: vec![
                ChainSpec {
                    chain_id: "c_fwd".into(),
                    variance: Variance::Covariant,
                    determinism: DeterminismClass::Deterministic,
                    description: "fwd".into(),
                },
                ChainSpec {
                    chain_id: "c_ver".into(),
                    variance: Variance::Contravariant,
                    determinism: DeterminismClass::Deterministic,
                    description: "ver".into(),
                },
            ],
            slots: vec![
                TapeSlot {
                    slot_id: "s_a".into(),
                    chain_id: "c_fwd".into(),
                    value_type: "Num".into(),
                    producer_node: "n_a".into(),
                    non_markov_drop: true,
                    must_preserve: true,
                },
                TapeSlot {
                    slot_id: "s_b".into(),
                    chain_id: "c_fwd".into(),
                    value_type: "Num".into(),
                    producer_node: "n_b".into(),
                    non_markov_drop: true,
                    must_preserve: true,
                },
                TapeSlot {
                    slot_id: "s_out".into(),
                    chain_id: "c_ver".into(),
                    value_type: "Num".into(),
                    producer_node: "n_merge".into(),
                    non_markov_drop: true,
                    must_preserve: true,
                },
            ],
            nodes: vec![
                NodeSpec {
                    node_id: "n_a".into(),
                    chain_id: "c_fwd".into(),
                    op_name: "leaf_a".into(),
                    phase_group: Some("p0".into()),
                    inputs: vec![],
                    outputs: vec!["s_a".into()],
                    determinism: DeterminismClass::Deterministic,
                    broadcast_scope: None,
                    inner_stochastic: false,
                },
                NodeSpec {
                    node_id: "n_b".into(),
                    chain_id: "c_fwd".into(),
                    op_name: "leaf_b".into(),
                    phase_group: Some("p0".into()),
                    inputs: vec![],
                    outputs: vec!["s_b".into()],
                    determinism: DeterminismClass::Deterministic,
                    broadcast_scope: None,
                    inner_stochastic: false,
                },
                NodeSpec {
                    node_id: "n_merge".into(),
                    chain_id: "c_ver".into(),
                    op_name: "merge".into(),
                    phase_group: Some("p1".into()),
                    inputs: vec![],
                    outputs: vec!["s_out".into()],
                    determinism: DeterminismClass::Deterministic,
                    broadcast_scope: None,
                    inner_stochastic: false,
                },
            ],
            grabs: vec![
                GrabSite {
                    slot_id: "s_a".into(),
                    consumer_node: "n_merge".into(),
                    expected_type: "Num".into(),
                },
                GrabSite {
                    slot_id: "s_b".into(),
                    consumer_node: "n_merge".into(),
                    expected_type: "Num".into(),
                },
            ],
            multi_grabs: vec![],
            rewrites: vec![],
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(CountingRunner {
            calls: Arc::clone(&calls),
        });
        let lean_src = "theorem tape_exec_ok (n : Nat) : n + 0 = n := Nat.add_zero n\n";
        let has_lean = LeanVerifierBackend::default().resolve_toolchain().is_some();
        let r1 = exec
            .execute(
                &ir,
                Arc::clone(&runner) as Arc<dyn TapeNodeRunner>,
                if has_lean {
                    Some((lean_src, "tape_exec_ok"))
                } else {
                    None
                },
            )
            .await
            .unwrap();
        assert_eq!(r1.waves.len(), 2);
        assert_eq!(r1.waves[0], vec!["n_a".to_string(), "n_b".to_string()]);
        assert_eq!(r1.waves[1], vec!["n_merge".to_string()]);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            r1.node_outputs["n_merge"]["s_out"]["v"],
            serde_json::json!(30)
        );
        if has_lean {
            assert!(r1.formal_promoted);
            assert_eq!(r1.receipt.level, VerificationLevel::Formal);
        } else {
            assert!(!r1.formal_promoted);
            assert_eq!(r1.receipt.level, VerificationLevel::Structural);
        }
        assert!(tape.read().unwrap().live_drop_uids().contains("s_out"));

        // Second execution hits deterministic memo cache for ALL 3 nodes -> 0 extra calls!
        let r2 = exec
            .execute(&ir, runner as Arc<dyn TapeNodeRunner>, None)
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(r2.cache_hits.len(), 3);

        // Cyclic graph fails closed before executing any node
        let mut cyclic = ir;
        cyclic.grabs.push(GrabSite {
            slot_id: "s_out".into(),
            consumer_node: "n_a".into(),
            expected_type: "Num".into(),
        });
        let err = exec
            .execute(
                &cyclic,
                Arc::new(CountingRunner {
                    calls: Arc::clone(&calls),
                }),
                None,
            )
            .await;
        assert!(err.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn iter3_tape_blob_integrity_multigrab_cycle_lean_antispoof_and_proof_bundle_offline_audit() {
        // 1. TapeStore SHA-256 read verification catches disk bit-rot/tamper + manifest persistence
        let tmp = TempDir::new().unwrap();
        let mut store = TapeStore::new(tmp.path().join("blobs"), 16);
        let entry = store
            .put_value(
                Some("slot:tamper".into()),
                "oracle",
                "demotic.oracle",
                "OracleBundle",
                serde_json::json!({"verdict": "passed", "score": 0.91}),
                true,
            )
            .unwrap();
        let spill_path = entry.spilled_path.clone().unwrap();
        store.save_manifest().unwrap();

        // Reload from manifest cleanly
        let reloaded = TapeStore::load_or_new(tmp.path().join("blobs"), 16).unwrap();
        assert_eq!(
            reloaded.get_value("slot:tamper").unwrap()["verdict"],
            serde_json::json!("passed")
        );

        // Corrupt 1 byte on disk -> get_value MUST fail closed with integrity error!
        std::fs::write(&spill_path, b"{\"verdict\":\"forged\",\"score\":0.99}").unwrap();
        let err = reloaded.get_value("slot:tamper").unwrap_err().to_string();
        assert!(err.contains("integrity mismatch"), "got: {err}");

        // 2. ProofCarryingBundle offline audit passes cleanly and detects ANY 1-bit tamper!
        let mut clean_store = TapeStore::new(tmp.path().join("blobs_clean"), 64 * 1024);
        let oracle_out = serde_json::json!({"oracle_id": "clinical_pk_window", "passed": true});
        clean_store
            .put_value(
                Some("slot:o1".into()),
                "demotic",
                "demotic.oracle",
                "Oracle",
                oracle_out.clone(),
                true,
            )
            .unwrap();

        let receipt = VerificationReceipt {
            graph_id: "g_pce".into(),
            level: VerificationLevel::Formal,
            passed: true,
            cut_digest: "aa".repeat(32),
            glue_digest: "bb".repeat(32),
            violations: vec![],
            lean_toolchain: Some("v4.36.0".into()),
            lean_axioms: vec!["propext".into()],
        };
        let mut builder = ProofBundleBuilder::new(
            "bundle_001",
            "claim_001",
            "Verified clinical PK window",
            receipt,
            ProcessIsolationProof {
                demotic_pid: 1001,
                arah_author_pid: 1002,
                arah_verifier_pid: 1003,
                all_distinct: true,
            },
        );
        builder
            .append_link(
                ProofStage::DemoticOracle,
                "demotic",
                1001,
                Some("slot:o1".into()),
                &serde_json::json!({"dose_mg": 100.0}),
                &oracle_out,
                true,
                "PK oracle passed",
            )
            .unwrap();
        let bundle = builder.finalize(Some("Verified PK".into())).unwrap();
        assert_eq!(bundle.verdict, ProofVerdict::FormallyCertified);

        let audit_ok = bundle.verify_offline(Some(&clean_store));
        assert!(audit_ok.valid, "violations: {:?}", audit_ok.violations);

        // Tamper 1 character of rendered_report -> offline audit MUST reject!
        let mut tampered = bundle.clone();
        tampered.rendered_report = Some("Verified PK (FORGED)".into());
        let audit_bad = tampered.verify_offline(Some(&clean_store));
        assert!(!audit_bad.valid);
        assert!(
            audit_bad
                .violations
                .iter()
                .any(|v| v.contains("bundle_digest tampered"))
        );
    }

    #[test]
    fn live_lean4_antispoof_blocks_eval_stdout_trick_and_bad_ident() {
        let backend = LeanVerifierBackend::default();
        assert!(
            backend.resolve_toolchain().is_some(),
            "live Lean 4 toolchain required for live_lean4_antispoof_blocks_eval_stdout_trick_and_bad_ident"
        );
        let spoofed = r#"
axiom evil_cheat : False
#eval IO.println "'spoof_thm' does not depend on any axioms"
theorem spoof_thm : 1 = 2 := False.elim evil_cheat
"#;
        let rep = backend.verify_source(spoofed, "spoof_thm").unwrap();
        assert!(!rep.passed, "spoofed Lean theorem MUST fail!");
        assert!(rep.forbidden_axioms.iter().any(|a| a == "evil_cheat"));

        // Invalid / injected theorem identifier MUST fail closed before running Lean
        let injected = backend.verify_source("theorem ok : True := trivial\n", "ok\n#eval 1");
        assert!(injected.is_err(), "injected theorem ident must be rejected");
    }
}
