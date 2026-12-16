# Memo - Meeting Minutes App for Windows

[中文](./README.md) | [English](./README.en.md)

Captures system audio and microphone input, transcribes in real time, and generates structured meeting minutes with AI. The backend is written in **Rust** (since v2 it replaces the former Python backend; features and APIs are unchanged).

## Features

- **Dual-channel capture**: records system playback (WASAPI loopback) and the microphone at the same time and mixes them; if one device cannot be opened it automatically falls back to another available device
- **Multi-strategy segmentation**: VAD / Hybrid (VAD + max duration) / Fixed duration, configurable before recording; automatically degrades to Fixed when VAD is unavailable; pauses inside a segment are kept, segments under 3 s wait for a 2 s pause, and short fragments are merged into the next segment instead of being dropped
- **Automatic post-recording refinement**: after recording stops, the full recording is re-transcribed offline; the result becomes the default version and the minutes are generated from it (the live transcript is kept as v1; falls back to it if refinement fails)
- **Configurable minutes detail**: concise / standard / detailed presets (detailed by default); the detailed preset adds per-topic notes, decisions, key figures and open questions; regenerating minutes can pick a level for that run; long meetings are chunked in full instead of dropping the tail
- **Recoverable task status**: progress of re-transcription, post-recording refinement and minutes regeneration is kept by the backend, so leaving the meeting page and coming back still shows the stage and real elapsed time; the meeting list refreshes automatically while a meeting is in progress
- **Real-time transcription**: cloud STT via any OpenAI-compatible API, Chinese / English / auto-detect; the previous segment's text is passed as the prompt for context
- **Three-layer ASR validation**: drops punctuation-only output, garbage (< 30 % meaningful characters) and hallucinations (> 35 chars/s)
- **Voiceprint speaker identification**: GE2E d-vector embeddings + online incremental clustering (dual threshold); after recording, a global agglomerative clustering (AHC) pass corrects the labels
- **AI meeting minutes**: structured minutes (summary / key points / action items / next steps, plus per-topic notes / decisions / key figures / open questions at the detailed level) via an OpenAI-compatible LLM API, plus an auto-generated meeting title
- **Long transcripts**: the whole transcript is chunked and the chunk summaries are consolidated; chunks that exhaust a reasoning model's budget are retried with a larger budget, and repeated failures fall back to a truncated single pass
- **Truncated-JSON salvage**: best-effort repair of truncated LLM JSON; unparseable output fails loudly instead of producing fake minutes
- **Audio import**: import WAV files (16 kHz mono 16-bit works best) and generate minutes
- **Re-transcription versions**: re-transcribe the full recording (whole file + sentence split for short audio, sliding window for long audio) into a new version without overwriting the original
- **Device signal scan**: scan all audio devices for signal before recording; switch devices manually while recording
- **Bundled VAD / voiceprint models**: Silero VAD and the voice encoder ship as ONNX models inside the installer — no Python / PyTorch install; automatic degradation (energy VAD / sequential labels) if a model fails to load
- **Task failure feedback**: regenerate / re-transcribe failures show the concrete reason; tasks interrupted by a restart are reset on startup
- **i18n**: Chinese / English UI; minutes output language configurable
- **Export**: Markdown / TXT
- **System tray**: minimise to tray, start recording from the tray menu

## Tech Stack

| Layer | Technology |
|---|------|
| Frontend | Electron 31 + React 18 + TypeScript + Vite + TailwindCSS |
| State | Zustand |
| Routing | React Router (HashRouter) |
| i18n | i18next + react-i18next |
| Waveform | wavesurfer.js |
| Backend | Rust: axum (HTTP + WebSocket) + tokio |
| Audio | WASAPI (`wasapi` crate, loopback + capture endpoints) |
| VAD / voiceprint | ONNX Runtime (`ort` crate): Silero VAD + Resemblyzer GE2E voice encoder |
| STT | OpenAI-compatible API (whisper-1 / SenseVoiceSmall, …) |
| LLM | OpenAI-compatible API (gpt-4o-mini / deepseek-chat / qwen-plus, …) |
| Database | SQLite (rusqlite, bundled, WAL mode) |
| Packaging | electron-builder (NSIS) + cargo (single `backend.exe` + ONNX models) |

## Architecture

