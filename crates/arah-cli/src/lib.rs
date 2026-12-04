//! `arah-cli`: Shared CLI parser, Ghostty `+action` handlers, interactive session, and multi-binary launcher.

pub mod app;
pub mod auth;
pub mod chat;
pub mod mcp;

use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;

use arah_config::{LoadOptions, explain_config, load_config, show_config};
use arah_kernel::{PluginLanguage, scaffold_plugin};
use arah_remote::{RemoteClient, resolve_default_unix_socket_path, unix_socket_staging_fits};
use arah_tape::{OrderedValue, ProofCarryingBundle, TapeGraphIR, TermDocument, verify_tape_graph};
use arah_tui::{KNOWN_ACTIONS, KeybindRouter, NonBlockingRenderer, ResolvedTheme};

pub use app::ArahAgentApp;
pub use chat::{
    build_live_provider, run_interactive_chat, run_interactive_tui, run_login_wizard,
    run_standalone_login_tui, run_standalone_login_tui_in, set_user_default_profile,
};

#[derive(Debug, Parser)]
#[command(
    name = "arah-agent",
    version,
    about = "Taped, verification-first, spatiotemporal microkernel agent harness specialized for Arah, Demotic, and remote compute fleets."
)]
pub struct Cli {
    /// Profile name: core (bare), arah, demotic, or arah-demotic (science).
    #[arg(long, global = true)]
    pub profile: Option<String>,

    /// Workspace directory (defaults to current working directory).
    #[arg(long, global = true)]
    pub workspace: Option<PathBuf>,

    /// Additional TOML config file(s) to deep-merge.
    #[arg(long = "config", global = true)]
    pub config_paths: Vec<PathBuf>,

    /// Inline Ghostty-style overrides (`section.key=value`).
    #[arg(long = "set", global = true)]
    pub cli_overrides: Vec<String>,

    /// Resume an existing workspace session by ID (created in `.arah-agent/sessions/`).
    #[arg(long, global = true)]
    pub resume: Option<String>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start an interactive agent terminal session (default when no subcommand is passed).
    Chat,
    /// Configure BYOS subscription (Antigravity/Codex/Kimi/Claude/OpenCode), OpenRouter PKCE, or API key.
    Login,
    /// Run the official MCP 2025-03-26 JSON-RPC 2.0 stdio server (for Antigravity, Claude, Codex, Kimi, OpenCode).
    Mcp,
    /// Install `arah-agent mcp` + Arah paradigm SKILL.md into Antigravity, Claude Code, Codex, Kimi, or OpenCode.
    SetupMcp {
        /// Target harness: `antigravity`, `claude`, `codex`, `kimi`, or `opencode`.
        target: String,
        /// Install into user-global config (`~/.gemini/config/mcp_config.json`, etc.) instead of workspace.
        #[arg(long)]
        global: bool,
    },
    /// Persist default profile (core | arah | demotic | arah-demotic) in ~/.config/arah-agent/config.toml.
    SetProfile { name: String },
    /// Inspect loaded plugins, declared chains, active fibers, services, and tools (JSON).
    Inspect,
    /// Run a full environment health check (config, provider credentials, venvs, Lean 4, SQLite WAL, Watchdog).
    Doctor,
    /// Print shell completion script (`bash`, `zsh`, or `fish`).
    Completions { shell: String },
    /// Run a single prompt turn through the AgentLoop.
    Run {
        #[arg(short = 'p', long)]
        prompt: String,
        #[arg(long)]
        goal: Option<String>,
    },
    /// Run or inspect a stigmergic proof-carrying multi-agent swarm.
    Swarm {
        /// Goal prompt (starts a swarm turn) or subcommand (`status`, `board`, `stop`).
        args: Vec<String>,
        /// Maximum concurrent workers (1..=6, default 4).
        #[arg(long, default_value_t = 4)]
        workers: usize,
        /// Use isolated git worktrees (default true; pass --worktrees false or --no-worktrees for lease-only shared workspace).
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        worktrees: bool,
        /// Disable git worktree isolation and use lease-only shared workspace mode.
        #[arg(
            long = "no-worktrees",
            default_value_t = false,
            conflicts_with = "worktrees"
        )]
        no_worktrees: bool,
        /// Optional total cost cap in USD.
        #[arg(long)]
        budget_usd: Option<f64>,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Execute a single registered tool directly (useful for scripts and remote automation).
    Tool {
        name: String,
        #[arg(long, default_value = "{}")]
        args: String,
    },
    /// Start the private-by-default E2EE v2 remote daemon + local 0o600 Unix socket + Web/Mobile console.
    Daemon {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        /// Owner-only 0o600 local Unix-socket path for agent-to-agent RPC (auto-resolved by default; pass 'none' or 'off' to disable).
        #[arg(long)]
        unix_socket: Option<PathBuf>,
    },
    /// Herdr-style multi-harness agent orchestration over the daemon's local 0o600 Unix socket.
    Agent {
        /// Daemon Unix socket path (defaults to '$ARAH_SOCKET_PATH', config remote.unix_socket, or auto-resolved workspace socket).
        #[arg(long, alias = "unix-socket")]
        socket: Option<PathBuf>,
        #[command(subcommand)]
        action: AgentCommands,
    },
    /// Connect to a remote arah-agent daemon over authenticated E2EE v2 WebSocket.
    Connect {
        #[arg(long)]
        url: String,
        #[arg(long)]
        token: String,
        #[arg(long, default_value = "status")]
        method: String,
        #[arg(long, default_value = "{}")]
        params: String,
    },
    /// Manage or scaffold built-in & third-party plugins.
    Plugin {
        #[command(subcommand)]
        action: PluginCommands,
    },
    /// List configured multi-harness fleet agents & SQLite WAL DAG tasks.
    Fleet,
    /// Structural TapeGraphIR verification & TermDocument export.
    Tape {
        #[command(subcommand)]
        action: TapeCommands,
    },
    /// Render a single zero-block DEC 2026 TUI diagnostic frame.
    TuiDemo,
}

