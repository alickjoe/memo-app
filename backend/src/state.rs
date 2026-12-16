//! Shared application state.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::audio::capture::AudioSource;
use crate::audio::vad::Vad;
use crate::config::RecordingConfig;
use crate::db::Db;
use crate::diarization::speaker::SpeakerDiarizer;
use crate::llm::summarizer::Summarize;
use crate::stt::Transcriber;
use crate::ws::WsHub;

pub struct AppState {
    pub db: Db,
    pub capture: Arc<dyn AudioSource>,
    pub vad: Arc<Mutex<Box<dyn Vad>>>,
    pub stt: Arc<dyn Transcriber>,
    pub diarizer: Arc<SpeakerDiarizer>,
    pub summarizer: Arc<dyn Summarize>,
    pub ws: WsHub,
    pub active_configs: Mutex<HashMap<String, RecordingConfig>>,
    pub diarization_hint_sent: Mutex<HashSet<String>>,
    /// Re-transcriptions run one at a time (the Python backend used a 1-worker pool).
    pub retranscribe_lock: tokio::sync::Mutex<()>,
    pub shutdown: tokio::sync::Notify,
}

pub type Shared = Arc<AppState>;

impl AppState {
    pub fn new(
        db: Db,
        capture: Arc<dyn AudioSource>,
        vad: Box<dyn Vad>,
        stt: Arc<dyn Transcriber>,
        diarizer: Arc<SpeakerDiarizer>,
        summarizer: Arc<dyn Summarize>,
    ) -> Shared {
        Arc::new(Self {
            db,
            capture,
            vad: Arc::new(Mutex::new(vad)),
            stt,
            diarizer,
            summarizer,
            ws: WsHub::default(),
            active_configs: Mutex::new(HashMap::new()),
            diarization_hint_sent: Mutex::new(HashSet::new()),
            retranscribe_lock: tokio::sync::Mutex::new(()),
            shutdown: tokio::sync::Notify::new(),
        })
    }

    pub fn recluster_enabled(&self) -> bool {
        crate::config::DiarizationConfig::load(&self.db).recluster
    }
}
