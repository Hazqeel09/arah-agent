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
pub use continual::{
    AutoRefineEvent, AutoRefineTriggerState, ContinualHarness, EntryKind, EntryScope,
    HarnessRevision, capture_workspace_fingerprint, capture_worktree_fingerprint,
};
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
            .set_title_o1("🚀 Experiment\nAlpha - 日本語テスト".repeat(6).as_str())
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

    #[test]
    fn auto_refine_worktree_fingerprint_detects_edits_ignores_state_and_stabilizes_on_noop() {
        let tmp = TempDir::new().unwrap();
        let non_git = tmp.path().join("plain");
        fs::create_dir_all(&non_git).unwrap();
        assert!(capture_worktree_fingerprint(&non_git).is_none());

        let ws = tmp.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let init_status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&ws)
            .status()
            .expect("git init");
        assert!(init_status.success());

        fs::write(ws.join("src.txt"), "v1\n").unwrap();
        let add_status = std::process::Command::new("git")
            .args(["add", "src.txt"])
            .current_dir(&ws)
            .status()
            .expect("git add");
        assert!(add_status.success());
        let commit_status = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .current_dir(&ws)
            .status()
            .expect("git commit");
        assert!(commit_status.success());

        let fp1 = capture_worktree_fingerprint(&ws).expect("initial fingerprint");
        let fp2 = capture_worktree_fingerprint(&ws).expect("noop fingerprint");
        assert_eq!(fp1, fp2);

        // Internal state, build, and Python cache directories must NOT perturb the worktree fingerprint
        fs::create_dir_all(ws.join(".arah-agent")).unwrap();
        fs::write(ws.join(".arah-agent/continual_history.jsonl"), "noise\n").unwrap();
        fs::create_dir_all(ws.join("target")).unwrap();
        fs::write(ws.join("target/artifact.bin"), "noise\n").unwrap();
        fs::create_dir_all(ws.join(".pytest_cache")).unwrap();
        fs::write(ws.join(".pytest_cache/README.md"), "cache\n").unwrap();
        fs::create_dir_all(ws.join("__pycache__")).unwrap();
        fs::write(ws.join("__pycache__/mod.pyc"), "pyc\n").unwrap();
        assert_eq!(
            capture_worktree_fingerprint(&ws).as_deref(),
            Some(fp1.as_str())
        );

        // Tracked edit changes fingerprint and stays stable afterwards
        fs::write(ws.join("src.txt"), "v2\n").unwrap();
        let fp3 = capture_worktree_fingerprint(&ws).expect("tracked edit fingerprint");
        assert_ne!(fp1, fp3);
        assert_eq!(
            capture_worktree_fingerprint(&ws).as_deref(),
            Some(fp3.as_str())
        );

        // Untracked create & same-length in-place edit both change fingerprint
        fs::write(ws.join("notes.txt"), "aaa\n").unwrap();
        let fp4 = capture_worktree_fingerprint(&ws).expect("untracked create fingerprint");
        assert_ne!(fp3, fp4);
        fs::write(ws.join("notes.txt"), "bbb\n").unwrap();
        let fp5 = capture_worktree_fingerprint(&ws).expect("untracked edit fingerprint");
        assert_ne!(fp4, fp5);
    }

    #[test]
    fn auto_refine_trigger_state_cooldown_interval_and_continual_dedup_diff() {
        let mut st = AutoRefineTriggerState::new();
        assert!(st.should_distill_now(1_000, 300_000, None));
        let d1 = AutoRefineTriggerState::content_digest("lesson-a");
        st.mark_distilled(1_000, d1.clone());
        assert!(st.is_duplicate_digest(&d1));
        assert!(!st.should_distill_now(100_000, 300_000, None));
        assert!(st.should_distill_now(100_000, 300_000, Some("compaction")));
        assert!(st.should_distill_now(301_000, 300_000, None));

        assert_eq!(st.bump_branch_version(), 1);
        assert_eq!(st.last_distill_ms, 0);
        assert!(!st.is_duplicate_digest(&d1));
        assert!(st.should_distill_now(100_000, 300_000, None));

        let hits: Vec<bool> = (0..6).map(|_| st.record_settled_turn(3)).collect();
        assert_eq!(hits, vec![false, false, true, false, false, true]);

        let tmp = TempDir::new().unwrap();
        let mut cont = ContinualHarness::open(tmp.path().join("state")).unwrap();
        let rev1 = cont
            .distill_verified_lesson(
                "rule.test",
                "always run cargo test",
                EntryKind::Memory,
                EntryScope::Local,
                "verified once",
            )
            .unwrap()
            .expect("first lesson commits");
        assert!(
            cont.distill_verified_lesson(
                "rule.test",
                "always run cargo test",
                EntryKind::Memory,
                EntryScope::Local,
                "duplicate",
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(cont.list_revisions().len(), 1);

        let rev2 = cont
            .distill_verified_lesson(
                "rule.test",
                "always run cargo test --workspace",
                EntryKind::Memory,
                EntryScope::Local,
                "verified update",
            )
            .unwrap()
            .expect("updated lesson commits");
        assert_eq!(cont.list_revisions().len(), 2);
        assert_eq!(
            cont.latest_revision().map(|r| r.revision_id.as_str()),
            Some(rev2.revision_id.as_str())
        );
        assert_ne!(rev1.revision_id, rev2.revision_id);
        let diff = ContinualHarness::render_revision_diff(&rev2);
        assert!(diff.contains("-always run cargo test"));
        assert!(diff.contains("+always run cargo test --workspace"));
    }

    #[tokio::test]
    async fn auto_refine_verifier_retries_passes_distills_streams_full_output_and_antispin() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&ws)
                .status()
                .expect("git init")
                .success()
        );
        fs::write(ws.join("README.md"), "hello\n").unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["add", "README.md"])
                .current_dir(&ws)
                .status()
                .expect("git add")
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-q",
                    "-m",
                    "init",
                ])
                .current_dir(&ws)
                .status()
                .expect("git commit")
                .success()
        );

        let pipe = Arc::new(ToolExecutionPipeline::new(None));
        let ws_tool = ws.clone();
        pipe.register_tool(
            ToolSpec {
                name: "create_marker".into(),
                description: "Create verified.ok marker file".into(),
                parameters: serde_json::json!({"type": "object"}),
                concurrency_safe: false,
                owner_plugin: "core".into(),
            },
            Arc::new(move |_| {
                let ws_tool = ws_tool.clone();
                Box::pin(async move {
                    fs::write(ws_tool.join("verified.ok"), "ok\n")?;
                    Ok(serde_json::json!({
                        "status": "created",
                        "log": "line1\nline2\nline3"
                    }))
                })
            }),
        )
        .unwrap();

        let mut cfg = Config::default();
        cfg.loop_cfg.auto_refine_turn_verification = true;
        cfg.loop_cfg.auto_refine_max_passes = 2;
        cfg.loop_cfg.auto_refine_verifier_commands = vec!["test -f verified.ok".into()];
        cfg.loop_cfg.enable_continual_refine = true;
        cfg.loop_cfg.auto_refine_cooldown_ms = 0;

        let provider = Arc::new(MockProvider::new(vec![
            ModelResponse::text_only("Initial attempt before verifier runs."),
            ModelResponse {
                content: String::new(),
                tool_calls: vec![ToolCallRequest {
                    call_id: "c_fix".into(),
                    name: "create_marker".into(),
                    arguments: serde_json::json!({}),
                }],
                finish_reason: "tool_calls".into(),
                reasoning_content: None,
                thinking_signature: None,
                usage: TokenUsage::default(),
            },
            ModelResponse::text_only("Created verified.ok to satisfy verifier."),
        ]));

        let session = Arc::new(RwLock::new(
            SessionStore::open_or_create(tmp.path().join("sess"), Some("s_ar"), "ar").unwrap(),
        ));
        let tape = Arc::new(RwLock::new(TapeStore::new(tmp.path().join("blobs"), 1024)));
        let ttsr = Arc::new(RwLock::new(TtsrEngine::new()));
        let continual = Arc::new(RwLock::new(
            ContinualHarness::open(tmp.path().join("cont")).unwrap(),
        ));

        let phases = Arc::new(Mutex::new(Vec::<String>::new()));
        let phases_c = Arc::clone(&phases);
        let tool_ends = Arc::new(Mutex::new(Vec::<(String, Option<String>, usize)>::new()));
        let tool_ends_c = Arc::clone(&tool_ends);

        let mut agent = AgentLoop::new(
            cfg,
            provider,
            pipe,
            Arc::clone(&session),
            tape,
            ContextManager::new("Stable prefix.", 64_000, 0.8),
            ttsr,
            Some(Arc::clone(&continual)),
        )
        .with_auto_refine_env(&ws, true, Vec::new())
        .with_stream_sink(Arc::new(move |ev| match ev {
            StreamEvent::ToolEnd {
                name,
                output_full,
                output_lines,
                ..
            } => {
                tool_ends_c
                    .lock()
                    .unwrap()
                    .push((name, output_full, output_lines));
            }
            StreamEvent::AutoRefine { phase, .. } => {
                phases_c.lock().unwrap().push(phase);
            }
            _ => {}
        }));

        let out = agent
            .run_turn("Ensure verified.ok exists", None)
            .await
            .unwrap();
        assert_eq!(out.auto_refine_passes, 1);
        assert_eq!(
            *phases.lock().unwrap(),
            vec!["checking", "retrying", "checking", "passed", "distilled"]
        );
        assert!(out.auto_refine_events.iter().all(|e| e.pass >= 1));
        assert_eq!(
            out.auto_refine_events
                .iter()
                .map(|e| (e.phase.as_str(), e.pass))
                .collect::<Vec<_>>(),
            vec![
                ("checking", 1),
                ("retrying", 1),
                ("checking", 2),
                ("passed", 2),
                ("distilled", 2),
            ]
        );
        {
            let ends = tool_ends.lock().unwrap();
            assert_eq!(ends.len(), 1);
            assert_eq!(ends[0].0, "create_marker");
            assert!(ends[0].1.as_deref().is_some_and(|s| s.contains("created")));
            assert!(ends[0].2 >= 1);
        }

        let saved_msgs = session.read().unwrap().derive_messages(None).unwrap();
        assert!(
            saved_msgs.iter().any(|m| m.role == "user"
                && m.content.contains("[AUTO-REFINE VERIFIER FAILED pass 1/2]"))
        );
        assert!(session.read().unwrap().entries().iter().any(|e| {
            e.role == "user"
                && e.content.contains("[AUTO-REFINE VERIFIER FAILED pass 1/2]")
                && e.metadata
                    .get("auto_refine")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                && e.metadata
                    .get("internal")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
        }));
        assert!(
            continual
                .read()
                .unwrap()
                .entries()
                .contains_key("auto_refine.recovery")
        );

        // Anti-spin: unchanged git worktree stops immediately on pass 1 instead of burning max_passes!
        let ws_spin = tmp.path().join("ws_spin");
        fs::create_dir_all(&ws_spin).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&ws_spin)
                .status()
                .expect("git init spin")
                .success()
        );
        fs::write(ws_spin.join("README.md"), "spin\n").unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["add", "README.md"])
                .current_dir(&ws_spin)
                .status()
                .expect("git add spin")
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-q",
                    "-m",
                    "init",
                ])
                .current_dir(&ws_spin)
                .status()
                .expect("git commit spin")
                .success()
        );

        let mut spin_cfg = Config::default();
        spin_cfg.loop_cfg.auto_refine_turn_verification = true;
        spin_cfg.loop_cfg.auto_refine_max_passes = 4;
        spin_cfg.loop_cfg.auto_refine_verifier_commands = vec!["test -f never_created.ok".into()];

        let spin_provider = Arc::new(MockProvider::new(vec![
            ModelResponse::text_only("First failed attempt."),
            ModelResponse::text_only("Second attempt without touching workspace."),
            ModelResponse::text_only("Should never be reached due to anti-spin."),
        ]));
        let spin_session = Arc::new(RwLock::new(
            SessionStore::open_or_create(tmp.path().join("sess_spin"), Some("s_spin"), "spin")
                .unwrap(),
        ));
        let mut spin_agent = AgentLoop::new(
            spin_cfg,
            spin_provider,
            Arc::new(ToolExecutionPipeline::new(None)),
            spin_session,
            Arc::new(RwLock::new(TapeStore::new(
                tmp.path().join("blobs_spin"),
                1024,
            ))),
            ContextManager::new("Stable prefix.", 64_000, 0.8),
            Arc::new(RwLock::new(TtsrEngine::new())),
            None,
        )
        .with_auto_refine_env(&ws_spin, true, Vec::new());

        let spin_out = spin_agent.run_turn("Try fixing", None).await.unwrap();
        assert_eq!(spin_out.turns_executed, 2);
        assert_eq!(spin_out.auto_refine_passes, 1);
        assert!(
            spin_out
                .auto_refine_events
                .iter()
                .any(|e| e.phase == "stopped" && e.summary.contains("unchanged"))
        );
    }

    #[tokio::test]
    async fn auto_refine_self_review_strips_marker_and_security_blocks_shell_verifiers() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws_review");
        fs::create_dir_all(&ws).unwrap();

        let mut cfg = Config::default();
        cfg.loop_cfg.auto_refine_turn_verification = true;
        cfg.loop_cfg.auto_refine_verifier_commands.clear();

        let long_reply = "A".repeat(240);
        let provider = Arc::new(MockProvider::new(vec![
            ModelResponse::text_only(long_reply),
            ModelResponse::text_only("[AUTO_REFINE_OK] Verified final summary."),
        ]));
        let session = Arc::new(RwLock::new(
            SessionStore::open_or_create(tmp.path().join("sess_rev"), Some("s_rev"), "rev")
                .unwrap(),
        ));
        let mut agent = AgentLoop::new(
            cfg,
            provider,
            Arc::new(ToolExecutionPipeline::new(None)),
            session,
            Arc::new(RwLock::new(TapeStore::new(tmp.path().join("b_rev"), 1024))),
            ContextManager::new("Stable prefix.", 64_000, 0.8),
            Arc::new(RwLock::new(TtsrEngine::new())),
            None,
        )
        .with_auto_refine_env(&ws, true, Vec::new());

        let out = agent.run_turn("Summarize findings", None).await.unwrap();
        assert_eq!(out.auto_refine_passes, 1);
        assert_eq!(out.final_response, "Verified final summary.");
        assert!(out.auto_refine_events.iter().any(|e| e.phase == "checking"));
        assert!(out.auto_refine_events.iter().any(|e| e.phase == "passed"));

        // Security gate: `allow_shell_tool = false` must refuse verifier command execution
        let mut sec_cfg = Config::default();
        sec_cfg.loop_cfg.auto_refine_turn_verification = true;
        sec_cfg.loop_cfg.auto_refine_verifier_commands = vec!["touch blocked.flag".into()];
        let mut sec_agent = AgentLoop::new(
            sec_cfg,
            Arc::new(MockProvider::new(vec![ModelResponse::text_only("Done.")])),
            Arc::new(ToolExecutionPipeline::new(None)),
            Arc::new(RwLock::new(
                SessionStore::open_or_create(tmp.path().join("sess_sec"), Some("s_sec"), "sec")
                    .unwrap(),
            )),
            Arc::new(RwLock::new(TapeStore::new(tmp.path().join("b_sec"), 1024))),
            ContextManager::new("Stable prefix.", 64_000, 0.8),
            Arc::new(RwLock::new(TtsrEngine::new())),
            None,
        )
        .with_auto_refine_env(&ws, false, Vec::new());

        let sec_out = sec_agent.run_turn("Run check", None).await.unwrap();
        assert!(!ws.join("blocked.flag").exists());
        assert!(
            sec_out
                .auto_refine_events
                .iter()
                .any(|e| e.phase == "stopped")
        );
    }

    #[tokio::test]
    async fn iter2_tool_display_formatter_and_loop_tool_end_multiline_metadata() {
        let stdout_50 = (1..=50)
            .map(|i| format!("output line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let shell_json = serde_json::json!({
            "exit_code": 0,
            "stdout": stdout_50,
            "stderr": "",
            "timed_out": false
        });
        let formatted = arah_types::format_tool_output_for_display("shell_run", &shell_json, None);
        assert_eq!(formatted.lines().count(), 50);

        let stored_text = serde_json::to_string(&shell_json).unwrap();
        let stored_fmt = arah_types::format_stored_tool_text_for_display("shell_run", &stored_text);
        assert_eq!(stored_fmt.lines().count(), 50);

        let err_shell = serde_json::json!({
            "exit_code": 1,
            "stdout": "line a\nline b",
            "stderr": "fatal error",
            "timed_out": false
        });
        let err_fmt = arah_types::format_tool_output_for_display("shell_run", &err_shell, None);
        assert!(err_fmt.contains("line a\nline b"));
        assert!(err_fmt.contains("[stderr]\nfatal error"));
        assert!(err_fmt.contains("[exit_code: 1]"));

        // End-to-end through AgentLoop: ToolEnd emits output_lines == 50 and SessionStore
        // persists ok, elapsed_ms, and output_lines metadata while keeping compact model JSON.
        let tmp = TempDir::new().unwrap();
        let pipe = Arc::new(ToolExecutionPipeline::new(None));
        let shell_payload = shell_json.clone();
        pipe.register_tool(
            ToolSpec {
                name: "shell_run".into(),
                description: "mock shell".into(),
                parameters: serde_json::json!({"type": "object"}),
                concurrency_safe: false,
                owner_plugin: "core".into(),
            },
            Arc::new(move |_| {
                let val = shell_payload.clone();
                Box::pin(async move { Ok(val) })
            }),
        )
        .unwrap();

        let provider = Arc::new(MockProvider::new(vec![
            ModelResponse {
                content: String::new(),
                tool_calls: vec![ToolCallRequest {
                    call_id: "c_shell".into(),
                    name: "shell_run".into(),
                    arguments: serde_json::json!({"command": "seq 1 50"}),
                }],
                finish_reason: "tool_calls".into(),
                reasoning_content: None,
                thinking_signature: None,
                usage: TokenUsage::default(),
            },
            ModelResponse::text_only("Done running shell command."),
        ]));
        let session = Arc::new(RwLock::new(
            SessionStore::open_or_create(tmp.path().join("sess"), Some("s_fmt"), "fmt").unwrap(),
        ));
        let observed_lines = Arc::new(Mutex::new(Vec::<(usize, Option<String>)>::new()));
        let obs_c = Arc::clone(&observed_lines);

        let mut agent = AgentLoop::new(
            Config::default(),
            provider,
            pipe,
            Arc::clone(&session),
            Arc::new(RwLock::new(TapeStore::new(tmp.path().join("blobs"), 1024))),
            ContextManager::new("Stable prefix.", 64_000, 0.8),
            Arc::new(RwLock::new(TtsrEngine::new())),
            None,
        )
        .with_stream_sink(Arc::new(move |ev| {
            if let StreamEvent::ToolEnd {
                output_lines,
                output_full,
                ..
            } = ev
            {
                obs_c.lock().unwrap().push((output_lines, output_full));
            }
        }));

        let _ = agent.run_turn("run seq", None).await.unwrap();
        let obs = observed_lines.lock().unwrap();
        assert_eq!(obs.len(), 1);
        assert_eq!(obs[0].0, 50);
        assert!(
            obs[0]
                .1
                .as_deref()
                .is_some_and(|s| s.starts_with("output line 1\noutput line 2"))
        );

        let store = session.read().unwrap();
        let tool_entry = store
            .entries()
            .iter()
            .find(|e| e.role == "tool")
            .expect("persisted tool entry");
        assert_eq!(
            tool_entry
                .metadata
                .get("ok")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert!(
            tool_entry
                .metadata
                .get("elapsed_ms")
                .and_then(serde_json::Value::as_u64)
                .is_some()
        );
        assert_eq!(
            tool_entry
                .metadata
                .get("output_lines")
                .and_then(serde_json::Value::as_u64),
            Some(50)
        );
    }

    #[tokio::test]
    async fn iter2_auto_refine_verifier_blocked_by_monotonic_guard_and_nongit_antispin() {
        let tmp = TempDir::new().unwrap();

        // 1. Mode 1A verifier command MUST be blocked by a registered MonotonicGuard.
        let ws_guard = tmp.path().join("ws_guard");
        fs::create_dir_all(&ws_guard).unwrap();
        let pipe = Arc::new(ToolExecutionPipeline::new(None));
        pipe.add_monotonic_guard(
            "deny_touch_verifier",
            Arc::new(|req| {
                let is_blocked = req.name == "shell_run"
                    && req
                        .arguments
                        .get("command")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|c| c.contains("touch"));
                Box::pin(async move {
                    if is_blocked {
                        Ok(GuardVerdict::Block(
                            "touch forbidden by policy guard".into(),
                        ))
                    } else {
                        Ok(GuardVerdict::Allow)
                    }
                })
            }),
        )
        .unwrap();

        let mut guard_cfg = Config::default();
        guard_cfg.loop_cfg.auto_refine_turn_verification = true;
        guard_cfg.loop_cfg.auto_refine_verifier_commands = vec!["touch leaked.flag".into()];

        let mut guard_agent = AgentLoop::new(
            guard_cfg,
            Arc::new(MockProvider::new(vec![ModelResponse::text_only("Done.")])),
            pipe,
            Arc::new(RwLock::new(
                SessionStore::open_or_create(tmp.path().join("sess_g"), Some("s_g"), "g").unwrap(),
            )),
            Arc::new(RwLock::new(TapeStore::new(tmp.path().join("b_g"), 1024))),
            ContextManager::new("Stable prefix.", 64_000, 0.8),
            Arc::new(RwLock::new(TtsrEngine::new())),
            None,
        )
        .with_auto_refine_env(&ws_guard, true, Vec::new());

        let guard_out = guard_agent.run_turn("Verify", None).await.unwrap();
        assert!(!ws_guard.join("leaked.flag").exists());
        assert!(guard_out.auto_refine_events.iter().any(|e| {
            e.phase == "stopped"
                && !e.verifier_passed
                && e.summary.contains("deny_touch_verifier")
                && e.summary.contains("touch forbidden by policy guard")
        }));

        // 2. Non-git workspace stops immediately on unchanged workspace anti-spin.
        let ws_nongit = tmp.path().join("ws_nongit");
        fs::create_dir_all(&ws_nongit).unwrap();
        fs::write(ws_nongit.join("main.txt"), "hello\n").unwrap();
        assert!(capture_worktree_fingerprint(&ws_nongit).is_none());
        assert!(capture_workspace_fingerprint(&ws_nongit).is_some());

        let mut nongit_cfg = Config::default();
        nongit_cfg.loop_cfg.auto_refine_turn_verification = true;
        nongit_cfg.loop_cfg.auto_refine_max_passes = 4;
        nongit_cfg.loop_cfg.auto_refine_verifier_commands = vec!["test -f never_created.ok".into()];

        let mut nongit_agent = AgentLoop::new(
            nongit_cfg,
            Arc::new(MockProvider::new(vec![
                ModelResponse::text_only("Attempt 1."),
                ModelResponse::text_only("Attempt 2 without edits."),
                ModelResponse::text_only("Should never execute."),
            ])),
            Arc::new(ToolExecutionPipeline::new(None)),
            Arc::new(RwLock::new(
                SessionStore::open_or_create(tmp.path().join("sess_ng"), Some("s_ng"), "ng")
                    .unwrap(),
            )),
            Arc::new(RwLock::new(TapeStore::new(tmp.path().join("b_ng"), 1024))),
            ContextManager::new("Stable prefix.", 64_000, 0.8),
            Arc::new(RwLock::new(TtsrEngine::new())),
            None,
        )
        .with_auto_refine_env(&ws_nongit, true, Vec::new());

        let nongit_out = nongit_agent.run_turn("Try non-git", None).await.unwrap();
        assert_eq!(nongit_out.turns_executed, 2);
        assert_eq!(nongit_out.auto_refine_passes, 1);
        assert!(
            nongit_out
                .auto_refine_events
                .iter()
                .any(|e| e.phase == "stopped" && e.summary.contains("unchanged"))
        );
    }

    #[tokio::test]
    async fn iter2_auto_refine_ok_stripped_before_session_persistence_and_internal_meta() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws_meta");
        fs::create_dir_all(&ws).unwrap();

        let mut cfg = Config::default();
        cfg.loop_cfg.auto_refine_turn_verification = true;
        cfg.loop_cfg.auto_refine_verifier_commands.clear();

        let initial_answer = format!("Detailed answer: {}", "B".repeat(220));
        let pipe = Arc::new(ToolExecutionPipeline::new(None));
        pipe.register_tool(
            ToolSpec {
                name: "quick_read".into(),
                description: "read only check".into(),
                parameters: serde_json::json!({"type": "object"}),
                concurrency_safe: true,
                owner_plugin: "core".into(),
            },
            Arc::new(|_| Box::pin(async { Ok(serde_json::json!({"content": "verified"})) })),
        )
        .unwrap();

        // Turn 1 produces initial_answer (>200 chars -> triggers Mode 1B self-review).
        // Turn 2 emits interim tool narration + tool call.
        // Turn 3 replies ONLY `[AUTO_REFINE_OK]` -> stripped before SessionStore persistence
        // and restores `initial_answer` (NOT the interim tool narration).
        let provider = Arc::new(MockProvider::new(vec![
            ModelResponse::text_only(initial_answer.clone()),
            ModelResponse {
                content: "Checking file before confirming...".into(),
                tool_calls: vec![ToolCallRequest {
                    call_id: "c_chk".into(),
                    name: "quick_read".into(),
                    arguments: serde_json::json!({}),
                }],
                finish_reason: "tool_calls".into(),
                reasoning_content: None,
                thinking_signature: None,
                usage: TokenUsage::default(),
            },
            ModelResponse::text_only("[AUTO_REFINE_OK]"),
        ]));

        let session = Arc::new(RwLock::new(
            SessionStore::open_or_create(tmp.path().join("sess_m"), Some("s_m"), "m").unwrap(),
        ));
        let mut agent = AgentLoop::new(
            cfg,
            provider,
            pipe,
            Arc::clone(&session),
            Arc::new(RwLock::new(TapeStore::new(tmp.path().join("b_m"), 1024))),
            ContextManager::new("Stable prefix.", 64_000, 0.8),
            Arc::new(RwLock::new(TtsrEngine::new())),
            None,
        )
        .with_auto_refine_env(&ws, true, Vec::new());

        let out = agent.run_turn("Summarize and check", None).await.unwrap();
        assert_eq!(out.final_response, initial_answer);
        assert!(!out.final_response.contains("[AUTO_REFINE_OK]"));

        let store = session.read().unwrap();
        assert!(
            !store
                .entries()
                .iter()
                .any(|e| e.role == "assistant" && e.content.contains("[AUTO_REFINE_OK]"))
        );
        let review_entry = store
            .entries()
            .iter()
            .find(|e| e.role == "user" && e.content.contains("[AUTO-REFINE REVIEW"))
            .expect("persisted internal auto-refine review prompt");
        assert_eq!(
            review_entry
                .metadata
                .get("auto_refine")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            review_entry
                .metadata
                .get("internal")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
    }
}
