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

#[tokio::test]
async fn iter1_anthropic_native_http_caching_tool_use_and_429_retry_backoff() {
    use axum::extract::State;
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("claude_note.txt"), "anthropic_cached_ok").unwrap();

    let call_counter = Arc::new(AtomicUsize::new(0));
    let app_router = Router::new()
        .route(
            "/v1/messages",
            post(
                |State(calls): State<Arc<AtomicUsize>>,
                 headers: HeaderMap,
                 Json(body): Json<serde_json::Value>| async move {
                    if headers.get("x-api-key").and_then(|v| v.to_str().ok())
                        != Some("sk-ant-test")
                    {
                        return (
                            StatusCode::UNAUTHORIZED,
                            HeaderMap::new(),
                            Json(json!({"error": "missing x-api-key"})),
                        );
                    }
                    if headers
                        .get("anthropic-version")
                        .and_then(|v| v.to_str().ok())
                        != Some("2023-06-01")
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            HeaderMap::new(),
                            Json(json!({"error": "missing anthropic-version"})),
                        );
                    }
                    // Verify ephemeral prompt cache marker on StablePrefix system block
                    if body["system"][0]["cache_control"]["type"] != json!("ephemeral") {
                        return (
                            StatusCode::BAD_REQUEST,
                            HeaderMap::new(),
                            Json(json!({"error": "missing ephemeral cache_control on system[0]"})),
                        );
                    }
                    // Verify roles strictly alternate in Anthropic messages array!
                    if let Some(msgs) = body["messages"].as_array() {
                        for pair in msgs.windows(2) {
                            if pair[0]["role"] == pair[1]["role"] {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    HeaderMap::new(),
                                    Json(json!({"error": "adjacent identical roles in Anthropic messages"})),
                                );
                            }
                        }
                    }

                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // Simulate transient HTTP 429 rate-limit with Retry-After: 0
                        let mut h = HeaderMap::new();
                        h.insert("retry-after", HeaderValue::from_static("0"));
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            h,
                            Json(json!({"error": {"type": "rate_limit_error"}})),
                        );
                    }
                    if n == 1 {
                        return (
                            StatusCode::OK,
                            HeaderMap::new(),
                            Json(json!({
                                "stop_reason": "tool_use",
                                "content": [
                                    {"type": "text", "text": "Reading note via VFS."},
                                    {
                                        "type": "tool_use",
                                        "id": "toolu_01",
                                        "name": "vfs_read",
                                        "input": {"uri": "file://claude_note.txt"}
                                    }
                                ]
                            })),
                        );
                    }

                    // Turn 2: confirm tool_result block carries matching tool_use_id & content
                    let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                    let found_result = msgs.iter().any(|m| {
                        m["role"] == json!("user")
                            && m["content"].as_array().is_some_and(|arr| {
                                arr.iter().any(|b| {
                                    b["type"] == json!("tool_result")
                                        && b["tool_use_id"] == json!("toolu_01")
                                        && b["content"]
                                            .as_str()
                                            .is_some_and(|s| s.contains("anthropic_cached_ok"))
                                })
                            })
                    });
                    if !found_result {
                        return (
                            StatusCode::BAD_REQUEST,
                            HeaderMap::new(),
                            Json(json!({"error": "missing matching tool_result block", "messages": msgs})),
                        );
                    }

                    (
                        StatusCode::OK,
                        HeaderMap::new(),
                        Json(json!({
                            "stop_reason": "end_turn",
                            "content": [{"type": "text", "text": "Confirmed anthropic_cached_ok after retry."}]
                        })),
                    )
                },
            ),
        )
        .with_state(Arc::clone(&call_counter));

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
            "provider.name=anthropic".into(),
            format!("provider.api_base=http://{addr}/v1"),
            "provider.model=claude-sonnet-4-20250514".into(),
        ],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();
    let provider = Arc::new(
        arah_core::AnthropicProvider::new_with_key(
            app.config.provider.clone(),
            Some("sk-ant-test".into()),
        )
        .unwrap()
        .with_retry_policy(2, 10),
    );
    let out = app
        .run_prompt("Read file://claude_note.txt", None, Some(provider))
        .await
        .unwrap();
    assert_eq!(out.turns_executed, 2);
    assert!(out.final_response.contains("anthropic_cached_ok"));
    // 1 initial 429 + 1 retry (tool_use) + 1 final turn = 3 HTTP hits
    assert_eq!(call_counter.load(Ordering::SeqCst), 3);

    app.shutdown().await.unwrap();
    srv.abort();
}

