//! Memo backend (Rust): audio capture → VAD → STT → diarization → LLM minutes,
//! served over HTTP + WebSocket on 127.0.0.1.

pub mod audio;
pub mod config;
pub mod db;
pub mod diarization;
pub mod llm;
pub mod onnx;
pub mod pipeline;
pub mod routes;
pub mod state;
pub mod stt;
pub mod wav;
pub mod ws;

use std::path::PathBuf;

/// Directory holding the bundled ONNX models:
/// `$MEMO_MODELS_DIR`, else `<exe dir>/models`, else the crate's `models/` (dev builds).
pub fn models_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("MEMO_MODELS_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Some(exe_models) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("models"))) {
        if exe_models.is_dir() {
            return exe_models;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("models")
}

/// Reset meetings left in `processing` by a crash/upgrade so the UI never spins forever.
pub fn reset_stale_processing(db: &db::Db) {
    match db.execute(
        "UPDATE meetings SET status = 'error', error_message = ?1 WHERE status = 'processing'",
        ["INTERRUPTED_BY_RESTART"],
    ) {
        Ok(n) if n > 0 => tracing::warn!("Startup watchdog: reset {} stale processing meeting(s) to error", n),
        Ok(_) => {}
        Err(e) => tracing::error!("Startup watchdog failed: {}", e),
    }
}
