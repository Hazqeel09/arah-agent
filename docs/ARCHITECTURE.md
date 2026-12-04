# Architecture & Design Synthesis

`arah-agent` is a 10-crate Rust workspace (`#![forbid(unsafe_code)]`) engineered with strict acyclic dependency layering so every subsystem has one clear owner and zero privileged core sprawl.

## Crate Layering

| Crate | Responsibility | Direct Workspace Dependencies |
| :--- | :--- | :--- |
| `arah-types` | Leaf error, variance, determinism, manifest, tool I/O, and zero-cost `TripwireRegistry` | none |
| `arah-config` | Single-source config schema, embedded TOML profiles, deep-merge, `COMPAT_RENAMES`, static `[when."..."]` conditionals, non-fatal diagnostics | none |
| `arah-tape` | `OneProducer` `TapeStore` (`Drop != Discard`), dual ARAH canonical & Ordered-JSON `TermDocument` codecs, `TapeGraphIR` verifier, multi-toolchain Lean 4 axiom auditor | `arah-types` |
| `arah-kernel` | Bidirectional `Scope`, 5-mode `EventBus` (`emit`/`parallel`/`serial`/`bail`/`waterfall`), LIFO async `Fiber` teardown barriers, `isolate()` realms, topological `PluginLoader`, multi-language plugin scaffolder | `arah-types`, `arah-config` |
| `arah-core` | Tree JSONL `SessionStore` (O(1) 256-byte title slot + blob spill), `HashlineEditor` (`[N#TAG]`, `enforce_seen_lines`, special-file & symlink guards), `InternalVFS`, linear-time ReDoS-proof `TtsrEngine`, fail-closed `ToolExecutionPipeline` with monotonic guards, Tape-safe `ContextManager`, verifier-gated `ContinualHarness`, and `AgentLoop` | `arah-types`, `arah-config`, `arah-tape`, `arah-kernel` |
| `arah-runtime` | Bundled NDJSON v3 multi-venv Python worker pool (fd-1 isolation, drain fences, crash/timeout auto-recovery), OS-isolated Author/Verifier `ActorSandbox`, `ComputeWatchdog`, Local/RunPod/Recipe compute drivers, SQLite WAL `OrchestrationDAG`, `FleetRegistry`, 8-invariant `HibernationController` | `arah-types`, `arah-config`, `arah-tape` |
| `arah-remote` | Transcript-bound directional `arah-e2ee-v2` (X25519 + HKDF-SHA256 + AES-256-GCM), private-by-default Axum HTTP/WS daemon, revocable pairing tokens & single-use peer tickets, zero-build Web/Mobile console, and E2EE WebSocket client | `arah-types`, `arah-config` |
| `arah-tui` | Ghostty-grade chord `KeybindRouter`, 2-phase dirty `NonBlockingRenderer`, Elastic Speculative Slots (`Active -> Settled -> Committed`), DEC 2026 synchronized output | none (pure wire/render types) |
| `arah-plugins` | `CoreBuiltinsPlugin`, `ArahPlugin`, `DemoticPlugin`, `SynergyPlugin`, and `ExternalPlugin` JSON-RPC host | `arah-types`, `arah-config`, `arah-tape`, `arah-kernel`, `arah-core`, `arah-runtime` |
| `arah-cli` | Thin composition root (`ArahAgentApp`) and 5 native Rust binaries (`arah-agent`, `arah-agent-bare`, `arah-agent-arah`, `arah-agent-demotic`, `arah-agent-science`) | all workspace crates |

## Failure-Mode Mitigations Built In by Construction

1. **Sealing-token & holdout leakage** -> `ActorSandbox` runs Author and Verifier in two distinct OS worker processes (`author_pid != verifier_pid`) and recursively strips/blocks forbidden raw gate/holdout keys before crossing boundaries.
2. **Hardcoded model ladders & bypassed guardrails** -> `ArahPlugin` installs an append-only monotonic `arah.require_director` guard and queries live `ProcedureLibrary.default_library().matched_guardrails()` + `arah.fb.correlated_portfolio_bounds` so guardrail-blocked edit families rank strictly below safe alternatives regardless of naive expected gain.
3. **Donor-rename audit gaming & hand-rolled biophysical metrics** -> Pure-Rust workspace scanners (`arah_audit_donor_vendoring`, `demotic_adoption_audit`) plus zero-prompt-tax linear-time TTSR rules catch violations immediately mid-stream.
4. **Expensive GPU waste before preflight** -> `DemoticPlugin` enforces monotonic `demotic.preflight_gate`, blocking GPU refinement/folding calls until `proof_carrying_audit` or `plan_design_campaign` completes.
5. **RunPod / MooseFS / silent CPU fallback disasters** -> `RunPodComputeDriver` enforces `rsync --no-o --no-g --no-p`, sibling package syncing, `*.incomplete` cleanup, USD budget caps, and active-`tmux` teardown refusal; `ComputeWatchdog` detects 0% GPU stalls and silent CPU fallbacks with automatic intervention.
6. **Stale file edits, symlink escapes, and FIFO hangs** -> `HashlineEditor` and `InternalVFS` check `special_file_kind`, canonicalize workspace containment against symlink escapes, verify 4-hex BLAKE2s line anchors + `enforce_seen_lines`, and write atomically via same-directory temp rename.
7. **Context compaction dropping live non-Markov artifacts** -> `ContextManager` keeps `StablePrefix` cache-invariant, protects `ImmutableDirectiveSlot`, and pins every UID returned by `TapeStore::live_drop_uids()` during non-destructive compaction.
8. **Defeatist option-menu stalls & hosted safety false aborts** -> `AgentLoop` enforces anti-defeatism goal continuation and optional `security.operations_only_chat` amino-acid handle redaction.
