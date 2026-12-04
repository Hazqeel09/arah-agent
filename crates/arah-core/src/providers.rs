//! LLM provider abstraction:
//! - `MockProvider` (deterministic testing)
//! - `OpenAICompatibleProvider` (DeepSeek, OpenAI, OpenRouter, Gemini, Ollama, vLLM)
//! - `AnthropicProvider` (native Anthropic Messages API with `cache_control: ephemeral` on
//!   `StablePrefix` and native `tool_use` / `tool_result` blocks)
//! - Exponential backoff retry on transient HTTP 429 / 5xx (honoring `Retry-After`)
//! - Graceful malformed tool-call JSON recovery

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use arah_config::{ProviderConfig, user_config_path};
use arah_types::{ArahError, Result, ToolCallRequest};

use crate::pipeline::ToolSpec;
use crate::session::ChatMessage;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub content: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRequest>,
    pub finish_reason: String,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(&self, messages: &[ChatMessage], tools: &[ToolSpec])
    -> Result<ModelResponse>;
}

/// Deterministic scripted provider for unit, adversarial, and offline CI tests.
pub struct MockProvider {
    responses: Mutex<VecDeque<ModelResponse>>,
}

impl MockProvider {
    pub fn new(responses: Vec<ModelResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
        }
    }

    pub fn push_response(&self, resp: ModelResponse) {
        if let Ok(mut q) = self.responses.lock() {
            q.push_back(resp);
        }
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    async fn complete(
        &self,
        _messages: &[ChatMessage],
        _tools: &[ToolSpec],
    ) -> Result<ModelResponse> {
        let mut q = self
            .responses
            .lock()
            .map_err(|_| ArahError::Runtime("mock provider lock poisoned".into()))?;
        if let Some(resp) = q.pop_front() {
            Ok(resp)
        } else {
            Ok(ModelResponse {
                content: "Done.".to_string(),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_string(),
            })
        }
    }
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
}

pub fn parse_tool_arguments_recoverably(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(v) => v,
        Err(err) => {
            // Try stripping markdown code fences if an LLM wrapped JSON args in ```json ... ```
            let unfenced = trimmed
                .trim_start_matches("```json")
                .trim_start_matches("```")
                .trim_end_matches("```")
                .trim();
            if let Ok(v) = serde_json::from_str::<Value>(unfenced) {
                return v;
            }
            json!({
                "_raw_arguments": raw,
                "_parse_error": err.to_string(),
            })
        }
    }
}

/// Loads saved API keys from `~/.config/arah-agent/credentials.env` (honoring `XDG_CONFIG_HOME`).
pub fn load_saved_credentials_map() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(path) = user_config_path().and_then(|p| p.parent().map(|d| d.join("credentials.env")))
    else {
        return out;
    };
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_string();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if !key.is_empty() && !val.is_empty() {
                out.insert(key, val);
            }
        }
    }
    out
}

/// Resolves an API key in priority order: explicit override -> shell env -> `~/.config/arah-agent/credentials.env`.
pub fn resolve_api_key(env_key: &str, explicit: Option<&str>) -> Option<String> {
    if let Some(v) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(v.to_string());
    }
    if env_key.trim().is_empty() {
        return None;
    }
    if let Ok(v) = std::env::var(env_key)
        && !v.trim().is_empty()
    {
        return Some(v);
    }
    load_saved_credentials_map().remove(env_key)
}

/// Unified provider factory supporting `mock`, native `anthropic`, and OpenAI-compatible endpoints.
pub fn build_provider(
    cfg: &ProviderConfig,
    explicit_api_key: Option<String>,
) -> Result<Arc<dyn LlmProvider>> {
    match cfg.name.trim().to_ascii_lowercase().as_str() {
        "mock" => Ok(Arc::new(MockProvider::new(vec![]))),
        "anthropic" => Ok(Arc::new(AnthropicProvider::new_with_key(
            cfg.clone(),
            explicit_api_key,
        )?)),
        _ => Ok(Arc::new(OpenAICompatibleProvider::new_with_key(
            cfg.clone(),
            explicit_api_key,
        )?)),
    }
}

async fn send_with_backoff(
    max_retries: usize,
    base_delay_ms: u64,
    build_req: impl Fn() -> reqwest::RequestBuilder,
) -> Result<(reqwest::StatusCode, Value)> {
    let mut attempt = 0;
    loop {
        let resp = build_req()
            .send()
            .await
            .map_err(|e| ArahError::Runtime(format!("provider HTTP request failed: {e}")))?;
        let status = resp.status();
        let retry_after_s = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());

        if is_retryable_status(status) && attempt < max_retries {
            attempt += 1;
            let backoff_ms = retry_after_s
                .map(|s| s.saturating_mul(1000))
                .unwrap_or_else(|| base_delay_ms.saturating_mul(1_u64 << (attempt - 1)));
            tokio::time::sleep(Duration::from_millis(backoff_ms.min(10_000))).await;
            continue;
        }

        let payload: Value = resp
            .json()
            .await
            .map_err(|e| ArahError::Runtime(format!("invalid provider JSON ({status}): {e}")))?;
        return Ok((status, payload));
    }
}

