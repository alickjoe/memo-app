//! HTTP + WebSocket routes (same paths and JSON shapes as the former FastAPI backend).

use std::path::PathBuf;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use tower_http::cors::CorsLayer;

use crate::config::{DiarizationConfig, RecordingConfig};
use crate::db::{as_i64, now_iso, py_str, recordings_dir};
use crate::llm::prompts::DetailLevel;
use crate::pipeline;
use crate::state::Shared;

pub fn router(state: Shared) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/shutdown", post(shutdown))
        .route("/api/audio/devices", get(list_devices))
        .route("/api/audio/scan-devices", post(scan_devices))
        .route("/api/audio/signal-status", get(signal_status))
        .route("/api/record/start", post(start_recording))
        .route("/api/record/stop", post(stop_recording))
        .route("/api/record/pause", post(pause_recording))
        .route("/api/record/resume", post(resume_recording))
        .route("/api/record/switch-device", post(switch_device))
        .route("/api/meetings", get(list_meetings))
        .route("/api/meetings/{id}", get(get_meeting).delete(delete_meeting).put(update_meeting))
        .route("/api/meetings/{id}/regenerate", post(regenerate_minutes))
        .route("/api/meetings/{id}/retranscribe", post(retranscribe_meeting))
        .route("/api/import/audio", post(import_audio))
        .route("/api/settings", get(get_settings).put(update_settings))
        .route("/api/system/engine-status", get(engine_status))
        .route("/api/usage/stats", get(usage_stats))
        .route("/ws/transcript/{id}", get(ws_transcript))
        .route("/ws/minutes/{id}", get(ws_minutes))
        .layer(CorsLayer::very_permissive())
        .with_state(state)
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({"error": msg.into()}))).into_response()
}

/// Lenient JSON body: empty or invalid → `{}` (FastAPI endpoints accepted `request: dict = None`).
fn body_json(body: &Bytes) -> Value {
    serde_json::from_slice::<Value>(body).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
}

async fn health() -> Json<Value> {
    Json(json!({"status": "ok", "version": env!("CARGO_PKG_VERSION"), "backend": "rust"}))
}

async fn shutdown(State(s): State<Shared>) -> Json<Value> {
    s.capture.stop();
    s.shutdown.notify_one();
    Json(json!({"status": "shutting_down"}))
}

async fn list_devices(State(s): State<Shared>) -> Json<Value> {
    let cap = s.capture.clone();
    let devices = tokio::task::spawn_blocking(move || cap.list_devices()).await.unwrap_or_default();
    Json(json!({"devices": devices}))
}

async fn scan_devices(State(s): State<Shared>, body: Bytes) -> Json<Value> {
    let req = body_json(&body);
    let device_type = req.get("device_type").and_then(Value::as_str).unwrap_or("all").to_string();
    let duration = req.get("duration").and_then(crate::db::as_f64).unwrap_or(2.0);
    let cap = s.capture.clone();
    let results = tokio::task::spawn_blocking(move || cap.scan_devices_for_signal(&device_type, duration))
        .await
        .unwrap_or_default();
    Json(json!({"devices": results}))
}

async fn signal_status(State(s): State<Shared>) -> Json<Value> {
    Json(s.capture.signal_stats())
}

