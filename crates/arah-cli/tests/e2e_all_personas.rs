//! Comprehensive LIVE End-to-End Integration Tests covering ALL 5 user personas
//! and all 5 compiled native Rust CLI binaries.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde_json::json;
use tempfile::TempDir;

use arah_cli::ArahAgentApp;
use arah_config::LoadOptions;
use arah_core::compute_line_tag;
use arah_kernel::{PluginLanguage, scaffold_plugin};
use arah_remote::RemoteClient;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn live_arah_python() -> PathBuf {
    repo_root().parent().unwrap().join("arah/.venv/bin/python")
}

fn live_demotic_python() -> PathBuf {
    let parent = repo_root().parent().unwrap().to_path_buf();
    let dm = parent.join("demotic/.venv/bin/python");
    if dm.is_file() {
        dm
    } else {
        parent.join("openrose/.venv/bin/python")
    }
}

#[tokio::test]
async fn persona_1_bare_harness_and_live_e2ee_v2_daemon() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("notes.txt"), "line1\nline2\nline3\n").unwrap();

    let opts = LoadOptions {
        profile: Some("core".into()),
        workspace: Some(tmp.path().to_path_buf()),
        cli_overrides: vec!["remote.port=0".into()],
        ..Default::default()
    };
    let app = Arc::new(ArahAgentApp::boot(tmp.path(), opts).await.unwrap());

    // Bare profile MUST NOT load arah, demotic, or synergy!
    let loaded = app.loaded_plugins().await;
    assert_eq!(loaded, vec!["core"]);
    let tool_names: Vec<String> = app
        .services
        .pipeline
        .list_specs()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(!tool_names.iter().any(|n| n.starts_with("arah_")));
    assert!(!tool_names.iter().any(|n| n.starts_with("demotic_")));
    assert!(!tool_names.iter().any(|n| n.starts_with("synergy_")));

    // Hashline read + verified edit
    let hread = app
        .call_tool("hashline_read", json!({"path": "notes.txt"}))
        .await;
    assert!(hread.ok);
    let tag2 = compute_line_tag("line2");
    let hedit = app
        .call_tool(
            "hashline_edit",
            json!({
                "path": "notes.txt",
                "edits": [{
                    "start_line": 2,
                    "start_tag": tag2,
                    "new_lines": ["line2_updated"]
                }]
            }),
        )
        .await;
    assert!(hedit.ok, "edit failed: {:?}", hedit.error);
    assert!(
        hedit.output["diff"]
            .as_str()
            .unwrap()
            .contains("+line2_updated")
    );

    // Live persistent python_repl + tape_drop + vfs_read(tape://)
    let py = app
        .call_tool("python_repl", json!({"code": "val = 7 * 6; val"}))
        .await;
    assert!(py.ok);
    assert_eq!(py.output["value"], json!(42));

    let dropped = app
        .call_tool(
            "tape_drop",
            json!({"uid": "tape:bare:1", "value": {"answer": 42}}),
        )
        .await;
    assert!(dropped.ok);

    // Live E2EE v2 Remote Daemon + Authenticated Client RPC!
    let daemon = app.start_remote_daemon().await.unwrap();
    let token = daemon.state.issue_pairing_token(Some(60)).await;
    let mut client = RemoteClient::connect(&daemon.ws_url(), &token)
        .await
        .unwrap();

    let remote_status = client.rpc("status", json!({})).await.unwrap();
    assert_eq!(remote_status["profile"], json!("core"));

    let remote_vfs = client
        .rpc("vfs_read", json!({"uri": "tape://tape:bare:1"}))
        .await
        .unwrap();
    assert!(remote_vfs["content"].as_str().unwrap().contains("42"));

    let remote_wd = client
        .rpc(
            "call_tool",
            json!({"name": "watchdog_status", "arguments": {}}),
        )
        .await
        .unwrap();
    assert_eq!(remote_wd["ok"], json!(true));

    client.close().await;
    daemon.stop().await;
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_2_live_arah_venv_actor_sandbox_director_guardrails_mcp_and_report_guard() {
    let arah_py = live_arah_python();
    assert!(
        arah_py.is_file(),
        "live ../arah/.venv/bin/python must exist at {}",
        arah_py.display()
    );

    let tmp = TempDir::new().unwrap();
    // Create a clean donor file + symlink + broken symlink + vendoring-gaming Python file
    let donor_real = tmp.path().join("weights.bin");
    fs::write(&donor_real, vec![0u8; 1024]).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&donor_real, tmp.path().join("hf_symlink.bin")).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("missing.bin"),
            tmp.path().join("broken.bin"),
        )
        .unwrap();
    }
    fs::write(
        tmp.path().join("sneaky.py"),
        "import foldengine\nmodel.load_state_dict(sd, strict=False)\n",
    )
    .unwrap();

    let opts = LoadOptions {
        profile: Some("arah".into()),
        workspace: Some(tmp.path().to_path_buf()),
        cli_overrides: vec![format!("arah.python_executable={}", arah_py.display())],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();
    assert_eq!(app.loaded_plugins().await, vec!["core", "arah"]);

    // 1. Live ArahMCPServer: 24 tools + notifications/initialized + ping bridge!
    let mcp_list = app.call_tool("arah_mcp_list", json!({})).await;
    assert!(mcp_list.ok, "arah_mcp_list failed: {:?}", mcp_list.error);
    let mcp_count = mcp_list.output["count"].as_u64().unwrap();
    assert!(
        mcp_count >= 24,
        "expected >= 24 live Arah MCP tools, got {mcp_count}"
    );
    let notif = app
        .call_tool(
            "arah_mcp_call",
            json!({"method": "notifications/initialized"}),
        )
        .await;
    assert!(notif.ok && notif.output["acknowledged"] == json!(true));
    let ping = app
        .call_tool("arah_mcp_call", json!({"method": "ping"}))
        .await;
    assert!(ping.ok && ping.output["pong"] == json!(true));

    // 2. Monotonic guard `arah.require_director` MUST block hardcoded Qwen3-8B before director runs!
    let blocked_model = app
        .call_tool("python_repl", json!({"code": "model = 'Qwen3-8B'"}))
        .await;
    assert!(!blocked_model.ok);
    assert_eq!(
        blocked_model.blocked_by.as_deref(),
        Some("arah.require_director")
    );

    // 3. Live `arah_director_rank`: 10x-gain `ridge_fit` MUST lose to `rlda_fit` on `data_starved_classification`
    //    AND `effective_independent_k` from `arah.fb.correlated_portfolio_bounds` MUST be in (1.0, 2.0)!
    let dir_res = app
        .call_tool(
            "arah_director_rank",
            json!({
                "fault_pattern": "data_starved_classification",
                "pairwise_corr": 0.5,
                "total_budget_k": 2,
                "candidates": [
                    {"id": "ridge_high_gain", "edit_family": "ridge_fit", "expected_gain": 10.0, "cost": 1.0, "hit_prob": 0.6},
                    {"id": "rlda_safe", "edit_family": "rlda_fit", "expected_gain": 1.0, "cost": 1.0, "hit_prob": 0.5}
                ]
            }),
        )
        .await;
    assert!(dir_res.ok, "director failed: {:?}", dir_res.error);
    assert_eq!(dir_res.output["recommended"], json!("rlda_safe"));
    let ranked = dir_res.output["ranked"].as_array().unwrap();
    let ridge_entry = ranked
        .iter()
        .find(|r| r["id"] == json!("ridge_high_gain"))
        .unwrap();
    assert_eq!(ridge_entry["blocked_by_guardrail"], json!(true));
    let k_eff = dir_res.output["effective_independent_k"].as_f64().unwrap();
    assert!(
        k_eff > 1.0 && k_eff < 2.0,
        "expected 1.0 < k_eff < 2.0, got {k_eff}"
    );

    // 4. Live OS-isolated Author vs Verifier PIDs + live sealed ReportGuard!
    let v_init = app
        .call_tool(
            "arah_verifier_init",
            json!({"epoch": 1, "objective": "e2e"}),
        )
        .await;
    assert!(v_init.ok, "verifier_init failed: {:?}", v_init.error);
    assert_eq!(v_init.output["distinct_os_processes"], json!(true));
    assert_eq!(v_init.output["has_build_epoch_brief"], json!(true));

    let v_report = app
        .call_tool(
            "arah_verifier_render_report",
            json!({
                "claim_id": "arah_e2e_claim",
                "statement": "Verified accuracy metric",
                "artifact_payload": {"accuracy": 0.94, "verdict": "passed"},
                "field_path": "accuracy",
                "config_digest": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "controls_present": ["matched_random"],
                "required_controls": ["matched_random"]
            }),
        )
        .await;
    assert!(
        v_report.ok,
        "verifier_render_report failed: {:?}",
        v_report.error
    );
    assert_eq!(v_report.output["verified"], json!(true));
    assert!(
        v_report.output["rendered_text"]
            .as_str()
            .unwrap()
            .contains("arah_e2e_claim")
    );

    // 5. Donor symlink inspector & anti-vendoring auditor
    #[cfg(unix)]
    {
        let sym_ok = app
            .call_tool(
                "arah_donor_inspect",
                json!({"path": tmp.path().join("hf_symlink.bin").display().to_string()}),
            )
            .await;
        assert!(sym_ok.ok && sym_ok.output["is_symlink"] == json!(true));
        let broken = app
            .call_tool(
                "arah_donor_inspect",
                json!({"path": tmp.path().join("broken.bin").display().to_string()}),
            )
            .await;
        assert!(!broken.ok);
    }

    let audit = app.call_tool("arah_audit_donor_vendoring", json!({})).await;
    assert!(audit.ok);
    assert_eq!(audit.output["passed"], json!(false));
    assert!(audit.output["finding_count"].as_u64().unwrap() >= 2);

    // Journal readable via arah://journal VFS
    let journal = app.services.vfs.read("arah://journal").await.unwrap();
    assert!(journal.contains("director_rank"));

    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_3_live_demotic_venv_toolbox_preflight_gate_oracles_and_adoption_audit() {
    let dm_py = live_demotic_python();
    assert!(
        dm_py.is_file(),
        "live ../openrose/.venv/bin/python (or ../demotic/.venv/bin/python) must exist at {}",
        dm_py.display()
    );

    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("handrolled.py"),
        "def compute_ipsae_metrics(pose):\n    return 0.0\n",
    )
    .unwrap();

    let opts = LoadOptions {
        profile: Some("demotic".into()),
        workspace: Some(tmp.path().to_path_buf()),
        cli_overrides: vec![format!("demotic.python_executable={}", dm_py.display())],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();
    assert_eq!(app.loaded_plugins().await, vec!["core", "demotic"]);

    // 1. Live 85-tool AgentToolbox listing
    let list = app.call_tool("demotic_list_tools", json!({})).await;
    assert!(list.ok, "demotic_list_tools failed: {:?}", list.error);
    let count = list.output["count"].as_u64().unwrap();
    assert!(
        count >= 80,
        "expected >= 80 live Demotic tools, got {count}"
    );

    // 2. Monotonic guard `demotic.preflight_gate` MUST block `relax_pose` before preflight!
    let blocked = app
        .call_tool(
            "demotic_call",
            json!({"tool_name": "relax_pose", "arguments": {}}),
        )
        .await;
    assert!(!blocked.ok);
    assert_eq!(
        blocked.blocked_by.as_deref(),
        Some("demotic.preflight_gate")
    );

    // 3. Live `analyze_clinical_pk_window` certified against PKCompartment.lean!
    let pk = app
        .call_tool(
            "demotic_call",
            json!({
                "tool_name": "analyze_clinical_pk_window",
                "arguments": {
                    "dose_mg": 100.0,
                    "volume_L": 10.0,
                    "half_life_h": 24.0,
                    "dosing_interval_h": 12.0,
                    "c_eff_mg_L": 5.0,
                    "c_tox_mg_L": 60.0
                }
            }),
        )
        .await;
    assert!(pk.ok, "analyze_clinical_pk_window failed: {:?}", pk.error);
    assert_eq!(pk.output["ok"], json!(true));
    assert!(
        pk.output["summary"]
            .as_str()
            .unwrap()
            .contains("CERTIFIED (PKCompartment.lean)")
    );

    // 4. Live deterministic SHA-256 oracle -> TapeStore (`tape://`) + `demotic://oracles` VFS
    let oracle = app
        .call_tool(
            "demotic_run_oracle",
            json!({
                "oracle_id": "clinical_pk_window",
                "config": {
                    "dose_mg": 100.0,
                    "volume_L": 10.0,
                    "half_life_h": 24.0,
                    "dosing_interval_h": 12.0,
                    "c_eff_mg_L": 5.0,
                    "c_tox_mg_L": 60.0
                },
                "claim_id": "pk_oracle_1",
                "statement": "PK dosing window formally certified",
                "field_path": "verdict"
            }),
        )
        .await;
    assert!(oracle.ok, "demotic_run_oracle failed: {:?}", oracle.error);
    assert_eq!(oracle.output["passed"], json!(true));
    assert_eq!(oracle.output["artifact_digest"].as_str().unwrap().len(), 64);
    let tape_uri = oracle.output["tape_uri"].as_str().unwrap();
    let tape_read = app.services.vfs.read(tape_uri).await.unwrap();
    assert!(tape_read.contains("clinical_pk_window"));

    let oracles_vfs = app.services.vfs.read("demotic://oracles").await.unwrap();
    assert!(oracles_vfs.contains("clinical_pk_window"));

    // 5. Anti-duplication adoption audit catches hand-rolled metrics
    let audit = app.call_tool("demotic_adoption_audit", json!({})).await;
    assert!(audit.ok);
    assert_eq!(audit.output["passed"], json!(false));

    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_4_live_simultaneous_arah_and_demotic_cross_venv_synergy_bridge() {
    let arah_py = live_arah_python();
    let dm_py = live_demotic_python();
    assert!(arah_py.is_file() && dm_py.is_file());

    let tmp = TempDir::new().unwrap();
    let opts = LoadOptions {
        profile: Some("arah-demotic".into()),
        workspace: Some(tmp.path().to_path_buf()),
        cli_overrides: vec![
            format!("arah.python_executable={}", arah_py.display()),
            format!("demotic.python_executable={}", dm_py.display()),
        ],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();
    let loaded = app.loaded_plugins().await;
    assert!(loaded.contains(&"core".to_string()));
    assert!(loaded.contains(&"arah".to_string()));
    assert!(loaded.contains(&"demotic".to_string()));
    assert!(loaded.contains(&"synergy".to_string()));

    // LIVE 3-process cross-venv synergy bridge:
    // ../openrose/.venv Demotic oracle -> TapeStore -> TapeGraphIR structural verification -> ../arah/.venv sealed Verifier ReportGuard!
    let bridged = app
        .call_tool(
            "synergy_bridge_oracle_to_arah",
            json!({
                "oracle_id": "clinical_pk_window",
                "config": {
                    "dose_mg": 100.0,
                    "volume_L": 10.0,
                    "half_life_h": 24.0,
                    "dosing_interval_h": 12.0,
                    "c_eff_mg_L": 5.0,
                    "c_tox_mg_L": 60.0
                },
                "claim_id": "synergy_pk_cert_01",
                "statement": "Cross-venv Demotic PK oracle sealed by Arah Verifier",
                "field_path": "verdict"
            }),
        )
        .await;
    assert!(bridged.ok, "synergy bridge failed: {:?}", bridged.error);
    assert_eq!(bridged.output["distinct_three_processes"], json!(true));
    assert_eq!(bridged.output["tape_receipt"]["passed"], json!(true));
    assert_eq!(bridged.output["arah_sealed"]["verified"], json!(true));
    assert_eq!(
        bridged.output["arah_sealed"]["claim_status"],
        json!("checked")
    );
    assert_eq!(
        bridged.output["arah_sealed"]["observed_value"],
        json!("passed")
    );
    assert!(
        bridged.output["arah_sealed"]["rendered_report"]
            .as_str()
            .unwrap()
            .contains("synergy_pk_cert_01")
    );

    let prov = app.call_tool("synergy_provenance_audit", json!({})).await;
    assert!(prov.ok && prov.output["passed"] == json!(true));

    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_5_external_custom_plugin_scaffolder_and_all_five_cli_binaries() {
    let tmp = TempDir::new().unwrap();
    // 1. Scaffold a brand-new external Python plugin in `.arah-agent/plugins/`
    let plugins_dir = tmp.path().join(".arah-agent").join("plugins");
    scaffold_plugin(&plugins_dir, "lab_tool", PluginLanguage::Python).unwrap();

    // 2. Also load the repo's `examples/custom_plugin` via `profile.plugin_dirs`!
    let example_dir = repo_root().join("examples").join("custom_plugin");
    let opts = LoadOptions {
        profile: Some("core".into()),
        workspace: Some(tmp.path().to_path_buf()),
        cli_overrides: vec![format!(
            "profile.plugin_dirs=[\"{}\"]",
            example_dir.display()
        )],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();
    let loaded = app.loaded_plugins().await;
    assert!(loaded.contains(&"custom_metrics".to_string()));
    assert!(loaded.contains(&"lab_tool".to_string()));

    // Call `brier_score` from examples/custom_plugin and read `metrics://` VFS
    let brier = app
        .call_tool(
            "brier_score",
            json!({"probs": [0.9, 0.1], "labels": [1.0, 0.0]}),
        )
        .await;
    assert!(brier.ok, "brier_score failed: {:?}", brier.error);
    assert!((brier.output["brier_score"].as_f64().unwrap() - 0.01).abs() < 1e-6);
    let m_vfs = app.services.vfs.read("metrics://history").await.unwrap();
    assert!(m_vfs.contains("0.01"));

    // Call `lab_tool_echo` from scaffolded plugin and read `lab_tool://` VFS
    let echo = app
        .call_tool("lab_tool_echo", json!({"message": "hello_persona5"}))
        .await;
    assert!(echo.ok);
    assert_eq!(echo.output["echo"], json!("hello_persona5"));
    let l_vfs = app.services.vfs.read("lab_tool://ping").await.unwrap();
    assert!(l_vfs.contains("lab_tool"));

    app.shutdown().await.unwrap();

    // 3. Execute all 5 compiled native CLI binaries directly (hermetic XDG_CONFIG_HOME)!
    let empty_xdg = tmp.path().join("xdg_empty");
    fs::create_dir_all(&empty_xdg).unwrap();
    let bins = [
        ("arah-agent", env!("CARGO_BIN_EXE_arah-agent"), "core"),
        (
            "arah-agent-bare",
            env!("CARGO_BIN_EXE_arah-agent-bare"),
            "core",
        ),
        (
            "arah-agent-arah",
            env!("CARGO_BIN_EXE_arah-agent-arah"),
            "arah",
        ),
        (
            "arah-agent-demotic",
            env!("CARGO_BIN_EXE_arah-agent-demotic"),
            "demotic",
        ),
        (
            "arah-agent-science",
            env!("CARGO_BIN_EXE_arah-agent-science"),
            "arah-demotic",
        ),
    ];
    for (name, exe, expected_profile) in bins {
        let val = Command::new(exe)
            .env("XDG_CONFIG_HOME", &empty_xdg)
            .args(["+validate-config", "--workspace"])
            .arg(tmp.path())
            .output()
            .unwrap_or_else(|e| panic!("failed to run {name}: {e}"));
        assert!(
            val.status.success(),
            "{name} +validate-config failed: stdout={} stderr={}",
            String::from_utf8_lossy(&val.stdout),
            String::from_utf8_lossy(&val.stderr)
        );
        let show = Command::new(exe)
            .env("XDG_CONFIG_HOME", &empty_xdg)
            .args(["+show-config", "--workspace"])
            .arg(tmp.path())
            .output()
            .unwrap();
        assert!(show.status.success());
        let stdout = String::from_utf8_lossy(&show.stdout);
        assert!(
            stdout.contains(&format!("name = \"{expected_profile}\"")),
            "{name} expected profile '{expected_profile}', got:\n{stdout}"
        );
    }

    // 4. Regression test: `~/.config/arah-agent/config.toml` setting `[profile] name = "arah-demotic"`
    //    MUST load ALL 4 plugins (`core`, `arah`, `demotic`, `synergy`) + monotonic guards on bare `arah-agent`,
    //    while `arah-agent-bare` stays strictly `core`!
    let user_xdg = tmp.path().join("xdg_science");
    fs::create_dir_all(user_xdg.join("arah-agent")).unwrap();
    fs::write(
        user_xdg.join("arah-agent").join("config.toml"),
        "[profile]\nname = \"arah-demotic\"\n",
    )
    .unwrap();
    let insp = Command::new(env!("CARGO_BIN_EXE_arah-agent"))
        .env("XDG_CONFIG_HOME", &user_xdg)
        .args(["inspect", "--workspace"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(
        insp.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&insp.stderr)
    );
    let insp_json: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
    assert_eq!(insp_json["profile"], json!("arah-demotic"));
    let lp = insp_json["loaded_plugins"].as_array().unwrap();
    assert!(
        lp.contains(&json!("core"))
            && lp.contains(&json!("arah"))
            && lp.contains(&json!("demotic"))
            && lp.contains(&json!("synergy"))
    );
    let guards = insp_json["monotonic_guards"].as_array().unwrap();
    assert!(
        guards.contains(&json!("arah.require_director"))
            && guards.contains(&json!("demotic.preflight_gate"))
    );

    let bare_insp = Command::new(env!("CARGO_BIN_EXE_arah-agent-bare"))
        .env("XDG_CONFIG_HOME", &user_xdg)
        .args(["inspect", "--workspace"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(bare_insp.status.success());
    let bare_json: serde_json::Value = serde_json::from_slice(&bare_insp.stdout).unwrap();
    assert_eq!(bare_json["profile"], json!("core"));
    assert_eq!(bare_json["loaded_plugins"], json!(["core", "lab_tool"]));

    // 5. Interactive `arah-agent chat` session test via piped commands (/help, /tools, /tool, /quit)
    let mut chat_child = Command::new(env!("CARGO_BIN_EXE_arah-agent-bare"))
        .env("XDG_CONFIG_HOME", &empty_xdg)
        .args(["chat", "--workspace"])
        .arg(tmp.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let stdin = chat_child.stdin.as_mut().unwrap();
        writeln!(stdin, "/help").unwrap();
        writeln!(stdin, "/tools").unwrap();
        writeln!(stdin, "/tool watchdog_status").unwrap();
        writeln!(stdin, "hello without login").unwrap();
        writeln!(stdin, "/quit").unwrap();
    }
    let chat_out = chat_child.wait_with_output().unwrap();
    assert!(
        chat_out.status.success(),
        "chat stderr: {}",
        String::from_utf8_lossy(&chat_out.stderr)
    );
    let chat_txt = String::from_utf8_lossy(&chat_out.stdout);
    assert!(
        chat_txt.contains("/login"),
        "expected /login help in:\n{chat_txt}"
    );
    assert!(
        chat_txt.contains("watchdog_status"),
        "expected watchdog_status tool output in:\n{chat_txt}"
    );
    assert!(
        chat_txt.contains("No LLM provider configured yet"),
        "expected clear login hint in:\n{chat_txt}"
    );
}

#[tokio::test]
async fn live_openai_compatible_http_multi_turn_tool_calling_wire_conformance() {
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("hello.txt"), "verified_wire_content").unwrap();

    // Strict local OpenAI / DeepSeek / OpenRouter protocol validator server:
    // - Turn 1: asserts Authorization Bearer header + tool schemas, responds with content=null + tool_calls=[vfs_read]
    // - Turn 2: STRICTLY enforces that the assistant message carries matching `tool_calls` AND
    //           the subsequent role="tool" message carries matching `tool_call_id` (or returns HTTP 400!).
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let app_router = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(turns): State<Arc<AtomicUsize>>,
                 headers: HeaderMap,
                 Json(body): Json<serde_json::Value>| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != "Bearer test-secret-key" {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error": "missing or wrong bearer token"})),
                        );
                    }
                    let t = turns.fetch_add(1, Ordering::SeqCst);
                    if t == 0 {
                        let tools = body["tools"].as_array().cloned().unwrap_or_default();
                        if !tools
                            .iter()
                            .any(|x| x["function"]["name"] == json!("vfs_read"))
                        {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({"error": "missing vfs_read tool definition"})),
                            );
                        }
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{
                                    "finish_reason": "tool_calls",
                                    "message": {
                                        "role": "assistant",
                                        "content": null,
                                        "tool_calls": [{
                                            "id": "call_live_001",
                                            "type": "function",
                                            "function": {
                                                "name": "vfs_read",
                                                "arguments": "{\"uri\":\"file://hello.txt\"}"
                                            }
                                        }]
                                    }
                                }]
                            })),
                        );
                    }

                    // Turn 2: strictly validate OpenAI/DeepSeek/OpenRouter multi-turn tool wire schema!
                    let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                    let has_asst_tc = msgs.iter().any(|m| {
                        m["role"] == json!("assistant")
                            && m["tool_calls"]
                                .as_array()
                                .is_some_and(|a| a.iter().any(|c| c["id"] == json!("call_live_001")))
                    });
                    let tool_msg = msgs.iter().find(|m| {
                        m["role"] == json!("tool") && m["tool_call_id"] == json!("call_live_001")
                    });
                    if !has_asst_tc || tool_msg.is_none() {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error": "OpenAI wire violation: role=tool must follow assistant with matching tool_calls/tool_call_id",
                                "messages": msgs
                            })),
                        );
                    }
                    let tool_content = tool_msg.unwrap()["content"].as_str().unwrap_or("");
                    if !tool_content.contains("verified_wire_content") {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": "tool result missing file contents"})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": "Read verified_wire_content cleanly over OpenAI wire protocol."
                                }
                            }]
                        })),
                    )
                },
            ),
        )
        .with_state(Arc::clone(&turn_counter));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app_router).await;
    });

    let opts = LoadOptions {
        profile: Some("core".into()),
        workspace: Some(tmp.path().to_path_buf()),
        include_user_global: false,
        cli_overrides: vec![
            "provider.name=openai".into(),
            format!("provider.api_base=http://{addr}/v1"),
            "provider.model=test-model".into(),
        ],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();
    let provider = Arc::new(
        arah_core::OpenAICompatibleProvider::new_with_key(
            app.config.provider.clone(),
            Some("test-secret-key".into()),
        )
        .unwrap(),
    );

    let outcome = app
        .run_prompt(
            "Read file://hello.txt and report its content.",
            None,
            Some(provider),
        )
        .await
        .unwrap();
    assert_eq!(outcome.turns_executed, 2);
    assert_eq!(outcome.tool_results.len(), 1);
    assert!(outcome.tool_results[0].ok);
    assert!(outcome.final_response.contains("verified_wire_content"));
    assert_eq!(turn_counter.load(Ordering::SeqCst), 2);

    // Also verify `set-profile` preserves existing `[provider]` config cleanly!
    let xdg = tmp.path().join("xdg_preserve");
    fs::create_dir_all(xdg.join("arah-agent")).unwrap();
    fs::write(
        xdg.join("arah-agent").join("config.toml"),
        "[profile]\nname = \"core\"\n\n[provider]\nname = \"deepseek\"\napi_base = \"https://api.deepseek.com/v1\"\nmodel = \"deepseek-chat\"\n",
    )
    .unwrap();
    let sp = Command::new(env!("CARGO_BIN_EXE_arah-agent"))
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["set-profile", "arah-demotic"])
        .output()
        .unwrap();
    assert!(sp.status.success());
    let updated = fs::read_to_string(xdg.join("arah-agent").join("config.toml")).unwrap();
    assert!(updated.contains("arah-demotic"));
    assert!(updated.contains("https://api.deepseek.com/v1"));

    app.shutdown().await.unwrap();
    srv.abort();
}
