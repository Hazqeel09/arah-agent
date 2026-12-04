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

- **Native Rust core, multi-venv Python workers:** fast startup, `#![forbid(unsafe_code)]`, secret-scrubbed isolated workers across separate virtual environments (`core`, `arah`, `demotic`, or custom toolchains), plus crash-recoverable JSONL sessions & SHA-256-verified spill blobs.
- **Native streaming providers & context discipline:** first-class Anthropic (`/v1/messages`, 3-breakpoint prompt caching, signed `thinking` replay) and OpenAI/DeepSeek/OpenRouter/Gemini/Ollama SSE streaming (`reasoning_content` replay, 429 `Retry-After` backoff, 413 auto-compaction retry, pre-compaction observation masking, and mid-stream TTSR abort).
- **OS-isolated Author / Verifier separation:** sealed Arah claims, holdouts, and `ReportGuard` objects live in a separate OS process with recursive leak blocking across return values, stdout, stderr, and tracebacks before data crosses back to the author.
- **Verification by construction & Proof-Carrying Execution (`arah-pce-v1`):** append-only monotonic security guards (`require_director`, `ban_donor_vendoring`, `strict_training_free`, `preflight_gate`), stale-anchor-proof Hashline edits, wave-parallel taped dataflow execution, Lean 4 anti-spoofed `#print axioms` auditing, and offline-verifiable hash-chained proof bundles.
- **Built for real remote compute:** private-by-default X25519 + HKDF-SHA256 + AES-256-GCM E2EE v2 daemon with bounded event-ring cursor replay, peer presence, TTL-safe decision gates, zero-build Web/Mobile console, host/GPU stall watchdog, MooseFS-safe RunPod sync, and SQLite WAL fleet orchestration.
- **Zero-lock-in plugin ecosystem:** every domain integration is a composable plugin; third-party plugins run over a language-agnostic JSON-RPC protocol in Python, TypeScript, or Rust.

## Profiles

Install ships five native entrypoints — pick the exact scope you want:

| Command | Profile | Included Capabilities |
| :--- | :--- | :--- |
| `arah-agent-bare` | `core` | Standalone harness: native workspace tools (`hashline_edit`, `write_file`, `batch_read`, `grep_search`, `glob_find`), Internal VFS, persistent Python REPL, bounded subagents, TapeExecutor, Watchdog, Continual `/refine`, SQLite fleet DAG, E2EE v2 daemon. |
| `arah-agent-arah` | `arah` | Adds OS-isolated Author/Verifier sandbox, 24-tool `ArahMCPServer` bridge, live `ProcedureLibrary` Director, sealed `ReportGuard`, protocol certifier, anytime-valid `EProcess`, `UCB1EditPrior`, e-process regression bisection, and monotonic Arah guards. |
| `arah-agent-demotic` | `demotic` | Adds persistent Demotic venv worker, 85-tool `AgentToolbox`, 10 deterministic SHA-256 oracles, 38 live formal theorem certifiers, fragility/predictor discovery, VoI/USD planner, preflight GPU gate, and unit-discipline TTSR. |
| `arah-agent-science` | `arah-demotic` | Runs Arah and Demotic simultaneously across separate venvs with cross-venv Proof-Carrying Scientific Execution (`arah-pce-v1`) linking Demotic oracles & theorems, Arah protocol/e-process/`ReportGuard`, and Lean 4 formal proofs into offline-auditable bundles. |
| `arah-agent` | configurable | Auto-uses workspace config or `--profile <core\|arah\|demotic\|arah-demotic>`. |

## Getting Started

Launch the interactive terminal session from your project directory:

```sh
cd /path/to/project
arah-agent
```

Inside the interactive inline-viewport TUI (preserves native terminal scrollback & copy-paste):
- **Type `/`** to open the live fuzzy-filtered command palette immediately (arrow keys navigate, `Tab` completes, `Enter` runs, `Esc` closes).
- **Type `@`** to fuzzy-search and attach workspace files directly into your prompt context.
- **Run `/login`** for guided arrow-key authentication:
  - **OpenRouter:** one-click **OAuth 2.0 PKCE S256** (`127.0.0.1` callback, zero copy-paste, with SSH paste fallback).
  - **DeepSeek, Anthropic, OpenAI, Gemini:** auto-opens your provider's API-key dashboard with clickable OSC 8 link, masked key entry, live key verification before saving (`0600`), and live `/v1/models` arrow-key selection.
  - **Ollama (Local):** zero-key local auto-discovery via `/api/tags`.
  - **Enterprise / Custom Gateways:** standard **RFC 7636 OAuth 2.0 PKCE** and **RFC 8628 Device Code Flow**.
- Built-in interactive commands: `/login`, `/model`, `/theme` (live preview), `/profile`, `/verify`, `/gates`, `/guards`, `/proof`, `/doctor`, `/inspect`, `/tools`, `/tool`, `/vfs`, `/sessions`, `/branch`, `/compact`, `/refine`, `/rollback`, `/subagents`, `/goal`, `/reload`, `/daemon`, `/clear`, `/help`, `/quit`.

Useful one-shot CLI commands:

```sh
arah-agent login                        # Guided provider & API key setup
arah-agent doctor                       # Verify config, sessions, Lean 4 & Arah/Demotic venvs
arah-agent inspect                      # Inspect profile, plugins, tools, guards & detected venvs
arah-agent --resume <session-id>        # Resume a persisted JSONL session
arah-agent +validate-config             # Validate merged configuration (supports config_files includes)
arah-agent +explain-config              # Show provenance of every config key
arah-agent +list-actions                # List all TUI keybind actions
arah-agent +list-themes                 # List built-in TUI themes
arah-agent +list-keybinds               # List active keybindings and chords
arah-agent completions zsh              # Generate shell completions (bash | zsh | fish)
arah-agent-arah tool arah_mcp_list      # Invoke any registered tool directly
arah-agent-demotic tool demotic_list_theorems
arah-agent tape verify-bundle <bundle.json>   # Offline cryptographic audit of an arah-pce-v1 proof bundle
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
