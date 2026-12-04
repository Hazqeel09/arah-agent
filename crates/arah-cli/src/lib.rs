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
use arah_remote::RemoteClient;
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
    /// Configure BYOS subscription (Antigravity/Codex/Kimi/Claude), OpenRouter PKCE, or API key.
    Login,
    /// Run the official MCP 2025-03-26 JSON-RPC 2.0 stdio server (for Antigravity, Claude, Codex, Kimi).
    Mcp,
    /// Install `arah-agent mcp` + Arah paradigm SKILL.md into Antigravity, Claude Code, Codex, or Kimi.
    SetupMcp {
        /// Target harness: `antigravity`, `claude`, `codex`, or `kimi`.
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
    /// Execute a single registered tool directly (useful for scripts and remote automation).
    Tool {
        name: String,
        #[arg(long, default_value = "{}")]
        args: String,
    },
    /// Start the private-by-default E2EE v2 remote daemon + Web/Mobile console.
    Daemon {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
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
                    "Note: using built-in mock provider; run 'arah-agent login' to connect Antigravity/Codex/Kimi subscriptions or OpenRouter/DeepSeek/OpenAI/Anthropic/Gemini/Ollama."
                );
            }
            let expanded = app.expand_prompt_mentions(&prompt).await;
            let out = app.run_prompt(&expanded, goal.as_deref(), None).await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            app.shutdown().await?;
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
        Commands::Daemon { host, port } => {
            let mut opts = load_opts;
            if let Some(h) = host {
                opts.cli_overrides.push(format!("remote.host={h}"));
            }
            if let Some(p) = port {
                opts.cli_overrides.push(format!("remote.port={p}"));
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
                    "pairing_token": token,
                    "protocol": "arah-e2ee-v2",
                }))?
            );
            tokio::signal::ctrl_c().await?;
            daemon.stop().await;
            app.shutdown().await?;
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
    let cmds = "chat login mcp setup-mcp set-profile inspect doctor completions run tool daemon connect plugin fleet tape tui-demo +show-config +validate-config +explain-config +list-keybinds +list-actions +list-themes";
    let bins = "arah-agent arah-agent-bare arah-agent-arah arah-agent-demotic arah-agent-science";
    match shell.trim().to_ascii_lowercase().as_str() {
        "bash" => {
            println!(
                "_arah_agent_completions() {{\n\
                 \x20 local cur=\"${{COMP_WORDS[COMP_CWORD]}}\"\n\
                 \x20 if [[ $COMP_CWORD -eq 1 ]]; then\n\
                 \x20   COMPREPLY=( $(compgen -W \"{cmds}\" -- \"$cur\") )\n\
                 \x20 else\n\
                 \x20   COMPREPLY=( $(compgen -W \"--profile --workspace --config --set --resume --global --help --version\" -- \"$cur\") )\n\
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
                 \x20   'login:Configure BYOS subscription, OAuth PKCE, or API key'\n\
                 \x20   'mcp:Run official MCP 2025-03-26 JSON-RPC stdio server'\n\
                 \x20   'setup-mcp:Install arah-agent MCP bridge into Antigravity, Claude, Codex, or Kimi'\n\
                 \x20   'set-profile:Persist default profile'\n\
                 \x20   'inspect:Inspect plugins, chains, tools, and venvs'\n\
                 \x20   'doctor:Run full environment diagnostics'\n\
                 \x20   'completions:Generate shell completions'\n\
                 \x20   'run:Execute a single prompt turn'\n\
                 \x20   'tool:Invoke a registered tool directly'\n\
                 \x20   'daemon:Start E2EE v2 remote daemon'\n\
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
            }
        }
        other => anyhow::bail!("unsupported shell '{other}' (expected bash, zsh, or fish)"),
    }
    Ok(())
}
