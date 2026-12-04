<h1 align="center">arah-agent</h1>

<p align="center">
  <strong>A verification-first, adaptive Rust agent harness for general work, Arah, Demotic, and multi-harness compute fleets.</strong>
</p>

<p align="center">
  <a href="https://github.com/Hazqeel09/arah-agent/actions/workflows/ci.yml">
    <img src="https://img.shields.io/github/actions/workflow/status/Hazqeel09/arah-agent/ci.yml?branch=main&style=flat&label=CI&labelColor=222222&color=2EA043" alt="CI" />
  </a>
  <a href="https://github.com/Hazqeel09/arah-agent/releases/latest">
    <img src="https://img.shields.io/github/v/release/Hazqeel09/arah-agent?style=flat&label=release&labelColor=222222&color=58A6FF" alt="Release" />
  </a>
  <a href="https://www.rust-lang.org">
    <img src="https://img.shields.io/badge/Rust-2024%20%C2%B7%200%20unsafe-DEA584?style=flat&labelColor=222222" alt="Rust 2024, zero unsafe" />
  </a>
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/license-MIT-666666?style=flat&labelColor=222222" alt="License: MIT" />
  </a>
</p>

<p align="center">
  <sub>4 profiles &middot; Arah v1.2 (36 tools) &middot; Demotic v0.15 (98 tools, 14 oracles, 56 Lean-4 proofs) &middot; FreeHand adaptive tiers &middot; BYOS + E2EE v2</sub>
</p>

<p align="center">
  <a href="#install">Install</a> &bull;
  <a href="#quick-start">Quick Start</a> &bull;
  <a href="#why-arah-agent">Why</a> &bull;
  <a href="#profiles">Profiles</a> &bull;
  <a href="#subscriptions-byos--mcp">Subscriptions</a> &bull;
  <a href="#multi-harness-fleet--remote">Fleet &amp; Remote</a> &bull;
  <a href="#security--scope">Security</a> &bull;
  <a href="docs/ARCHITECTURE.md">Docs</a>
</p>

> Freedom for the author. Ironclad proofs for the verifier.

`arah-agent` is an open-source, `#![forbid(unsafe_code)]` Rust harness designed for frontier models without losing scientific rigor. In `frontier` mode it gives strong models lean, KV-cache-stable context and progressive tool disclosure while enforcing OS-isolated Author/Verifier boundaries, monotonic guards, Lean 4 proof checks, and cryptographic receipts outside the prompt.

## Install

Install the latest release with SHA-256 verification (falls back to building from source automatically):

```sh
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh
```

Pass `--profile <core | arah | demotic | arah-demotic>` to pick your default specialization (for example, `... | sh -s -- --profile arah-demotic`). Roll back or uninstall cleanly without touching session data in `~/.arah-agent/` via `--rollback` or `--uninstall`.

## Quick Start

```sh
arah-agent login                                # Connect BYOS subscription, OpenRouter PKCE, or API key
cd /path/to/project && arah-agent               # Launch interactive inline TUI (auto-detects tier & venvs)
arah-agent run -p "Audit repo and verify tests" # Run a single non-interactive turn
arah-agent setup-mcp antigravity                # Expose tools + MCP App in Antigravity, Claude, Codex, or Kimi
arah-agent daemon --host 127.0.0.1 --port 7420  # Start E2EE v2 Web/Mobile console + 0o600 local agent socket
```

## Why arah-agent

| Dimension | Typical agent harness | Minimal / FreeHand-style harness | `arah-agent` |
| :--- | :--- | :--- | :--- |
| **Model overhead** | Ships 40+ full tool schemas and verbose scaffolding every turn | Minimal prompt, small tool surface, model-directed context | Adaptive `frontier` / `guided` tiers: progressive disclosure (`tool_search` + `tool_invoke`), KV-cache-stable prefixes, ephemeral `[harness]` meter |
| **Scientific & code verification** | Prompt instructions the model can rationalize past | Relies on general shell tests | OS-isolated Author/Verifier process split, recursive leak blocker, monotonic guards, 56 Lean 4 barriers, offline `arah-pce-v1` proof bundles |
| **Multi-harness & subscriptions** | Locks into one API key or vendor CLI | Single model loop | Official BYOS protocols (`agy acp`, `codex app-server`, `kimi acp`), MCP 2025-03-26 server + MCP App, plus 9-harness `agent` supervisor |
| **Remote & GPU execution** | Local terminal only | Local terminal only | Private X25519 + HKDF-SHA256 + AES-256-GCM E2EE v2 daemon, 3-pane live Web/Mobile console, GPU stall watchdog, MooseFS-safe RunPod sync |