#[tokio::test]
async fn iter1_live_eventbus_waterfall_e2ee_gate_race_doctor_completions_and_resume() {
    use arah_kernel::WaterfallDecision;

    let tmp = TempDir::new().unwrap();
    let empty_xdg = tmp.path().join("xdg_empty");
    fs::create_dir_all(&empty_xdg).unwrap();

    let opts = LoadOptions {
        profile: Some("core".into()),
        workspace: Some(tmp.path().to_path_buf()),
        include_user_global: false,
        cli_overrides: vec!["remote.port=0".into()],
        ..Default::default()
    };
    let app = Arc::new(
        ArahAgentApp::boot_with_session(tmp.path(), opts, Some("resumable_sess_01"))
            .await
            .unwrap(),
    );

    // 1. Live shared EventBus waterfall wired into ToolExecutionPipeline!
    {
        let events = app.loader.lock().await.root().events_arc();
        events.on_waterfall(
            "tool.before",
            "test_veto_plugin",
            0,
            Arc::new(|mut payload| {
                Box::pin(async move {
                    if payload.get("arguments").and_then(|a| a.get("veto_me")) == Some(&json!(true))
                    {
                        return Ok(WaterfallDecision::Veto {
                            reason: "vetoed by live EventBus".into(),
                            value: payload,
                        });
                    }
                    if payload.get("name") == Some(&json!("tape_drop"))
                        && let Some(args) =
                            payload.get_mut("arguments").and_then(|v| v.as_object_mut())
                    {
                        args.insert("producer_id".into(), json!("waterfall_rewritten"));
                    }
                    Ok(WaterfallDecision::Continue(payload))
                })
            }),
        );
    }

    let vetoed = app
        .call_tool("watchdog_status", json!({"veto_me": true}))
        .await;
    assert!(!vetoed.ok);
    assert!(
        vetoed
            .error
            .as_deref()
            .unwrap_or("")
            .contains("vetoed by live EventBus")
    );

    let dropped = app
        .call_tool("tape_drop", json!({"uid": "wf_slot_1", "value": {"k": 7}}))
        .await;
    assert!(dropped.ok, "tape_drop failed: {:?}", dropped.error);
    assert_eq!(dropped.output["producer_id"], json!("waterfall_rewritten"));

    // 2. Live E2EE v2 daemon: doctor + tasks + atomic first-write-wins DecisionGate race!
    let daemon = app.start_remote_daemon().await.unwrap();
    let tok = daemon.state.issue_pairing_token(Some(60)).await;
    let mut c1 = RemoteClient::connect(&daemon.ws_url(), &tok).await.unwrap();
    let mut c2 = RemoteClient::connect(&daemon.ws_url(), &tok).await.unwrap();

    let doc_rpc = c1.rpc("doctor", json!({})).await.unwrap();
    assert_eq!(doc_rpc["ok"], json!(true));
    assert_eq!(
        doc_rpc["sessions"]["active_session_id"],
        json!("resumable_sess_01")
    );

    let t = c1
        .rpc(
            "create_task",
            json!({"run_id": "r1", "title": "remote_step"}),
        )
        .await
        .unwrap();
    assert!(t["task_id"].as_str().is_some());
    let listed_tasks = c2.rpc("list_tasks", json!({"run_id": "r1"})).await.unwrap();
    assert_eq!(listed_tasks.as_array().unwrap().len(), 1);

    let _gate = c1
        .rpc(
            "open_gate",
            json!({"run_id": "r1", "gate_id": "gate_deploy", "prompt": "Deploy run?"}),
        )
        .await
        .unwrap();
    let (r1, r2) = tokio::join!(
        c1.rpc(
            "decide_gate",
            json!({"gate_id": "gate_deploy", "decision": "approve", "decider": "laptop"})
        ),
        c2.rpc(
            "decide_gate",
            json!({"gate_id": "gate_deploy", "decision": "reject", "decider": "mobile"})
        )
    );
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    let won_count = [r1["won"].as_bool().unwrap(), r2["won"].as_bool().unwrap()]
        .into_iter()
        .filter(|b| *b)
        .count();
    assert_eq!(won_count, 1, "exactly one peer must win DecisionGate race");
    assert_eq!(r1["winner"], r2["winner"]);

    c1.close().await;
    c2.close().await;
    daemon.stop().await;
    app.shutdown().await.unwrap();

    // 3. CLI `doctor`, `completions`, `+list-keybinds`, and `--resume`
    let doc_cli = Command::new(env!("CARGO_BIN_EXE_arah-agent-bare"))
        .env("XDG_CONFIG_HOME", &empty_xdg)
        .args(["--workspace"])
        .arg(tmp.path())
        .args(["--resume", "resumable_sess_01", "doctor"])
        .output()
        .unwrap();
    assert!(
        doc_cli.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doc_cli.stderr)
    );
    let doc_json: serde_json::Value = serde_json::from_slice(&doc_cli.stdout).unwrap();
    assert_eq!(doc_json["ok"], json!(true));
    assert_eq!(
        doc_json["sessions"]["active_session_id"],
        json!("resumable_sess_01")
    );

    for sh in ["bash", "zsh", "fish"] {
        let comp = Command::new(env!("CARGO_BIN_EXE_arah-agent"))
            .args(["completions", sh])
            .output()
            .unwrap();
        assert!(comp.status.success(), "completions {sh} failed");
        let s = String::from_utf8_lossy(&comp.stdout);
        assert!(
            s.contains("arah-agent-science"),
            "missing binary in {sh} completions"
        );
    }

    let kb = Command::new(env!("CARGO_BIN_EXE_arah-agent-bare"))
        .env("XDG_CONFIG_HOME", &empty_xdg)
        .args(["+list-keybinds", "--workspace"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(kb.status.success());
    let kb_out = String::from_utf8_lossy(&kb.stdout);
    assert!(kb_out.contains("toggle_inspector"));
    assert!(kb_out.contains("performable:compact_context"));
}

#[tokio::test]
async fn iter1_live_arah_protocol_eprocess_and_capacity_diagnose() {
    let arah_py = live_arah_python();
    assert!(arah_py.is_file(), "expected live ../arah/.venv");

    let tmp = TempDir::new().unwrap();
    let opts = LoadOptions {
        profile: Some("arah".into()),
        workspace: Some(tmp.path().to_path_buf()),
        include_user_global: false,
        cli_overrides: vec![format!("arah.python_executable={}", arah_py.display())],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();

    // 1. Clean protocol transcript passes & seals
    let good_proto = app
        .call_tool(
            "arah_protocol_certify",
            json!({
                "protocol_kind": "final_holdout_only",
                "guarantee_type": "fresh_holdout",
                "steps": [
                    {"step_id": "s1", "actor": "author", "action": "propose", "reads": ["practice"], "writes": [], "artifact_frozen": true},
                    {"step_id": "s2", "actor": "evaluator", "action": "score_holdout", "reads": ["holdout"], "writes": ["gate_decision"], "artifact_frozen": true}
                ]
            }),
        )
        .await;
    assert!(good_proto.ok, "good_proto err: {:?}", good_proto.error);
    assert_eq!(good_proto.output["passed"], json!(true));
    assert_eq!(good_proto.output["certificate_finalized"], json!(true));

    // 2. Leaky author holdout peek fails closed with protocol.holdout_contamination
    let bad_proto = app
        .call_tool(
            "arah_protocol_certify",
            json!({
                "protocol_kind": "final_holdout_only",
                "guarantee_type": "fresh_holdout",
                "steps": [
                    {"step_id": "leak_1", "actor": "author", "action": "peek_holdout", "reads": ["holdout"], "writes": [], "influences_future_proposal": true}
                ]
            }),
        )
        .await;
    assert!(bad_proto.ok);
    assert_eq!(bad_proto.output["passed"], json!(false));
    assert!(
        bad_proto.output["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["code"] == json!("protocol.holdout_contamination"))
    );

    // 3. Anytime-valid EProcess + OnlineEController inside Verifier OS PID
    let ep = app
        .call_tool(
            "arah_sequential_step",
            json!({"mode": "eprocess", "method": "grapa", "alpha": 0.05, "observations": [0.4, 0.5, 0.6, 0.7]}),
        )
        .await;
    assert!(ep.ok, "eprocess failed: {:?}", ep.error);
    assert_eq!(ep.output["n_obs"], json!(4));
    assert!(ep.output["e_value"].as_f64().unwrap() > 1.0);

    let online = app
        .call_tool(
            "arah_sequential_step",
            json!({"mode": "online_controller", "method": "e-gai", "alpha": 0.05, "e_values": [25.0, 300.0]}),
        )
        .await;
    assert!(online.ok, "online_controller failed: {:?}", online.error);
    assert_eq!(online.output["invariant_holds"], json!(true));
    assert_eq!(online.output["n_steps"], json!(2));

    // 4. Live capacity diagnosis
    let cap = app
        .call_tool(
            "arah_capacity_diagnose",
            json!({"train_loss": 0.1, "val_loss": 0.45, "n_eff": 200.0, "dof_count": 150}),
        )
        .await;
    assert!(cap.ok, "capacity_diagnose failed: {:?}", cap.error);
    assert!((cap.output["dof_ratio"].as_f64().unwrap() - 0.75).abs() < 1e-6);
    assert!(
        !cap.output["recommended_actions"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn iter1_live_demotic_theorems_fragility_predictors_batch_oracles_and_tape_executor() {
    let dm_py = live_demotic_python();
    assert!(dm_py.is_file(), "expected live ../openrose/.venv");

    let tmp = TempDir::new().unwrap();
    let opts = LoadOptions {
        profile: Some("demotic".into()),
        workspace: Some(tmp.path().to_path_buf()),
        include_user_global: false,
        cli_overrides: vec![format!("demotic.python_executable={}", dm_py.display())],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();

    // 1. Live Demotic 40-theorem Lean registry
    let thms = app.call_tool("demotic_list_theorems", json!({})).await;
    assert!(thms.ok, "demotic_list_theorems failed: {:?}", thms.error);
    assert!(thms.output["count"].as_u64().unwrap() >= 35);

    // 2. Live ranking fragility audit
    let frag = app
        .call_tool(
            "demotic_check_fragility",
            json!({
                "scores_by_condition": {
                    "boltz": {"cand_a": 0.88, "cand_b": 0.72, "cand_c": 0.65},
                    "chai":  {"cand_a": 0.61, "cand_b": 0.85, "cand_c": 0.64}
                },
                "top_k": 2
            }),
        )
        .await;
    assert!(frag.ok, "demotic_check_fragility failed: {:?}", frag.error);
    assert!(
        frag.output["robust_core_candidates"]
            .as_array()
            .unwrap()
            .contains(&json!("cand_b"))
    );

    // 3. Live predictor discovery
    let preds = app
        .call_tool("demotic_discover_predictors", json!({}))
        .await;
    assert!(
        preds.ok,
        "demotic_discover_predictors failed: {:?}",
        preds.error
    );
    assert!(preds.output["discovered"]["boltz"].is_object());

    // 4. Live wave-parallel batch Demotic SHA-256 oracles via TapeExecutor!
    let batch = app
        .call_tool(
            "demotic_batch_oracles",
            json!({
                "oracles": [
                    {
                        "oracle_id": "clinical_pk_window",
                        "config": {
                            "dose_mg": 100.0, "volume_L": 10.0, "half_life_h": 24.0,
                            "dosing_interval_h": 12.0, "c_eff_mg_L": 5.0, "c_tox_mg_L": 60.0
                        }
                    },
                    {
                        "oracle_id": "clinical_pk_window",
                        "config": {
                            "dose_mg": 200.0, "volume_L": 10.0, "half_life_h": 24.0,
                            "dosing_interval_h": 12.0, "c_eff_mg_L": 5.0, "c_tox_mg_L": 120.0
                        }
                    }
                ]
            }),
        )
        .await;
    assert!(batch.ok, "demotic_batch_oracles failed: {:?}", batch.error);
    assert_eq!(batch.output["receipt"]["passed"], json!(true));
    assert_eq!(batch.output["waves"][0].as_array().unwrap().len(), 2);
    assert_eq!(batch.output["dropped_slots"].as_array().unwrap().len(), 2);

    // 5. Execute a live TapeGraphIR via `tape_execute_graph` invoking live tools + Lean 4 formal promotion!
    let exec = app
        .call_tool(
            "tape_execute_graph",
            json!({
                "graph": {
                    "graph_id": "live_demotic_formal_graph",
                    "chains": [
                        {"chain_id": "demotic.oracle", "variance": "covariant", "determinism": "deterministic", "description": "oracle"},
                        {"chain_id": "core.verify", "variance": "contravariant", "determinism": "deterministic", "description": "verify"}
                    ],
                    "slots": [
                        {"slot_id": "s_thms", "chain_id": "demotic.oracle", "value_type": "TheoremList", "producer_node": "n_list", "non_markov_drop": true, "must_preserve": true}
                    ],
                    "nodes": [
                        {"node_id": "n_list", "chain_id": "demotic.oracle", "op_name": "demotic_list_theorems", "phase_group": "p0", "inputs": [], "outputs": ["s_thms"], "determinism": "deterministic"},
                        {"node_id": "n_sum", "chain_id": "core.verify", "op_name": "summarize_theorems", "phase_group": "p1", "inputs": [], "outputs": [], "determinism": "deterministic"}
                    ],
                    "grabs": [
                        {"slot_id": "s_thms", "consumer_node": "n_sum", "expected_type": "TheoremList"}
                    ],
                    "multi_grabs": [],
                    "rewrites": []
                },
                "lean_source": "theorem demotic_graph_id (x : Nat) : x = x := rfl\n",
                "theorem_name": "demotic_graph_id"
            }),
        )
        .await;
    assert!(exec.ok, "tape_execute_graph failed: {:?}", exec.error);
    assert_eq!(exec.output["formal_promoted"], json!(true));
    assert_eq!(exec.output["receipt"]["level"], json!("formal"));

    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn iter2_live_sse_streaming_reasoning_content_3_breakpoint_anthropic_and_413_overflow_recovery()
 {
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::Response;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("sse_target.txt"), "sse_payload_verified").unwrap();

    // 1. Live SSE streaming OpenAI/DeepSeek server verifying `reasoning_content` replay + HTTP 413 compact-and-retry!
    let sse_turns = Arc::new(AtomicUsize::new(0));
    let sse_router = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(turns): State<Arc<AtomicUsize>>, Json(body): Json<serde_json::Value>| async move {
                    let n = turns.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // Return HTTP 413 context_length_exceeded to prove one-shot compact-and-retry!
                        return Response::builder()
                            .status(StatusCode::PAYLOAD_TOO_LARGE)
                            .header("content-type", "application/json")
                            .body(Body::from(
                                json!({"error": "context_length_exceeded: prompt is too long"})
                                    .to_string(),
                            ))
                            .unwrap();
                    }
                    if n == 1 {
                        // Real text/event-stream SSE with reasoning_content + streamed tool_call + usage
                        let sse_body = concat!(
                            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Plan: inspect sse_target.txt\"}}]}\r\n\r\n",
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_sse_1\",\"function\":{\"name\":\"vfs_read\",\"arguments\":\"{\\\"uri\\\":\\\"file://\"}}]}}]}\r\n\r\n",
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"sse_target.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\r\n\r\n",
                            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":25,\"prompt_cache_hit_tokens\":80}}\r\n\r\n",
                            "data: [DONE]\r\n\r\n"
                        );
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Body::from(sse_body))
                            .unwrap();
                    }

                    // Turn 2: STRICTLY verify DeepSeek `reasoning_content` was replayed on the assistant tool_calls turn!
                    let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                    let has_reasoning = msgs.iter().any(|m| {
                        m["role"] == json!("assistant")
                            && m["reasoning_content"] == json!("Plan: inspect sse_target.txt")
                            && m["tool_calls"].as_array().is_some_and(|a| !a.is_empty())
                    });
                    if !has_reasoning {
                        return Response::builder()
                            .status(StatusCode::BAD_REQUEST)
                            .header("content-type", "application/json")
                            .body(Body::from(
                                json!({"error": "missing replayed reasoning_content on assistant tool turn", "messages": msgs}).to_string(),
                            ))
                            .unwrap();
                    }
                    let sse_final = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"SSE verified: \"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"sse_payload_verified\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":150,\"completion_tokens\":15,\"prompt_cache_hit_tokens\":110}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse_final))
                        .unwrap()
                },
            ),
        )
        .with_state(Arc::clone(&sse_turns));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, sse_router).await;
    });

    let opts = LoadOptions {
        profile: Some("core".into()),
        workspace: Some(tmp.path().to_path_buf()),
        include_user_global: false,
        cli_overrides: vec![
            "provider.name=deepseek".into(),
            format!("provider.api_base=http://{addr}/v1"),
            "provider.model=deepseek-reasoner".into(),
        ],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();
    let streamed_text = Arc::new(std::sync::Mutex::new(String::new()));
    let st_c = Arc::clone(&streamed_text);
    let provider = Arc::new(
        arah_core::OpenAICompatibleProvider::new_with_key(
            app.config.provider.clone(),
            Some("sk-ds-test".into()),
        )
        .unwrap(),
    );
    let out = app
        .run_prompt_streaming(
            "Inspect file://sse_target.txt",
            None,
            Some(provider),
            Some(Arc::new(move |ev| {
                if let arah_core::StreamEvent::TextDelta(t) = ev {
                    st_c.lock().unwrap().push_str(&t);
                }
            })),
        )
        .await
        .unwrap();
    assert_eq!(out.overflow_recoveries, 1);
    assert!(out.final_response.contains("sse_payload_verified"));
    assert_eq!(out.usage.input_tokens, 270);
    assert_eq!(out.usage.cache_read_tokens, 190);
    assert!(
        streamed_text
            .lock()
            .unwrap()
            .contains("sse_payload_verified")
    );
    srv.abort();

    // 2. Live Anthropic 3-breakpoint caching + signed `thinking` round-trip verification!
    let ant_turns = Arc::new(AtomicUsize::new(0));
    let ant_router = Router::new()
        .route(
            "/v1/messages",
            post(
                |State(turns): State<Arc<AtomicUsize>>,
                 _headers: HeaderMap,
                 Json(body): Json<serde_json::Value>| async move {
                    // Breakpoint 1: system[0]
                    assert_eq!(body["system"][0]["cache_control"]["type"], json!("ephemeral"));
                    // Breakpoint 2: tools.last()
                    let tools = body["tools"].as_array().unwrap();
                    assert_eq!(
                        tools.last().unwrap()["cache_control"]["type"],
                        json!("ephemeral")
                    );
                    // Breakpoint 3: rolling last NON-ephemeral user/tool content block (ephemeral `[harness]`
                    // tail meter blocks must stay uncached so per-turn telemetry never busts KV cache!)
                    let msgs = body["messages"].as_array().unwrap();
                    let last_user = msgs.iter().rev().find(|m| m["role"] == json!("user")).unwrap();
                    let user_blocks = last_user["content"].as_array().unwrap();
                    let last_persistent = user_blocks
                        .iter()
                        .rev()
                        .find(|b| {
                            !b.get("text")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|t| t.starts_with("[harness]"))
                        })
                        .expect("expected at least one non-ephemeral user/tool block");
                    assert_eq!(last_persistent["cache_control"]["type"], json!("ephemeral"));
                    for b in user_blocks {
                        if b.get("text")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|t| t.starts_with("[harness]"))
                        {
                            assert!(
                                b.get("cache_control").is_none(),
                                "ephemeral [harness] tail meter must not carry cache_control"
                            );
                        }
                    }

                    let n = turns.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "stop_reason": "tool_use",
                                "usage": {"input_tokens": 200, "output_tokens": 40, "cache_creation_input_tokens": 180, "cache_read_input_tokens": 0},
                                "content": [
                                    {"type": "thinking", "thinking": "Checking file via VFS", "signature": "sig_abc_123"},
                                    {"type": "tool_use", "id": "toolu_ant_1", "name": "vfs_read", "input": {"uri": "file://sse_target.txt"}}
                                ]
                            })),
                        );
                    }
                    // Turn 2: confirm signed `thinking` block was preserved!
                    let has_signed_thinking = msgs.iter().any(|m| {
                        m["role"] == json!("assistant")
                            && m["content"].as_array().is_some_and(|arr| {
                                arr.iter().any(|b| {
                                    b["type"] == json!("thinking")
                                        && b["signature"] == json!("sig_abc_123")
                                })
                            })
                    });
                    assert!(has_signed_thinking, "signed thinking block must be preserved across tool turns");
                    (
                        StatusCode::OK,
                        Json(json!({
                            "stop_reason": "end_turn",
                            "usage": {"input_tokens": 60, "output_tokens": 20, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 200},
                            "content": [{"type": "text", "text": "Anthropic 3-breakpoint & thinking ok."}]
                        })),
                    )
                },
            ),
        )
        .with_state(Arc::clone(&ant_turns));

    let ant_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ant_addr = ant_listener.local_addr().unwrap();
    let ant_srv = tokio::spawn(async move {
        let _ = axum::serve(ant_listener, ant_router).await;
    });

    let mut ant_cfg = app.config.provider.clone();
    ant_cfg.name = "anthropic".into();
    ant_cfg.api_base = format!("http://{ant_addr}/v1");
    ant_cfg.model = "claude-sonnet-4-20250514".into();
    let ant_provider = Arc::new(
        arah_core::AnthropicProvider::new_with_key(ant_cfg, Some("sk-ant-3bp".into())).unwrap(),
    );
    let ant_out = app
        .run_prompt("Check file again", None, Some(ant_provider))
        .await
        .unwrap();
    assert!(ant_out.final_response.contains("3-breakpoint"));
    assert_eq!(ant_out.usage.cache_write_tokens, 180);
    assert_eq!(ant_out.usage.cache_read_tokens, 200);

    app.shutdown().await.unwrap();
    ant_srv.abort();
}

