# Agent questions, part 5a: answer endpoint and per-stage conversation

## Split of part 5 (size L; each ships on its own, in this order)
- **5a. API: answer + conversation** (this spec).
- **5b. Metrics: waiting time and interventions.** New migration with the next free migration number (0016 or later), idempotent projection of question turns (asked/answered times, who). Subtract answer waits from task cycle times (`totals`, `cycle_times`, and any other timestamp difference; `session_facts.duration_ms` is CLI run time, so check it and add a test rather than change it). Count each human Q&A turn as an intervention (not `foreman:auto`, not `autopilot`) in dashboard and `version_stats`, add wait p50/p95, keep `benchmark_run IS NULL`, test that rebuild is identical.
- **5c. Inbox and improver feedback.** `GET /api/inbox` (live tasks `awaiting_input` with their questions, plus `awaiting_gate`); improver observe lists questions with answers as feedback (autopilot labelled apart, auto answers marked, benchmarks excluded).

## Goal
A client can answer a task's pending questions over HTTP and read every question/answer turn of each stage.

## Non-goals
Metrics, migrations, projections, Inbox, improver (5b/5c), UI, agent prompts, turning `PAUSE_ENABLED` on.

## Assumptions
- `POST /api/tasks/{id}/answer`, body `{ "session": "<uuid>", "answers": [{ "option"?, "text"? }] }`. `session` is **optional** (the MCP tool `answer_questions` may omit it); callers that saw the questions should send it, so newer questions are never answered by mistake. Without it the pending questions are answered.
- 409 = the named session is not the pending one, **including** when the task no longer waits (someone else answered first), or the append lost a race. 422 = invalid answers (wrong count, unknown option, empty), or no session given while not waiting. 404 = unknown task. This changes `commands::answer` only for callers that pass `asked: Some` (today it returns 422 when not waiting).
- Conversation is folded from the task stream (like event timelines), not from a projection; `TaskState.dialogue` is not enough (reset per stage entry, no timestamps).
- Turns are grouped by stage name, stages ordered by first question, turns by time; reworks and reruns of a stage share its group.
- A question never answered (blocked or cancelled while waiting) is listed with null answer fields.
- Autopilot and `foreman:auto` answers are listed; `answered_by` shows who, and `auto: true` marks `AUTO_ANSWER_USER` only.
- The resume handle is not exposed in the new DTOs (raw `events` stay as they are).

## Design
No new events, tables or migrations.
- `crates/wh-api/src/commands.rs` `answer`: check `asked` against the pending session before the status error (409 rule above).
- `crates/wh-api/src/lib.rs`: route `/tasks/{id}/answer`, handler like `decide_gate` using `user.actor()` (so `UserAnswered.user` and the event actor are the current user); `get_task` fills `conversation` from the `events` it already reads.
- `crates/wh-api/src/dto.rs`:
  - `AnswerBody { session: Option<SessionId>, answers: Vec<wh_core::Answer> }` (next to the other bodies, wherever they live).
  - `TaskStateDto.pending_questions: Option<{ stage, session, questions }>` from `TaskState.pending_questions`.
  - `TaskDetail.conversation: Vec<StageConversationDto { stage, turns }>`; a turn is `{ session, questions, asked_at, answers: Option<Vec<Answer>>, answered_by: Option<String>, answered_at: Option<..>, auto: bool }`.
  - A pure function from `&[RecordedEvent]` builds it: `AgentAsked` opens a turn, the next `UserAnswered` closes the latest open one.
- `web/src/lib/api.ts`: matching types and fields only; no component changes.
- `docs/architecture.md` §4.2 / §5.8: the endpoint, status codes and fields.

## Boundaries
Event shapes, `wh-core` fold, `decide`, projections, `migrations/` and CLI arguments do not change. Auth and Origin checks apply through the existing router layers.

## Plan
1. Endpoint and 409 rule, with oneshot tests in `crates/wh-api/tests/api.rs` (reach `AwaitingInput` by appending `StageEntered` + `AgentAsked` to the store). Check: `cargo test -p wh-api answer`.
2. `pending_questions` and `conversation` DTOs with tests. Check: `cargo test -p wh-api conversation`.
3. TS types and docs. Check: `cd web && npm install && npm run build`; then `cargo test && cargo clippy --all-targets -- -D warnings`.

## Acceptance criteria
- `cargo test -p wh-api answer`: 200 appends `UserAnswered` with the current user as `user` and actor, and the task is no longer `awaiting_input`; 409 for another session and for a second identical request; 422 for wrong answer count and unknown option, appending nothing.
- `cargo test -p wh-api conversation`: two stages, several turns, one unanswered and one auto answer come back grouped and ordered with options, times and answerer; `pending_questions` is set only while waiting.
- `cargo test`, `cargo clippy --all-targets -- -D warnings` and the web build pass.
