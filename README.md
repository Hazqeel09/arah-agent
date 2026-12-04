# arah-agent

**A taped, verification-first, spatiotemporal microkernel agent harness in native Rust — modular across bare, Arah, Demotic, combined science, and third-party plugin workflows.**

`arah-agent` is engineered from first principles in a 10-crate Rust workspace (`edition = "2024"`, `#![forbid(unsafe_code)]`) with a bundled hardened NDJSON v3 Python worker solely for multi-venv Python RLM / Arah / Demotic execution. It synthesizes battle-tested systems design from Ghostty, Prime Agent, Oh-My-Pi, DeepSeek Harness, and Orca into a single coherent architecture built to prevent real-world scientific, ML, and remote-compute failure modes by construction.

---

## One-Command Install

```sh
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh
```

Install with a default specialization profile:

```sh
# Bare general-purpose harness (no Arah, no Demotic)
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --profile core

# Arah-specialized authoring & verification harness
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --profile arah

# Demotic-specialized bio-design & oracle harness
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --profile demotic

# Combined Arah + Demotic cross-venv taped science harness
curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --profile arah-demotic
```

The installer verifies SHA-256 release checksums (falling back automatically to a native `cargo build --release` when building from source or an unpublished platform), keeps a one-generation `.old` rollback (`--rollback`), supports clean `--uninstall`, and never touches your session data under `~/.arah-agent/`.

---

## Five First-Class User Personas

| Persona | Binary / Command | Loaded Plugins | Purpose |
| :--- | :--- | :--- | :--- |
| **1. Bare Harness** | `arah-agent-bare` / `arah-agent --profile core` | `core` | Clean native agent harness: Hashline edits, Internal VFS, persistent multi-venv Python REPL, TapeStore, SQLite WAL fleet DAG, Watchdog, E2EE v2 remote daemon. Zero Arah or Demotic coupling. |
| **2. Arah Specialist** | `arah-agent-arah` / `arah-agent --profile arah` | `core`, `arah` | OS-process-isolated Author vs Verifier `ActorSandbox`, 24-tool `ArahMCPServer` lifecycle bridge, live `ProcedureLibrary` + `correlated_portfolio_bounds` Director, monotonic `arah.require_director` guard, sealed `ReportGuard`, donor symlink & anti-vendoring auditors. |
| **3. Demotic Specialist** | `arah-agent-demotic` / `arah-agent --profile demotic` | `core`, `demotic` | Persistent Demotic venv worker, 85-tool 5-phase `AgentToolbox`, 10 deterministic SHA-256 oracles dropped onto `TapeStore`, monotonic `demotic.preflight_gate`, `REU` vs `kcal/mol` unit-discipline TTSR, anti-duplication scanner. |
| **4. Combined Science** | `arah-agent-science` / `arah-agent --profile arah-demotic` | `core`, `arah`, `demotic`, `synergy` | Simultaneous multi-venv orchestration: Demotic SHA-256 oracle (`demotic` venv) -> `TapeStore` -> `TapeGraphIR` verification -> sealed Arah Verifier `bind_artifact_claim` + `verify_artifact_claim` + `ReportGuard` (`arah` venv) across 3 distinct OS PIDs. |
| **5. Plugin Authors** | `arah-agent plugin init <id> --lang python\|ts\|rust` | `core` + your plugin(s) | Write custom tools & VFS schemes in Python, TypeScript/Bun, or Rust over `arah-plugin-jsonrpc-v1`. Auto-discovered from `.arah-agent/plugins/` or `profile.plugin_dirs`. |

---

## Core Architecture (10 Rust Crates)

```mermaid
flowchart TD
    CLI["arah-cli (5 native binaries)"]
    PLUG["arah-plugins (core, arah, demotic, synergy, external JSON-RPC)"]
    REM["arah-remote (X25519/AES-GCM E2EE v2 daemon + Web UI)"]
    TUI["arah-tui (Zero-block DEC 2026 renderer + chord keybinds)"]
    CORE["arah-core (Session tree, Hashline, VFS, TTSR, Pipeline, AgentLoop)"]
    RT["arah-runtime (Multi-venv workers, ActorSandbox, Watchdog, Compute, SQLite DAG)"]
    KERN["arah-kernel (Spatiotemporal fibers, Scope, 5-mode EventBus, PluginLoader)"]
    TAPE["arah-tape (TapeGraphIR, OneProducer store, dual codecs, Lean 4 verifier)"]
    CFG["arah-config (Single-source schema, deep-merge, renames, conditionals)"]
    TYPES["arah-types (Leaf shared vocabulary + tripwire)"]

    CLI --> PLUG
    CLI --> REM
    CLI --> TUI
    CLI --> CORE
    CLI --> RT
    CLI --> KERN
    CLI --> TAPE
    CLI --> CFG
    PLUG --> CORE
    PLUG --> RT
    PLUG --> KERN
    PLUG --> TAPE
    CORE --> KERN
    CORE --> TAPE
    RT --> TAPE
    KERN --> CFG
    TAPE --> TYPES
    REM --> CFG
    REM --> TYPES
    TUI --> TYPES
```

---

## Quick Usage

```sh
# Ghostty-style config introspection & validation
arah-agent +validate-config
arah-agent +show-config
arah-agent +explain-config

# Inspect loaded plugins, dataflow chains, tools, VFS schemes, and monotonic guards
arah-agent inspect
arah-agent-science inspect

# Execute any registered tool directly
arah-agent-bare tool watchdog_status
arah-agent-arah tool arah_mcp_list
arah-agent-demotic tool demotic_list_tools

# Start the private-by-default E2EE v2 remote daemon & Web/Mobile console
arah-agent daemon --host 127.0.0.1 --port 7420

# Connect from another machine / Tailscale peer over authenticated E2EE v2 WebSocket
arah-agent connect --url ws://127.0.0.1:7420/ws --token <PAIRING_TOKEN> --method status

# Scaffold a custom external plugin in Python, TypeScript, or Rust
arah-agent plugin init my_metrics --lang python
```

---

## Documentation

- [Architecture & Synthesis](docs/ARCHITECTURE.md)
- [Taped Dataflow IR & Lean 4 Verification](docs/TAPED_DATAFLOW.md)
- [Plugin Authoring Guide (Python / TypeScript / Rust)](docs/PLUGIN_GUIDE.md)
- [Remote E2EE v2 Daemon & Compute Fleet Guide](docs/REMOTE_GUIDE.md)

---

## Development & Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --workspace
```

License: [MIT](LICENSE)