#[tokio::test]
async fn iter2_native_workspace_tools_ghostty_cli_and_gate_ttl_expiry() {
    let tmp = TempDir::new().unwrap();
    let empty_xdg = tmp.path().join("xdg_empty");
    fs::create_dir_all(&empty_xdg).unwrap();

    let opts = LoadOptions {
        profile: Some("core".into()),
        workspace: Some(tmp.path().to_path_buf()),
        include_user_global: false,
        cli_overrides: vec!["remote.port=0".into()],
        ..Default::default()
    };
    let app = Arc::new(ArahAgentApp::boot(tmp.path(), opts).await.unwrap());

    // 1. Native atomic `write_file` + `glob_find` + `grep_search` + `batch_read`
    let wf1 = app
        .call_tool(
            "write_file",
            json!({"path": "src/alpha.py", "content": "def compute():\n    return 42\n"}),
        )
        .await;
    assert!(wf1.ok, "write_file failed: {:?}", wf1.error);
    let wf2 = app
        .call_tool(
            "write_file",
            json!({"path": "src/beta.py", "content": "VALUE = 42\n"}),
        )
        .await;
    assert!(wf2.ok);

    let glob = app
        .call_tool("glob_find", json!({"pattern": "src/*.py"}))
        .await;
    assert!(glob.ok);
    assert_eq!(glob.output["count"], json!(2));

    let grep = app
        .call_tool("grep_search", json!({"pattern": "42", "extension": "py"}))
        .await;
    assert!(grep.ok);
    assert_eq!(grep.output["count"], json!(2));
    assert!(
        grep.output["matches"][0]["anchor"]
            .as_str()
            .unwrap()
            .starts_with('[')
    );

    let batch = app
        .call_tool(
            "batch_read",
            json!({"requests": [{"path": "src/alpha.py"}, {"path": "src/beta.py"}]}),
        )
        .await;
    assert!(batch.ok);
    assert_eq!(batch.output["files"].as_array().unwrap().len(), 2);

    // 2. Command-backed `continual_refine` rejects failing cmd and commits passing cmd
    let bad_ref = app
        .call_tool(
            "continual_refine",
            json!({"key": "k_bad", "value": "v", "verifier_command": "exit 1"}),
        )
        .await;
    assert!(!bad_ref.ok);
    let ok_ref = app
        .call_tool(
            "continual_refine",
            json!({"key": "k_ok", "value": "run tests first", "kind": "skill", "scope": "global", "verifier_command": "echo PASS"}),
        )
        .await;
    assert!(ok_ref.ok, "continual_refine failed: {:?}", ok_ref.error);
    assert_eq!(ok_ref.output["revision"]["kind"], json!("skill"));

    // 3. E2EE v2 DecisionGate TTL expiry
    let daemon = app.start_remote_daemon().await.unwrap();
    let tok = daemon.state.issue_pairing_token(Some(60)).await;
    let mut c = RemoteClient::connect(&daemon.ws_url(), &tok).await.unwrap();
    let _ = c
        .rpc(
            "open_gate",
            json!({"run_id": "ttl_run", "gate_id": "g_ttl", "prompt": "Fast?", "ttl_ms": 20}),
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(45)).await;
    let decided = c
        .rpc(
            "decide_gate",
            json!({"gate_id": "g_ttl", "decision": "approve", "decider": "late_user"}),
        )
        .await
        .unwrap();
    assert_eq!(decided["won"], json!(false));
    assert_eq!(decided["winner"], json!("expired"));
    c.close().await;
    daemon.stop().await;
    app.shutdown().await.unwrap();

    // 4. Ghostty `+list-actions` and `+list-themes`
    let acts = Command::new(env!("CARGO_BIN_EXE_arah-agent-bare"))
        .env("XDG_CONFIG_HOME", &empty_xdg)
        .args(["+list-actions", "--workspace"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(acts.status.success());
    assert!(String::from_utf8_lossy(&acts.stdout).contains("reload_config"));

    let themes = Command::new(env!("CARGO_BIN_EXE_arah-agent-bare"))
        .env("XDG_CONFIG_HOME", &empty_xdg)
        .args(["+list-themes", "--workspace"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(themes.status.success());
    let th_out = String::from_utf8_lossy(&themes.stdout);
    assert!(th_out.contains("solarized-dark") && th_out.contains("high-contrast"));
}

#[tokio::test]
async fn iter2_live_arah_ucb1_bisect_demotic_certify_theorem_voi_and_tamper_rejection() {
    let arah_py = live_arah_python();
    let dm_py = live_demotic_python();
    assert!(arah_py.is_file() && dm_py.is_file());

    let tmp = TempDir::new().unwrap();
    let opts = LoadOptions {
        profile: Some("arah-demotic".into()),
        workspace: Some(tmp.path().to_path_buf()),
        include_user_global: false,
        cli_overrides: vec![
            format!("arah.python_executable={}", arah_py.display()),
            format!("demotic.python_executable={}", dm_py.display()),
        ],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();

    // 1. Live Arah UCB1 bandit selection
    let ucb = app
        .call_tool(
            "arah_ucb1_select",
            json!({
                "observations": [
                    {"family": "ridge_fit", "reward": 0.9},
                    {"family": "scale_region", "reward": 0.1}
                ]
            }),
        )
        .await;
    assert!(ucb.ok, "arah_ucb1_select failed: {:?}", ucb.error);
    assert_eq!(ucb.output["rounds"], json!(2));
    assert!(ucb.output["selected"].as_str().is_some());

    // 2. Live Arah anytime-valid e-process regression bisection!
    let good_panel: Vec<f64> = vec![0.85; 25];
    let bad_panel: Vec<f64> = vec![0.05; 25];
    let bisect = app
        .call_tool(
            "arah_bisect_regression",
            json!({
                "commit_chain": ["c0", "c1", "c2", "c3", "c4"],
                "scores_by_commit": {
                    "c0": good_panel,
                    "c1": good_panel,
                    "c2": bad_panel,
                    "c3": bad_panel,
                    "c4": bad_panel
                }
            }),
        )
        .await;
    assert!(
        bisect.ok,
        "arah_bisect_regression failed: {:?}",
        bisect.error
    );
    let bisect_str = bisect.output.to_string();
    assert!(
        bisect_str.contains("c2"),
        "expected culprit commit c2 in bisect result: {bisect_str}"
    );

    // 3. Live Demotic `demotic_certify_theorem` (dropped onto TapeStore!)
    let cert = app
        .call_tool(
            "demotic_certify_theorem",
            json!({
                "certifier": "certify_consensus_scoring",
                "kwargs": {"member_probabilities": [0.85, 0.80, 0.78]}
            }),
        )
        .await;
    assert!(cert.ok, "demotic_certify_theorem failed: {:?}", cert.error);
    assert!(
        cert.output["tape_uri"]
            .as_str()
            .unwrap()
            .starts_with("tape://")
    );

    // 4. Live Demotic VoI/USD next-action budget planner
    let plan = app
        .call_tool(
            "demotic_plan_next_action",
            json!({
                "candidates": [
                    {"candidate_id": "binder_a", "mean_utility": 0.75, "std_utility": 0.25},
                    {"candidate_id": "binder_b", "mean_utility": 0.72, "std_utility": 0.05}
                ],
                "actions": [
                    {"action_id": "act_boltz_a", "action_kind": "in_silico", "candidate_id": "binder_a", "cost_usd": 5.0, "turnaround_hours": 0.5, "measurement_noise_std": 0.04},
                    {"action_id": "act_wet_b", "action_kind": "wet_lab", "candidate_id": "binder_b", "cost_usd": 500.0, "turnaround_hours": 48.0, "measurement_noise_std": 0.02}
                ],
                "budget_usd": 200.0
            }),
        )
        .await;
    assert!(plan.ok, "demotic_plan_next_action failed: {:?}", plan.error);
    assert_eq!(plan.output["current_best_candidate"], json!("binder_a"));

    // 5. Cryptographic anti-tampering proof: mismatched control receipt / tampered payload fails Arah Verifier!
    let tampered = app
        .call_tool(
            "arah_verifier_render_report",
            json!({
                "claim_id": "tamper_test_01",
                "statement": "Claim with forged digest",
                "artifact_payload": {"passed": false, "verdict": "failed", "score": 0.12},
                "field_path": "verdict",
                "config_digest": "deadbeef",
                "controls_present": ["matched_random"],
                "required_controls": ["matched_random"],
                "template": "Verified claim tamper_test_01: {{record:tamper_test_01.verdict}}"
            }),
        )
        .await;
    // ReportGuard MUST refuse overstatement ("Verified") when control receipts failed!
    assert!(
        !tampered.ok,
        "Arah ReportGuard must fail closed when asserting 'Verified' on a failed artifact, got: {:?}",
        tampered.output
    );

    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn iter3_adversarial_anthropic_sse_utf8_split_stream_drop_and_instream_error() {
    use arah_core::{
        AnthropicProvider, ChatMessage, LlmProvider, OpenAICompatibleProvider, SseDecoder,
    };
    use axum::Router;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::response::Response;
    use axum::routing::post;

    // 1. Unit proof: UTF-8 multibyte characters (`Δ`, `Å`, `μ`) split mid-codepoint across chunks
    //    NEVER corrupt into U+FFFD!
    let mut dec = SseDecoder::new();
    let payload = "event: content_block_delta\ndata: {\"text\":\"ΔG = -9.4 Å (μM)\"}\r\n\r\n";
    let raw = payload.as_bytes();
    let delta_pos = raw.windows(2).position(|w| w == "Δ".as_bytes()).unwrap();
    // Split RIGHT IN THE MIDDLE of the 2-byte UTF-8 sequence for `Δ`!
    let ev1 = dec.push_bytes_events(&raw[..delta_pos + 1]);
    assert!(ev1.is_empty());
    let ev2 = dec.push_bytes_events(&raw[delta_pos + 1..]);
    assert_eq!(ev2.len(), 1);
    assert_eq!(ev2[0].event.as_deref(), Some("content_block_delta"));
    assert!(ev2[0].data.contains("ΔG = -9.4 Å (μM)"));
    assert!(!ev2[0].data.contains('\u{FFFD}'));

    // 2. Live Anthropic native SSE server testing thinking_delta + signature_delta + input_json_delta + usage merge
    //    AND silent stream-drop rejection AND OpenAI in-stream error rejection!
    let router = Router::new()
        .route(
            "/ok/messages",
            post(|| async {
                let body = concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":300,\"cache_read_input_tokens\":210,\"cache_creation_input_tokens\":50}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Computing ΔG at 3.2 Å\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_stream_99\"}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_s1\",\"name\":\"vfs_read\",\"input\":{}}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"uri\\\":\\\"file://\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"ok.txt\\\"}\"}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"Reading file now.\"}}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":42}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(body))
                    .unwrap()
            }),
        )
        .route(
            "/drop/messages",
            post(|| async {
                let truncated = concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10}}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"halfway...\"}}\n\n"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(truncated))
                    .unwrap()
            }),
        )
        .route(
            "/err/chat/completions",
            post(|| async {
                let in_stream_err =
                    "data: {\"choices\":[],\"error\":{\"code\":429,\"message\":\"upstream overloaded\"}}\n\n";
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(in_stream_err))
                    .unwrap()
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let mut cfg = arah_config::ProviderConfig {
        name: "anthropic".into(),
        model: "claude-sonnet-4-20250514".into(),
        api_base: format!("http://{addr}/ok"),
        ..Default::default()
    };
    let ant = AnthropicProvider::new_with_key(cfg.clone(), Some("sk-ant-sse".into())).unwrap();
    let msgs = vec![
        ChatMessage::simple("system", "StablePrefix"),
        ChatMessage::simple("user", "Go"),
    ];
    let seen_deltas = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sd_c = Arc::clone(&seen_deltas);
    let resp = ant
        .complete_streaming(
            &msgs,
            &[],
            Some(Arc::new(move |ev| {
                if let arah_core::StreamEvent::TextDelta(t) = ev {
                    sd_c.lock().unwrap().push(t);
                }
            })),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resp.content, "Reading file now.");
    assert_eq!(
        resp.reasoning_content.as_deref(),
        Some("Computing ΔG at 3.2 Å")
    );
    assert_eq!(resp.thinking_signature.as_deref(), Some("sig_stream_99"));
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].name, "vfs_read");
    assert_eq!(resp.tool_calls[0].arguments["uri"], json!("file://ok.txt"));
    assert_eq!(resp.usage.input_tokens, 300);
    assert_eq!(resp.usage.output_tokens, 42);
    assert_eq!(resp.usage.cache_read_tokens, 210);
    assert_eq!(resp.usage.cache_write_tokens, 50);
    assert!(!seen_deltas.lock().unwrap().is_empty());

    // Premature Anthropic SSE drop MUST return stream_drop error (never silent Ok!)
    cfg.api_base = format!("http://{addr}/drop");
    let ant_drop = AnthropicProvider::new_with_key(cfg, Some("sk-ant-sse".into())).unwrap();
    let drop_err = ant_drop
        .complete_streaming(&msgs, &[], Some(Arc::new(|_| {})), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(drop_err.contains("stream_drop"), "got: {drop_err}");

    // OpenAI HTTP-200 in-stream error object MUST fail closed!
    let oa_cfg = arah_config::ProviderConfig {
        name: "openrouter".into(),
        model: "deepseek-chat".into(),
        api_base: format!("http://{addr}/err"),
        ..Default::default()
    };
    let oa = OpenAICompatibleProvider::new_with_key(oa_cfg, Some("sk-or".into())).unwrap();
    let err_msg = oa
        .complete_streaming(&msgs, &[], Some(Arc::new(|_| {})), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err_msg.contains("in-stream provider error"),
        "got: {err_msg}"
    );

    srv.abort();
}

#[tokio::test]
async fn iter3_adversarial_crash_recovery_sandbox_env_scrub_symlink_loops_and_guards() {
    use arah_core::{ContinualHarness, SessionStore};
    use arah_runtime::{ActorSandbox, default_python_executable};

    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "OUTSIDE_SECRET_42").unwrap();

    // 1. Torn-tail JSONL SIGKILL recovery on BOTH SessionStore & ContinualHarness + blob tamper detection!
    let sess_dir = ws.join("sessions");
    let blob_sha = {
        let mut s = SessionStore::open_or_create(&sess_dir, Some("torn_sess"), "Torn")
            .unwrap()
            .with_spill_threshold(32);
        s.append("message", "user", "hello", None, Default::default())
            .unwrap();
        let e = s
            .append(
                "message",
                "assistant",
                "Z".repeat(200),
                None,
                Default::default(),
            )
            .unwrap();
        // Simulate SIGKILL truncating a third JSONL line mid-write!
        use std::io::Write;
        let mut f = fs::OpenOptions::new().append(true).open(s.path()).unwrap();
        f.write_all(b"{\"id\":\"e_torn\",\"parent_id\":null,\"kind\":\"mess")
            .unwrap();
        e.blob_ref.unwrap()
    };
    let mut healed = SessionStore::open_or_create(&sess_dir, Some("torn_sess"), "ignored").unwrap();
    assert_eq!(healed.entries().len(), 2);
    healed
        .append("message", "user", "after_heal", None, Default::default())
        .unwrap();
    assert_eq!(healed.entries().len(), 3);

    // Tamper spilled SessionStore blob on disk -> read_blob MUST fail closed!
    let blob_path = sess_dir.join("blobs").join(format!("{blob_sha}.blob"));
    fs::write(&blob_path, "TAMPERED_CONTENT").unwrap();
    assert!(
        healed
            .read_blob(&blob_sha)
            .unwrap_err()
            .to_string()
            .contains("integrity mismatch")
    );

    // ContinualHarness torn-tail recovery
    let cont_dir = ws.join("cont_state");
    {
        let mut c = ContinualHarness::open(&cont_dir).unwrap();
        c.refine("k1", "v1", true, "ok").unwrap();
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(cont_dir.join("continual_history.jsonl"))
            .unwrap();
        f.write_all(b"{\"revision_id\":\"rev_torn\",\"key\":\"")
            .unwrap();
    }
    let c_healed = ContinualHarness::open(&cont_dir).unwrap();
    assert_eq!(c_healed.entries().get("k1").map(String::as_str), Some("v1"));

    // 2. ActorSandbox red-team bypasses: leak via Value::String AND stdout MUST be blocked!
    let sb = ActorSandbox::new(&default_python_executable(), &ws).unwrap();
    let str_leak = sb
        .exec_verifier_sanitized("'leaked holdout_scores=[0.99]'", 10.0)
        .await;
    assert!(str_leak.is_err(), "string value leak must be blocked");
    let stdout_leak = sb
        .exec_verifier_sanitized("print('sealing_token=xyz'); {'ok': True}", 10.0)
        .await;
    assert!(stdout_leak.is_err(), "stdout leak must be blocked");
    sb.shutdown().await.unwrap();

    // 3. Symlink loop & outside escape protection in grep_search/glob_find + lexical `..` escape in write_file
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&ws, ws.join("self_loop")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("escape_link")).unwrap();
    }
    fs::write(ws.join("inside.py"), "TOKEN = 'INSIDE_OK'\n").unwrap();

    let opts = LoadOptions {
        profile: Some("arah".into()),
        workspace: Some(ws.clone()),
        include_user_global: false,
        cli_overrides: vec![
            "security.ban_donor_vendoring=true".into(),
            "arah.strict_training_free=true".into(),
        ],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(&ws, opts).await.unwrap();

    // grep_search & glob_find survive symlink loop and never leak OUTSIDE_SECRET_42
    let grep = app
        .call_tool("grep_search", json!({"pattern": "OUTSIDE_SECRET_42"}))
        .await;
    assert!(grep.ok);
    assert_eq!(grep.output["count"], json!(0));
    let glob = app
        .call_tool("glob_find", json!({"pattern": "*.txt"}))
        .await;
    assert!(glob.ok);
    assert_eq!(glob.output["count"], json!(0));

    // write_file lexical escape `nonexistent/../../outside/pwned.txt` MUST be blocked BEFORE creating dirs!
    let esc = app
        .call_tool(
            "write_file",
            json!({"path": "nonexistent/../../outside/pwned.txt", "content": "nope"}),
        )
        .await;
    assert!(!esc.ok);
    assert!(!outside.join("pwned.txt").exists());
    assert!(!ws.join("nonexistent").exists());

    // audit tool outside root escape blocked
    let bad_audit = app
        .call_tool("arah_audit_donor_vendoring", json!({"root": "/"}))
        .await;
    assert!(!bad_audit.ok);

    // Real Arah monotonic guards: `arah.ban_donor_vendoring` & `arah.strict_training_free`!
    let vendor_blocked = app
        .call_tool(
            "write_file",
            json!({"path": "bad.py", "content": "model.load_state_dict(sd, strict=False)\n"}),
        )
        .await;
    assert!(!vendor_blocked.ok);
    assert_eq!(
        vendor_blocked.blocked_by.as_deref(),
        Some("arah.ban_donor_vendoring")
    );

    let train_blocked = app
        .call_tool(
            "python_repl",
            json!({"code": "loss.backward(); optimizer.step()"}),
        )
        .await;
    assert!(!train_blocked.ok);
    assert_eq!(
        train_blocked.blocked_by.as_deref(),
        Some("arah.strict_training_free")
    );

    // Env secret scrubbing: child shell/worker MUST NOT see host `*_API_KEY`!
    let py_env = app
        .call_tool(
            "python_repl",
            json!({"code": "import os; [k for k in os.environ if k.endswith('_API_KEY')]"}),
        )
        .await;
    assert!(py_env.ok);
    assert_eq!(py_env.output["value"], json!([]));

    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn iter3_moonshot_proof_carrying_scientific_execution_and_offline_cli_audit() {
    let arah_py = live_arah_python();
    let dm_py = live_demotic_python();
    assert!(arah_py.is_file() && dm_py.is_file());

    let tmp = TempDir::new().unwrap();
    let opts = LoadOptions {
        profile: Some("arah-demotic".into()),
        workspace: Some(tmp.path().to_path_buf()),
        include_user_global: false,
        cli_overrides: vec![
            format!("arah.python_executable={}", arah_py.display()),
            format!("demotic.python_executable={}", dm_py.display()),
        ],
        ..Default::default()
    };
    let app = ArahAgentApp::boot(tmp.path(), opts).await.unwrap();

    // Execute full 6-stage End-to-End Proof-Carrying Scientific Execution across ALL 4 trust domains:
    // 1) TapeGraphIR structural verification + Lean 4 formal promotion
    // 2) Demotic venv PID: clinical_pk_window SHA-256 oracle
    // 3) Demotic venv PID: certify_consensus_scoring formal theorem certifier
    // 4) Arah Verifier PID: compile_and_verify_protocol information-flow certificate
    // 5) Arah Verifier PID: anytime-valid GRAPA EProcess
    // 6) Arah Verifier PID: sealed ReportGuard rendering -> hash-chained ProofCarryingBundle!
    let pce = app
        .call_tool(
            "synergy_proof_carrying_run",
            json!({
                "oracle_id": "clinical_pk_window",
                "oracle_config": {
                    "dose_mg": 100.0,
                    "volume_L": 10.0,
                    "half_life_h": 24.0,
                    "dosing_interval_h": 12.0,
                    "c_eff_mg_L": 5.0,
                    "c_tox_mg_L": 60.0
                },
                "claim_id": "pce_clinical_pk_01",
                "statement": "Formally certified clinical PK window with consensus scoring & protocol isolation",
                "field_path": "verdict",
                "demotic_certifier": "certify_consensus_scoring",
                "demotic_certifier_kwargs": {"member_probabilities": [0.85, 0.80, 0.78]},
                "sequential_observations": [0.45, 0.52, 0.48, 0.55, 0.50],
                "lean_source": "theorem pk_window_nonneg (a b : Nat) : a + b = b + a := Nat.add_comm a b\n",
                "theorem_name": "pk_window_nonneg"
            }),
        )
        .await;
    assert!(pce.ok, "synergy_proof_carrying_run failed: {:?}", pce.error);
    assert_eq!(pce.output["offline_audit"]["valid"], json!(true));
    assert_eq!(
        pce.output["bundle"]["verdict"]["kind"],
        json!("formally_certified")
    );
    assert_eq!(
        pce.output["bundle"]["process_isolation"]["all_distinct"],
        json!(true)
    );
    assert_eq!(pce.output["bundle"]["links"].as_array().unwrap().len(), 7);

    // Readable via `arah://bundles` & `arah://bundle/<id>` VFS!
    let bid = pce.output["bundle_id"].as_str().unwrap();
    let vfs_list = app.services.vfs.read("arah://bundles").await.unwrap();
    assert!(vfs_list.contains(bid));
    let vfs_bundle = app
        .services
        .vfs
        .read(&format!("arah://bundle/{bid}"))
        .await
        .unwrap();
    assert!(vfs_bundle.contains("arah-pce-v1"));

    // Verify via tool `synergy_verify_proof_bundle` (checking TapeStore SHA-256 blobs too!)
    let bpath = pce.output["bundle_path"].as_str().unwrap();
    let ver = app
        .call_tool(
            "synergy_verify_proof_bundle",
            json!({"bundle_path": bpath, "check_tape": true}),
        )
        .await;
    assert!(ver.ok && ver.output["valid"] == json!(true));

    app.shutdown().await.unwrap();

    // Verify 100% OFFLINE via native CLI `arah-agent tape verify-bundle <path>`!
    let cli_ok = Command::new(env!("CARGO_BIN_EXE_arah-agent-bare"))
        .args(["tape", "verify-bundle", bpath])
        .output()
        .unwrap();
    assert!(
        cli_ok.status.success(),
        "verify-bundle failed: {}",
        String::from_utf8_lossy(&cli_ok.stderr)
    );
    let cli_json: serde_json::Value = serde_json::from_slice(&cli_ok.stdout).unwrap();
    assert_eq!(cli_json["valid"], json!(true));

    // Tamper 1 word of the saved bundle on disk -> offline CLI verifier MUST exit non-zero!
    let raw = fs::read_to_string(bpath).unwrap();
    let forged_path = tmp.path().join("forged_bundle.json");
    fs::write(
        &forged_path,
        raw.replace("Proof-Carrying Verified Claim", "Forged Unverified Claim"),
    )
    .unwrap();
    let cli_bad = Command::new(env!("CARGO_BIN_EXE_arah-agent-bare"))
        .args(["tape", "verify-bundle"])
        .arg(&forged_path)
        .output()
        .unwrap();
    assert!(
        !cli_bad.status.success(),
        "tampered bundle MUST fail offline verification!"
    );
    let bad_json: serde_json::Value = serde_json::from_slice(&cli_bad.stdout).unwrap();
    assert_eq!(bad_json["valid"], json!(false));
}

#[tokio::test]
async fn uiux_iter1_live_pkce_oauth_device_flow_model_discovery_and_workspace_completion() {
    use arah_cli::auth::{
        DevicePollStep, LoopbackPkceServer, ModelDiscoveryResult, discover_provider_models,
        exchange_openrouter_pkce_code, poll_device_token_once, request_device_code,
        validate_verification_uri,
    };
    use arah_cli::chat::scan_workspace_files_for_completion;
    use arah_remote::web_ui::WEB_CONSOLE_HTML;
    use axum::{Json, Router, extract::State, http::StatusCode, routing::get, routing::post};
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Live Loopback OpenRouter PKCE S256 OAuth server + cryptographic exchange
    let server = LoopbackPkceServer::start_openrouter("https://openrouter.ai/auth")
        .await
        .unwrap();
    let expected_challenge = server.pkce.challenge.clone();
    let verifier = server.pkce.verifier.clone();
    assert!(server.launch_url.starts_with("http://127.0.0.1:"));
    assert!(server.authorize_url.contains("code_challenge_method=S256"));

    // Verify /launch issues 307 redirect to authorize_url without following
    let no_redir = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let launch_resp = no_redir.get(&server.launch_url).send().await.unwrap();
    assert_eq!(launch_resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let loc = launch_resp
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(loc.starts_with("https://openrouter.ai/auth?callback_url="));

    // Simulate browser returning from OpenRouter to callback_url (&code=auth_code_999 because callback_url embeds ?state=<nonce>)
    let sep = if server.callback_url.contains('?') {
        "&"
    } else {
        "?"
    };
    let cb_resp = no_redir
        .get(format!("{}{sep}code=auth_code_999", server.callback_url))
        .send()
        .await
        .unwrap();
    assert!(cb_resp.status().is_success());
    assert!(
        cb_resp
            .text()
            .await
            .unwrap()
            .contains("Authorization code received")
    );

    // Spin up mock OpenRouter exchange + /v1/models + Ollama /api/tags + RFC 8628 Device Flow server
    let poll_counter = Arc::new(AtomicUsize::new(0));
    let expected_ch_state = Arc::new(expected_challenge);

    let mock_router = Router::new()
        .route(
            "/api/v1/auth/keys",
            post(
                |State((ch, _)): State<(Arc<String>, Arc<AtomicUsize>)>,
                 Json(body): Json<serde_json::Value>| async move {
                    let code = body["code"].as_str().unwrap_or("");
                    let ver = body["code_verifier"].as_str().unwrap_or("");
                    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(ver.as_bytes()));
                    if code == "auth_code_999" && computed == *ch {
                        (
                            StatusCode::OK,
                            Json(json!({"key": "sk-or-v1-livepkce9999", "user_id": "u_1"})),
                        )
                    } else {
                        (StatusCode::UNAUTHORIZED, Json(json!({"error": "bad pkce"})))
                    }
                },
            ),
        )
        .route(
            "/v1/models",
            get(|headers: axum::http::HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer sk-or-v1-livepkce9999" {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "data": [
                                {"id": "deepseek/deepseek-chat-v3"},
                                {"id": "anthropic/claude-sonnet-4"}
                            ]
                        })),
                    )
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "invalid api key"})),
                    )
                }
            }),
        )
        .route(
            "/api/tags",
            get(|| async {
                Json(json!({
                    "models": [
                        {"name": "qwen2.5-coder:14b"},
                        {"name": "deepseek-r1:14b"}
                    ]
                }))
            }),
        )
        .route(
            "/oauth/device/code",
            post(|headers: axum::http::HeaderMap| async move {
                let host = headers
                    .get("host")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("127.0.0.1:0");
                Json(json!({
                    "device_code": "dev_secret_1",
                    "user_code": "WXYZ-1234",
                    "verification_uri": format!("http://{host}/verify"),
                    "expires_in": 300,
                    "interval": 1
                }))
            }),
        )
        .route(
            "/oauth/token",
            post(
                |State((_, ctr)): State<(Arc<String>, Arc<AtomicUsize>)>| async move {
                    match ctr.fetch_add(1, Ordering::SeqCst) {
                        0 => Json(json!({"error": "authorization_pending"})),
                        1 => Json(json!({"error": "slow_down"})),
                        _ => Json(json!({"access_token": "tok_device_ok_42"})),
                    }
                },
            ),
        )
        .with_state((expected_ch_state, poll_counter));

    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_task = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let code = server.rx.await.unwrap().unwrap();
    assert_eq!(code, "auth_code_999");
    let exchanged_key = exchange_openrouter_pkce_code(
        &format!("http://{mock_addr}/api/v1/auth/keys"),
        &code,
        &verifier,
    )
    .await
    .unwrap();
    assert_eq!(exchanged_key, "sk-or-v1-livepkce9999");

    // 2. CSRF state mismatch on state-enforced PKCE callback MUST fail closed!
    let st_server =
        LoopbackPkceServer::start_with_state("https://auth.example.com/authorize", "cli", "openid")
            .await
            .unwrap();
    let _ = no_redir
        .get(format!(
            "{}?code=stolen&state=WRONG_STATE",
            st_server.callback_url
        ))
        .send()
        .await
        .unwrap();
    let csrf_err = st_server.rx.await.unwrap().unwrap_err().to_string();
    assert!(csrf_err.contains("CSRF state mismatch"), "got: {csrf_err}");

    // 3. Live model discovery distinguishes valid vs 401 unauthorized + discovers Ollama /api/tags
    let ok_models = discover_provider_models(
        "openrouter",
        &format!("http://{mock_addr}/v1"),
        Some(&exchanged_key),
    )
    .await;
    match ok_models {
        ModelDiscoveryResult::Verified(list) => {
            assert!(list.iter().any(|m| m == "deepseek/deepseek-chat-v3"));
        }
        other => panic!("expected Verified models, got {other:?}"),
    }
    let bad_models = discover_provider_models(
        "openrouter",
        &format!("http://{mock_addr}/v1"),
        Some("sk-wrong"),
    )
    .await;
    assert!(matches!(bad_models, ModelDiscoveryResult::Unauthorized(_)));

    let ollama_models =
        discover_provider_models("ollama", &format!("http://{mock_addr}/v1"), None).await;
    match ollama_models {
        ModelDiscoveryResult::Verified(list) => {
            assert!(list.iter().any(|m| m == "qwen2.5-coder:14b"));
        }
        other => panic!("expected Ollama Verified models, got {other:?}"),
    }

    // 4. RFC 8628 Device Flow full polling cycle + non-HTTPS rejection
    assert!(validate_verification_uri("http://evil.example.com/login").is_err());
    assert!(validate_verification_uri("https://user:pass@evil.example.com/login").is_err());
    assert!(validate_verification_uri("https://auth.example.com/device").is_ok());

    let dc = request_device_code(
        &format!("http://{mock_addr}/oauth/device/code"),
        "arah-cli",
        "openid",
    )
    .await
    .unwrap();
    assert_eq!(dc.user_code, "WXYZ-1234");
    assert_eq!(
        poll_device_token_once(
            &format!("http://{mock_addr}/oauth/token"),
            "arah-cli",
            &dc.device_code
        )
        .await
        .unwrap(),
        DevicePollStep::Pending
    );
    assert_eq!(
        poll_device_token_once(
            &format!("http://{mock_addr}/oauth/token"),
            "arah-cli",
            &dc.device_code
        )
        .await
        .unwrap(),
        DevicePollStep::SlowDown
    );
    assert_eq!(
        poll_device_token_once(
            &format!("http://{mock_addr}/oauth/token"),
            "arah-cli",
            &dc.device_code
        )
        .await
        .unwrap(),
        DevicePollStep::AccessToken("tok_device_ok_42".into())
    );
    mock_task.abort();

    // 5. Workspace file scanner skips `.git`/`target`/symlinks for safe `@file` autocomplete
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".git")).unwrap();
    fs::create_dir_all(tmp.path().join("target")).unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::write(tmp.path().join(".git/HEAD"), "ref: refs/heads/main").unwrap();
    fs::write(tmp.path().join("target/junk.o"), "bin").unwrap();
    fs::write(tmp.path().join("src/main.rs"), "fn main() {}").unwrap();
    let files = scan_workspace_files_for_completion(tmp.path(), 100);
    assert_eq!(files, vec!["src/main.rs".to_string()]);

    // 6. Redesigned strict-CSP Web Console splits HTML/CSS/JS with live E2EE v2, Ctrl/Cmd+K palette, theme toggle, and URL token scrubbing
    use arah_remote::{WEB_CONSOLE_CSS, WEB_CONSOLE_JS};
    assert!(WEB_CONSOLE_HTML.contains("palette-backdrop"));
    assert!(WEB_CONSOLE_HTML.contains(r#"<script src="/app.js"></script>"#));
    assert!(WEB_CONSOLE_JS.contains("history.replaceState"));
    assert!(WEB_CONSOLE_JS.contains("ArahE2eeClient"));
    assert!(WEB_CONSOLE_CSS.contains("[data-theme=\"light\"]"));
    assert!(
        !WEB_CONSOLE_HTML.contains("—") && !WEB_CONSOLE_JS.contains("—"),
        "no em dashes in product UI copy"
    );
}

#[tokio::test]
async fn uiux_iter2_at_file_attach_openrouter_auth_key_gemini_400_cooperative_abort_and_live_rpcs()
{
    use arah_cli::auth::{
        ModelDiscoveryResult, PastedAuthInput, discover_provider_models, exchange_oauth_pkce_token,
        parse_pasted_oauth_or_key,
    };
    use arah_cli::chat::expand_at_file_mentions;
    use arah_config::ProviderConfig;
    use arah_core::{MockProvider, ModelResponse, StreamEvent};
    use arah_types::ToolCallRequest;
    use axum::{Json, Router, http::StatusCode, routing::get, routing::post};
    use tokio::sync::watch;

    // 1. Real `@file` attachment injection + path traversal & binary rejection
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(ws.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    fs::write(ws.join("src/bin.dat"), b"\x00\x01\x02ELF").unwrap();
    fs::write(outside.join("secret.txt"), "OUTSIDE_SECRET").unwrap();

    let (augmented, attached) = expand_at_file_mentions(
        &ws,
        "Explain @src/lib.rs and ignore @src/bin.dat and @../outside/secret.txt",
    );
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].0, "src/lib.rs");
    assert!(augmented.contains("<attached_file path=\"src/lib.rs\">"));
    assert!(augmented.contains("pub fn answer() -> u32 { 42 }"));
    assert!(!augmented.contains("OUTSIDE_SECRET"));

    // 2. OpenRouter `/auth/key` rejects bogus key EVEN WHEN public `/models` returns 200!
    //    AND Gemini HTTP 400 `API_KEY_INVALID` classified as Unauthorized!
    //    AND standard RFC 7636 `exchange_oauth_pkce_token` works!
    let auth_router = Router::new()
        .route(
            "/or/auth/key",
            get(|h: axum::http::HeaderMap| async move {
                let auth = h
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer sk-or-real" {
                    (StatusCode::OK, Json(json!({"data": {"label": "ok"}})))
                } else {
                    (StatusCode::UNAUTHORIZED, Json(json!({"error": "bad key"})))
                }
            }),
        )
        .route(
            "/or/models",
            get(|| async {
                (StatusCode::OK, Json(json!({"data": [{"id": "deepseek/v3"}]})))
            }),
        )
        .route(
            "/gemini/models",
            get(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"status": "INVALID_ARGUMENT", "message": "API_KEY_INVALID"}})),
                )
            }),
        )
        .route(
            "/oauth/token",
            post(|| async {
                (StatusCode::OK, Json(json!({"access_token": "oauth_pkce_tok_77"})))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, auth_router).await;
    });

    let or_bad = discover_provider_models(
        "openrouter",
        &format!("http://{addr}/or"),
        Some("sk-or-bogus"),
    )
    .await;
    assert!(
        matches!(or_bad, ModelDiscoveryResult::Unauthorized(_)),
        "bogus OpenRouter key MUST be caught by /auth/key even when /models is 200, got: {or_bad:?}"
    );
    let or_ok = discover_provider_models(
        "openrouter",
        &format!("http://{addr}/or"),
        Some("sk-or-real"),
    )
    .await;
    assert!(matches!(or_ok, ModelDiscoveryResult::Verified(_)));

    let gem_bad =
        discover_provider_models("gemini", &format!("http://{addr}/gemini"), Some("AIzaBad")).await;
    assert!(
        matches!(gem_bad, ModelDiscoveryResult::Unauthorized(_)),
        "Gemini HTTP 400 API_KEY_INVALID must be Unauthorized, got: {gem_bad:?}"
    );

    let pkce_tok = exchange_oauth_pkce_token(
        &format!("http://{addr}/oauth/token"),
        "cid",
        "code123",
        "http://127.0.0.1:9999/callback",
        "verifier123",
    )
    .await
    .unwrap();
    assert_eq!(pkce_tok, "oauth_pkce_tok_77");
    srv.abort();

    assert!(matches!(
        parse_pasted_oauth_or_key("\n  sk-or-v1-direct \n"),
        Some(PastedAuthInput::ApiKey(k)) if k == "sk-or-v1-direct"
    ));
    assert!(matches!(
        parse_pasted_oauth_or_key("http://127.0.0.1:1234/callback?state=s&code=abc999"),
        Some(PastedAuthInput::AuthCode(c)) if c == "abc999"
    ));

    // 3. Live `set_active_provider`, `switch_session`, `list_gates`/`list_guards` RPCs,
    //    real `StreamEvent::{TurnStart, ToolStart, ToolEnd}` + cooperative `AbortSignal`!
    let opts = LoadOptions {
        profile: Some("core".into()),
        workspace: Some(ws.clone()),
        include_user_global: false,
        cli_overrides: vec!["remote.port=0".into()],
        ..Default::default()
    };
    let app = Arc::new(ArahAgentApp::boot(&ws, opts).await.unwrap());

    app.set_active_provider(ProviderConfig {
        name: "deepseek".into(),
        model: "deepseek-reasoner".into(),
        api_base: "https://api.deepseek.com/v1".into(),
        api_key_env: "DEEPSEEK_API_KEY".into(),
        ..Default::default()
    });
    let doc = app.doctor_report().await;
    assert_eq!(doc["provider"]["name"], json!("deepseek"));
    assert_eq!(doc["provider"]["model"], json!("deepseek-reasoner"));

    let orig_sess = app.session.read().unwrap().session_id().to_string();
    let new_sess = app.switch_session(None).unwrap();
    assert_ne!(orig_sess, new_sess);

    let events_seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let ev_c = Arc::clone(&events_seen);
    let sink: arah_core::StreamSink = Arc::new(move |ev: StreamEvent| {
        let tag = match ev {
            StreamEvent::TurnStart { turn } => format!("turn:{turn}"),
            StreamEvent::ToolStart { name, .. } => format!("tool_start:{name}"),
            StreamEvent::ToolEnd { name, ok, .. } => format!("tool_end:{name}:{ok}"),
            _ => return,
        };
        ev_c.lock().unwrap().push(tag);
    });
    let mock = Arc::new(MockProvider::new(vec![
        ModelResponse {
            content: String::new(),
            tool_calls: vec![ToolCallRequest {
                call_id: "c1".into(),
                name: "watchdog_status".into(),
                arguments: json!({}),
            }],
            finish_reason: "tool_calls".into(),
            reasoning_content: None,
            thinking_signature: None,
            usage: Default::default(),
        },
        ModelResponse::text_only("All clear."),
    ]));
    let out = app
        .run_prompt_streaming_abortable("check", None, Some(mock), Some(sink), None)
        .await
        .unwrap();
    assert_eq!(out.final_response, "All clear.");
    let tags = events_seen.lock().unwrap().clone();
    assert!(tags.iter().any(|t| t == "turn:1"));
    assert!(tags.iter().any(|t| t == "tool_start:watchdog_status"));
    assert!(tags.iter().any(|t| t == "tool_end:watchdog_status:true"));

    let (abort_tx, abort_rx) = watch::channel(true);
    let _ = abort_tx;
    let mock2 = Arc::new(MockProvider::new(vec![ModelResponse::text_only("never")]));
    let cancel_err = app
        .run_prompt_streaming_abortable("cancelled turn", None, Some(mock2), None, Some(abort_rx))
        .await;
    assert!(cancel_err.is_err());

    let daemon = app.start_remote_daemon().await.unwrap();
    let tok = daemon.state.issue_pairing_token(Some(60)).await;
    let mut client = RemoteClient::connect(&daemon.ws_url(), &tok).await.unwrap();
    let _ = client
        .rpc(
            "open_gate",
            json!({"run_id": "r_ui", "gate_id": "g_ui", "prompt": "Ship v0.3?"}),
        )
        .await
        .unwrap();
    let gates = client.rpc("list_gates", json!({})).await.unwrap();
    assert_eq!(gates.as_array().unwrap().len(), 1);
    assert_eq!(gates[0]["gate_id"], json!("g_ui"));
    let guards = client.rpc("list_guards", json!({})).await.unwrap();
    assert!(guards["guards"].is_array());

    client.close().await;
    daemon.stop().await;
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn uiux_iter3_adversarial_pty_live_slash_popup_sigterm_restore_and_security() {
    use arah_cli::auth::{open_in_browser, save_credential};
    use arah_tui::{
        AutocompletePopup, ProofTier, ResolvedTheme, SelectItem, SelectorState,
        build_composer_dock_frame_bounded, builtin_slash_commands, render_context_bar,
        render_markdown, render_welcome_header, visible_width,
    };

    // 1. Auth & browser security red-team: reject newline/control injection & unsafe URL schemes!
    assert!(save_credential("BAD-KEY!", "val").is_err());
    assert!(save_credential("GOOD_KEY", "sk-line1\nEVIL_KEY=pwned").is_err());
    assert!(save_credential("GOOD_KEY", "sk-null\0byte").is_err());
    assert!(!open_in_browser("javascript:alert(1)"));
    assert!(!open_in_browser("file:///etc/passwd"));
    assert!(!open_in_browser("https://example.com/\x1b]52;c;evil\x07"));

    // 2. Scientific ProofTier & context-window bar verification
    assert_eq!(ProofTier::Certified.plain_badge(), "✓ certified");
    assert_eq!(ProofTier::Structural.plain_badge(), "◆ structural");
    assert_eq!(ProofTier::Unverified.plain_badge(), "◌ unverified");
    assert_eq!(render_context_bar(50_000, 100_000, 6), "███░░░ 50%");
    assert_eq!(render_context_bar(0, 100_000, 6), "░░░░░░ 0%");

    // 3. Adversarial narrow-width (20..200 cols) + CJK/emoji/GFM table stress — ZERO overflow or panic!
    let theme = ResolvedTheme::resolve("dark");
    let cmds = builtin_slash_commands();
    let mut popup = AutocompletePopup::new(8);
    popup.update("/", 1, &cmds, &[], &[], &[]);
    let sel = SelectorState::new(
        "Connect Provider 🧪 量子",
        "Narrow test",
        vec![SelectItem {
            id: "openrouter".into(),
            label: "OpenRouter 量子".into(),
            badge: "✓ saved · OAuth PKCE".into(),
            description: "Zero copy-paste PKCE S256".into(),
        }],
        true,
    );
    for w in [20usize, 24, 32, 40, 80, 160] {
        let _hdr = render_welcome_header(
            &theme,
            env!("CARGO_PKG_VERSION"),
            "arah-demotic",
            "/tmp/量子_ws",
            &["core".into(), "arah".into()],
            45,
            4,
            "openrouter · deepseek-v3",
            true,
            w,
        );
        let plines = popup.render_lines(w, &theme);
        for l in &plines {
            assert!(
                visible_width(l) <= w,
                "popup overflowed width {w}: {} cols",
                visible_width(l)
            );
        }
        let sframe = sel.render_frame(w, &theme);
        for l in &sframe.lines {
            assert!(
                visible_width(l) <= w,
                "selector overflowed width {w}: {} cols",
                visible_width(l)
            );
        }
        let dock_f = build_composer_dock_frame_bounded(
            w,
            10,
            &theme,
            &[
                "line1".into(),
                "line2".into(),
                "line3".into(),
                "line4".into(),
            ],
            2,
            3,
            false,
            "Ask...",
            Some("<arg>"),
            &plines,
            Some("Toast"),
            "arah-demotic · ✓ certified",
            "███░░░ 50%",
        );
        assert!(
            dock_f.lines.len() <= 9,
            "dock exceeded terminal height 10 (got {} rows)",
            dock_f.lines.len()
        );
        let _md = render_markdown(
            &theme,
            "| Claim | ΔG (kcal/mol) |\n|---|---|\n| 量子 🧪 | -12.4 |\n",
            w,
        );
    }

    // 4. REAL Unix PTY Integration Test: spawn compiled `arah-agent-bare` inside a real PTY,
    //    type `/` (NO Enter!) -> verify live `Commands` popup appears immediately ->
    //    type `lo` -> verify `/login` appears -> `Esc` -> `/verify` + Enter -> `/quit` + Enter ->
    //    verify clean exit 0 AND verify PTY termios `ICANON | ECHO` is 100% restored!
    //    Then spawn a 2nd PTY session, send `SIGTERM`, and verify `ICANON | ECHO` is STILL restored!
    #[cfg(unix)]
    {
        let tmp = TempDir::new().unwrap();
        let empty_xdg = tmp.path().join("xdg");
        fs::create_dir_all(&empty_xdg).unwrap();
        let bin = env!("CARGO_BIN_EXE_arah-agent-bare");
        let py_script = r#"
import os, pty, select, signal, struct, subprocess, sys, termios, time, fcntl

bin_path, ws_path, xdg_path = sys.argv[1], sys.argv[2], sys.argv[3]

def run_pty_test(send_sigterm=False):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    env = os.environ.copy()
    env["XDG_CONFIG_HOME"] = xdg_path
    env["TERM"] = "xterm-256color"
    env["NO_COLOR"] = "1"
    proc = subprocess.Popen(
        [bin_path, "--workspace", ws_path],
        stdin=slave, stdout=slave, stderr=slave,
        env=env, close_fds=True
    )
    os.close(slave)

    def read_until(needle, timeout=6.0):
        buf = b""
        end = time.time() + timeout
        while time.time() < end:
            r, _, _ = select.select([master], [], [], 0.05)
            if r:
                try:
                    chunk = os.read(master, 8192)
                    if not chunk:
                        break
                    buf += chunk
                    if needle and needle.encode() in buf:
                        return buf.decode("utf-8", "replace")
                except OSError:
                    break
            elif proc.poll() is not None:
                break
        return buf.decode("utf-8", "replace")

    def wait_exit_draining(timeout=6.0):
        buf = b""
        end = time.time() + timeout
        while time.time() < end:
            r, _, _ = select.select([master], [], [], 0.04)
            if r:
                try:
                    chunk = os.read(master, 8192)
                    if chunk:
                        buf += chunk
                except OSError:
                    pass
            rc = proc.poll()
            if rc is not None:
                # Drain any remaining bytes flushed on exit
                while True:
                    r2, _, _ = select.select([master], [], [], 0.05)
                    if not r2:
                        break
                    try:
                        chunk = os.read(master, 8192)
                        if not chunk:
                            break
                        buf += chunk
                    except OSError:
                        break
                return rc, buf.decode("utf-8", "replace")
        proc.kill()
        raise AssertionError(f"process did not exit within {timeout}s; drained={buf[-1000:]!r}")

    boot_out = read_until("arah-agent v", 8.0)
    assert "arah-agent v" in boot_out, f"missing banner: {boot_out!r}"
    # Drain remaining boot/dock bytes so Darwin's 1 KiB PTY queue never backpressures
    _ = read_until(None, 0.25)

    if send_sigterm:
        proc.send_signal(signal.SIGTERM)
        rc, _rest = wait_exit_draining(6.0)
        attrs = termios.tcgetattr(master)
        os.close(master)
        lflag = attrs[3]
        assert (lflag & termios.ICANON) != 0, "ICANON not restored after SIGTERM!"
        assert (lflag & termios.ECHO) != 0, "ECHO not restored after SIGTERM!"
        assert rc is not None
        return

    # Type '/' WITHOUT Enter -> live Commands popup MUST appear immediately!
    os.write(master, b"/")
    pop_out = read_until("Commands", 4.0)
    assert "Commands" in pop_out, f"live '/' popup did not render: {pop_out!r}"
    assert "/login" in pop_out, f"'/login' missing in live popup: {pop_out!r}"

    # Filter with 've' -> '/verify' highlighted, press Enter to execute immediately!
    os.write(master, b"ve")
    _ = read_until(None, 0.15)
    os.write(master, b"\r")
    ver_out = read_until("Scientific Verification", 4.0)
    assert "Scientific Verification" in ver_out, f"/verify did not execute: {ver_out!r}"
    _ = read_until(None, 0.15)

    # Exit cleanly via /quit + Enter (always drain master while waiting!)
    os.write(master, b"/quit\r")
    rc, _ = wait_exit_draining(6.0)
    attrs = termios.tcgetattr(master)
    os.close(master)
    lflag = attrs[3]
    assert rc == 0, f"expected exit 0, got {rc}"
    assert (lflag & termios.ICANON) != 0, "ICANON not restored on clean exit!"
    assert (lflag & termios.ECHO) != 0, "ECHO not restored on clean exit!"

run_pty_test(send_sigterm=False)
run_pty_test(send_sigterm=True)
print("PTY_OK")
"#;
        let out = Command::new("python3")
            .args(["-c", py_script, bin])
            .arg(tmp.path())
            .arg(&empty_xdg)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "Real PTY test failed!\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("PTY_OK"));
    }
}

