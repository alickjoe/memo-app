//! Meeting-minutes generation via an OpenAI-compatible chat completions API.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use super::prompts;
use crate::db::Db;
use crate::stt::{insecure_client, truncate_chars};

/// Minutes output budget (v1.3.4: 2000 truncated long-meeting JSON).
pub const MINUTES_MAX_TOKENS: u32 = 4000;
/// Per-chunk summary budget (reasoning models burn 500 entirely, v1.3.5).
pub const CHUNK_SUMMARY_MAX_TOKENS: u32 = 2000;
/// Retry budget when a chunk exhausted its budget on reasoning (v1.3.6).
pub const CHUNK_SUMMARY_RETRY_MAX_TOKENS: u32 = 4000;
pub const TITLE_MAX_TOKENS: u32 = 2000;
const LONG_TEXT_THRESHOLD: usize = 8000;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Minutes {
    pub summary: String,
    pub key_points: Value,
    pub action_items: Value,
    pub next_steps: String,
    pub raw_response: String,
}

#[async_trait]
pub trait Summarize: Send + Sync {
    async fn reload_config(&self);
    async fn summarize(&self, transcript: &str) -> Result<Minutes>;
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
}

impl LlmSummarizer {
    pub fn new(db: Db) -> Self {
        Self::with_api(Some(db), Box::new(HttpChat::new()), LlmConfig::default())
    }

    pub fn with_api(db: Option<Db>, api: Box<dyn ChatApi>, config: LlmConfig) -> Self {
        Self { db, api, config: Mutex::new(config), stats: Mutex::new((0, 0.0)) }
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
        let cfg = self.cfg();
        let body = json!({
            "model": cfg.model,
            "messages": messages,
            "temperature": 0.3,
            "max_tokens": max_tokens,
        });
        self.api
            .post(&format!("{}/chat/completions", cfg.base_url), &cfg.api_key, body, Duration::from_secs(timeout))
            .await
    }

