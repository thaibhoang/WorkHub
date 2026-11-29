# Agent questions, part 7: fix resumed cost, then turn pause on

Size: M. No split.

## Goal
A pipeline stage that asks pauses, and the answer continues it in the same Claude session, with each session's cost counted once.

## Verified with the real CLI (2026-11-29, Claude Code 2.1.332, haiku, `-p --output-format stream-json --verbose`, session saved)
1. First turn: `num_turns = 3`, `total_cost_usd = 0.00114904`.
2. `--resume <id>`: `num_turns = 1`, `total_cost_usd = 0.00122777` = 0.00114904 + ≈0.0000787 (this turn, from `usage`). So `total_cost_usd` and `modelUsage` (including `costUSD` and tokens) are **cumulative**; `num_turns` and `result.usage` are **per run**.
3. The session id is unchanged after resume (`init` and `result`).
4. `--resume 00000000-0000-0000-0000-000000000000`: exit 1, `subtype: error_during_execution`, `is_error: true`, `total_cost_usd: 0`, `errors: ["No conversation found with session ID: 00000000-…"]`. Matches current `session_lost` detection.
5. `--max-budget-usd` on resume appears to be **per run**: budget 0.0013 with 0.001313 already accumulated still succeeded (total 0.00165).

## Non-goals
Teaching `factory/agents/*.md` when/how to ask; UI/API/CLI changes; migrations; the same double count in `wh-assistant` (follow-up task); the raw cumulative cost shown from transcripts (`wh-mcp/src/view.rs`, scorer's condensed transcript).

## Assumptions
1. Only the three listed items. Agent prompts are not changed, so agents rarely emit `QUESTION:` until a follow-up teaches them (the old "6b" included that and a manual end-to-end try).
2. Benchmarks get pause too (`for_benchmark` uses the same constant); they are auto-answered as already built.
3. Handles written without the new field decode as 0. Pause was never on in production, so no backfill.
4. A resumed turn reporting less than the prior total (timeout, lost session: 0) records cost 0; its real spend is unknown and goes uncounted. The carried total never decreases.
5. `with_pause` stays (public, useful for turning it off in tests); only its doc comment changes.

## Design
- `wh_core::task::ResumeHandle` and `wh_runner::Paused` gain `cost_total_usd: f64` (the conversation's cumulative cost after the asking turn); `#[serde(default)]` on both. `f64` means dropping `Eq` from `ResumeHandle`, `Pause` and `Paused` (keep `PartialEq`).
- `crates/wh-runner/src/runner.rs`: `Turn` gets the prior total (`attempt` → 0, `resume` → `paused.cost_total_usd`). In `turn`, right after the runtime returns: `raw = outcome.cost_usd`; `outcome.cost_usd = max(raw - prior, 0)`, before anything records or reports it; a new `Paused` carries `max(raw, prior)`. Put the arithmetic in a small pure function with unit tests. Document on `Outcome.cost_usd` that a runtime reports the conversation total.
- `num_turns`, tokens and `StreamParser` are unchanged. A restart after a lost session is a fresh `Runner::run`, so nothing is subtracted.
- `crates/wh-foreman/src/lib.rs`: copy the field `Paused` → `ResumeHandle` (`record_pause`) and back (`resume_stage`); `PAUSE_ENABLED = true` with updated doc comments.
- Events, commands, projections: no new ones; `session_facts.cost_usd` becomes correct by itself.

## Boundaries
No migrations; no other event shape changes; `wh run` keeps `pause_on_question: false`; never run real `claude` in tests.

## Plan
1. **Cost delta.** Types, runner, foreman mapping; add the field to `ResumeHandle` literals (`wh-core/src/task.rs` test, `wh-foreman/tests/{pipeline,cleanup}.rs`). Make the fakes in `wh-runner/tests/pause.rs` and `wh-foreman/tests/questions.rs` report cumulative totals on resumed turns (today they report a constant, which would now yield 0), and a fresh total in a new session. Tests: pure function (normal, clamp, zero prior); runner: ask → ask → finish records per-turn deltas and carries the total; `ResumeHandle` without the field decodes to 0; foreman: after two resume rounds, the sum of `session_facts.cost_usd` for the stage equals the last cumulative total plus the other sessions (run the sessions projection; add `wh-metrics` to dev-dependencies if missing).
   Check: `cargo test -p wh-core && cargo test -p wh-runner && cargo test -p wh-foreman`.
2. **Enable.** `PAUSE_ENABLED = true`; replace `pause_is_off_by_default` (`questions.rs`) with a test that a default `Foreman` pauses (`AwaitingInput`). Fix any other test that assumed off.
   Check: `cargo test`.
3. **Docs.** `docs/architecture.md`: replace the "Chưa kiểm chứng với CLI thật" bullet in §5.3 with the results above and the delta rule; remove "đang tắt"/"chưa bật" in the "Agent hỏi người dùng" paragraph (still left: prompts, manual end-to-end), the "Autopilot" paragraph, the "Khối câu hỏi" and "Vòng hỏi → trả lời" bullets. `CLAUDE.md`: the "Agent questions (**off**: …)" sentence in `wh-foreman` (on by default; cost of a resumed turn is a delta), and "pause is still off" in the `web/` bullet.
   Check: `rg -n "PAUSE_ENABLED = false|đang tắt|chưa bật|pause is still off|\*\*off\*\*" docs/architecture.md CLAUDE.md` finds nothing about pause.

## Acceptance criteria
- Resumed turns record `total − prior`, never negative: `cargo test -p wh-runner cost`.
- Old resume handles decode: `cargo test -p wh-core resume`.
- Stage cost in `session_facts` equals the real cost across resumes: `cargo test -p wh-foreman --test questions cost`.
- A default foreman pauses on a question: `cargo test -p wh-foreman --test questions pause`.
- Everything passes: `cargo test`, `cargo clippy --all-targets -- -D warnings`.
- Docs record the verification: `rg -n "0.00122777" docs/architecture.md`.

Test names must contain the filter words above (`cost`, `resume`, `pause`).
