//! Shared application state.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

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
    /// In-progress background task per meeting, so pages opened mid-task can restore their status.
    pub tasks: Mutex<HashMap<String, TaskInfo>>,
    next_task_id: AtomicU64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TaskInfo {
    #[serde(skip)]
    id: u64,
    /// "live_refine" | "retranscribe" | "regenerate" | "import" | "minutes"
    pub kind: &'static str,
    /// "transcribing" | "reclustering" | "minutes"
    pub stage: Option<String>,
    pub version: Option<i64>,
    pub started_at: String,
}

/// Removes its task entry when dropped (also on early return / panic), unless a newer task replaced it.
pub struct TaskGuard {
    state: Shared,
    meeting_id: String,
    id: u64,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        let mut tasks = self.state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if tasks.get(&self.meeting_id).is_some_and(|t| t.id == self.id) {
            tasks.remove(&self.meeting_id);
        }
    }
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
            tasks: Mutex::new(HashMap::new()),
            next_task_id: AtomicU64::new(1),
        })
    }

    pub fn recluster_enabled(&self) -> bool {
        crate::config::DiarizationConfig::load(&self.db).recluster
    }

    /// Register a background task for a meeting (replacing any previous entry).
    pub fn begin_task(self: &Arc<Self>, meeting_id: &str, kind: &'static str, version: Option<i64>) -> TaskGuard {
        let id = self.next_task_id.fetch_add(1, Ordering::SeqCst);
        let info = TaskInfo { id, kind, stage: None, version, started_at: chrono::Utc::now().to_rfc3339() };
        self.tasks.lock().unwrap().insert(meeting_id.to_string(), info);
        TaskGuard { state: self.clone(), meeting_id: meeting_id.to_string(), id }
    }

    pub fn task(&self, meeting_id: &str) -> Option<TaskInfo> {
        self.tasks.lock().unwrap().get(meeting_id).cloned()
    }

    pub fn update_task(&self, meeting_id: &str, kind: Option<&'static str>, stage: Option<&str>) {
        if let Some(t) = self.tasks.lock().unwrap().get_mut(meeting_id) {
            if let Some(k) = kind {
                t.kind = k;
            }
            if let Some(s) = stage {
                t.stage = Some(s.to_string());
            }
        }
    }
}