### What you get

- **Adaptive LLM efficiency without blind spots:** `frontier` mode cuts per-turn schema overhead ~80% via progressive tool disclosure while keeping Anthropic, OpenAI, and OpenRouter KV-cache prefixes byte-stable.
- **OS-isolated Author/Verifier separation:** Sealed Arah holdouts, claims, and `ReportGuard` objects stay in a separate OS process with recursive leak blocking across return values, stdout, stderr, and tracebacks.
- **100% Arah v1.2 & Demotic v0.15 coverage:** Run Arah's 36 MCP tools and Demotic's 98 tools, 14 SHA-256 oracles, and 56 Lean 4 proofs simultaneously across isolated Python virtual environments.
- **Verification by construction:** Append-only monotonic guards, stale-anchor-proof Hashline edits, wave-parallel taped dataflow execution, and SHA-256-chained `CallTrace` and `arah-pce-v1` audit bundles.
- **Herdr-grade multi-harness supervision:** Supervise Claude Code, Codex, Antigravity, Kimi, Pi, OpenCode, or `arah-agent` workers over a `0o600` Unix socket with hot-reloadable TOML lifecycle detection and DAG settlement.
- **BYOS subscriptions & native streaming APIs:** Use official subscription transports, one-click OpenRouter PKCE, native streaming providers, or local Ollama with exact cost caps and zero fabricated local-model costs.
- **Zero-lock-in plugins:** Every domain integration is a composable plugin; scaffold custom JSON-RPC plugins in Python, TypeScript, or Rust in one command.

## Profiles

Install ships five native entrypoints so you load only the capabilities you need:

| Command | Profile | Included Capabilities |
| :--- | :--- | :--- |
| `arah-agent-bare` | `core` | Standalone harness: Hashline edits, VFS slicing, persistent Python REPL, bounded subagents, TapeExecutor, Watchdog, Continual `/refine`, SQLite WAL DAG, MCP server, E2EE v2 daemon, `agent` supervisor. |
| `arah-agent-arah` | `arah` | Full **Arah v1.2.0**: OS-isolated Author/Verifier sandbox, 36-tool `ArahMCPServer`, 24 `ProcedureLibrary` workflows, zero-SGD solvers, formal kernel verification, `PredictionCache`, cross-tier VoI planner, CRN/Nash/Renyi DP/noisy bisect, taped pebble bounds, MXFP surgery, BOM/in-toto/DSSE provenance. |
| `arah-agent-demotic` | `demotic` | Full **Demotic v0.15.0**: isolated Demotic venv worker, 98-tool `AgentToolbox`, 14 deterministic SHA-256 oracles, 56 Lean 4 formal proofs, CellGemma virtual-cell co-design, orthogonal all-atom reranker, pre-registered condition-parity eval, proof-carrying `mintfig` + claim auditor, 83-element MLIP + conservative force audit. |
| `arah-agent-science` | `arah-demotic` | Simultaneous cross-venv Arah + Demotic with the Proven-Claim Substrate (`demotic.interop.{recipes,oracles,donors,arch,bundle}`) and offline-auditable `arah-pce-v1` proof bundles. |
| `arah-agent` | configurable | Auto-uses workspace config or `--profile <core \| arah \| demotic \| arah-demotic>`. |

## Subscriptions (BYOS) & MCP

Use existing AI subscriptions through official host protocols without scraping or spoofing OAuth tokens, or connect direct API keys:

| Provider | Inside `arah-agent` (`/login`) | Native Host Bridge (`setup-mcp`) |
| :--- | :--- | :--- |
| **Google Antigravity** | `sub:antigravity` via official `agy acp` (`agy acp --login`) | `arah-agent setup-mcp antigravity` (tools + `ui://arah-agent/console.html` MCP App + Arah skill) |
| **OpenAI Codex** | `sub:codex` via official `codex app-server` (`codex login`) | `arah-agent setup-mcp codex` |
| **Kimi Code** | `sub:kimi` via official `kimi acp` (`kimi login`) | `arah-agent setup-mcp kimi` |
| **Claude** | `ANTHROPIC_API_KEY` (or `sub:claude` for API/enterprise) | `arah-agent setup-mcp claude` (recommended for consumer Pro/Max inside native Claude Code) |
| **OpenRouter / APIs / Ollama** | One-click OpenRouter PKCE S256, verified API keys (`Anthropic`, `OpenAI`, `DeepSeek`, `Gemini`, `Kimi`), local Ollama `/api/tags` | All profiles supported |

