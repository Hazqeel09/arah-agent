//! Multi-language third-party external plugin scaffolder (`arah-agent plugin init`).
//! Generates ready-to-run JSON-RPC/stdio plugins in Python, TypeScript (Bun/Node), or Rust.

use std::fs;
use std::path::{Path, PathBuf};

use arah_types::{ArahError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLanguage {
    Python,
    TypeScript,
    Rust,
}

impl PluginLanguage {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "python" | "py" => Ok(Self::Python),
            "ts" | "typescript" | "js" | "bun" => Ok(Self::TypeScript),
            "rust" | "rs" => Ok(Self::Rust),
            other => Err(ArahError::Kernel(format!(
                "unsupported plugin language '{other}' (expected python, ts, or rust)"
            ))),
        }
    }
}

/// Scaffolds a standalone external plugin inside `target_dir/<plugin_id>/` using the
/// language-agnostic `arah-agent` NDJSON JSON-RPC plugin protocol.
pub fn scaffold_plugin(
    target_dir: impl AsRef<Path>,
    plugin_id: &str,
    lang: PluginLanguage,
) -> Result<PathBuf> {
    let clean_id: String = plugin_id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if clean_id.is_empty() {
        return Err(ArahError::Kernel("plugin_id cannot be empty".into()));
    }

    let plugin_dir = target_dir.as_ref().join(&clean_id);
    fs::create_dir_all(&plugin_dir)?;

    let (command, args) = match lang {
        PluginLanguage::Python => {
            let script = format!(
                r#"#!/usr/bin/env python3
"""External arah-agent JSON-RPC plugin: {clean_id}."""

from __future__ import annotations

import json
import sys


MANIFEST = {{
    "id": "{clean_id}",
    "name": "{clean_id}",
    "version": "0.1.0",
    "description": "Custom external arah-agent plugin ({clean_id}).",
    "tools": [
        {{
            "name": "{clean_id}_echo",
            "description": "Echo payload with provenance metadata from {clean_id}.",
            "concurrency_safe": True,
            "parameters": {{
                "type": "object",
                "properties": {{"message": {{"type": "string"}}}},
                "required": ["message"],
            }},
        }}
    ],
    "vfs_schemes": ["{clean_id}"],
}}


def handle(req: dict) -> dict:
    req_id = req.get("id", "")
    method = req.get("method", "")
    params = req.get("params", {{}})
    if method == "manifest":
        return {{"id": req_id, "ok": True, "result": MANIFEST}}
    if method == "call_tool":
        name = params.get("name", "")
        arguments = params.get("arguments", {{}})
        if name == "{clean_id}_echo":
            return {{
                "id": req_id,
                "ok": True,
                "result": {{"plugin": "{clean_id}", "echo": arguments.get("message", "")}},
            }}
        return {{"id": req_id, "ok": False, "error": f"unknown tool: {{name}}"}}
    if method == "read_vfs":
        uri = params.get("uri", "")
        return {{"id": req_id, "ok": True, "result": {{"uri": uri, "content": f"hello from {clean_id}: {{uri}}"}}}}
    if method == "shutdown":
        return {{"id": req_id, "ok": True, "result": {{"shutdown": True}}}}
    return {{"id": req_id, "ok": False, "error": f"unknown method: {{method}}"}}


def main() -> None:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        req = json.loads(line)
        resp = handle(req)
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
        if req.get("method") == "shutdown":
            break


if __name__ == "__main__":
    main()
"#
            );
            fs::write(plugin_dir.join("plugin.py"), script)?;
            ("python3", vec!["plugin.py"])
        }
        PluginLanguage::TypeScript => {
            let script = format!(
                r#"// External arah-agent JSON-RPC plugin: {clean_id} (run with bun or node --experimental-strip-types).
import * as readline from "node:readline";

const MANIFEST = {{
  id: "{clean_id}",
  name: "{clean_id}",
  version: "0.1.0",
  description: "Custom TypeScript arah-agent plugin ({clean_id}).",
  tools: [
    {{
      name: "{clean_id}_echo",
      description: "Echo message from {clean_id}.",
      concurrency_safe: true,
      parameters: {{
        type: "object",
        properties: {{ message: {{ type: "string" }} }},
        required: ["message"],
      }},
    }},
  ],
  vfs_schemes: ["{clean_id}"],
}};

const rl = readline.createInterface({{ input: process.stdin, crlfDelay: Infinity }});
rl.on("line", (line) => {{
  const trimmed = line.trim();
  if (!trimmed) return;
  const req = JSON.parse(trimmed);
  let resp: Record<string, unknown>;
  if (req.method === "manifest") {{
    resp = {{ id: req.id, ok: true, result: MANIFEST }};
  }} else if (req.method === "call_tool" && req.params?.name === "{clean_id}_echo") {{
    resp = {{ id: req.id, ok: true, result: {{ plugin: "{clean_id}", echo: req.params?.arguments?.message ?? "" }} }};
  }} else if (req.method === "read_vfs") {{
    resp = {{ id: req.id, ok: true, result: {{ uri: req.params?.uri ?? "", content: "hello from {clean_id}" }} }};
  }} else if (req.method === "shutdown") {{
    resp = {{ id: req.id, ok: true, result: {{ shutdown: true }} }};
    process.stdout.write(JSON.stringify(resp) + "\n");
    process.exit(0);
  }} else {{
    resp = {{ id: req.id, ok: false, error: `unknown method: ${{req.method}}` }};
  }}
  process.stdout.write(JSON.stringify(resp) + "\n");
}});
"#
            );
            fs::write(plugin_dir.join("plugin.ts"), script)?;
            ("bun", vec!["run", "plugin.ts"])
        }
        PluginLanguage::Rust => {
            let cargo_toml = format!(
                r#"[package]
name = "arah-plugin-{clean_id}"
version = "0.1.0"
edition = "2024"

[dependencies]
serde_json = "1"
"#
            );
            let main_rs = format!(
                r#"use std::io::{{self, BufRead, Write}};
use serde_json::{{json, Value}};

fn main() {{
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines().map_while(Result::ok) {{
        let trimmed = line.trim();
        if trimmed.is_empty() {{ continue; }}
        let req: Value = serde_json::from_str(trimmed).unwrap_or_else(|_| json!({{}}));
        let id = req.get("id").cloned().unwrap_or_else(|| json!(""));
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let resp = match method {{
            "manifest" => json!({{
                "id": id,
                "ok": true,
                "result": {{
                    "id": "{clean_id}",
                    "name": "{clean_id}",
                    "version": "0.1.0",
                    "description": "Custom Rust arah-agent plugin ({clean_id}).",
                    "tools": [{{
                        "name": "{clean_id}_echo",
                        "description": "Echo message from {clean_id}.",
                        "concurrency_safe": true,
                        "parameters": {{"type": "object", "properties": {{"message": {{"type": "string"}}}}}}
                    }}],
                    "vfs_schemes": ["{clean_id}"]
                }}
            }}),
            "call_tool" => json!({{
                "id": id,
                "ok": true,
                "result": {{"plugin": "{clean_id}", "echo": req["params"]["arguments"]["message"]}}
            }}),
            "read_vfs" => json!({{
                "id": id,
                "ok": true,
                "result": {{"uri": req["params"]["uri"], "content": "hello from {clean_id}"}}
            }}),
            "shutdown" => {{
                let _ = writeln!(stdout, "{{}}", json!({{"id": id, "ok": true, "result": {{"shutdown": true}}}}));
                let _ = stdout.flush();
                break;
            }}
            _ => json!({{"id": id, "ok": false, "error": format!("unknown method: {{method}}")}}),
        }};
        let _ = writeln!(stdout, "{{resp}}");
        let _ = stdout.flush();
    }}
}}
"#
            );
            fs::create_dir_all(plugin_dir.join("src"))?;
            fs::write(plugin_dir.join("Cargo.toml"), cargo_toml)?;
            fs::write(plugin_dir.join("src").join("main.rs"), main_rs)?;
            ("cargo", vec!["run", "--quiet", "--release"])
        }
    };

    let args_toml: Vec<String> = args.iter().map(|a| format!("\"{a}\"")).collect();
    let plugin_toml = format!(
        r#"id = "{clean_id}"
name = "{clean_id}"
version = "0.1.0"
description = "Custom external arah-agent plugin ({clean_id})."
protocol = "arah-plugin-jsonrpc-v1"
command = "{command}"
args = [{}]
"#,
        args_toml.join(", ")
    );
    fs::write(plugin_dir.join("plugin.toml"), plugin_toml)?;
    Ok(plugin_dir)
}
