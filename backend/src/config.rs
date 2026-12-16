//! Recording / diarization configuration loaded from the settings table.

use std::collections::HashMap;

use serde_json::Value;

use crate::db::{as_f64, as_i64, Db};

#[derive(Debug, Clone, PartialEq)]
pub struct RecordingConfig {
    /// "vad" | "fixed" | "hybrid"
    pub segmentation_strategy: String,
    pub max_segment_duration: f64,
    pub fixed_chunk_duration: f64,
    pub vad_threshold: f64,
    pub vad_silence_frames: u32,
    pub vad_speech_confirm_frames: u32,
    pub vad_hangover_frames: u32,
    /// Minimum speech segment: 32000 bytes = 1 s of 16 kHz PCM16
    pub min_speech_bytes: usize,
    /// 0.25 s leading context (8000 bytes) carried into the next segment
    pub context_bytes: usize,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            segmentation_strategy: "hybrid".into(),
            max_segment_duration: 15.0,
            fixed_chunk_duration: 30.0,
            vad_threshold: 0.6,
            vad_silence_frames: 8,
            vad_speech_confirm_frames: 3,
            vad_hangover_frames: 3,
            min_speech_bytes: 32000,
            context_bytes: 8000,
        }
    }
}

pub const CONTEXT_BYTES: usize = 8000;

fn parse_f64(s: &HashMap<String, String>, key: &str) -> Option<f64> {
    s.get(key).filter(|v| !v.is_empty()).and_then(|v| v.trim().parse().ok())
}

fn parse_u32(s: &HashMap<String, String>, key: &str) -> Option<u32> {
    s.get(key).filter(|v| !v.is_empty()).and_then(|v| v.trim().parse().ok())
}

impl RecordingConfig {
    /// Defaults overridden by `recording_*` settings.
    pub fn load_defaults(db: &Db) -> Self {
        let s = db.settings_str().unwrap_or_default();
        let mut c = Self::default();
        if let Some(v) = s.get("recording_segmentation_strategy").filter(|v| !v.is_empty()) {
            c.segmentation_strategy = v.clone();
        }
        if let Some(v) = parse_f64(&s, "recording_max_segment_duration") {
            c.max_segment_duration = v;
        }
        if let Some(v) = parse_f64(&s, "recording_fixed_chunk_duration") {
            c.fixed_chunk_duration = v;
        }
        if let Some(v) = parse_f64(&s, "recording_vad_threshold") {
            c.vad_threshold = v;
        }
        if let Some(v) = parse_u32(&s, "recording_vad_silence_frames") {
            c.vad_silence_frames = v;
        }
        if let Some(v) = parse_u32(&s, "recording_vad_speech_confirm_frames") {
            c.vad_speech_confirm_frames = v;
        }
        if let Some(v) = parse_u32(&s, "recording_vad_hangover_frames") {
            c.vad_hangover_frames = v;
        }
        c
    }

    /// Apply per-request overrides (`config` object of `/api/record/start`).
    pub fn with_overrides(mut self, o: &Value) -> Self {
        if let Some(v) = o.get("segmentation_strategy").and_then(Value::as_str) {
            self.segmentation_strategy = v.to_string();
        }
        if let Some(v) = o.get("max_segment_duration").and_then(as_f64) {
            self.max_segment_duration = v;
        }
        if let Some(v) = o.get("fixed_chunk_duration").and_then(as_f64) {
            self.fixed_chunk_duration = v;
        }
        if let Some(v) = o.get("vad_threshold").and_then(as_f64) {
            self.vad_threshold = v;
        }
        if let Some(v) = o.get("vad_silence_frames").and_then(as_i64) {
            self.vad_silence_frames = v.max(0) as u32;
        }
        if let Some(v) = o.get("vad_speech_confirm_frames").and_then(as_i64) {
            self.vad_speech_confirm_frames = v.max(0) as u32;
        }
        if let Some(v) = o.get("vad_hangover_frames").and_then(as_i64) {
            self.vad_hangover_frames = v.max(0) as u32;
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiarizationConfig {
    pub enabled: bool,
    pub match_threshold: f64,
    pub margin: f64,
    pub max_speakers: i64,
    pub recluster: bool,
}

impl DiarizationConfig {
    pub fn load(db: &Db) -> Self {
        let s = db.settings_str().unwrap_or_default();
        let b = |k: &str, d: bool| match s.get(k) {
            None => d,
            Some(v) if v.is_empty() => d,
            Some(v) => v.to_lowercase() != "false",
        };
        let f = |k: &str, d: f64| parse_f64(&s, k).unwrap_or(d);
        let i = |k: &str, d: i64| parse_f64(&s, k).map(|v| v as i64).unwrap_or(d);
        Self {
            enabled: b("diarization_enabled", true),
            match_threshold: f("diarization_match_threshold", 0.70),
            margin: f("diarization_margin", 0.10),
            max_speakers: i("diarization_max_speakers", 6),
            recluster: b("diarization_recluster", true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_override_defaults_and_request_overrides_settings() {
        let db = Db::open_in_memory().unwrap();
        for (k, v) in [
            ("recording_segmentation_strategy", "vad"),
            ("recording_max_segment_duration", "20"),
            ("recording_vad_silence_frames", "5"),
        ] {
            db.execute("INSERT INTO settings (key, value) VALUES (?1, ?2)", [k, v]).unwrap();
        }
        let c = RecordingConfig::load_defaults(&db);
        assert_eq!(c.segmentation_strategy, "vad");
        assert_eq!(c.max_segment_duration, 20.0);
        assert_eq!(c.vad_silence_frames, 5);
        assert_eq!(c.fixed_chunk_duration, 30.0);
        let c = c.with_overrides(&json!({"segmentation_strategy": "fixed", "fixed_chunk_duration": "10"}));
        assert_eq!(c.segmentation_strategy, "fixed");
        assert_eq!(c.fixed_chunk_duration, 10.0);
    }

    #[test]
    fn diarization_bool_parsing() {
        let db = Db::open_in_memory().unwrap();
        db.execute("INSERT INTO settings (key, value) VALUES ('diarization_enabled', 'False')", []).unwrap();
        db.execute("INSERT INTO settings (key, value) VALUES ('diarization_max_speakers', '4.0')", []).unwrap();
        let c = DiarizationConfig::load(&db);
        assert!(!c.enabled);
        assert!(c.recluster);
        assert_eq!(c.max_speakers, 4);
    }
}
