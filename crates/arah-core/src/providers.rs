//! LLM provider abstraction:
//! - `MockProvider` (deterministic testing with optional chunked stream simulation)
//! - `OpenAICompatibleProvider` (DeepSeek-R1/V3.2 with `reasoning_content` preservation,
//!   OpenAI, OpenRouter, Gemini, Ollama, vLLM — JSON & UTF-8-safe incremental SSE streaming)
//! - `AnthropicProvider` (native `/v1/messages` with **3-breakpoint** prompt caching,
//!   signed `thinking` preservation, AND native Anthropic SSE streaming: `message_start`,
//!   `content_block_start`, `content_block_delta`, `content_block_stop`, `message_delta`, `message_stop`)
//! - UTF-8 multibyte-chunk-safe `SseDecoder` with `event:` + `data:` parsing
//! - Silent stream-drop & in-stream error detection
//! - Exponential backoff retry on transient HTTP 429 / 5xx honoring `Retry-After` & `AbortSignal`
//! - Cross-provider context-overflow classifier (`is_context_overflow_error`)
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
    /// `true` for OpenAI/DeepSeek/OpenRouter where `input_tokens` (`prompt_tokens`) ALREADY
    /// includes `cache_read_tokens`; `false` for Anthropic where `input_tokens` is uncached only.
    #[serde(default)]
    pub input_includes_cached: bool,
}

/// Model pricing & context-window catalog (per 1M tokens, USD) with optional long-context tier.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub input_per_m: f64,
    pub cached_input_per_m: f64,
    pub cache_write_per_m: f64,
    pub output_per_m: f64,
    pub long_context_above: Option<u64>,
    pub long_input_per_m: Option<f64>,
    pub long_output_per_m: Option<f64>,
    pub context_window: usize,
}

fn matches_pricing_family(leaf: &str, family: &str) -> bool {
    leaf == family
        || leaf
            .strip_prefix(family)
            .is_some_and(|rest| rest.starts_with(['-', '_', '.', ':']))
}

/// Looks up accurate per-model pricing & context window (returns `None` for unknown custom models
/// or local/BYOS providers so resource meters never fabricate fake charges).
pub fn lookup_model_pricing(provider_name: &str, model: &str) -> Option<ModelPricing> {
    let p = provider_name.trim().to_ascii_lowercase();
    let base = p.split('/').next().unwrap_or(&p).trim();
    if base == "ollama"
        || base == "mock"
        || base.starts_with("sub:")
        || matches!(
            base,
            "antigravity"
                | "agy"
                | "codex"
                | "codex-sub"
                | "kimi-sub"
                | "kimi-code"
                | "claude-sub"
                | "claude-cli"
                | "opencode"
                | "opencode-sub"
                | "opencode-cli"
                | "acp"
        )
    {
        return None;
    }
    let m = model
        .trim()
        .to_ascii_lowercase()
        .rsplit(['/', ':'])
        .next()
        .unwrap_or("")
        .to_string();
    let m_dash = m.replace('.', "-");
    if m_dash.contains("claude-opus-4-6")
        || m_dash.contains("claude-opus-4-5")
        || m_dash.contains("claude-opus-5")
    {
        return Some(ModelPricing {
            input_per_m: 5.0,
            cached_input_per_m: 0.50,
            cache_write_per_m: 6.25,
            output_per_m: 25.0,
            long_context_above: Some(200_000),
            long_input_per_m: Some(10.0),
            long_output_per_m: Some(37.5),
            context_window: 1_000_000,
        });
    }
    if m_dash.contains("claude-opus") {
        return Some(ModelPricing {
            input_per_m: 15.0,
            cached_input_per_m: 1.50,
            cache_write_per_m: 18.75,
            output_per_m: 75.0,
            long_context_above: Some(200_000),
            long_input_per_m: Some(30.0),
            long_output_per_m: Some(112.5),
            context_window: 200_000,
        });
    }
    if m_dash.contains("claude-sonnet") {
        return Some(ModelPricing {
            input_per_m: 3.0,
            cached_input_per_m: 0.30,
            cache_write_per_m: 3.75,
            output_per_m: 15.0,
            long_context_above: Some(200_000),
            long_input_per_m: Some(6.0),
            long_output_per_m: Some(22.5),
            context_window: 200_000,
        });
    }
    if m_dash.contains("claude-haiku") {
        return Some(ModelPricing {
            input_per_m: 0.80,
            cached_input_per_m: 0.08,
            cache_write_per_m: 1.00,
            output_per_m: 4.0,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 200_000,
        });
    }
    if m_dash.contains("deepseek-flash") || m_dash.contains("deepseek-v4") {
        return Some(ModelPricing {
            input_per_m: 0.27,
            cached_input_per_m: 0.07,
            cache_write_per_m: 0.27,
            output_per_m: 1.10,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 1_048_576,
        });
    }
    if m_dash.contains("deepseek-reasoner") || m_dash.contains("deepseek-r1") {
        return Some(ModelPricing {
            input_per_m: 0.55,
            cached_input_per_m: 0.14,
            cache_write_per_m: 0.55,
            output_per_m: 2.19,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 128_000,
        });
    }
    if m_dash.contains("deepseek") {
        return Some(ModelPricing {
            input_per_m: 0.27,
            cached_input_per_m: 0.07,
            cache_write_per_m: 0.27,
            output_per_m: 1.10,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 128_000,
        });
    }
    // Check `nano` / `mini` variants BEFORE flagship `gpt-5` / `gpt-4` / `o3` / `o4`!
    if (m_dash.contains("gpt-5") && m_dash.contains("nano"))
        || (m_dash.contains("gpt-") && m_dash.contains("nano"))
    {
        return Some(ModelPricing {
            input_per_m: 0.05,
            cached_input_per_m: 0.005,
            cache_write_per_m: 0.05,
            output_per_m: 0.40,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 400_000,
        });
    }
    if (m_dash.contains("gpt-5") || m_dash.contains("gpt-6")) && m_dash.contains("mini") {
        return Some(ModelPricing {
            input_per_m: 0.25,
            cached_input_per_m: 0.025,
            cache_write_per_m: 0.25,
            output_per_m: 2.00,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 400_000,
        });
    }
    if m_dash.contains("gpt-4-1-mini")
        || m_dash.contains("gpt-4o-mini")
        || m_dash.contains("o4-mini")
        || m_dash.contains("o3-mini")
    {
        return Some(ModelPricing {
            input_per_m: 0.40,
            cached_input_per_m: 0.10,
            cache_write_per_m: 0.40,
            output_per_m: 1.60,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 200_000,
        });
    }
    if m_dash.contains("gpt-5") || m_dash.contains("gpt-6") {
        return Some(ModelPricing {
            input_per_m: 1.25,
            cached_input_per_m: 0.125,
            cache_write_per_m: 1.25,
            output_per_m: 10.0,
            long_context_above: Some(272_000),
            long_input_per_m: Some(2.50),
            long_output_per_m: Some(15.0),
            context_window: 400_000,
        });
    }
    if m_dash.contains("gpt-4")
        || matches_pricing_family(&m_dash, "o3")
        || matches_pricing_family(&m_dash, "o4")
    {
        return Some(ModelPricing {
            input_per_m: 2.0,
            cached_input_per_m: 0.50,
            cache_write_per_m: 2.0,
            output_per_m: 8.0,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 200_000,
        });
    }
    // Check `flash` BEFORE flagship `gemini-3` / `gemini-4`!
    if m_dash.contains("gemini") && m_dash.contains("flash") {
        return Some(ModelPricing {
            input_per_m: 0.15,
            cached_input_per_m: 0.0375,
            cache_write_per_m: 0.15,
            output_per_m: 0.60,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 1_000_000,
        });
    }
    if m_dash.contains("gemini-2-5-pro")
        || m_dash.contains("gemini-3")
        || m_dash.contains("gemini-4")
    {
        return Some(ModelPricing {
            input_per_m: 1.25,
            cached_input_per_m: 0.31,
            cache_write_per_m: 1.25,
            output_per_m: 10.0,
            long_context_above: Some(200_000),
            long_input_per_m: Some(2.50),
            long_output_per_m: Some(15.0),
            context_window: 1_000_000,
        });
    }
    if m_dash.contains("gemini") {
        return Some(ModelPricing {
            input_per_m: 0.15,
            cached_input_per_m: 0.0375,
            cache_write_per_m: 0.15,
            output_per_m: 0.60,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 1_000_000,
        });
    }
    if m_dash.contains("kimi") || m_dash.contains("moonshot") {
        return Some(ModelPricing {
            input_per_m: 0.60,
            cached_input_per_m: 0.15,
            cache_write_per_m: 0.60,
            output_per_m: 2.50,
            long_context_above: None,
            long_input_per_m: None,
            long_output_per_m: None,
            context_window: 256_000,
        });
    }
    None
}