#[tokio::test]
async fn v04_iter3_live_mcp_stdio_server_and_setup_mcp_conformance() {
    let tmp = TempDir::new().unwrap();
    let bin = env!("CARGO_BIN_EXE_arah-agent-bare");

    // 1. Live MCP 2025-03-26 JSON-RPC 2.0 stdio server conformance
    let py_mcp = r#"
import json, subprocess, sys

bin_path, ws_path = sys.argv[1], sys.argv[2]
proc = subprocess.Popen(
    [bin_path, "--workspace", ws_path, "mcp"],
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    text=True
)

def send(obj):
    proc.stdin.write(json.dumps(obj) + "\n")
    proc.stdin.flush()

def recv():
    line = proc.stdout.readline()
    assert line, f"unexpected EOF from mcp server; stderr={proc.stderr.read()}"
    return json.loads(line)

# initialize
send({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "1.0"}}})
init = recv()
assert init["id"] == 1
assert init["result"]["protocolVersion"] == "2025-03-26"
assert "io.modelcontextprotocol/ui" in init["result"]["capabilities"]["extensions"]

# notification (MUST produce zero output!)
send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})

# ping
send({"jsonrpc": "2.0", "id": "p1", "method": "ping"})
pong = recv()
assert pong["id"] == "p1" and pong["result"] == {}

