# Spec: Speaker Identification Rework Based on Voiceprint Embeddings (Timbre)

[中文](./spec-speaker-diarization.md) | [English](./spec-speaker-diarization.en.md)

> **Implementation note (v2 Rust backend)**: This document was written during the Python backend era. The backend has since been migrated to Rust with unchanged features and APIs; see the [Rust backend migration notes](./rust-backend.en.md) for the Python-to-Rust file mapping: `backend/diarization/embedding.py` / `speaker.py` / `recluster.py` → `backend/src/diarization/embedding.rs` / `speaker.rs` / `recluster.rs`; `backend/audio/vad.py` → `backend/src/audio/vad.rs`; `backend/audio/capture.py` → `backend/src/audio/capture.rs`; the `backend/main.py` integration points (`_transcribe_segment()`, `process_audio_pipeline()`, `_run_retranscribe_sync()`, `process_imported_audio()`) → `backend/src/pipeline.rs`, `backend/src/state.rs`, and the `diarization_*` settings → `backend/src/config.rs` (`DiarizationConfig`); `backend/storage/db.py` → `backend/src/db.rs`; `backend/tests/test_diarization.py` (pytest) → Rust unit tests inside the modules (`cargo test`). **PyTorch / torchaudio / Resemblyzer are no longer installed at runtime**: the Resemblyzer GE2E voice encoder and Silero VAD are both bundled with the app as ONNX models (`backend/models/voice_encoder.onnx`, `backend/models/silero_vad.onnx`) and run via ONNX Runtime (the `ort` crate). The torch/Resemblyzer auto-install flow described below (install steps in dev.ps1 and electron python-bridge, the webrtcvad/librosa/scipy stubs, PyInstaller module exclusions, the win32 marker in requirements.txt) has been removed; `electron/python-bridge.ts` was replaced by `electron/backend-bridge.ts`, and the `/api/system/torch-status`, `install-torch`, `install-resemblyzer` and `backend-mode` endpoints were replaced by `GET /api/system/engine-status`. The degradation logic is kept, but its trigger changed from "torch unavailable" to "ONNX model / runtime failed to load". "pytest / ruff" below now correspond to `cargo test` / `cargo clippy` / `cargo fmt`.

Status: **Confirmed and implemented** (2026-10-09, user confirmed four items: Resemblyzer choice / enable reclustering / defer Phase 2 / rest of the spec)