impl TokenUsage {
    /// Total prompt tokens processed (never double-counting `cache_read_tokens` for OpenAI/DeepSeek
    /// and always including `cache_read_tokens + cache_write_tokens` for Anthropic!).
    pub fn effective_prompt_tokens(&self) -> u64 {
        if self.input_includes_cached {
            self.input_tokens.max(self.cache_read_tokens)
        } else {
            self.input_tokens
                .saturating_add(self.cache_read_tokens)
                .saturating_add(self.cache_write_tokens)
        }
    }

    /// Prompt cache hit ratio in `[0, 100]` percent.
    pub fn cache_hit_pct(&self) -> u64 {
        let total = self.effective_prompt_tokens();
        self.cache_read_tokens
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0)
            .min(100)
    }

    pub fn accumulate(&mut self, other: &TokenUsage) {
        let self_empty = self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_write_tokens == 0;
        let other_nonempty = other.input_tokens > 0
            || other.output_tokens > 0
            || other.cache_read_tokens > 0
            || other.cache_write_tokens > 0;
        if self_empty && other_nonempty {
            self.input_includes_cached = other.input_includes_cached;
        }
        let add_input = if self.input_includes_cached == other.input_includes_cached {
            other.input_tokens
        } else if self.input_includes_cached {
            other
                .input_tokens
                .saturating_add(other.cache_read_tokens)
                .saturating_add(other.cache_write_tokens)
        } else {
            other
                .input_tokens
                .saturating_sub(other.cache_read_tokens)
                .saturating_sub(other.cache_write_tokens)
        };
        self.input_tokens = self.input_tokens.saturating_add(add_input);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        if !self.estimated_cost_usd.is_finite() || self.estimated_cost_usd < 0.0 {
            self.estimated_cost_usd = 0.0;
        }
        if other.estimated_cost_usd.is_finite() && other.estimated_cost_usd > 0.0 {
            self.estimated_cost_usd += other.estimated_cost_usd;
        }
    }

    /// Estimates USD cost for Anthropic-style usage where `input_tokens` excludes cached tokens.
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

    /// Accurate USD cost honoring long-context tier switching (including 2x Anthropic long-context
    /// cache rates) AND zero double-counting for OpenAI/DeepSeek/OpenRouter.
    pub fn estimate_cost_with_pricing(
        pricing: &ModelPricing,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        input_includes_cached: bool,
    ) -> f64 {
        let total_ctx = if input_includes_cached {
            input_tokens.max(cache_read_tokens)
        } else {
            input_tokens
                .saturating_add(cache_read_tokens)
                .saturating_add(cache_write_tokens)
        };
        let long_tier = pricing
            .long_context_above
            .is_some_and(|lim| total_ctx > lim);
        let inp_rate = if long_tier {
            pricing.long_input_per_m.unwrap_or(pricing.input_per_m)
        } else {
            pricing.input_per_m
        };
        let out_rate = if long_tier {
            pricing.long_output_per_m.unwrap_or(pricing.output_per_m)
        } else {
            pricing.output_per_m
        };
        let cache_scale = if long_tier && !input_includes_cached && pricing.input_per_m > 0.0 {
            inp_rate / pricing.input_per_m
        } else {
            1.0
        };
        let uncached_input = if input_includes_cached {
            input_tokens.saturating_sub(cache_read_tokens)
        } else {
            input_tokens
        };
        let m = 1_000_000.0;
        let inp = (uncached_input as f64 / m) * inp_rate;
        let cr = (cache_read_tokens as f64 / m) * (pricing.cached_input_per_m * cache_scale);
        let cw = (cache_write_tokens as f64 / m) * (pricing.cache_write_per_m * cache_scale);
        let out = (output_tokens as f64 / m) * out_rate;
        inp + cr + cw + out
    }
}

/// Real-time streaming delta & tool lifecycle events emitted during `complete_streaming` and `AgentLoop`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCallDelta {
        index: usize,
        name: Option<String>,
        args_delta: String,
    },
    TurnStart {
        turn: usize,
    },
    ToolStart {
        call_id: String,
        name: String,
        args_preview: String,
    },
    ToolEnd {
        call_id: String,
        name: String,
        ok: bool,
        blocked_by: Option<String>,
        elapsed_ms: u64,
        summary: String,
        diff: Option<String>,
        output_preview: Option<String>,
        output_full: Option<String>,
        output_lines: usize,
    },
    AutoRefine {
        phase: String,
        pass: usize,
        max_passes: usize,
        verifier_passed: bool,
        summary: String,
        revision_id: Option<String>,
        details: Option<String>,
    },
    SubagentProgress {
        subagent_id: String,
        role: String,
        state: String,
        turn: usize,
        active_tool: Option<String>,
        elapsed_ms: u64,
        guard_blocks: usize,
    },
    GoalProgress {
        round: usize,
        max_rounds: usize,
        status: String,
        summary: String,
    },
    Compaction {
        before_tokens: usize,
        after_tokens: usize,
        summary_preview: String,
    },
    SwarmUpdate {
        swarm_id: String,
        kind: String,
        actor: String,
        summary: String,
    },
}

