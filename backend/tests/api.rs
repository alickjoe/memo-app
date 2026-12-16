//! Router + pipeline integration tests with fake engines (ports of the former pytest suite:
//! recording API, settings, segmentation strategies, task feedback, WebSocket pushes).

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use memo_backend::audio::capture::{AudioSource, DeviceSignalInfo, SwitchCallback};
use memo_backend::audio::vad::{Vad, VadState};
use memo_backend::config::RecordingConfig;
use memo_backend::db::Db;
use memo_backend::diarization::embedding::Embedder;
use memo_backend::diarization::speaker::SpeakerDiarizer;
use memo_backend::llm::prompts::DetailLevel;
use memo_backend::llm::summarizer::{Minutes, Summarize};
use memo_backend::pipeline;
use memo_backend::state::{AppState, Shared};
use memo_backend::stt::{FileSegment, Transcriber};
use serde_json::{json, Value};
use tower::ServiceExt;

// ---------------------------------------------------------------- fakes

#[derive(Default)]
struct FakeCapture {
    chunks: Mutex<VecDeque<Vec<u8>>>,
    active: AtomicBool,
    fail_start: AtomicBool,
    switch_ok: AtomicBool,
    callback: Mutex<Option<SwitchCallback>>,
}

#[async_trait]
impl AudioSource for FakeCapture {
    fn list_devices(&self) -> Vec<Value> {
        vec![]
    }
    fn scan_devices_for_signal(&self, _t: &str, _d: f64) -> Vec<DeviceSignalInfo> {
        vec![DeviceSignalInfo {
            device_id: "d1".into(),
            device_name: "Speakers".into(),
            has_signal: true,
            rms_level: 0.05,
            is_loopback: true,
        }]
    }
    fn signal_stats(&self) -> Value {
        json!({"loopback_rms": 0.0, "mic_rms": 0.0})
    }
    fn set_device_switch_callback(&self, cb: Option<SwitchCallback>) {
        *self.callback.lock().unwrap() = cb;
    }
    fn start(&self, _meeting_id: &str) -> Result<()> {
        if self.fail_start.load(Ordering::SeqCst) {
            anyhow::bail!("device busy");
        }
        Ok(())
    }
    fn stop(&self) {
        self.active.store(false, Ordering::SeqCst);
    }
    fn pause(&self) {}
    fn resume(&self) {}
    fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }
    async fn read_chunk(&self, _timeout: Duration) -> Option<Vec<u8>> {
        let next = self.chunks.lock().unwrap().pop_front();
        if next.is_none() {
            self.active.store(false, Ordering::SeqCst);
        }
        next
    }
    fn switch_device(&self, device_type: &str, _device_id: &str) -> bool {
        let ok = self.switch_ok.load(Ordering::SeqCst);
        if ok {
            if let Some(cb) = self.callback.lock().unwrap().clone() {
                cb(device_type, "old", "new");
            }
        }
        ok
    }
    fn loopback_device_name(&self) -> String {
        "test-loopback".into()
    }
    fn input_device_name(&self) -> String {
        "test-mic".into()
    }
}

struct ScriptedVad {
    states: VecDeque<VadState>,
    degraded: bool,
}

impl Vad for ScriptedVad {
    fn detect_with_hysteresis(&mut self, _audio: &[u8]) -> VadState {
        if self.states.len() > 1 {
            self.states.pop_front().unwrap()
        } else {
            *self.states.front().unwrap_or(&VadState::Speech)
        }
    }
    fn reset_state(&mut self) {}
    fn is_degraded(&self) -> bool {
        self.degraded
    }
    fn configure(&mut self, _t: f64, _c: u32, _h: u32) {}
}

#[derive(Default)]
struct FakeStt {
    calls: Mutex<Vec<usize>>,
    prompts: Mutex<Vec<Option<String>>>,
    reloads: AtomicUsize,
    file_segments: Vec<FileSegment>,
}

#[async_trait]
impl Transcriber for FakeStt {
    async fn reload_config(&self) {
        self.reloads.fetch_add(1, Ordering::SeqCst);
    }
    async fn transcribe_with_validation(&self, audio: &[u8]) -> Option<String> {
        self.calls.lock().unwrap().push(audio.len());
        Some("测试转写文本".into())
    }
    async fn transcribe_with_prompt(&self, audio: &[u8], prompt: Option<&str>) -> Option<String> {
        self.prompts.lock().unwrap().push(prompt.map(str::to_string));
        self.transcribe_with_validation(audio).await
    }
    async fn transcribe_file(&self, _path: &Path) -> Result<Vec<FileSegment>> {
        Ok(self.file_segments.clone())
    }
    fn call_count(&self) -> u64 {
        self.calls.lock().unwrap().len() as u64
    }
    fn estimated_cost(&self) -> f64 {
        0.0
    }
}

