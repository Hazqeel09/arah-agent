<h1 align="center">arah-agent</h1>

<p align="center">
  <strong>A verification-first, modular Rust agent harness for general workflows, Arah, Demotic, and remote compute fleets.</strong>
</p>

<p align="center">
  <a href="https://github.com/Hazqeel09/arah-agent/actions/workflows/ci.yml">
    <img src="https://github.com/Hazqeel09/arah-agent/actions/workflows/ci.yml/badge.svg" alt="CI" />
  </a>
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/license-MIT-58A6FF.svg" alt="License: MIT" />
  </a>
  <a href="https://www.rust-lang.org">
    <img src="https://img.shields.io/badge/Rust-2024-DEA584.svg" alt="Rust 2024" />
  </a>
</p>

<p align="center">
  <a href="#install">Install</a> &bull;
  <a href="#profiles">Profiles</a> &bull;
  <a href="#getting-started">Getting Started</a> &bull;
  <a href="#remote-access">Remote Access</a> &bull;
  <a href="docs/PLUGIN_GUIDE.md">Plugins</a> &bull;
  <a href="docs/ARCHITECTURE.md">Docs</a>
</p>

`arah-agent` is an open-source native Rust agent harness built around strict verification, multi-environment execution, and composable plugins. Use it as a clean standalone harness, specialize it for **Arah**, **Demotic**, or **both together**, or extend it with your own plugins in Python, TypeScript, or Rust.

## Install

Install the latest release with one command (verifies SHA-256 checksums, with automatic source-build fallback):

```sh
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh
```

Pick a default specialization profile at install time:

```sh
# Bare harness (no Arah, no Demotic)
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --profile core

# Arah-specialized harness
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --profile arah

# Demotic-specialized harness
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --profile demotic

# Combined Arah + Demotic harness
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --profile arah-demotic
```

Rollback or uninstall cleanly (never deletes session data in `~/.arah-agent/`):

```sh
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --rollback
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --uninstall
```

## Why arah-agent

- **Native Rust core, multi-venv Python workers:** fast startup, safe concurrency, and persistent isolated Python workers across separate virtual environments (`core`, `arah`, `demotic`, or custom toolchains).
- **OS-isolated Author / Verifier separation:** sealed Arah claims, holdouts, and `ReportGuard` objects live in a separate OS process with recursive leak blocking before data crosses back to the author.
- **Verification by construction:** append-only monotonic security guards, stale-anchor-proof Hashline edits, linear-time mid-stream TTSR rules, taped dataflow verification, and Lean 4 `#print axioms` auditing.
- **Built for real remote compute:** private-by-default X25519 + HKDF-SHA256 + AES-256-GCM E2EE v2 daemon, zero-build Web/Mobile console, host/GPU stall watchdog, MooseFS-safe RunPod sync, and SQLite WAL fleet orchestration.
- **Zero-lock-in plugin ecosystem:** every domain integration is a composable plugin; third-party plugins run over a language-agnostic JSON-RPC protocol in Python, TypeScript, or Rust.

## Profiles

Install ships five native entrypoints — pick the exact scope you want:

| Command | Profile | Included Capabilities |
| :--- | :--- | :--- |
| `arah-agent-bare` | `core` | Standalone harness: Hashline edits, Internal VFS, persistent Python REPL, TapeStore, Watchdog, Continual `/refine`, SQLite fleet DAG, E2EE v2 daemon. |
| `arah-agent-arah` | `arah` | Adds OS-isolated Author/Verifier sandbox, 24-tool `ArahMCPServer` bridge, live `ProcedureLibrary` Director, sealed `ReportGuard`, donor symlink & anti-vendoring auditors. |
| `arah-agent-demotic` | `demotic` | Adds persistent Demotic venv worker, 85-tool `AgentToolbox`, 10 deterministic SHA-256 oracles, preflight GPU gate, unit-discipline TTSR, anti-duplication audit. |
| `arah-agent-science` | `arah-demotic` | Runs Arah and Demotic simultaneously across separate venvs with cross-venv taped oracle-to-`ReportGuard` sealing. |
| `arah-agent` | configurable | Auto-uses workspace config or `--profile <core\|arah\|demotic\|arah-demotic>`. |

## Getting Started

Launch an interactive session from your project directory:

```sh
cd /path/to/project
arah-agent
```

Inside the interactive prompt:
- Run `/login` once to connect DeepSeek, OpenAI, OpenRouter, Ollama, or any OpenAI-compatible endpoint (API keys are saved in `~/.config/arah-agent/credentials.env` with `0600` permissions).
- Type natural-language tasks, or run slash commands directly: `/inspect`, `/tools`, `/tool <name> [json]`, `/vfs <uri>`, `/goal <text>`, `/profile <name>`, `/daemon`, `/quit`.

Useful one-shot CLI commands:

```sh
arah-agent login                        # Guided provider & API key setup
arah-agent inspect                      # Inspect profile, plugins, tools, guards & detected venvs
arah-agent +validate-config             # Validate merged configuration
arah-agent +explain-config              # Show provenance of every config key
arah-agent-arah tool arah_mcp_list      # Invoke any registered tool directly
arah-agent-demotic tool demotic_list_tools
arah-agent run -p "Audit the workspace and summarize findings"
```

Scaffold and load your own third-party plugin:

```sh
arah-agent plugin init my_metrics --lang python   # or --lang ts | --lang rust
arah-agent inspect
```

## Remote Access

Start the private-by-default encrypted daemon on your workstation, Tailscale node, or GPU server:

```sh
arah-agent daemon --host 127.0.0.1 --port 7420
```

Connect from another device over authenticated `arah-e2ee-v2` WebSocket (or open `http://<host>:<port>/` for the Web/Mobile console):

```sh
arah-agent connect --url ws://127.0.0.1:7420/ws --token <PAIRING_TOKEN> --method status
```

## Documentation

- [Architecture & Crate Layering](docs/ARCHITECTURE.md)
- [Taped Dataflow IR & Lean 4 Verification](docs/TAPED_DATAFLOW.md)
- [Plugin Authoring Guide](docs/PLUGIN_GUIDE.md)
- [Remote E2EE v2 & Compute Fleet Guide](docs/REMOTE_GUIDE.md)

## License

[MIT](LICENSE)
