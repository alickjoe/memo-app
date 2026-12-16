//! Processing pipelines: real-time segmentation + transcription, re-transcription,
//! audio import and minutes generation.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use crate::audio::vad::VadState;
use crate::config::{RecordingConfig, CONTEXT_BYTES};
use crate::db::now_iso;
use crate::diarization::recluster::recluster_meeting;
use crate::diarization::speaker::speaker_label;
use crate::llm::prompts::DetailLevel;
use crate::state::Shared;
use crate::stt::truncate_chars;

const BYTES_PER_SEC: f64 = 16000.0 * 2.0;
/// VAD segments with less speech than this only end after a long pause (`SHORT_SEGMENT_PAUSE_FRAMES`).
const MIN_SEGMENT_SECS: f64 = 3.0;
/// 2 s of silence (100 ms frames) ends a segment shorter than `MIN_SEGMENT_SECS`.
const SHORT_SEGMENT_PAUSE_FRAMES: u32 = 20;
/// Trailing characters of the previous transcript passed to STT as the Whisper `prompt`.
const PROMPT_CHARS: usize = 100;

struct SegmentCtx {
    speaker_idx: usize,
    last_speaker: String,
    segment_count: usize,
    discarded: usize,
    prev_tail: Vec<u8>,
    prev_text: String,
}

fn tail(bytes: &[u8], n: usize) -> Vec<u8> {
    bytes[bytes.len() - n.min(bytes.len())..].to_vec()
}

