# Spec: Persistent Task Status, Live Meeting List, Configurable Minutes Detail

[中文](./spec-task-status-and-minutes-detail.md) | [English](./spec-task-status-and-minutes-detail.en.md)

Status: **Implemented** (confirmed and implemented 2026-12-16; confirmed: three minutes presets "concise / standard / detailed" with "detailed" as the default; four new sections in the detailed preset; global setting plus a per-run choice when regenerating; the meeting list only needs live status badges. Adjustments made after real-meeting measurements are in section 8)

Target version: v2.2.0

---

## 1. Problems and Root Causes

### 1.1 Leaving the meeting page loses re-transcription / refinement progress

| Symptom | Root cause |
|---------|------------|
| After a manual "Re-transcribe", going back to the list and returning removes the blue in-progress banner; only the minutes spinner is left | `isRetranscribing`, `pendingRetranscribeVersion` and `retranscribeStage` are local state of `MeetingDetail` and are lost on unmount |
| The automatic refinement added in v2.1 shows no stage after returning | Stages are only pushed as WS `retranscribe_stage` events and never stored; on return the WS reconnects but has missed the earlier events, so nothing shows until the next stage event |
| "Regenerate minutes" loses its state the same way | `isRegenerating` is local state too |
| The banner timer restarts at 0 | `TaskStatusBar` counts from mount time, not from when the task actually started |

The only persisted signal is `meetings.status = 'processing'`, which says neither which task is running nor which stage it has reached.

### 1.2 The meeting list is not live

[Dashboard.tsx](../src/pages/Dashboard.tsx) calls `fetchMeetings()` once on mount and never polls or subscribes. Opening a meeting and going back remounts the Dashboard, which is why it only refreshes after "going in and back out".

### 1.3 Minutes are too short

`backend/src/llm/prompts.rs` hard-codes the length limits: the summary is "2-3 sentences" and key points are "3-5 items, 1-2 sentences each". For long transcripts (> 8000 chars) each chunk is also limited to "2-3 sentences" before consolidation, which loses even more information.

Measured locally: a 40-minute meeting with a 10,072-character transcript produced about 950 characters of minutes (a 156-character summary, 5 key points, 5 action items). Most concrete numbers, conclusions and open questions were dropped.

---

## 2. Plan A: Task Status Kept by the Backend, Restored on the Meeting Page

### 2.1 In-memory task registry

Add `tasks: Mutex<HashMap<String, TaskInfo>>` to `AppState` (`backend/src/state.rs`):

```rust
pub struct TaskInfo {
    pub kind: &'static str,      // "live_refine" | "retranscribe" | "regenerate" | "import" | "minutes"
    pub stage: Option<String>,   // "transcribing" | "reclustering" | "minutes"
    pub version: Option<i64>,    // target version of a re-transcription / refinement
    pub started_at: String,      // ISO time, used for the banner timer
}
```

| Write point (`backend/src/pipeline.rs` / `routes.rs`) | kind | Notes |
|---|---|---|
| `finish_live_meeting` starts refinement | `live_refine` | automatic refinement after recording |
| `retranscribe_meeting` endpoint accepts a request | `retranscribe` | manual re-transcription |
| `regenerate_minutes` endpoint accepts a request | `regenerate` | regenerate minutes |
| `process_imported_audio` starts | `import` | audio import |
| refinement fallback, or minutes generated directly | `minutes` | minutes stage only |

- `push_retranscribe_stage()` updates `stage` at the same time as it pushes the WS event, so what is pushed and what can be queried always match.
- The entry is removed when the task ends (`done` / `error`, including the `generate_minutes` failure path and the re-transcription crash fallback).
- Memory is enough: on restart the startup watchdog already turns leftover `processing` meetings into `error` (`INTERRUPTED_BY_RESTART`), so nothing needs to survive a restart.

### 2.2 API

`GET /api/meetings/{id}` gains a `task` field (`null` when no task is running); all other fields are unchanged:

```json
{ "meeting": {...}, "task": {"kind": "retranscribe", "stage": "reclustering", "version": 3, "started_at": "2026-12-16T09:01:02Z"}, ... }
```

### 2.3 Frontend (`src/pages/MeetingDetail.tsx`)

- `loadMeeting()` reads `task` and restores the page state:
  - `retranscribe`: `isRetranscribing = true`, `pendingRetranscribeVersion = task.version`, `retranscribeStage = task.stage`, and the 2-second completion polling is restarted (same as after clicking the button)
  - `regenerate`: `isRegenerating = true`, treated as already having seen the in-progress state (`regenPendingSeenRef = true`)
  - `live_refine`: shows the v2.1 "Refining the transcript from the full recording" banner right away (no longer waits for a WS stage event first)
  - `import` / `minutes`: shows a "Generating minutes" banner
- `TaskStatusBar` gets an optional `startedAt` prop so the timer counts from the real task start and does not restart at 0 s when the user returns.
- The existing WS handling and the 3-second fallback polling stay as they are; the initial state now comes from `task`.

---

## 3. Plan B: Live Meeting List

Only the status badge (recording / processing / done / error) and the title need to update live; no stage text.

- **Polling**: after the `Dashboard` mounts, poll `GET /api/meetings` every 3 s while any meeting is `recording` or `processing`; stop once all of them have finished, and clear the timer on unmount.
- **Window focus**: refresh immediately when the window regains focus (`visibilitychange` / `focus`), which covers restoring the window from the tray.
- **No flicker**: polling refreshes do not toggle `loading` (`fetchMeetings({ silent: true })`), so the list does not flash.
- **Why not a global WebSocket**: the backend runs locally and the list endpoint is cheap; polling needs no new protocol and only sends requests while a meeting is in progress. A `/ws/meetings` channel can be added later if second-level refresh is ever needed.

---

## 4. Plan C: Three Configurable Minutes Detail Levels

### 4.1 Levels

New setting key `llm_minutes_detail` with values `concise` / `standard` / `detailed`. **A missing or empty value means `detailed`**, so upgraded installs default to the detailed preset.

| Section | Concise `concise` | Standard `standard` (same as v2.1) | Detailed `detailed` |
|---------|------|------|------|
| Summary `summary` | 1-2 sentences | 2-3 sentences | one paragraph of 4-6 sentences: purpose, main conclusions, overall progress |
| Key points `key_points` | ≤3 items, 1 sentence each | 3-5 items, 1-2 sentences each | 5-8 one-line highlights (an at-a-glance overview) |
| **Topics** `topics` | — | — | one entry per substantive topic: `{title, background, discussion, conclusion}`; covers every substantive topic, no item limit |
| **Decisions** `decisions` | — | — | decisions explicitly made in the meeting |
| **Key figures** `key_figures` | — | — | amounts, ratios, dates, version numbers, metrics, each with its meaning and context (e.g. "Thailand rollout postponed to week 15") |
| Action items `action_items` | explicit to-dos | same, with owner / deadline if mentioned | same; marks owner or date as "not specified" when not mentioned |
| **Open questions** `open_questions` | — | — | issues left unresolved or to be confirmed after the meeting |
| Next steps `next_steps` | 1 sentence | short description | one paragraph |

Rules added to all three levels: use only the transcript and never invent content; mark unclear passages as "unclear in transcript" instead of guessing names or numbers.

### 4.2 Prompts and generation (`backend/src/llm/prompts.rs`, `summarizer.rs`)

- `DEFAULT_SYSTEM_PROMPT` / `EN_SYSTEM_PROMPT` become a function `system_prompt(level, english)` that builds the requirements and the JSON format description per level; the detailed JSON includes the four new fields.
- Output token budget per level: `concise` / `standard` keep 4000; `detailed` uses 8000 (to leave room for reasoning models; changed to 32000 + a 64000 retry after measurements, see section 8). The existing truncated-JSON salvage still applies.
- **Long transcripts** (> 8000 chars):
  - For the detailed level, the chunk prompt asks for the chunk's topics, key figures, decisions and open questions (about 300-500 words) instead of "2-3 sentences"
  - `CHUNK_SUMMARY_MAX_TOKENS` goes from 2000 to 3000, and the retry budget from 4000 to 6000
  - The consolidation prompt carries the level's requirements and explicitly asks to "merge duplicate topics and keep all figures and conclusions"
  - Concise / standard keep the current chunk prompt
