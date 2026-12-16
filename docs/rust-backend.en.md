# Rust Backend Migration Notes

[中文](./rust-backend.md) | [English](./rust-backend.en.md)

Since v2 the Memo backend has moved from Python (FastAPI + PyTorch) to Rust (axum + ONNX Runtime). HTTP / WebSocket APIs, database schema, recording format and the segmentation / diarization algorithms are unchanged; on the frontend only the engine status section of the Settings page changed. The old code is kept in `legacy/backend-python/` for reference and is not built or checked by CI.

## 1. Goals and Principles

- **Same functionality**: route paths, request/response JSON, WebSocket event types and fields, settings keys and SQLite tables are all preserved.
- **Works out of the box**: Silero VAD and the voice encoder ship as ONNX models inside the installer. No Python, PyTorch or Resemblyzer, and no more frozen/source dual mode.
- **Algorithm parity**: mel spectrogram, partial slicing, volume normalisation, online clustering and AHC re-clustering are ported line by line and unit-tested against reference data produced by the Python implementation (voiceprint embedding cosine similarity > 0.9999).
- **Testable**: capture, VAD, STT, LLM and the voiceprint engine are injected through traits; tests use fakes instead of hardware and network.

## 2. Module Mapping

| Python (legacy) | Rust (backend/src) | Responsibility |
|---|---|---|
| `main.py` (routes) | `routes.rs` | all REST + WebSocket routes |
| `main.py` (pipelines) | `pipeline.rs` | real-time segmentation, re-transcription, import, minutes |
| `main.py` (globals / config) | `state.rs`, `config.rs`, `ws.rs` | shared state, recording/diarization config, WS registry |
| `audio/capture.py`, `mixer.py` | `audio/capture.rs` | dual-channel capture, fallback, mixing, WAV persistence, manual switching |
| `audio/sc_pcm_patch.py` | `audio/wasapi_backend.rs` | WASAPI shared mode + AUTOCONVERTPCM with a self-built float32 format — PCM-mix-format endpoints work natively |
| — | `audio/device.rs` | device abstraction (Windows: WASAPI; other platforms: no-op) |
| `audio/vad.py` | `audio/vad.rs` | Silero VAD (ONNX) + energy fallback + hysteresis state machine |
| `stt/engine.py` | `stt.rs` | cloud STT, three-layer validation, whole/sliding-window file transcription |
| `llm/summarizer.py`, `prompts.py` | `llm/summarizer.rs`, `llm/prompts.rs` | minutes, chunk summaries with retry, truncated-JSON salvage, titles |
| `diarization/embedding.py` | `diarization/embedding.rs` | mel spectrogram + GE2E ONNX inference |
| `diarization/speaker.py` | `diarization/speaker.rs` | online dual-threshold incremental clustering |
| `diarization/recluster.py` | `diarization/recluster.rs` | post-meeting AHC re-clustering and DB rewrite |
| `storage/db.py` | `db.rs` | SQLite (rusqlite bundled), idempotent migrations |
| — | `onnx.rs`, `wav.rs` | ONNX Runtime sessions, WAV read/write |
| `tests/*.py` (pytest) | per-module `#[cfg(test)]` + `tests/api.rs` | unit tests + API/pipeline integration tests |

## 3. Key Dependencies

| crate | Purpose |
|---|---|
| `axum` / `tokio` / `tower-http` | HTTP + WebSocket server, async runtime, CORS |
| `rusqlite` (bundled) | SQLite, single connection + WAL, fully compatible with existing DB files |
| `reqwest` (rustls) | STT / LLM calls; like before, certificate verification is disabled for corporate TLS-inspecting proxies |
| `ort` | ONNX Runtime (prebuilt library downloaded at build time and linked statically) |
| `realfft` | STFT for the mel spectrogram |
| `wasapi` (Windows only) | device enumeration, loopback and microphone capture |
| `tracing` | logs to stdout and `~/.memo/logs/backend.log` |

## 4. Bundled Models

| File | Source | Input / Output |
|---|---|---|
| `models/silero_vad.onnx` | official snakers4/silero-vad ONNX (MIT) | `input[1, 64+512]`, `state[2,1,128]`, `sr` → `output`, `stateN`; keeps the 64-sample context and recurrent state like the official `OnnxWrapper` |
| `models/voice_encoder.onnx` | exported pretrained Resemblyzer GE2E encoder (Apache-2.0) | `mels[batch,160,40]` → `embeds[batch,256]` (L2-normalised) |

The models are produced by `backend/scripts/export_models.py` (max deviation from PyTorch ≈ 3e-7). The same script writes `tests/fixtures/voiceprint_reference.*`, the parity reference for the Rust implementation.

Model directory lookup: `$MEMO_MODELS_DIR` → `<directory of backend.exe>/models` → the crate's `backend/models` (development). If a model is missing or fails to load, VAD degrades to energy detection (the segmentation strategy switches to fixed) and diarization degrades to sequential labels with a `diarization_degraded` event.

## 5. API

Same as the Python version except the system endpoints:

