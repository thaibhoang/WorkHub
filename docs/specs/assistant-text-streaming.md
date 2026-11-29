# Chat 6a: assistant text streaming (backend)

Size L, delivered as **one task** (reviewer's decision): all steps below land in this run.

## Goal / Non-goals

Goal: the owner of a thread can watch the assistant's text as it is written, over `GET /api/assistant/threads/:id/stream`. The event store stays the source of truth.

Non-goals: `web/`; new events, projections or migrations; thinking or tool-input deltas; streaming for pipeline, scorer or other agents; streaming across processes.

## Assumptions

- `claude --help` of the installed Claude Code lists `--include-partial-messages` (seen in the first spec run). Version and line shape are **unverified**. Expected: `{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}},"parent_tool_use_id":null}`. Implement checks `claude --version` and one cheap real run if permitted; otherwise says plainly that it could not.
- Only top-level `text_delta` with non-empty text counts (non-null `parent_tool_use_id` is ignored). Text is not trimmed.
- With `--no-assistant`, the route checks the owner, then returns an empty stream (200), not 503.
- "Close" ends the HTTP body. A browser `EventSource` would reconnect, so the future UI must open it only while a turn runs and close it on end (note for 6b).

## Design

**Runner** (`wh-runner`)
- `runtime.rs`: `AgentRequest.partial_messages: bool`, `Signal::TextDelta { index: u64, text: String }`.
- `claude_code.rs`: add `--include-partial-messages` when set; `StreamParser::feed` handles `stream_event`; the stdout loop leaves those lines out of the transcript (decided on the parsed `type`).
- `runner.rs` `signal()` ignores `TextDelta`, as does the match in `wh-cli/src/main.rs` (~1790). Every other `AgentRequest` literal gets `partial_messages: false` (runner, autopilot, improver, orchestrator, scorer, `wh-cli/src/sandbox.rs`, tests).

**Hub** (new `wh-assistant/src/live.rs`)
- `Hub` (`Clone + Default`): `std::sync::Mutex` map keyed by **(ThreadId, turn)**, turn = `ThreadState.running`. An entry holds a `broadcast::Sender<Live>` (capacity 256) and the text per block index since the last reset. `Live` is `Delta { index, text }` or `Reset`.
- `delta` / `reset` update the text and send **under the same lock**. `subscribe` returns (snapshot, receiver) under that lock and creates the entry if missing; `resubscribe` never creates; `close` removes the entry (receivers drain what is buffered, then see `Closed`).
- One channel for both kinds, so order is preserved. Nothing is held across `await`.

**Service** (`wh-assistant/src/lib.rs`)
- `AssistantService::with_hub(hub)` (`new` makes a private one). `run_once` sets `partial_messages: true` and publishes each `TextDelta`.
- The forward loop is sequential. After handling an `assistant` message that has a text block, it appends the events as today, **then** sends `reset` (also if the append failed, or the text was blank and recorded nothing). The fallback summary reply gets the same.
- `SessionLost` replay: `reset` before the second run; the channel stays.
- Lifecycle: `turn()` opens the entry and holds a drop guard that closes it (completed, failed, `Err`, panic, abort). Also close **after** the final event is appended in `on_stop_requested` (`TurnStopped`) and in the spawned error path (`TurnFailed`), because a client may recreate the entry between the guard's drop and that append.

**Route** (`wh-api`: `assistant.rs::stream`, route in `lib.rs`, new `AppState.assistant_hub: Hub`)
1. `cmd::load` for the owner (others and unknown ids: 404).
2. No assistant, or `running == None`: empty SSE, closed at once.
3. `subscribe(id, v)`, **then** load again. If `running != Some(v)`, `close(id, v)` and return the empty stream.
- A client connecting after `TurnStarted` but before the service picks it up creates the entry itself, so it is not treated as idle; the service reuses it. The re-read means a turn that ended meanwhile cannot leave a hanging stream or a leaked entry.
- SSE: `event: delta`, data `{"index":0,"text":"…"}`; `event: reset`, data `{}`; keep-alive as on `/events/stream`. No `id:`.
- **Late subscriber**: first gets one `delta` per block holding all its text since the last reset, then live ones.
- **Lagged receiver**: never skips silently. Send `reset`, `resubscribe`, replay the new snapshot, continue; if the entry is gone, end after the `reset`.
- **Client rules**: clear partial text on connect, `reset` and end of stream; append `delta.text` to its `index`; show blocks in index order.
- **Block index** is Claude's content block index within one API message: it may not start at 0 or be contiguous, and repeats in later messages. The `reset` between recorded replies keeps them apart. It is not unique within a turn.

**Wiring** (`wh-cli/src/main.rs`): `wh serve` makes one `Hub` and clones it into `AppState` and `run_assistant`. With `--no-assistant` the hub is never fed and the route does not subscribe. `wh mcp` and test `AppState`s (`wh-api/tests/api.rs`, `wh-mcp/tests/mcp.rs`) use `Hub::default()`.

**Docs**: `docs/architecture.md` §5.10: flag, hub, route, event names, the rules above, deltas never stored.

## Boundaries

Event shapes, migrations, `web/` unchanged. With `partial_messages: false`, args, signals and transcript are as today. Leave unrelated changes on the branch alone.

## Plan

1. Types, flag, parser, transcript filter. Tests named `partial`: flag only when set; text delta gives the signal; thinking, `input_json_delta`, `message_start`, subagent and empty give none; a fake `claude` script shows the transcript has no `stream_event`. Check: `cargo test -p wh-runner partial`.
2. Hub and service. Tests named `hub`: order of delta/reset; snapshot for a late subscriber; entry removed after completed, failed, stopped (abort, `Dispatch::Spawn`) and after the `SessionLost` replay (with a `reset` between runs); closing turn N leaves N+1; events recorded as before. Check: `cargo test -p wh-assistant`.
3. Route and wiring. Add `wh-runner` to `wh-api` dev-deps if missing. Tests named `assistant_stream`, tower `oneshot` + gated fake runtime: owner; non-owner 404; idle and no-assistant end at once; connect **before** the service runs, then receive `delta`, `delta`, `reset` in order and the end; lag gives `reset` + snapshot. Check: `cargo test -p wh-api assistant_stream`.
4. Docs §5.10.

## Acceptance criteria

- `cargo test -p wh-runner partial`, `cargo test -p wh-assistant hub`, `cargo test -p wh-api assistant_stream` pass (each runs more than 0 tests).
- `cargo test` passes (Postgres up).
- `cargo clippy --all-targets -- -D warnings` is clean.
- `docs/architecture.md` §5.10 describes the stream.
- The implement summary states whether the real `stream_event` shape was verified.