fn tail_chars(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

impl SegmentCtx {
    fn prompt(&self) -> Option<&str> {
        Some(self.prev_text.as_str()).filter(|t| !t.is_empty())
    }

    fn remember_text(&mut self, text: &str) {
        self.prev_text = tail_chars(&format!("{}{}", self.prev_text, text), PROMPT_CHARS);
    }
}

/// Diarize + transcribe + store + push one speech segment.
async fn transcribe_segment(
    state: &Shared,
    meeting_id: &str,
    segment: Vec<u8>,
    start: f64,
    end: f64,
    ctx: &mut SegmentCtx,
    reason: &str,
) {
    let duration = segment.len() as f64 / BYTES_PER_SEC;
    let mut label = None;
    if state.diarizer.worth_try() {
        label = state.diarizer.identify(segment.clone()).await;
        if label.is_none() && !ctx.last_speaker.is_empty() {
            label = Some(ctx.last_speaker.clone());
        }
    }
    let label = match label {
        Some(l) => l,
        None => {
            ctx.speaker_idx += 1;
            if state.diarizer.enabled() && state.diarizer.engine.load_error().is_some() {
                push_diarization_degraded(state, meeting_id);
            }
            speaker_label(ctx.speaker_idx)
        }
    };

    let mut asr_input = ctx.prev_tail.clone();
    asr_input.extend_from_slice(&segment);
    match state.stt.transcribe_with_prompt(&asr_input, ctx.prompt()).await {
        Some(text) => {
            ctx.segment_count += 1;
            ctx.remember_text(&text);
            if let Err(e) = state.db.execute(
                "INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![meeting_id, label, start, end, text],
            ) {
                tracing::error!("Pipeline error: {}", e);
            }
            state.ws.send(
                meeting_id,
                &json!({"type": "transcript", "segment": {"speaker": label, "text": text, "start_time": start, "end_time": end}}),
            );
            tracing::info!(
                "Pipeline: segment #{} transcribed: dur={:.1}s, text_len={}, speaker={}, reason={}",
                ctx.segment_count,
                duration,
                text.chars().count(),
                label,
                reason
            );
        }
        None => {
            ctx.discarded += 1;
            tracing::info!("Pipeline: segment discarded by validation: dur={:.1}s, reason={}", duration, reason);
        }
    }
    ctx.prev_tail = tail(&segment, CONTEXT_BYTES);
    ctx.last_speaker = label;
}

fn push_diarization_degraded(state: &Shared, meeting_id: &str) {
    if !state.diarization_hint_sent.lock().unwrap().insert(meeting_id.to_string()) {
        return;
    }
    let error = state.diarizer.engine.load_error().unwrap_or_else(|| "unknown".into());
    tracing::warn!("Diarization degraded for meeting {}: {}", meeting_id, error);
    state.ws.send(
        meeting_id,
        &json!({"type": "diarization_degraded", "message": "声纹识别引擎不可用，说话人标签按出现顺序编号", "error": error}),
    );
}

fn push_speakers_updated(state: &Shared, meeting_id: &str, speakers: &[String]) {
    state.ws.send(meeting_id, &json!({"type": "speakers_updated", "speakers": speakers}));
}

pub fn push_minutes_error(state: &Shared, meeting_id: &str, message: &str) {
    state.ws.send(meeting_id, &json!({"type": "minutes_error", "message": message}));
}

fn push_retranscribe_stage(state: &Shared, meeting_id: &str, stage: &str) {
    state.update_task(meeting_id, None, Some(stage));
    state.ws.send(meeting_id, &json!({"type": "retranscribe_stage", "stage": stage}));
}

async fn recluster_if_enabled(state: &Shared, meeting_id: &str, audio_path: Option<&Path>) {
    if !state.recluster_enabled() {
        return;
    }
    let speakers = recluster_meeting(meeting_id, &state.db, state.diarizer.engine.clone(), audio_path).await;
    if !speakers.is_empty() {
        push_speakers_updated(state, meeting_id, &speakers);
    }
}

/// Real-time pipeline: multi-strategy segmentation with hysteresis VAD.
pub async fn process_audio_pipeline(state: Shared, meeting_id: String) {
    let mut config = {
        let mut configs = state.active_configs.lock().unwrap();
        configs.entry(meeting_id.clone()).or_insert_with(|| RecordingConfig::load_defaults(&state.db)).clone()
    };
    let vad_degraded = state.vad.lock().unwrap().is_degraded();
    if matches!(config.segmentation_strategy.as_str(), "vad" | "hybrid") && vad_degraded {
        tracing::warn!(
            "VAD is degraded, switching from '{}' to 'fixed' strategy for meeting {}",
            config.segmentation_strategy,
            meeting_id
        );
        config.segmentation_strategy = "fixed".into();
        if let Some(c) = state.active_configs.lock().unwrap().get_mut(&meeting_id) {
            c.segmentation_strategy = "fixed".into();
        }
    }
    let strategy = config.segmentation_strategy.clone();
    tracing::info!(
        "Starting audio pipeline for meeting {} (strategy={}, VAD degraded={})",
        meeting_id,
        strategy,
        vad_degraded
    );
    state.vad.lock().unwrap().configure(
        config.vad_threshold,
        config.vad_speech_confirm_frames,
        config.vad_hangover_frames,
    );

    let mut ctx = SegmentCtx {
        speaker_idx: 0,
        last_speaker: String::new(),
        segment_count: 0,
        discarded: 0,
        prev_tail: vec![],
        prev_text: String::new(),
    };
    let mut buffer: Vec<u8> = vec![];
    let mut audio_offset = 0.0f64;
    let mut segment_start = 0.0f64;
    let (mut chunks_read, mut timeouts, mut silence_count) = (0u64, 0u64, 0u32);
    let mut fixed_accumulated = 0.0f64;
    // VAD segmentation: `buffer[..speech_end]` ends at the last speech frame (pauses inside are kept);
    // a too-short fragment stays in `buffer` (with `in_segment = false`) and is merged into the next one
    let (mut in_segment, mut speech_end, mut speech_bytes) = (false, 0usize, 0usize);

    while state.capture.is_active() {
        let Some(chunk) = state.capture.read_chunk(Duration::from_secs(1)).await else {
            timeouts += 1;
            if timeouts % 5 == 1 {
                tracing::info!("Pipeline: read_chunk timeout #{}", timeouts);
            }
            continue;
        };
        chunks_read += 1;
        let chunk_duration = chunk.len() as f64 / BYTES_PER_SEC;

        if strategy == "fixed" {
            if buffer.is_empty() {
                segment_start = audio_offset;
            }
            buffer.extend_from_slice(&chunk);
            fixed_accumulated += chunk_duration;
            if fixed_accumulated >= config.fixed_chunk_duration {
                let seg = std::mem::take(&mut buffer);
                transcribe_segment(
                    &state,
                    &meeting_id,
                    seg,
                    segment_start,
                    audio_offset + chunk_duration,
                    &mut ctx,
                    "fixed_chunk",
                )
                .await;
                fixed_accumulated = 0.0;
            }
        } else {
            let vad_state = state.vad.lock().unwrap().detect_with_hysteresis(&chunk);
            match vad_state {
                VadState::Speech | VadState::Hangover | VadState::Pending => {
                    silence_count = 0;
                    if !in_segment {
                        in_segment = true;
                        if buffer.is_empty() {
                            segment_start = audio_offset;
                        }
                        tracing::info!("Pipeline: speech start at offset={:.1}s", audio_offset);
                    }
                    buffer.extend_from_slice(&chunk);
                    speech_bytes += chunk.len();
                    speech_end = buffer.len();
                }
                VadState::Silence => {
                    if in_segment {
                        silence_count += 1;
                        buffer.extend_from_slice(&chunk);
                    }
                }
            }
            if in_segment {
                let buffer_duration = buffer.len() as f64 / BYTES_PER_SEC;
                let pause_frames = if (speech_bytes as f64 / BYTES_PER_SEC) < MIN_SEGMENT_SECS {
                    config.vad_silence_frames.max(SHORT_SEGMENT_PAUSE_FRAMES)
                } else {
                    config.vad_silence_frames
                };
                let reason = if silence_count >= pause_frames {
                    Some("long_pause")
                } else if strategy == "hybrid" && buffer_duration >= config.max_segment_duration {
                    Some("max_duration")
                } else if strategy == "vad" && buffer_duration >= 300.0 {
                    Some("vad_safety_max")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    let trailing_silence = (buffer.len() - speech_end) as f64 / BYTES_PER_SEC;
                    let segment_end = audio_offset + chunk_duration - trailing_silence;
                    buffer.truncate(speech_end);
                    if speech_bytes >= config.min_speech_bytes {
                        let seg = std::mem::take(&mut buffer);
                        speech_bytes = 0;
                        transcribe_segment(&state, &meeting_id, seg, segment_start, segment_end, &mut ctx, reason)
                            .await;
                    } else {
                        tracing::info!(
                            "Pipeline: short fragment ({:.1}s speech) kept for merging into the next segment",
                            speech_bytes as f64 / BYTES_PER_SEC
                        );
                    }
                    speech_end = buffer.len();
                    in_segment = false;
                    silence_count = 0;
                    state.vad.lock().unwrap().reset_state();
                }
            }
        }
        audio_offset += chunk_duration;
        if chunks_read % 100 == 1 {
            tracing::info!(
                "Pipeline: chunk #{}, offset={:.1}s, buffer={:.1}s, segments={}, discarded={}, silence={}",
                chunks_read,
                audio_offset,
                buffer.len() as f64 / BYTES_PER_SEC,
                ctx.segment_count,
                ctx.discarded,
                silence_count
            );
        }
    }

    // Remaining buffer (VAD: drop trailing silence)
    let mut final_end = audio_offset;
    if strategy != "fixed" {
        final_end -= (buffer.len() - speech_end) as f64 / BYTES_PER_SEC;
        buffer.truncate(speech_end);
    }
    if buffer.len() >= config.min_speech_bytes {
        let mut asr_input = ctx.prev_tail.clone();
        asr_input.extend_from_slice(&buffer);
        if let Some(text) = state.stt.transcribe_with_prompt(&asr_input, ctx.prompt()).await {
            ctx.segment_count += 1;
            let final_speaker =
                if ctx.last_speaker.is_empty() { speaker_label(ctx.speaker_idx + 1) } else { ctx.last_speaker.clone() };
            let _ = state.db.execute(
                "INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![meeting_id, final_speaker, segment_start, final_end, text],
            );
            tracing::info!("Pipeline: final segment transcribed: dur={:.1}s", buffer.len() as f64 / BYTES_PER_SEC);
        }
    } else if !buffer.is_empty() {
        ctx.discarded += 1;
        tracing::info!("Pipeline: final fragment too short ({:.1}s), skipped", buffer.len() as f64 / BYTES_PER_SEC);
    }

    state.active_configs.lock().unwrap().remove(&meeting_id);
    state.diarization_hint_sent.lock().unwrap().remove(&meeting_id);
    let _ = state.db.execute(
        "UPDATE meetings SET duration_seconds = ?1, status = ?2 WHERE id = ?3",
        rusqlite::params![audio_offset as i64, "processing", meeting_id],
    );
    tracing::info!(
        "Pipeline completed for meeting {}: {} chunks, {} timeouts, {} segments transcribed, {} discarded, {}s duration",
        meeting_id,
        chunks_read,
        timeouts,
        ctx.segment_count,
        ctx.discarded,
        audio_offset as i64
    );
    finish_live_meeting(&state, &meeting_id).await;
}

/// After a live recording: re-transcribe the full WAV into a new (default) version and build the
/// minutes from it; fall back to the live transcript when the recording is missing or refinement fails.
async fn finish_live_meeting(state: &Shared, meeting_id: &str) {
    let audio_path = crate::diarization::recluster::recordings_path(meeting_id);
    let _task;
    if audio_path.exists() {
        let _ = state.db.execute(
            "UPDATE meetings SET audio_path = ?1 WHERE id = ?2 AND (audio_path IS NULL OR audio_path = '')",
            rusqlite::params![audio_path.to_string_lossy().to_string(), meeting_id],
        );
        let version = state.db.latest_transcript_version(meeting_id).unwrap_or(1) + 1;
        tracing::info!("Auto retranscribe after recording: meeting={} version={}", meeting_id, version);
        _task = state.begin_task(meeting_id, "live_refine", Some(version));
        let _guard = state.retranscribe_lock.lock().await;
        match transcribe_new_version(state, meeting_id, &audio_path, version).await {
            Ok(n) => return finish_retranscribe(state, meeting_id, &audio_path, version, n).await,
            Err(e) => {
                tracing::warn!("Auto retranscribe failed for meeting {}, using live transcript: {}", meeting_id, e)
            }
        }
        state.update_task(meeting_id, Some("minutes"), None);
    } else {
        tracing::warn!(
            "Recording not found for meeting {} ({}), skipping auto retranscribe",
            meeting_id,
            audio_path.display()
        );
        _task = state.begin_task(meeting_id, "minutes", None);
    }
    recluster_if_enabled(state, meeting_id, None).await;
    let transcript = state.db.transcript_text(meeting_id, Some(1)).unwrap_or_default();
    if transcript.is_empty() {
        let _ = state.db.execute("UPDATE meetings SET status = 'done' WHERE id = ?1", [meeting_id]);
    } else {
        generate_minutes(state, meeting_id, &transcript).await;
    }
}

/// Generate and store minutes + auto title at the configured detail level, then mark the meeting done (or error).
pub async fn generate_minutes(state: &Shared, meeting_id: &str, transcript: &str) {
    generate_minutes_with(state, meeting_id, transcript, configured_detail_level(state)).await
}

pub fn configured_detail_level(state: &Shared) -> DetailLevel {
    let settings = state.db.settings_str().unwrap_or_default();
    DetailLevel::from_setting(settings.get("llm_minutes_detail").map(String::as_str))
}

pub async fn generate_minutes_with(state: &Shared, meeting_id: &str, transcript: &str, level: DetailLevel) {
    tracing::info!("Generating minutes for meeting {} (detail={})", meeting_id, level.as_str());
    state.update_task(meeting_id, None, Some("minutes"));
    let minutes = match state.summarizer.summarize(transcript, level).await {
        Ok(m) => m,
        Err(e) => {
            let msg = truncate_chars(&e.to_string(), 500);
            tracing::error!("Minutes generation error: {}", msg);
            state.db.set_meeting_error(meeting_id, &msg);
            push_minutes_error(state, meeting_id, &msg);
            return;
        }
    };
    let stored = state.db.execute(
        "INSERT OR REPLACE INTO minutes (meeting_id, summary, key_points, action_items, next_steps, raw_response, generated_at, language, topics, decisions, key_figures, open_questions, detail_level) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        rusqlite::params![
            meeting_id,
            minutes.summary,
            minutes.key_points.to_string(),
            minutes.action_items.to_string(),
            minutes.next_steps,
            minutes.raw_response,
            now_iso(),
            state.summarizer.output_language(),
            minutes.topics.to_string(),
            minutes.decisions.to_string(),
            minutes.key_figures.to_string(),
            minutes.open_questions.to_string(),
            level.as_str(),
        ],
    );
    if let Err(e) = stored {
        let msg = truncate_chars(&e.to_string(), 500);
        state.db.set_meeting_error(meeting_id, &msg);
        push_minutes_error(state, meeting_id, &msg);
        return;
    }
    if let Some(title) = state.summarizer.generate_title(&minutes.summary).await {
        let _ = state.db.execute("UPDATE meetings SET title = ?1 WHERE id = ?2", [&title, meeting_id]);
        tracing::info!("Auto-generated title for meeting {}: {}", meeting_id, title);
    }
    // Mark done only after the title is written so polling clients see the final title
    let _ = state.db.execute("UPDATE meetings SET status = 'done', error_message = NULL WHERE id = ?1", [meeting_id]);
    state.ws.send(meeting_id, &json!({"type": "minutes_ready", "minutes": minutes}));
}

