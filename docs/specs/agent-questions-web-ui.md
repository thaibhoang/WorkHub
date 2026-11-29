# Agent questions, part 6a: web UI (size M)

## Split of part 6 (L)
1. **6a, web UI** (this spec): answer card, per-stage chat, "Needs input" views. Pause stays **off**.
2. **6b, turn it on** (S–M): verify the real CLI (`docs/architecture.md` §5.3), set `PAUSE_ENABLED = true`, teach `factory/agents/{spec,implementation}.md` when and how to ask, describe the whole flow in architecture.md and CLAUDE.md, try it end to end (ask, answer in the UI, same session continues).
   - **Needs a human first:** the three `claude` calls in §5.3 (agents may not run `claude`). Put their output in the 6b task body.
   - Prompts ship with the switch: with pause off a `QUESTION:` block is ignored and the stage completes unanswered.
   - Prompt rules: ask only when the doubt really changes the result and the repo cannot settle it; end the final message with `QUESTION: {"text": ..., "options": [...]}` lines (at most 3 rounds, the `max_questions` default); past the limit decide and record assumptions. `code-review.md` unchanged (a question would override `VERDICT`).

## Goal
A task in `awaiting_input` can be found and answered in the web UI, and each stage's questions and answers can be read there.

## Non-goals
Rust changes, prompts, enabling pause, new API fields, a web test framework.

## Assumptions
- Parts 1–5 are on this branch (`commands::answer`, `POST /tasks/{id}/answer`, `GET /inbox`, `TaskDetail.conversation`, foreman appends `AgentAsked`).
- Option buttons select (click again to unselect); one "Send answers" button submits all questions together.
- The chat goes in the "Stage outputs" tab, not the Timeline.
- UI text is English. The `awaiting_input` badge label changes from "Needs answer" to "Awaiting input"; the filter is "Needs input".
- Without a running pause the UI cannot be tried with real agents; the end-to-end manual check belongs to 6b.

## Design (no events, commands, projections or migrations)
- `web/src/lib/api.ts`: add `answer(id, answers, session)` → `POST /tasks/{id}/answer` with `AnswerBody`. Check the existing `Question`, `Answer`, `Inbox`, `StageConversation` types against `crates/wh-api/src/dto.rs`.
- New `web/src/components/questions.tsx`:
  - answer form: per question, its text, option buttons, a textarea. Same rules as `wh_core::check_answers`: every question answered; with several questions, option **or** text (choosing one clears the other); with one, both allowed; blank text = none.
  - conversation view: grouped by stage, each turn showing questions, answers (option and text), who answered (`auto` → "answered automatically") and when; an unanswered turn says so.
- `web/src/pages/RunDetail.tsx`:
  - `ActionPanel`: when `awaiting_input` and `pending_questions`, a warn card for that stage with the form (keyed by `pending_questions.session`, so new questions reset the draft). Use `useCommand`; send the session; disable while pending or while `sentAt === state.version`, as the gate does.
  - Autopilot task: `AutopilotNote what="questions"`, matching the run on the last `AgentAsked.stream_version`.
  - `StageOutputs`: conversation section (`detail.conversation ?? []`); no "No stage has finished yet" change.
  - `PipelineStrip`: current stage is warn-toned for `awaiting_input` too. `describe`/`EVENT_TONE`: cases for `AgentAsked`, `UserAnswered`, `StageResumed`.
- `web/src/components/status.tsx`: label.
- `web/src/pages/Runs.tsx`: filter `{ id: 'awaiting_input', label: 'Needs input' }`.
- `web/src/pages/Inbox.tsx`: query `['inbox']` → `api.inbox()`; first section "Needs input (n)": task link, stage, first question (+ how many more), waiting since. Gates may keep their current source. Count questions in the empty-state check, and handle the query's loading and error.
- `web/src/lib/live.tsx`: add `inbox` to the invalidated keys, making sure task events trigger it. `web/src/App.tsx`: the sidebar count includes `awaiting_input`.
- `docs/architecture.md` (the "Agent hỏi người dùng" paragraph and the part list) and the `web/` bullet in `CLAUDE.md`: UI done, 6b remaining.

## Boundaries
No changes under `crates/`, `migrations/`, `factory/`. No new npm dependencies.

## Plan
Check for every slice: `npm --prefix web run build` (after `npm --prefix web ci` once).
1. `api.answer`, answer form, `ActionPanel` card, autopilot note, strip tone.
2. Conversation view in `StageOutputs`, event log lines.
3. Badge label, Runs filter, Inbox section, live invalidation, sidebar count.
4. Docs.

## Acceptance criteria
- `npm --prefix web run build` is clean.
- `cargo test` and `cargo clippy --all-targets -- -D warnings` pass; `cargo run --bin wh -- factory` is valid.
- `git diff --stat main...HEAD -- crates migrations factory` is empty.
- Review of the diff: answer request carries `session`; buttons disabled while sending and at the sent version; form follows the option/text rules above.
- By eye (reviewer, `wh serve`): "Needs input" filter and Inbox render with no waiting tasks.
