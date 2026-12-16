//! Cloud STT engine (OpenAI-compatible `/audio/transcriptions`) with output validation.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::Serialize;

use crate::db::Db;
use crate::wav;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FileSegment {
    pub start_time: f64,
    pub end_time: f64,
    pub text: String,
}

#[async_trait]
pub trait Transcriber: Send + Sync {
    async fn reload_config(&self);
    async fn transcribe_with_validation(&self, audio: &[u8]) -> Option<String>;
    /// Like `transcribe_with_validation`, passing preceding transcript text as the Whisper `prompt`.
    async fn transcribe_with_prompt(&self, audio: &[u8], prompt: Option<&str>) -> Option<String> {
        let _ = prompt;
        self.transcribe_with_validation(audio).await
    }
    async fn transcribe_file(&self, path: &Path) -> Result<Vec<FileSegment>>;
    fn call_count(&self) -> u64;
    fn estimated_cost(&self) -> f64;
}

#[derive(Debug, Clone)]
struct SttConfig {
    api_key: String,
    base_url: String,
    model: String,
    language: String,
}

pub struct SttEngine {
    db: Db,
    http: reqwest::Client,
    config: Mutex<SttConfig>,
    stats: Mutex<(u64, f64)>,
}

/// Whole-file upload limit; larger files use a sliding window.
pub const MAX_WHOLE_FILE_BYTES: u64 = 25 * 1024 * 1024;
const WINDOW_DURATION: f64 = 20.0;
const WINDOW_STEP: f64 = 10.0;

/// Shared HTTP client. Certificate verification is disabled on purpose for
/// corporate networks with TLS-inspecting proxies (same as the Python backend).
pub fn insecure_client() -> reqwest::Client {
    reqwest::Client::builder().danger_accept_invalid_certs(true).build().expect("http client")
}

impl SttEngine {
    pub fn new(db: Db) -> Self {
        Self {
            db,
            http: insecure_client(),
            config: Mutex::new(SttConfig {
                api_key: String::new(),
                base_url: "https://api.openai.com/v1".into(),
                model: "whisper-1".into(),
                language: "zh".into(),
            }),
            stats: Mutex::new((0, 0.0)),
        }
    }

    fn cfg(&self) -> SttConfig {
        self.config.lock().unwrap().clone()
    }

    async fn ensure_config(&self) {
        if self.cfg().api_key.is_empty() {
            self.reload_config().await;
        }
    }

    pub async fn transcribe(&self, audio: &[u8]) -> Option<String> {
        self.transcribe_prompted(audio, None).await
    }

    /// Transcribe with an optional `prompt`; if the provider rejects the request, retry once without it.
    pub async fn transcribe_prompted(&self, audio: &[u8], prompt: Option<&str>) -> Option<String> {
        let prompt = prompt.map(str::trim).filter(|p| !p.is_empty());
        match self.request(audio, prompt).await {
            Ok(text) => text,
            Err(status) if prompt.is_some() && (400..500).contains(&status) => {
                tracing::warn!("STT rejected request with prompt ({}), retrying without prompt", status);
                self.request(audio, None).await.unwrap_or(None)
            }
            Err(_) => None,
        }
    }

    /// `Err(status)` for non-200 HTTP responses; `Ok(None)` for other failures or empty text.
    async fn request(&self, audio: &[u8], prompt: Option<&str>) -> Result<Option<String>, u16> {
        self.ensure_config().await;
        let cfg = self.cfg();
        if cfg.api_key.is_empty() {
            tracing::error!("No API key configured for STT");
            return Ok(None);
        }
        if audio.len() < 1600 {
            return Ok(None);
        }
        let wav_bytes = wav::encode_wav_pcm16(audio, 16000);
        let Ok(part) = reqwest::multipart::Part::bytes(wav_bytes).file_name("audio.wav").mime_str("audio/wav") else {
            return Ok(None);
        };
        let mut form = reqwest::multipart::Form::new().text("model", cfg.model.clone()).part("file", part);
        if !cfg.language.is_empty() && cfg.language != "auto" {
            form = form.text("language", cfg.language.clone());
        }
        if let Some(p) = prompt {
            form = form.text("prompt", p.to_string());
        }
        let resp = self
            .http
            .post(format!("{}/audio/transcriptions", cfg.base_url))
            .bearer_auth(&cfg.api_key)
            .multipart(form)
            .timeout(Duration::from_secs(30))
            .send()
            .await;
        match resp {
            Ok(r) if r.status().as_u16() == 200 => {
                {
                    let mut s = self.stats.lock().unwrap();
                    s.0 += 1;
                    s.1 += audio.len() as f64 / (16000.0 * 2.0 * 60.0) * 0.006;
                }
                match r.json::<serde_json::Value>().await {
                    Ok(v) => {
                        let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("").trim().to_string();
                        if !text.is_empty() {
                            return Ok(Some(text));
                        }
                    }
                    Err(e) => tracing::error!("STT error: {}", e),
                }
            }
            Ok(r) => {
                let status = r.status().as_u16();
                let body = r.text().await.unwrap_or_default();
                tracing::error!("STT API error: {} - {}", status, body);
                return Err(status);
            }
            Err(e) => tracing::error!("STT error: {}", e),
        }
        Ok(None)
    }