/// OpenAI-compatible HTTP chat-completions provider (`rustls-tls`, zero OpenSSL deps)
/// with strict multi-turn `tool_calls`/`tool_call_id` wire encoding and 429/5xx backoff.
pub struct OpenAICompatibleProvider {
    client: reqwest::Client,
    config: ProviderConfig,
    explicit_api_key: Option<String>,
    max_retries: usize,
    retry_base_ms: u64,
}

impl OpenAICompatibleProvider {
    pub fn new(config: ProviderConfig) -> Result<Self> {
        Self::new_with_key(config, None)
    }

    pub fn new_with_key(config: ProviderConfig, explicit_api_key: Option<String>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs_f64(config.timeout_s.max(5.0)))
            .build()
            .map_err(|e| ArahError::Runtime(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            client,
            config,
            explicit_api_key,
            max_retries: 3,
            retry_base_ms: 250,
        })
    }

    pub fn with_retry_policy(mut self, max_retries: usize, retry_base_ms: u64) -> Self {
        self.max_retries = max_retries;
        self.retry_base_ms = retry_base_ms;
        self
    }
}

#[async_trait]
impl LlmProvider for OpenAICompatibleProvider {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<ModelResponse> {
        let api_key = resolve_api_key(&self.config.api_key_env, self.explicit_api_key.as_deref())
            .unwrap_or_default();
        if self.config.api_base.trim().is_empty() {
            return Err(ArahError::Config(
                "provider.api_base must be set for OpenAICompatibleProvider".into(),
            ));
        }
        let endpoint = format!(
            "{}/chat/completions",
            self.config.api_base.trim_end_matches('/')
        );

        let msgs_json: Vec<Value> = messages
            .iter()
            .map(|m| {
                if m.role == "assistant" && !m.tool_calls.is_empty() {
                    let tcs: Vec<Value> = m
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.call_id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments.to_string(),
                                }
                            })
                        })
                        .collect();
                    let content_val = if m.content.is_empty() {
                        Value::Null
                    } else {
                        Value::String(m.content.clone())
                    };
                    json!({
                        "role": "assistant",
                        "content": content_val,
                        "tool_calls": tcs,
                    })
                } else if m.role == "tool" {
                    let mut obj = json!({
                        "role": "tool",
                        "content": m.content,
                    });
                    if let Some(id) = &m.tool_call_id {
                        obj["tool_call_id"] = Value::String(id.clone());
                    }
                    if let Some(name) = &m.tool_name {
                        obj["name"] = Value::String(name.clone());
                    }
                    obj
                } else {
                    json!({"role": m.role, "content": m.content})
                }
            })
            .collect();
        let tools_json: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();

        let mut body = json!({
            "model": self.config.model,
            "messages": msgs_json,
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
        });
        if !tools_json.is_empty() {
            body["tools"] = Value::Array(tools_json);
        }

        let (status, payload) = send_with_backoff(self.max_retries, self.retry_base_ms, || {
            let mut req = self.client.post(&endpoint).json(&body);
            if !api_key.is_empty() {
                req = req.bearer_auth(&api_key);
            }
            req
        })
        .await?;

        if !status.is_success() {
            return Err(ArahError::Runtime(format!(
                "provider returned HTTP {status}: {payload}"
            )));
        }

        let choice = payload["choices"]
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| ArahError::Runtime("provider returned empty choices".into()))?;
        let msg = &choice["message"];
        let content = msg["content"].as_str().unwrap_or_default().to_string();
        let finish_reason = choice["finish_reason"]
            .as_str()
            .unwrap_or("stop")
            .to_string();

        let mut tool_calls = Vec::new();
        if let Some(arr) = msg["tool_calls"].as_array() {
            for (idx, tc) in arr.iter().enumerate() {
                let id = tc["id"]
                    .as_str()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("call_{idx}"));
                let name = tc["function"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let args_raw = tc["function"]["arguments"].as_str().unwrap_or("{}");
                let arguments = parse_tool_arguments_recoverably(args_raw);
                tool_calls.push(ToolCallRequest {
                    call_id: id,
                    name,
                    arguments,
                });
            }
        }

        Ok(ModelResponse {
            content,
            tool_calls,
            finish_reason,
        })
    }
}

/// Native Anthropic Messages API (`/v1/messages`) provider with ephemeral prompt caching
/// on `StablePrefix`, `tool_use` / `tool_result` multi-turn encoding, and 429/5xx backoff.
pub struct AnthropicProvider {
    client: reqwest::Client,
    config: ProviderConfig,
    explicit_api_key: Option<String>,
    max_retries: usize,
    retry_base_ms: u64,
}