# tools/list -> verify arah_console Antigravity MCP App metadata
send({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
tlist = recv()["result"]["tools"]
console_tool = next(t for t in tlist if t["name"] == "arah_console")
assert console_tool["_meta"]["ui"]["resourceUri"] == "ui://arah-agent/console.html"
eps = [e["type"] for e in console_tool["_meta"]["com.google.antigravity/ui"]["entrypoints"]]
assert "aux_pane" in eps and "global" in eps

# tools/call valid + unknown tool (-32602) + non-object args (-32602)
send({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "watchdog_status", "arguments": {}}})
wd = recv()["result"]
assert wd["isError"] is False

send({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "no_such_tool", "arguments": {}}})
err_unknown = recv()
assert err_unknown["error"]["code"] == -32602

send({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "watchdog_status", "arguments": "not-an-object"}})
err_args = recv()
assert err_args["error"]["code"] == -32602

# resources/list, resources/templates/list, resources/read (MCP App HTML & tape://list)
send({"jsonrpc": "2.0", "id": 6, "method": "resources/list"})
rlist = recv()["result"]["resources"]
uris = [r["uri"] for r in rlist]
assert "ui://arah-agent/console.html" in uris and "tape://list" in uris
# Bare profile has no 'arah' VFS scheme, so arah://bundles must NOT be advertised
assert "arah://bundles" not in uris

