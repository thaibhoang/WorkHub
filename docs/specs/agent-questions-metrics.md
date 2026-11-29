# Agent questions, part 5b: waiting time and interventions

Size M (logic in four files; the rest is wiring). Scope: "Split of part 5" in `agent-questions-api-answer.md`. 5a (PR #25) is on this branch.

## Goal
Answer waits no longer count in task durations; each human Q&A turn counts as an intervention; dashboard and versions show the count and wait p50/p95.

## Non-goals
Inbox, improver observe/prompt (5c), chat UI (6), turning `PAUSE_ENABLED` on, merging gates/reviews into one "interventions" total.

## Assumptions
1. Human = `answered_by` is neither `AUTO_ANSWER_USER` nor `AUTOPILOT_REVIEWER`. UI, CLI, MCP and assistant answers all count, also on autopilot tasks. One turn = one intervention, however many questions it has.
2. **All answered** turns (autopilot and auto too) are subtracted from durations; wait p50/p95 and the count cover **human** turns only.
3. A turn never answered (blocked/cancelled while waiting) is stored but subtracts nothing and counts nowhere.
4. Waits are clipped to each interval (a question during PR rework does not shorten kickoff → PR).
5. Dashboard window = turns *answered* in the last `days` days. In `version_stats` a turn belongs to the `factory_version` of its `AgentAsked`; versions with no finished session still have no row.
6. The Runs list "Duration" column is a timestamp difference too: it excludes waits and stops while `awaiting_input`.
7. Session `duration_ms` is per CLI process (a resume is its own session): unchanged, test only. Session bars in `Timeline.tsx` and benchmark case durations (auto answers, ~0 wait) are unchanged.

## Design
No new events or commands.
- `migrations/0017_question_turns.sql` (0016 is taken): table `question_turns(task_id, asked_seq, stage, session_id, factory_version NULL, asked_at, answered_seq NULL, answered_at NULL, answered_by NULL)`, primary key `(task_id, asked_seq)`; SQL function `wh_answer_wait(task, from, to) returns interval` = summed overlap of the task's answered turns with `[from, to]` (zero if none).
- `crates/wh-metrics/src/questions.rs`: `QuestionsProjection` (name `question_turns`), registered in `catch_up_all`, `rebuild_all` (`lib.rs`) and `run_projections` (`wh-cli/src/main.rs`). Being a new consumer, it backfills from seq 0.
  - `AgentAsked`: insert, `ON CONFLICT DO NOTHING`.
  - `UserAnswered`: update only the task's **latest** turn with `asked_seq < seq`, and only if unanswered. Redelivery must never close an older, abandoned turn.
- `queries.rs`:
  - `totals`: cycle p50/p90 subtract `wh_answer_wait(task_id, created_at, completed_at)`; add `human_answers: i64`, `answer_wait_p50_ms`, `answer_wait_p95_ms: Option<f64>` (turns joined to `tasks_view` with `benchmark_run IS NULL`).
  - `cycle_times`: all four interval pairs subtract the wait for their own bounds.
  - `TaskSummary`: add `answer_wait_ms: i64` and `waiting_since: Option<DateTime<Utc>>` (latest unanswered turn, only when status is `awaiting_input`).
- `proposals.rs` `version_stats`: add `human_answers`, `answer_wait_p50_ms`, `answer_wait_p95_ms`, filtered to live tasks and the optional factory.
- Display: `web/src/lib/api.ts` types; one "Human answers" tile with wait p50/p95 in `Dashboard.tsx`; an "Answers" column in `Improvement.tsx` and `wh versions`; `Runs.tsx` duration = `(waiting_since ?? end) - created_at - answer_wait_ms`.
- Docs: `docs/architecture.md` (metrics section and the §5 questions notes); in `CLAUDE.md`, the projection count (6 → 7; pool of 24 still suffices).

## Boundaries
No change to event shapes, `wh-core`, foreman, runner, applied migrations, existing projections' writes, or `wh-improver` (it gets the new `VersionStats` fields but does not render them).

## Plan
1. Migration, projection, registration; tests in `crates/wh-metrics/tests/questions_projection.rs`. Check: `cargo test -p wh-metrics questions`.
2. Wait subtraction and `TaskSummary` fields; tests with explicit `occurred_at` values. Check: `cargo test -p wh-metrics wait`.
3. Intervention count and p50/p95 in `totals` and `version_stats`; session duration test. Check: `cargo test -p wh-metrics interven && cargo test -p wh-metrics session_duration`.
4. Web, CLI, docs. Check: `cargo build && cargo run --bin wh -- db migrate`; `cd web && npm install && npm run build`; `cargo test && cargo clippy --all-targets -- -D warnings`.

## Acceptance criteria
- `cargo test -p wh-metrics questions`: ask/answer rows hold asked time, answered time and answerer; redelivering all events changes nothing (including an unanswered turn followed by an answered one); `rebuild` yields identical rows.
- `cargo test -p wh-metrics wait`: `totals` cycle p50/p90, each `cycle_times` pair and `answer_wait_ms` exclude known waits, with clipping at `shipped_at`; unanswered turns subtract nothing; `waiting_since` is set only while waiting.
- `cargo test -p wh-metrics interven`: human turns count and give the expected p50/p95; `foreman:auto`, `autopilot`, unanswered and benchmark turns do not, in both `totals` and `version_stats` (including the factory filter).
- `cargo test -p wh-metrics session_duration`: a paused and resumed pair keeps each event's `duration_ms`, regardless of the gap between them.
- `cargo test`, `cargo clippy --all-targets -- -D warnings` and the web build pass; `wh projections rebuild` succeeds.
