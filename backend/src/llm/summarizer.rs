//! Meeting-minutes generation via an OpenAI-compatible chat completions API.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use super::prompts::{self, DetailLevel};
use crate::db::Db;
use crate::stt::{insecure_client, truncate_chars};

/// Minutes output budget (v1.3.4: 2000 truncated long-meeting JSON).
pub const MINUTES_MAX_TOKENS: u32 = 4000;
/// Detailed minutes are 3-5x longer; reasoning models spent 11k-23k tokens on successful runs and sometimes
/// loop past 32k (measured), so the first attempt gets 32k and one retry 64k (models allow far more).
pub const DETAILED_MINUTES_MAX_TOKENS: u32 = 32000;
/// One retry when a detailed answer came back with no usable content.
pub const DETAILED_MINUTES_RETRY_MAX_TOKENS: u32 = 64000;
/// Per-chunk summary budget (reasoning models burn 500 entirely, v1.3.5).
pub const CHUNK_SUMMARY_MAX_TOKENS: u32 = 2000;
/// Retry budget when a chunk exhausted its budget on reasoning (v1.3.6).
pub const CHUNK_SUMMARY_RETRY_MAX_TOKENS: u32 = 4000;
/// Detailed chunk notes (300-500 words) and their retry budget.
pub const DETAILED_CHUNK_MAX_TOKENS: u32 = 3000;
pub const DETAILED_CHUNK_RETRY_MAX_TOKENS: u32 = 6000;
pub const TITLE_MAX_TOKENS: u32 = 2000;
/// `max_tokens` steps tried when a provider rejects a larger value (gpt-4o-mini: 16384, DeepSeek: 8192).
const FALLBACK_MAX_TOKENS: [u32; 3] = [16384, 8192, 4000];
const LONG_TEXT_THRESHOLD: usize = 8000;

pub fn minutes_budget(level: DetailLevel) -> u32 {
    if level == DetailLevel::Detailed {
        DETAILED_MINUTES_MAX_TOKENS
    } else {
        MINUTES_MAX_TOKENS
    }
}