- Title generation is unchanged.

### 4.3 Storage (`backend/src/db.rs`, idempotent migration)

New `minutes` columns: `topics TEXT`, `decisions TEXT`, `key_figures TEXT`, `open_questions TEXT` (all JSON arrays) and `detail_level TEXT`. Existing minutes leave them empty and they are read as empty arrays. `parse_response` and the truncated-JSON salvage handle the new fields: missing fields become empty arrays, and malformed `topics` entries are dropped instead of failing the whole minutes.

### 4.4 API

- `minutes` in `GET /api/meetings/{id}` gains `topics`, `decisions`, `key_figures`, `open_questions` (default `[]`) and `detail_level` (`null` for existing minutes); existing fields are unchanged.
- `POST /api/meetings/{id}/regenerate` accepts an optional body `{"detail_level": "concise" | "standard" | "detailed"}` that applies to this run only and does not change the global setting; without it the global setting is used; an invalid value returns 400.
- The settings API needs no change (`llm_minutes_detail` goes through the generic settings read/write).

### 4.5 Frontend

- **Settings** (`src/pages/Settings.tsx`): add a "Minutes detail" dropdown (concise / standard / detailed) below "Minutes output language" in the LLM section, with a one-line note: the detailed level is more thorough but slower and uses more tokens.
- **Regenerate minutes**: clicking the button opens a small chooser (preselected with the global level); confirming sends `detail_level`. The existing confirmation, in-progress and failure feedback flow is unchanged.
- **Minutes view** (`src/components/MinutesPanel.tsx`), in this order: summary → key points → topics → decisions → key figures → action items → open questions → next steps. New sections only render when non-empty, so existing minutes and the concise / standard levels look exactly as they do today. Each topic is shown as a heading followed by background / discussion / conclusion lines.
- **Export**: Markdown / TXT export (`handleExport`) includes the new sections in the same order.
- **i18n**: Chinese / English strings for the new section headings and the setting; section heading language follows `minutes.language` (the v1.3.3 rule).
- **Types**: update the `Minutes` type in `src/types/`.

---

## 5. Test Plan

**Backend** (`cargo test`)
- prompts: the system prompt for each of the 3 levels × 2 languages contains its field requirements; the detailed one contains the four new fields
- `parse_response`: new fields parse correctly; missing fields become empty arrays; malformed `topics` entries are dropped; truncated-JSON salvage keeps the topics that were fully emitted
- budgets: `detailed` uses 8000; long-text chunks use 3000 / 6000
- `tests/api.rs`:
  - `GET /api/meetings/{id}` returns the matching `task` (kind / stage / version) during refinement, re-transcription and regeneration, and `null` afterwards; failure paths clear it too
  - `regenerate` with `detail_level` affects only that run and is not written to settings; an invalid value returns 400
  - new fields stored in the DB are returned by GET; existing minutes rows return empty arrays

**Frontend** (`npm run test`)
- MeetingDetail: a meeting loaded with a `task` shows the matching banner and stage (retranscribe / regenerate / live_refine)
- Dashboard: polls while a meeting is in progress, updates the badge and stops polling once it turns `done`; does not poll when nothing is in progress
- MinutesPanel: new sections render when non-empty and are hidden when empty
- Settings: the detail dropdown saves `llm_minutes_detail`
- Export includes the new sections

**Real-world check**: regenerate the local 40-minute meeting (10,072-character transcript) at each level and record the minutes length and generation time in the PR description.

---

## 6. Impact and Risks