#[derive(Debug, Subcommand)]
pub enum AgentCommands {
    /// List all managed multi-harness agents and their lifecycle states (working|blocked|done|idle).
    List {
        #[arg(long)]
        dag_node: Option<String>,
    },
    /// Start a managed agent session (claude, codex, antigravity, kimi, pi, opencode, arah-agent).
    Start {
        name: String,
        #[arg(long, default_value = "arah-agent")]
        kind: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        dag_node: Option<String>,
        /// Optional command argv to spawn inside the managed supervisor (`--cmd sh -c ...`).
        #[arg(long, num_args = 1..)]
        cmd: Vec<String>,
    },
    /// Send a prompt to a managed agent with pre-flight blocked guard and optional 2-phase --wait.
    Prompt {
        target: String,
        text: String,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 30000)]
        timeout_ms: u64,
    },
    /// Wait without polling until a managed agent reaches a target state (idle,done,blocked).
    Wait {
        target: String,
        #[arg(long, default_value = "idle,done,blocked")]
        until: String,
        #[arg(long, default_value_t = 30000)]
        timeout_ms: u64,
    },
    /// Read recent output lines from a managed agent without clearing its Done status.
    Read {
        target: String,
        #[arg(long, default_value_t = 80)]
        lines: usize,
    },
    /// Explain which TOML detection rule or hook determined the agent's current lifecycle state.
    Explain { target: String },
    /// Mark a Done agent as seen (transitions Done -> Idle).
    MarkSeen { target: String },
    /// Report authoritative hook lifecycle state (`working|blocked|idle|done`) from local hook scripts.
    ReportState {
        target: String,
        #[arg(long)]
        seq: u64,
        #[arg(long)]
        state: String,
        #[arg(long)]
        session_ref: Option<String>,
    },
    /// Hot-reload custom TOML detection manifests from `~/.config/arah-agent/agent-detection/`.
    ReloadManifests,
    /// Stop a managed agent cleanly.
    Stop { target: String },
}

