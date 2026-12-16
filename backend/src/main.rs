use std::sync::{Arc, Mutex};

use memo_backend::audio::capture::AudioCapture;
use memo_backend::audio::device::default_backend;
use memo_backend::audio::vad::{SileroModel, VoiceActivityDetector};
use memo_backend::db::{self, Db};
use memo_backend::diarization::embedding::{Embedder, VoiceprintEngine};
use memo_backend::diarization::speaker::SpeakerDiarizer;
use memo_backend::llm::summarizer::LlmSummarizer;
use memo_backend::state::AppState;
use memo_backend::stt::SttEngine;
use memo_backend::{models_dir, reset_stale_processing, routes};
use tracing_subscriber::fmt::writer::MakeWriterExt;
use tracing_subscriber::EnvFilter;

fn init_logging() {
    // ~/.memo/logs/backend.log, overwritten on each start (plus stdout for Electron)
    let log_dir = db::home_dir().join(".memo").join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("backend.log");
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,ort=warn"));
    match std::fs::File::create(&log_path) {
        Ok(file) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::io::stdout.and(Mutex::new(file)))
            .init(),
        Err(_) => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }
    tracing::info!("Backend log file: {}", log_path.display());
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let port: u16 = std::env::var("BACKEND_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8765);

    let database = Db::open(&db::db_path())?;
    tracing::info!("Database initialized: {}", db::db_path().display());
    reset_stale_processing(&database);

    let models = models_dir();
    let mut vad = VoiceActivityDetector::default();
    vad.set_model(SileroModel::load(&models.join("silero_vad.onnx")));

    let engine = Arc::new(VoiceprintEngine::new(models.join("voice_encoder.onnx")));
    {
        let engine = engine.clone();
        tokio::task::spawn_blocking(move || engine.load());
    }

    let capture = Arc::new(AudioCapture::new(default_backend(), db::recordings_dir()));
    let state = AppState::new(
        database.clone(),
        capture.clone(),
        Box::new(vad),
        Arc::new(SttEngine::new(database.clone())),
        Arc::new(SpeakerDiarizer::new(engine)),
        Arc::new(LlmSummarizer::new(database)),
    );
    tracing::info!("All engines initialized");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    tracing::info!("Starting Memo backend on port {}", port);
    let shutdown_state = state.clone();
    axum::serve(listener, routes::router(state))
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = shutdown_state.shutdown.notified() => {},
                _ = tokio::signal::ctrl_c() => {},
            }
        })
        .await?;
    use memo_backend::audio::capture::AudioSource;
    capture.stop();
    tracing::info!("Backend shutdown complete");
    Ok(())
}
