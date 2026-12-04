//! LLM provider abstraction (`MockProvider` + `OpenAICompatibleProvider` over `reqwest`).

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use arah_config::ProviderConfig;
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

/// OpenAI-compatible HTTP chat-completions provider (`rustls-tls`, zero OpenSSL deps).
pub struct OpenAICompatibleProvider {
    client: reqwest::Client,
    config: ProviderConfig,
    explicit_api_key: Option<String>,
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
        })
    }
}

#[async_trait]
impl LlmProvider for OpenAICompatibleProvider {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<ModelResponse> {
        let api_key = self
            .explicit_api_key
            .clone()
            .or_else(|| std::env::var(&self.config.api_key_env).ok())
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
                            serde_json::json!({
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
                    serde_json::json!({
                        "role": "assistant",
                        "content": content_val,
                        "tool_calls": tcs,
                    })
                } else if m.role == "tool" {
                    let mut obj = serde_json::json!({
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
                    serde_json::json!({"role": m.role, "content": m.content})
                }
            })
            .collect();
        let tools_json: Vec<Value> = tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();

        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": msgs_json,
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
        });
        if !tools_json.is_empty() {
            body["tools"] = Value::Array(tools_json);
        }

        let mut req = self.client.post(&endpoint).json(&body);
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ArahError::Runtime(format!("provider HTTP request failed: {e}")))?;
        let status = resp.status();
        let payload: Value = resp
            .json()
            .await
            .map_err(|e| ArahError::Runtime(format!("invalid provider JSON ({status}): {e}")))?;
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
            for tc in arr {
                let id = tc["id"].as_str().unwrap_or("call_0").to_string();
                let name = tc["function"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let args_raw = tc["function"]["arguments"].as_str().unwrap_or("{}");
                let arguments: Value =
                    serde_json::from_str(args_raw).unwrap_or_else(|_| serde_json::json!({}));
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