> **Claude Pro/Max note:** Anthropic restricts consumer Claude Pro/Max OAuth tokens in third-party harnesses. Run `arah-agent setup-mcp claude` to expose every `arah-agent` verification, Arah, and Demotic tool inside native Claude Code.

## Multi-Harness Fleet & Remote

### Supervise Any CLI Agent (`arah-agent agent`)

When the daemon is running, it exposes an owner-only (`0o600` + peer-UID verified) local Unix socket for orchestrating heterogeneous agents with 5-state lifecycle detection (`idle`, `working`, `blocked`, `done`, `unknown`), pre-flight blocked guards, 2-phase `--wait`, and automatic SQLite WAL DAG settlement:

```sh
arah-agent agent start worker-1 --kind claude --dag-node eval_a   # Start or register a managed agent
arah-agent agent prompt worker-1 "Run kernel verification" --wait # Pre-flight blocked check + 2-phase wait
arah-agent agent wait worker-1 --until done,blocked               # Push-driven wait (zero polling)
arah-agent agent explain worker-1                                 # Show exact hook or TOML rule that fired
arah-agent agent list && arah-agent agent read worker-1 --lines 80
```

Drop custom TOML detection manifests in `~/.config/arah-agent/agent-detection/` and run `arah-agent agent reload-manifests` without restarting the daemon.

### Encrypted Web & Mobile Console

```sh
arah-agent daemon --host 127.0.0.1 --port 7420
arah-agent connect --url ws://127.0.0.1:7420/ws --token <PAIRING_TOKEN> --method status
```

Open `http://<host>:<port>/` (or paste a `#pair=<token>` link) for the zero-build 3-pane E2EE v2 Web/Mobile Workspace Console with streaming chat, collapsible diffs, the `arah-pce-v1` proof auditor, 1-click Decision Gates, and a live `Agents` panel showing real-time status, blocked attention banners, and output logs.

## Interactive TUI & CLI

The inline-viewport TUI preserves native terminal scrollback and mouse selection, ships 4 WCAG AA themes (`dark`, `oled`, `light`, `high-contrast`), and supports live mid-turn steering (type and press `Enter` while streaming to steer without aborting):

- **Inline triggers:** `/` commands (including `/tier` to toggle `auto` / `frontier` / `guided`), `@` workspace files, `$` Arah/Demotic skills, and `#` tape/proof anchors.
- **Inspect bindings & config:** run `arah-agent +list-keybinds`, `+list-themes`, `+validate-config`, or `+explain-config`.

Common one-shot commands:

```sh
arah-agent doctor                              # Check subscriptions, config, venvs, Lean 4 & SQLite WAL
arah-agent inspect                             # Dump active profile, plugins, tools, guards & venvs
arah-agent --resume <session-id>               # Resume a crash-recoverable JSONL session
arah-agent completions zsh                     # Generate bash | zsh | fish completions
arah-agent tool arah_mcp_list                  # Invoke any registered tool directly
arah-agent tape verify-bundle <bundle.json>    # Pure-Rust offline cryptographic proof bundle audit
arah-agent plugin init my_metrics --lang ts    # Scaffold an external plugin (python | ts | rust)
```

## Security & Scope

- **Local execution boundary:** `shell_run`, `python_repl`, and spawned agents run with your OS user permissions (plus configurable `blocked_shell_patterns` and workspace path containment). Run untrusted repositories inside a container or VM.
- **Author/Verifier isolation:** Arah's OS-process Verifier separation, recursive raw-gate leak blocker, and monotonic guards enforce research integrity across agent turns; they are deterministic software boundaries, not a hardware sandbox.
- **Explicit proof tiers:** `structural` verifies graph invariants and SHA-256 receipts; `certified` additionally requires a clean, anti-spoofed Lean 4 `#print axioms` check (`propext`, `Classical.choice`, `Quot.sound` only).
- **Remote daemon hardening:** Remote WebSocket peers authenticate via X25519 + HKDF-SHA256 + AES-256-GCM and are blocked by default from arbitrary `custom_cmd`, escaping `workspace_root`, or spoofing local hook `agent.report_state` transitions.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Documentation

- [Architecture & Crate Layering](docs/ARCHITECTURE.md)
- [Taped Dataflow IR & Lean 4 Verification](docs/TAPED_DATAFLOW.md)
- [Plugin Authoring Guide](docs/PLUGIN_GUIDE.md)
- [Remote E2EE v2 & Compute Fleet Guide](docs/REMOTE_GUIDE.md)

## License

[MIT](LICENSE)