struct FakeSummarizer {
    fail: Option<String>,
    title: Option<String>,
    seen: Mutex<Vec<String>>,
    levels: Mutex<Vec<DetailLevel>>,
    /// When set, `summarize` waits for a notification (lets tests observe in-progress task state).
    gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

#[async_trait]
impl Summarize for FakeSummarizer {
    async fn reload_config(&self) {}
    async fn summarize(&self, t: &str, level: DetailLevel) -> Result<Minutes> {
        self.seen.lock().unwrap().push(t.to_string());
        self.levels.lock().unwrap().push(level);
        let gate = self.gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        if let Some(msg) = &self.fail {
            anyhow::bail!("{msg}");
        }
        Ok(Minutes {
            summary: "测试摘要".into(),
            key_points: json!(["要点1", "要点2"]),
            action_items: json!([]),
            next_steps: String::new(),
            topics: json!([{"title": "议题", "background": "b", "discussion": "d", "conclusion": "c"}]),
            decisions: json!(["决定"]),
            key_figures: json!([]),
            open_questions: json!(["问题"]),
            raw_response: String::new(),
        })
    }
    async fn generate_title(&self, _s: &str) -> Option<String> {
        self.title.clone()
    }
    fn output_language(&self) -> String {
        "zh".into()
    }
    fn call_count(&self) -> u64 {
        0
    }
    fn estimated_cost(&self) -> f64 {
        0.0
    }
}

struct NoEmbedder;

impl Embedder for NoEmbedder {
    fn load(&self) -> bool {
        false
    }
    fn available(&self) -> bool {
        false
    }
    fn load_error(&self) -> Option<String> {
        Some("model missing".into())
    }
    fn embed(&self, _p: &[u8]) -> Option<Vec<f32>> {
        None
    }
    fn embed_batch(&self, _w: &[Vec<f32>]) -> Option<(Vec<Vec<f32>>, Vec<usize>)> {
        None
    }
}

struct Harness {
    state: Shared,
    capture: Arc<FakeCapture>,
    stt: Arc<FakeStt>,
    summarizer: Arc<FakeSummarizer>,
}

/// Point `DATA_DIR` at a per-process temp dir so pipeline lookups of `recordings/{id}.wav` never touch `~/.memo`.
fn test_data_dir() -> &'static Path {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("recordings")).unwrap();
        std::env::set_var("DATA_DIR", dir.path());
        dir
    })
    .path()
}

fn harness_with(vad: ScriptedVad, summarizer: FakeSummarizer, stt: FakeStt) -> Harness {
    test_data_dir();
    let db = Db::open_in_memory().unwrap();
    let capture = Arc::new(FakeCapture::default());
    let stt = Arc::new(stt);
    let summarizer = Arc::new(summarizer);
    let state = AppState::new(
        db,
        capture.clone(),
        Box::new(vad),
        stt.clone(),
        Arc::new(SpeakerDiarizer::new(Arc::new(NoEmbedder))),
        summarizer.clone(),
    );
    Harness { state, capture, stt, summarizer }
}