| Method | Path | Notes |
|---|---|---|
| GET | `/api/health` | `{"status":"ok","version":"<crate version>","backend":"rust"}` |
| POST | `/api/shutdown` | stops capture and **exits the process gracefully** (previously only stopped capture) |
| GET | `/api/audio/devices` · POST `/api/audio/scan-devices` · GET `/api/audio/signal-status` | devices / signal scan / live RMS |
| POST | `/api/record/start` · `stop` · `pause` · `resume` · `switch-device` | recording control |
| GET/PUT/DELETE | `/api/meetings`, `/api/meetings/{id}` | list, detail, rename, delete |
| POST | `/api/meetings/{id}/regenerate`, `/retranscribe` | regenerate minutes (optional body `{"detail_level": "concise" \| "standard" \| "detailed"}`, this run only) / re-transcribe |
| POST | `/api/import/audio` | import a WAV file |
| GET/PUT | `/api/settings` | settings (values stored with Python `str()` semantics, e.g. `True`, `15.0`) |
| GET | `/api/system/engine-status` | **new**: `vad_engine` (silero/energy), `vad_error`, `diarization_available`, `diarization_error`, `diarization_enabled` |
| GET | `/api/usage/stats` | call counts and estimated cost |
| WS | `/ws/transcript/{id}` | pushes `transcript`, `device_switched`, `diarization_degraded`, `speakers_updated`, `retranscribe_stage`, `retranscribe_done`, `minutes_ready`, `minutes_error` |
| WS | `/ws/minutes/{id}` | kept open (no pushes, same as before) |

Removed: `/api/system/torch-status`, `/api/system/install-torch`, `/api/system/install-resemblyzer`, `/api/system/backend-mode`, and the Electron IPC calls `installTorch`, `restartBackend`, `getPythonInfo`, `uninstallManagedPython`, `getBackendMode`.

## 6. Minor Differences from the Python Version

These are fixes or consequences of the new architecture and do not affect normal use:

1. **Shutdown**: `/api/shutdown` makes the backend exit gracefully (database closed cleanly); Electron force-kills only if it has not exited within 3 s.
2. **Failure status of re-transcription / import**: if minutes generation fails the meeting stays `error` with its reason; previously it was overwritten with `done` afterwards. `retranscribe_done` is only pushed on success.
3. **Loopback-only pacing**: when no microphone can be opened, capture waits for loopback data in 100 ms steps and writes silence when nothing plays; previously silence chunks were produced as fast as possible.
4. **Default system-audio device**: the first recording uses the loopback of the default playback device; previously the first enumerated loopback device was used.
5. **Import without text**: if an imported file yields no transcript, the meeting ends as `done` (no minutes); previously an internal exception left it as `error`.

## 7. Tests and Quality

```powershell
cd backend
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

- Unit tests: STT validation and sentence splitting, LLM parsing/salvage/chunk retry/fallback, VAD hysteresis, mel + voiceprint parity with the Python reference, online clustering, AHC, recluster DB rewrite, WAV I/O, device fallback and switch notifications, config loading.
- `tests/api.rs` integration tests: recording API, settings, engine status, eight segmentation scenarios (including short-fragment merging and minimum segment length), WebSocket message format, task failure feedback, startup watchdog, re-transcription versions and stage events, automatic post-recording refinement and its fallback, background task status (`task` field), minutes detail levels and new sections, meeting CRUD.
- The Windows-only WASAPI code is linted and tested on `windows-latest` by the Build & Release workflow (`cargo clippy` + `cargo test`).

## 8. Development Tips

- After changing the backend, rebuild and restart it (`.\dev.ps1` runs `cargo build` automatically); frontend hot reload does not reload the backend.
- The first build downloads the prebuilt ONNX Runtime library (tens of MB); later builds use the cargo cache.
- To regenerate the models or the parity reference, follow the instructions at the top of `backend/scripts/export_models.py` in a temporary Python environment (Python is not needed at runtime).

## 9. Live Segmentation and Post-Recording Refinement (v2.1)

With short pauses (e.g. `silence_frames=3`, `hangover_frames=1`, about 0.4 s) the v2.0 live VAD segmentation chopped sentences into many sub-second fragments and dropped them, so the live transcript covered less than 10 % of a recording. v2.1 changes (`backend/src/pipeline.rs`):

| Mechanism | Behaviour |
|-----------|-----------|
| Keep pauses inside a segment | Silence frames after speech starts are buffered too; trailing silence is trimmed before STT and excluded from the segment end time |
| Minimum segment length | A segment with less than `MIN_SEGMENT_SECS` (3 s) of speech only ends after a `SHORT_SEGMENT_PAUSE_FRAMES` (20 frames = 2 s) pause; from 3 s on it ends after `vad_silence_frames` |
| Merge short fragments | A fragment that still has less than 1 s of speech (`min_speech_bytes`) when cut is no longer dropped; it is kept and transcribed together with the next segment (the long pause in between is not included) |
| Text context | The last 100 characters of the previous transcript are sent as the Whisper `prompt`; if the provider rejects it with a 4xx, the request is retried once without `prompt`. Audio context stays 0.25 s (longer audio context makes the segment start repeat the previous words) |
| Automatic refinement | When a recording stops, `recordings/{id}.wav` is re-transcribed offline as a whole file (same as the manual "Re-transcribe"), stored as a new version (v2) that becomes the default, and the minutes are generated from it; the live transcript is kept as v1. If refinement fails or the recording is missing, the minutes fall back to the live transcript |
| Regenerate minutes | `/regenerate` uses only the latest transcript version instead of mixing versions |

Refinement pushes the same `retranscribe_stage` / `retranscribe_done` events as a manual re-transcription; the meeting page shows a "Refining the transcript from the full recording" banner from them.

## 10. Task Status and Minutes Detail (v2.2)

See [spec-task-status-and-minutes-detail.en.md](./spec-task-status-and-minutes-detail.en.md). In short:

- `AppState.tasks` (in memory) tracks the running background task of each meeting; `GET /api/meetings/{id}` returns `task: {kind, stage, version, started_at}` (`null` when idle), which the meeting page uses to restore its banner.
- Setting key `llm_minutes_detail`: `concise` / `standard` / `detailed`, defaulting to `detailed`. The `minutes` table gains `topics`, `decisions`, `key_figures`, `open_questions` and `detail_level` columns (idempotent migration).
- Detailed minutes use a 32000-token budget with one 64000 retry when no usable content comes back; long-text chunking no longer has a cap.