    async fn transcribe_whole(&self, audio: &[u8], bytes_per_sec: usize) -> Vec<FileSegment> {
        let Some(text) = self.transcribe_with_validation(audio).await else {
            return vec![];
        };
        let total_duration = audio.len() as f64 / bytes_per_sec as f64;
        let segments = proportional_segments(&split_sentences(&text), total_duration);
        tracing::info!("Whole-file: {} sentences from {:.1}s audio", segments.len(), total_duration);
        segments
    }

    async fn transcribe_sliding(&self, audio: &[u8], bytes_per_sec: usize) -> Vec<FileSegment> {
        let window = (WINDOW_DURATION * bytes_per_sec as f64) as usize;
        let step = (WINDOW_STEP * bytes_per_sec as f64) as usize;
        let total_windows = (audio.len().saturating_sub(window) / step + 1).max(1);
        let mut results = vec![];
        for i in 0..total_windows {
            let start = i * step;
            let end = (start + window).min(audio.len());
            let chunk = &audio[start.min(end)..end];
            if chunk.len() < step && i > 0 {
                break;
            }
            if let Some(text) = self.transcribe_with_validation(chunk).await {
                results.push(FileSegment {
                    start_time: round2(start as f64 / bytes_per_sec as f64),
                    end_time: round2(end as f64 / bytes_per_sec as f64),
                    text: text.trim().to_string(),
                });
            }
            if i + 1 < total_windows {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        tracing::info!("Sliding-window: {}/{} windows produced text", results.len(), total_windows);
        results
    }
}

#[async_trait]
impl Transcriber for SttEngine {
    async fn reload_config(&self) {
        let s = self.db.settings_str().unwrap_or_default();
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let non_empty = |k: &str| s.get(k).filter(|v| !v.is_empty()).cloned();
        let cfg = SttConfig {
            api_key: non_empty("stt_api_key").or_else(|| env("MEMO_API_KEY")).unwrap_or_default(),
            base_url: non_empty("stt_api_base_url")
                .or_else(|| env("MEMO_STT_API_BASE_URL"))
                .unwrap_or_else(|| "https://api.openai.com/v1".into()),
            model: s.get("stt_model").cloned().unwrap_or_else(|| "whisper-1".into()),
            language: s.get("stt_language").cloned().unwrap_or_else(|| "zh".into()),
        };
        *self.config.lock().unwrap() = cfg;
    }

    async fn transcribe_with_validation(&self, audio: &[u8]) -> Option<String> {
        let text = self.transcribe(audio).await?;
        validate_transcript(&text, audio.len())
    }

    async fn transcribe_with_prompt(&self, audio: &[u8], prompt: Option<&str>) -> Option<String> {
        let text = self.transcribe_prompted(audio, prompt).await?;
        validate_transcript(&text, audio.len())
    }

    async fn transcribe_file(&self, path: &Path) -> Result<Vec<FileSegment>> {
        let file_size = std::fs::metadata(path)?.len();
        tracing::info!(
            "transcribe_file: {} ({:.1} MB), mode={}",
            path.display(),
            file_size as f64 / (1024.0 * 1024.0),
            if file_size < MAX_WHOLE_FILE_BYTES { "whole" } else { "sliding" }
        );
        let data = wav::read_wav(path)?;
        let bytes_per_sec = data.sample_rate as usize * 2;
        Ok(if file_size < MAX_WHOLE_FILE_BYTES {
            self.transcribe_whole(&data.frames, bytes_per_sec).await
        } else {
            self.transcribe_sliding(&data.frames, bytes_per_sec).await
        })
    }

    fn call_count(&self) -> u64 {
        self.stats.lock().unwrap().0
    }

    fn estimated_cost(&self) -> f64 {
        self.stats.lock().unwrap().1
    }
}

fn is_punctuation_char(c: char) -> bool {
    c.is_whitespace()
        || ('\u{3000}'..='\u{303f}').contains(&c)
        || ('\u{ff00}'..='\u{ffef}').contains(&c)
        || "，。！？、；：\"…—～·-.,!?;:'()[]{}<>".contains(c)
}

/// Three-layer ASR output check: punctuation-only, meaningful-char ratio, chars per second.
pub fn validate_transcript(text: &str, audio_len: usize) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.chars().all(is_punctuation_char) {
        tracing::info!("Validation rejected: punctuation-only output: {}", truncate_chars(text, 80));
        return None;
    }
    let total = text.chars().count();
    let meaningful = text
        .chars()
        .filter(|&c| {
            ('\u{4e00}'..='\u{9fff}').contains(&c)
                || ('\u{3400}'..='\u{4dbf}').contains(&c)
                || c.is_ascii_alphabetic()
                || c.is_ascii_digit()
        })
        .count();
    if total > 0 && (meaningful as f64) / (total as f64) < 0.3 {
        tracing::info!("Validation rejected: low meaningful char ratio, text={}", truncate_chars(text, 80));
        return None;
    }
    let duration = audio_len as f64 / (16000.0 * 2.0);
    if duration > 0.0 && total as f64 / duration > 35.0 {
        tracing::info!("Validation rejected: too many chars ({:.1} chars/s)", total as f64 / duration);
        return None;
    }
    Some(text.to_string())
}

/// Split after `。！？` or newline, swallowing following whitespace.
pub fn split_sentences(text: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        current.push(c);
        if matches!(c, '。' | '！' | '？' | '\n') {
            while chars.peek().is_some_and(|n| n.is_whitespace()) {
                chars.next();
            }
            parts.push(std::mem::take(&mut current));
        }
    }
    parts.push(current);
    parts.into_iter().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()
}