impl AnthropicProvider {
    pub fn new_with_key(config: ProviderConfig, explicit_api_key: Option<String>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs_f64(config.timeout_s.max(5.0)))
            .build()
            .map_err(|e| ArahError::Runtime(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            client,
            config,
            explicit_api_key,
            max_retries: 3,
            retry_base_ms: 250,
        })
    }

    pub fn with_retry_policy(mut self, max_retries: usize, retry_base_ms: u64) -> Self {
        self.max_retries = max_retries;
        self.retry_base_ms = retry_base_ms;
        self
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<ModelResponse> {
        let api_key = resolve_api_key(&self.config.api_key_env, self.explicit_api_key.as_deref())
            .unwrap_or_default();
        let base = if self.config.api_base.trim().is_empty() {
            "https://api.anthropic.com/v1"
        } else {
            self.config.api_base.trim_end_matches('/')
        };
        let endpoint = format!("{base}/messages");

        let mut system_blocks = Vec::new();
        let mut api_messages: Vec<(String, Vec<Value>)> = Vec::new();

        let push_blocks =
            |out: &mut Vec<(String, Vec<Value>)>, role: &str, mut blocks: Vec<Value>| {
                if blocks.is_empty() {
                    return;
                }
                if let Some((last_role, last_blocks)) = out.last_mut()
                    && last_role == role
                {
                    last_blocks.append(&mut blocks);
                } else {
                    out.push((role.to_string(), blocks));
                }
            };

        for m in messages {
            if m.role == "system" {
                let mut block = json!({"type": "text", "text": m.content});
                if self.config.enable_prompt_cache && system_blocks.is_empty() {
                    block["cache_control"] = json!({"type": "ephemeral"});
                }
                system_blocks.push(block);
                continue;
            }
            if m.role == "tool" {
                push_blocks(
                    &mut api_messages,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": m.tool_call_id.as_deref().unwrap_or("call_0"),
                        "content": m.content,
                    })],
                );
                continue;
            }

            if m.role == "assistant" && !m.tool_calls.is_empty() {
                let mut blocks = Vec::new();
                if !m.content.is_empty() {
                    blocks.push(json!({"type": "text", "text": m.content}));
                }
                for tc in &m.tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": tc.call_id,
                        "name": tc.name,
                        "input": tc.arguments,
                    }));
                }
                push_blocks(&mut api_messages, "assistant", blocks);
            } else {
                let role = if m.role == "assistant" {
                    "assistant"
                } else {
                    "user"
                };
                push_blocks(
                    &mut api_messages,
                    role,
                    vec![json!({"type": "text", "text": m.content})],
                );
            }
        }

        let api_messages_json: Vec<Value> = api_messages
            .into_iter()
            .map(|(role, blocks)| {
                if blocks.len() == 1
                    && blocks[0]["type"] == "text"
                    && let Some(text) = blocks[0]["text"].as_str()
                {
                    json!({"role": role, "content": text})
                } else {
                    json!({"role": role, "content": blocks})
                }
            })
            .collect();

        let tools_json: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();

        let mut body = json!({
            "model": self.config.model,
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
            "messages": api_messages_json,
        });
        if !system_blocks.is_empty() {
            body["system"] = Value::Array(system_blocks);
        }
        if !tools_json.is_empty() {
            body["tools"] = Value::Array(tools_json);
        }

        let (status, payload) = send_with_backoff(self.max_retries, self.retry_base_ms, || {
            let mut req = self
                .client
                .post(&endpoint)
                .header("anthropic-version", "2023-06-01")
                .json(&body);
            if !api_key.is_empty() {
                req = req.header("x-api-key", &api_key);
            }
            req
        })
        .await?;

        if !status.is_success() {
            return Err(ArahError::Runtime(format!(
                "Anthropic provider returned HTTP {status}: {payload}"
            )));
        }

        let mut text_parts = Vec::new();
        let mut tool_calls = Vec::new();
        if let Some(blocks) = payload["content"].as_array() {
            for b in blocks {
                match b["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = b["text"].as_str() {
                            text_parts.push(t.to_string());
                        }
                    }
                    Some("tool_use") => {
                        tool_calls.push(ToolCallRequest {
                            call_id: b["id"].as_str().unwrap_or("toolu_0").to_string(),
                            name: b["name"].as_str().unwrap_or_default().to_string(),
                            arguments: b["input"].clone(),
                        });
                    }
                    _ => {}
                }
            }
        }
        let finish_reason = payload["stop_reason"]
            .as_str()
            .unwrap_or("end_turn")
            .to_string();

        Ok(ModelResponse {
            content: text_parts.join("\n"),
            tool_calls,
            finish_reason,
        })
    }
}