/// Offline re-transcription into a new transcript version.
pub async fn do_retranscribe(state: Shared, meeting_id: String, audio_path: PathBuf, version: i64) {
    let _guard = state.retranscribe_lock.lock().await;
    tracing::info!(
        "Retranscribe task STARTED: meeting={} version={} audio={}",
        meeting_id,
        version,
        audio_path.display()
    );
    let fail = |msg: String| {
        let msg = truncate_chars(&msg, 500);
        state.db.set_meeting_error(&meeting_id, &msg);
        push_minutes_error(&state, &meeting_id, &msg);
    };
    match transcribe_new_version(&state, &meeting_id, &audio_path, version).await {
        Ok(n) => finish_retranscribe(&state, &meeting_id, &audio_path, version, n).await,
        Err(e) => fail(e),
    }
}

/// Offline STT of the whole recording, stored as transcript `version` (nothing is kept on failure).
async fn transcribe_new_version(
    state: &Shared,
    meeting_id: &str,
    audio_path: &Path,
    version: i64,
) -> Result<usize, String> {
    push_retranscribe_stage(state, meeting_id, "transcribing");
    let segments = match state.stt.transcribe_file(audio_path).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Retranscribe error for meeting {}: {}", meeting_id, e);
            return Err(e.to_string());
        }
    };
    if segments.is_empty() {
        tracing::warn!("Retranscribe produced no segments for meeting {}", meeting_id);
        return Err("transcription produced no text (check STT settings and audio file)".into());
    }
    for (i, seg) in segments.iter().enumerate() {
        if let Err(e) = state.db.execute(
            "INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text, version) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![meeting_id, speaker_label(i + 1), seg.start_time, seg.end_time, seg.text, version],
        ) {
            let _ = state.db.execute(
                "DELETE FROM transcript_segments WHERE meeting_id = ?1 AND version = ?2",
                rusqlite::params![meeting_id, version],
            );
            return Err(e.to_string());
        }
    }
    tracing::info!("Retranscribe stored {} segments (version {}) for meeting {}", segments.len(), version, meeting_id);
    Ok(segments.len())
}