Key adjustments made during implementation (relative to the original spec):
- Mel spectrogram computation replicated with numpy FFT + torchaudio mel filterbank, **with no dependency on librosa/scipy at all** (cleaner than the originally planned librosa wheel);
- The webrtcvad stub was extended into a set of three (webrtcvad / librosa / scipy.ndimage.morphology), because the import chain of the resemblyzer package `__init__` triggers all three;
- `identify()` embedding computation runs in `asyncio.to_thread`, so CPU inference doesn't block the event loop;
- Batch embedding for reclustering uses a chunked forward pass with a mel configuration shared across the batch (128 partials per chunk), several times faster than calling embed_utterance per window;
- PyInstaller packaging explicitly uses `--exclude-module torch/resemblyzer/...`, keeping the frozen exe at its original size (frozen mode takes the degraded path);
- Windows auto-install flow: a fault-tolerant step was added to the torch install flow in dev.ps1 and electron python-bridge (`pip install --no-deps Resemblyzer==0.1.4`; failure only degrades and doesn't block);
- requirements.txt installs torch+torchaudio under the win32 marker (not installed on CI Linux, so the lint workflow isn't slowed down).


Scope: mainly `backend/` (Python backend); minor frontend changes only (optional)

---

## 1. Problem Analysis (why the current implementation is inaccurate)

Current implementation `backend/diarization/speaker.py`:

```python
# Features: [RMS energy, zero-crossing rate, approx. spectral centroid, kurtosis]
rms = np.sqrt(np.mean(samples_np ** 2))
zcr = np.sum(np.abs(np.diff(np.sign(samples_np)))) / (2 * len(samples_np))
spectral_centroid = np.sum(np.abs(np.diff(samples_np))) / len(samples_np)
kurtosis = ...
```

| # | Defect | Description |
|---|------|------|
| 1 | **Features have no discriminative power (root cause)** | RMS = volume, zero-crossing rate = share of high-frequency noise, kurtosis = waveform peakiness — these are mainly determined by "microphone distance / volume settings / background noise / speech content" and have almost nothing to do with "who is speaking". The same voice speaking quietly gets classified as a different person |
| 2 | Euclidean distance + raw scales | The 4 features differ hugely in scale and variance; a hard threshold of 2.0 has no statistical meaning |
| 3 | EMA drift | The 0.7/0.3 moving average gradually pulls the "centroids" of different speakers toward each other |
| 4 | Forced merge at the cap | Once 4 speakers are reached, new ones are forced into the most similar one, and errors keep propagating |
| 5 | No global consistency | Each segment is decided independently online; if the same person's volume/content changes midway they get split into two labels, which can't be corrected afterwards |

Real "timbre" discrimination relies on **speaker voiceprint embeddings** (speaker embedding): a neural network encodes a stretch of speech into a vector of a few hundred dimensions, where vectors of the same person are close and those of different people are far apart. This is the standard diarization approach in current academia/industry.

---

## 2. Solution Overview

A three-layer structure, each building on the previous:

```
┌─ Layer 1: Voiceprint embedding engine (replaces the current hand-crafted features)
│    Each speech segment → 256-dim d-vector (pretrained GE2E LSTM, CPU inference)
│
├─ Layer 2: Online incremental clustering (during live transcription)
│    Cosine similarity + dual-threshold matching + multi-speaker centroid maintenance
│
└─ Layer 3: Post-meeting global reclustering (after recording ends, quality safety net)
     Read the saved recording WAV → fine slicing with Silero VAD → full embedding
     → agglomerative hierarchical clustering → rewrite all speaker labels of the meeting → WebSocket push
```

Layer 3 is the key added value: online decisions are allowed to be wrong, and after the meeting global clustering over the full data corrects them (fixing "same person split into two labels / two people merged"); the user sees the corrected result directly on the meeting detail page.

---

## 3. Technology Selection

| Option | Embedding quality | Deployment risk (Windows desktop / corporate network) | Verdict |
|------|---------|------|------|
| **A. Resemblyzer (GE2E d-vector, 256-dim)** | Good (usable-grade VoxCeleb1 verification) | Model `pretrained.pt` (~17MB) **bundled in the wheel, zero runtime downloads**; torch is already installed with Silero VAD in source mode; the only pitfall is that the `webrtcvad` dependency needs compiling on Windows (see §6 for the workaround) | ✅ **Recommended (Phase 1)** |
| B. SpeechBrain ECAPA-TDNN (192-dim) | Better (EER on the order of ~0.7%) | The ~80MB model must be downloaded from HuggingFace on first run, which is uncertain behind the corporate TLS gateway; heavy speechbrain dependency tree | Alternative (could become an engine switch option in Phase 3) |
| C. ONNX WeSpeaker / CAM++ | Good | Runs without torch (works in the frozen exe too), but requires shipping a ~28MB ONNX model file + onnxruntime; needs extra asset-packaging work | Alternative (if voiceprints are also wanted in frozen mode) |
| D. pyannote.audio end-to-end diarization | Best | Models are HF-gated and need a token, heavy dependencies, and the offline whole-file processing mode conflicts with this project's streaming segmented architecture | Not adopted |
| E. Current hand-crafted features | No discriminative power | — | Deprecated |

Core reasons for **recommending A**:
- Consistent with the existing architecture: source mode already installs torch + torchaudio (same chain as Silero VAD), with zero new runtime downloads;
- The `pip install Resemblyzer` wheel bundles the pretrained model, avoiding the risk of runtime downloads over the corporate network;
- Fast CPU inference (on the order of ~100ms per segment); running asynchronously per segment doesn't affect the live transcription pace;
- Apache-2.0 license, safe for commercial use.

**Degradation matrix** (aligned with the existing Silero VAD degradation pattern):

| Runtime condition | Behavior |
|---------|------|
| torch available (source mode main path) | Voiceprint identification fully available |
| torch unavailable (frozen exe) | Voiceprint engine fails to load → explicitly marked degraded, falls back to "sequential labels (Speaker A/B/…)", pushes a one-time WS notice event, notice visible in the UI, no crash |
| Single speech segment < 1.0s | The segment is not independently voiceprinted (too short to be reliable); it reuses the previous segment's speaker label |

---

## 4. Detailed Design

### 4.1 New file `backend/diarization/embedding.py` — voiceprint engine wrapper

```python
class VoiceprintEngine:
    """Resemblyzer GE2E voiceprint embedding wrapper, incl. preprocessing and degradation management"""
    def load(self) -> bool            # lazy load; on failure → self.available=False (no exception)
    def embed(self, pcm16_bytes) -> np.ndarray | None
        # internally: int16 bytes → float32/32768 → volume normalization (-30dBFS, reusing resemblyzer's
        # normalize_volume logic) → energy-based trimming of leading/trailing silence (no webrtcvad)
        # → VoiceEncoder.embed_utterance() → float32[256] (L2-normalized)
```

Key points:
- **Bypass webrtcvad**: don't use resemblyzer's `trim_long_silences` (it depends on webrtcvad); instead trim with our own energy VAD (reusing the energy logic in the existing `audio/vad.py`); for speech segments ≥1s the trimming quality is sufficient.
- Installation: `pip install Resemblyzer --no-deps` + `pip install librosa scipy` (both have prebuilt wheels on Windows), and inject a webrtcvad stub module before import to keep its import chain from failing (see §6).
- Model load failure (no torch, etc.) → `available=False`, upstream takes the degraded path.

### 4.2 Rewrite `backend/diarization/speaker.py` — online incremental clustering

```python
class SpeakerDiarizer:
    MATCH_THRESHOLD = 0.70    # absolute cosine-similarity threshold (configurable)
    MARGIN          = 0.10    # threshold on best-vs-second-best gap (configurable)
    MAX_SPEAKERS    = 6       # cap (relaxed from 4; beyond it, assign to nearest cluster without updating centroid)
    EMA_ALPHA       = 0.20    # centroid update rate

    def identify(self, segment_bytes) -> str | None
        # 1) embed to get vector v (unavailable/too short → None; caller reuses previous or sequential label)
        # 2) compute cosine against all centroids
        # 3) best ≥ THRESHOLD and (best − second) ≥ MARGIN → hit:
        #      update centroid via EMA, then return that label
        #    else if under the cap → create new Speaker X (return label)
        #    else (over the cap) → assign to most similar cluster, return its label, don't update centroid
```

Key points:
- **Interface change**: `identify()` returns the label directly on success (including newly created ones), and returns None only when "undecidable". This fixes the current fragile coupling where "the diarizer's internal labels and the caller's labels are generated separately".
- Maintain a **centroid** per speaker (instead of a bare EMA single vector drifting step by step); update only on a hit, never on a miss, to avoid erroneous pulling together.
- Thresholds can be overridden from settings (see 4.5).

### 4.3 New file `backend/diarization/recluster.py` — post-meeting global reclustering

```python
async def recluster_meeting(meeting_id, db) -> None
    # 1) read recording WAV: ~/.memo/recordings/{meeting_id}.wav (librosa.load, auto-resampled to 16k)
    # 2) Silero VAD (reuse the loaded instance) to get speech time intervals; energy method if unavailable
    # 3) cut speech intervals into 1.5~3s windows (0.2s overlap), batch embedding (<150ms per window)
    # 4) greedy agglomerative hierarchical clustering (average-link, cosine distance = 1 − sim, distance threshold = 1 − MATCH_THRESHOLD),
    #    ~60 lines of pure numpy, no sklearn
    # 5) sort clusters by "first appearance time" → rename to Speaker A/B/C… (consistent semantics across meetings)
    # 6) map back to transcript_segments by time interval: the cluster with the longest overlap with each segment is its label
    #    → UPDATE transcript_segments SET speaker=?
    # 7) WS push {"type": "speakers_updated", "speakers": [...]}; skip if there is no matching WS connection
```

Key points:
- **No database schema change**: the recording WAV is already persisted (`capture.py` writes `~/.memo/recordings/{meeting_id}.wav`); re-embedding after the meeting gives higher quality than storing per-segment BLOBs (finer-grained windows can be used), with zero schema migration.
- Trigger points (three):
  1. In the `finally` wrap-up of `process_audio_pipeline()`, after the segments are saved (normal end of recording);
  2. In `_run_retranscribe_sync()`, after the new version's segments are stored (only affects segments of the latest version);
  3. In `process_imported_audio()`, after the imported audio has been processed.
- The `diarization_recluster` setting can turn it off (when off, skip and keep the online labels).
- Retranscribe version handling: only rewrite rows of the meeting with `version = MAX(version)`; historical versions are untouched.

### 4.4 `backend/main.py` integration points (minimally invasive)

- `_transcribe_segment()`:
  - When `diarizer.identify(segment_bytes)` returns None and it is **not the first segment**, reuse the previous segment's speaker (keeps labels coherent for short segments/embedding failures); only when the first segment returns None is sequential numbering used.
  - Existing STT calls, persistence, and WS push logic are unchanged (the `speaker` field format is unchanged, so the frontend is compatible with zero changes).
- On `main.py` startup build `SpeakerDiarizer(VoiceprintEngine())`; the diarizer manages the engine lifecycle and degradation internally.

### 4.5 Settings (settings table + `src/pages/Settings.tsx`)

| key | Default | Description |
|-----|------|------|
| `diarization_enabled` | `true` | When off, fall back to sequential labels |
| `diarization_match_threshold` | `0.70` | Cosine hit threshold (higher → more conservative, more likely to create new speakers) |
| `diarization_margin` | `0.10` | Dual-threshold margin |
| `diarization_max_speakers` | `6` | Speaker cap |
| `diarization_recluster` | `true` | Post-meeting global reclustering switch |

Frontend: add a "Speaker identification" subsection to the Settings recording page (engine status display: available / degraded reason); same read/write chain as `recording_*`.

### 4.6 WebSocket Protocol

- New (one-shot) event: `{"type": "speakers_updated", "speakers": ["Speaker A", ...]}` → `src/pages/MeetingDetail.tsx` re-fetches the meeting's transcript on receipt.
- The existing `transcript` event format is unchanged.

### 4.7 Frontend changes (optional, not included in Phase 1 by default)

Renaming speaker chips ("Speaker A" → real name, mapping stored per meeting) and extending live-stream colors are high-value but independent of identification accuracy; recommend confirming separately in Phase 2.

---

## 5. Performance and Resources

| Item | Magnitude |
|----|------|
| Per-segment embedding latency | ~100ms/CPU (once per segment, can run in parallel with STT network calls; not a bottleneck) |
| Total reclustering time | 1 hour of recording ≈ ~1-2 minutes of full-window embedding (runs in a background thread, doesn't block UI/STT) |
| Memory | Model ~30MB + 256 floats per cluster centroid |
| Disk | Pretrained model ~17MB (bundled in the wheel); embeddings are not stored in the DB |
| Network dependency | pip at install time (HTTPS, verified to work through the corporate gateway); zero runtime downloads |

---

## 6. Risks and Mitigations

| # | Risk | Mitigation |
|---|------|------|
| 1 | `webrtcvad` has no prebuilt wheel on Windows; pip source builds require MSVC | `pip install Resemblyzer --no-deps` + install only librosa/scipy (all wheels), and inject a webrtcvad stub module before import (the stub only satisfies the import chain; runtime paths never touch it). **The first implementation step is a 10-minute dependency spike** (Debian dev machine + pip download chain); on failure fall back to option C (ONNX) |
| 2 | Mixed microphone + system playback (AudioMixer): remote meeting voices go speaker→microphone, with a very different timbre channel from in-room voices | Phase 1 treats it as "one mixed channel" and documents it as a known limitation; v2 could cluster separately per audio source |
| 3 | Similar timbres (same gender, similar pitch) wrongly merged | Dual threshold (margin) + post-meeting global reclustering as a safety net; thresholds are adjustable |
| 4 | GE2E trained on English corpora; effectiveness for Chinese speakers | Speaker discrimination transfers across languages and is still far better than the status quo; synthetic test cases are generated with Chinese parameters for validation; if real-world results fall short, evaluate ECAPA (option B leaves an upgrade path) |
| 5 | Reclustering rewriting labels conflicts with user expectations (user already renamed manually?) | Phase 1 has no rename feature, so there's no conflict surface; once Phase 2 introduces renaming, reclustering must skip renamed segments (to be designed then) |
| 6 | frozen exe (no torch) mode | Degradation matrix is explicit: voiceprint unavailable → sequential labels + UI notice, no crash, no blocking |

---

## 7. Test Plan

- **Unit tests** (`backend/tests/test_diarization.py`, pytest, following the existing asyncio_mode=auto):
  - Synthetic audio: generate alternating speech of 2–4 people with different fundamental frequencies (85/120/180/220Hz) + different formant filters + light noise, and assert thresholds on online clustering agreement and reclustering agreement;
  - Dual-threshold logic: high similarity to the same centroid hits / similar but insufficient margin → new speaker;
  - Short segments reuse the previous label; over the cap goes to the nearest cluster without updating the centroid;
  - Degradation: when the engine is unavailable, identify returns None and the pipeline completes normally;
  - recluster: full flow on a synthetic WAV → labels rewritten correctly, WS event payload asserted.
- **Engineering quality**: `cd backend && pytest`, `ruff check backend/`, `npm run precommit` all green (mandatory, see AGENTS.md).
- **Manual verification**: real two-person conversation recordings, comparing speaker label correctness before and after the rework; compare before and after reclustering.

### Acceptance Criteria

1. Synthetic 2-person alternating audio: label agreement ≥95% after reclustering, ≥90% online (current baseline ~close to random);
2. Per-segment voiceprint processing latency <300ms (dev machine CPU);
3. Graceful degradation without torch; the main recording/transcription flow is unaffected;
4. precommit + CI (frontend-lint / backend-lint / build) all pass.

---

## 8. Implementation Order and Effort

| Step | Content | Estimate |
|------|------|------|
| 0 | Dependency spike: pip install Resemblyzer --no-deps + librosa/scipy + webrtcvad stub import check + model loading + embedding smoke test on real/synthetic audio | 0.5h |
| 1 | Rewrite `embedding.py` + `speaker.py` + unit tests | 2-3h |
| 2 | `main.py` integration (short-segment reuse, degradation notice over WS) | 1-2h |
| 3 | `recluster.py` + three trigger points + WS event | 2h |
| 4 | Settings frontend and backend (5 settings + engine status display) | 1h |
| 5 | Complete tests + precommit + CI verification | 1h |

About 8-10h in total, deliverable in multiple PRs (steps 0-2 are the core of PR1; 3 is PR2 reclustering; 4-5 wrap up).

---

## 9. Phase 2 Candidates (not in this round; to be confirmed separately)

1. Voiceprint enrollment: pre-record a 10s self-introduction to build "known speaker profiles", mapping directly to real names in real time;
2. Speaker rename UI + per-meeting mapping storage;
3. ECAPA-TDNN engine switch option (choose the engine in settings);
4. Independent voiceprint clustering for the microphone and system playback channels.
