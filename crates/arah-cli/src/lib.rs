//! `arah-cli`: Shared CLI parser, Ghostty `+action` handlers, interactive session, and multi-binary launcher.

pub mod app;
pub mod chat;

use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;

use arah_config::{LoadOptions, explain_config, load_config, show_config};
use arah_kernel::{PluginLanguage, scaffold_plugin};
use arah_remote::RemoteClient;
use arah_tape::{OrderedValue, TapeGraphIR, TermDocument, verify_tape_graph};
use arah_tui::NonBlockingRenderer;

pub use app::ArahAgentApp;
pub use chat::{
    build_live_provider, run_interactive_chat, run_login_wizard, set_user_default_profile,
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

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start an interactive agent terminal session (default when no subcommand is passed).
    Chat,
    /// Configure LLM provider & API key in ~/.config/arah-agent/.
    Login,
    /// Persist default profile (core | arah | demotic | arah-demotic) in ~/.config/arah-agent/config.toml.
    SetProfile { name: String },
    /// Inspect loaded plugins, declared chains, active fibers, services, and tools (JSON).
    Inspect,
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
    /// Compress a JSON document into an arah-tape-term-v1 Ordered-JSON TermDocument.
    ExportTerm { path: PathBuf },
}

/// Entrypoint invoked by all 5 native binaries (`arah-agent`, `arah-agent-bare`,
/// `arah-agent-arah`, `arah-agent-demotic`, `arah-agent-science`).
pub async fn run_cli_with_default_profile(default_profile: Option<&str>) -> Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();

    // Ghostty-style `+action` CLI utilities (`+show-config`, `+validate-config`, `+explain-config`)
    if let Some(pos) = raw_args.iter().position(|a| {
        matches!(
            a.as_str(),
            "+show-config" | "+validate-config" | "+explain-config"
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
            let app = Arc::new(ArahAgentApp::boot(&ws, load_opts).await?);
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut stdout = io::stdout();
            run_interactive_chat(Arc::clone(&app), &mut reader, &mut stdout).await?;
            app.shutdown().await?;
        }
        Commands::Login => {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut stdout = io::stdout();
            let _ = run_login_wizard(&mut reader, &mut stdout)?;
        }
        Commands::SetProfile { name } => {
            let (norm, path) = set_user_default_profile(&name)?;
            println!("Default profile set to '{norm}' in {}", path.display());
        }
        Commands::Inspect => {
            let app = ArahAgentApp::boot(&ws, load_opts).await?;
            let payload = app.inspect_summary().await;
            println!("{}", serde_json::to_string_pretty(&payload)?);
            app.shutdown().await?;
        }
        Commands::Run { prompt, goal } => {
            let app = ArahAgentApp::boot(&ws, load_opts).await?;
            if app.config.provider.name == "mock" {
                eprintln!(
                    "Note: using built-in mock provider; run 'arah-agent login' to connect DeepSeek/OpenAI/OpenRouter/Gemini/Ollama."
                );
            }
            let provider = build_live_provider(&app.config.provider)?;
            let out = app
                .run_prompt(&prompt, goal.as_deref(), Some(provider))
                .await?;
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
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "status": "listening",
                    "profile": app.config.profile.name,
                    "http_url": daemon.http_url(),
                    "ws_url": daemon.ws_url(),
                    "pairing_token": token,
                    "protocol": "arah-e2ee-v2",
                }))?
            );
            tokio::signal::ctrl_c().await?;
            daemon.stop().await;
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
            TapeCommands::ExportTerm { path } => {
                let raw = std::fs::read_to_string(&path)?;
                let val = OrderedValue::parse_ordered_json(&raw)?;
                let mut doc = TermDocument::new(val);
                doc.compress_shared_subterms();
                println!("{}", doc.to_ordered_json());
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