/// `(first attempt, retry)` budgets for one long-text chunk.
pub fn chunk_budgets(level: DetailLevel) -> (u32, u32) {
    if level == DetailLevel::Detailed {
        (DETAILED_CHUNK_MAX_TOKENS, DETAILED_CHUNK_RETRY_MAX_TOKENS)
    } else {
        (CHUNK_SUMMARY_MAX_TOKENS, CHUNK_SUMMARY_RETRY_MAX_TOKENS)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Minutes {
    pub summary: String,
    pub key_points: Value,
    pub action_items: Value,
    pub next_steps: String,
    /// Detailed level only: `[{title, background, discussion, conclusion}]`.
    pub topics: Value,
    pub decisions: Value,
    pub key_figures: Value,
    pub open_questions: Value,
    pub raw_response: String,
}

#[async_trait]
pub trait Summarize: Send + Sync {
    async fn reload_config(&self);
    async fn summarize(&self, transcript: &str, level: DetailLevel) -> Result<Minutes>;
    async fn generate_title(&self, summary: &str) -> Option<String>;
    fn output_language(&self) -> String;
    fn call_count(&self) -> u64;
    fn estimated_cost(&self) -> f64;
}

/// Raw transport so the chunking/retry logic can be tested without HTTP.
#[async_trait]
pub trait ChatApi: Send + Sync {
    /// Returns (HTTP status, response body).
    async fn post(&self, url: &str, api_key: &str, body: Value, timeout: Duration) -> Result<(u16, String)>;
}

pub struct HttpChat {
    http: reqwest::Client,
}

impl HttpChat {
    pub fn new() -> Self {
        Self { http: insecure_client() }
    }
}

impl Default for HttpChat {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ChatApi for HttpChat {
    async fn post(&self, url: &str, api_key: &str, body: Value, timeout: Duration) -> Result<(u16, String)> {
        let resp = self.http.post(url).bearer_auth(api_key).json(&body).timeout(timeout).send().await?;
        let status = resp.status().as_u16();
        Ok((status, resp.text().await.unwrap_or_default()))
    }
}

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub output_language: String,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o-mini".into(),
            output_language: "en".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkFailure {
    HttpError,
    Empty,
    ReasoningBudget,
    Exception,
}

pub struct LlmSummarizer {
    db: Option<Db>,
    api: Box<dyn ChatApi>,
    config: Mutex<LlmConfig>,
    stats: Mutex<(u64, f64)>,
    /// Set once the provider rejected the `reasoning` request field (cleared on config reload).
    reasoning_unsupported: AtomicBool,
    /// Largest `max_tokens` the provider accepted after rejecting a bigger one; 0 = none (cleared on reload).
    max_tokens_cap: AtomicU32,
}

impl LlmSummarizer {
    pub fn new(db: Db) -> Self {
        Self::with_api(Some(db), Box::new(HttpChat::new()), LlmConfig::default())
    }

    pub fn with_api(db: Option<Db>, api: Box<dyn ChatApi>, config: LlmConfig) -> Self {
        Self {
            db,
            api,
            config: Mutex::new(config),
            stats: Mutex::new((0, 0.0)),
            reasoning_unsupported: AtomicBool::new(false),
            max_tokens_cap: AtomicU32::new(0),
        }
    }

    fn cfg(&self) -> LlmConfig {
        self.config.lock().unwrap().clone()
    }

    fn is_en(&self) -> bool {
        self.cfg().output_language == "en"
    }

    async fn ensure_config(&self) {
        if self.cfg().api_key.is_empty() {
            self.reload_config().await;
        }
    }

    async fn post_chat(&self, messages: Value, max_tokens: u32, timeout: u64) -> Result<(u16, String)> {
        self.post_chat_with(messages, max_tokens, timeout, false).await
    }

    /// `low_reasoning` adds OpenRouter's normalized `reasoning: {effort: "low"}`. A request rejected with a 4xx
    /// (other than auth / not-found / rate-limit) is resent without `reasoning`, then with smaller `max_tokens`
    /// (providers cap output, e.g. gpt-4o-mini 16384, DeepSeek 8192); what worked is remembered until reload.
    async fn post_chat_with(
        &self,
        messages: Value,
        max_tokens: u32,
        timeout: u64,
        low_reasoning: bool,
    ) -> Result<(u16, String)> {
        let cfg = self.cfg();
        let url = format!("{}/chat/completions", cfg.base_url);
        let timeout = Duration::from_secs(timeout);
        let cap = self.max_tokens_cap.load(Ordering::SeqCst);
        let mut budget = if cap > 0 { max_tokens.min(cap) } else { max_tokens };
        let mut reasoning = low_reasoning && !self.reasoning_unsupported.load(Ordering::SeqCst);
        let (mut dropped_reasoning, mut lowered_budget) = (false, false);
        loop {
            let mut body = json!({
                "model": cfg.model,
                "messages": messages,
                "temperature": 0.3,
                "max_tokens": budget,
            });
            if reasoning {
                body["reasoning"] = json!({"effort": "low"});
            }
            let (status, text) = self.api.post(&url, &cfg.api_key, body, timeout).await?;
            let rejected = (400..500).contains(&status) && !matches!(status, 401 | 403 | 404 | 429);
            if !rejected {
                if status == 200 {
                    if dropped_reasoning {
                        self.reasoning_unsupported.store(true, Ordering::SeqCst);
                    }
                    if lowered_budget {
                        self.max_tokens_cap.store(budget, Ordering::SeqCst);
                    }
                }
                return Ok((status, text));
            }
            if reasoning {
                tracing::warn!("LLM rejected the request ({}), retrying without reasoning effort", status);
                (reasoning, dropped_reasoning) = (false, true);
                continue;
            }
            if let Some(next) = FALLBACK_MAX_TOKENS.into_iter().find(|b| *b < budget) {
                tracing::warn!("LLM rejected the request ({}), retrying with max_tokens={}", status, next);
                (budget, lowered_budget) = (next, true);
                continue;
            }
            return Ok((status, text));
        }
    }

    /// Full minutes call (system + user prompt), parsed into `Minutes`.
    pub async fn call_llm(&self, text: &str, level: DetailLevel) -> Result<Minutes> {
        let (result, truncated) = self.call_llm_once(text, level, minutes_budget(level)).await;
        // Reasoning usage varies widely between runs: retry a detailed answer that was cut off before any
        // usable JSON. A truncated-but-salvaged answer is kept (topics come last, so only trailing topics are lost).
        if level != DetailLevel::Detailed || !truncated || result.is_ok() {
            return result;
        }
        tracing::warn!(
            "Detailed minutes hit max_tokens={} without usable content; retrying at max_tokens={}",
            DETAILED_MINUTES_MAX_TOKENS,
            DETAILED_MINUTES_RETRY_MAX_TOKENS
        );
        self.call_llm_once(text, level, DETAILED_MINUTES_RETRY_MAX_TOKENS).await.0
    }

    /// One minutes call; the flag is true when the output was cut by `max_tokens` (finish_reason=length).
    async fn call_llm_once(&self, text: &str, level: DetailLevel, max_tokens: u32) -> (Result<Minutes>, bool) {
        let mut truncated = false;
        let result = self.request_minutes(text, level, max_tokens, &mut truncated).await;
        (result, truncated)
    }

    async fn request_minutes(
        &self,
        text: &str,
        level: DetailLevel,
        max_tokens: u32,
        truncated: &mut bool,
    ) -> Result<Minutes> {
        let en = self.is_en();
        let messages = json!([
            {"role": "system", "content": prompts::system_prompt(level, en)},
            {"role": "user", "content": prompts::user_prompt(text, en)},
        ]);
        // Larger budgets take longer to stream back: ~1 s per 100 tokens, at least the old 120 s
        let timeout = u64::from(max_tokens / 100).max(120);
        let low_reasoning = level == DetailLevel::Detailed;
        let (status, body) = self.post_chat_with(messages, max_tokens, timeout, low_reasoning).await?;
        if status != 200 {
            tracing::error!("LLM API error: {} - {}", status, truncate_chars(&body, 300));
            bail!("LLM API error {}: {}", status, truncate_chars(&body, 200));
        }
        self.stats.lock().unwrap().0 += 1;
        let data: Value = serde_json::from_str(&body)?;
        let choice = data.get("choices").and_then(|c| c.get(0)).filter(|c| c.is_object()).ok_or_else(|| {
            anyhow!("LLM returned unexpected response structure: {}", truncate_chars(&data.to_string(), 200))
        })?;
        let content = choice.get("message").and_then(|m| m.get("content")).and_then(|c| c.as_str()).unwrap_or("");
        let finish = choice.get("finish_reason").and_then(|f| f.as_str());
        *truncated = finish == Some("length");
        if let Some(usage) = data.get("usage").filter(|u| u.as_object().is_some_and(|o| !o.is_empty())) {
            let p = usage.get("prompt_tokens").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let c = usage.get("completion_tokens").and_then(|v| v.as_f64()).unwrap_or(0.0);
            tracing::info!(
                "LLM minutes ({}): prompt_tokens={} completion_tokens={} content_chars={} finish_reason={:?}",
                level.as_str(),
                p,
                c,
                content.chars().count(),
                finish
            );
            self.stats.lock().unwrap().1 += p * 0.15 / 1_000_000.0 + c * 0.60 / 1_000_000.0;
        }
        if content.is_empty() {
            bail!("LLM returned empty content (finish_reason={})", finish.unwrap_or("none"));
        }
        if *truncated {
            tracing::warn!(
                "LLM minutes output hit max_tokens={} (finish_reason=length), salvaging partial JSON",
                max_tokens
            );
        }
        parse_response(content)
    }

    /// Single chunk summary call: `(content, failure_kind)`.
    pub async fn call_llm_for_chunk(&self, prompt: &str, max_tokens: u32) -> (Option<String>, Option<ChunkFailure>) {
        let messages = json!([{"role": "user", "content": prompt}]);
        let (status, body) = match self.post_chat(messages, max_tokens, 60).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("Chunk LLM error: {}", e);
                return (None, Some(ChunkFailure::Exception));
            }
        };
        if status != 200 {
            tracing::warn!("Chunk LLM API error: {} - {}", status, truncate_chars(&body, 300));
            return (None, Some(ChunkFailure::HttpError));
        }
        let Ok(data) = serde_json::from_str::<Value>(&body) else {
            return (None, Some(ChunkFailure::Exception));
        };
        let Some(choice) = data.get("choices").and_then(|c| c.get(0)).filter(|c| c.is_object()) else {
            tracing::warn!("Chunk LLM unexpected response structure: {}", truncate_chars(&data.to_string(), 200));
            return (None, Some(ChunkFailure::Empty));
        };
        let content = choice.get("message").and_then(|m| m.get("content")).and_then(|c| c.as_str()).unwrap_or("");
        if !content.is_empty() {
            return (Some(content.to_string()), None);
        }
        let finish = choice.get("finish_reason").and_then(|f| f.as_str());
        if finish == Some("length") {
            tracing::warn!(
                "Chunk LLM returned empty content (finish_reason=length) — reasoning exhausted max_tokens={}",
                max_tokens
            );
            return (None, Some(ChunkFailure::ReasoningBudget));
        }
        tracing::warn!("Chunk LLM returned empty content (finish_reason={:?})", finish);
        (None, Some(ChunkFailure::Empty))
    }

    async fn summarize_long_text(&self, text: &str, level: DetailLevel) -> Result<Minutes> {
        let chunks = split_chunks(text, 6000);
        tracing::info!("Long transcript: {} chars in {} chunks", text.chars().count(), chunks.len());
        let en = self.is_en();
        let (budget, retry_budget) = chunk_budgets(level);
        let mut summaries = vec![];
        let mut failed = 0;
        let mut consecutive = 0;
        for (i, chunk) in chunks.iter().enumerate() {
            let prompt = prompts::chunk_prompt(chunk, i + 1, chunks.len(), level, en);
            let (mut result, mut failure) = self.call_llm_for_chunk(&prompt, budget).await;
            if result.is_none() && failure == Some(ChunkFailure::ReasoningBudget) {
                tracing::warn!(
                    "Chunk {}/{} exhausted max_tokens={} on reasoning; retrying at max_tokens={}",
                    i + 1,
                    chunks.len(),
                    budget,
                    retry_budget
                );
                (result, failure) = self.call_llm_for_chunk(&prompt, retry_budget).await;
                if result.is_some() {
                    tracing::info!("Chunk {}/{} recovered on retry", i + 1, chunks.len());
                }
            }
            if let Some(r) = result {
                summaries.push(r);
                consecutive = 0;
                continue;
            }
            failed += 1;
            consecutive += 1;
            tracing::warn!("Chunk {}/{} summary failed ({:?}), continuing", i + 1, chunks.len(), failure);
            if consecutive >= 2 {
                tracing::warn!(
                    "{} consecutive chunks failed even after budget retry; abandoning chunking at chunk {}/{}",
                    consecutive,
                    i + 1,
                    chunks.len()
                );
                break;
            }
        }
        if !summaries.is_empty() {
            if failed > 0 {
                tracing::warn!(
                    "Consolidating {}/{} chunk summaries ({} failed)",
                    summaries.len(),
                    chunks.len(),
                    failed
                );
            }
            let combined = summaries.join("\n\n---\n\n");
            return self.call_llm(&prompts::consolidate_prompt(&combined, level, en), level).await;
        }
        tracing::warn!("Falling back to single-pass generation on truncated transcript ({} chunks)", chunks.len());
        self.call_llm(&truncate_for_single_call(text, 8000, 3000), level).await
    }
}

#[async_trait]
impl Summarize for LlmSummarizer {
    async fn reload_config(&self) {
        let Some(db) = &self.db else { return };
        let s = db.settings_str().unwrap_or_default();
        let env_or = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        let non_empty = |k: &str| s.get(k).filter(|v| !v.is_empty()).cloned();
        let cfg = LlmConfig {
            api_key: non_empty("llm_api_key")
                .or_else(|| s.get("api_key").cloned())
                .unwrap_or_else(|| env_or("MEMO_API_KEY", "")),
            base_url: non_empty("llm_api_base_url")
                .or_else(|| s.get("api_base_url").cloned())
                .unwrap_or_else(|| env_or("MEMO_API_BASE_URL", "https://api.openai.com/v1")),
            model: s.get("llm_model").cloned().unwrap_or_else(|| "gpt-4o-mini".into()),
            output_language: s.get("llm_output_language").cloned().unwrap_or_else(|| "en".into()),
        };
        *self.config.lock().unwrap() = cfg;
        // Provider / model may have changed: forget what the previous one rejected
        self.reasoning_unsupported.store(false, Ordering::SeqCst);
        self.max_tokens_cap.store(0, Ordering::SeqCst);
    }

    async fn summarize(&self, transcript: &str, level: DetailLevel) -> Result<Minutes> {
        self.ensure_config().await;
        if self.cfg().api_key.is_empty() {
            tracing::error!("No API key configured for LLM");
            bail!("LLM API key not configured");
        }
        if transcript.chars().count() > LONG_TEXT_THRESHOLD {
            return self.summarize_long_text(transcript, level).await;
        }
        self.call_llm(transcript, level).await
    }

    async fn generate_title(&self, summary: &str) -> Option<String> {
        self.ensure_config().await;
        if self.cfg().api_key.is_empty() {
            return None;
        }
        let prompt = prompts::title_prompt(&truncate_chars(summary, 500), self.is_en());
        let messages = json!([{"role": "user", "content": prompt}]);
        match self.post_chat(messages, TITLE_MAX_TOKENS, 30).await {
            Ok((200, body)) => {
                let data: Value = serde_json::from_str(&body).ok()?;
                let choice = data.get("choices")?.get(0)?;
                let content = choice.get("message")?.get("content")?.as_str().unwrap_or("");
                if content.is_empty() {
                    tracing::warn!(
                        "Title generation returned empty content (finish_reason={:?})",
                        choice.get("finish_reason")
                    );
                    return None;
                }
                let title = clean_title(content);
                (!title.is_empty()).then_some(title)
            }
            Ok((status, body)) => {
                tracing::error!("Title generation API error: {} - {}", status, body);
                None
            }
            Err(e) => {
                tracing::error!("Title generation error: {}", e);
                None
            }
        }
    }

    fn output_language(&self) -> String {
        self.cfg().output_language
    }

    fn call_count(&self) -> u64 {
        self.stats.lock().unwrap().0
    }

    fn estimated_cost(&self) -> f64 {
        self.stats.lock().unwrap().1
    }
}

pub fn clean_title(content: &str) -> String {
    content.trim().trim_matches(|c| matches!(c, '"' | '\'' | '\u{201c}' | '\u{201d}')).trim().to_string()
}

/// Split on line boundaries (keeping line endings) and hard-split oversize lines; the whole text is kept.
pub fn split_chunks(text: &str, chunk_size: usize) -> Vec<String> {
    let mut chunks: Vec<String> = vec![];
    let mut current = String::new();
    let mut current_len = 0usize;
    for line in text.split_inclusive('\n') {
        let line_len = line.chars().count();
        if current_len > 0 && current_len + line_len > chunk_size {
            chunks.push(std::mem::take(&mut current));
            current_len = 0;
        }
        current.push_str(line);
        current_len += line_len;
    }
    if current_len > 0 {
        chunks.push(current);
    }
    let mut out = vec![];
    for chunk in chunks {
        let chars: Vec<char> = chunk.chars().collect();
        if chars.len() <= chunk_size {
            out.push(chunk);
        } else {
            out.extend(chars.chunks(chunk_size).map(|c| c.iter().collect::<String>()));
        }
    }
    out
}

/// Keep the head (context/agenda) and tail (conclusions/action items) of an oversize transcript.
pub fn truncate_for_single_call(text: &str, head: usize, tail: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= head + tail {
        return text.to_string();
    }
    let omitted = chars.len() - head - tail;
    let h: String = chars[..head].iter().collect();
    let t: String = chars[chars.len() - tail..].iter().collect();
    format!("{h}\n\n...（中间 {omitted} 字符已省略）...\n\n{t}")
}

pub fn strip_trailing_commas(text: &str) -> String {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r",\s*([}\]])").unwrap()).replace_all(text, "$1").into_owned()
}

