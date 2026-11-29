# Agent questions, part 4c: restart a stage whose paused session is lost

Size: M (core logic in 3 files; the rest are one-line follow-ups and tests). Precondition met: 4a/4b are on main (`Foreman::resume_stage` appends `StageResumed`).

## Goal
On `Resumed::Lost` the foreman restarts the stage once in a new session whose prompt holds the stage's questions and answers, after discarding the old worktree and sandbox home. A second loss blocks the task.

## Non-goals
Enabling `PAUSE_ENABLED`, real CLI verification, API/UI features, migrations, recovering uncommitted work, restarting after other resume failures.

## Assumptions
1. "Once" is **per stage run**, not per answer (this replaces the §5.3 note): if the restarted stage asks again and that resume is lost too, block.
2. Only `Resumed::Lost` restarts. A missing resume handle, `Err` from `resume`, a task database error or an ordinary failed turn behave as today.
3. The old worktree/home are discarded on **every** `Lost`, including the one that blocks. Uncommitted work is lost.
4. The restart is a normal `Runner::run`: normal `max_retries` (retries get the same prompt), full budget. It does not count as `rework_loops` / `pr_rework_loops`, and no loop limit is checked.
5. `question_rounds` and `dialogue` carry over, so `max_questions` still bounds the whole stage.
6. The restart prompt reuses the stage's original feedback, and merges the base again if `state.conflict` is set and the factory has `github:`.
7. A foreman crash during the restart is covered by `recover_interrupted` (head `StageResumed` or `StageEntered` → blocked). A human resume then starts from scratch without the dialogue, as today.

## Design
- `wh-core/src/task.rs`:
  - `StageEntered` gets `#[serde(default)] continuation: bool`.
  - `TaskState` gets `stage_feedback: Option<String>` (feedback of the latest `StageEntered`) and `continued: bool` (its `continuation`).
  - A continuation `StageEntered` keeps `question_rounds` and `dialogue`, increments no rework counter, and still clears `paused`.
- `wh-runner/src/runner.rs`: `RunSpec.continuation`, written on `StageEntered`. All other `RunSpec` builders pass `false`.
- `wh-foreman/src/prompt.rs`: `build_prompt` takes `dialogue: &[Exchange]`. When non-empty it adds a section before "Rules": the previous session was lost with its uncommitted changes, these questions are already answered (`format_answers` per exchange), do not ask them again. Normal runs pass `&[]` (a blocked and resumed task still holds an old dialogue in state).
- `wh-foreman/src/lib.rs`, `resume_stage`:
  - Before dispatch, build the restart `RunSpec` too: `run_spec` with `state.stage_feedback`, the dialogue, `continuation: true`, `merge` (assumption 6), and `pause_on_question` as for the resume.
  - On `Resumed::Lost`: `runner.discard(repo, home_session)` (a failure only warns). If `state.continued`, block with `cannot resume the paused conversation: lost again after the stage was already restarted: <reason>`.
  - Otherwise reload the state; only while it is `Running{stage}`, set `task_expected_version` and call `runner.run`. A version conflict reloads and retries (an unrelated event such as `TaskMoved` must not leave the task `Running`); a cancelled or blocked task stops.
  - The result goes through `record_pause` / the same logging as `run_stage`. The task database env is applied to the restart spec. An `Err` blocks the task while it is still running the stage.
- `wh-metrics/src/tasks.rs`: a continuation adds 0 to `rework_loops` (`pr_rework_loops` is already unaffected, since the task is `running` with a current stage). No new column.
- `wh-cli/src/main.rs` timeline and `web/src/pages/RunDetail.tsx`: label it "(restarted: paused session lost)"; no `(rework)` label.
- `docs/architecture.md` §5.3: replace "Ghi chú cho phần 4c" and the `Resumed::Lost → TaskBlocked` bullet with the implemented behaviour (keep the `summary` truncation note). Update the matching `CLAUDE.md` sentence ("A resume that is lost or fails blocks the task").

## Boundaries
No migrations. Old `StageEntered` events decode with `continuation = false`. `decide`, `Runner::resume` and `Resumed` keep their behaviour. Never run the real `claude`.

## Plan
1. Event and fold, plus mechanical constructor updates (`RunSpec`, `StageEntered`), metrics, CLI and web labels. Check: `cargo test -p wh-core`, `cargo test -p wh-metrics`, `cd web && npm run build`.
2. Prompt section. Check: `cargo test -p wh-foreman --lib`.
3. Foreman fallback and tests in `wh-foreman/tests/questions.rs`. Replace `lost_blocks`; give the fake a "resume returns `SessionLost`" switch and `Env` an optional docker `sandbox:` (`docker::prepare` does not call docker). Check: `cargo test -p wh-foreman --test questions`.
4. Docs. Check: `cargo clippy --all-targets -- -D warnings && cargo test`.

## Acceptance criteria
- `cargo test -p wh-core continuation`: the fold keeps dialogue and `question_rounds`, counts no rework (also with a conflict set), records `continued`/`stage_feedback`; an event without the field decodes as `false`.
- `cargo test -p wh-foreman --test questions lost_`:
  - `lost_worktree_restarts`, `lost_sandbox_home_restarts`, `lost_conversation_restarts`: task ends `Done`; the second implement turn is not a resume and its prompt has the question and answer; exactly one continuation `StageEntered`; the old worktree and home are gone.
  - `lost_twice_blocks`: ask, lose, ask again, lose → `Blocked` with "lost again", no third implement session; after `TaskResumed` the task finishes and that prompt has no dialogue section.
- `cargo test -p wh-foreman --lib prompt` (or the new unit test's name): the section appears only for a non-empty dialogue and precedes "Rules".
- `cargo test` and `cargo clippy --all-targets -- -D warnings` pass.