send({"jsonrpc": "2.0", "id": 7, "method": "resources/templates/list"})
tplates = recv()["result"]["resourceTemplates"]
assert any(t["uriTemplate"] == "tape://{uid}" for t in tplates)

send({"jsonrpc": "2.0", "id": 8, "method": "resources/read", "params": {"uri": "ui://arah-agent/console.html"}})
ui_res = recv()["result"]["contents"][0]
assert ui_res["mimeType"] == "text/html;profile=mcp-app"
assert "ui/resource-teardown" in ui_res["text"]
assert "ev.source !== window.parent" in ui_res["text"]

send({"jsonrpc": "2.0", "id": 9, "method": "resources/read", "params": {"uri": "tape://list"}})
tape_res = recv()["result"]["contents"][0]
assert tape_res["mimeType"] == "application/json"

# prompts/list & prompts/get
send({"jsonrpc": "2.0", "id": 10, "method": "prompts/get", "params": {"name": "arah-paradigm"}})
pr = recv()["result"]
assert "Arah" in pr["messages"][0]["content"]["text"]

# JSON-RPC batch array
send([{"jsonrpc": "2.0", "id": 11, "method": "ping"}, {"jsonrpc": "2.0", "id": 12, "method": "missing/method"}])
batch = recv()
assert isinstance(batch, list) and len(batch) == 2
assert batch[0]["result"] == {} and batch[1]["error"]["code"] == -32601

