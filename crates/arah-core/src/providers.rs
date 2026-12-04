//! LLM provider abstraction:
//! - `MockProvider` (deterministic testing with optional chunked stream simulation)
//! - `OpenAICompatibleProvider` (DeepSeek-R1/V3.2 with `reasoning_content` preservation,
//!   OpenAI, OpenRouter, Gemini, Ollama, vLLM — supporting both JSON and incremental SSE streaming)
//! - `AnthropicProvider` (native `/v1/messages` with 3-breakpoint prompt caching on `system`,
//!   `tools.last()`, and rolling last `user`/`tool_result`, plus signed `thinking` preservation)
//! - Exponential backoff retry on transient HTTP 429 / 5xx (honoring `Retry-After`)
//! - Cross-provider context-overflow classifier (`is_context_overflow_error`)
//! - Cooperative `AbortSignal` (`watch::Receiver<bool>`) for mid-stream TTSR & Ctrl-C cancellation
//! - Graceful malformed tool-call JSON recovery & token/cache usage accounting

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use arah_config::{ProviderConfig, user_config_path};
use arah_types::{ArahError, Result, ToolCallRequest};

use crate::pipeline::ToolSpec;
use crate::session::ChatMessage;

/// Token & prompt-cache usage telemetry returned by providers and accumulated across turns.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub estimated_cost_usd: f64,
}

impl TokenUsage {
    pub fn accumulate(&mut self, other: &TokenUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.estimated_cost_usd += other.estimated_cost_usd;
    }

    /// Estimates USD cost using blended standard + cache-read (`0.1x`) / cache-write (`1.25x`) rates.
    pub fn estimate_cost(
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        input_per_million: f64,
        output_per_million: f64,
    ) -> f64 {
        let m = 1_000_000.0;
        let inp = (input_tokens as f64 / m) * input_per_million;
        let out = (output_tokens as f64 / m) * output_per_million;
        let cr = (cache_read_tokens as f64 / m) * (input_per_million * 0.1);
        let cw = (cache_write_tokens as f64 / m) * (input_per_million * 1.25);
        inp + out + cr + cw
    }
}

/// Real-time streaming delta event emitted during `complete_streaming`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCallDelta {
        index: usize,
        name: Option<String>,
        args_delta: String,
    },
}

pub type AbortSignal = watch::Receiver<bool>;
pub type StreamSink = Arc<dyn Fn(StreamEvent) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub content: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRequest>,
    pub finish_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    #[serde(default)]
    pub usage: TokenUsage,
}

impl ModelResponse {
    pub fn text_only(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            tool_calls: Vec::new(),
            finish_reason: "stop".to_string(),
            reasoning_content: None,
            thinking_signature: None,
            usage: TokenUsage::default(),
        }
    }
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(&self, messages: &[ChatMessage], tools: &[ToolSpec])
    -> Result<ModelResponse>;

    /// Streaming completion with incremental delta callbacks and cooperative abort racing.
    /// Providers with native SSE streaming override this; default delegates to `complete`.
    async fn complete_streaming(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        on_event: Option<StreamSink>,
        mut abort: Option<AbortSignal>,
    ) -> Result<ModelResponse> {
        let resp = if let Some(ref mut sig) = abort {
            if *sig.borrow() {
                return Err(ArahError::Runtime("generation aborted before start".into()));
            }
            tokio::select! {
                biased;
                _ = sig.changed() => {
                    return Err(ArahError::Runtime("generation aborted".into()));
                }
                res = self.complete(messages, tools) => res?,
            }
        } else {
            self.complete(messages, tools).await?
        };

        if let Some(sink) = &on_event {
            if let Some(r) = &resp.reasoning_content
                && !r.is_empty()
            {
                sink(StreamEvent::ThinkingDelta(r.clone()));
            }
            if !resp.content.is_empty() {
                sink(StreamEvent::TextDelta(resp.content.clone()));
            }
        }
        Ok(resp)
    }
}