/// Assign timestamps proportionally to sentence length.
pub fn proportional_segments(sentences: &[String], total_duration: f64) -> Vec<FileSegment> {
    let total_chars: usize = sentences.iter().map(|s| s.chars().count()).sum();
    if total_chars == 0 {
        return vec![];
    }
    let mut pos = 0usize;
    sentences
        .iter()
        .map(|s| {
            let len = s.chars().count();
            let start = pos as f64 / total_chars as f64 * total_duration;
            let end = start + total_duration * len as f64 / total_chars as f64;
            pos += len;
            FileSegment { start_time: round2(start), end_time: round2(end), text: s.trim().to_string() }
        })
        .collect()
}

pub fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

pub fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local STT stub that rejects requests carrying a `prompt` field with HTTP 400.
    #[tokio::test]
    async fn prompt_is_sent_and_dropped_when_provider_rejects_it() {
        use axum::response::IntoResponse;
        let seen = std::sync::Arc::new(Mutex::new(Vec::<bool>::new()));
        let log = seen.clone();
        let app = axum::Router::new().route(
            "/audio/transcriptions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let log = log.clone();
                async move {
                    let has_prompt = String::from_utf8_lossy(&body).contains("name=\"prompt\"");
                    log.lock().unwrap().push(has_prompt);
                    if has_prompt {
                        (axum::http::StatusCode::BAD_REQUEST, "prompt not supported").into_response()
                    } else {
                        axum::Json(serde_json::json!({"text": "你好"})).into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let db = Db::open_in_memory().unwrap();
        db.execute("INSERT INTO settings (key, value) VALUES ('stt_api_key', 'k')", []).unwrap();
        db.execute(
            "INSERT INTO settings (key, value) VALUES ('stt_api_base_url', ?1)",
            [format!("http://127.0.0.1:{port}")],
        )
        .unwrap();
        let engine = SttEngine::new(db);
        engine.reload_config().await;
        let text = engine.transcribe_prompted(&vec![0u8; 32000], Some("上一段的文字")).await;
        assert_eq!(text.as_deref(), Some("你好"));
        assert_eq!(*seen.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn rejects_punctuation_only() {
        assert_eq!(validate_transcript("。。，！ ...", 32000), None);
    }

    #[test]
    fn rejects_low_meaningful_ratio() {
        assert_eq!(validate_transcript("@@##$$%%a", 64000), None);
    }

    #[test]
    fn rejects_hallucinated_length() {
        let long = "字".repeat(100);
        assert_eq!(validate_transcript(&long, 32000), None);
        assert_eq!(validate_transcript(&long, 32000 * 3), Some(long));
    }

    #[test]
    fn splits_sentences_on_cjk_terminators() {
        assert_eq!(split_sentences("你好。 今天开会！好的\n结束"), vec!["你好。", "今天开会！", "好的", "结束"]);
    }

    #[test]
    fn proportional_timestamps() {
        let segs = proportional_segments(&["ab".into(), "cd".into()], 4.0);
        assert_eq!(segs[0].start_time, 0.0);
        assert_eq!(segs[0].end_time, 2.0);
        assert_eq!(segs[1].start_time, 2.0);
        assert_eq!(segs[1].end_time, 4.0);
    }
}