- **Cost and latency**: the detailed level produces roughly 3-5× today's output and takes correspondingly longer; long-text chunk budgets also grow. The note in Settings points this out.
- **Compatibility**: only new fields, columns and an optional request body are added; existing data and existing API calls are unaffected, and older frontends ignore the new fields.
- **Model variance**: small models may not follow the nested `topics` structure exactly; parsing tolerance covers this (malformed entries are dropped and the other sections still show).
- **Polling**: one local request every 3 s, and only while a meeting is in progress; the overhead is negligible.

## 7. Work Breakdown

| # | Work | Files |
|---|------|-------|
| 1 | Task registry + `task` field + restoring the meeting page + real banner timer | `state.rs`, `pipeline.rs`, `routes.rs`, `MeetingDetail.tsx`, `TaskStatusBar.tsx` |
| 2 | Dashboard polling + refresh on window focus | `Dashboard.tsx`, `stores/meetings.ts` |
| 3 | Three-level prompts, budgets, long-text chunking | `prompts.rs`, `summarizer.rs` |
| 4 | New minutes columns, parsing, API, per-run level on regenerate | `db.rs`, `summarizer.rs`, `pipeline.rs`, `routes.rs`, `tests/api.rs` |
| 5 | Settings, regenerate level chooser, MinutesPanel, export, i18n, types | `Settings.tsx`, `MeetingDetail.tsx`, `MinutesPanel.tsx`, `i18n/config.ts`, `src/types/` |
| 6 | Docs (bilingual README, `docs/rust-backend*.md`), bump to 2.2.0, PR, CI, release | — |

---

## 8. Adjustments During Implementation (confirmed after real-meeting measurements)

Measured on a local 40-minute meeting (60,801-character transcript, model deepseek-v4.1-flash, a reasoning model):

| Item | Original plan | Adjusted | Why |
|------|---------------|----------|-----|
| Long-text chunk cap | at most 8 chunks (~48,000 chars), the rest dropped | **No cap**; the whole transcript is chunked (confirmed 2026-12-16) | The last 3 chunks (~25%) of that meeting were dropped with only a warning; meetings longer than about 30 minutes were affected |
| Detailed output budget | 8000 | **32000** first, one **64000** retry when no usable content came back (confirmed 2026-12-16) | Successful runs used 11,000-23,000 tokens (~7,000-8,000 of content, the rest reasoning), and reasoning sometimes passed 32,000; 24k / 32k were our own settings — the model itself allows about 390k output tokens |
| Retry condition | — | Retry only when there is no usable content (empty, or JSON that cannot be salvaged); a truncated-but-salvaged answer is used as is | Avoids an extra round trip every time |
| Detailed JSON field order | `topics` first | Short lists (decisions, action items, key figures, open questions, next steps) first, `topics` last | Truncation then only loses trailing topics; the on-screen order is unchanged |
| Topic length | unbounded | 1-3 sentences per field, merge closely related topics | Keeps the output size in check |
| Request timeout | 120 s | Derived from the budget: 1 s per 100 tokens, at least 120 s | A 64k retry needs more time |
| Reasoning effort | — | Detailed requests send `reasoning: {effort: "low"}`; a rejected request is resent without it, and the provider is only marked as not supporting it when that resend succeeds | Little measurable effect on this model; kept for models that honour it |
| Provider output caps | — | A request rejected with 400/422 steps down to 16384 → 8192 → 4000 and remembers the value that worked; saving settings clears what was learned | The default gpt-4o-mini allows at most 16384 and DeepSeek's own API 8192, so sending 32000 would fail the minutes (found in code review) |
| Diagnostics | — | Each minutes call logs prompt / completion tokens, content length and `finish_reason` | Tells reasoning exhaustion apart from truncated content |

Measured results (same meeting):

| Level | Minutes length | Time | Notes |
|-------|----------------|------|-------|
| Concise | ~740-1,140 chars | ~30 s | 3 key points |
| Standard | ~1,400-2,200 chars | ~35 s | same as v2.1 |
| Detailed | ~7,800-8,800 chars | 1.5-4 min | 12-20 topics, 6-10 decisions, 9-11 key figures, 14-21 open questions, 18-28 action items; with the final settings 3 runs in a row all succeeded, one of them on the retry |