/// Incremental SSE frame decoder handling `\r\n` split across arbitrary TCP/HTTP chunk
/// boundaries without false blank-line dispatches (inspired by `prime-agent/crates/pa-ai`).
#[derive(Debug, Default)]
pub struct SseDecoder {
    buf: String,
    data_lines: Vec<String>,
    pending_cr: bool,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds raw UTF-8 chunk bytes and returns any completed SSE `data:` event payloads.
    pub fn push_chunk(&mut self, chunk: &str) -> Vec<String> {
        let mut events = Vec::new();
        for ch in chunk.chars() {
            if self.pending_cr {
                self.pending_cr = false;
                if ch == '\n' {
                    continue;
                }
            }
            if ch == '\r' {
                self.pending_cr = true;
                let line = std::mem::take(&mut self.buf);
                self.handle_line(&line, &mut events);
            } else if ch == '\n' {
                let line = std::mem::take(&mut self.buf);
                self.handle_line(&line, &mut events);
            } else {
                self.buf.push(ch);
            }
        }
        events
    }

    /// Flushes any trailing buffered event at EOF.
    pub fn finish(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            self.handle_line(&line, &mut events);
        }
        if !self.data_lines.is_empty() {
            events.push(self.data_lines.join("\n"));
            self.data_lines.clear();
        }
        events
    }

    fn handle_line(&mut self, line: &str, events: &mut Vec<String>) {
        if line.is_empty() {
            if !self.data_lines.is_empty() {
                events.push(self.data_lines.join("\n"));
                self.data_lines.clear();
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let trimmed = rest.strip_prefix(' ').unwrap_or(rest);
            self.data_lines.push(trimmed.to_string());
        }
    }
}

static OVERFLOW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(context_length_exceeded|maximum context length|prompt is too long|input is too long|exceeds the context window|exceeds model context|request too large|http 413|status[: ]+413|too many tokens|token limit exceeded|reduce the length of the messages)",
    )
    .expect("valid overflow regex")
});

static RATE_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(rate[_ ]limit|too many requests|http 429|tokens per min|requests per min|throttl)",
    )
    .expect("valid rate limit regex")
});

/// Cross-provider context-overflow classifier (HTTP 413 / OpenAI / Anthropic / DeepSeek /
/// Gemini / vLLM), explicitly filtering out rate-limit/throttling false positives.
pub fn is_context_overflow_error(err_msg: &str) -> bool {
    if RATE_LIMIT_RE.is_match(err_msg) {
        return false;
    }
    OVERFLOW_RE.is_match(err_msg)
}

/// Deterministic scripted provider for unit, adversarial, and offline CI tests.
pub struct MockProvider {
    responses: Mutex<VecDeque<ModelResponse>>,
    stream_chunk_size: usize,
}

impl MockProvider {
    pub fn new(responses: Vec<ModelResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            stream_chunk_size: 0,
        }
    }

    /// Simulates incremental streaming chunks of `chunk_chars` characters per event (for mid-stream TTSR tests).
    pub fn with_stream_chunks(mut self, chunk_chars: usize) -> Self {
        self.stream_chunk_size = chunk_chars;
        self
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
            Ok(ModelResponse::text_only("Done."))
        }
    }

    async fn complete_streaming(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        on_event: Option<StreamSink>,
        abort: Option<AbortSignal>,
    ) -> Result<ModelResponse> {
        let resp = self.complete(messages, tools).await?;
        if let Some(sink) = &on_event {
            if let Some(r) = &resp.reasoning_content
                && !r.is_empty()
            {
                sink(StreamEvent::ThinkingDelta(r.clone()));
                if abort.as_ref().is_some_and(|s| *s.borrow()) {
                    return Err(ArahError::Runtime("generation aborted mid-stream".into()));
                }
            }
            if self.stream_chunk_size > 0 && !resp.content.is_empty() {
                let chars: Vec<char> = resp.content.chars().collect();
                for chunk in chars.chunks(self.stream_chunk_size) {
                    if abort.as_ref().is_some_and(|s| *s.borrow()) {
                        return Err(ArahError::Runtime("generation aborted mid-stream".into()));
                    }
                    let piece: String = chunk.iter().collect();
                    sink(StreamEvent::TextDelta(piece));
                    tokio::task::yield_now().await;
                    if abort.as_ref().is_some_and(|s| *s.borrow()) {
                        return Err(ArahError::Runtime("generation aborted mid-stream".into()));
                    }
                }
            } else if !resp.content.is_empty() {
                sink(StreamEvent::TextDelta(resp.content.clone()));
            }
        }
        Ok(resp)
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

async fn send_raw_with_backoff(
    max_retries: usize,
    base_delay_ms: u64,
    build_req: impl Fn() -> reqwest::RequestBuilder,
) -> Result<reqwest::Response> {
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
        return Ok(resp);
    }
}

