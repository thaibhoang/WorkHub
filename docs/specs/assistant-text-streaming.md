# Chat 6a: assistant text streaming (backend)

## Split (size L)

1. **Runner emits text deltas** (this spec): optional `--include-partial-messages` and `Signal::TextDelta`.
2. **Delta hub + SSE route** (follow-up task, not specced here): `wh-assistant` turns the option on and keeps a per-thread in-memory `tokio::sync::broadcast`; owner-only `GET /api/assistant/threads/:id/stream` sends `delta` / `reset`; `docs/architecture.md` §5.10.

Notes so task 2 does not lose them:
- Keep the text so far, so a late subscriber gets a snapshot (also after `Lagged`, preceded by `reset`).
- Route order: check owner, subscribe, then re-read `ThreadState.running`, so a turn ending in between cannot leave the stream open. Close at once if idle or no assistant runs.
- `reset` after each `AssistantReplied` append; remove the channel after the turn's final event, including stop and error.

## Goal / Non-goals

Goal: a caller of `AgentRuntime` can ask for partial text and receive it as signals while the session runs.

Non-goals: broadcast, API, UI, `docs/architecture.md` (all later); any new event; thinking or tool-input deltas; turning the option on anywhere.

## Assumptions

- The option is a field `AgentRequest.partial_messages: bool`. There is no `Default`, so every constructor gets `partial_messages: false`.
- The flag is listed by the installed `claude --help` ("only works with --print and --output-format=stream-json"). The version number was not read and no live run was made, so the line shape below comes from the documented API stream format. The implementer checks it with one cheap real run if permitted, and says so if not.
- Expected line: `{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}},"parent_tool_use_id":null}`.
- Only `text_delta` counts. Lines with a non-null `parent_tool_use_id` (subagents) and empty text are ignored.
- `index` is the content block index and restarts at 0 in each message. Text is passed on untrimmed.
- `stream_event` lines are **not** written to the transcript: the full messages are already there, and partials would bloat it.
- Deltas are never recorded as session events.

## Design

- `crates/wh-runner/src/runtime.rs`: add `AgentRequest.partial_messages` and `Signal::TextDelta { index: u64, text: String }`.
- `crates/wh-runner/src/claude_code.rs`: the args builder adds `--include-partial-messages` when set; `StreamParser::feed` handles `stream_event`; the stdout loop skips those lines when writing the transcript (decided on the parsed `type`, not on a string prefix).
- `crates/wh-runner/src/runner.rs`: `signal()` returns early for `TextDelta`, like `Message`.
- Exhaustive matches: `crates/wh-cli/src/main.rs` (~line 1790) and `crates/wh-assistant/src/lib.rs` `run_once` ignore `TextDelta`.
- `partial_messages: false` in the `AgentRequest` literals of wh-runner (`runner.rs`, tests in `claude_code.rs`), wh-assistant, wh-autopilot, wh-improver, wh-orchestrator, wh-scorer and `wh-cli/src/sandbox.rs`.
- No events, commands, projections or migrations.

## Boundaries

Event shapes, migrations and `web/` stay untouched. With `partial_messages: false`, the args, signals and transcript are exactly as today.

## Plan

1. Types, constructors and match arms. Check: `cargo build --all-targets`.
2. Flag and parser with unit tests (names contain `partial`): flag present only when set; text delta gives the signal; thinking, `input_json_delta`, `message_start`, subagent and empty deltas give none; the outcome is unchanged. Check: `cargo test -p wh-runner partial`.
3. Transcript filter, with a test running `ClaudeCode` on a fake `claude` shell script. Check: same filter.

## Acceptance criteria

- `cargo test -p wh-runner partial` passes and covers steps 2 and 3.
- `cargo test -p wh-runner -p wh-assistant` passes (existing behaviour unchanged).
- `cargo clippy --all-targets -- -D warnings` is clean.
