WorkHub is a Rust workspace (`crates/wh-*`) plus a React UI in `web/`. CI runs clippy,
`cargo test` and the web build on every pull request, so every subtask must leave all of
them green on its own.

- One subtask per layer of a change when it is big: event/domain types and migrations
  (`crates/wh-core`, `migrations/`) first, then the component that uses them, then the API
  and CLI, then the UI. A subtask that changes an API response also updates
  `web/src/lib/api.ts` in the same pull request.
- Run subtasks in parallel only when they touch different crates or files; two subtasks
  editing the same file conflict and cost a rework loop each.
- Each subtask also updates `docs/architecture.md` / `CLAUDE.md` when it changes what they
  describe.
- Keep each subtask small enough for the implement stage (about 45 minutes and $2.50).