async fn send_with_backoff(
    max_retries: usize,
    base_delay_ms: u64,
    build_req: impl Fn() -> reqwest::RequestBuilder,
) -> Result<(reqwest::StatusCode, Value)> {
    let resp = send_raw_with_backoff(max_retries, base_delay_ms, build_req).await?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .map_err(|e| ArahError::Runtime(format!("invalid provider JSON ({status}): {e}")))?;
    Ok((status, payload))
}

/// OpenAI-compatible HTTP chat-completions provider (`rustls-tls`, zero OpenSSL deps)
/// with strict multi-turn `tool_calls`/`tool_call_id`, `reasoning_content` preservation
/// (DeepSeek-R1/V3.2), incremental SSE streaming, cooperative abort, and 429/5xx backoff.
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

    fn build_request_body(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        stream: bool,
    ) -> Value {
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
                    let mut obj = json!({
                        "role": "assistant",
                        "content": content_val,
                        "tool_calls": tcs,
                    });
                    if let Some(rc) = &m.reasoning_content {
                        obj["reasoning_content"] = Value::String(rc.clone());
                    }
                    obj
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
                    let mut obj = json!({"role": m.role, "content": m.content});
                    if m.role == "assistant"
                        && let Some(rc) = &m.reasoning_content
                    {
                        obj["reasoning_content"] = Value::String(rc.clone());
                    }
                    obj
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
        if stream {
            body["stream"] = Value::Bool(true);
            body["stream_options"] = json!({"include_usage": true});
        }
        body
    }

    fn parse_openai_usage(payload: &Value) -> TokenUsage {
        let u = &payload["usage"];
        if !u.is_object() {
            return TokenUsage::default();
        }
        let input_tokens = u["prompt_tokens"].as_u64().unwrap_or(0);
        let output_tokens = u["completion_tokens"].as_u64().unwrap_or(0);
        let cache_read_tokens = u["prompt_cache_hit_tokens"]
            .as_u64()
            .or_else(|| u["prompt_tokens_details"]["cached_tokens"].as_u64())
            .unwrap_or(0);
        let estimated_cost_usd =
            TokenUsage::estimate_cost(input_tokens, output_tokens, cache_read_tokens, 0, 1.0, 4.0);
        TokenUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens: 0,
            estimated_cost_usd,
        }
    }

    fn parse_non_streaming_payload(payload: &Value) -> Result<ModelResponse> {
        let choice = payload["choices"]
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| ArahError::Runtime("provider returned empty choices".into()))?;
        let msg = &choice["message"];
        let content = msg["content"].as_str().unwrap_or_default().to_string();
        let reasoning_content = msg["reasoning_content"]
            .as_str()
            .or_else(|| msg["reasoning"].as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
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
            reasoning_content,
            thinking_signature: None,
            usage: Self::parse_openai_usage(payload),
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
        let body = self.build_request_body(messages, tools, false);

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
        Self::parse_non_streaming_payload(&payload)
    }

    async fn complete_streaming(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        on_event: Option<StreamSink>,
        mut abort: Option<AbortSignal>,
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
        let want_stream = on_event.is_some();
        let body = self.build_request_body(messages, tools, want_stream);

        let mut resp = send_raw_with_backoff(self.max_retries, self.retry_base_ms, || {
            let mut req = self.client.post(&endpoint).json(&body);
            if !api_key.is_empty() {
                req = req.bearer_auth(&api_key);
            }
            req
        })
        .await?;

        let status = resp.status();
        if !status.is_success() {
            let err_text = resp.text().await.unwrap_or_default();
            return Err(ArahError::Runtime(format!(
                "provider returned HTTP {status}: {err_text}"
            )));
        }

        let is_sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

        if !is_sse {
            let payload: Value = resp.json().await.map_err(|e| {
                ArahError::Runtime(format!("invalid provider JSON ({status}): {e}"))
            })?;
            let parsed = Self::parse_non_streaming_payload(&payload)?;
            if let Some(sink) = &on_event {
                if let Some(r) = &parsed.reasoning_content {
                    sink(StreamEvent::ThinkingDelta(r.clone()));
                }
                if !parsed.content.is_empty() {
                    sink(StreamEvent::TextDelta(parsed.content.clone()));
                }
            }
            return Ok(parsed);
        }

        let mut decoder = SseDecoder::new();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut finish_reason = "stop".to_string();
        let mut usage = TokenUsage::default();
        // index -> (id, name, raw_args)
        let mut tc_acc: BTreeMap<usize, (String, String, String)> = BTreeMap::new();

        let process_data =
            |data: &str,
             content: &mut String,
             reasoning: &mut String,
             finish_reason: &mut String,
             usage: &mut TokenUsage,
             tc_acc: &mut BTreeMap<usize, (String, String, String)>| {
                let trimmed = data.trim();
                if trimmed.is_empty() || trimmed == "[DONE]" {
                    return;
                }
                let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
                    return;
                };
                if ev["usage"].is_object() {
                    *usage = Self::parse_openai_usage(&ev);
                }
                if let Some(choice) = ev["choices"].as_array().and_then(|a| a.first()) {
                    if let Some(fr) = choice["finish_reason"].as_str() {
                        *finish_reason = fr.to_string();
                    }
                    let delta = &choice["delta"];
                    if let Some(rc) = delta["reasoning_content"]
                        .as_str()
                        .or_else(|| delta["reasoning"].as_str())
                        && !rc.is_empty()
                    {
                        reasoning.push_str(rc);
                        if let Some(sink) = &on_event {
                            sink(StreamEvent::ThinkingDelta(rc.to_string()));
                        }
                    }
                    if let Some(txt) = delta["content"].as_str()
                        && !txt.is_empty()
                    {
                        content.push_str(txt);
                        if let Some(sink) = &on_event {
                            sink(StreamEvent::TextDelta(txt.to_string()));
                        }
                    }
                    if let Some(tcs) = delta["tool_calls"].as_array() {
                        for tc in tcs {
                            let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                            let entry = tc_acc.entry(idx).or_insert_with(|| {
                                (format!("call_{idx}"), String::new(), String::new())
                            });
                            if let Some(id) = tc["id"].as_str()
                                && !id.is_empty()
                            {
                                entry.0 = id.to_string();
                            }
                            let mut name_delta = None;
                            if let Some(n) = tc["function"]["name"].as_str()
                                && !n.is_empty()
                            {
                                entry.1.push_str(n);
                                name_delta = Some(n.to_string());
                            }
                            let args_delta = tc["function"]["arguments"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string();
                            if !args_delta.is_empty() {
                                entry.2.push_str(&args_delta);
                            }
                            if let Some(sink) = &on_event
                                && (name_delta.is_some() || !args_delta.is_empty())
                            {
                                sink(StreamEvent::ToolCallDelta {
                                    index: idx,
                                    name: name_delta,
                                    args_delta,
                                });
                            }
                        }
                    }
                }
            };

        loop {
            let next_chunk = if let Some(ref mut sig) = abort {
                if *sig.borrow() {
                    return Err(ArahError::Runtime("generation aborted mid-stream".into()));
                }
                tokio::select! {
                    biased;
                    _ = sig.changed() => {
                        return Err(ArahError::Runtime("generation aborted mid-stream".into()));
                    }
                    c = resp.chunk() => c,
                }
            } else {
                resp.chunk().await
            };

            let maybe_bytes = next_chunk
                .map_err(|e| ArahError::Runtime(format!("SSE stream read failed: {e}")))?;
            let Some(bytes) = maybe_bytes else {
                break;
            };
            let text = String::from_utf8_lossy(&bytes);
            for ev_data in decoder.push_chunk(&text) {
                process_data(
                    &ev_data,
                    &mut content,
                    &mut reasoning,
                    &mut finish_reason,
                    &mut usage,
                    &mut tc_acc,
                );
                if abort.as_ref().is_some_and(|s| *s.borrow()) {
                    return Err(ArahError::Runtime("generation aborted mid-stream".into()));
                }
            }
        }

        for ev_data in decoder.finish() {
            process_data(
                &ev_data,
                &mut content,
                &mut reasoning,
                &mut finish_reason,
                &mut usage,
                &mut tc_acc,
            );
        }

        let tool_calls: Vec<ToolCallRequest> = tc_acc
            .into_values()
            .map(|(call_id, name, raw_args)| ToolCallRequest {
                call_id,
                name,
                arguments: parse_tool_arguments_recoverably(&raw_args),
            })
            .collect();

        Ok(ModelResponse {
            content,
            tool_calls,
            finish_reason,
            reasoning_content: if reasoning.is_empty() {
                None
            } else {
                Some(reasoning)
            },
            thinking_signature: None,
            usage,
        })
    }
}