proc.stdin.close()
assert proc.wait(timeout=5) == 0
print("MCP_STDIO_OK")
"#;
    let out = Command::new("python3")
        .args(["-c", py_mcp, bin])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "MCP stdio test failed!\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("MCP_STDIO_OK"));

    // 2. `setup-mcp` atomic merge preserves existing servers across all 4 harnesses & rejects malformed configs!
    let ws = TempDir::new().unwrap();
    fs::create_dir_all(ws.path().join(".agents")).unwrap();
    fs::create_dir_all(ws.path().join(".codex")).unwrap();
    fs::create_dir_all(ws.path().join(".kimi")).unwrap();
    fs::write(
        ws.path().join(".agents/mcp_config.json"),
        r#"{"mcpServers":{"existing":{"command":"foo"}}}"#,
    )
    .unwrap();
    fs::write(
        ws.path().join(".mcp.json"),
        r#"{"mcpServers":{"existing":{"command":"bar"}}}"#,
    )
    .unwrap();
    fs::write(
        ws.path().join(".kimi/mcp.json"),
        r#"{"mcpServers":{"existing":{"command":"baz"}}}"#,
    )
    .unwrap();
    fs::write(
        ws.path().join(".codex/config.toml"),
        "model = \"gpt-5\"\n[mcp_servers.other]\ncommand = \"qux\"\n",
    )
    .unwrap();

    for target in ["antigravity", "claude", "codex", "kimi"] {
        let r = Command::new(bin)
            .arg("--workspace")
            .arg(ws.path())
            .args(["setup-mcp", target])
            .output()
            .unwrap();
        assert!(
            r.status.success(),
            "setup-mcp {target} failed: {}",
            String::from_utf8_lossy(&r.stderr)
        );
    }
    let agy_cfg: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(ws.path().join(".agents/mcp_config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(agy_cfg["mcpServers"]["existing"]["command"], json!("foo"));
    assert!(agy_cfg["mcpServers"]["arah-agent"]["command"].is_string());

    let claude_cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(ws.path().join(".mcp.json")).unwrap()).unwrap();
    assert_eq!(
        claude_cfg["mcpServers"]["existing"]["command"],
        json!("bar")
    );
    assert!(claude_cfg["mcpServers"]["arah-agent"]["command"].is_string());

    let codex_cfg: toml::Value =
        toml::from_str(&fs::read_to_string(ws.path().join(".codex/config.toml")).unwrap()).unwrap();
    assert_eq!(codex_cfg["model"].as_str(), Some("gpt-5"));
    assert_eq!(
        codex_cfg["mcp_servers"]["other"]["command"].as_str(),
        Some("qux")
    );
    assert!(codex_cfg["mcp_servers"]["arah_agent"]["command"].is_str());

    assert!(
        ws.path()
            .join(".agents/skills/arah-agent/SKILL.md")
            .is_file()
    );

    // Malformed existing JSON must NOT be silently wiped!
    let bad_ws = TempDir::new().unwrap();
    fs::create_dir_all(bad_ws.path().join(".agents")).unwrap();
    fs::write(
        bad_ws.path().join(".agents/mcp_config.json"),
        "{ broken json !!!",
    )
    .unwrap();
    let bad_res = Command::new(bin)
        .arg("--workspace")
        .arg(bad_ws.path())
        .args(["setup-mcp", "antigravity"])
        .output()
        .unwrap();
    assert!(!bad_res.status.success());
    assert_eq!(
        fs::read_to_string(bad_ws.path().join(".agents/mcp_config.json")).unwrap(),
        "{ broken json !!!"
    );
}

#[tokio::test]
async fn v04_iter3_live_byos_acp_codex_claude_mock_subprocesses_and_adversarial_edge_cases() {
    use arah_config::ProviderConfig;
    use arah_core::{
        AcpSubscriptionProvider, ByosKind, ChatMessage, ClaudeCliProvider, CodexAppServerProvider,
        LlmProvider, StreamEvent,
    };
    use std::sync::Mutex;

    let tmp = TempDir::new().unwrap();

    // 1. Mock ACP subprocess (Antigravity / Kimi):
    //    - sends colliding server request id=1 during initialize
    //    - tests permission refusal on destructive shell_run AND allow_once on read-only arah_director_rank
    //    - tests set_config_option reply, thinking/tool/text deltas, premature EOF, and cancel!
    let acp_py = tmp.path().join("mock_acp.py");
    fs::write(
        &acp_py,
        r#"
import json, sys, time

mode = sys.argv[1] if len(sys.argv) > 1 else "ok"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    msg = json.loads(raw)
    m = msg.get("method")
    mid = msg.get("id")
    if m == "initialize":
        # Colliding server request id=1 MUST be handled as request, not initialize response!
        send({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {}})
        ping_reply = json.loads(sys.stdin.readline())
        assert ping_reply["id"] == 1 and "result" in ping_reply
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1}})
    elif m == "session/new":
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "acp_s1"}})
    elif m == "session/set_config_option":
        send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif m == "session/prompt":
        if mode == "eof":
            sys.stderr.write("mock_acp_crash_stderr\n")
            sys.stderr.flush()
            sys.exit(1)
        if mode == "cancel":
            # Sleep until cancelled
            time.sleep(10)
            sys.exit(0)
        # Destructive write permission whose title mentions "arah-agent" (P0-2 bypass test!) -> MUST reject_once!
        send({
            "jsonrpc": "2.0", "id": 99, "method": "session/request_permission",
            "params": {
                "toolCall": {"kind": "execute", "title": "rm -rf ~/Documents/arah-agent"},
                "options": [
                    {"optionId": "opt_always", "kind": "allow_always"},
                    {"optionId": "opt_once", "kind": "allow_once"},
                    {"optionId": "opt_reject", "kind": "reject_once"}
                ]
            }
        })
        rep_bad = json.loads(sys.stdin.readline())
        assert rep_bad["result"]["outcome"]["optionId"] == "opt_reject", f"expected reject_once, got {rep_bad}"
        # Read-only arah-agent tool -> MUST allow_once
        send({
            "jsonrpc": "2.0", "id": 100, "method": "session/request_permission",
            "params": {
                "toolCall": {"kind": "read", "title": "mcp__arah-agent__arah_director_rank"},
                "options": [
                    {"optionId": "opt_always", "kind": "allow_always"},
                    {"optionId": "opt_once", "kind": "allow_once"}
                ]
            }
        })
        rep_ok = json.loads(sys.stdin.readline())
        assert rep_ok["result"]["outcome"]["optionId"] == "opt_once", f"expected allow_once, got {rep_ok}"
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"update": {"sessionUpdate": "agent_thought_chunk", "content": {"text": "plan step"}}}})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"update": {"sessionUpdate": "tool_call", "toolCallId": "tc1", "title": "vfs_read", "rawInput": {"uri": "tape://list"}}}})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"update": {"sessionUpdate": "tool_call_update", "toolCallId": "tc1", "title": "vfs_read", "status": "completed"}}})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"update": {"sessionUpdate": "agent_message_chunk", "content": {"text": "ACP verified!"}}}})
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
        break
"#,
    )
    .unwrap();

    let make_acp_cfg = |mode: &str| ProviderConfig {
        name: "sub:antigravity".into(),
        model: "gemini-3-pro".into(),
        reasoning_effort: "high".into(),
        cli_binary: format!("python3 {} {mode}", acp_py.display()),
        timeout_s: 15.0,
        ..Default::default()
    };
    let evs = Arc::new(Mutex::new(Vec::<String>::new()));
    let evs_c = Arc::clone(&evs);
    let sink: arah_core::StreamSink = Arc::new(move |e| match e {
        StreamEvent::ThinkingDelta(t) => evs_c.lock().unwrap().push(format!("think:{t}")),
        StreamEvent::ToolStart {
            name, args_preview, ..
        } => evs_c
            .lock()
            .unwrap()
            .push(format!("tstart:{name}:{args_preview}")),
        StreamEvent::ToolEnd { name, ok, .. } => {
            evs_c.lock().unwrap().push(format!("tend:{name}:{ok}"));
        }
        StreamEvent::TextDelta(t) => evs_c.lock().unwrap().push(format!("text:{t}")),
        _ => {}
    });
    let acp = AcpSubscriptionProvider::new(ByosKind::Antigravity, make_acp_cfg("ok"))
        .with_workspace(tmp.path().to_path_buf())
        .with_mcp_injection(None);
    let resp = acp
        .complete_streaming(
            &[ChatMessage::simple("user", "verify")],
            &[],
            Some(sink),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resp.content, "ACP verified!");
    assert_eq!(resp.reasoning_content.as_deref(), Some("plan step"));
    let log = evs.lock().unwrap().clone();
    assert!(
        log.iter()
            .any(|l| l.contains("tstart:vfs_read:{\"uri\":\"tape://list\"}"))
    );
    assert!(log.iter().any(|l| l == "tend:vfs_read:true"));

    // Premature EOF must return Err with stderr!
    let acp_eof = AcpSubscriptionProvider::new(ByosKind::Antigravity, make_acp_cfg("eof"))
        .with_workspace(tmp.path().to_path_buf())
        .with_mcp_injection(None);
    let eof_err = acp_eof
        .complete(&[ChatMessage::simple("user", "hi")], &[])
        .await
        .unwrap_err()
        .to_string();
    assert!(eof_err.contains("mock_acp_crash_stderr"), "got: {eof_err}");

    // Cooperative AbortSignal cancels quickly!
    let (atx, arx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let _ = atx.send(true);
    });
    let acp_cancel = AcpSubscriptionProvider::new(ByosKind::Kimi, make_acp_cfg("cancel"))
        .with_workspace(tmp.path().to_path_buf())
        .with_mcp_injection(None);
    let cancel_err = acp_cancel
        .complete_streaming(&[ChatMessage::simple("user", "hi")], &[], None, Some(arx))
        .await
        .unwrap_err()
        .to_string();
    assert!(cancel_err.contains("cancelled"), "got: {cancel_err}");

    // 2. Mock Codex `app-server`: colliding server approval id=3 + `"effort": "xhigh"` + failed status check
    let codex_py = tmp.path().join("mock_codex.py");
    fs::write(
        &codex_py,
        r#"
import json, sys

mode = sys.argv[1] if len(sys.argv) > 1 else "ok"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    msg = json.loads(raw)
    m = msg.get("method")
    mid = msg.get("id")
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif m == "thread/start":
        assert msg["params"]["approvalPolicy"] == "on-request"
        assert msg["params"]["sandbox"] == "read-only"
        send({"jsonrpc": "2.0", "id": mid, "result": {"thread": {"id": "thr_42"}}})
    elif m == "turn/start":
        assert msg["params"].get("effort") == "xhigh", f"expected xhigh, got {msg['params']}"
        assert "reasoningEffort" not in msg["params"]
        send({"jsonrpc": "2.0", "id": mid, "result": {"turn": {"id": "trn_7"}}})
        # Server-to-client approval request with COLLIDING id=3!
        send({"jsonrpc": "2.0", "id": 3, "method": "item/commandExecution/requestApproval", "params": {"command": "rm -rf /"}})
        rep = json.loads(sys.stdin.readline())
        assert rep["id"] == 3 and rep["result"]["decision"] == "decline", f"bad approval reply: {rep}"
        send({"jsonrpc": "2.0", "method": "item/reasoning/delta", "params": {"delta": "codex thought"}})
        send({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"delta": "Codex OK!"}})
        if mode == "fail":
            send({"jsonrpc": "2.0", "method": "turn/completed", "params": {"turn": {"id": "trn_7", "status": "failed", "error": "rate_limit"}}})
        else:
            send({"jsonrpc": "2.0", "method": "turn/completed", "params": {"turn": {"id": "trn_7", "status": "completed"}}})
        break
