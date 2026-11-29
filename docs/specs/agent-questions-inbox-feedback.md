# Agent questions, part 5c: Inbox endpoint and improver feedback

Size M (logic in `dto.rs`, `lib.rs`, `observe.rs`; plus tests, TS types, docs). Scope: "Split of part 5" in `agent-questions-api-answer.md`. 5a (#25) and 5b (`0017_question_turns.sql`, `QuestionsProjection`) are on this branch.

## Goal
One call returns what waits for a human answer or gate decision, with the questions; the improver sees what agents asked and what was answered.

## Non-goals
Any web page or component (`Inbox.tsx`, "Needs input", stage chat: part 6), agent prompts, turning `PAUSE_ENABLED` on, new CLI/MCP commands, improver triggers.

## Assumptions
1. `GET /api/inbox` returns `{ questions, gates }`: `awaiting_input` and `awaiting_gate` live tasks, as the 5a split says. Proposals and blocked tasks stay on their existing endpoints.
2. Autopilot tasks are included (their `autopilot` flag tells them apart), so a failed autopilot decision stays visible.
3. Both lists are oldest-waiting first (`waiting_since` for questions, `updated_at` for gates), at most 200 each; no query parameters.
4. A task the projection shows as `awaiting_input` but whose stream no longer waits is left out.
5. Q&A turns get their own observation field and prompt section, so they do not crowd rejections out of the 20 `feedback` rows. At most 12 turns: human ones first, then autopilot/auto, newest first within each.
6. Only answered turns are listed (an abandoned one already shows as "task blocked"). The window is by answer time, across factory versions, like `feedback`.
7. Labels: `autopilot` (`AUTOPILOT_REVIEWER`) = "autopilot answered"; `AUTO_ANSWER_USER` = "auto-answered (no human)"; anyone else = "human answered". User names are not put in the prompt.

## Design
No new events, commands, projections or migrations.
- `crates/wh-api/src/dto.rs`: `InboxDto { questions: Vec<InboxQuestionDto>, gates: Vec<TaskSummary> }`, `InboxQuestionDto { task: TaskSummary, pending: PendingQuestionsDto }`. Move the "pending questions only while `AwaitingInput`" mapping into one helper that `TaskStateDto` also uses.
- `crates/wh-api/src/lib.rs`: route `/inbox`. Rows from `queries::tasks(pool, Some(status), 200)` (already excludes benchmarks); questions from `commands::load_task` per waiting task (`question_turns` does not store question text). Asked time is `task.waiting_since`. Auth applies via the router layers.
- `crates/wh-improver/src/observe.rs`: `QaTurn { stage, session, task_title, questions: Vec<wh_core::Question>, answers: Vec<wh_core::Answer>, answered_by, at }`, `Observation.qa`. `gather` selects `UserAnswered` events joined to the latest earlier `AgentAsked` of the same stream (by `global_seq`) and to `tasks_view` with `factory = $1 AND benchmark_run IS NULL`. `render` adds "## Questions agents asked and the answers" (omitted when empty): a one-line hint that each human answer stopped the pipeline, then per turn the label, stage, task, session and each question with its chosen option and/or text, cut with `one_line(.., MAX_TEXT)`.
- `web/src/lib/api.ts`: `Inbox`, `InboxQuestion` types and `api.inbox()`; no component uses them yet.
- `docs/architecture.md`: §5.8 (endpoint and shape), §5.6 (Q&A in the observation).

## Boundaries
Event shapes, `wh-core`, foreman, runner, migrations, projections, the existing `feedback` query, `/api/tasks*` response shapes and web components do not change.

## Plan
1. Inbox DTOs, route and tests in `crates/wh-api/tests/api.rs` (reach waiting states by appending `StageEntered` + `AgentAsked`, then `catch_up_all`). Check: `cargo test -p wh-api inbox`.
2. `QaTurn`, query and rendering; a database test in `crates/wh-improver/tests/improver.rs` (via `observe()`/`render`) and a pure render assertion in `observe.rs`. Check: `cargo test -p wh-improver qa`.
3. TS types and docs. Check: `cd web && npm install && npm run build`; then `cargo test && cargo clippy --all-targets -- -D warnings`.

## Acceptance criteria
- `cargo test -p wh-api inbox`: with nothing waiting, both lists are empty. With waiting tasks, each question entry has the task, asking session, stage, questions with options and `waiting_since`, oldest first; a gated task is in `gates`; benchmark and answered tasks are absent.
- `cargo test -p wh-improver qa`: human, autopilot and `foreman:auto` turns appear with their labels, question text and answers, each paired with its own `AgentAsked` (two turns on one task), human first; unanswered, benchmark and other-factory turns are absent; no section when there are none.
- `cargo test`, `cargo clippy --all-targets -- -D warnings` and the web build pass.
