# Spec: Fix for Chunked Minutes Generation Failure on Long Meetings (v1.3.5)

[中文](./spec-minutes-long-text-fallback.md) | [English](./spec-minutes-long-text-fallback.en.md)

> **Implementation note (v2 Rust backend)**: This document was written during the Python backend era. The backend has since been migrated to Rust with unchanged features and APIs; see the [Rust backend migration notes](./rust-backend.en.md) for the Python-to-Rust file mapping: `backend/llm/summarizer.py` (chunk summarization, line-boundary splitting, truncated single-call fallback, per-chunk retry, etc.) → `backend/src/llm/summarizer.rs`; `backend/llm/prompts.py` → `backend/src/llm/prompts.rs`; `generate_minutes()` in `backend/main.py` → `backend/src/pipeline.rs`; `backend/tests/test_minutes_long_text.py` (pytest) → Rust unit tests inside the module. The "pytest / ruff" regression runs mentioned below now correspond to `cargo test` / `cargo clippy` / `cargo fmt`.

Status: Confirmed (2026-11-03, user chose the "full solution" + ship v1.3.5)

## Symptom

Generating minutes for long meetings (e.g. 286 segments / 25 minutes) **repeatedly** fails with a red banner:

```
会议纪要生成失败：LLM produced no segment summaries for long transcript
```

## Root Cause (verified)

User environment: OpenRouter + LLM model `z-ai/glm-5.3-flash` (a reasoning model), output language Chinese.

Evidence from frontend.log:

- `WARNING:memo.llm:Title generation returned empty content (finish_reason=length)`
  — title generation (`max_tokens=500`) had its budget consumed by reasoning and returned empty content
- For the same meeting `360dba6c…`, every regenerate yields `LLM produced no segment summaries for long transcript`
- No 429/401/quota errors at all → not a rate-limit/network problem

Conclusion: the reasoning model spends the entire `max_tokens` budget on its chain of thought; at 500 tokens the content is empty
(finish_reason=length). Chunk summaries and title generation both use 500 → guaranteed failure, while the main path at 4000 works fine.

Transcripts >8000 characters go through `_summarize_long_text`: split into 6000-character chunks and call the LLM per chunk to summarize
(`max_tokens=500`, a single user message, no system prompt); it raises when **no chunk at all returns content**.

## Fix (backend only)

1. **Budget**: `CHUNK_SUMMARY_MAX_TOKENS = 2000` (was 500), `TITLE_MAX_TOKENS = 2000`
   (title generation was 500; fixes "Untitled Meeting")
2. **Diagnostic logging**: log status + body on non-200; on empty content log finish_reason and distinguish
   "reasoning budget exhausted"
3. **Early exit + degraded fallback**: if the first chunk fails due to reasoning budget exhaustion, abandon chunking (the rest would only fail the same way and
   each takes tens of seconds) and degrade to "truncate the transcript and generate in a single direct call" (first 8000 + last 3000 characters);
   all chunks failing also degrades; only raise if the fallback also fails
4. **Better splitting**: `_split_chunks` splits on transcript line boundaries (never cutting sentences/utterances in half), with a hard cut as a fallback for
   overly long single lines; >8 chunks logs a warning and truncates (limited by model context)
5. When some chunks succeed and there was no early exit, continue integrating with the successful summaries

## Tests

`backend/tests/test_minutes_long_text.py` (8 cases):

- Chunk/title budget assertions; line-boundary chunks concatenate back to the original, each chunk ≤6000, at most 8 chunks
- Hard cut for very long text without newlines; `_truncate_for_single_call` keeps head and tail + an omission marker
- All chunks fail → single direct-call fallback (truncation marker present, summary-integration path not taken)
- Reasoning budget exhausted → only 1 chunk called, then early exit + single-call fallback
- Some chunks fail → integrate using successful summaries

Regression: pytest 92, ruff, `npm run precommit`.

---

# v1.3.6: Per-Chunk Retry (avoid losing most of a meeting to a single chunk's jitter)

## Background (quality defect found when reviewing after the v1.3.5 release)

v1.3.5's "abandon all chunking as soon as the first chunk exceeds the reasoning budget" was a **wrong, optimistic assumption**. Real API measurements
(`z-ai/glm-5.3-flash`, 33031-character Chinese transcript, 6 chunks) showed per-chunk reasoning tokens of
378 / 910 / 668 / 457 / 75 / 569, with a peak `completion_tokens` of 1047 (52% of 2000) —
huge variation from chunk to chunk. As soon as a single chunk spikes above 2000, v1.3.5 degrades the whole meeting to
the "first 8000 + last 3000 characters" truncated fallback, and a 25-minute meeting loses about 2/3 of its topics.
The minutes "no longer error out", but the content is incomplete, and users can hardly notice.

## Fix (backend only)

1. **Single-chunk retry**: `_call_llm_for_chunk(prompt, max_tokens=...)` supports overriding the budget;
   when a chunk exhausts its budget with `finish_reason=length`, retry **the same chunk** once with
   `CHUNK_SUMMARY_RETRY_MAX_TOKENS = 4000`
2. **No early exit**: a chunk that fails completely is just logged and the next chunk is processed; only when **2 consecutive chunks** fail even with the doubled budget
   (judged as a systemic budget shortfall where retrying is pointless) is chunking abandoned
3. **Integrate on partial success**: as long as ≥1 chunk summary succeeds, use it to integrate the minutes (covering most of the meeting);
   only when 0 chunks succeed is the truncated single-call fallback used; on partial failure, log a warning that coverage may be incomplete
4. Constant comments record the measured evidence, so nobody shrinks the budget again later

## Tests (`backend/tests/test_minutes_long_text.py`, 10 cases total)

- Chunk fails at base budget → succeeds at retry budget → goes through summary integration (`已省略` does not appear)
- 2 consecutive chunks (2 calls each) both fail → 3rd chunk is not attempted, switch to truncated fallback (4 chunk calls total)
- Assertion that the retry budget must be > the base budget
- Existing: all-fail fallback, partial failure still integrates, split boundaries, 8-chunk cap, truncation head/tail

## Real API Verification

Base budget forced to 500 (known to overrun), retry budget 4000, 33031-character transcript:
each chunk first failed at 500 and then succeeded at 4000; all 6 chunks got summaries, the integration path produced valid JSON,
and the truncated fallback was never used (logs in the session record).

Regression: pytest 93, ruff, `npm run precommit`.