```
┌──────────────────────────────────────────────────────┐
│ Electron main process (electron/main.ts)              │
│  windows · tray · IPC bridge · backend lifecycle      │
└──────────┬──────────────────────────────┬─────────────┘
           │ preload (contextIsolation)    │ spawn (backend-bridge.ts)
           ▼                              ▼
┌─────────────────────┐         ┌──────────────────────────┐
│ React renderer       │  HTTP   │ Rust backend (backend/)   │
│ (src/App.tsx)       │  REST   │  axum + tokio             │
│  Dashboard          │ ◄─────► │  127.0.0.1:8765 (dynamic) │
│  Recording          │         │                           │
│  MeetingDetail      │  WS     │  WASAPI capture → Silero  │
│  Settings           │ ◄─────► │  VAD → STT → voiceprint   │
└─────────────────────┘         │  diarization → LLM minutes│
                                └──────────────────────────┘
```

- The **frontend** gets the backend URL from `window.electronAPI`; no hard-coded address
- The **backend** is a standalone Rust process (`backend.exe`) talking over local HTTP + WebSocket
- **Two WebSockets**: `/ws/transcript/{id}` pushes transcripts and events, `/ws/minutes/{id}` keeps a minutes connection alive

See [docs/rust-backend.en.md](./docs/rust-backend.en.md) for the backend modules and design details.

## Getting Started

### Requirements

