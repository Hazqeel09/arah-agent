//! `arah-core`: Native inner-loop engine for `arah-agent`.

pub mod byos;
pub mod calltrace;
pub mod context_mgr;
pub mod continual;
pub mod edit;
pub mod loop_engine;
pub mod pipeline;
pub mod providers;
pub mod session;
pub mod subagent;
pub mod ttsr;
pub mod vfs;

pub use byos::{
    AcpSubscriptionProvider, ByosKind, ByosProbeReport, ClaudeCliProvider, CodexAppServerProvider,
    default_arah_mcp_injection, default_arah_mcp_injection_for, find_executable_in_path,
    format_messages_for_cli_turn, is_byos_provider_name, probe_all_byos_clis, probe_byos_cli,
    split_cli_command,
};
pub use calltrace::{CallTrace, CallTraceBlob, CallTraceRecord, CallTraceVerifyReport};
pub use context_mgr::{
    ContextBuildResult, ContextEditOutcome, ContextManager, MaskingPolicy, WorkingContextBridge,
};
pub use continual::{ContinualHarness, EntryKind, EntryScope, HarnessRevision};
pub use edit::{
    HashlineEditOp, HashlineEditOutcome, HashlineEditor, compute_line_tag, format_tagged_lines,
    normalize_copied_prefixes,
};
pub use loop_engine::{AgentLoop, LoopTurnOutcome, redact_operations_only};
pub use pipeline::{
    FRONTIER_CORE_TOOLS, GuardVerdict, MonotonicGuard, ToolExecutionPipeline, ToolHandler,
    ToolSpec, ToolStepSnapshot,
};
pub use providers::{
    AbortSignal, AnthropicProvider, LlmProvider, MockProvider, ModelPricing, ModelResponse,
    OpenAICompatibleProvider, SseDecoder, SseEvent, StreamEvent, StreamSink, TokenUsage,
    build_provider, is_context_overflow_error, load_saved_credentials_map, lookup_model_pricing,
    parse_tool_arguments_recoverably, resolve_api_key,
};
pub use session::{ChatMessage, HEADER_SLOT_BYTES, SessionEntry, SessionHeader, SessionStore};
pub use subagent::{SubagentState, SubagentSummary, SubagentSupervisor, current_subagent_depth};
pub use ttsr::{TtsrEngine, TtsrMatch, TtsrRuleSpec, TtsrSeverity};
pub use vfs::{InternalVFS, SchemeHandler};

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::Duration;

    use arah_config::Config;
    use arah_tape::TapeStore;
    use arah_types::ToolCallRequest;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn session_store_o1_256_byte_title_slot_unicode_spill_and_branching() {
        let tmp = TempDir::new().unwrap();
        let mut store = SessionStore::open_or_create(tmp.path(), Some("s1"), "init")
            .unwrap()
            .with_spill_threshold(64);
        let e1 = store
            .append("message", "user", "hello world", None, BTreeMap::new())
            .unwrap();
        let big = "x".repeat(200);
        let e2 = store
            .append(
                "message",
                "assistant",
                big.clone(),
                Some(e1.id.clone()),
                BTreeMap::new(),
            )
            .unwrap();
        assert!(e2.blob_ref.is_some());
        let file_len_before = fs::metadata(store.path()).unwrap().len();

        // Update title with multi-byte UTF-8 + newlines -> file length must NOT change!
        store
            .set_title_o1("🚀 Experiment\nAlpha — 日本語テスト".repeat(6).as_str())
            .unwrap();
        let file_len_after = fs::metadata(store.path()).unwrap().len();
        assert_eq!(file_len_before, file_len_after);

        // Reload and verify O(1) header + spilled blob hydration
        let reloaded = SessionStore::open_or_create(tmp.path(), Some("s1"), "ignored").unwrap();
        assert!(reloaded.title().starts_with("🚀 Experiment Alpha"));
        let msgs = reloaded.derive_messages(None).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].content, big);
    }

    #[test]
    fn hashline_editor_enforces_seen_lines_rejects_stale_and_overlap_and_blocks_symlinks() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "top secret\n").unwrap();
        fs::write(ws.join("app.py"), "a = 1\nb = 2\nc = 3\n").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("escape.txt")).unwrap();

        let mut ed = HashlineEditor::new(&ws).unwrap();
        #[cfg(unix)]
        assert!(ed.read_tagged("escape.txt", None, None).is_err());

        // Edit without reading first must fail when enforce_seen_lines = true
        let tag2 = compute_line_tag("b = 2");
        let blind = ed.apply_edits(
            "app.py",
            &[HashlineEditOp {
                start_line: 2,
                start_tag: tag2.clone(),
                end_line: None,
                end_tag: None,
                new_lines: vec!["b = 20".into()],
            }],
            true,
        );
        assert!(
            blind
                .unwrap_err()
                .to_string()
                .contains("enforce_seen_lines")
        );

        // Read, then verify overlapping edits fail
        let tagged = ed.read_tagged("app.py", None, None).unwrap();
        assert!(tagged.contains(&format!("[2#{tag2}] b = 2")));
        let tag1 = compute_line_tag("a = 1");
        let overlap = ed.apply_edits(
            "app.py",
            &[
                HashlineEditOp {
                    start_line: 1,
                    start_tag: tag1.clone(),
                    end_line: Some(2),
                    end_tag: Some(tag2.clone()),
                    new_lines: vec!["x = 1".into()],
                },
                HashlineEditOp {
                    start_line: 2,
                    start_tag: tag2.clone(),
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["y = 2".into()],
                },
            ],
            true,
        );
        assert!(overlap.unwrap_err().to_string().contains("overlapping"));

        // Valid edit succeeds and returns unified diff
        let out = ed
            .apply_edits(
                "app.py",
                &[HashlineEditOp {
                    start_line: 2,
                    start_tag: tag2,
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["b = 200".into()],
                }],
                true,
            )
            .unwrap();
        assert!(out.diff.contains("+b = 200"));
        assert_eq!(
            fs::read_to_string(ws.join("app.py")).unwrap(),
            "a = 1\nb = 200\nc = 3\n"
        );
    }

    #[tokio::test]
    async fn vfs_resolves_relative_subdirs_tape_and_blocks_symlink_escape() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(ws.join("sub/dir")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(ws.join("sub/dir/notes.txt"), "nested ok").unwrap();
        fs::write(outside.join("leak.txt"), "nope").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("leak.txt"), ws.join("sub/leak.txt")).unwrap();

        let tape = Arc::new(RwLock::new(TapeStore::new(tmp.path().join("blobs"), 1024)));
        tape.write()
            .unwrap()
            .put_value(
                Some("tape:val:01".into()),
                "n1",
                "c1",
                "JSON",
                serde_json::json!({"ok": true}),
                true,
            )
            .unwrap();

        let vfs = InternalVFS::new(&ws, tape);
        assert_eq!(
            vfs.read("file://sub/dir/notes.txt").await.unwrap(),
            "nested ok"
        );
        assert!(
            vfs.read("tape://tape:val:01")
                .await
                .unwrap()
                .contains("\"ok\": true")
        );
        #[cfg(unix)]
        assert!(vfs.read("file://sub/leak.txt").await.is_err());
    }

    #[tokio::test]
    async fn pipeline_parallel_safe_barrier_unsafe_and_monotonic_guard() {
        let pipe = ToolExecutionPipeline::new(None);
        let events_log = Arc::new(Mutex::new(Vec::<String>::new()));

        let log1 = Arc::clone(&events_log);
        pipe.register_tool(
            ToolSpec {
                name: "fast_read".into(),
                description: "safe parallel read".into(),
                parameters: serde_json::json!({"type":"object","properties":{"k":{"type":"string"}}}),
                concurrency_safe: true,
                owner_plugin: "core".into(),
            },
            Arc::new(move |args| {
                let log1 = Arc::clone(&log1);
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    log1.lock().unwrap().push(format!("read:{}", args["k"]));
                    Ok(serde_json::json!({"read": args["k"]}))
                })
            }),
        )
        .unwrap();

        let log2 = Arc::clone(&events_log);
        pipe.register_tool(
            ToolSpec {
                name: "mutate".into(),
                description: "unsafe barrier tool".into(),
                parameters: serde_json::json!({"type":"object"}),
                concurrency_safe: false,
                owner_plugin: "core".into(),
            },
            Arc::new(move |_| {
                let log2 = Arc::clone(&log2);
                Box::pin(async move {
                    log2.lock().unwrap().push("mutate".into());
                    Ok(serde_json::json!({"mutated": true}))
                })
            }),
        )
        .unwrap();

        pipe.add_monotonic_guard(
            "deny_forbidden",
            Arc::new(|req| {
                let blocked = req.arguments.get("forbid").and_then(|v| v.as_bool()) == Some(true);
                Box::pin(async move {
                    if blocked {
                        Ok(GuardVerdict::Block("forbidden by monotonic guard".into()))
                    } else {
                        Ok(GuardVerdict::Allow)
                    }
                })
            }),
        )
        .unwrap();

        let snap = pipe.snapshot();
        let batch = pipe
            .execute_batch(
                &snap,
                vec![
                    ToolCallRequest {
                        call_id: "1".into(),
                        name: "fast_read".into(),
                        arguments: serde_json::json!({"k": "a"}),
                    },
                    ToolCallRequest {
                        call_id: "2".into(),
                        name: "fast_read".into(),
                        arguments: serde_json::json!({"k": "b"}),
                    },
                    ToolCallRequest {
                        call_id: "3".into(),
                        name: "mutate".into(),
                        arguments: serde_json::json!({}),
                    },
                    ToolCallRequest {
                        call_id: "4".into(),
                        name: "mutate".into(),
                        arguments: serde_json::json!({"forbid": true}),
                    },
                ],
            )
            .await;

        assert!(batch[0].ok && batch[1].ok && batch[2].ok);
        assert!(!batch[3].ok);
        assert_eq!(batch[3].blocked_by.as_deref(), Some("deny_forbidden"));
        // Mutate MUST appear strictly after both parallel reads
        let logged = events_log.lock().unwrap();
        assert_eq!(logged[2], "mutate");
    }

    #[tokio::test]
    async fn loop_handles_ttsr_interrupt_anti_defeatism_and_tape_safe_compaction() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.security.operations_only_chat = true;
        cfg.loop_cfg.context_token_budget = 128;
        cfg.loop_cfg.compaction_trigger_ratio = 0.5;

        let provider = Arc::new(MockProvider::new(vec![
            ModelResponse::text_only("Estimated score is 0.628?"),
            ModelResponse::text_only(
                "Would you like me to proceed with Option A: X or Option B: Y?",
            ),
            ModelResponse::text_only(
                "Verified metric = 0.812 on handle MKWVTFISLLFLFSSAYSRGVFRRDAHKSEVAHRFK.",
            ),
        ]));

        let pipe = Arc::new(ToolExecutionPipeline::new(None));
        let session = Arc::new(RwLock::new(
            SessionStore::open_or_create(tmp.path().join("sess"), Some("s_loop"), "loop").unwrap(),
        ));
        let tape = Arc::new(RwLock::new(TapeStore::new(tmp.path().join("blobs"), 1024)));
        tape.write()
            .unwrap()
            .put_value(
                Some("tape:pin:001".into()),
                "n",
                "c",
                "T",
                serde_json::json!(1),
                true,
            )
            .unwrap();
        tape.write().unwrap().drop_slot("tape:pin:001").unwrap();

        let ttsr = Arc::new(RwLock::new(TtsrEngine::new()));
        ttsr.write()
            .unwrap()
            .register_rule(TtsrRuleSpec {
                id: "no_guessed_metrics".into(),
                pattern: r"\b0\.\d{2,}\?".into(),
                reminder: "Never guess metrics; cite verified receipts.".into(),
                severity: TtsrSeverity::Interrupt,
                max_triggers_per_session: 2,
                owner_plugin: "core".into(),
            })
            .unwrap();

        let ctx_mgr = ContextManager::new("Stable system prefix.", 128, 0.5);
        let mut agent = AgentLoop::new(cfg, provider, pipe, session, tape, ctx_mgr, ttsr, None);

        let res = agent
            .run_turn("Run verified evaluation", Some("Complete verified report"))
            .await
            .unwrap();
        assert_eq!(res.ttsr_triggers.len(), 1);
        assert_eq!(res.anti_defeatism_nudges, 1);
        assert!(res.final_response.contains("[REDACTED_PROTEIN_SEQ_HANDLE]"));
        assert!(
            !res.final_response
                .contains("MKWVTFISLLFLFSSAYSRGVFRRDAHKSEVAHRFK")
        );

        // Verify ContinualHarness verifier gate + rollback + IDF digest
        let mut cont = ContinualHarness::open(tmp.path().join("state")).unwrap();
        assert!(cont.refine("k1", "bad", false, "failed tests").is_err());
        let rev = cont
            .refine(
                "k1",
                "always use director before model selection",
                true,
                "passed",
            )
            .unwrap();
        assert!(
            cont.render_digest("model selection director", 3)
                .unwrap()
                .contains("k1")
        );
        cont.rollback(&rev.revision_id).unwrap();
        assert!(cont.entries().is_empty());

        // Verify ContextManager preserves non-Markov dropped tape UID during compaction
        let cm = ContextManager::new("sys", 256, 0.25);
        let mut drops = BTreeSet::new();
        drops.insert("tape:pin:001".to_string());
        let long_hist: Vec<ChatMessage> = (0..12)
            .map(|i| {
                ChatMessage::simple(
                    "user",
                    if i == 0 {
                        format!("Hold tape:pin:001 {}", "a".repeat(300))
                    } else {
                        format!("turn {i} {}", "b".repeat(300))
                    },
                )
            })
            .collect();
        let built = cm.build_context(&long_hist, None, &drops);
        assert!(built.compacted);
        assert!(
            built
                .messages
                .iter()
                .any(|m| m.content.contains("tape:pin:001"))
        );

        // Verify ContextManager compaction NEVER orphans a role="tool" message at the split boundary!
        let mut tool_hist = Vec::new();
        for i in 0..5 {
            tool_hist.push(ChatMessage::simple(
                "user",
                format!("ask {i} {}", "z".repeat(160)),
            ));
            tool_hist.push(ChatMessage {
                role: "assistant".into(),
                content: String::new(),
                entry_id: None,
                tool_calls: vec![ToolCallRequest {
                    call_id: format!("c_{i}"),
                    name: "probe".into(),
                    arguments: serde_json::json!({"i": i}),
                }],
                tool_call_id: None,
                tool_name: None,
                reasoning_content: None,
                thinking_signature: None,
                ephemeral: false,
            });
            tool_hist.push(ChatMessage {
                role: "tool".into(),
                content: format!("{{\"ok\":true,\"i\":{i}}}"),
                entry_id: None,
                tool_calls: vec![],
                tool_call_id: Some(format!("c_{i}")),
                tool_name: Some("probe".into()),
                reasoning_content: None,
                thinking_signature: None,
                ephemeral: false,
            });
        }
        let tool_built = cm.build_context(&tool_hist, None, &BTreeSet::new());
        assert!(tool_built.compacted);
        for pair in tool_built.messages.windows(2) {
            if pair[1].role == "tool" {
                assert!(
                    pair[0].role == "assistant" && !pair[0].tool_calls.is_empty()
                        || pair[0].role == "tool",
                    "orphaned tool message after role='{}': {:?}",
                    pair[0].role,
                    pair[1]
                );
            }
        }
    }

    #[test]
    fn session_list_o1_and_non_destructive_branch_from() {
        let dir = TempDir::new().unwrap();
        let mut s1 = SessionStore::open_or_create(dir.path(), Some("alpha"), "Alpha Run").unwrap();
        let root = s1
            .append("message", "user", "root prompt", None, BTreeMap::new())
            .unwrap();
        let _branch_a = s1
            .append("message", "assistant", "path A", None, BTreeMap::new())
            .unwrap();

        // Branch back to root non-destructively and append path B
        s1.branch_from(&root.id).unwrap();
        let _branch_b = s1
            .append("message", "assistant", "path B", None, BTreeMap::new())
            .unwrap();
        let msgs = s1.derive_messages(None).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].content, "root prompt");
        assert_eq!(msgs[1].content, "path B");

        // Unknown entry fails cleanly
        assert!(s1.branch_from("e_does_not_exist").is_err());

        // Second session + O(1) listing
        let _s2 = SessionStore::open_or_create(dir.path(), Some("beta"), "Beta Run").unwrap();
        let listed = SessionStore::list_sessions(dir.path()).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(
            listed
                .iter()
                .any(|h| h.session_id == "alpha" && h.title == "Alpha Run")
        );
        assert!(
            listed
                .iter()
                .any(|h| h.session_id == "beta" && h.title == "Beta Run")
        );
    }

    #[test]
    fn malformed_tool_arguments_recover_fenced_json_and_preserve_raw_on_corrupt() {
        assert_eq!(parse_tool_arguments_recoverably(""), serde_json::json!({}));
        assert_eq!(
            parse_tool_arguments_recoverably("```json\n{\"x\": 42}\n```"),
            serde_json::json!({"x": 42})
        );
        let corrupt = parse_tool_arguments_recoverably("{not valid json");
        assert_eq!(corrupt["_raw_arguments"], "{not valid json");
        assert!(
            corrupt["_parse_error"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }

    #[tokio::test]
    async fn subagent_supervisor_parallel_collect_coalesced_inbox_depth_limit_and_cancel() {
        let dir = TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.loop_cfg.max_subagent_depth = 2;

        let pipe = Arc::new(ToolExecutionPipeline::new(None));
        let tape = Arc::new(RwLock::new(TapeStore::new(
            dir.path().join("blobs"),
            64 * 1024,
        )));
        let ttsr = Arc::new(RwLock::new(TtsrEngine::new()));
        let sup = SubagentSupervisor::new(cfg, dir.path().join("sessions"), pipe, tape, ttsr, None);

        // Depth limit enforced fail-closed (parent_depth=2 -> child_depth=3 > 2)
        let denied = sup
            .spawn(
                "too_deep",
                "hi",
                None,
                2,
                Arc::new(MockProvider::new(vec![])),
            )
            .await;
        assert!(denied.is_err());

        // Spawn two parallel subagents and collect both
        let p1 = Arc::new(MockProvider::new(vec![ModelResponse::text_only(
            "finding alpha",
        )]));
        let p2 = Arc::new(MockProvider::new(vec![ModelResponse::text_only(
            "finding beta",
        )]));
        let s1 = sup.spawn("researcher", "q1", None, 0, p1).await.unwrap();
        let s2 = sup.spawn("verifier", "q2", None, 1, p2).await.unwrap();

        let r1 = sup.collect(&s1.subagent_id).await.unwrap();
        let r2 = sup.collect(&s2.subagent_id).await.unwrap();
        assert_eq!(r1.state, SubagentState::Completed);
        assert_eq!(r1.final_response.as_deref(), Some("finding alpha"));
        assert_eq!(r2.state, SubagentState::Completed);
        assert_eq!(r2.final_response.as_deref(), Some("finding beta"));

        let inbox = sup.drain_coalesced_inbox().await.unwrap();
        assert!(inbox.contains("finding alpha"));
        assert!(inbox.contains("finding beta"));
        assert!(sup.drain_coalesced_inbox().await.is_none());

        // Cancel a newly spawned subagent
        let s3 = sup
            .spawn(
                "cancellable",
                "q3",
                None,
                0,
                Arc::new(MockProvider::new(vec![])),
            )
            .await
            .unwrap();
        let cancelled = sup.cancel(&s3.subagent_id).await.unwrap();
        assert_eq!(cancelled.state, SubagentState::Cancelled);
        assert_eq!(sup.list().await.len(), 3);
    }

    #[tokio::test]
    async fn iter2_sse_decoder_overflow_classifier_session_repair_and_blob_vfs_recovery() {
        // 1. SseDecoder handles \r\n split right across chunk boundary without false dispatch
        let mut dec = SseDecoder::new();
        assert!(dec.push_chunk("data: {\"a\":1}\r").is_empty());
        let evs = dec.push_chunk("\n\r\ndata: {\"b\":2}\n\n");
        assert_eq!(evs, vec!["{\"a\":1}", "{\"b\":2}"]);

        // 2. Overflow classifier distinguishes HTTP 413 / token overflow from 429 rate limits
        assert!(is_context_overflow_error(
            "provider returned HTTP 413: prompt is too long"
        ));
        assert!(is_context_overflow_error(
            "context_length_exceeded: maximum context length"
        ));
        assert!(!is_context_overflow_error(
            "provider returned HTTP 429: rate_limit_exceeded"
        ));

        // 3. Session crash/fork tail repair + budgeted derive_model_messages + session://blob/ recovery
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let sess_dir = tmp.path().join("sessions");
        let sha = {
            let mut s = SessionStore::open_or_create(&sess_dir, Some("crash_s"), "crash")
                .unwrap()
                .with_spill_threshold(128);
            s.append("message", "user", "run tool", None, BTreeMap::new())
                .unwrap();
            let big = "M".repeat(4000);
            let e_big = s
                .append("message", "user", big, None, BTreeMap::new())
                .unwrap();
            let mut meta = BTreeMap::new();
            meta.insert(
                "tool_calls".into(),
                serde_json::to_value(vec![ToolCallRequest {
                    call_id: "dangling_call_1".into(),
                    name: "shell_run".into(),
                    arguments: serde_json::json!({"command": "echo hi"}),
                }])
                .unwrap(),
            );
            // Simulate abrupt crash right after assistant tool_call (no role="tool" persisted!)
            s.append("message", "assistant", "", None, meta).unwrap();
            e_big.blob_ref.unwrap()
        };

        // Re-opening automatically repairs the dangling tool call!
        let repaired = Arc::new(RwLock::new(
            SessionStore::open_or_create(&sess_dir, Some("crash_s"), "ignored").unwrap(),
        ));
        let model_msgs = repaired
            .read()
            .unwrap()
            .derive_model_messages(None)
            .unwrap();
        // Spilled message stays compact in model projection, NOT 4000 chars!
        assert!(
            model_msgs[1]
                .content
                .contains(&format!("session://blob/{sha}"))
        );
        assert!(model_msgs[1].content.len() < 2200);
        // Synthetic tool closer appended cleanly
        let last = model_msgs.last().unwrap();
        assert_eq!(last.role, "tool");
        assert_eq!(last.tool_call_id.as_deref(), Some("dangling_call_1"));
        assert!(last.content.contains("TOOL_OUTCOME_UNKNOWN"));

        // Lossless blob recovery via InternalVFS `session://blob/<sha>`
        let tape = Arc::new(RwLock::new(TapeStore::new(tmp.path().join("t"), 1024)));
        let vfs = InternalVFS::new(&ws, tape);
        vfs.attach_session(Arc::clone(&repaired));
        let recovered = vfs.read(&format!("session://blob/{sha}")).await.unwrap();
        assert_eq!(recovered.len(), 4000);
        assert!(recovered.chars().all(|c| c == 'M'));
    }

    #[test]
    fn iter2_hashline_relocates_shifted_anchors_strips_copied_prefixes_and_gives_rich_diagnostics()
    {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("f.py"), "alpha = 1\nbeta = 2\ngamma = 3\n").unwrap();

        let mut ed = HashlineEditor::new(&ws).unwrap();
        let _ = ed.read_tagged("f.py", None, None).unwrap();
        let tag_beta = compute_line_tag("beta = 2");

        // External edit prepends two lines, shifting `beta = 2` from line 2 -> line 4
        fs::write(
            ws.join("f.py"),
            "# header 1\n# header 2\nalpha = 1\nbeta = 2\ngamma = 3\n",
        )
        .unwrap();

        // Model submits old line 2 + accidentally copied `[2#TAG] ` prefix on new_lines!
        let out = ed
            .apply_edits(
                "f.py",
                &[HashlineEditOp {
                    start_line: 2,
                    start_tag: tag_beta,
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["[2#beef] beta = 222".into()],
                }],
                true,
            )
            .unwrap();
        assert_eq!(out.relocated_anchors, vec!["2->4".to_string()]);
        assert_eq!(out.normalized_prefixes, 1);
        assert!(
            fs::read_to_string(ws.join("f.py"))
                .unwrap()
                .contains("beta = 222")
        );

        // Truly stale anchor returns rich context lines for 1-turn self-correction
        let err = ed
            .apply_edits(
                "f.py",
                &[HashlineEditOp {
                    start_line: 4,
                    start_tag: "0000".into(),
                    end_line: None,
                    end_tag: None,
                    new_lines: vec!["x".into()],
                }],
                false,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("Current context:"));
        assert!(err.contains("beta = 222"));
    }

    #[tokio::test]
    async fn iter2_midstream_ttsr_abort_observation_masking_loop_guard_and_command_verifier_refine()
    {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();

        // 1. Pre-compaction observation masking trims bulky older tool output while preserving live UIDs
        let cm = ContextManager::new("sys", 100_000, 0.8);
        let mut drops = BTreeSet::new();
        drops.insert("tape:keep:99".to_string());
        let mut hist = vec![
            ChatMessage {
                role: "tool".into(),
                content: "A".repeat(2500),
                entry_id: None,
                tool_calls: vec![],
                tool_call_id: Some("t1".into()),
                tool_name: Some("shell_run".into()),
                reasoning_content: None,
                thinking_signature: None,
                ephemeral: false,
            },
            ChatMessage {
                role: "tool".into(),
                content: format!("tape:keep:99 {}", "B".repeat(2500)),
                entry_id: None,
                tool_calls: vec![],
                tool_call_id: Some("t2".into()),
                tool_name: Some("tape_drop".into()),
                reasoning_content: None,
                thinking_signature: None,
                ephemeral: false,
            },
        ];
        for i in 0..8 {
            hist.push(ChatMessage::simple("user", format!("recent {i}")));
        }
        let built = cm.build_context(&hist, None, &drops);
        assert_eq!(built.masked_observations, 1);
        assert!(
            built
                .messages
                .iter()
                .any(|m| m.content.contains("[Observation masked"))
        );
        assert!(
            built
                .messages
                .iter()
                .any(|m| m.content.contains("tape:keep:99") && m.content.len() > 2500)
        );

        // 2. True mid-stream TTSR abort on chunked MockProvider + ToolCallLoopGuard break!
        let pipe = Arc::new(ToolExecutionPipeline::new(None));
        pipe.register_tool(
            ToolSpec {
                name: "noop".into(),
                description: "noop".into(),
                parameters: serde_json::json!({"type": "object"}),
                concurrency_safe: true,
                owner_plugin: "core".into(),
            },
            Arc::new(|_| Box::pin(async { Ok(serde_json::json!({"ok": true})) })),
        )
        .unwrap();

        let repeat_tc = ToolCallRequest {
            call_id: "c_rep".into(),
            name: "noop".into(),
            arguments: serde_json::json!({"x": 1}),
        };
        let provider = Arc::new(
            MockProvider::new(vec![
                // Chunked stream hits `0.628?` mid-stream and aborts BEFORE emitting trailing garbage!
                ModelResponse::text_only("First part 0.628? NEVER_REACHED_TAIL"),
                // Then repeats identical tool call 3 consecutive times -> LoopGuard breaks it!
                ModelResponse {
                    content: String::new(),
                    tool_calls: vec![repeat_tc.clone()],
                    finish_reason: "tool_calls".into(),
                    reasoning_content: Some("thinking step 1".into()),
                    thinking_signature: None,
                    usage: TokenUsage::default(),
                },
                ModelResponse {
                    content: String::new(),
                    tool_calls: vec![repeat_tc.clone()],
                    finish_reason: "tool_calls".into(),
                    reasoning_content: None,
                    thinking_signature: None,
                    usage: TokenUsage::default(),
                },
                ModelResponse {
                    content: String::new(),
                    tool_calls: vec![repeat_tc],
                    finish_reason: "tool_calls".into(),
                    reasoning_content: None,
                    thinking_signature: None,
                    usage: TokenUsage::default(),
                },
                ModelResponse::text_only("Recovered after loop guard."),
            ])
            .with_stream_chunks(8),
        );

        let seen_stream = Arc::new(Mutex::new(String::new()));
        let seen_c = Arc::clone(&seen_stream);

        let session = Arc::new(RwLock::new(
            SessionStore::open_or_create(tmp.path().join("sess2"), Some("s_mid"), "mid").unwrap(),
        ));
        let tape = Arc::new(RwLock::new(TapeStore::new(tmp.path().join("b2"), 1024)));
        let ttsr = Arc::new(RwLock::new(TtsrEngine::new()));
        ttsr.write()
            .unwrap()
            .register_rule(TtsrRuleSpec {
                id: "no_guess".into(),
                pattern: r"\b0\.\d{2,}\?".into(),
                reminder: "Do not guess".into(),
                severity: TtsrSeverity::Interrupt,
                max_triggers_per_session: 2,
                owner_plugin: "core".into(),
            })
            .unwrap();
        let mut agent = AgentLoop::new(
            Config::default(),
            provider,
            pipe,
            Arc::clone(&session),
            tape,
            ContextManager::new("sys", 64_000, 0.8),
            ttsr,
            None,
        )
        .with_stream_sink(Arc::new(move |ev| {
            if let StreamEvent::TextDelta(t) = ev {
                seen_c.lock().unwrap().push_str(&t);
            }
        }));

        let res = agent.run_turn("go", None).await.unwrap();
        assert_eq!(res.ttsr_triggers.len(), 1);
        assert_eq!(res.loop_guard_breaks, 1);
        assert_eq!(res.final_response, "Recovered after loop guard.");
        // Prove mid-stream abort stopped BEFORE `NEVER_REACHED_TAIL` was emitted!
        assert!(!seen_stream.lock().unwrap().contains("NEVER_REACHED_TAIL"));
        // Prove `reasoning_content` was persisted in SessionStore metadata!
        let saved = session.read().unwrap().derive_messages(None).unwrap();
        assert!(
            saved
                .iter()
                .any(|m| m.reasoning_content.as_deref() == Some("thinking step 1"))
        );

        // 3. Command-backed ContinualHarness verifier gate rejects failing command & commits passing command
        let mut cont = ContinualHarness::open(tmp.path().join("cont")).unwrap();
        assert!(
            cont.refine_with_command(
                "bad_rule",
                "x",
                EntryKind::Skill,
                EntryScope::Local,
                "exit 1",
                &ws
            )
            .is_err()
        );
        let (rev, cmd_out) = cont
            .refine_with_command(
                "good_rule",
                "always run pytest",
                EntryKind::Skill,
                EntryScope::Global,
                "echo verified_ok",
                &ws,
            )
            .unwrap();
        assert_eq!(rev.kind, EntryKind::Skill);
        assert_eq!(rev.scope, EntryScope::Global);
        assert!(cmd_out.contains("verified_ok"));
    }
}