#[derive(Debug, Subcommand)]
pub enum PluginCommands {
    /// List loaded plugins for the active profile.
    List,
    /// Scaffold a ready-to-run external JSON-RPC plugin (python | ts | rust).
    Init {
        id: String,
        #[arg(long, default_value = "python")]
        lang: String,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum TapeCommands {
    /// Structurally verify a TapeGraphIR JSON file.
    Verify { path: PathBuf },
    /// Structurally verify and execute a TapeGraphIR JSON file through `TapeExecutor`.
    Execute {
        path: PathBuf,
        #[arg(long)]
        lean_file: Option<PathBuf>,
        #[arg(long)]
        theorem_name: Option<String>,
    },
    /// Compress a JSON document into an arah-tape-term-v1 Ordered-JSON TermDocument.
    ExportTerm { path: PathBuf },
    /// Cryptographically verify an arah-pce-v1 ProofCarryingBundle offline (100% pure Rust).
    VerifyBundle { path: PathBuf },
}

/// Entrypoint invoked by all 5 native binaries (`arah-agent`, `arah-agent-bare`,
/// `arah-agent-arah`, `arah-agent-demotic`, `arah-agent-science`).
pub async fn run_cli_with_default_profile(default_profile: Option<&str>) -> Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();

    // Ghostty-style `+action` CLI utilities
    if let Some(pos) = raw_args.iter().position(|a| {
        matches!(
            a.as_str(),
            "+show-config"
                | "+validate-config"
                | "+explain-config"
                | "+list-keybinds"
                | "+list-actions"
                | "+list-themes"
        )
    }) {
        let action = raw_args[pos].clone();
        let mut filtered = Vec::with_capacity(raw_args.len() - 1);
        for (i, a) in raw_args.iter().enumerate() {
            if i != pos {
                filtered.push(a.clone());
            }
        }
        let cli = Cli::try_parse_from(&filtered)?;
        let ws = cli
            .workspace
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let opts = LoadOptions {
            profile: cli
                .profile
                .clone()
                .or_else(|| default_profile.map(ToString::to_string)),
            workspace: Some(ws),
            config_paths: cli.config_paths.clone(),
            cli_overrides: cli.cli_overrides.clone(),
            condition_state: None,
            include_user_global: true,
        };
        let loaded = load_config(&opts);
        match action.as_str() {
            "+show-config" => {
                println!("{}", show_config(&loaded.config, false));
                return Ok(());
            }
            "+validate-config" => {
                if loaded.diagnostics.is_empty() {
                    println!(
                        "OK: configuration for profile '{}' is valid.",
                        loaded.config.profile.name
                    );
                } else {
                    for d in &loaded.diagnostics {
                        println!("{}", d.format_line());
                    }
                }
                if !loaded.ok() {
                    std::process::exit(2);
                }
                return Ok(());
            }
            "+explain-config" => {
                println!(
                    "{}",
                    explain_config(&loaded.config, &loaded.provenance, None)
                );
                return Ok(());
            }
            "+list-keybinds" => {
                let mut router = KeybindRouter::with_defaults(&loaded.config.tui.leader_key);
                for (chord, act) in &loaded.config.tui.keybinds {
                    router.bind(chord, act);
                }
                for (chord, act) in router.list_bindings() {
                    let mut prefix = String::new();
                    if act.all {
                        prefix.push_str("all:");
                    }
                    if act.global {
                        prefix.push_str("global:");
                    }
                    if act.performable {
                        prefix.push_str("performable:");
                    }
                    if act.unconsumed {
                        prefix.push_str("unconsumed:");
                    }
                    println!("{chord:<18} = {prefix}{}", act.action);
                }
                return Ok(());
            }
            "+list-actions" => {
                for (name, doc) in KNOWN_ACTIONS {
                    println!("{name:<22} {doc}");
                }
                return Ok(());
            }
            "+list-themes" => {
                for th in ResolvedTheme::builtin_themes() {
                    let active = if th.name == loaded.config.tui.theme {
                        " (active)"
                    } else {
                        ""
                    };
                    println!("{:<18} [{}]{active}", th.name, th.mode);
                }
                return Ok(());
            }
            _ => {}
        }
    }

    let cli = Cli::parse();
    let ws = cli
        .workspace
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let profile = cli
        .profile
        .clone()
        .or_else(|| default_profile.map(ToString::to_string));

    let load_opts = LoadOptions {
        profile,
        workspace: Some(ws.clone()),
        config_paths: cli.config_paths.clone(),
        cli_overrides: cli.cli_overrides.clone(),
        condition_state: None,
        include_user_global: true,
    };

    let command = match cli.command {
        Some(cmd) => cmd,
        None => {
            if io::stdin().is_terminal() {
                Commands::Chat
            } else {
                Commands::Inspect
            }
        }
    };

    match command {
        Commands::Chat => {
            let app = Arc::new(
                ArahAgentApp::boot_with_session(&ws, load_opts, cli.resume.as_deref()).await?,
            );
            if io::stdin().is_terminal() && io::stdout().is_terminal() {
                run_interactive_tui(Arc::clone(&app)).await?;
            } else {
                let stdin = io::stdin();
                let mut reader = stdin.lock();
                let mut stdout = io::stdout();
                run_interactive_chat(Arc::clone(&app), &mut reader, &mut stdout).await?;
            }
            app.shutdown().await?;
        }
        Commands::Login => {
            if io::stdin().is_terminal() && io::stdout().is_terminal() {
                let loaded = load_config(&load_opts);
                run_standalone_login_tui_in(
                    &loaded.config.provider,
                    &loaded.config.tui.theme,
                    &loaded.config.profile.name,
                    &ws,
                )
                .await?;
            } else {
                let stdin = io::stdin();
                let mut reader = stdin.lock();
                let mut stdout = io::stdout();
                let _ = run_login_wizard(&mut reader, &mut stdout)?;
            }
        }
        Commands::Mcp => {
            let app = Arc::new(
                ArahAgentApp::boot_with_session(&ws, load_opts, cli.resume.as_deref()).await?,
            );
            mcp::run_mcp_stdio_server(Arc::clone(&app)).await?;
            app.shutdown().await?;
        }
        Commands::SetupMcp { target, global } => {
            let loaded = load_config(&load_opts);
            let out = mcp::install_mcp_bridge(&target, &ws, &loaded.config.profile.name, global)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "target": out.target,
                    "config_path": out.config_path.display().to_string(),
                    "skill_path": out.skill_path.map(|p| p.display().to_string()),
                    "next_step": out.next_step,
                }))?
            );
        }
        Commands::SetProfile { name } => {
            let (norm, path) = set_user_default_profile(&name)?;
            println!("Default profile set to '{norm}' in {}", path.display());
        }
        Commands::Inspect => {
            let app =
                ArahAgentApp::boot_with_session(&ws, load_opts, cli.resume.as_deref()).await?;
            let payload = app.inspect_summary().await;
            println!("{}", serde_json::to_string_pretty(&payload)?);
            app.shutdown().await?;
        }
        Commands::Doctor => {
            let app =
                ArahAgentApp::boot_with_session(&ws, load_opts, cli.resume.as_deref()).await?;
            let report = app.doctor_report().await;
            println!("{}", serde_json::to_string_pretty(&report)?);
            let ok = report.get("ok").and_then(serde_json::Value::as_bool) == Some(true);
            app.shutdown().await?;
            if !ok {
                std::process::exit(1);
            }
        }
        Commands::Completions { shell } => {
            print_shell_completions(&shell)?;
        }
        Commands::Run { prompt, goal } => {
            let app =
                ArahAgentApp::boot_with_session(&ws, load_opts, cli.resume.as_deref()).await?;
            if app.config.provider.name == "mock" {
                eprintln!(
                    "Note: using built-in mock provider; run 'arah-agent login' to connect Antigravity/Codex/Kimi/OpenCode subscriptions or OpenRouter/DeepSeek/OpenAI/Anthropic/Gemini/Ollama."
                );
            }
            let expanded = app.expand_prompt_mentions(&prompt).await;
            let out = app.run_prompt(&expanded, goal.as_deref(), None).await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            app.shutdown().await?;
        }
        Commands::Swarm {
            args,
            workers,
            worktrees,
            no_worktrees,
            budget_usd,
            json: json_out,
        } => {
            let app =
                ArahAgentApp::boot_with_session(&ws, load_opts, cli.resume.as_deref()).await?;
            let first = args.first().map(|s| s.trim().to_ascii_lowercase());
            let use_worktrees = worktrees && !no_worktrees;

            if args.is_empty() || (args.len() == 1 && first.as_deref() == Some("status")) {
                let snap = app.swarm.status(None).await?;
                if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&app.swarm_status_json(snap.as_ref()))?
                    );
                } else if let Some(s) = snap {
                    println!("Swarm: {} ({})", s.manifest.swarm_id, s.manifest.status);
                    println!("Goal: {}", s.manifest.goal);
                    let budget_label = if s.max_cost_usd > 0.0 {
                        format!("${:.4} / ${:.4}", s.spent_cost_usd, s.max_cost_usd)
                    } else {
                        format!("${:.4} / unlimited", s.spent_cost_usd)
                    };
                    println!(
                        "Workers: {} total ({} active, {} pending verification) | Budget: {budget_label}",
                        s.manifest.workers.len(),
                        s.active_worker_count,
                        s.pending_unverified_count
                    );
                    for w in s.manifest.workers.values() {
                        let files = w
                            .receipt
                            .as_ref()
                            .map(|r| r.files_changed.len())
                            .unwrap_or(0);
                        println!(
                            "  - {} ({}) status={} verified={} files={files}",
                            w.name,
                            w.role.as_str(),
                            w.status.as_str(),
                            w.verified
                        );
                    }
                } else {
                    println!(
                        "No active swarm in workspace. Start one with: arah-agent swarm \"<goal>\""
                    );
                }
                app.shutdown().await?;
            } else if first.as_deref() == Some("board") && args.len() <= 2 {
                let limit = args
                    .get(1)
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(100)
                    .clamp(1, 500);
                if let Some(sid) = app.swarm.active_swarm_id() {
                    let entries = app.swarm.read_board(Some(&sid), None, Some(limit)).await?;
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "swarm_id": sid,
                                "entries": entries,
                            }))?
                        );
                    } else if entries.is_empty() {
                        println!("Swarm board '{sid}' is empty.");
                    } else {
                        println!("Swarm board '{sid}' ({} entries):", entries.len());
                        for e in &entries {
                            let mentions = if e.mentions.is_empty() {
                                String::new()
                            } else {
                                format!(" [@{}]", e.mentions.join(", @"))
                            };
                            println!(
                                "  #{} [{}] {}{}: {}",
                                e.seq,
                                e.kind.as_str(),
                                e.author,
                                mentions,
                                e.body
                            );
                        }
                    }
                } else if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "swarm_id": serde_json::Value::Null,
                            "entries": [],
                        }))?
                    );
                } else {
                    println!("No active swarm board in workspace.");
                }
                app.shutdown().await?;
            } else if first.as_deref() == Some("stop") && args.len() <= 2 {
                let cleanup = args
                    .get(1)
                    .is_some_and(|s| s.eq_ignore_ascii_case("cleanup"));
                let snap = app.swarm.stop_swarm(None, true, cleanup).await?;
                if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&app.swarm_status_json(Some(&snap)))?
                    );
                } else {
                    println!(
                        "Stopped swarm '{}' (status={}, workers={}).",
                        snap.manifest.swarm_id,
                        snap.manifest.status,
                        snap.manifest.workers.len()
                    );
                }
                app.shutdown().await?;
            } else {
                let goal_text = args.join(" ").trim().to_string();
                if goal_text.is_empty() {
                    app.shutdown().await?;
                    anyhow::bail!(
                        "swarm requires a goal prompt or subcommand (status | board | stop)"
                    );
                }
                if app.config.provider.name == "mock" {
                    eprintln!(
                        "Note: using built-in mock provider; run 'arah-agent login' to connect Antigravity/Codex/Kimi/OpenCode subscriptions or OpenRouter/DeepSeek/OpenAI/Anthropic/Gemini/Ollama."
                    );
                }
                let manifest = app
                    .swarm
                    .init_swarm(&goal_text, use_worktrees, Some(workers), budget_usd, None)
                    .await?;
                let expanded_goal = app.expand_prompt_mentions(&goal_text).await;
                let isolation_desc = if manifest.use_worktrees && manifest.base_snapshot.is_some() {
                    "isolated git worktrees"
                } else {
                    "shared workspace with SQLite file leases"
                };
                let budget_desc = if manifest.max_cost_usd > 0.0 {
                    format!("${:.4}", manifest.max_cost_usd)
                } else {
                    "unlimited".to_string()
                };
                let coordinator_prompt = format!(
                    "You are the Coordinator for stigmergic proof-carrying swarm '{}' (isolation: {isolation_desc}, max_workers: {}, budget: {budget_desc}).\n\
                    Execute this goal using the `swarm` tool with strict author/verifier separation:\n\
                    1. Decompose the goal into cleanly scoped, non-overlapping subtasks and file leases.\n\
                    2. Spawn parallel `author` workers (and read-only `explorer` workers if needed) via `swarm` action `spawn` against swarm '{}'.\n\
                    3. Wait for workers with `swarm` action `wait` and inspect their diffs via `swarm` action `diff`.\n\
                    4. Spawn independent read-only `verifier` worker(s) (`role=\"verifier\"`, `target_worker=\"<author>\"`) to audit each author's worktree, run tests/checks, and record adversarial verification receipts via `swarm` action `verify`.\n\
                    5. Merge ONLY independently verified artifacts via `swarm` action `merge`, verify the integrated workspace, and report concise verified receipts and paths.\n\n\
                    Goal:\n{expanded_goal}",
                    manifest.swarm_id, manifest.max_workers, manifest.swarm_id
                );
                let outcome = app
                    .run_prompt(&coordinator_prompt, Some(&goal_text), None)
                    .await?;
                let final_snap = app.swarm.status(Some(&manifest.swarm_id)).await?;
                if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "swarm": app.swarm_status_json(final_snap.as_ref()),
                            "outcome": outcome,
                        }))?
                    );
                } else {
                    if !outcome.final_response.trim().is_empty() {
                        println!("{}", outcome.final_response);
                    }
                    if let Some(s) = final_snap {
                        let verified_cnt =
                            s.manifest.workers.values().filter(|w| w.verified).count();
                        println!(
                            "\n[swarm {} | status={} | verified={}/{} | cost=${:.4}]",
                            s.manifest.swarm_id,
                            s.manifest.status,
                            verified_cnt,
                            s.manifest.workers.len(),
                            s.spent_cost_usd
                        );
                    }
                }
                app.shutdown().await?;
            }
        }
        Commands::Tool { name, args } => {
            let app = ArahAgentApp::boot(&ws, load_opts).await?;
            let parsed_args: serde_json::Value =
                serde_json::from_str(&args).context("invalid JSON for --args")?;
            let out = app.call_tool(&name, parsed_args).await;
            println!("{}", serde_json::to_string_pretty(&out)?);
            app.shutdown().await?;
            if !out.ok {
                std::process::exit(1);
            }
        }
        Commands::Daemon {
            host,
            port,
            unix_socket,
        } => {
            let mut opts = load_opts;
            if let Some(h) = host {
                opts.cli_overrides.push(format!("remote.host={h}"));
            }
            if let Some(p) = port {
                opts.cli_overrides.push(format!("remote.port={p}"));
            }
            if let Some(sock_path) = unix_socket {
                opts.cli_overrides
                    .push(format!("remote.unix_socket={}", sock_path.display()));
            }
            let app = Arc::new(ArahAgentApp::boot(&ws, opts).await?);
            let daemon = app.start_remote_daemon().await?;
            let token = daemon.state.issue_pairing_token(None).await;
            let console_url = format!("{}/#pair={token}", daemon.http_url());
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "status": "listening",
                    "profile": app.config.profile.name,
                    "http_url": daemon.http_url(),
                    "console_url": console_url,
                    "ws_url": daemon.ws_url(),
                    "unix_socket": daemon.unix_socket_path().map(|p| p.display().to_string()),
                    "pairing_token": token,
                    "protocol": "arah-e2ee-v2",
                }))?
            );
            tokio::signal::ctrl_c().await?;
            daemon.stop().await;
            app.shutdown().await?;
        }
        Commands::Agent { socket, action } => {
            let sock = if let Some(p) = socket {
                p
            } else if let Some(env_p) = std::env::var_os("ARAH_SOCKET_PATH")
                .filter(|v| !v.to_string_lossy().trim().is_empty())
            {
                PathBuf::from(env_p)
            } else {
                let canon_ws = std::fs::canonicalize(&ws).unwrap_or_else(|_| ws.clone());
                let loaded = load_config(&load_opts);
                let cfg_sock = loaded.config.remote.unix_socket.trim();
                if cfg_sock.eq_ignore_ascii_case("none") || cfg_sock.eq_ignore_ascii_case("off") {
                    anyhow::bail!(
                        "remote.unix_socket is disabled ('{cfg_sock}'); pass --socket <path> or re-enable remote.unix_socket"
                    );
                }
                if cfg_sock.is_empty() {
                    resolve_default_unix_socket_path(&canon_ws)
                } else {
                    let explicit_path = PathBuf::from(cfg_sock);
                    let default_candidate = canon_ws.join(".arah-agent").join("arah.sock");
                    if !unix_socket_staging_fits(&explicit_path)
                        && explicit_path == default_candidate
                    {
                        resolve_default_unix_socket_path(&canon_ws)
                    } else {
                        explicit_path
                    }
                }
            };
            let (method, params) = match action {
                AgentCommands::List { dag_node } => {
                    let mut p = json!({});
                    if let Some(dn) = dag_node {
                        p["dag_node_id"] = json!(dn);
                    }
                    ("agent.list", p)
                }
                AgentCommands::Start {
                    name,
                    kind,
                    cwd,
                    dag_node,
                    cmd,
                } => {
                    let mut p = json!({
                        "name": name,
                        "kind": kind,
                        "cwd": cwd.unwrap_or_else(|| ws.clone()).display().to_string(),
                        "dag_node_id": dag_node,
                    });
                    if !cmd.is_empty() {
                        p["custom_cmd"] = json!(cmd);
                    }
                    ("agent.start", p)
                }
                AgentCommands::Prompt {
                    target,
                    text,
                    wait,
                    timeout_ms,
                } => (
                    "agent.prompt",
                    json!({
                        "target": target,
                        "text": text,
                        "wait": wait,
                        "timeout_ms": timeout_ms,
                    }),
                ),
                AgentCommands::Wait {
                    target,
                    until,
                    timeout_ms,
                } => {
                    let states: Vec<String> = until
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    (
                        "agent.wait",
                        json!({
                            "target": target,
                            "until_states": states,
                            "until": states,
                            "timeout_ms": timeout_ms,
                        }),
                    )
                }
                AgentCommands::Read { target, lines } => {
                    ("agent.read", json!({ "target": target, "lines": lines }))
                }
                AgentCommands::Explain { target } => ("agent.explain", json!({ "target": target })),
                AgentCommands::MarkSeen { target } => {
                    ("agent.mark_seen", json!({ "target": target }))
                }
                AgentCommands::ReportState {
                    target,
                    seq,
                    state,
                    session_ref,
                } => (
                    "agent.report_state",
                    json!({
                        "target": target,
                        "seq": seq,
                        "state": state,
                        "session_ref": session_ref,
                    }),
                ),
                AgentCommands::ReloadManifests => ("agent.reload_manifests", json!({})),
                AgentCommands::Stop { target } => ("agent.stop", json!({ "target": target })),
            };
            let resp = call_local_unix_rpc(&sock, method, params).await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
            if resp.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
                std::process::exit(1);
            }
        }
        Commands::Connect {
            url,
            token,
            method,
            params,
        } => {
            let parsed_params: serde_json::Value =
                serde_json::from_str(&params).context("invalid JSON for --params")?;
            let mut client = RemoteClient::connect(&url, &token).await?;
            let resp = client.rpc(&method, parsed_params).await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
            client.close().await;
        }
        Commands::Plugin { action } => match action {
            PluginCommands::List => {
                let app = ArahAgentApp::boot(&ws, load_opts).await?;
                let report = app.inspect().await;
                println!("{}", serde_json::to_string_pretty(&report.loaded_plugins)?);
                app.shutdown().await?;
            }
            PluginCommands::Init { id, lang, dir } => {
                let target_dir = dir.unwrap_or_else(|| ws.join(".arah-agent").join("plugins"));
                let plang = PluginLanguage::parse(&lang)?;
                let created = scaffold_plugin(&target_dir, &id, plang)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "created": created.display().to_string(),
                        "id": id,
                        "language": lang,
                    }))?
                );
            }
        },
        Commands::Fleet => {
            let app = ArahAgentApp::boot(&ws, load_opts).await?;
            let tasks = app.services.dag.list_tasks(None)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "agents": app.fleet.list(),
                    "tasks": tasks,
                }))?
            );
            app.shutdown().await?;
        }
        Commands::Tape { action } => match action {
            TapeCommands::Verify { path } => {
                let raw = std::fs::read_to_string(&path)?;
                let ir: TapeGraphIR = serde_json::from_str(&raw)?;
                let receipt = verify_tape_graph(&ir);
                println!("{}", serde_json::to_string_pretty(&receipt)?);
                if !receipt.passed {
                    std::process::exit(2);
                }
            }
            TapeCommands::Execute {
                path,
                lean_file,
                theorem_name,
            } => {
                let app =
                    ArahAgentApp::boot_with_session(&ws, load_opts, cli.resume.as_deref()).await?;
                let raw = std::fs::read_to_string(&path)?;
                let graph: serde_json::Value = serde_json::from_str(&raw)?;
                let mut call_args = json!({ "graph": graph });
                if let (Some(lf), Some(thm)) = (lean_file, theorem_name) {
                    call_args["lean_source"] = json!(std::fs::read_to_string(&lf)?);
                    call_args["theorem_name"] = json!(thm);
                }
                let out = app.call_tool("tape_execute_graph", call_args).await;
                println!("{}", serde_json::to_string_pretty(&out)?);
                app.shutdown().await?;
                if !out.ok {
                    std::process::exit(2);
                }
            }
            TapeCommands::ExportTerm { path } => {
                let raw = std::fs::read_to_string(&path)?;
                let val = OrderedValue::parse_ordered_json(&raw)?;
                let mut doc = TermDocument::new(val);
                doc.compress_shared_subterms();
                println!("{}", doc.to_ordered_json());
            }
            TapeCommands::VerifyBundle { path } => {
                let raw = std::fs::read_to_string(&path)?;
                let bundle: ProofCarryingBundle = serde_json::from_str(&raw)?;
                let report = bundle.verify_offline(None);
                println!("{}", serde_json::to_string_pretty(&report)?);
                if !report.valid {
                    std::process::exit(2);
                }
            }
        },
        Commands::TuiDemo => {
            tracing::debug!("rendering zero-block DEC 2026 demo frame");
            let mut renderer = NonBlockingRenderer::new("arah-agent");
            renderer.set_status("E2EE v2 Ready");
            renderer.push_line("Loaded native Rust spatiotemporal microkernel.");
            renderer.upsert_slot("slot_1", "verifier", "standing by");
            if let Some(frame) = renderer.render_if_dirty() {
                print!("{frame}");
            }
        }
    }

    Ok(())
}