/// Native Anthropic Messages API (`/v1/messages`) provider with **3-breakpoint** ephemeral
/// prompt caching (`system`, `tools.last()`, and rolling last `user`/`tool_result` block),
/// signed `thinking` preservation, `tool_use` / `tool_result` multi-turn encoding, usage
/// accounting, and 429/5xx backoff.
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
                // Cache Breakpoint #1: StablePrefix system block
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

            if m.role == "assistant" {
                let mut blocks = Vec::new();
                if let (Some(thinking), Some(sig)) = (&m.reasoning_content, &m.thinking_signature)
                    && !thinking.is_empty()
                    && !sig.is_empty()
                {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": thinking,
                        "signature": sig,
                    }));
                }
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
                push_blocks(
                    &mut api_messages,
                    "user",
                    vec![json!({"type": "text", "text": m.content})],
                );
            }
        }

        // Cache Breakpoint #3: Rolling last user/tool_result content block (stabilizes multi-turn prefix)
        if self.config.enable_prompt_cache
            && let Some((_, last_blocks)) = api_messages.iter_mut().rev().find(|(r, _)| r == "user")
            && let Some(last_block) = last_blocks.last_mut()
            && let Some(obj) = last_block.as_object_mut()
        {
            obj.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }

        let api_messages_json: Vec<Value> = api_messages
            .into_iter()
            .map(|(role, blocks)| {
                if blocks.len() == 1
                    && blocks[0]["type"] == "text"
                    && blocks[0].get("cache_control").is_none()
                    && let Some(text) = blocks[0]["text"].as_str()
                {
                    json!({"role": role, "content": text})
                } else {
                    json!({"role": role, "content": blocks})
                }
            })
            .collect();

        let mut tools_json: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();

        // Cache Breakpoint #2: Final tool definition caches the entire tool catalog prefix
        if self.config.enable_prompt_cache
            && let Some(last_tool) = tools_json.last_mut()
            && let Some(obj) = last_tool.as_object_mut()
        {
            obj.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }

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
        let mut thinking_parts = Vec::new();
        let mut thinking_signature = None;
        let mut tool_calls = Vec::new();
        if let Some(blocks) = payload["content"].as_array() {
            for b in blocks {
                match b["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = b["text"].as_str() {
                            text_parts.push(t.to_string());
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = b["thinking"].as_str() {
                            thinking_parts.push(t.to_string());
                        }
                        if let Some(sig) = b["signature"].as_str()
                            && !sig.is_empty()
                        {
                            thinking_signature = Some(sig.to_string());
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

        let u = &payload["usage"];
        let usage = if u.is_object() {
            let input_tokens = u["input_tokens"].as_u64().unwrap_or(0);
            let output_tokens = u["output_tokens"].as_u64().unwrap_or(0);
            let cache_read_tokens = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
            let cache_write_tokens = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
            let estimated_cost_usd = TokenUsage::estimate_cost(
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                3.0,
                15.0,
            );
            TokenUsage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                estimated_cost_usd,
            }
        } else {
            TokenUsage::default()
        };

        Ok(ModelResponse {
            content: text_parts.join("\n"),
            tool_calls,
            finish_reason,
            reasoning_content: if thinking_parts.is_empty() {
                None
            } else {
                Some(thinking_parts.join("\n"))
            },
            thinking_signature,
            usage,
        })
    }
}
