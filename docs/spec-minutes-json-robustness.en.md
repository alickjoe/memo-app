# Spec: Robust Minutes JSON Parsing (v1.3.4)

[中文](./spec-minutes-json-robustness.md) | [English](./spec-minutes-json-robustness.en.md)

> **Implementation note (v2 Rust backend)**: This document was written during the Python backend era. The backend has since been migrated to Rust with unchanged features and APIs; see the [Rust backend migration notes](./rust-backend.en.md) for the Python-to-Rust file mapping: `backend/llm/summarizer.py` (`_call_llm`, `_parse_response`, `_salvage_truncated_json`, `summarize()`, etc.) → `backend/src/llm/summarizer.rs`; `backend/llm/prompts.py` → `backend/src/llm/prompts.rs`; `generate_minutes` in `backend/main.py` → `backend/src/pipeline.rs`; `backend/tests/test_minutes_parse.py` (pytest) → Rust unit tests inside the module. The "pytest / ruff" regression runs mentioned below now correspond to `cargo test` / `cargo clippy` / `cargo fmt`.

Status: Confirmed (2026-10-13, user chose the "full solution" + ship v1.3.4)

## Symptom

After generating minutes for a long meeting (e.g. a 208-segment transcript), the "Summary" section shows the raw ```` ```json ```` text directly,
and Key Discussion Points / Action Items / Next Steps are all empty; short meetings work fine.

## Root Cause

| # | Problem | Location |
|---|------|------|
| 1 | Minutes generation `max_tokens=2000` is not enough for long-meeting integrated minutes → output truncated (finish_reason=length) → incomplete JSON | `_call_llm` in `backend/llm/summarizer.py` |
| 2 | Parse failure **silently falls back**: stuffs the first 500 characters of the raw response into summary and leaves all other fields empty → frontend shows "raw JSON + empty sections" | `_parse_response` fallback branch |
| 3 | `summarize()` swallows every exception (network error / no API key) into the fixed `_fallback_response()` text → `generate_minutes` gets a "successful" result → meeting wrongly lands in `done` with fake minutes, bypassing the v1.3.3 failure banner | `summarize()` try/except |

Short meetings' JSON fits within 2000 tokens → parses fine, which explains why "some meetings are fine".

## Fix (backend only, zero frontend changes)

1. **Prevent truncation**: lift the minutes generation `max_tokens` to a module constant `MINUTES_MAX_TOKENS = 4000`
   (compatible with mainstream model output limits), and read `finish_reason`, logging a warning on `length`.
2. **Truncation salvage parsing** `_salvage_truncated_json`: stack-based scan that closes unterminated strings / brackets;
   on failure, back off to the previous comma boundary and retry (up to 8 rounds), recovering as much of the already generated
   summary / key_points fields as possible — truncation no longer means "all empty + raw JSON".
3. **Parse failure now raises**: if salvage also fails → `raise ValueError(first 200 characters of the raw response)` →
   the existing except path in `generate_minutes` → `status=error` + `error_message` +
   frontend red banner + regenerate button (v1.3.3 infrastructure reused directly).
4. **LLM exceptions no longer masquerade as done**: network / configuration exceptions in `summarize()` are propagated upward
   (`_fallback_response` removed), uniformly using the error banner semantics.

## Tests

`backend/tests/test_minutes_parse.py`:

- `_parse_response`: bare JSON / ```json fence / surrounding chatter → parsed normally
- Truncated in the middle of a string value → salvages summary + key_points + partial fields
- Truncated at the start of an array (`"action_items": [`) → salvages existing fields, missing fields empty
- Completely unparseable (no JSON / pseudo-JSON) → raise
- `summarize()` without API key → raise; parse errors propagate upward
- `MINUTES_MAX_TOKENS >= 4000` assertion

Regression: full pytest suite, vitest 47 (zero frontend changes), `npm run precommit`.
