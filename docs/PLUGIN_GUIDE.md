# Plugin Authoring Guide

`arah-agent` treats every domain capability — including `core`, `arah`, `demotic`, `synergy`, and your own third-party plugins — as composable microkernel plugins.

You can author plugins in **Python**, **TypeScript (Bun/Node)**, or **Rust** without recompiling `arah-agent`.

## 1. Scaffold a New Plugin

```sh
# Python plugin (default)
arah-agent plugin init my_metrics --lang python

# TypeScript plugin
arah-agent plugin init my_ts_tool --lang ts

# Native Rust plugin
arah-agent plugin init my_rs_tool --lang rust
```

Plugins created in `<workspace>/.arah-agent/plugins/<id>/` (or any directory listed in `profile.plugin_dirs`) are auto-discovered at boot.

## 2. `plugin.toml` Manifest

```toml
id = "custom_metrics"
name = "Custom Scientific Metrics"
version = "0.1.0"
description = "Computes Brier calibration score and exposes metrics:// VFS."
protocol = "arah-plugin-jsonrpc-v1"
command = "python3"
args = ["plugin.py"]
```

## 3. NDJSON Stdio Protocol (`arah-plugin-jsonrpc-v1`)

`arah-agent` communicates with external plugins over newline-delimited JSON on stdin/stdout:

| Method | Request `params` | Expected `result` |
| :--- | :--- | :--- |
| `manifest` | `{}` | `{ "id", "name", "version", "description", "tools": [...], "vfs_schemes": [...] }` |
| `call_tool` | `{ "name": "<tool>", "arguments": { ... } }` | Arbitrary JSON tool result |
| `read_vfs` | `{ "uri": "<scheme>://..." }` | `{ "uri": "...", "content": "..." }` |
| `shutdown` | `{}` | `{ "shutdown": true }` (then exit cleanly) |

Each tool entry in `manifest.tools` supports:
- `name`: unique tool name
- `description`: shown to the model and in `--help`
- `concurrency_safe`: boolean (defaults fail-closed to `false` — serial barrier unless explicitly safe)
- `parameters`: JSON Schema object

## 4. Working Example

See [`examples/custom_plugin/`](../examples/custom_plugin/) for a complete external plugin providing `brier_score` and `metrics://` VFS reads. Test it directly:

```sh
arah-agent-bare --set 'profile.plugin_dirs=["examples/custom_plugin"]' inspect
arah-agent-bare --set 'profile.plugin_dirs=["examples/custom_plugin"]' tool brier_score --args '{"probs":[0.9,0.1],"labels":[1,0]}'
```

## 5. Native Rust Plugins

For zero-overhead in-process plugins, implement `arah_kernel::Plugin` in Rust, declare your `PluginManifest` (`requires`, `optional_requires`, `provides`, `chains`), mount tools/guards/TTSR rules/VFS schemes onto `CoreServices`, and register cleanup closures with `ctx.on_dispose(...)` for guaranteed LIFO teardown.