- Windows 10/11
- Node.js 20+
- Rust stable (≥ 1.88, MSVC toolchain, install via [rustup](https://rustup.rs))
- No Python / PyTorch needed (the old Python backend is kept in `legacy/backend-python/` for reference only)

### Development

```powershell
# 1. Clone
git clone https://github.com/alickjoe/memo-app.git
cd memo-app

# 2. Install frontend dependencies
npm install

# 3. One-click start (cargo build backend → start backend → start Electron)
.\dev.ps1

# Options
.\dev.ps1 -BackendOnly                   # backend only
.\dev.ps1 -FrontendOnly                  # frontend only (backend already running)
.\dev.ps1 -Release                       # build the backend in release mode

# Or start separately
cargo run --manifest-path backend/Cargo.toml   # backend (default port 8765)
npm run dev                                    # frontend + Electron (new terminal)
```

With `npm run dev`, an existing backend on port 8765 is reused; otherwise Electron starts `backend/target/{release,debug}/backend.exe`, or runs `cargo run --release` if neither exists.

### API Keys

Configure them in the in-app **Settings** page (recommended) or via environment variables:

| Setting | Environment variable | Notes |
|--------|---------|------|
| STT API Key | `MEMO_API_KEY` | speech-to-text API key |
| STT Base URL | `MEMO_STT_API_BASE_URL` | default `https://api.openai.com/v1` |
| LLM API Key | `MEMO_API_KEY` | minutes API key (can be configured separately) |
| LLM Base URL | `MEMO_API_BASE_URL` | default `https://api.openai.com/v1` |

STT and LLM have independent API key / base URL / model settings and work with any OpenAI-compatible service (OpenRouter, DeepSeek, Qwen, …).

Other backend environment variables: `BACKEND_PORT` (listen port, default 8765), `DATA_DIR` (data directory, default `~/.memo`), `MEMO_MODELS_DIR` (ONNX model directory), `RUST_LOG` (log level, default `info`).

### Packaging

```powershell
# Full build (Rust backend + frontend + Electron installer)
.\build\build-electron.ps1

# Rust backend only (outputs backend-dist\backend.exe + backend-dist\models\*.onnx)
.\build\build-backend.ps1

# Or via npm (run build-backend.ps1 first)
npm run electron:build    # tsc + vite build + electron-builder
```

The installer is written to `release/`. Installation downloads nothing (the PyTorch install step is gone).

### Release

Pushing a semver tag triggers GitHub Actions to build and publish a release:

```bash
git tag v2.0.0
git push origin main --tags
```

## Project Structure

```
memo-app/
├── electron/                   # Electron main process
│   ├── main.ts                 # entry, windows, IPC registration
│   ├── preload.ts              # preload (contextIsolation boundary)
│   ├── tray.ts                 # system tray
│   ├── ipc-handlers.ts         # IPC handlers
│   └── backend-bridge.ts       # Rust backend lifecycle (port, health check, graceful stop)
├── src/                        # React frontend
│   ├── App.tsx                 # routes (HashRouter, four pages)
│   ├── pages/                  # Dashboard / Recording / MeetingDetail / Settings
│   ├── components/             # UI components
│   ├── stores/                 # Zustand stores
│   ├── services/               # api.ts (REST) / websocket.ts (WS)
│   ├── i18n/config.ts          # zh / en resources
│   └── types/electron.d.ts     # Electron API typings
├── backend/                    # Rust backend (crate memo-backend, binary `backend`)
│   ├── Cargo.toml / Cargo.lock
│   ├── src/
│   │   ├── main.rs             # entry: logging, model loading, HTTP server
│   │   ├── routes.rs           # all REST + WebSocket routes
│   │   ├── pipeline.rs         # real-time segmentation, re-transcription, import, minutes
│   │   ├── state.rs / config.rs / ws.rs / db.rs / wav.rs / onnx.rs
│   │   ├── audio/              # capture.rs (dual channel), device.rs, wasapi_backend.rs, vad.rs
│   │   ├── stt.rs              # cloud STT + validation + file transcription
│   │   ├── llm/                # summarizer.rs (minutes/chunking/salvage/title), prompts.rs
│   │   └── diarization/        # embedding.rs (mel + ONNX), speaker.rs (online), recluster.rs (AHC)
│   ├── models/                 # silero_vad.onnx, voice_encoder.onnx (shipped with the installer)
│   ├── scripts/export_models.py# model export / parity fixture script (provenance)
│   └── tests/                  # api.rs integration tests + fixtures (Python voiceprint reference)
├── legacy/backend-python/      # former Python backend (reference only, not built)
├── build/                      # build-electron.ps1, build-backend.ps1, generate-icons.py
├── assets/                     # icons, tray icons, NSIS script
├── docs/                       # design docs (Chinese + English)
├── .github/workflows/          # lint.yml, build.yml
├── dev.ps1                     # one-click dev launcher
├── electron-builder.yml        # electron-builder config
└── package.json
```

## Data

| Type | Path | Notes |
|------|------|------|
| Database | `~/.memo/memo.db` | SQLite, WAL mode (same schema as the Python version — no migration on upgrade) |
| Recordings | `~/.memo/recordings/{meeting_id}.wav` | 16 kHz mono 16-bit |
| Backend log | `~/.memo/logs/backend.log` | overwritten on each start |
| Frontend log | `~/.memo/logs/frontend.log` | overwritten on each start |

Set `DATA_DIR` to change the data directory (logs always go to `~/.memo/logs`).

## CI/CD

| Workflow | Trigger | Content |
|----------|---------|------|
| **Lint** | push/PR to main | `frontend-lint`: ESLint + tsc + Vitest; `backend-lint`: cargo fmt + clippy + cargo test (Linux) |
| **Build & Release** | push to main / tag `v*.*.*` / PR to main | `build`: clippy + cargo test on Windows (incl. WASAPI and ONNX) → cargo release build → Vite → electron-builder NSIS installer → GitHub Release on tags |

CI checks and their local equivalents:

| CI check | Local command |
|---------|-------------|
| `frontend-lint` | `npm run lint && npm run typecheck && npm run test` |
| `backend-lint` | `cd backend; cargo fmt --check; cargo clippy --all-targets -- -D warnings; cargo test` |
| `build` | `.\build\build-backend.ps1; npm run build; npx electron-builder` |

## Commands

```powershell
# Development
.\dev.ps1                       # backend + Electron (recommended)
npm run dev                     # frontend + Electron only (backend already running)

# Frontend lint / type check (required after every change)
npm run precommit               # eslint + tsc --noEmit
npm run test                    # Vitest

# Rust backend
cd backend
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test                      # unit tests + API/pipeline integration tests

# Build
npm run build                   # tsc + vite build
npm run electron:build          # build + electron-builder
```

## Third-party Models

| Model | Source | License |
|------|------|--------|
| `backend/models/silero_vad.onnx` | [snakers4/silero-vad](https://github.com/snakers4/silero-vad) | MIT |
| `backend/models/voice_encoder.onnx` | exported from the pretrained GE2E encoder of [resemble-ai/Resemblyzer](https://github.com/resemble-ai/Resemblyzer) | Apache-2.0 |

## License

MIT
