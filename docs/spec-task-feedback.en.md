# Spec: Task Feedback and Progress Status for Regenerate Minutes / Re-transcribe

[中文](./spec-task-feedback.md) | [English](./spec-task-feedback.en.md)

> **Implementation note (v2 Rust backend)**: This document was written during the Python backend era. The backend has since been migrated to Rust with unchanged features and APIs; see the [Rust backend migration notes](./rust-backend.en.md) for the Python-to-Rust file mapping: the regenerate endpoint, `GET /api/meetings/{id}` and the `lifespan` startup watchdog in `backend/main.py` → `backend/src/routes.rs`, `backend/src/state.rs`; `generate_minutes`, `_do_retranscribe`, `_run_retranscribe_sync` → `backend/src/pipeline.rs`; `backend/storage/db.py` (idempotent migrations for the `error_message` / `language` columns) → `backend/src/db.rs`; `backend/llm/summarizer.py` → `backend/src/llm/summarizer.rs`; backend pytest cases → Rust unit tests inside the modules and `backend/tests/api.rs`. "pytest / ruff" below now correspond to `cargo test` / `cargo clippy` / `cargo fmt`; the frontend parts are unaffected.

Status: **Confirmed** (confirmed 2026-10-13: implement the plan + startup watchdog + ship v1.3.3 when done; the minutes heading language issue is fixed along with it)

---

## 0. Additional Requirement: Minutes Section Headings Follow the Output Language (confirmed and merged 2026-10-13)

**Problem**: When the UI language is Chinese and the minutes output language is English, the section headings on the summary page (Summary / Key Discussion Points / Action Items / Next Steps) follow the UI language and show Chinese, inconsistent with the English minutes content. Root cause: `MinutesPanel` uses `t('minutes.*')`, which always follows the UI language.

**Fix**:
1. Add a `language TEXT` column to the minutes table (idempotent migration); `generate_minutes` writes the `llm_output_language` at generation time ('en'/'zh'); historical rows leave the column empty
2. `MinutesPanel` heading rendering overrides the i18n language per row: `t('minutes.summary', { lng })`; `lng = minutes.language`; for historical rows without language, fall back to a heuristic (summary contains CJK characters → zh, otherwise en)
3. The minutes in the `GET /api/meetings/{id}` response include the language field

---

## 1. Problem Analysis (current root causes)

### 1.1 Regenerate minutes — no feedback at all (root-cause level)

Current `MeetingDetail.handleRegenerate`:

```ts
await fetch(`${backendUrl}/api/meetings/${id}/regenerate`, { method: 'POST' })
setTimeout(loadMeeting, 2000)   // blindly wait 2s and refresh once; nothing happens after that
```

| # | Defect | Description |
|---|------|------|
| 1 | **Backend does not set status** | The `regenerate` endpoint does not set the meeting to `processing` (LLM generation usually takes 5-60s); status stays `done` throughout |
| 2 | **WS never receives the result event** | The detail page WS only connects in `recording/processing` states; when regenerating a done meeting there is no WS connection → the backend's `minutes_ready` event is never received |
| 3 | No loading state on the button | The button stays clickable during generation (repeated clicks can pile up multiple generation tasks) |
| 4 | Silent failure | When `generate_minutes` throws, status is set to `error`, but **no event is pushed**; the frontend refreshes once after 2 seconds, sees the old minutes if generation is still running, and is completely unaware afterwards |
| 5 | POST response not checked | Without transcript text the backend returns 404; the frontend ignores `res.ok`, so the user gets no indication |
| 6 | Failure reason lost | The failure reason is only written to the backend log, not stored in the database, so the frontend cannot show "why it failed" |

### 1.2 Re-transcribe — has feedback but three kinds of gaps

`handleRetranscribe` already has: button spinner, blue in-progress banner, error banner, 2-second polling (version number appears = success / status=error = failure), WS fallback. Gaps:

| # | Defect | Description |
|---|------|------|
| 1 | **No progress/stage** | Re-transcribe = whole-file STT (minutes for long meetings) + reclustering + regenerating minutes; the banner has only one line of static text, so the user doesn't know which step it's at or how long it will take |
| 2 | **Stuck forever** | Polling only recognizes two terminal states, "version number appears" or "status=error"; if the backend thread crashes before setting status, or an app upgrade restart leaves status permanently at `processing`, the frontend **spins forever** |
| 3 | Vague error message | Failure only shows "Re-transcription failed"; the specific backend reason (e.g. corrupted audio file, invalid API key) is neither stored nor shown |

---

## 2. Solution Overview

A frontend–backend **task status feedback loop**:

```
Click button → button enters loading state (disabled + spinner)
         → backend sets status=processing, clears error_message
         → frontend shows feedback banner (stage text + elapsed-seconds ticker)
         → backend pushes WS events per stage (transcribing → reclustering → minutes)
         → terminal state: success minutes_ready / failure minutes_error (with reason)
         → frontend shows the result or failure reason (dismissible banner), button restored
Fallback: on startup the backend resets leftover processing meetings to error (prevents getting stuck after upgrade restarts)
```

---

## 3. Backend Design

### 3.1 Database: add an `error_message` column to the meetings table

- Idempotent migration `ALTER TABLE meetings ADD COLUMN error_message TEXT` (copying the `_migrate_add_version_column` pattern)
- Set to NULL on success; on failure write an exception summary (truncated to 500 characters)
- The `GET /api/meetings/{id}` response includes `error_message`

### 3.2 regenerate endpoint fix

- When transcript text exists: first `UPDATE meetings SET status='processing', error_message=NULL`, then `create_task`, return 200
- No transcript text: keep returning 404 (the frontend now checks it)

### 3.3 Add feedback to `generate_minutes`

- Success path unchanged (already has the `minutes_ready` WS event + status=done + clearing error_message)
- **New on the exception path**: write `error_message` + push WS event `{"type": "minutes_error", "message": "<reason>"}`
- This function is reused by three paths (recording wrap-up / regenerate / retranscribe), so one change benefits all

### 3.4 `_do_retranscribe` stage events + persisting errors