pub type AbortSignal = watch::Receiver<bool>;
pub type StreamSink = Arc<dyn Fn(StreamEvent) + Send + Sync>;

/// Helper that resolves ONLY when `sig` actively flips to `true` (never false-aborts if sender drops).
async fn wait_for_abort(sig: &mut AbortSignal) {
    loop {
        if *sig.borrow() {
            return;
        }
        if sig.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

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
                () = wait_for_abort(sig) => {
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

/// Decoded Server-Sent Event preserving optional `event:` type and joined `data:` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental UTF-8-boundary-safe & `\r\n`-boundary-safe SSE decoder supporting both
/// OpenAI and Anthropic (`event:` + `data:`) streams without splitting multibyte UTF-8 scalars.
#[derive(Debug, Default)]
pub struct SseDecoder {
    utf8_tail: Vec<u8>,
    buf: String,
    current_event: Option<String>,
    data_lines: Vec<String>,
    pending_cr: bool,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds raw bytes from a TCP/HTTP chunk, preserving trailing incomplete UTF-8 sequences
    /// across chunk boundaries, and returns completed `SseEvent` frames.
    pub fn push_bytes_events(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        let mut combined;
        let slice = if self.utf8_tail.is_empty() {
            bytes
        } else {
            combined = std::mem::take(&mut self.utf8_tail);
            combined.extend_from_slice(bytes);
            combined.as_slice()
        };

        let mut events = Vec::new();
        let mut cursor = slice;
        while !cursor.is_empty() {
            match std::str::from_utf8(cursor) {
                Ok(valid) => {
                    self.feed_str(valid, &mut events);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0
                        && let Ok(prefix) = std::str::from_utf8(&cursor[..valid_up_to])
                    {
                        self.feed_str(prefix, &mut events);
                    }
                    if let Some(invalid_len) = err.error_len() {
                        // Genuine invalid byte sequence -> emit replacement char and advance
                        self.feed_str("\u{FFFD}", &mut events);
                        cursor = &cursor[valid_up_to + invalid_len..];
                    } else {
                        // Incomplete multibyte UTF-8 sequence at chunk end -> buffer for next chunk!
                        self.utf8_tail.extend_from_slice(&cursor[valid_up_to..]);
                        break;
                    }
                }
            }
        }
        events
    }

    /// Convenience `&str` feeder returning event `data` strings.
    pub fn push_chunk(&mut self, chunk: &str) -> Vec<String> {
        self.push_bytes_events(chunk.as_bytes())
            .into_iter()
            .map(|e| e.data)
            .collect()
    }

    /// Flushes any trailing UTF-8 bytes and buffered event at EOF.
    pub fn finish_events(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.utf8_tail.is_empty() {
            let tail = std::mem::take(&mut self.utf8_tail);
            let lossy = String::from_utf8_lossy(&tail);
            self.feed_str(&lossy, &mut events);
        }
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            self.handle_line(&line, &mut events);
        }
        if !self.data_lines.is_empty() {
            events.push(SseEvent {
                event: self.current_event.take(),
                data: self.data_lines.join("\n"),
            });
            self.data_lines.clear();
        }
        events
    }

    pub fn finish(&mut self) -> Vec<String> {
        self.finish_events().into_iter().map(|e| e.data).collect()
    }

    fn feed_str(&mut self, text: &str, events: &mut Vec<SseEvent>) {
        for ch in text.chars() {
            if self.pending_cr {
                self.pending_cr = false;
                if ch == '\n' {
                    continue;
                }
            }
            if ch == '\r' {
                self.pending_cr = true;
                let line = std::mem::take(&mut self.buf);
                self.handle_line(&line, events);
            } else if ch == '\n' {
                let line = std::mem::take(&mut self.buf);
                self.handle_line(&line, events);
            } else {
                self.buf.push(ch);
            }
        }
    }

    fn handle_line(&mut self, line: &str, events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if !self.data_lines.is_empty() {
                events.push(SseEvent {
                    event: self.current_event.take(),
                    data: self.data_lines.join("\n"),
                });
                self.data_lines.clear();
            } else {
                self.current_event = None;
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            let name = rest.strip_prefix(' ').unwrap_or(rest).trim();
            if !name.is_empty() {
                self.current_event = Some(name.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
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

/// Unified provider factory supporting `mock`, official BYOS subscription drivers
/// (`sub:antigravity`, `sub:codex`, `sub:kimi`, `sub:claude`, `sub:opencode`, `sub:acp`),
/// native `anthropic`, and OpenAI-compatible HTTP endpoints.
pub fn build_provider(
    cfg: &ProviderConfig,
    explicit_api_key: Option<String>,
) -> Result<Arc<dyn LlmProvider>> {
    let lower = cfg.name.trim().to_ascii_lowercase();
    if let Some(kind) = crate::byos::ByosKind::from_provider_name(&lower) {
        return match kind {
            crate::byos::ByosKind::Antigravity
            | crate::byos::ByosKind::Kimi
            | crate::byos::ByosKind::OpenCode
            | crate::byos::ByosKind::CustomAcp => Ok(Arc::new(
                crate::byos::AcpSubscriptionProvider::new(kind, cfg.clone()),
            )),
            crate::byos::ByosKind::Codex => Ok(Arc::new(crate::byos::CodexAppServerProvider::new(
                cfg.clone(),
            ))),
            crate::byos::ByosKind::Claude => {
                Ok(Arc::new(crate::byos::ClaudeCliProvider::new(cfg.clone())))
            }
        };
    }
    match lower.as_str() {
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
    abort: &mut Option<AbortSignal>,
    build_req: impl Fn() -> reqwest::RequestBuilder,
) -> Result<reqwest::Response> {
    let mut attempt = 0;
    loop {
        if abort.as_ref().is_some_and(|s| *s.borrow()) {
            return Err(ArahError::Runtime("generation aborted".into()));
        }
        let resp = if let Some(sig) = abort.as_mut() {
            tokio::select! {
                biased;
                () = wait_for_abort(sig) => {
                    return Err(ArahError::Runtime("generation aborted during HTTP request".into()));
                }
                r = build_req().send() => {
                    r.map_err(|e| ArahError::Runtime(format!("provider HTTP request failed: {e}")))?
                }
            }
        } else {
            build_req()
                .send()
                .await
                .map_err(|e| ArahError::Runtime(format!("provider HTTP request failed: {e}")))?
        };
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
            let delay = Duration::from_millis(backoff_ms.min(10_000));
            if let Some(sig) = abort.as_mut() {
                tokio::select! {
                    biased;
                    () = wait_for_abort(sig) => {
                        return Err(ArahError::Runtime("generation aborted during retry backoff".into()));
                    }
                    () = tokio::time::sleep(delay) => {}
                }
            } else {
                tokio::time::sleep(delay).await;
            }
            continue;
        }
        return Ok(resp);
    }
}

/// OpenAI-compatible HTTP chat-completions provider (`rustls-tls`, zero OpenSSL deps)
/// with strict multi-turn `tool_calls`/`tool_call_id`, `reasoning_content` preservation
/// (DeepSeek-R1/V3.2), UTF-8-safe incremental SSE streaming, stream-drop/error detection,
/// cooperative abort, and 429/5xx backoff.
pub struct OpenAICompatibleProvider {
    client: reqwest::Client,
    config: ProviderConfig,
    explicit_api_key: Option<String>,
    prompt_cache_key: Option<String>,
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
            prompt_cache_key: None,
            max_retries: 3,
            retry_base_ms: 250,
        })
    }

    pub fn with_prompt_cache_key(mut self, key: impl Into<String>) -> Self {
        let k = key.into();
        if !k.trim().is_empty() {
            self.prompt_cache_key = Some(k);
        }
        self
    }

    pub fn with_retry_policy(mut self, max_retries: usize, retry_base_ms: u64) -> Self {
        self.max_retries = max_retries;
        self.retry_base_ms = retry_base_ms;
        self
    }

    pub(crate) fn build_request_body(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        stream: bool,
    ) -> Value {
        enum BuiltMsg {
            System(String),
            User {
                persistent: Vec<String>,
                ephemeral: Vec<String>,
            },
            Assistant(Value),
            Tool {
                obj: Value,
                content: String,
                ephemeral: bool,
            },
        }

        let prov_lc = self.config.name.trim().to_ascii_lowercase();
        let is_openrouter_anthropic = prov_lc == "openrouter"
            && (self.config.model.to_ascii_lowercase().contains("claude")
                || self.config.model.to_ascii_lowercase().contains("gemini"));
        let last_user_idx = messages
            .iter()
            .rposition(|m| m.role == "user" && !m.ephemeral);
        let mut seen_non_system = false;
        let mut built: Vec<BuiltMsg> = Vec::with_capacity(messages.len());

        for (idx, m) in messages.iter().enumerate() {
            let is_leading_system = m.role == "system" && !seen_non_system;
            if m.role != "system" {
                seen_non_system = true;
            }
            let keep_reasoning = last_user_idx.is_none_or(|lu| idx > lu);
            if is_leading_system {
                built.push(BuiltMsg::System(m.content.clone()));
            } else if m.role == "assistant" && !m.tool_calls.is_empty() {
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
                if keep_reasoning && let Some(rc) = &m.reasoning_content {
                    obj["reasoning_content"] = Value::String(rc.clone());
                }
                built.push(BuiltMsg::Assistant(obj));
            } else if m.role == "assistant" {
                let mut obj = json!({"role": "assistant", "content": m.content});
                if keep_reasoning && let Some(rc) = &m.reasoning_content {
                    obj["reasoning_content"] = Value::String(rc.clone());
                }
                built.push(BuiltMsg::Assistant(obj));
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
                built.push(BuiltMsg::Tool {
                    obj,
                    content: m.content.clone(),
                    ephemeral: m.ephemeral,
                });
            } else if let Some(BuiltMsg::User {
                persistent,
                ephemeral,
            }) = built.last_mut()
            {
                // Merge consecutive `user` / mid-conversation `system` / ephemeral messages so
                // DeepSeek-Reasoner and strict OpenAI endpoints never see back-to-back `user` roles.
                if !m.content.is_empty() {
                    if m.ephemeral {
                        ephemeral.push(m.content.clone());
                    } else {
                        persistent.push(m.content.clone());
                    }
                }
            } else {
                let mut persistent = Vec::new();
                let mut ephemeral = Vec::new();
                if !m.content.is_empty() {
                    if m.ephemeral {
                        ephemeral.push(m.content.clone());
                    } else {
                        persistent.push(m.content.clone());
                    }
                }
                built.push(BuiltMsg::User {
                    persistent,
                    ephemeral,
                });
            }
        }

        let cache_openrouter = self.config.enable_prompt_cache && is_openrouter_anthropic;
        let last_leading_sys_idx = built
            .iter()
            .enumerate()
            .rev()
            .find(|(_, item)| matches!(item, BuiltMsg::System(_)))
            .map(|(i, _)| i);
        // Place OpenRouter rolling cache breakpoint strictly on the LAST non-ephemeral user/tool
        // block BEFORE any ephemeral tail block so the persistent prefix stays 100% cached!
        let cache_tail_idx = if cache_openrouter {
            built
                .iter()
                .enumerate()
                .rev()
                .find(|(_, item)| match item {
                    BuiltMsg::User { persistent, .. } => !persistent.is_empty(),
                    BuiltMsg::Tool { ephemeral, .. } => !ephemeral,
                    _ => false,
                })
                .map(|(i, _)| i)
        } else {
            None
        };

        let msgs_json: Vec<Value> = built
            .into_iter()
            .enumerate()
            .map(|(idx, item)| match item {
                BuiltMsg::System(text) => {
                    if cache_openrouter && Some(idx) == last_leading_sys_idx {
                        json!({
                            "role": "system",
                            "content": [{
                                "type": "text",
                                "text": text,
                                "cache_control": {"type": "ephemeral"}
                            }]
                        })
                    } else {
                        json!({"role": "system", "content": text})
                    }
                }
                BuiltMsg::Assistant(obj) => obj,
                BuiltMsg::Tool {
                    mut obj, content, ..
                } => {
                    if cache_openrouter && Some(idx) == cache_tail_idx {
                        obj["content"] = json!([{
                            "type": "text",
                            "text": content,
                            "cache_control": {"type": "ephemeral"}
                        }]);
                    }
                    obj
                }
                BuiltMsg::User {
                    persistent,
                    ephemeral,
                } => {
                    if cache_openrouter && Some(idx) == cache_tail_idx {
                        let p_text = persistent.join("\n\n");
                        if ephemeral.is_empty() {
                            json!({
                                "role": "user",
                                "content": [{
                                    "type": "text",
                                    "text": p_text,
                                    "cache_control": {"type": "ephemeral"}
                                }]
                            })
                        } else {
                            let e_text = ephemeral.join("\n\n");
                            json!({
                                "role": "user",
                                "content": [
                                    {
                                        "type": "text",
                                        "text": p_text,
                                        "cache_control": {"type": "ephemeral"}
                                    },
                                    {
                                        "type": "text",
                                        "text": e_text
                                    }
                                ]
                            })
                        }
                    } else {
                        let mut parts = persistent;
                        parts.extend(ephemeral);
                        json!({"role": "user", "content": parts.join("\n\n")})
                    }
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
        // OpenAI / compatible prompt cache routing key (FreeHand: boosts KV cache hits up to 98%)
        if self.config.enable_prompt_cache
            && prov_lc == "openai"
            && let Some(key) = &self.prompt_cache_key
        {
            body["prompt_cache_key"] = Value::String(key.clone());
        }
        let effort = self.config.reasoning_effort.trim().to_ascii_lowercase();
        if matches!(effort.as_str(), "low" | "medium" | "high" | "max") {
            let api_effort = if effort == "max" {
                "high"
            } else {
                effort.as_str()
            };
            body["reasoning_effort"] = Value::String(api_effort.to_string());
        }
        if stream {
            body["stream"] = Value::Bool(true);
            if matches!(prov_lc.as_str(), "openai" | "deepseek" | "openrouter") {
                body["stream_options"] = json!({"include_usage": true});
            }
        }
        body
    }

    fn parse_openai_usage_for(&self, u: &Value) -> TokenUsage {
        Self::parse_openai_usage_with_model(&self.config.name, &self.config.model, u)
    }

    fn has_openai_usage_data(u: &Value) -> bool {
        let Some(obj) = u.as_object() else {
            return false;
        };
        if obj.is_empty() {
            return false;
        }
        obj.get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
            || obj
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
            || obj
                .get("prompt_cache_hit_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
            || obj
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
    }

    fn parse_openai_usage_with_model(provider_name: &str, model: &str, u: &Value) -> TokenUsage {
        if !u.is_object() {
            return TokenUsage::default();
        }
        let input_tokens = u["prompt_tokens"].as_u64().unwrap_or(0);
        let output_tokens = u["completion_tokens"].as_u64().unwrap_or(0);
        let cache_read_tokens = u["prompt_cache_hit_tokens"]
            .as_u64()
            .or_else(|| u["prompt_tokens_details"]["cached_tokens"].as_u64())
            .unwrap_or(0);
        let estimated_cost_usd = u["cost"]
            .as_f64()
            .filter(|c| c.is_finite() && *c >= 0.0)
            .or_else(|| {
                lookup_model_pricing(provider_name, model).map(|p| {
                    TokenUsage::estimate_cost_with_pricing(
                        &p,
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        0,
                        true,
                    )
                })
            })
            .unwrap_or(0.0);
        TokenUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens: 0,
            estimated_cost_usd,
            input_includes_cached: true,
        }
    }

    fn parse_non_streaming_payload(&self, payload: &Value) -> Result<ModelResponse> {
        if let Some(err) = payload.get("error").filter(|v| !v.is_null()) {
            return Err(ArahError::Runtime(format!("provider error payload: {err}")));
        }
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

        let usage_v = if payload["usage"].is_object() {
            &payload["usage"]
        } else {
            &choice["usage"]
        };

        Ok(ModelResponse {
            content,
            tool_calls,
            finish_reason,
            reasoning_content,
            thinking_signature: None,
            usage: self.parse_openai_usage_for(usage_v),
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
        self.complete_streaming(messages, tools, None, None).await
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

        let mut resp =
            send_raw_with_backoff(self.max_retries, self.retry_base_ms, &mut abort, || {
                let mut req = self.client.post(&endpoint).json(&body);
                if !api_key.is_empty() {
                    req = req.bearer_auth(&api_key);
                }
                if self.config.enable_prompt_cache
                    && self.config.name.eq_ignore_ascii_case("openai")
                    && let Some(key) = &self.prompt_cache_key
                {
                    req = req.header("session_id", key);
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
            let payload: Value = if let Some(ref mut sig) = abort {
                tokio::select! {
                    biased;
                    () = wait_for_abort(sig) => {
                        return Err(ArahError::Runtime("generation aborted reading JSON body".into()));
                    }
                    r = resp.json() => r.map_err(|e| ArahError::Runtime(format!("invalid provider JSON ({status}): {e}")))?
                }
            } else {
                resp.json().await.map_err(|e| {
                    ArahError::Runtime(format!("invalid provider JSON ({status}): {e}"))
                })?
            };
            let parsed = self.parse_non_streaming_payload(&payload)?;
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
        let mut finish_reason: Option<String> = None;
        let mut saw_done_marker = false;
        let mut usage = TokenUsage::default();
        let mut tc_acc: BTreeMap<usize, (String, String, String)> = BTreeMap::new();

        let process_event = |sse: &SseEvent,
                             content: &mut String,
                             reasoning: &mut String,
                             finish_reason: &mut Option<String>,
                             saw_done: &mut bool,
                             usage: &mut TokenUsage,
                             tc_acc: &mut BTreeMap<usize, (String, String, String)>|
         -> Result<()> {
            let trimmed = sse.data.trim();
            if trimmed.is_empty() {
                return Ok(());
            }
            if trimmed == "[DONE]" {
                *saw_done = true;
                return Ok(());
            }
            let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
                return Ok(());
            };
            // Fail closed on in-stream SSE error objects (OpenRouter/DeepSeek/Prime Inference)
            if let Some(err) = ev.get("error").filter(|v| !v.is_null()) {
                return Err(ArahError::Runtime(format!(
                    "in-stream provider error: {err}"
                )));
            }
            if Self::has_openai_usage_data(&ev["usage"]) {
                *usage = self.parse_openai_usage_for(&ev["usage"]);
            }
            if let Some(choice) = ev["choices"].as_array().and_then(|a| a.first()) {
                if Self::has_openai_usage_data(&choice["usage"]) {
                    *usage = self.parse_openai_usage_for(&choice["usage"]);
                }
                if let Some(fr) = choice["finish_reason"].as_str()
                    && !fr.is_empty()
                {
                    *finish_reason = Some(fr.to_string());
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
            Ok(())
        };

        loop {
            let next_chunk = if let Some(ref mut sig) = abort {
                if *sig.borrow() {
                    return Err(ArahError::Runtime("generation aborted mid-stream".into()));
                }
                tokio::select! {
                    biased;
                    () = wait_for_abort(sig) => {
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
            for sse in decoder.push_bytes_events(&bytes) {
                process_event(
                    &sse,
                    &mut content,
                    &mut reasoning,
                    &mut finish_reason,
                    &mut saw_done_marker,
                    &mut usage,
                    &mut tc_acc,
                )?;
                if abort.as_ref().is_some_and(|s| *s.borrow()) {
                    return Err(ArahError::Runtime("generation aborted mid-stream".into()));
                }
            }
        }

        for sse in decoder.finish_events() {
            process_event(
                &sse,
                &mut content,
                &mut reasoning,
                &mut finish_reason,
                &mut saw_done_marker,
                &mut usage,
                &mut tc_acc,
            )?;
        }

        // Silent stream-drop detection: require explicit finish_reason OR [DONE] marker!
        if finish_reason.is_none() && !saw_done_marker {
            return Err(ArahError::Runtime(
                "stream_drop: upstream OpenAI SSE stream closed before finish_reason or [DONE]"
                    .into(),
            ));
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
            finish_reason: finish_reason.unwrap_or_else(|| "stop".to_string()),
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

/// Native Anthropic Messages API (`/v1/messages`) provider with:
/// - **3-breakpoint** ephemeral prompt caching (`system`, `tools.last()`, rolling last `user`)
/// - Leading-only `system` hoisting (mid-conversation TTSR/compaction reminders stay chronological
///   as `user` blocks so Cache Breakpoint #1 is NEVER busted!)
/// - Native Anthropic SSE streaming (`message_start`, `content_block_start`, `content_block_delta`
///   with `text_delta`/`thinking_delta`/`signature_delta`/`input_json_delta`, `content_block_stop`,
///   `message_delta`, `message_stop`, `error`, and silent stream-drop detection)
/// - Signed `thinking` preservation, usage merging, cooperative abort, and 429/5xx backoff.
pub struct AnthropicProvider {
    client: reqwest::Client,
    config: ProviderConfig,
    explicit_api_key: Option<String>,
    /// FreeHand-style rolling window of prior user-message end indices (`request_ends[-2:]`)
    /// so near-tail context edits still hit warm Anthropic KV-cache breakpoints.
    recent_request_ends: Mutex<VecDeque<usize>>,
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
            recent_request_ends: Mutex::new(VecDeque::with_capacity(4)),
            max_retries: 3,
            retry_base_ms: 250,
        })
    }

    pub fn with_retry_policy(mut self, max_retries: usize, retry_base_ms: u64) -> Self {
        self.max_retries = max_retries;
        self.retry_base_ms = retry_base_ms;
        self
    }

    fn build_request_body_with_anchor(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        stream: bool,
    ) -> (Value, Option<usize>) {
        let mut system_blocks = Vec::new();
        // Each block tracks `(block_json, is_ephemeral)` so rolling `cache_control` breakpoints
        // are placed STRICTLY on the last non-ephemeral user/tool block BEFORE ephemeral tail notes!
        let mut api_messages: Vec<(String, Vec<(Value, bool)>)> = Vec::new();
        let mut seen_non_system = false;

        let push_blocks = |out: &mut Vec<(String, Vec<(Value, bool)>)>,
                           role: &str,
                           mut blocks: Vec<(Value, bool)>| {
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
            if m.role == "system" && !seen_non_system {
                system_blocks.push(json!({"type": "text", "text": m.content}));
                continue;
            }
            seen_non_system = true;

            if m.role == "tool" {
                push_blocks(
                    &mut api_messages,
                    "user",
                    vec![(
                        json!({
                            "type": "tool_result",
                            "tool_use_id": m.tool_call_id.as_deref().unwrap_or("call_0"),
                            "content": m.content,
                        }),
                        m.ephemeral,
                    )],
                );
                continue;
            }

            if m.role == "assistant" {
                let mut blocks = Vec::new();
                if let (Some(thinking), Some(sig)) = (&m.reasoning_content, &m.thinking_signature)
                    && !thinking.is_empty()
                    && !sig.is_empty()
                {
                    blocks.push((
                        json!({
                            "type": "thinking",
                            "thinking": thinking,
                            "signature": sig,
                        }),
                        m.ephemeral,
                    ));
                }
                if !m.content.is_empty() {
                    blocks.push((json!({"type": "text", "text": m.content}), m.ephemeral));
                }
                for tc in &m.tool_calls {
                    // Anthropic strictly requires `tool_use.input` to be a JSON object
                    let input_obj = if tc.arguments.is_object() {
                        tc.arguments.clone()
                    } else {
                        json!({"value": tc.arguments})
                    };
                    blocks.push((
                        json!({
                            "type": "tool_use",
                            "id": tc.call_id,
                            "name": tc.name,
                            "input": input_obj,
                        }),
                        m.ephemeral,
                    ));
                }
                push_blocks(&mut api_messages, "assistant", blocks);
            } else {
                // Both `user` and mid-conversation `system` (TTSR/compaction/ephemeral tail) stay in chronological order
                push_blocks(
                    &mut api_messages,
                    "user",
                    vec![(json!({"type": "text", "text": m.content}), m.ephemeral)],
                );
            }
        }

        // Cache Breakpoint #1: Last leading system block caches StablePrefix + constant ImmutableDirectives
        if self.config.enable_prompt_cache
            && let Some(last_sys) = system_blocks.last_mut()
            && let Some(obj) = last_sys.as_object_mut()
        {
            obj.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }

        // Rolling Anthropic cache breakpoints strictly on non-ephemeral user/tool blocks (max 4 total
        // across system + tools.last() + up to 2 user anchors). `recent_request_ends` is ONLY updated
        // after HTTP 2xx success in `complete_streaming`, never here!
        let mut persistent_anchor_msg_idx: Option<usize> = None;
        if self.config.enable_prompt_cache {
            let mut marked_anchors: Vec<(usize, usize)> = Vec::new();
            for (mi, (role, blocks)) in api_messages.iter().enumerate().rev() {
                if role == "user"
                    && let Some((bi, _)) = blocks
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(_, (_, is_eph))| !*is_eph)
                {
                    persistent_anchor_msg_idx = Some(mi);
                    marked_anchors.push((mi, bi));
                    break;
                }
            }
            if let Some(last_idx) = persistent_anchor_msg_idx
                && let Ok(ends) = self.recent_request_ends.lock()
            {
                for &prev_idx in ends.iter().rev() {
                    if prev_idx < last_idx
                        && let Some((role, blocks)) = api_messages.get(prev_idx)
                        && role == "user"
                        && let Some((bi, _)) = blocks
                            .iter()
                            .enumerate()
                            .rev()
                            .find(|(_, (_, is_eph))| !*is_eph)
                    {
                        marked_anchors.push((prev_idx, bi));
                        break;
                    }
                }
            }
            for (mi, bi) in marked_anchors {
                if let Some((_, blocks)) = api_messages.get_mut(mi)
                    && let Some((block, _)) = blocks.get_mut(bi)
                    && let Some(obj) = block.as_object_mut()
                {
                    obj.insert("cache_control".into(), json!({"type": "ephemeral"}));
                }
            }
        }

        let api_messages_json: Vec<Value> = api_messages
            .into_iter()
            .map(|(role, blocks)| {
                let raw_blocks: Vec<Value> = blocks.into_iter().map(|(b, _)| b).collect();
                if raw_blocks.len() == 1
                    && raw_blocks[0]["type"] == "text"
                    && raw_blocks[0].get("cache_control").is_none()
                    && let Some(text) = raw_blocks[0]["text"].as_str()
                {
                    json!({"role": role, "content": text})
                } else {
                    json!({"role": role, "content": raw_blocks})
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

        let effort = self.config.reasoning_effort.trim().to_ascii_lowercase();
        let thinking_budget: Option<u32> = match effort.as_str() {
            "low" => Some(2048),
            "medium" => Some(8192),
            "high" => Some(16384),
            "max" => Some(32768),
            _ => None,
        };
        let effective_max_tokens = if let Some(budget) = thinking_budget {
            self.config.max_tokens.max(budget.saturating_add(4096))
        } else {
            self.config.max_tokens
        };
        let mut body = json!({
            "model": self.config.model,
            "max_tokens": effective_max_tokens,
            "messages": api_messages_json,
        });
        if let Some(budget) = thinking_budget {
            // Anthropic API requires temperature=1 (or omitted) when extended thinking is enabled
            body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
        } else {
            body["temperature"] = json!(self.config.temperature);
        }
        if !system_blocks.is_empty() {
            body["system"] = Value::Array(system_blocks);
        }
        if !tools_json.is_empty() {
            body["tools"] = Value::Array(tools_json);
        }
        if stream {
            body["stream"] = Value::Bool(true);
        }
        (body, persistent_anchor_msg_idx)
    }

    fn parse_non_streaming_payload(&self, payload: &Value) -> Result<ModelResponse> {
        if payload["type"] == "error" || payload.get("error").is_some_and(|v| !v.is_null()) {
            return Err(ArahError::Runtime(format!(
                "Anthropic provider error: {payload}"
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
            let estimated_cost_usd = lookup_model_pricing("anthropic", &self.config.model)
                .map(|p| {
                    TokenUsage::estimate_cost_with_pricing(
                        &p,
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                        false,
                    )
                })
                .unwrap_or(0.0);
            TokenUsage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                estimated_cost_usd,
                input_includes_cached: false,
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

#[async_trait]
impl LlmProvider for AnthropicProvider {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<ModelResponse> {
        self.complete_streaming(messages, tools, None, None).await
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
        let base = if self.config.api_base.trim().is_empty() {
            "https://api.anthropic.com/v1"
        } else {
            self.config.api_base.trim_end_matches('/')
        };
        let endpoint = format!("{base}/messages");
        let want_stream = on_event.is_some();
        let (body, persistent_anchor_idx) =
            self.build_request_body_with_anchor(messages, tools, want_stream);

        let mut resp =
            send_raw_with_backoff(self.max_retries, self.retry_base_ms, &mut abort, || {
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

        let status = resp.status();
        if !status.is_success() {
            let err_text = resp.text().await.unwrap_or_default();
            return Err(ArahError::Runtime(format!(
                "Anthropic provider returned HTTP {status}: {err_text}"
            )));
        }

        // Only update rolling cache-anchor history AFTER HTTP 2xx success so rejected/retried
        // requests never pollute `recent_request_ends`!
        if self.config.enable_prompt_cache
            && let Some(anchor_idx) = persistent_anchor_idx
            && let Ok(mut ends) = self.recent_request_ends.lock()
            && ends.back().copied() != Some(anchor_idx)
        {
            ends.push_back(anchor_idx);
            while ends.len() > 3 {
                ends.pop_front();
            }
        }

        let is_sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

        if !is_sse {
            let payload: Value = if let Some(ref mut sig) = abort {
                tokio::select! {
                    biased;
                    () = wait_for_abort(sig) => {
                        return Err(ArahError::Runtime("generation aborted reading Anthropic JSON".into()));
                    }
                    r = resp.json() => r.map_err(|e| ArahError::Runtime(format!("invalid Anthropic JSON ({status}): {e}")))?
                }
            } else {
                resp.json().await.map_err(|e| {
                    ArahError::Runtime(format!("invalid Anthropic JSON ({status}): {e}"))
                })?
            };
            let parsed = self.parse_non_streaming_payload(&payload)?;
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

        // Native Anthropic SSE Messages stream parser!
        let mut decoder = SseDecoder::new();
        let mut text = String::new();
        let mut thinking = String::new();
        let mut thinking_sig = String::new();
        let mut finish_reason: Option<String> = None;
        let mut saw_message_start = false;
        let mut saw_message_stop = false;
        let mut usage = TokenUsage::default();
        // block_index -> (id, name, partial_json, initial_input)
        let mut tool_blocks: BTreeMap<usize, (String, String, String, Option<Value>)> =
            BTreeMap::new();

        let process_anthropic_sse =
            |sse: &SseEvent,
             text: &mut String,
             thinking: &mut String,
             thinking_sig: &mut String,
             finish_reason: &mut Option<String>,
             saw_start: &mut bool,
             saw_stop: &mut bool,
             usage: &mut TokenUsage,
             tool_blocks: &mut BTreeMap<usize, (String, String, String, Option<Value>)>|
             -> Result<()> {
                let trimmed = sse.data.trim();
                if trimmed.is_empty() {
                    return Ok(());
                }
                let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
                    return Ok(());
                };
                let ev_type = ev["type"]
                    .as_str()
                    .or(sse.event.as_deref())
                    .unwrap_or_default();

                match ev_type {
                    "error" => {
                        return Err(ArahError::Runtime(format!(
                            "Anthropic in-stream SSE error: {ev}"
                        )));
                    }
                    "message_start" => {
                        *saw_start = true;
                        let u = &ev["message"]["usage"];
                        if u.is_object() {
                            usage.input_tokens = u["input_tokens"].as_u64().unwrap_or(0);
                            usage.cache_read_tokens =
                                u["cache_read_input_tokens"].as_u64().unwrap_or(0);
                            usage.cache_write_tokens =
                                u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                        }
                    }
                    "content_block_start" => {
                        let idx = ev["index"].as_u64().unwrap_or(0) as usize;
                        let cb = &ev["content_block"];
                        match cb["type"].as_str() {
                            Some("tool_use") => {
                                let id = cb["id"]
                                    .as_str()
                                    .map(ToString::to_string)
                                    .unwrap_or_else(|| format!("toolu_{idx}"));
                                let name = cb["name"].as_str().unwrap_or_default().to_string();
                                let init_inp = cb
                                    .get("input")
                                    .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
                                    .cloned();
                                if let Some(sink) = &on_event {
                                    sink(StreamEvent::ToolCallDelta {
                                        index: idx,
                                        name: Some(name.clone()),
                                        args_delta: String::new(),
                                    });
                                }
                                tool_blocks.insert(idx, (id, name, String::new(), init_inp));
                            }
                            Some("text") => {
                                if let Some(t) = cb["text"].as_str()
                                    && !t.is_empty()
                                {
                                    text.push_str(t);
                                    if let Some(sink) = &on_event {
                                        sink(StreamEvent::TextDelta(t.to_string()));
                                    }
                                }
                            }
                            Some("thinking") => {
                                if let Some(t) = cb["thinking"].as_str()
                                    && !t.is_empty()
                                {
                                    thinking.push_str(t);
                                    if let Some(sink) = &on_event {
                                        sink(StreamEvent::ThinkingDelta(t.to_string()));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    "content_block_delta" => {
                        let idx = ev["index"].as_u64().unwrap_or(0) as usize;
                        let delta = &ev["delta"];
                        match delta["type"].as_str() {
                            Some("text_delta") => {
                                if let Some(t) = delta["text"].as_str()
                                    && !t.is_empty()
                                {
                                    text.push_str(t);
                                    if let Some(sink) = &on_event {
                                        sink(StreamEvent::TextDelta(t.to_string()));
                                    }
                                }
                            }
                            Some("thinking_delta") => {
                                if let Some(t) = delta["thinking"].as_str()
                                    && !t.is_empty()
                                {
                                    thinking.push_str(t);
                                    if let Some(sink) = &on_event {
                                        sink(StreamEvent::ThinkingDelta(t.to_string()));
                                    }
                                }
                            }
                            Some("signature_delta") => {
                                if let Some(s) = delta["signature"].as_str() {
                                    thinking_sig.push_str(s);
                                }
                            }
                            Some("input_json_delta") => {
                                if let Some(pj) = delta["partial_json"].as_str()
                                    && !pj.is_empty()
                                {
                                    if let Some(entry) = tool_blocks.get_mut(&idx) {
                                        entry.2.push_str(pj);
                                    }
                                    if let Some(sink) = &on_event {
                                        sink(StreamEvent::ToolCallDelta {
                                            index: idx,
                                            name: None,
                                            args_delta: pj.to_string(),
                                        });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    "message_delta" => {
                        if let Some(sr) = ev["delta"]["stop_reason"].as_str()
                            && !sr.is_empty()
                        {
                            *finish_reason = Some(sr.to_string());
                        }
                        let u = &ev["usage"];
                        if u.is_object() {
                            // Merge output_tokens and any non-zero input/cache counts into message_start usage!
                            if let Some(out_toks) = u["output_tokens"].as_u64() {
                                usage.output_tokens = out_toks;
                            }
                            if let Some(in_toks) = u["input_tokens"].as_u64()
                                && in_toks > 0
                            {
                                usage.input_tokens = in_toks;
                            }
                            if let Some(cr) = u["cache_read_input_tokens"].as_u64()
                                && cr > 0
                            {
                                usage.cache_read_tokens = cr;
                            }
                            if let Some(cw) = u["cache_creation_input_tokens"].as_u64()
                                && cw > 0
                            {
                                usage.cache_write_tokens = cw;
                            }
                        }
                    }
                    "message_stop" => {
                        *saw_stop = true;
                    }
                    _ => {}
                }
                Ok(())
            };

        loop {
            let next_chunk = if let Some(ref mut sig) = abort {
                if *sig.borrow() {
                    return Err(ArahError::Runtime(
                        "Anthropic generation aborted mid-stream".into(),
                    ));
                }
                tokio::select! {
                    biased;
                    () = wait_for_abort(sig) => {
                        return Err(ArahError::Runtime("Anthropic generation aborted mid-stream".into()));
                    }
                    c = resp.chunk() => c,
                }
            } else {
                resp.chunk().await
            };

            let maybe_bytes = next_chunk
                .map_err(|e| ArahError::Runtime(format!("Anthropic SSE read failed: {e}")))?;
            let Some(bytes) = maybe_bytes else {
                break;
            };
            for sse in decoder.push_bytes_events(&bytes) {
                process_anthropic_sse(
                    &sse,
                    &mut text,
                    &mut thinking,
                    &mut thinking_sig,
                    &mut finish_reason,
                    &mut saw_message_start,
                    &mut saw_message_stop,
                    &mut usage,
                    &mut tool_blocks,
                )?;
                if abort.as_ref().is_some_and(|s| *s.borrow()) {
                    return Err(ArahError::Runtime(
                        "Anthropic generation aborted mid-stream".into(),
                    ));
                }
            }
        }

        for sse in decoder.finish_events() {
            process_anthropic_sse(
                &sse,
                &mut text,
                &mut thinking,
                &mut thinking_sig,
                &mut finish_reason,
                &mut saw_message_start,
                &mut saw_message_stop,
                &mut usage,
                &mut tool_blocks,
            )?;
        }

        // Silent stream-drop detection for Anthropic SSE
        if !saw_message_stop && finish_reason.is_none() {
            return Err(ArahError::Runtime(format!(
                "stream_drop: Anthropic SSE stream terminated prematurely (saw_message_start={saw_message_start})"
            )));
        }

        usage.input_includes_cached = false;
        usage.estimated_cost_usd = lookup_model_pricing("anthropic", &self.config.model)
            .map(|p| {
                TokenUsage::estimate_cost_with_pricing(
                    &p,
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_read_tokens,
                    usage.cache_write_tokens,
                    false,
                )
            })
            .unwrap_or(0.0);

        let tool_calls: Vec<ToolCallRequest> = tool_blocks
            .into_values()
            .map(|(call_id, name, partial_json, init_inp)| {
                let arguments = if !partial_json.trim().is_empty() {
                    parse_tool_arguments_recoverably(&partial_json)
                } else {
                    init_inp.unwrap_or_else(|| json!({}))
                };
                ToolCallRequest {
                    call_id,
                    name,
                    arguments,
                }
            })
            .collect();

        Ok(ModelResponse {
            content: text,
            tool_calls,
            finish_reason: finish_reason.unwrap_or_else(|| "end_turn".to_string()),
            reasoning_content: if thinking.is_empty() {
                None
            } else {
                Some(thinking)
            },
            thinking_signature: if thinking_sig.is_empty() {
                None
            } else {
                Some(thinking_sig)
            },
            usage,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_qualified_byos_aliases_return_zero_pricing() {
        assert!(
            lookup_model_pricing("opencode/anthropic/claude-sonnet-4-5", "claude-sonnet-4-5")
                .is_none()
        );
        assert!(lookup_model_pricing("opencode/default", "gpt-5").is_none());
        assert!(lookup_model_pricing("codex/o3", "o3").is_none());
        assert!(
            lookup_model_pricing(
                "sub:opencode/anthropic/claude-sonnet-4-5",
                "claude-sonnet-4-5"
            )
            .is_none()
        );
        assert!(lookup_model_pricing("openrouter", "anthropic/claude-sonnet-4-5").is_some());
        assert!(lookup_model_pricing("anthropic", "claude-sonnet-4-5").is_some());
    }
}