/// Recluster + minutes for a freshly stored transcript version; pushes `retranscribe_done` on success.
async fn finish_retranscribe(state: &Shared, meeting_id: &str, audio_path: &Path, version: i64, segments: usize) {
    if state.recluster_enabled() {
        push_retranscribe_stage(state, meeting_id, "reclustering");
        recluster_if_enabled(state, meeting_id, Some(audio_path)).await;
    }
    push_retranscribe_stage(state, meeting_id, "minutes");
    let transcript = state.db.transcript_text(meeting_id, Some(version)).unwrap_or_default();
    generate_minutes(state, meeting_id, &transcript).await;
    // generate_minutes owns the final status on failure; only report success when it is done
    let status = state
        .db
        .query_one("SELECT status FROM meetings WHERE id = ?1", [meeting_id])
        .ok()
        .flatten()
        .and_then(|r| r[0].as_str().map(str::to_string));
    if status.as_deref() == Some("done") {
        state.ws.send(meeting_id, &json!({"type": "retranscribe_done", "version": version, "segments": segments}));
    }
}

/// Imported WAV: 10 s chunks → STT, recluster, minutes.
pub async fn process_imported_audio(state: Shared, meeting_id: String, file_path: PathBuf) {
    tracing::info!("Processing imported audio: {}", file_path.display());
    let data = match crate::wav::read_wav(&file_path) {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("Import processing error: {}", e);
            let _ = state.db.execute("UPDATE meetings SET status = ?1 WHERE id = ?2", ["error", &meeting_id]);
            return;
        }
    };
    let chunk_size = 16000 * 10 * 2;
    let mut offset = 0.0f64;
    for chunk in data.frames.chunks(chunk_size) {
        if chunk.len() < 32000 {
            continue;
        }
        if let Some(text) = state.stt.transcribe_with_validation(chunk).await {
            let _ = state.db.execute(
                "INSERT INTO transcript_segments (meeting_id, speaker, start_time, end_time, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![meeting_id, "Speaker A", offset, offset + chunk.len() as f64 / 32000.0, text],
            );
        }
        offset += chunk.len() as f64 / 32000.0;
    }
    recluster_if_enabled(&state, &meeting_id, Some(&file_path)).await;
    let transcript = state.db.transcript_text(&meeting_id, None).unwrap_or_default();
    if !transcript.is_empty() {
        generate_minutes(&state, &meeting_id, &transcript).await;
    }
    let status = state
        .db
        .query_one("SELECT status FROM meetings WHERE id = ?1", [&meeting_id])
        .ok()
        .flatten()
        .and_then(|r| r[0].as_str().map(str::to_string));
    if status.as_deref() != Some("error") {
        let _ = state.db.execute(
            "UPDATE meetings SET status = ?1, duration_seconds = ?2 WHERE id = ?3",
            rusqlite::params!["done", offset as i64, meeting_id],
        );
    } else {
        let _ = state.db.execute(
            "UPDATE meetings SET duration_seconds = ?1 WHERE id = ?2",
            rusqlite::params![offset as i64, meeting_id],
        );
    }
}