async fn start_recording(State(s): State<Shared>, body: Bytes) -> Response {
    let req = body_json(&body);
    let meeting_id = uuid::Uuid::new_v4().to_string();
    let overrides = req.get("config").filter(|c| c.is_object()).cloned().unwrap_or_else(|| json!({}));
    let config = RecordingConfig::load_defaults(&s.db).with_overrides(&overrides);
    s.active_configs.lock().unwrap().insert(meeting_id.clone(), config.clone());

    let diar = DiarizationConfig::load(&s.db);
    s.diarizer.configure(Some(diar.match_threshold), Some(diar.margin), Some(diar.max_speakers), Some(diar.enabled));
    s.diarizer.reset();

    let ws = s.ws.clone();
    let mid = meeting_id.clone();
    s.capture.set_device_switch_callback(Some(std::sync::Arc::new(move |t: &str, old: &str, new: &str| {
        ws.send(&mid, &json!({"type": "device_switched", "device_type": t, "old_device": old, "new_device": new}));
    })));

    let started = s.capture.start(&meeting_id).and_then(|_| {
        s.db.execute(
            "INSERT INTO meetings (id, title, created_at, status) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![meeting_id, "Untitled Meeting", now_iso(), "recording"],
        )
    });
    if let Err(e) = started {
        s.active_configs.lock().unwrap().remove(&meeting_id);
        tracing::error!("Failed to start recording: {}", e);
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    tokio::spawn(pipeline::process_audio_pipeline(s.clone(), meeting_id.clone()));
    Json(json!({
        "meeting_id": meeting_id,
        "status": "recording",
        "loopback_device_name": s.capture.loopback_device_name(),
        "input_device_name": s.capture.input_device_name(),
        "config": {
            "segmentation_strategy": config.segmentation_strategy,
            "max_segment_duration": config.max_segment_duration,
            "fixed_chunk_duration": config.fixed_chunk_duration,
            "vad_threshold": config.vad_threshold,
        },
    }))
    .into_response()
}

async fn stop_recording(State(s): State<Shared>) -> Json<Value> {
    s.capture.stop();
    Json(json!({"status": "stopped"}))
}

async fn pause_recording(State(s): State<Shared>) -> Json<Value> {
    s.capture.pause();
    Json(json!({"status": "paused"}))
}

async fn resume_recording(State(s): State<Shared>) -> Json<Value> {
    s.capture.resume();
    Json(json!({"status": "recording"}))
}

async fn switch_device(State(s): State<Shared>, body: Bytes) -> Response {
    let req = body_json(&body);
    let device_type = req.get("device_type").and_then(Value::as_str).unwrap_or("").to_string();
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("").to_string();
    if !matches!(device_type.as_str(), "loopback" | "input") {
        return err(StatusCode::BAD_REQUEST, format!("Invalid device_type: {device_type}"));
    }
    let cap = s.capture.clone();
    let (dt, di) = (device_type.clone(), device_id);
    let ok = tokio::task::spawn_blocking(move || cap.switch_device(&dt, &di)).await.unwrap_or(false);
    if !ok {
        return err(StatusCode::NOT_FOUND, "Device not found or switch failed");
    }
    let name = if device_type == "loopback" { s.capture.loopback_device_name() } else { s.capture.input_device_name() };
    Json(json!({"status": "switched", "device_type": device_type, "device_name": name})).into_response()
}

async fn list_meetings(State(s): State<Shared>) -> Response {
    match s
        .db
        .query_rows("SELECT id, title, duration_seconds, created_at, status FROM meetings ORDER BY created_at DESC", [])
    {
        Ok(rows) => {
            let meetings: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    json!({"id": r[0], "title": r[1], "duration_seconds": or_zero(&r[2]), "created_at": r[3], "status": r[4]})
                })
                .collect();
            Json(json!({"meetings": meetings})).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Python `value or 0`
fn or_zero(v: &Value) -> Value {
    match v {
        Value::Null => json!(0),
        Value::String(s) if s.is_empty() => json!(0),
        other => other.clone(),
    }
}

fn parse_json_list(v: &Value) -> Value {
    match v {
        Value::String(s) if !s.is_empty() => serde_json::from_str(s).unwrap_or_else(|_| json!([])),
        _ => json!([]),
    }
}

async fn get_meeting(State(s): State<Shared>, Path(id): Path<String>) -> Response {
    let db = &s.db;
    let result = (|| -> anyhow::Result<Option<Value>> {
        let Some(r) = db.query_one(
            "SELECT id, title, audio_path, duration_seconds, created_at, status, error_message FROM meetings WHERE id = ?1",
            [&id],
        )?
        else {
            return Ok(None);
        };
        let meeting = json!({
            "id": r[0], "title": r[1], "audio_path": r[2], "duration_seconds": or_zero(&r[3]),
            "created_at": r[4], "status": r[5], "error_message": r[6],
        });
        let minutes = db
            .query_one(
                "SELECT summary, key_points, action_items, next_steps, language, topics, decisions, key_figures, open_questions, detail_level FROM minutes WHERE meeting_id = ?1",
                [&id],
            )?
            .map(|m| {
                json!({
                    "summary": if m[0].is_null() { json!("") } else { m[0].clone() },
                    "key_points": parse_json_list(&m[1]),
                    "action_items": parse_json_list(&m[2]),
                    "next_steps": if m[3].is_null() { json!("") } else { m[3].clone() },
                    "language": m[4],
                    "topics": parse_json_list(&m[5]),
                    "decisions": parse_json_list(&m[6]),
                    "key_figures": parse_json_list(&m[7]),
                    "open_questions": parse_json_list(&m[8]),
                    "detail_level": m[9],
                })
            });
        let transcripts: Vec<Value> = db
            .query_rows(
                "SELECT speaker, text, start_time, end_time, version FROM transcript_segments WHERE meeting_id = ?1 ORDER BY start_time",
                [&id],
            )?
            .into_iter()
            .map(|t| json!({"speaker": t[0], "text": t[1], "start_time": t[2], "end_time": t[3], "version": as_i64(&t[4]).filter(|v| *v != 0).unwrap_or(1)}))
            .collect();
        let versions: Vec<i64> = db
            .query_rows(
                "SELECT DISTINCT version FROM transcript_segments WHERE meeting_id = ?1 ORDER BY version",
                [&id],
            )?
            .into_iter()
            .map(|v| as_i64(&v[0]).filter(|v| *v != 0).unwrap_or(1))
            .collect();
        Ok(Some(json!({
            "meeting": meeting, "minutes": minutes, "transcripts": transcripts, "transcript_versions": versions,
            "task": s.task(&id),
        })))
    })();
    match result {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "Meeting not found"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_meeting(State(s): State<Shared>, Path(id): Path<String>) -> Response {
    let audio_path =
        s.db.query_one("SELECT audio_path FROM meetings WHERE id = ?1", [&id])
            .ok()
            .flatten()
            .and_then(|r| r[0].as_str().map(str::to_string));
    for sql in [
        "DELETE FROM transcript_segments WHERE meeting_id = ?1",
        "DELETE FROM minutes WHERE meeting_id = ?1",
        "DELETE FROM meetings WHERE id = ?1",
    ] {
        if let Err(e) = s.db.execute(sql, [&id]) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    }
    if let Some(p) = audio_path.filter(|p| std::path::Path::new(p).exists()) {
        match std::fs::remove_file(&p) {
            Ok(_) => tracing::info!("Deleted audio file: {}", p),
            Err(e) => tracing::warn!("Failed to delete audio file {}: {}", p, e),
        }
    }
    Json(json!({"status": "deleted"})).into_response()
}

async fn update_meeting(State(s): State<Shared>, Path(id): Path<String>, body: Bytes) -> Response {
    let req = body_json(&body);
    let Some(title) = req.get("title").filter(|t| !t.is_null() && t.as_str() != Some("")).map(py_str) else {
        return err(StatusCode::BAD_REQUEST, "title is required");
    };
    match s.db.execute("UPDATE meetings SET title = ?1 WHERE id = ?2", [&title, &id]) {
        Ok(0) => err(StatusCode::NOT_FOUND, "Meeting not found"),
        Ok(_) => Json(json!({"status": "updated", "title": title})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn regenerate_minutes(State(s): State<Shared>, Path(id): Path<String>, body: Bytes) -> Response {
    let level = match body_json(&body).get("detail_level") {
        None | Some(Value::Null) => pipeline::configured_detail_level(&s),
        Some(v) => match v.as_str().and_then(DetailLevel::parse) {
            Some(l) => l,
            None => return err(StatusCode::BAD_REQUEST, format!("Invalid detail_level: {v}")),
        },
    };
    let transcript = s.db.transcript_text(&id, s.db.latest_transcript_version(&id)).unwrap_or_default();
    if transcript.is_empty() {
        return err(StatusCode::NOT_FOUND, "No transcript found");
    }
    let _ = s.db.execute("UPDATE meetings SET status = 'processing', error_message = NULL WHERE id = ?1", [&id]);
    let task = s.begin_task(&id, "regenerate", None);
    let st = s.clone();
    tokio::spawn(async move {
        let _task = task;
        pipeline::generate_minutes_with(&st, &id, &transcript, level).await
    });
    Json(json!({"status": "regenerating", "detail_level": level.as_str()})).into_response()
}

async fn retranscribe_meeting(State(s): State<Shared>, Path(id): Path<String>) -> Response {
    let Some(row) = s.db.query_one("SELECT audio_path, status FROM meetings WHERE id = ?1", [&id]).ok().flatten()
    else {
        return err(StatusCode::NOT_FOUND, "Meeting not found");
    };
    let mut audio_path = row[0].as_str().filter(|p| !p.is_empty()).map(PathBuf::from);
    if audio_path.is_none() {
        let dir = recordings_dir();
        let guessed = dir.join(format!("{id}.wav"));
        let found = if guessed.exists() {
            Some(guessed.clone())
        } else {
            std::fs::read_dir(&dir).ok().and_then(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(id.as_str()) && p.extension().is_some())
            })
        };
        match found {
            Some(p) => {
                let _ = s.db.execute(
                    "UPDATE meetings SET audio_path = ?1 WHERE id = ?2",
                    [&p.to_string_lossy().to_string(), &id],
                );
                tracing::info!("[RETRANSCRIBE] Fixed missing audio_path: {}", p.display());
                audio_path = Some(p);
            }
            None => {
                return err(
                    StatusCode::BAD_REQUEST,
                    format!("No audio file associated with this meeting (expected at {})", guessed.display()),
                )
            }
        }
    }
    let audio_path = audio_path.unwrap();
    if !audio_path.exists() {
        return err(StatusCode::NOT_FOUND, format!("Audio file not found: {}", audio_path.display()));
    }
    let version = s.db.latest_transcript_version(&id).unwrap_or(0) + 1;
    let _ = s.db.execute("UPDATE meetings SET status = ?1 WHERE id = ?2", ["processing", &id]);

    let task = s.begin_task(&id, "retranscribe", Some(version));
    let st = s.clone();
    let mid = id.clone();
    tokio::spawn(async move {
        let _task = task;
        let handle = tokio::spawn(pipeline::do_retranscribe(st.clone(), mid.clone(), audio_path, version));
        match handle.await {
            Ok(()) => tracing::info!("Retranscribe task completed: meeting={} version={}", mid, version),
            Err(e) => {
                tracing::error!("Retranscribe task crashed: meeting={} error={}", mid, e);
                st.db.set_meeting_error(&mid, &crate::stt::truncate_chars(&e.to_string(), 500));
            }
        }
    });
    Json(json!({"status": "processing", "version": version, "message": format!("Re-transcription started (version {version})")}))
        .into_response()
}

async fn import_audio(State(s): State<Shared>, body: Bytes) -> Response {
    let req = body_json(&body);
    let Some(file_path) = req.get("file_path").and_then(Value::as_str).filter(|p| std::path::Path::new(p).exists())
    else {
        return err(StatusCode::NOT_FOUND, "File not found");
    };
    let path = PathBuf::from(file_path);
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let meeting_id = uuid::Uuid::new_v4().to_string();
    if let Err(e) = s.db.execute(
        "INSERT INTO meetings (id, title, audio_path, created_at, status) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![meeting_id, format!("Imported: {name}"), file_path, now_iso(), "processing"],
    ) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let task = s.begin_task(&meeting_id, "import", None);
    let (st, mid) = (s.clone(), meeting_id.clone());
    tokio::spawn(async move {
        let _task = task;
        pipeline::process_imported_audio(st, mid, path).await
    });
    Json(json!({"meeting_id": meeting_id, "status": "processing"})).into_response()
}

async fn get_settings(State(s): State<Shared>) -> Response {
    match s.db.settings() {
        Ok(map) => Json(Value::Object(map)).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Python `str(value)` for JSON-decoded values.
fn python_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64().unwrap_or(0.0);
            if f.fract() == 0.0 && f.abs() < 1e16 {
                format!("{f:.1}")
            } else {
                f.to_string()
            }
        }
        other => other.to_string(),
    }
}

async fn update_settings(State(s): State<Shared>, body: Bytes) -> Response {
    let Ok(Value::Object(settings)) = serde_json::from_slice::<Value>(&body) else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "settings must be a JSON object");
    };
    let settings: Map<String, Value> = settings;
    for (k, v) in &settings {
        if let Err(e) =
            s.db.execute("INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)", [k, &python_str(v)])
        {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    }
    s.stt.reload_config().await;
    s.summarizer.reload_config().await;
    Json(json!({"status": "saved"})).into_response()
}

/// VAD / voiceprint engine status for the Settings page (both bundled as ONNX models).
async fn engine_status(State(s): State<Shared>) -> Json<Value> {
    let (vad_engine, vad_error) = {
        let vad = s.vad.lock().unwrap();
        if vad.is_degraded() {
            ("energy", vad.error_message())
        } else {
            ("silero", None)
        }
    };
    let engine = &s.diarizer.engine;
    let diarization_available = if engine.available() {
        Some(true)
    } else if engine.load_error().is_some() {
        Some(false)
    } else {
        None
    };
    Json(json!({
        "backend": "rust",
        "version": env!("CARGO_PKG_VERSION"),
        "vad_engine": vad_engine,
        "vad_error": vad_error,
        "diarization_available": diarization_available,
        "diarization_error": engine.load_error(),
        "diarization_enabled": s.diarizer.enabled(),
    }))
}

async fn usage_stats(State(s): State<Shared>) -> Json<Value> {
    Json(json!({
        "stt_calls": s.stt.call_count(),
        "llm_calls": s.summarizer.call_count(),
        "estimated_cost": format!("${:.4}", s.stt.estimated_cost() + s.summarizer.estimated_cost()),
    }))
}

async fn ws_transcript(State(s): State<Shared>, Path(id): Path<String>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| handle_socket(s, id, socket, true))
}

async fn ws_minutes(State(s): State<Shared>, Path(id): Path<String>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| handle_socket(s, id, socket, false))
}

/// Transcript sockets receive pushed events; minutes sockets are kept open only (as before).
async fn handle_socket(s: Shared, meeting_id: String, socket: WebSocket, subscribe: bool) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let conn = subscribe.then(|| s.ws.register(&meeting_id, tx));
    let forward = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });
    while let Some(Ok(msg)) = stream.next().await {
        if matches!(msg, Message::Close(_)) {
            break;
        }
    }
    if let Some(c) = conn {
        s.ws.unregister(&meeting_id, c);
    }
    forward.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_str_matches_python_semantics() {
        assert_eq!(python_str(&json!(true)), "True");
        assert_eq!(python_str(&json!(0.6)), "0.6");
        assert_eq!(python_str(&json!(15.0)), "15.0");
        assert_eq!(python_str(&json!(8)), "8");
        assert_eq!(python_str(&json!("hybrid")), "hybrid");
    }
}