fn harness() -> Harness {
    harness_with(
        ScriptedVad { states: VecDeque::new(), degraded: false },
        FakeSummarizer {
            fail: None,
            title: Some("自动标题".into()),
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    )
}

async fn call(state: &Shared, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map(|b| Body::from(b.to_string())).unwrap_or_else(Body::empty))
        .unwrap();
    let resp = memo_backend::routes::router(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn chunk(seconds: f64) -> Vec<u8> {
    let n = (16000.0 * seconds) as usize;
    (0..n)
        .flat_map(|i| (((i as f64 * 440.0 * 2.0 * std::f64::consts::PI / 16000.0).sin() * 9830.0) as i16).to_le_bytes())
        .collect()
}

fn feed(h: &Harness, n: usize) {
    let mut q = h.capture.chunks.lock().unwrap();
    for _ in 0..n {
        q.push_back(chunk(0.1));
    }
    h.capture.active.store(true, Ordering::SeqCst);
}

fn add_meeting(db: &Db, id: &str, status: &str) {
    db.execute(
        "INSERT INTO meetings (id, title, created_at, status) VALUES (?1, 't', '2026-01-01T00:00:00', ?2)",
        [id, status],
    )
    .unwrap();
}

async fn run_pipeline(h: &Harness, meeting: &str, config: RecordingConfig) {
    add_meeting(&h.state.db, meeting, "recording");
    h.state.active_configs.lock().unwrap().insert(meeting.into(), config);
    pipeline::process_audio_pipeline(h.state.clone(), meeting.into()).await;
}

// ---------------------------------------------------------------- recording API

#[tokio::test]
async fn start_recording_with_default_config() {
    let h = harness();
    let (status, body) = call(&h.state, "POST", "/api/record/start", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "recording");
    assert_eq!(body["config"]["segmentation_strategy"], "hybrid");
    assert_eq!(body["config"]["max_segment_duration"], 15.0);
    assert_eq!(body["loopback_device_name"], "test-loopback");
    assert_eq!(body["input_device_name"], "test-mic");
    let id = body["meeting_id"].as_str().unwrap();
    let row = h.state.db.query_one("SELECT status FROM meetings WHERE id = ?1", [id]).unwrap().unwrap();
    assert_eq!(row[0], "recording");
}

#[tokio::test]
async fn start_recording_request_config_beats_settings() {
    let h = harness();
    h.state
        .db
        .execute("INSERT INTO settings (key, value) VALUES ('recording_segmentation_strategy', 'vad')", [])
        .unwrap();
    h.state
        .db
        .execute("INSERT INTO settings (key, value) VALUES ('recording_max_segment_duration', '20')", [])
        .unwrap();
    let (_, body) = call(
        &h.state,
        "POST",
        "/api/record/start",
        Some(json!({"config": {"segmentation_strategy": "fixed", "fixed_chunk_duration": 10}})),
    )
    .await;
    assert_eq!(body["config"]["segmentation_strategy"], "fixed");
    assert_eq!(body["config"]["fixed_chunk_duration"], 10.0);
    assert_eq!(body["config"]["max_segment_duration"], 20.0);
}

#[tokio::test]
async fn start_recording_failure_cleans_config() {
    let h = harness();
    h.capture.fail_start.store(true, Ordering::SeqCst);
    let (status, body) = call(&h.state, "POST", "/api/record/start", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body["error"].as_str().unwrap().contains("device busy"));
    assert!(h.state.active_configs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn switch_device_endpoint_validates_and_notifies_ws() {
    let h = harness();
    let (status, _) = call(&h.state, "POST", "/api/record/switch-device", Some(json!({"device_type": "bogus"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) =
        call(&h.state, "POST", "/api/record/switch-device", Some(json!({"device_type": "input", "device_id": "x"})))
            .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, started) = call(&h.state, "POST", "/api/record/start", None).await;
    let id = started["meeting_id"].as_str().unwrap().to_string();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    h.state.ws.register(&id, tx);
    h.capture.switch_ok.store(true, Ordering::SeqCst);
    let (status, body) =
        call(&h.state, "POST", "/api/record/switch-device", Some(json!({"device_type": "input", "device_id": "mic2"})))
            .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"status": "switched", "device_type": "input", "device_name": "test-mic"}));
    let msg: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
    assert_eq!(
        msg,
        json!({"type": "device_switched", "device_type": "input", "old_device": "old", "new_device": "new"})
    );
}

#[tokio::test]
async fn scan_and_signal_endpoints() {
    let h = harness();
    let (_, body) =
        call(&h.state, "POST", "/api/audio/scan-devices", Some(json!({"device_type": "loopback", "duration": 0.5})))
            .await;
    assert_eq!(body["devices"][0]["device_name"], "Speakers");
    assert_eq!(body["devices"][0]["has_signal"], true);
    let (_, body) = call(&h.state, "GET", "/api/audio/signal-status", None).await;
    assert_eq!(body, json!({"loopback_rms": 0.0, "mic_rms": 0.0}));
}

// ---------------------------------------------------------------- settings

#[tokio::test]
async fn settings_roundtrip_and_partial_update() {
    let h = harness();
    let (_, body) = call(
        &h.state,
        "PUT",
        "/api/settings",
        Some(
            json!({"recording_segmentation_strategy": "vad", "recording_vad_threshold": 0.5, "stt_model": "whisper-1"}),
        ),
    )
    .await;
    assert_eq!(body["status"], "saved");
    assert_eq!(h.stt.reloads.load(Ordering::SeqCst), 1);
    call(&h.state, "PUT", "/api/settings", Some(json!({"stt_model": "SenseVoiceSmall"}))).await;
    let (_, body) = call(&h.state, "GET", "/api/settings", None).await;
    assert_eq!(body["recording_segmentation_strategy"], "vad");
    assert_eq!(body["recording_vad_threshold"], "0.5");
    assert_eq!(body["stt_model"], "SenseVoiceSmall");
    let cfg = RecordingConfig::load_defaults(&h.state.db);
    assert_eq!(cfg.segmentation_strategy, "vad");
    assert_eq!(cfg.vad_threshold, 0.5);
}

#[tokio::test]
async fn engine_status_reports_degradation() {
    let h = harness_with(
        ScriptedVad { states: VecDeque::new(), degraded: true },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    );
    let (_, body) = call(&h.state, "GET", "/api/system/engine-status", None).await;
    assert_eq!(body["vad_engine"], "energy");
    assert_eq!(body["diarization_available"], false);
    assert_eq!(body["diarization_error"], "model missing");
    assert_eq!(body["diarization_enabled"], true);
}

// ---------------------------------------------------------------- segmentation pipeline

#[tokio::test]
async fn max_duration_triggers_on_continuous_speech() {
    let h = harness();
    feed(&h, 100);
    run_pipeline(
        &h,
        "a1",
        RecordingConfig { segmentation_strategy: "hybrid".into(), max_segment_duration: 5.0, ..Default::default() },
    )
    .await;
    let calls = h.stt.calls.lock().unwrap().clone();
    assert!(calls.len() >= 2, "expected ≥2 segments, got {calls:?}");
    // first segment is exactly 5 s of audio (no leading context yet)
    assert_eq!(calls[0], 5 * 32000);
}

#[tokio::test]
async fn long_pause_triggers_segmentation() {
    let mut states: VecDeque<VadState> = VecDeque::new();
    states.extend(std::iter::repeat_n(VadState::Speech, 35));
    states.extend(std::iter::repeat_n(VadState::Silence, 10));
    states.extend(std::iter::repeat_n(VadState::Speech, 10));
    let h = harness_with(
        ScriptedVad { states, degraded: false },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    );
    feed(&h, 55);
    run_pipeline(
        &h,
        "a2",
        RecordingConfig {
            segmentation_strategy: "vad".into(),
            max_segment_duration: 60.0,
            vad_silence_frames: 5,
            ..Default::default()
        },
    )
    .await;
    let calls = h.stt.calls.lock().unwrap().clone();
    assert_eq!(calls[0], 35 * 3200, "pause should cut after the 3.5 s of speech, trailing silence trimmed");
}

#[tokio::test]
async fn segment_under_min_length_waits_for_long_pause() {
    let mut states: VecDeque<VadState> = VecDeque::new();
    states.extend(std::iter::repeat_n(VadState::Speech, 15)); // 1.5 s < 3 s minimum
    states.extend(std::iter::repeat_n(VadState::Silence, 10)); // 1 s pause: not enough for a short segment
    states.extend(std::iter::repeat_n(VadState::Speech, 10)); // still only 2.5 s of speech
    states.extend(std::iter::repeat_n(VadState::Silence, 20)); // 2 s pause ends it
    states.extend(std::iter::repeat_n(VadState::Speech, 40));
    let h = harness_with(
        ScriptedVad { states, degraded: false },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    );
    feed(&h, 95);
    run_pipeline(
        &h,
        "a6",
        RecordingConfig { segmentation_strategy: "vad".into(), vad_silence_frames: 3, ..Default::default() },
    )
    .await;
    let calls = h.stt.calls.lock().unwrap().clone();
    // the inner 1 s pause is kept inside the first segment
    assert_eq!(calls[0], 35 * 3200);
    // the second segment gets the 0.25 s context tail and the previous text as prompt
    assert_eq!(calls[1], 40 * 3200 + 8000);
    let prompts = h.stt.prompts.lock().unwrap().clone();
    assert_eq!(prompts, vec![None, Some("测试转写文本".into())]);
    let segs = h
        .state
        .db
        .query_rows(
            "SELECT start_time, end_time FROM transcript_segments WHERE meeting_id='a6' ORDER BY start_time",
            [],
        )
        .unwrap();
    assert!((segs[0][0].as_f64().unwrap() - 0.0).abs() < 1e-6);
    assert!((segs[0][1].as_f64().unwrap() - 3.5).abs() < 1e-6, "end excludes the trailing pause");
}

#[tokio::test]
async fn short_fragment_is_merged_into_next_segment() {
    let mut states: VecDeque<VadState> = VecDeque::new();
    states.extend(std::iter::repeat_n(VadState::Speech, 5)); // 0.5 s < 1 s minimum
    states.extend(std::iter::repeat_n(VadState::Silence, 25));
    states.extend(std::iter::repeat_n(VadState::Speech, 30));
    states.extend(std::iter::repeat_n(VadState::Silence, 10));
    let h = harness_with(
        ScriptedVad { states, degraded: false },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    );
    feed(&h, 70);
    run_pipeline(
        &h,
        "a7",
        RecordingConfig { segmentation_strategy: "vad".into(), vad_silence_frames: 8, ..Default::default() },
    )
    .await;
    let calls = h.stt.calls.lock().unwrap().clone();
    // fragment (0.5 s) + next utterance (3 s); the long pause between them is not included
    assert_eq!(calls, vec![35 * 3200]);
    let row =
        h.state.db.query_one("SELECT start_time FROM transcript_segments WHERE meeting_id='a7'", []).unwrap().unwrap();
    assert!((row[0].as_f64().unwrap() - 0.0).abs() < 1e-6, "merged segment starts at the fragment");
}

#[tokio::test]
async fn fixed_strategy_chunks_by_duration() {
    let h = harness();
    feed(&h, 70);
    run_pipeline(
        &h,
        "a3",
        RecordingConfig { segmentation_strategy: "fixed".into(), fixed_chunk_duration: 3.0, ..Default::default() },
    )
    .await;
    let calls = h.stt.calls.lock().unwrap().clone();
    // 0.1 s × 30 accumulates to 3.0000000000000013 (same as Python) → cuts at chunks 30 and 60;
    // the 1 s remainder meets min_speech_bytes (32000 bytes) and is flushed at stop
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0], 30 * 3200);
    let segs = h
        .state
        .db
        .query_rows(
            "SELECT start_time, end_time FROM transcript_segments WHERE meeting_id='a3' ORDER BY start_time",
            [],
        )
        .unwrap();
    assert!((segs[1][0].as_f64().unwrap() - 3.0).abs() < 1e-6);
}

#[tokio::test]
async fn vad_degraded_falls_back_to_fixed() {
    let h = harness_with(
        ScriptedVad { states: VecDeque::from([VadState::Silence]), degraded: true },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    );
    feed(&h, 40);
    run_pipeline(
        &h,
        "a4",
        RecordingConfig { segmentation_strategy: "hybrid".into(), fixed_chunk_duration: 2.0, ..Default::default() },
    )
    .await;
    // silence-only VAD would never cut; fixed strategy cuts every 2 s
    assert_eq!(h.stt.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn short_segment_kept_and_flushed_with_remaining_buffer() {
    let mut states: VecDeque<VadState> = VecDeque::new();
    states.extend(std::iter::repeat_n(VadState::Speech, 9)); // 0.9 s < 1 s minimum
    states.extend(std::iter::repeat_n(VadState::Silence, 8)); // shorter than the 2 s pause a short segment needs
    states.extend(std::iter::repeat_n(VadState::Speech, 30)); // remains buffered at stop
    let h = harness_with(
        ScriptedVad { states, degraded: false },
        FakeSummarizer {
            fail: None,
            title: Some("t".into()),
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    );
    feed(&h, 47);
    run_pipeline(
        &h,
        "a5",
        RecordingConfig { segmentation_strategy: "vad".into(), vad_silence_frames: 8, ..Default::default() },
    )
    .await;
    let calls = h.stt.calls.lock().unwrap().clone();
    // nothing is dropped: 0.9 s speech + 0.8 s pause + 3 s speech are flushed as one segment
    assert_eq!(calls, vec![47 * 3200]);
    let row = h
        .state
        .db
        .query_one("SELECT status, duration_seconds, title FROM meetings WHERE id='a5'", [])
        .unwrap()
        .unwrap();
    assert_eq!(row[0], "done");
    assert_eq!(row[1], 4);
    assert_eq!(row[2], "t");
}

#[tokio::test]
async fn transcript_ws_message_format() {
    let h = harness();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    h.state.ws.register("w1", tx);
    feed(&h, 30);
    run_pipeline(
        &h,
        "w1",
        RecordingConfig { segmentation_strategy: "fixed".into(), fixed_chunk_duration: 2.0, ..Default::default() },
    )
    .await;
    let mut msgs = vec![];
    for _ in 0..2 {
        msgs.push(serde_json::from_str::<Value>(&rx.recv().await.unwrap()).unwrap());
    }
    // voiceprint engine unavailable → one-time degradation hint + sequential labels
    assert!(msgs.iter().any(|m| m["type"] == "diarization_degraded"));
    let first = msgs.iter().find(|m| m["type"] == "transcript").unwrap();
    assert_eq!(first["segment"]["speaker"], "Speaker B");
    assert_eq!(first["segment"]["text"], "测试转写文本");
    assert_eq!(first["segment"]["start_time"], 0.0);
}

// ---------------------------------------------------------------- task feedback

#[tokio::test]
async fn regenerate_sets_processing_and_clears_error() {
    let h = harness();
    add_meeting(&h.state.db, "r1", "error");
    h.state.db.execute("UPDATE meetings SET error_message='old' WHERE id='r1'", []).unwrap();
    h.state.db.execute("INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text) VALUES ('r1', 'Speaker A', 0, 1, 'hi')", []).unwrap();
    let (status, body) = call(&h.state, "POST", "/api/meetings/r1/regenerate", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "regenerating");
    for _ in 0..50 {
        let row =
            h.state.db.query_one("SELECT status, error_message FROM meetings WHERE id='r1'", []).unwrap().unwrap();
        if row[0] == "done" {
            assert!(row[1].is_null());
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("regenerate never finished");
}

#[tokio::test]
async fn regenerate_without_transcript_returns_404() {
    let h = harness();
    add_meeting(&h.state.db, "r2", "done");
    let (status, _) = call(&h.state, "POST", "/api/meetings/r2/regenerate", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn generate_minutes_failure_persists_error_and_pushes_ws() {
    let h = harness_with(
        ScriptedVad { states: VecDeque::new(), degraded: false },
        FakeSummarizer {
            fail: Some("LLM API error 401: bad key".into()),
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    );
    add_meeting(&h.state.db, "g1", "processing");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    h.state.ws.register("g1", tx);
    pipeline::generate_minutes(&h.state, "g1", "[Speaker A]: hi").await;
    let row = h.state.db.query_one("SELECT status, error_message FROM meetings WHERE id='g1'", []).unwrap().unwrap();
    assert_eq!(row[0], "error");
    assert_eq!(row[1], "LLM API error 401: bad key");
    let msg: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
    assert_eq!(msg, json!({"type": "minutes_error", "message": "LLM API error 401: bad key"}));
}

#[tokio::test]
async fn get_meeting_returns_minutes_language_and_error_message() {
    let h = harness();
    add_meeting(&h.state.db, "g2", "processing");
    pipeline::generate_minutes(&h.state, "g2", "[Speaker A]: hi").await;
    h.state.db.execute("INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text) VALUES ('g2', 'Speaker A', 0, 1, 'hi')", []).unwrap();
    let (_, body) = call(&h.state, "GET", "/api/meetings/g2", None).await;
    assert_eq!(body["meeting"]["status"], "done");
    assert_eq!(body["meeting"]["title"], "自动标题");
    assert!(body["meeting"]["error_message"].is_null());
    assert_eq!(body["minutes"]["language"], "zh");
    assert_eq!(body["minutes"]["key_points"], json!(["要点1", "要点2"]));
    assert_eq!(body["transcripts"][0]["version"], 1);
    assert_eq!(body["transcript_versions"], json!([1]));
    let (status, _) = call(&h.state, "GET", "/api/meetings/missing", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn watchdog_resets_stale_processing() {
    let h = harness();
    add_meeting(&h.state.db, "s1", "processing");
    add_meeting(&h.state.db, "s2", "done");
    memo_backend::reset_stale_processing(&h.state.db);
    let rows = h.state.db.query_rows("SELECT id, status, error_message FROM meetings ORDER BY id", []).unwrap();
    assert_eq!(rows[0][1], "error");
    assert_eq!(rows[0][2], "INTERRUPTED_BY_RESTART");
    assert_eq!(rows[1][1], "done");
}

#[tokio::test]
async fn retranscribe_stores_new_version_and_pushes_stages() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("rt.wav");
    let mut w = memo_backend::wav::WavWriter::create(&wav, 16000).unwrap();
    w.write_pcm(&chunk(1.0)).unwrap();
    w.finalize().unwrap();
    let stt = FakeStt {
        file_segments: vec![
            FileSegment { start_time: 0.0, end_time: 0.5, text: "第一句。".into() },
            FileSegment { start_time: 0.5, end_time: 1.0, text: "第二句。".into() },
        ],
        ..Default::default()
    };
    let h = harness_with(
        ScriptedVad { states: VecDeque::new(), degraded: false },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        stt,
    );
    add_meeting(&h.state.db, "rt", "done");
    h.state
        .db
        .execute("UPDATE meetings SET audio_path = ?1 WHERE id='rt'", [wav.to_string_lossy().to_string()])
        .unwrap();
    h.state.db.execute("INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text) VALUES ('rt', 'Speaker A', 0, 1, 'v1')", []).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    h.state.ws.register("rt", tx);

    let (_, body) = call(&h.state, "POST", "/api/meetings/rt/retranscribe", None).await;
    assert_eq!(body["version"], 2);
    let mut types = vec![];
    while let Ok(Some(m)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        let v: Value = serde_json::from_str(&m).unwrap();
        let done = v["type"] == "retranscribe_done";
        types.push(v["stage"].as_str().unwrap_or(v["type"].as_str().unwrap()).to_string());
        if done {
            break;
        }
    }
    assert_eq!(types, vec!["transcribing", "reclustering", "minutes", "minutes_ready", "retranscribe_done"]);
    let (_, meeting) = call(&h.state, "GET", "/api/meetings/rt", None).await;
    assert_eq!(meeting["transcript_versions"], json!([1, 2]));
    assert_eq!(meeting["meeting"]["status"], "done");
}

fn write_recording(meeting: &str) -> std::path::PathBuf {
    let wav = test_data_dir().join("recordings").join(format!("{meeting}.wav"));
    let mut w = memo_backend::wav::WavWriter::create(&wav, 16000).unwrap();
    w.write_pcm(&chunk(1.0)).unwrap();
    w.finalize().unwrap();
    wav
}

#[tokio::test]
async fn live_recording_auto_retranscribes_into_default_version() {
    let stt = FakeStt {
        file_segments: vec![FileSegment { start_time: 0.0, end_time: 1.0, text: "精转结果".into() }],
        ..Default::default()
    };
    let h = harness_with(
        ScriptedVad { states: VecDeque::new(), degraded: false },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        stt,
    );
    let wav = write_recording("lr1");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    h.state.ws.register("lr1", tx);
    feed(&h, 30);
    run_pipeline(
        &h,
        "lr1",
        RecordingConfig { segmentation_strategy: "fixed".into(), fixed_chunk_duration: 2.0, ..Default::default() },
    )
    .await;
    let (_, meeting) = call(&h.state, "GET", "/api/meetings/lr1", None).await;
    assert_eq!(meeting["transcript_versions"], json!([1, 2]));
    assert_eq!(meeting["meeting"]["status"], "done");
    assert_eq!(meeting["meeting"]["audio_path"], wav.to_string_lossy().as_ref());
    // minutes are generated once, from the refined version only
    assert_eq!(h.summarizer.seen.lock().unwrap().clone(), vec!["[Speaker B]: 精转结果".to_string()]);
    let mut done = None;
    while let Ok(m) = rx.try_recv() {
        let v: Value = serde_json::from_str(&m).unwrap();
        if v["type"] == "retranscribe_done" {
            done = Some(v);
        }
    }
    assert_eq!(done.unwrap()["version"], 2);
}

#[tokio::test]
async fn live_recording_falls_back_to_live_transcript_when_refine_fails() {
    let h = harness();
    write_recording("lr2");
    feed(&h, 30);
    run_pipeline(
        &h,
        "lr2",
        RecordingConfig { segmentation_strategy: "fixed".into(), fixed_chunk_duration: 2.0, ..Default::default() },
    )
    .await;
    let (_, meeting) = call(&h.state, "GET", "/api/meetings/lr2", None).await;
    assert_eq!(meeting["transcript_versions"], json!([1]));
    assert_eq!(meeting["meeting"]["status"], "done");
    assert!(meeting["meeting"]["error_message"].is_null());
    let seen = h.summarizer.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains("测试转写文本"));
}

#[tokio::test]
async fn live_recording_without_text_ends_done() {
    let h = harness_with(
        ScriptedVad { states: VecDeque::from([VadState::Silence]), degraded: false },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    );
    feed(&h, 10);
    run_pipeline(&h, "lr3", RecordingConfig { segmentation_strategy: "vad".into(), ..Default::default() }).await;
    let row = h.state.db.query_one("SELECT status FROM meetings WHERE id='lr3'", []).unwrap().unwrap();
    assert_eq!(row[0], "done");
}

#[tokio::test]
async fn regenerate_uses_latest_transcript_version() {
    let h = harness();
    add_meeting(&h.state.db, "rv", "done");
    h.state.db.execute("INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text, version) VALUES ('rv', 'Speaker A', 0, 1, 'live', 1), ('rv', 'Speaker A', 0, 1, 'refined', 2)", []).unwrap();
    call(&h.state, "POST", "/api/meetings/rv/regenerate", None).await;
    for _ in 0..50 {
        if !h.summarizer.seen.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(h.summarizer.seen.lock().unwrap().clone(), vec!["[Speaker A]: refined".to_string()]);
}

async fn wait_for<F: Fn() -> bool>(cond: F) {
    for _ in 0..100 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never met");
}

fn gated(h: &Harness) -> Arc<tokio::sync::Notify> {
    let gate = Arc::new(tokio::sync::Notify::new());
    *h.summarizer.gate.lock().unwrap() = Some(gate.clone());
    gate
}

async fn meeting_status(h: &Harness, id: &str) -> Value {
    call(&h.state, "GET", &format!("/api/meetings/{id}"), None).await.1
}

fn add_segment(db: &Db, id: &str) {
    db.execute(
        "INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text) VALUES (?1, 'Speaker A', 0, 1, 'hi')",
        [id],
    )
    .unwrap();
}

#[tokio::test]
async fn regenerate_exposes_task_until_done() {
    let h = harness();
    add_meeting(&h.state.db, "t1", "done");
    add_segment(&h.state.db, "t1");
    let gate = gated(&h);
    call(&h.state, "POST", "/api/meetings/t1/regenerate", None).await;
    wait_for(|| !h.summarizer.levels.lock().unwrap().is_empty()).await;
    let body = meeting_status(&h, "t1").await;
    assert_eq!(body["task"]["kind"], "regenerate");
    assert_eq!(body["task"]["stage"], "minutes");
    assert!(body["task"]["started_at"].as_str().unwrap().contains('T'));
    gate.notify_one();
    wait_for(|| h.state.task("t1").is_none()).await;
    assert_eq!(meeting_status(&h, "t1").await["meeting"]["status"], "done");
}

#[tokio::test]
async fn failed_regenerate_clears_task() {
    let h = harness_with(
        ScriptedVad { states: VecDeque::new(), degraded: false },
        FakeSummarizer {
            fail: Some("boom".into()),
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        FakeStt::default(),
    );
    add_meeting(&h.state.db, "t2", "done");
    add_segment(&h.state.db, "t2");
    call(&h.state, "POST", "/api/meetings/t2/regenerate", None).await;
    wait_for(|| h.state.task("t2").is_none() && !h.summarizer.levels.lock().unwrap().is_empty()).await;
    let body = meeting_status(&h, "t2").await;
    assert_eq!(body["meeting"]["status"], "error");
    assert!(body["task"].is_null());
}

#[tokio::test]
async fn retranscribe_task_reports_kind_stage_and_version() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("t3.wav");
    let mut w = memo_backend::wav::WavWriter::create(&wav, 16000).unwrap();
    w.write_pcm(&chunk(1.0)).unwrap();
    w.finalize().unwrap();
    let stt = FakeStt {
        file_segments: vec![FileSegment { start_time: 0.0, end_time: 1.0, text: "x".into() }],
        ..Default::default()
    };
    let h = harness_with(
        ScriptedVad { states: VecDeque::new(), degraded: false },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        stt,
    );
    add_meeting(&h.state.db, "t3", "done");
    h.state
        .db
        .execute("UPDATE meetings SET audio_path = ?1 WHERE id='t3'", [wav.to_string_lossy().to_string()])
        .unwrap();
    add_segment(&h.state.db, "t3");
    let gate = gated(&h);
    call(&h.state, "POST", "/api/meetings/t3/retranscribe", None).await;
    wait_for(|| !h.summarizer.levels.lock().unwrap().is_empty()).await;
    let task = meeting_status(&h, "t3").await["task"].clone();
    assert_eq!(task["kind"], "retranscribe");
    assert_eq!(task["stage"], "minutes");
    assert_eq!(task["version"], 2);
    gate.notify_one();
    wait_for(|| h.state.task("t3").is_none()).await;
}

#[tokio::test]
async fn live_refine_task_visible_while_minutes_generate() {
    let stt = FakeStt {
        file_segments: vec![FileSegment { start_time: 0.0, end_time: 1.0, text: "精转".into() }],
        ..Default::default()
    };
    let h = harness_with(
        ScriptedVad { states: VecDeque::new(), degraded: false },
        FakeSummarizer {
            fail: None,
            title: None,
            seen: Default::default(),
            levels: Default::default(),
            gate: Default::default(),
        },
        stt,
    );
    write_recording("t4");
    let gate = gated(&h);
    feed(&h, 30);
    add_meeting(&h.state.db, "t4", "recording");
    h.state.active_configs.lock().unwrap().insert(
        "t4".into(),
        RecordingConfig { segmentation_strategy: "fixed".into(), fixed_chunk_duration: 2.0, ..Default::default() },
    );
    let run = tokio::spawn(pipeline::process_audio_pipeline(h.state.clone(), "t4".into()));
    wait_for(|| !h.summarizer.levels.lock().unwrap().is_empty()).await;
    let task = meeting_status(&h, "t4").await["task"].clone();
    assert_eq!(task["kind"], "live_refine");
    assert_eq!(task["version"], 2);
    gate.notify_one();
    run.await.unwrap();
    assert!(h.state.task("t4").is_none());
}

#[tokio::test]
async fn regenerate_detail_level_override_applies_to_one_run() {
    let h = harness();
    add_meeting(&h.state.db, "t5", "done");
    add_segment(&h.state.db, "t5");
    let (status, body) =
        call(&h.state, "POST", "/api/meetings/t5/regenerate", Some(json!({"detail_level": "bogus"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("detail_level"));

    let (_, body) =
        call(&h.state, "POST", "/api/meetings/t5/regenerate", Some(json!({"detail_level": "concise"}))).await;
    assert_eq!(body["detail_level"], "concise");
    wait_for(|| h.state.task("t5").is_none() && h.summarizer.levels.lock().unwrap().len() == 1).await;
    // global setting untouched → next run uses the default (detailed)
    assert!(!h.state.db.settings_str().unwrap().contains_key("llm_minutes_detail"));
    call(&h.state, "POST", "/api/meetings/t5/regenerate", None).await;
    wait_for(|| h.state.task("t5").is_none() && h.summarizer.levels.lock().unwrap().len() == 2).await;
    h.state.db.execute("INSERT INTO settings (key, value) VALUES ('llm_minutes_detail', 'standard')", []).unwrap();
    call(&h.state, "POST", "/api/meetings/t5/regenerate", None).await;
    wait_for(|| h.state.task("t5").is_none() && h.summarizer.levels.lock().unwrap().len() == 3).await;
    assert_eq!(
        *h.summarizer.levels.lock().unwrap(),
        vec![DetailLevel::Concise, DetailLevel::Detailed, DetailLevel::Standard]
    );
    let minutes = meeting_status(&h, "t5").await["minutes"].clone();
    assert_eq!(minutes["detail_level"], "standard");
    assert_eq!(minutes["topics"][0]["title"], "议题");
    assert_eq!(minutes["decisions"], json!(["决定"]));
    assert_eq!(minutes["key_figures"], json!([]));
    assert_eq!(minutes["open_questions"], json!(["问题"]));
}

#[tokio::test]
async fn legacy_minutes_row_returns_empty_detailed_sections() {
    let h = harness();
    add_meeting(&h.state.db, "t6", "done");
    h.state
        .db
        .execute(
            "INSERT INTO minutes (meeting_id, summary, key_points, action_items, next_steps) VALUES ('t6', 's', '[\"a\"]', '[]', 'n')",
            [],
        )
        .unwrap();
    let minutes = meeting_status(&h, "t6").await["minutes"].clone();
    assert_eq!(minutes["key_points"], json!(["a"]));
    for k in ["topics", "decisions", "key_figures", "open_questions"] {
        assert_eq!(minutes[k], json!([]), "{k}");
    }
    assert!(minutes["detail_level"].is_null());
    assert!(meeting_status(&h, "t6").await["task"].is_null());
}

#[tokio::test]
async fn update_and_delete_meeting() {
    let h = harness();
    add_meeting(&h.state.db, "d1", "done");
    let (status, _) = call(&h.state, "PUT", "/api/meetings/d1", Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, body) = call(&h.state, "PUT", "/api/meetings/d1", Some(json!({"title": "周会"}))).await;
    assert_eq!(body, json!({"status": "updated", "title": "周会"}));
    let (status, _) = call(&h.state, "PUT", "/api/meetings/nope", Some(json!({"title": "x"}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, body) = call(&h.state, "GET", "/api/meetings", None).await;
    assert_eq!(body["meetings"][0]["title"], "周会");
    call(&h.state, "DELETE", "/api/meetings/d1", None).await;
    let (_, body) = call(&h.state, "GET", "/api/meetings", None).await;
    assert_eq!(body["meetings"], json!([]));
}