/// Close a truncated JSON document: finish an open string and close open brackets.
pub fn close_truncated_json(text: &str) -> String {
    let mut stack = vec![];
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' => stack.push(ch),
            '}' | ']' => {
                stack.pop();
            }
            _ => {}
        }
    }
    let mut out = text.trim_end().to_string();
    if in_string {
        if out.ends_with('\\') {
            out.pop();
        }
        out.push('"');
    }
    while let Some(open) = stack.pop() {
        out.push(if open == '{' { '}' } else { ']' });
    }
    out
}

pub fn salvage_truncated_json(json_str: &str) -> Option<String> {
    let mut text = json_str.to_string();
    for _ in 0..8 {
        let stripped = strip_trailing_commas(&close_truncated_json(&text));
        if serde_json::from_str::<Value>(&stripped).is_ok() {
            return Some(stripped);
        }
        let idx = text.rfind(',')?;
        if idx == 0 {
            return None;
        }
        text.truncate(idx);
    }
    None
}

fn text_field(data: &Value, key: &str) -> String {
    match data.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(false)) => String::new(),
        Some(other) => other.to_string(),
    }
}

fn list_field(data: &Value, key: &str) -> Value {
    match data.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => json!([]),
        Some(Value::String(s)) if s.is_empty() => json!([]),
        Some(Value::Array(a)) if a.is_empty() => json!([]),
        Some(other) => other.clone(),
    }
}