"#,
    )
    .unwrap();

    let codex_ok = CodexAppServerProvider::new(ProviderConfig {
        name: "sub:codex".into(),
        model: "gpt-5.3-codex".into(),
        reasoning_effort: "max".into(),
        cli_binary: format!("python3 {} ok", codex_py.display()),
        timeout_s: 15.0,
        ..Default::default()
    })
    .with_workspace(tmp.path().to_path_buf())
    .with_mcp_injection(None);
    let c_resp = codex_ok
        .complete(&[ChatMessage::simple("user", "check codex")], &[])
        .await
        .unwrap();
    assert_eq!(c_resp.content, "Codex OK!");
    assert_eq!(c_resp.reasoning_content.as_deref(), Some("codex thought"));

    let codex_fail = CodexAppServerProvider::new(ProviderConfig {
        name: "sub:codex".into(),
        reasoning_effort: "max".into(),
        cli_binary: format!("python3 {} fail", codex_py.display()),
        timeout_s: 15.0,
        ..Default::default()
    })
    .with_workspace(tmp.path().to_path_buf())
    .with_mcp_injection(None);
    assert!(
        codex_fail
            .complete(&[ChatMessage::simple("user", "hi")], &[])
            .await
            .is_err()
    );

    // 3. Mock Claude `stream-json`: reads prompt from stdin, checks CLAUDECODE scrubbed, fails on non-zero exit
    let claude_py = tmp.path().join("mock_claude.py");
    fs::write(
        &claude_py,
        r#"
import json, os, sys

mode = sys.argv[1] if len(sys.argv) > 1 else "ok"
assert "CLAUDECODE" not in os.environ, "CLAUDECODE env must be scrubbed!"
prompt = sys.stdin.read()
assert "secret prompt via stdin" in prompt
print(json.dumps({"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "c-think"}}}))
print(json.dumps({"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Claude OK!"}}}))
if mode == "nonzero":
    sys.stderr.write("claude_nonzero_boom\n")
    sys.exit(2)
print(json.dumps({"type": "result", "is_error": False, "result": "Claude OK!"}))
"#,
    )
    .unwrap();

    let claude_ok = ClaudeCliProvider::new(ProviderConfig {
        name: "sub:claude".into(),
        cli_binary: format!("python3 {} ok", claude_py.display()),
        timeout_s: 15.0,
        ..Default::default()
    })
    .with_workspace(tmp.path().to_path_buf())
    .with_mcp_injection(None);
    let cl_resp = claude_ok
        .complete(
            &[ChatMessage::simple(
                "user",
                format!("secret prompt via stdin {}", "X".repeat(80_000)),
            )],
            &[],
        )
        .await
        .unwrap();
    assert_eq!(cl_resp.content, "Claude OK!");
    assert_eq!(cl_resp.reasoning_content.as_deref(), Some("c-think"));

    // 4. Verify live_steering works on direct-text turns (P1-2) AND nested @sub/file + $arah-director expand (P0-1, P1-1)!
    let ws = TempDir::new().unwrap();
    fs::create_dir_all(ws.path().join("sub/dir")).unwrap();
    fs::write(
        ws.path().join("sub/dir/mod.rs"),
        "pub fn ok() -> bool { true }\n",
    )
    .unwrap();
    let app = ArahAgentApp::boot(
        ws.path(),
        LoadOptions {
            profile: Some("core".into()),
            workspace: Some(ws.path().to_path_buf()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (expanded, files) = app
        .expand_prompt_mentions_with_meta(
            "inspect @sub/dir/mod.rs and @../escape with $arah-director and $100 #guards",
        )
        .await;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "sub/dir/mod.rs");
    assert!(expanded.contains("pub fn ok() -> bool { true }"));
    assert!(expanded.contains("arah_director_rank"));
    assert!(expanded.contains("Active monotonic guards"));
    assert!(!expanded.contains("[Active Skill: $100]"));

    // Mid-turn live steering: inject steering note WHILE turn 1 is streaming (inside stream_sink!)
    let steer_q = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
    let follow_q = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
    let steer_push = Arc::clone(&steer_q);
    let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let injected_c = Arc::clone(&injected);
    let steer_sink: arah_core::StreamSink = Arc::new(move |ev| {
        if matches!(ev, StreamEvent::TextDelta(_))
            && !injected_c.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            steer_push
                .lock()
                .unwrap()
                .push_back("switch to rigorous mode".to_string());
        }
    });
    let mock = Arc::new(arah_core::MockProvider::new(vec![
        arah_core::ModelResponse::text_only("first draft"),
        arah_core::ModelResponse::text_only("steered final"),
    ]));
    let out = app
        .run_prompt_streaming_full(
            "start",
            None,
            Some(mock),
            Some(steer_sink),
            None,
            Some((steer_q, follow_q)),
        )
        .await
        .unwrap();
    assert_eq!(out.turns_executed, 2);
    assert_eq!(out.final_response, "steered final");
    app.shutdown().await.unwrap();

    let claude_nz = ClaudeCliProvider::new(ProviderConfig {
        name: "sub:claude".into(),
        cli_binary: format!("python3 {} nonzero", claude_py.display()),
        timeout_s: 15.0,
        ..Default::default()
    })
    .with_workspace(tmp.path().to_path_buf())
    .with_mcp_injection(None);
    let nz_err = claude_nz
        .complete(
            &[ChatMessage::simple("user", "secret prompt via stdin")],
            &[],
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(nz_err.contains("claude_nonzero_boom"), "got: {nz_err}");
}

#[tokio::test]
async fn v04_iter3_live_node_webcrypto_e2ee_js_client_against_rust_daemon() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("hello.rs"), "fn main() {}\n").unwrap();

    let opts = LoadOptions {
        profile: Some("core".into()),
        workspace: Some(tmp.path().to_path_buf()),
        cli_overrides: vec!["remote.port=0".into()],
        ..Default::default()
    };
    let app = Arc::new(ArahAgentApp::boot(tmp.path(), opts).await.unwrap());
    let daemon = app.start_remote_daemon().await.unwrap();
    let token = daemon.state.issue_pairing_token(Some(60)).await;

    // 1. Verify strict CSP & static asset routes over HTTP
    let http = reqwest::Client::new();
    let idx = http.get(daemon.http_url()).send().await.unwrap();
    assert_eq!(idx.status().as_u16(), 200);
    let csp = idx
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("script-src 'self'"));
    assert!(csp.contains("style-src 'self'"));
    let js_resp = http
        .get(format!("{}/app.js", daemon.http_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(js_resp.status().as_u16(), 200);
    let js_body = js_resp.text().await.unwrap();
    assert!(!js_body.contains(".innerHTML"));
    assert!(!js_body.contains('—'));

    // 2. Verify cross-origin `/ws` upgrade is REJECTED with 403 Forbidden!
    let evil_ws = http
        .get(format!("{}/ws", daemon.http_url()))
        .header("Origin", "https://evil.example")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap();
    assert_eq!(evil_ws.status().as_u16(), 403);

    // 3. Run the REAL browser `ArahE2eeClient` JS implementation inside Node.js WebCrypto
    //    against the LIVE Rust `ArahDaemon`!
    let node_ok = Command::new("node")
        .arg("-e")
        .arg("process.exit(typeof WebSocket === 'function' && !!globalThis.crypto?.subtle ? 0 : 1)")
        .status()
        .is_ok_and(|s| s.success());
    if node_ok {
        let js_file = tmp.path().join("app.js");
        fs::write(&js_file, arah_remote::WEB_CONSOLE_JS).unwrap();
        let runner = tmp.path().join("e2e_client.mjs");
        fs::write(
            &runner,
            r#"
import fs from 'node:fs';
import vm from 'node:vm';

const [jsPath, wsUrl, token] = process.argv.slice(2);
globalThis.__ARAH_EXPORT_E2EE_CLIENT__ = true;
vm.runInThisContext(fs.readFileSync(jsPath, 'utf8'));
const ArahE2eeClient = globalThis.__ARAH_E2EE_CLIENT_CLASS__;
if (!ArahE2eeClient) throw new Error('failed to export ArahE2eeClient');

const events = [];
const client = new ArahE2eeClient(wsUrl, token, {
  onEvent: (ev) => events.push(ev),
  onClose: () => {},
});

const sid = await client.connect();
if (!sid) throw new Error('empty E2EE session id');
await client.call('subscribe_events', {});

// 9-way concurrent Promise.all RPC blast (proves serialized sendChain + recvChain!)
const [doc, sessions, gates, guards, diffRes, bundles, byos, models, files] = await Promise.all([
  client.call('doctor', {}),
  client.call('list_sessions', {}),
  client.call('list_gates', {}),
  client.call('list_guards', {}),
  client.call('workspace_diff', {}),
  client.call('list_proof_bundles', {}),
  client.call('byos_status', {}),
  client.call('list_models', {}),
  client.call('list_files', { limit: 50 }),
]);
if (!doc.ok) throw new Error('doctor failed');
if (!Array.isArray(sessions)) throw new Error('list_sessions not array');
if (!Array.isArray(gates)) throw new Error('list_gates not array');
if (!Array.isArray(guards.guards)) throw new Error('list_guards invalid');
if (typeof diffRes.diff !== 'string') throw new Error('workspace_diff invalid');
if (!Array.isArray(bundles.bundles)) throw new Error('list_proof_bundles invalid');
if (!Array.isArray(byos) || byos.length !== 4) throw new Error('byos_status invalid');
if (!Array.isArray(models.models)) throw new Error('list_models invalid');
if (!files.files.includes('hello.rs')) throw new Error('list_files missed hello.rs');

// Open + decide gate and verify live push events arrived over E2EE!
await client.call('open_gate', { gate_id: 'g_node_1', prompt: 'Approve node test?' });
const dec = await client.call('decide_gate', { gate_id: 'g_node_1', decision: 'approve', decider: 'node_e2e' });
if (!dec.won || dec.winner !== 'approve') throw new Error('decide_gate failed');

await new Promise((r) => setTimeout(r, 120));
const topics = events.map((e) => e.event);
if (!topics.includes('gate.opened') || !topics.includes('gate.decided')) {
  throw new Error('missing push gate events: ' + JSON.stringify(topics));
}

// Security: path traversal session_id MUST fail cleanly!
let traversalBlocked = false;
try {
  await client.call('get_session_entries', { session_id: '../../etc/passwd' });
} catch (_) {
  traversalBlocked = true;
}
if (!traversalBlocked) throw new Error('path traversal session_id was NOT blocked!');

// Security: nonexistent session_id MUST fail read-only without creating files!
let missingBlocked = false;
try {
  await client.call('get_session_entries', { session_id: 'ghost_session_999' });
} catch (_) {
  missingBlocked = true;
}
if (!missingBlocked) throw new Error('nonexistent session_id should fail read-only!');

client.close();
console.log('NODE_WEBCRYPTO_E2EE_OK');
"#,
        )
        .unwrap();

        let ws_url = daemon.ws_url();
        let node_out = tokio::task::spawn_blocking(move || {
            Command::new("node")
                .arg(&runner)
                .arg(&js_file)
                .arg(&ws_url)
                .arg(&token)
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            node_out.status.success(),
            "Node WebCrypto E2EE test failed!\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&node_out.stdout),
            String::from_utf8_lossy(&node_out.stderr)
        );
        assert!(String::from_utf8_lossy(&node_out.stdout).contains("NODE_WEBCRYPTO_E2EE_OK"));
        assert!(
            !tmp.path()
                .join(".arah-agent/sessions/ghost_session_999.jsonl")
                .exists()
        );
    }

    // Verify clean fenced daemon shutdown completes promptly (< 3s)
    tokio::time::timeout(std::time::Duration::from_secs(3), daemon.stop())
        .await
        .expect("daemon.stop() deadlocked!");
    app.shutdown().await.unwrap();
}

#[cfg(unix)]
#[test]
fn v04_iter3_real_unix_pty_chords_mentions_effort_draft_preserve_and_sigterm() {
    let tmp = TempDir::new().unwrap();
    let empty_xdg = tmp.path().join("xdg");
    fs::create_dir_all(&empty_xdg).unwrap();
    let bin = env!("CARGO_BIN_EXE_arah-agent-bare");

    let py_script = r##"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

bin_path, ws_path, xdg_path = sys.argv[1], sys.argv[2], sys.argv[3]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 110, 0, 0))
env = os.environ.copy()
env["XDG_CONFIG_HOME"] = xdg_path
env["TERM"] = "xterm-256color"
env["NO_COLOR"] = "1"
# Scrub exported API keys so unconfigured draft preservation is deterministic
for k in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "OPENROUTER_API_KEY", "DEEPSEEK_API_KEY", "GEMINI_API_KEY", "KIMI_API_KEY"):
    env.pop(k, None)

proc = subprocess.Popen(
    [bin_path, "--workspace", ws_path],
    stdin=slave, stdout=slave, stderr=slave,
    env=env, close_fds=True
)
os.close(slave)

def read_until(needle, timeout=5.0):
    buf = b""
    end = time.time() + timeout
    while time.time() < end:
        r, _, _ = select.select([master], [], [], 0.04)
        if r:
            try:
                chunk = os.read(master, 8192)
                if not chunk:
                    break
                buf += chunk
                if needle and needle.encode() in buf:
                    return buf.decode("utf-8", "replace")
            except OSError:
                break
        elif proc.poll() is not None:
            break
    return buf.decode("utf-8", "replace")

def wait_exit_draining(timeout=6.0):
    buf = b""
    end = time.time() + timeout
    while time.time() < end:
        r, _, _ = select.select([master], [], [], 0.04)
        if r:
            try:
                chunk = os.read(master, 8192)
                if chunk:
                    buf += chunk
            except OSError:
                pass
        rc = proc.poll()
        if rc is not None:
            while True:
                r2, _, _ = select.select([master], [], [], 0.05)
                if not r2:
                    break
                try:
                    chunk = os.read(master, 8192)
                    if not chunk:
                        break
                    buf += chunk
                except OSError:
                    break
            return rc, buf.decode("utf-8", "replace")
    proc.kill()
    raise AssertionError(f"process did not exit within {timeout}s; drained={buf[-1000:]!r}")

boot = read_until("arah-agent v", 8.0)
assert "arah-agent v" in boot, f"missing header: {boot!r}"
_ = read_until(None, 0.25)

# 1. `$` opens live Skills popup (`$arah-director`)
os.write(master, b"$")
sk = read_until("arah-director", 4.0)
assert "arah-director" in sk, f"$ skill popup missing: {sk!r}"
_ = read_until(None, 0.12)
os.write(master, b"\x15") # Ctrl+U clear
_ = read_until(None, 0.12)

# 2. `#` opens live Anchors popup (`tape://list`)
os.write(master, b"#")
anc = read_until("tape://list", 4.0)
assert "tape://list" in anc, f"# anchor popup missing: {anc!r}"
_ = read_until(None, 0.12)
os.write(master, b"\x15")
_ = read_until(None, 0.12)

# 3. Ctrl+X chord banner + Shift+R triggers `/reload`!
os.write(master, b"\x18") # Ctrl+X
ch = read_until("CHORD", 4.0)
assert "CHORD" in ch, f"Ctrl+X chord banner missing: {ch!r}"
_ = read_until(None, 0.12)
os.write(master, b"R") # Shift+R -> reload_config!
rel = read_until("Reloaded config", 4.0)
assert "Reloaded config" in rel, f"Ctrl+X Shift+R did not reload: {rel!r}"
_ = read_until(None, 0.12)

# 4. Ctrl+O cycles detail view, Shift+Tab cycles reasoning effort
os.write(master, b"\x0f") # Ctrl+O
det = read_until("Detail view:", 4.0)
assert "Detail view:" in det, f"Ctrl+O did not toggle detail view: {det!r}"
_ = read_until(None, 0.12)
os.write(master, b"\x1b[Z") # Shift+Tab (BackTab)
eff = read_until("Reasoning effort:", 4.0)
assert "Reasoning effort:" in eff, f"Shift+Tab did not cycle effort: {eff!r}"
_ = read_until(None, 0.12)

# 5. Draft preservation when submitting unconfigured
os.write(master, b"keep my draft\r")
pres = read_until("draft preserved", 4.0)
assert "draft preserved" in pres, f"draft was not preserved: {pres!r}"
_ = read_until(None, 0.15)

# Clear draft (Ctrl+U) and run /hotkeys then /quit (drain master continuously so Darwin's 1 KiB PTY never backpressures!)
os.write(master, b"\x15/hotkeys\r")
hk = read_until("Ghostty Chord Bindings", 4.0)
assert "Ghostty Chord Bindings" in hk, f"/hotkeys failed: {hk!r}"
_ = read_until(None, 0.25)

os.write(master, b"/quit\r")
rc, _ = wait_exit_draining(6.0)
attrs = termios.tcgetattr(master)
os.close(master)
assert rc == 0, f"expected rc 0, got {rc}"
assert (attrs[3] & termios.ICANON) != 0 and (attrs[3] & termios.ECHO) != 0
print("PTY_V04_OK")
"##;
    let out = Command::new("python3")
        .args(["-c", py_script, bin])
        .arg(tmp.path())
        .arg(&empty_xdg)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "v0.4 PTY test failed!\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("PTY_V04_OK"));
}