    /// Full minutes call (system + user prompt), parsed into `Minutes`.
    pub async fn call_llm(&self, text: &str) -> Result<Minutes> {
        let en = self.is_en();
        let system = if en { prompts::EN_SYSTEM_PROMPT } else { prompts::DEFAULT_SYSTEM_PROMPT };
        let messages = json!([
            {"role": "system", "content": system},
            {"role": "user", "content": prompts::user_prompt(text, en)},
        ]);
        let (status, body) = self.post_chat(messages, MINUTES_MAX_TOKENS, 120).await?;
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
        if content.is_empty() {
            bail!("LLM returned empty content");
        }
        if choice.get("finish_reason").and_then(|f| f.as_str()) == Some("length") {
            tracing::warn!(
                "LLM minutes output hit max_tokens={} (finish_reason=length), salvaging partial JSON",
                MINUTES_MAX_TOKENS
            );
        }
        if let Some(usage) = data.get("usage").filter(|u| u.as_object().is_some_and(|o| !o.is_empty())) {
            let p = usage.get("prompt_tokens").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let c = usage.get("completion_tokens").and_then(|v| v.as_f64()).unwrap_or(0.0);
            self.stats.lock().unwrap().1 += p * 0.15 / 1_000_000.0 + c * 0.60 / 1_000_000.0;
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

    async fn summarize_long_text(&self, text: &str) -> Result<Minutes> {
        let chunks = split_chunks(text, 6000, 8);
        let en = self.is_en();
        let mut summaries = vec![];
        let mut failed = 0;
        let mut consecutive = 0;
        for (i, chunk) in chunks.iter().enumerate() {
            let prompt = prompts::chunk_prompt(chunk, i + 1, chunks.len(), en);
            let (mut result, mut failure) = self.call_llm_for_chunk(&prompt, CHUNK_SUMMARY_MAX_TOKENS).await;
            if result.is_none() && failure == Some(ChunkFailure::ReasoningBudget) {
                tracing::warn!(
                    "Chunk {}/{} exhausted max_tokens={} on reasoning; retrying at max_tokens={}",
                    i + 1,
                    chunks.len(),
                    CHUNK_SUMMARY_MAX_TOKENS,
                    CHUNK_SUMMARY_RETRY_MAX_TOKENS
                );
                (result, failure) = self.call_llm_for_chunk(&prompt, CHUNK_SUMMARY_RETRY_MAX_TOKENS).await;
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
            return self.call_llm(&prompts::consolidate_prompt(&combined, en)).await;
        }
        tracing::warn!("Falling back to single-pass generation on truncated transcript ({} chunks)", chunks.len());
        self.call_llm(&truncate_for_single_call(text, 8000, 3000)).await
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
    }

    async fn summarize(&self, transcript: &str) -> Result<Minutes> {
        self.ensure_config().await;
        if self.cfg().api_key.is_empty() {
            tracing::error!("No API key configured for LLM");
            bail!("LLM API key not configured");
        }
        if transcript.chars().count() > LONG_TEXT_THRESHOLD {
            return self.summarize_long_text(transcript).await;
        }
        self.call_llm(transcript).await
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

/// Split on line boundaries (keeping line endings), hard-split oversize lines, cap chunk count.
pub fn split_chunks(text: &str, chunk_size: usize, max_chunks: usize) -> Vec<String> {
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
    if out.len() > max_chunks {
        tracing::warn!(
            "Transcript too long: using first {} chunks, {} trailing chunks omitted",
            max_chunks,
            out.len() - max_chunks
        );
        out.truncate(max_chunks);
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
        let chunks = split_chunks(&text, 6000, 8);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].starts_with('a') && chunks[1].starts_with('b'));
    }

    #[test]
    fn split_chunks_hard_splits_and_caps() {
        assert_eq!(split_chunks(&"x".repeat(13000), 6000, 8).len(), 3);
        assert_eq!(split_chunks(&"y\n".repeat(60000), 6000, 8).len(), 8);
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
    }

    #[async_trait]
    impl ChatApi for FakeChat {
        async fn post(&self, _url: &str, _key: &str, body: Value, _t: Duration) -> Result<(u16, String)> {
            self.budgets.lock().unwrap().push(body["max_tokens"].as_u64().unwrap());
            let (s, v) = self.replies.lock().unwrap().pop_front().expect("unexpected call");
            Ok((s, v.to_string()))
        }
    }

    fn reply(content: Option<&str>, finish: &str) -> (u16, Value) {
        (200, json!({"choices": [{"message": {"content": content}, "finish_reason": finish}]}))
    }

    fn summarizer(replies: Vec<(u16, Value)>) -> (LlmSummarizer, Arc<std::sync::Mutex<Vec<u64>>>) {
        let budgets = Arc::new(std::sync::Mutex::new(vec![]));
        let api = FakeChat { replies: std::sync::Mutex::new(replies.into()), budgets: budgets.clone() };
        let cfg = LlmConfig { api_key: "k".into(), ..LlmConfig::default() };
        (LlmSummarizer::with_api(None, Box::new(api), cfg), budgets)
    }

    fn long_transcript(lines: usize) -> String {
        (0..lines).map(|i| format!("[Speaker A]: line {i} {}\n", "x".repeat(90))).collect()
    }

    const FINAL: &str = r#"{"summary":"final","key_points":[],"action_items":[],"next_steps":""}"#;

    #[tokio::test]
    async fn summarize_without_api_key_errors() {
        let s = LlmSummarizer::with_api(None, Box::new(HttpChat::new()), LlmConfig::default());
        assert!(s.summarize("hi").await.unwrap_err().to_string().contains("not configured"));
    }

    #[tokio::test]
    async fn partial_chunk_failure_still_consolidates() {
        let (s, budgets) = summarizer(vec![
            reply(Some("c1"), "stop"),
            (500, json!({})),
            reply(Some("c3"), "stop"),
            reply(Some(FINAL), "stop"),
        ]);
        let m = s.summarize(&long_transcript(150)).await.unwrap();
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
        s.summarize(&long_transcript(100)).await.unwrap();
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
        let m = s.summarize(&long_transcript(150)).await.unwrap();
        assert_eq!(m.summary, "final");
        assert_eq!(*budgets.lock().unwrap(), vec![2000, 4000, 2000, 4000, MINUTES_MAX_TOKENS as u64]);
    }

    #[tokio::test]
    async fn summarize_propagates_parse_error() {
        let (s, _) = summarizer(vec![reply(Some("no json here"), "stop")]);
        assert!(s.summarize("short").await.is_err());
    }

    #[test]
    fn title_is_cleaned() {
        assert_eq!(clean_title("  “季度复盘”\n"), "季度复盘");
    }
}