/// Keep well-formed topics as `{title, background, discussion, conclusion}` strings; drop malformed entries.
fn topics_field(data: &Value) -> Value {
    let Some(items) = data.get("topics").and_then(Value::as_array) else {
        return json!([]);
    };
    let text = |t: &Value, k: &str| t.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    let topics: Vec<Value> = items
        .iter()
        .filter(|t| t.is_object())
        .filter_map(|t| {
            let topic = json!({
                "title": text(t, "title"),
                "background": text(t, "background"),
                "discussion": text(t, "discussion"),
                "conclusion": text(t, "conclusion"),
            });
            let has_body = ["background", "discussion", "conclusion"].iter().any(|k| !text(t, k).is_empty());
            (!text(t, "title").is_empty() || has_body).then_some(topic)
        })
        .collect();
    Value::Array(topics)
}

/// Parse LLM output into minutes; errors out instead of faking a summary.
pub fn parse_response(content: &str) -> Result<Minutes> {
    if content.is_empty() {
        bail!("LLM returned empty minutes content");
    }
    static FENCE_START: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static FENCE_END: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let mut cleaned = content.trim().to_string();
    cleaned =
        FENCE_START.get_or_init(|| Regex::new(r"^```(?:json)?\s*\n?").unwrap()).replace(&cleaned, "").into_owned();
    cleaned = FENCE_END.get_or_init(|| Regex::new(r"\n?```\s*$").unwrap()).replace(&cleaned, "").into_owned();

    let json_str = match (cleaned.find('{'), cleaned.rfind('}')) {
        (Some(s), Some(e)) if e > s => Some(cleaned[s..=e].to_string()),
        (Some(s), _) => Some(cleaned[s..].to_string()),
        _ => None,
    };
    if let Some(json_str) = json_str {
        let mut candidates = vec![json_str.clone()];
        if let Some(salvaged) = salvage_truncated_json(&json_str) {
            if !candidates.contains(&salvaged) {
                candidates.push(salvaged);
            }
        }
        for candidate in candidates {
            if let Ok(data @ Value::Object(_)) = serde_json::from_str::<Value>(&strip_trailing_commas(&candidate)) {
                return Ok(Minutes {
                    summary: text_field(&data, "summary"),
                    key_points: list_field(&data, "key_points"),
                    action_items: list_field(&data, "action_items"),
                    next_steps: text_field(&data, "next_steps"),
                    topics: topics_field(&data),
                    decisions: list_field(&data, "decisions"),
                    key_figures: list_field(&data, "key_figures"),
                    open_questions: list_field(&data, "open_questions"),
                    raw_response: content.to_string(),
                });
            }
        }
        tracing::warn!("JSON parse failed even after salvage");
    }
    bail!("LLM minutes output is not parseable JSON (truncated or malformed): {}", truncate_chars(content.trim(), 200))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    #[test]
    fn parse_plain_json() {
        let m = parse_response(r#"{"summary":"s","key_points":["a"],"action_items":[],"next_steps":"n"}"#).unwrap();
        assert_eq!(m.summary, "s");
        assert_eq!(m.key_points, json!(["a"]));
        assert_eq!(m.next_steps, "n");
    }

    #[test]
    fn parse_fenced_json() {
        let m = parse_response("```json\n{\"summary\": \"fenced\"}\n```").unwrap();
        assert_eq!(m.summary, "fenced");
        assert_eq!(m.key_points, json!([]));
    }

    #[test]
    fn parse_json_with_surrounding_text() {
        let m = parse_response("Here you go: {\"summary\": \"x\"} hope it helps").unwrap();
        assert_eq!(m.summary, "x");
    }

    #[test]
    fn parse_null_list_fields_normalized() {
        let m = parse_response(r#"{"summary": null, "key_points": null, "action_items": null, "next_steps": null}"#)
            .unwrap();
        assert_eq!(m.summary, "");
        assert_eq!(m.key_points, json!([]));
        assert_eq!(m.action_items, json!([]));
    }

    #[test]
    fn parse_truncated_mid_string_salvages_generated_fields() {
        let m = parse_response(r#"{"summary": "完整摘要", "key_points": ["要点一", "要点二被截"#).unwrap();
        assert_eq!(m.summary, "完整摘要");
        assert_eq!(m.key_points.as_array().unwrap()[0], "要点一");
    }

    #[test]
    fn parse_truncated_after_array_open() {
        let m = parse_response(r#"{"summary": "s", "key_points": ["#).unwrap();
        assert_eq!(m.summary, "s");
        assert_eq!(m.key_points, json!([]));
    }

    #[test]
    fn salvage_trailing_comma_close() {
        let s = salvage_truncated_json(r#"{"summary": "s", "key_points": ["a","#).unwrap();
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["key_points"], json!(["a"]));
    }

    #[test]
    fn parse_unparseable_raises() {
        assert!(parse_response("not json at all").is_err());
        assert!(parse_response("summary: x, key_points: [a]").is_err());
    }

    #[test]
    fn split_chunks_respects_line_boundaries() {
        let text = format!("{}\n{}\n", "a".repeat(4000), "b".repeat(4000));
        let chunks = split_chunks(&text, 6000);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].starts_with('a') && chunks[1].starts_with('b'));
    }

    #[test]
    fn split_chunks_hard_splits_and_keeps_everything() {
        assert_eq!(split_chunks(&"x".repeat(13000), 6000).len(), 3);
        let text = "y\n".repeat(60000);
        let chunks = split_chunks(&text, 6000);
        assert_eq!(chunks.len(), 20);
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn truncate_keeps_head_and_tail() {
        let text = format!("{}{}{}", "H".repeat(8000), "M".repeat(500), "T".repeat(3000));
        let out = truncate_for_single_call(&text, 8000, 3000);
        assert!(out.starts_with(&"H".repeat(8000)));
        assert!(out.ends_with(&"T".repeat(3000)));
        assert!(out.contains("500"));
        assert!(!out.contains('M'));
    }

    /// Scripted transport: pops replies in order and records requested max_tokens.
    struct FakeChat {
        replies: std::sync::Mutex<VecDeque<(u16, Value)>>,
        budgets: Arc<std::sync::Mutex<Vec<u64>>>,
        reasoning: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    #[async_trait]
    impl ChatApi for FakeChat {
        async fn post(&self, _url: &str, _key: &str, body: Value, _t: Duration) -> Result<(u16, String)> {
            self.budgets.lock().unwrap().push(body["max_tokens"].as_u64().unwrap());
            self.reasoning.lock().unwrap().push(body.get("reasoning").is_some());
            let (s, v) = self.replies.lock().unwrap().pop_front().expect("unexpected call");
            Ok((s, v.to_string()))
        }
    }

    fn reply(content: Option<&str>, finish: &str) -> (u16, Value) {
        (200, json!({"choices": [{"message": {"content": content}, "finish_reason": finish}]}))
    }

    type Recorded<T> = Arc<std::sync::Mutex<Vec<T>>>;

    fn summarizer_recording(replies: Vec<(u16, Value)>) -> (LlmSummarizer, Recorded<u64>, Recorded<bool>) {
        let budgets = Arc::new(std::sync::Mutex::new(vec![]));
        let reasoning = Arc::new(std::sync::Mutex::new(vec![]));
        let api = FakeChat {
            replies: std::sync::Mutex::new(replies.into()),
            budgets: budgets.clone(),
            reasoning: reasoning.clone(),
        };
        let cfg = LlmConfig { api_key: "k".into(), ..LlmConfig::default() };
        (LlmSummarizer::with_api(None, Box::new(api), cfg), budgets, reasoning)
    }

    fn summarizer(replies: Vec<(u16, Value)>) -> (LlmSummarizer, Arc<std::sync::Mutex<Vec<u64>>>) {
        let (s, budgets, _) = summarizer_recording(replies);
        (s, budgets)
    }

    #[tokio::test]
    async fn low_reasoning_is_dropped_once_the_provider_rejects_it() {
        let (s, _, reasoning) = summarizer_recording(vec![
            (400, json!({"error": "unknown parameter: reasoning"})),
            reply(Some(FINAL), "stop"),
            reply(Some(FINAL), "stop"),
            reply(Some(FINAL), "stop"),
        ]);
        s.summarize("short", DetailLevel::Detailed).await.unwrap();
        s.summarize("short", DetailLevel::Detailed).await.unwrap();
        s.summarize("short", DetailLevel::Standard).await.unwrap();
        assert_eq!(*reasoning.lock().unwrap(), vec![true, false, false, false]);
    }

    #[tokio::test]
    async fn rejected_large_budget_steps_down_and_is_remembered() {
        // OpenAI-like provider: rejects `reasoning` and anything above 16384 completion tokens
        let bad = (400, json!({"error": "max_tokens is too large"}));
        let (s, budgets, reasoning) = summarizer_recording(vec![
            bad.clone(),
            bad.clone(),
            reply(Some(FINAL), "stop"),
            reply(Some(FINAL), "stop"),
        ]);
        s.summarize("short", DetailLevel::Detailed).await.unwrap();
        s.summarize("short", DetailLevel::Detailed).await.unwrap();
        assert_eq!(*budgets.lock().unwrap(), vec![32000, 32000, 16384, 16384]);
        assert_eq!(*reasoning.lock().unwrap(), vec![true, false, false, false]);
    }

    #[tokio::test]
    async fn unrelated_rejection_does_not_disable_reasoning() {
        let bad = (400, json!({"error": "context length exceeded"}));
        let (s, budgets, reasoning) = summarizer_recording(vec![
            bad.clone(),
            bad.clone(),
            bad.clone(),
            bad.clone(),
            bad.clone(),
            reply(Some(FINAL), "stop"),
        ]);
        assert!(s.summarize("short", DetailLevel::Detailed).await.is_err());
        assert_eq!(*budgets.lock().unwrap(), vec![32000, 32000, 16384, 8192, 4000]);
        // nothing succeeded, so neither the reasoning flag nor a budget cap was learned
        s.summarize("short", DetailLevel::Detailed).await.unwrap();
        assert_eq!(budgets.lock().unwrap()[5], 32000);
        assert!(reasoning.lock().unwrap()[5]);
    }

    fn long_transcript(lines: usize) -> String {
        (0..lines).map(|i| format!("[Speaker A]: line {i} {}\n", "x".repeat(90))).collect()
    }

    const FINAL: &str = r#"{"summary":"final","key_points":[],"action_items":[],"next_steps":""}"#;

    #[tokio::test]
    async fn summarize_without_api_key_errors() {
        let s = LlmSummarizer::with_api(None, Box::new(HttpChat::new()), LlmConfig::default());
        assert!(s.summarize("hi", DetailLevel::Standard).await.unwrap_err().to_string().contains("not configured"));
    }

    #[tokio::test]
    async fn partial_chunk_failure_still_consolidates() {
        let (s, budgets) = summarizer(vec![
            reply(Some("c1"), "stop"),
            (500, json!({})),
            reply(Some("c3"), "stop"),
            reply(Some(FINAL), "stop"),
        ]);
        let m = s.summarize(&long_transcript(150), DetailLevel::Standard).await.unwrap();
        assert_eq!(m.summary, "final");
        assert_eq!(budgets.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn reasoning_budget_retries_with_larger_budget() {
        let (s, budgets) = summarizer(vec![
            reply(None, "length"),
            reply(Some("c1"), "stop"),
            reply(Some("c2"), "stop"),
            reply(Some(FINAL), "stop"),
        ]);
        s.summarize(&long_transcript(100), DetailLevel::Standard).await.unwrap();
        assert_eq!(&budgets.lock().unwrap()[..2], &[2000, 4000]);
    }

    #[tokio::test]
    async fn consecutive_failures_fall_back_to_single_pass() {
        let (s, budgets) = summarizer(vec![
            reply(None, "length"),
            reply(None, "length"),
            reply(None, "length"),
            reply(None, "length"),
            reply(Some(FINAL), "stop"),
        ]);
        let m = s.summarize(&long_transcript(150), DetailLevel::Standard).await.unwrap();
        assert_eq!(m.summary, "final");
        assert_eq!(*budgets.lock().unwrap(), vec![2000, 4000, 2000, 4000, MINUTES_MAX_TOKENS as u64]);
    }

    #[tokio::test]
    async fn summarize_propagates_parse_error() {
        let (s, _) = summarizer(vec![reply(Some("no json here"), "stop")]);
        assert!(s.summarize("short", DetailLevel::Standard).await.is_err());
    }

    #[test]
    fn title_is_cleaned() {
        assert_eq!(clean_title("  “季度复盘”\n"), "季度复盘");
    }

    #[test]
    fn parse_detailed_fields_and_drop_malformed_topics() {
        let m = parse_response(
            r#"{"summary":"s","topics":[{"title":"排期","background":"b","discussion":"d","conclusion":"c"},"bad",{"x":1},{"title":"仅标题"}],
               "decisions":["推迟到第15周"],"key_figures":["0.3%"],"open_questions":["待CPO确认"]}"#,
        )
        .unwrap();
        assert_eq!(
            m.topics,
            json!([
                {"title": "排期", "background": "b", "discussion": "d", "conclusion": "c"},
                {"title": "仅标题", "background": "", "discussion": "", "conclusion": ""}
            ])
        );
        assert_eq!(m.decisions, json!(["推迟到第15周"]));
        assert_eq!(m.key_figures, json!(["0.3%"]));
        assert_eq!(m.open_questions, json!(["待CPO确认"]));
    }

    #[test]
    fn parse_without_detailed_fields_yields_empty_arrays() {
        let m = parse_response(r#"{"summary":"s","topics":"none"}"#).unwrap();
        assert_eq!(
            (m.topics, m.decisions, m.key_figures, m.open_questions),
            (json!([]), json!([]), json!([]), json!([]))
        );
    }

    #[test]
    fn salvage_keeps_completed_topics() {
        let m = parse_response(
            r#"{"summary":"s","topics":[{"title":"A","background":"b","discussion":"d","conclusion":"c"},{"title":"B","discussion":"被截"#,
        )
        .unwrap();
        assert_eq!(m.topics.as_array().unwrap()[0]["title"], "A");
    }

    #[test]
    fn system_prompt_lists_fields_per_level() {
        for en in [false, true] {
            let detailed = prompts::system_prompt(DetailLevel::Detailed, en);
            for field in ["\"topics\"", "\"decisions\"", "\"key_figures\"", "\"open_questions\""] {
                assert!(detailed.contains(field), "{field} missing (en={en})");
            }
            for level in [DetailLevel::Concise, DetailLevel::Standard] {
                let p = prompts::system_prompt(level, en);
                assert!(p.contains("\"summary\"") && p.contains("\"action_items\""));
                assert!(!p.contains("\"topics\""));
            }
        }
        assert!(prompts::system_prompt(DetailLevel::Standard, false).contains("2-3 句话"));
        assert!(prompts::system_prompt(DetailLevel::Concise, true).contains("1-2 sentences"));
    }

    #[test]
    fn detail_level_setting_defaults_to_detailed() {
        assert_eq!(DetailLevel::from_setting(None), DetailLevel::Detailed);
        assert_eq!(DetailLevel::from_setting(Some("")), DetailLevel::Detailed);
        assert_eq!(DetailLevel::from_setting(Some("standard")), DetailLevel::Standard);
        assert_eq!(DetailLevel::parse("bogus"), None);
    }

    #[tokio::test]
    async fn detailed_minutes_retry_only_without_usable_content() {
        let (s, budgets) = summarizer(vec![reply(None, "length"), reply(Some(FINAL), "stop")]);
        let m = s.summarize("short", DetailLevel::Detailed).await.unwrap();
        assert_eq!(m.summary, "final");
        assert_eq!(*budgets.lock().unwrap(), vec![32000, 64000]);

        // truncated-but-salvageable output is kept without a retry
        let (s, budgets) = summarizer(vec![reply(
            Some(r#"{"summary": "partial", "decisions": ["d"], "topics": [{"title": "A"}, {"title": "被截"#),
            "length",
        )]);
        let m = s.summarize("short", DetailLevel::Detailed).await.unwrap();
        assert_eq!((m.summary.as_str(), m.decisions.clone()), ("partial", json!(["d"])));
        assert_eq!(budgets.lock().unwrap().len(), 1);

        // other levels keep the old behaviour (no retry)
        let (s, budgets) = summarizer(vec![reply(None, "length")]);
        assert!(s.summarize("short", DetailLevel::Standard).await.is_err());
        assert_eq!(*budgets.lock().unwrap(), vec![MINUTES_MAX_TOKENS as u64]);
    }

    #[tokio::test]
    async fn detailed_level_uses_larger_budgets() {
        let (s, budgets) = summarizer(vec![reply(Some(FINAL), "stop")]);
        s.summarize("short", DetailLevel::Detailed).await.unwrap();
        assert_eq!(*budgets.lock().unwrap(), vec![DETAILED_MINUTES_MAX_TOKENS as u64]);

        let (s, budgets) = summarizer(vec![
            reply(None, "length"),
            reply(Some("c1"), "stop"),
            reply(Some("c2"), "stop"),
            reply(Some(FINAL), "stop"),
        ]);
        s.summarize(&long_transcript(100), DetailLevel::Detailed).await.unwrap();
        assert_eq!(*budgets.lock().unwrap(), vec![3000, 6000, 3000, DETAILED_MINUTES_MAX_TOKENS as u64]);
    }
}