fn print_shell_completions(shell: &str) -> Result<()> {
    let cmds = "chat login mcp setup-mcp set-profile inspect doctor completions run swarm tool daemon agent connect plugin fleet tape tui-demo +show-config +validate-config +explain-config +list-keybinds +list-actions +list-themes";
    let bins = "arah-agent arah-agent-bare arah-agent-arah arah-agent-demotic arah-agent-science";
    match shell.trim().to_ascii_lowercase().as_str() {
        "bash" => {
            println!(
                "_arah_agent_completions() {{\n\
                 \x20 local cur=\"${{COMP_WORDS[COMP_CWORD]}}\"\n\
                 \x20 if [[ $COMP_CWORD -eq 1 ]]; then\n\
                 \x20   COMPREPLY=( $(compgen -W \"{cmds}\" -- \"$cur\") )\n\
                 \x20 elif [[ \"${{COMP_WORDS[1]}}\" == \"setup-mcp\" && $COMP_CWORD -eq 2 ]]; then\n\
                 \x20   COMPREPLY=( $(compgen -W \"antigravity claude codex kimi opencode\" -- \"$cur\") )\n\
                 \x20 elif [[ \"${{COMP_WORDS[1]}}\" == \"swarm\" && $COMP_CWORD -eq 2 ]]; then\n\
                 \x20   COMPREPLY=( $(compgen -W \"status board stop\" -- \"$cur\") )\n\
                 \x20 elif [[ \"${{COMP_WORDS[1]}}\" == \"agent\" && $COMP_CWORD -eq 2 ]]; then\n\
                 \x20   COMPREPLY=( $(compgen -W \"list start prompt wait read explain mark-seen report-state reload-manifests stop\" -- \"$cur\") )\n\
                 \x20 else\n\
                 \x20   COMPREPLY=( $(compgen -W \"--profile --workspace --config --set --resume --global --socket --unix-socket --workers --worktrees --no-worktrees --budget-usd --json --help --version\" -- \"$cur\") )\n\
                 \x20 fi\n\
                 }}\n\
                 for _b in {bins}; do complete -F _arah_agent_completions \"$_b\"; done"
            );
        }
        "zsh" => {
            println!(
                "#compdef {bins}\n\
                 _arah_agent() {{\n\
                 \x20 local -a commands\n\
                 \x20 commands=(\n\
                 \x20   'chat:Start interactive terminal session'\n\
                 \x20   'login:Configure BYOS subscription (Antigravity/Codex/Kimi/Claude/OpenCode), OAuth PKCE, or API key'\n\
                 \x20   'mcp:Run official MCP 2025-03-26 JSON-RPC stdio server'\n\
                 \x20   'setup-mcp:Install arah-agent MCP bridge into Antigravity, Claude, Codex, Kimi, or OpenCode'\n\
                 \x20   'set-profile:Persist default profile'\n\
                 \x20   'inspect:Inspect plugins, chains, tools, and venvs'\n\
                 \x20   'doctor:Run full environment diagnostics'\n\
                 \x20   'completions:Generate shell completions'\n\
                 \x20   'run:Execute a single prompt turn'\n\
                 \x20   'swarm:Run or inspect a stigmergic proof-carrying multi-agent swarm (status|board|stop|<goal>)'\n\
                 \x20   'tool:Invoke a registered tool directly'\n\
                 \x20   'daemon:Start E2EE v2 remote daemon & local Unix socket'\n\
                 \x20   'agent:Manage multi-harness background agents (list|start|prompt|wait|read|explain|stop)'\n\
                 \x20   'connect:Connect to remote E2EE v2 daemon'\n\
                 \x20   'plugin:List or scaffold external plugins'\n\
                 \x20   'fleet:List fleet agents and SQLite DAG tasks'\n\
                 \x20   'tape:Verify, execute, or export TapeGraphIR'\n\
                 \x20   'tui-demo:Render DEC 2026 TUI frame'\n\
                 \x20 )\n\
                 \x20 _describe 'command' commands\n\
                 }}\n\
                 compdef _arah_agent {bins}"
            );
        }
        "fish" => {
            for b in bins.split_whitespace() {
                for c in cmds.split_whitespace() {
                    println!("complete -c {b} -f -n '__fish_use_subcommand' -a '{c}'");
                }
                for target in ["antigravity", "claude", "codex", "kimi", "opencode"] {
                    println!(
                        "complete -c {b} -f -n '__fish_seen_subcommand_from setup-mcp' -a '{target}'"
                    );
                }
                for sub in ["status", "board", "stop"] {
                    println!(
                        "complete -c {b} -f -n '__fish_seen_subcommand_from swarm' -a '{sub}'"
                    );
                }
            }
        }
        other => anyhow::bail!("unsupported shell '{other}' (expected bash, zsh, or fish)"),
    }
    Ok(())
}

#[cfg(unix)]
async fn call_local_unix_rpc(
    socket_path: &std::path::Path,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let stream = UnixStream::connect(socket_path).await.with_context(|| {
        format!(
            "failed to connect to arah-agent daemon socket at {} (start `arah-agent daemon` first)",
            socket_path.display()
        )
    })?;
    let (rd, mut wr) = stream.into_split();
    let req = json!({
        "id": "cli_1",
        "method": method,
        "params": params,
    });
    let mut line = serde_json::to_string(&req)?;
    line.push('\n');
    wr.write_all(line.as_bytes()).await?;
    wr.shutdown().await?;

    let mut reader = BufReader::new(rd);
    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line).await?;
    if n == 0 {
        anyhow::bail!("daemon closed Unix socket without a response");
    }
    let val: serde_json::Value = serde_json::from_str(&resp_line)?;
    Ok(val)
}

#[cfg(not(unix))]
async fn call_local_unix_rpc(
    _socket_path: &std::path::Path,
    _method: &str,
    _params: serde_json::Value,
) -> Result<serde_json::Value> {
    anyhow::bail!(
        "local Unix-socket agent RPC requires a Unix host; use `arah-agent connect` over WebSocket instead"
    )
}