- Push WS at three stage points: `{"type": "retranscribe_stage", "stage": "transcribing" | "reclustering" | "minutes"}` (STT start / before reclustering / before generating minutes — the last being `generate_minutes`'s own event stream)
- Failure paths (STT failure, reclustering exception, minutes failure): write `error_message` + status=error (existing logic), and push `minutes_error`
- Outer crash fallback in `_run_retranscribe_sync`: currently only logs; add `status=error` + `error_message` (fixes the edge path where "status stays processing forever")

### 3.5 Startup watchdog (prevent getting stuck)

On `lifespan` startup: `UPDATE meetings SET status='error', error_message='应用重启时任务被中断，请重试' WHERE status='processing'`
— handles "spinning forever after an upgrade restart", applying uniformly to all three task types: regenerate / re-transcribe / import.

### 3.6 WS timing notes

When regenerating, the frontend (optimistically) switches the local status to processing immediately after the POST returns and opens the WS connection; the generation task takes ≥ several seconds, so the connection is established before the terminal event, and the timing is safe. Polling serves as the fallback when WS fails (existing pattern reused).

---

## 4. Frontend Design (MeetingDetail.tsx)

### 4.1 Regenerate button state machine

```
idle → (click) generating → done (brief notice, then disappears) / failed (persistent, dismissible banner) → idle
```

- `isRegenerating` state: button disabled + label changes to "Generating minutes..." (reusing the existing spinner style)
- Check `res.ok` on click (404 → banner "No transcript available")
- Show a feedback banner while generating: spinner + stage text + **elapsed-time ticker** (updates every second so the user can see it's "alive")
- Terminal state determined via three channels (whichever arrives first): WS `minutes_ready` / WS `minutes_error` / polling sees status=done|error (reusing the existing 2s polling pattern; on failure read `error_message` from the GET response to show the specific reason)
- Race guard for terminal-state detection: at the moment of the click `meeting.status` is still the old terminal state (done/error), and the optimistic switch to processing happens after the POST returns; the terminal-state effect is guarded by `regenPendingSeenRef` — no terminal state is triggered until processing/recording has been observed, preventing a flash of the "updated" green bar or an old error banner at click time (a defect exposed by regression tests during implementation)
- On success briefly show "Minutes updated", auto-dismissing after 2 seconds; the failure banner persists and can be closed manually
- Mutually exclusive with retranscribe: while either is in progress, the other button is disabled
- Disable regenerate while the meeting is in recording/processing state (prevents generating minutes from an incomplete transcript)

### 4.2 Re-transcribe banner enhancements (keep the existing mechanism, add three pieces)

- Add an **elapsed-time ticker** to the banner (reusing the same component as 4.1)
- Stage text follows the WS `retranscribe_stage` events: Transcribing → Correcting speaker labels → Generating minutes
- The failure banner shows the backend `error_message` (the specific reason if present, otherwise fall back to the existing generic text)

### 4.3 Componentization

Extract the in-progress banner (spinner + text + elapsed time) into a small component (e.g. `TaskStatusBar`), shared by both buttons, to avoid duplicated styling code.

---

## 5. i18n (EN + ZH)

New keys (namespace `meeting`): `regenerating` (Generating minutes...), `regenerateDone` (Minutes updated), `regenerateFailed` (Minutes generation failed), `noTranscript` (No transcript available), `taskElapsed` ({s} seconds elapsed), `stageTranscribing` (Transcribing), `stageReclustering` (Correcting speaker labels), `stageMinutes` (Generating minutes), `taskInterrupted` (The task was interrupted when the app restarted; please retry).

---

## 6. Test Plan

**Backend** (pytest, continuing the existing mock pattern):
- regenerate endpoint: sets processing + clears error_message; returns 404 without transcript text
- `generate_minutes` failure: writes error_message, pushes the `minutes_error` WS event, status=error; success: clears error_message
- retranscribe failure paths: error_message persisted; outer crash fallback sets error
- Startup watchdog: leftover processing → error + message
- Migration: error_message column added idempotently

**Frontend**:
- Existing MeetingDetail tests keep passing (new states must not break existing assertions; sync them if tests assert on button labels)
- Regenerate button disabled while generating (with a fetch mock, assert button disabled and label switch)

**Engineering quality**: `npm run precommit` + `cd backend && ruff check` + `pytest` all green.

### Acceptance Criteria

1. Regenerate: after clicking, the button is immediately disabled and spinning, and the banner shows increasing elapsed time; on failure the banner shows the specific reason (e.g. invalid API key) and can be closed; on success the minutes refresh automatically with a brief notice
2. Re-transcribe: the banner shows elapsed time and stage (transcribing → correcting speakers → generating minutes); on failure it shows the specific reason
3. After a backend upgrade restart, leftover processing meetings show "task interrupted" instead of spinning forever
4. precommit + all three CI checks pass

---

## 7. Implementation Order and Effort

| Step | Content | Estimate |
|------|------|------|
| 1 | DB migration + regenerate endpoint fix + generate_minutes/retranscribe error persistence and WS events + startup watchdog | 2h |
| 2 | MeetingDetail state machine + TaskStatusBar component + i18n | 2h |
| 3 | Frontend and backend tests + precommit + CI | 1h |

About 5h in total, delivered as a single PR (including a version bump to 1.3.3, or per the release cadence).

## 8. Out of Scope

- Per-sentence STT progress percentage (requires reworking the STT engine; low benefit)
- Showing error reasons on Dashboard cards (already on the detail page; not expanding for now)
- Task queue / concurrency control (the existing single thread pool + disabled buttons are sufficient)
