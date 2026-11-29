# WorkHub — Thiết kế kiến trúc (đề xuất v0.1)

> WorkHub là một **agent factory**: nơi các agent Claude phối hợp đi hết vòng đời một task (triage → spec → implement → review → verify → ship), mọi bước đều phát sinh **event**. Từ dòng event đó, WorkHub đo lường (chi phí, thời gian, tỉ lệ fail, số lần làm lại, số lần người phải can thiệp) và **feed ngược lại cho một agent cải tiến** để đề xuất thay đổi quy trình.
>
> Ngôn ngữ: **Rust**. Phong cách: **event-driven, event sourcing + CQRS**.

---

## 1. Nguyên tắc thiết kế

1. **Event là nguồn sự thật duy nhất.** Mọi thay đổi trạng thái (task, run, gate, đề xuất) được ghi thành event bất biến vào event store. Bảng đọc (dashboard, danh sách run) chỉ là *projection* có thể xoá và dựng lại.
2. **Đo lường là sản phẩm phụ miễn phí.** Vì mọi bước đã là event, metrics không cần instrument riêng — chỉ cần thêm projection.
3. **Factory-as-code.** Quy trình (stage, gate, agent, prompt/skill, model, budget) nằm trong file version-controlled. Mỗi run ghi lại `factory_version` → so sánh được trước/sau một thay đổi quy trình.
4. **Human-in-the-loop ở các gate.** Spec, code, product đều có điểm duyệt; agent cải tiến *chỉ đề xuất*, con người duyệt.
5. **Agent runtime là plugin.** Lõi không phụ thuộc Claude Code; Claude Code headless là adapter đầu tiên.

---

## 2. Bức tranh tổng thể

```mermaid
flowchart LR
  subgraph Access
    UI[Web UI] --- API
    GH[GitHub webhooks] --> API
    CLI[wh CLI] --> API
  end
  API[wh-api<br/>axum + SSE] -->|commands| CMD[Command handlers]
  CMD -->|append| ES[(Event Store<br/>Postgres)]
  ES -->|subscribe by global_seq| FOREMAN[Foreman<br/>process manager]
  ES --> PROJ[Projections<br/>read models + metrics]
  ES --> SCORER[Scorers<br/>LLM-as-judge]
  ES --> IMPROVER[Self-improvement<br/>observer]
  FOREMAN -->|DispatchAgent| RUNNER[Runner pool]
  RUNNER -->|spawn| AGENT[Claude Code headless<br/>trong sandbox]
  AGENT -->|stream-json| RUNNER
  RUNNER -->|append events| ES
  SCORER -->|append| ES
  IMPROVER -->|Proposal → PR vào factory repo| ES
  PROJ --> API
  FACTORY[[factory.yaml<br/>agents / skills / gates]] --> FOREMAN
  FACTORY --> RUNNER
```

Map với "The Factories Stack" của Warp Factories (sản phẩm tham khảo):

| Tầng (Warp) | Thành phần WorkHub |
|---|---|
| 00 Factories-as-code | `factory.yaml`, agent definitions, automation definitions, runner config — crate `wh-factory` |
| 01 Data & context | Event store, transcripts, artifacts (PR, report), memory — `wh-eventstore`, `wh-artifacts` |
| 02 Compute | Runner + sandbox (git worktree → Docker) — `wh-runner` |
| 03 Inference | Model routing theo agent/stage trong factory config |
| 04 Improvement | Metrics projections, Scorers, Benchmarks, Self-improvement — `wh-metrics`, `wh-scorer`, `wh-improver` |
| 05 Orchestration | Foreman (triage/spec/impl/review/verify), automations (trigger/cron), human gates — `wh-foreman` |
| 06 Access | Web UI, API, CLI, GitHub, MCP server + trợ lý chat (sau: Slack, Linear/Jira) — `wh-api`, `wh-mcp`, `wh-assistant` |

---

## 3. Mô hình miền (domain)

| Aggregate | Ý nghĩa | Stream id |
|---|---|---|
| **Factory** | Một quy trình + repo đích (vd. "wilson") | `factory-{id}` |
| **Task** | Một work item đi qua các stage (idea/bug → shipped) | `task-{id}` |
| **Run** | Một lần thực thi top-level cho task (có thể chứa nhiều agent session) | `run-{id}` |
| **AgentSession** | Một lần chạy một agent cụ thể (triage, spec, code, review…) | `session-{id}` |
| **Gate** | Điểm duyệt của người (spec/code/product) | thuộc stream Task |
| **ScoreResult** | Kết quả chấm một session/run bởi scorer | `score-{id}` |
| **BenchmarkRun** | Một lần chạy suite benchmark trên một biến thể factory | `bench-{id}` |
| **Proposal** | Đề xuất cải tiến từ improver + trạng thái duyệt | `proposal-{id}` |

Quan hệ: `Factory 1─n Task 1─n Run 1─n AgentSession`; `AgentSession 1─n ScoreResult`; `Proposal n─n (Session làm bằng chứng)`.

### Vòng đời Task (state machine trong Foreman)

```mermaid
stateDiagram-v2
  [*] --> Triage
  Triage --> Rejected: không làm
  Triage --> Spec
  Spec --> SpecReview: human gate
  SpecReview --> Spec: yêu cầu sửa
  SpecReview --> Implement: duyệt
  Implement --> CodeReview: agent review
  CodeReview --> Implement: rework (đếm loop)
  CodeReview --> HumanCodeReview: human gate
  HumanCodeReview --> Implement: yêu cầu sửa
  HumanCodeReview --> Verify
  Verify --> Implement: test/CI fail
  Verify --> Ship
  Ship --> Monitor
  Monitor --> [*]
```

Mỗi stage và gate đều có thể cấu hình bật/tắt, agent nào, model nào, budget/timeout bao nhiêu trong `factory.yaml`.

**Agent hỏi người dùng** (đang làm, `docs/specs/agent-questions-resume-foundation.md`): mọi stage có agent có thể `⇄ AwaitingInput` (`AgentAsked` → chờ người, `UserAnswered` → chạy tiếp). Stage không exit trong lúc chờ và foreman không hành động. Hiện có event, state, read model (`tasks_view.status = awaiting_input`) và lệnh trả lời (`wh task answer`, phần 4a); foreman đã có vòng hỏi → trả lời → resume (phần 4b-2, §5.3); fallback khi mất phiên ở phần 4c, API ở phần 5, UI web ở phần 6a (đã xong, `docs/specs/agent-questions-web-ui.md`). CLI thật đã được kiểm chứng và **pause đã bật** (phần 7, `docs/specs/agent-questions-enable-pause.md`). Còn lại: dạy prompt agent khi nào và cách hỏi, thử tay end-to-end.

**Draft và cây task.** Task tạo từ CLI/UI/API mặc định là **draft** (`TaskCreated.draft = true`, trạng thái `draft`): foreman không chạy gì cho tới khi người kích hoạt (`TaskActivated`, `wh task start`, nút Start; `--subtree` / "Start with subtasks" kích hoạt luôn mọi draft bên dưới, cha trước con). `--start` / `start: true` bỏ qua bước draft. Event cũ không có field này (= false) nên chạy ngay như trước; task từ GitHub issue, benchmark và `wh run` cũng chạy ngay. Task có thể có cha (`TaskCreated.parent`) và đổi cha bằng `TaskMoved` (`wh task move`, nút Move). Cây luôn là **tree**: tạo con với id mới không thể tạo vòng; `move_task` đi ngược tổ tiên của cha mới trên event stream (không dùng read model) và từ chối nếu gặp chính task đó, dưới một advisory lock riêng để hai lần move song song không cùng nhau tạo vòng. `TaskMoved` không phải event pipeline: `TaskState.last` bỏ qua nó, nên một lần move chen vào trước khi foreman hành động không làm mất bước tiếp theo. Cha và con chạy độc lập (kích hoạt, huỷ, hoàn thành của cha không lan xuống con). Read model: `tasks_view.parent_id` (migration 0013).

**Autopilot (chạy không cần người).** Khi start task (`wh task create --start --autopilot`, `wh task start --autopilot`, ô "Autopilot" ở UI, API `start`/`autopilot`), người dùng chọn chế độ autopilot: `TaskCreated.autopilot` (chỉ khi `start`, draft thì chọn lúc kích hoạt) hoặc `TaskActivated{autopilot}` (cả `--subtree`). Task cần có factory. Khi task đó dừng ở **gate** (`GateRequested`, cả gate `ship` và `conflict`) hoặc agent **hỏi** (`AgentAsked`), một agent độc lập (`wh-autopilot`, §5.9) đọc yêu cầu rồi quyết định thay người, ghi `GateDecided` / `UserAnswered` với reviewer/user `autopilot` và actor `System{autopilot}`. Foreman không đổi gì, chỉ chạy tiếp như khi người duyệt. Người vẫn có thể tự duyệt: quyết định nào tới trước được tính (`Exact`). Autopilot không bao giờ resume task bị block (vượt `max_rework_loops`, stage fail): những trường hợp đó vẫn cần người. Pipeline đã bật pause (§5.3) nên autopilot trả lời cả câu hỏi (có test end-to-end hỏi → autopilot trả lời → resume); prompt agent chưa dạy cách hỏi nên trên thực tế chủ yếu vẫn là quyết định gate. Read model: `tasks_view.autopilot` (migration 0014).

---

## 4. Event model

### 4.1 Envelope (chung cho mọi event)

```rust
pub struct EventEnvelope {
    pub event_id: Uuid,          // UUIDv7 — sắp xếp theo thời gian
    pub global_seq: i64,         // thứ tự toàn cục, do store cấp
    pub stream_id: String,       // "task-…", "session-…"
    pub stream_version: i64,     // optimistic concurrency
    pub event_type: String,      // "AgentSessionCompleted"
    pub schema_version: u16,     // để upcast khi payload thay đổi
    pub payload: serde_json::Value,
    pub meta: EventMeta,
}

pub struct EventMeta {
    pub occurred_at: DateTime<Utc>,
    pub factory_id: FactoryId,
    pub factory_version: String, // git sha của factory-as-code → so sánh A/B
    pub correlation_id: Uuid,    // = task_id: gom mọi thứ của một task
    pub causation_id: Option<Uuid>, // event gây ra event này → dựng cây nhân quả
    pub actor: Actor,            // Human{user} | Agent{session} | System{component}
}
```

`correlation_id` + `causation_id` là chìa khoá để timeline (như màn Run detail của Warp) và phân tích "vì sao task này tốn 13h".

### 4.2 Danh mục event chính

**Task**: `TaskCreated{source, title, body, factory, benchmark, external_ref, parent, draft, autopilot}`, `TaskActivated{autopilot}`, `TaskMoved{parent}`, `TaskTriaged{priority, kind, estimate}`, `StageEntered{stage, feedback, continuation}`, `StageExited{stage, outcome, summary, session}`, `GateRequested{gate, stage}`, `GateDecided{gate, stage, approved, reviewer, comment}`, `TaskBlocked{stage, reason}`, `TaskResumed{stage, comment}`, `TaskCompleted{branch}`, `TaskCancelled{reason}`. Mỗi `GateRequested` chỉ nhận một quyết định: status vẫn là chờ gate cho tới khi foreman hành động (`TaskState.gate_decided`), quyết định lặp lại trả 409 và không ghi thêm `GateDecided`.

**Hỏi đáp** (cũng trên stream `task-{id}`): `AgentAsked{stage, session, questions[{text, options[]}], resume{home_session, runtime_session_id, branch, conflicts[]}}`, `UserAnswered{stage, answers[{option, text}], user}` (`answers[i]` trả lời `questions[i]`, `option` là nội dung lựa chọn), `StageResumed{stage}` (nhận việc chạy tiếp, vì resume không ghi `StageEntered`). `resume` được **lưu** trên event chứ không dựng lại (đường dẫn conflict khi merge không có ở event nào khác); event cũ không có = `None`. `TaskState` giữ câu hỏi đang chờ, số lượt hỏi kể từ `StageEntered` gần nhất (giới hạn bởi `max_questions`, sẽ áp dụng ở phần 4b), `paused` (stage, session, `resume`; xóa khi `StageEntered`/`StageExited`) và `dialogue` (các lượt hỏi đáp, xóa khi `StageEntered`); cả hai còn nguyên qua `TaskBlocked`/`TaskResumed`.

Lệnh trả lời (`wh_api::commands::answer`, dùng chung CLI và API): chỉ khi `AwaitingInput`, đúng một câu trả lời cho mỗi câu hỏi (option phải là một trong các lựa chọn; vừa option vừa text chỉ khi có một câu hỏi), có thể kèm session đã hỏi, append `Exact`. API (phần 5a): `POST /api/tasks/{id}/answer` với body `{session?, answers[{option?, text?}]}`; `session` tùy chọn (người đã đọc câu hỏi nên gửi kèm; không gửi = trả lời câu đang chờ; MCP `answer_questions` dùng đúng endpoint này); actor và `user` là người đang đăng nhập. 409 = session đó không còn là session đang chờ (kể cả khi task đã được trả lời hoặc không còn chờ) hoặc thua race khi append; 422 = câu trả lời sai, body thiếu `answers`, hoặc không kèm session khi task không chờ; 404 = không có task. CLI: `wh task answer <task> [--option N] ["text"]` (N từ 1); nhiều câu hỏi thì mỗi câu một giá trị theo thứ tự, giá trị trùng nguyên văn một option = chọn option đó.

**Pull request** (phase 8, cũng trên stream `task-{id}`): `TaskShipped{repo, pr_number, pr_url, branch, commit, created}`, `PrReviewed{review_id, reviewer, state, body, comments[], submitted_at}`, `PrChecksCompleted{commit, conclusion, failed[{name, url, log}]}`, `PrConflicted{base, commit}`, `PrMerged{merged_at, merged_by}`, `PrClosed{closed_at}`.

**Run / AgentSession** (giàu dữ liệu nhất — đây là nguyên liệu cải tiến):
- `AgentDispatched{agent, model, stage, prompt_ref, skills, budget, attempt, retry_of, resume_of}` (`resume_of` = session được chạy tiếp sau khi người trả lời)
- `AgentSessionStarted{runner_id, sandbox}`
- `AgentToolCalled{tool, duration_ms, ok}` *(ghi tóm tắt; transcript đầy đủ lưu artifact)*
- `AgentUsageReported{input_tokens, output_tokens, cache_read, cache_write, cost_usd}` *(cộng dồn hoặc cuối phiên)*
- `HumanInterventionRecorded{kind: follow_up|steer|handoff, by}`
- `AgentSessionCompleted{outcome, num_turns, duration_ms, cost_usd, artifacts[]}`
- `AgentSessionFailed{failure_class, message, retryable}`

**Quality / Improvement** (stream `score-{id}`): `ScoreStarted{scorer, target_session, task_id, agent, stage, model, pass_threshold, manual}`, `ScoreRecorded{score, pass, classification, rationale, cost_usd, usage}`, `ScoreFailed{message, cost_usd}`.

**Autopilot** (stream `autopilot-{id}`, id = UUIDv5(task, version của `GateRequested`/`AgentAsked`)): `AutopilotStarted{task_id, kind: gate|questions, stage, gate, request_version, model}` (append `NoStream` để claim, mỗi yêu cầu chỉ chạy model một lần), rồi `AutopilotDecided{decision: approve|reject|answered, detail, rationale, cost_usd, usage, duration_ms, transcript}` | `AutopilotFailed{message, cost_usd, duration_ms, transcript}` (để lại cho người).

**Benchmark** (stream `bench-{id}`): `BenchmarkRequested{suite, suite_file, git_ref, proposal, label, repeat, cases}`, `BenchmarkStarted{factory, factory_version, factory_commit, suite_version, planned, pid}`, `BenchmarkCaseStarted{case, repeat, task_id}`, `BenchmarkCaseFinished{case, repeat, task_id, task_status, passed, check, cost_usd, duration_ms, sessions, rework_loops, message}`, `BenchmarkCompleted{cases, passed, cost_usd, duration_ms, aborted}` | `BenchmarkFailed{message}`.

**Proposal** (stream `proposal-{id}`): `ImprovementRequested{factory, trigger, focus}`, `ImprovementStarted{base_factory_version, window_days, sessions_observed}`, `ProposalCreated{title, rationale, expected_impact, evidence[], files[], diff, branch, commit, proposed_factory_version, cost_usd}` | `ImprovementSkipped{reason}` | `ImprovementFailed{message}`, `ProposalDecided{approved, reviewer, comment}`, `ProposalRolledOut{factory_version, commit}`.

### 4.3 Phân loại lỗi (`failure_class`)

Cần cố định từ đầu để thống kê tỉ lệ fail có ý nghĩa:
`timeout` · `budget_exceeded` · `tool_error` · `test_failed` · `ci_failed` · `review_rejected` · `gate_rejected` · `spec_ambiguous` · `env_setup` · `agent_gave_up` · `infra` · `usage_limit` · `session_lost` · `unknown`.

---

## 5. Thành phần

### 5.1 Event store (`wh-eventstore`)
- **Postgres** là store + bus cho MVP: bảng `events` append-only, `global_seq BIGSERIAL`, unique `(stream_id, stream_version)` để chống ghi đè đồng thời.
- Subscriber đọc theo `global_seq > checkpoint`, lưu checkpoint riêng mỗi consumer (`consumer_checkpoints`) → **at-least-once**, handler phải idempotent (khóa theo `event_id`).
- `LISTEN/NOTIFY` để đánh thức consumer thay vì poll dày.
- Khi cần scale/phân tán: thêm **NATS JetStream** phía sau qua outbox — interface `EventBus` trừu tượng sẵn từ đầu.

### 5.2 Foreman (`wh-foreman`) — process manager
- Nghe event Task/Session, đọc state machine từ factory config, phát **command** (`DispatchAgent`, `RequestGate`, `AdvanceStage`, `RetrySession`).
- Không gọi LLM để điều phối trong MVP (deterministic, rẻ, dễ debug). Sau này có thể thêm "LLM foreman" cho quyết định mềm (vd. có cần spec không).
- Áp chính sách: retry tối đa N, giới hạn rework loop, budget mỗi task, escalate sang người.

### 5.3 Runner (`wh-runner`)
- Nhận `DispatchAgent`, tạo sandbox (**git worktree** riêng mỗi session; từ phase 7 có thể chạy agent trong **container Docker** trên worktree đó, cấu hình `sandbox:` trong factory), chạy agent, đọc stream, phát event.
- **Adapter Claude Code headless** (MVP): spawn `claude -p <prompt> --output-format stream-json` với `--model`, allowed tools, system prompt/skills theo agent definition. Parse từng dòng JSON → `AgentToolCalled`, `AgentUsageReported`; message `result` cuối cho cost, duration, num_turns.
- Trait `AgentRuntime` để thêm adapter khác (Claude API trực tiếp, Codex…) mà không đổi lõi.
- **Khối câu hỏi** (`wh_core::parse_questions`, thuần; runner và foreman đã dùng): agent hỏi người dùng bằng các dòng `QUESTION: {"text": "...", "options": ["A","B"]}` ở **cuối** message cuối (JSON trên một dòng; `options` thiếu hoặc rỗng = câu hỏi mở; nhiều dòng = nhiều câu hỏi; cho phép dòng trống, code fence, markdown bao quanh). Dòng hỏng (JSON sai, thiếu hoặc rỗng `text`) bị bỏ qua; không còn dòng hợp lệ = không hỏi. Ví dụ trích giữa message không được tính.
- **Chế độ session** (`AgentRequest.session`): `Ephemeral` (mặc định, `--no-session-persistence`), `Persist` (lưu hội thoại), `Resume(id)` (`--resume <id>`, không `--fork-session`; phải chạy cùng cwd và cùng sandbox home). Session của runner (pipeline và `wh run`) dùng `Persist` nên file hội thoại tích lại trong `~/.claude`; judge, improver và smoke check dùng `Ephemeral`.
- **Tạm dừng / tiếp tục** (`RunSpec.pause_on_question`; foreman: xem "Vòng hỏi → trả lời" ở dưới, `wh run` luôn tắt): khi lượt chạy thành công, có khối câu hỏi và có runtime session id, runner **tạm dừng** (ưu tiên hơn `VERDICT`): giữ worktree và sandbox home (chỉ xóa bản copy credentials), không commit, không ghi `StageExited`; session vẫn là `AgentSessionCompleted` (`commit: None`, `paused: true`). `RunReport.paused` (`Paused`) chứa mọi thứ cần để tiếp tục. `Runner::resume(spec, paused, answer)` chạy một session mới (`resume_of`) trong cùng cwd và cùng sandbox home của lượt đầu (container mới), prompt là `The user answered your question(s):\n\n{answer}`, đủ timeout/budget của `spec`, **không retry**, không merge lại. Agent có thể hỏi tiếp; nếu không, runner kiểm tra conflict marker, commit và ghi `StageExited` (lỗi = `Failed`, dọn dẹp). Mất worktree/home (không ghi event nào) hoặc mất hội thoại (`session_lost`, không retry, có tính vào failure rate) → `Resumed::Lost`: không ghi `StageExited`, giữ nguyên những gì còn trên đĩa.
- **Đã kiểm chứng với CLI thật** (2026-11-29, chạy tay, Claude Code 2.1.332, haiku, `-p --output-format stream-json --verbose`, có lưu session):
  1. Lượt đầu: `num_turns = 3`, `total_cost_usd = 0.00114904`.
  2. `--resume <session_id>`: `num_turns = 1`, `total_cost_usd = 0.00122777` = 0.00114904 + ≈0.0000787 (riêng lượt này, tính từ `usage`). Vậy `total_cost_usd` và `modelUsage` (cả `costUSD` và số token) **cộng dồn** qua các lượt resume; `num_turns` và `usage` của message `result` tính **theo từng lần chạy**.
  3. Session id sau resume giữ nguyên (cả trong `init` lẫn `result`); runner vẫn lấy theo `init` của chính lượt đó.
  4. `--resume 00000000-0000-0000-0000-000000000000`: exit 1, `subtype: error_during_execution`, `is_error: true`, `total_cost_usd: 0`, `errors: ["No conversation found with session ID: 00000000-0000-0000-0000-000000000000"]`: khớp cách nhận `session_lost` (chuỗi `No conversation found`, chỉ khi resume).
  5. `--max-budget-usd` khi resume có vẻ tính theo từng lần chạy (budget 0.0013 trong khi tổng dồn đã 0.001313 vẫn `success`, tổng thành 0.00165), nên mỗi lượt resume nhận đủ budget của spec.
- **Cost của lượt resume**: runtime báo tổng dồn của hội thoại; runner ghi `total − tổng trước lượt đó`, không bao giờ âm. Tổng dồn đi cùng resume handle (`Paused` / `AgentAsked.resume.cost_total_usd`, `#[serde(default)]` = 0), cập nhật sau mỗi lượt tạm dừng và không bao giờ giảm. `num_turns` và token giữ nguyên. Session mới khi mất phiên (continuation) là hội thoại mới nên không trừ gì. Lượt resume không báo cost (timeout, mất phiên) ghi 0, chi phí thật của lượt đó không được đếm.
- **Bảo vệ stage đang tạm dừng** (phần 4b-1, `docs/specs/agent-questions-pause-guards.md`; đã làm):
  - `recover_interrupted` coi head `StageResumed` cũng là đang chạy; không đụng tới task `AwaitingInput` hay head `UserAnswered`.
  - Trước khi chạy lại một stage, foreman bỏ (`Runner::discard`) worktree và sandbox home của lượt tạm dừng còn sót, vì worktree đó đang giữ branch của task; phần chưa commit bị mất.
  - Janitor giữ `worktrees/<session>` và `sandbox-home/<session>` khi task đang `Running` hoặc `AwaitingInput` và session là `paused.resume.home_session`, hoặc task đang `Running` và session kết thúc bằng lượt tạm dừng (chưa kịp ghi `AgentAsked`). Giữ với task `Running` được tính là đang chạy (không xóa cache). Task bị block hoặc cancel **không** được bảo vệ: dọn theo quy tắc thường.
  - Scorer daemon bỏ qua lượt tạm dừng và `session_lost` (`wh score session` vẫn chấm khi được yêu cầu); session đã resume được chấm với prompt của lượt đầu.
- **Vòng hỏi → trả lời** (phần 4b-2, `docs/specs/agent-questions-foreman-loop.md`; đã làm; **pause đã bật**: `PAUSE_ENABLED = true`, test có thể tắt bằng `Foreman::with_pause(false)`):
  - Runner trả `Paused` → foreman load lại state rồi append `AgentAsked` (kèm resume handle) với `Exact`, chỉ khi vẫn `Running` stage đó; conflict thì load lại và thử tiếp.
  - `UserAnswered` đặt `TaskState.resume_pending`; `decide` trả `ResumeStage` theo cờ này, không theo event cuối (PR poll, `TaskMoved` chen vào không làm mất câu trả lời). Foreman append `StageResumed` (`Exact`) trước rồi mới chạy `Runner::resume` với `format_answers`; mọi dữ liệu lấy từ event nên restart vẫn resume được. Restart sau `StageResumed` mà lượt chưa xong (kể cả đang chờ slot song song) thì task bị block.
  - Giới hạn: số lần hỏi trước đó `< max_questions` → chờ người; `== max_questions`, hoặc task benchmark → `AgentAsked` + `UserAnswered` tự động ("tự quyết định và ghi lại giả định") trong **một** lần append, actor `foreman`, `user: "foreman:auto"` (`wh_core::AUTO_ANSWER_USER`; không được tính là human intervention, xem §5.4); sau đó pause tắt (`question_rounds > max_questions`) nên stage kết thúc bình thường.
  - **Mất phiên tạm dừng** (`Resumed::Lost`): foreman luôn bỏ worktree/sandbox home cũ (mất phần chưa commit), rồi chạy lại stage **một lần cho mỗi lượt chạy stage** bằng session mới (`Runner::run`, đủ budget và `max_retries`). Prompt có feedback ban đầu và mọi câu hỏi + trả lời của stage (`TaskState.dialogue`), dặn không hỏi lại; nếu đang giải conflict thì merge lại base. Ghi `StageEntered{continuation: true}` (`#[serde(default)]`): giữ `question_rounds` và `dialogue`, không tính rework. Lost lần nữa trong cùng lượt → `TaskBlocked` ("cannot resume the paused conversation: lost again …").
  - Thiếu resume handle, lỗi resume hoặc lỗi task database → `TaskBlocked` ("cannot resume the paused conversation: …"). Human resume một task bị block thì chạy lại stage từ đầu, không kèm hội thoại cũ.
  - Giới hạn: `summary` bị cắt ở 4000 ký tự đầu, nên message cuối dài hơn sẽ mất khối câu hỏi (giống `VERDICT`).
- **Môi trường agent**: agent không bao giờ thừa hưởng `DATABASE_URL` hay biến `WH_AGENT_DB_*` của process WorkHub (stage, scorer, improver, `wh run`, kể cả lệnh `check` của benchmark). Factory `env:` vẫn đặt `DATABASE_URL` tường minh được. Xem "Database riêng cho mỗi task" ở dưới.
- Transcript đầy đủ → `wh-artifacts` (filesystem/S3), event chỉ giữ tham chiếu.

### 5.4 Projections & Metrics (`wh-metrics`)
Read model trong Postgres (bảng riêng, dựng lại được từ event):

| Read model | Câu hỏi trả lời |
|---|---|
| `runs_view` | Danh sách run + trạng thái (Running/Complete/Failed/Blocked/Cancelled) |
| `run_timeline` | Gantt các session trong một run (như màn Run detail của Warp) |
| `session_facts` | 1 dòng / session: agent, model, stage, tokens, cost, duration, outcome, failure_class, factory_version |
| `task_cycle_times` | kickoff→PR, PR→first human review, review→merge, kickoff→merge |
| `stage_stats` | theo stage/agent: success rate, p50/p95 duration, cost TB, rework rate |
| `human_load` | số lần người can thiệp / PR, gate reject rate |

**Thời gian chờ trả lời và can thiệp** (phần 5b của "agent hỏi người dùng", `docs/specs/agent-questions-metrics.md`): projection `question_turns` có một dòng cho mỗi `AgentAsked` (thời điểm hỏi, thời điểm trả lời, người trả lời, `factory_version` lúc hỏi). Hàm SQL `wh_answer_wait(task, from, to)` cộng phần các lượt **đã trả lời** (kể cả auto và autopilot) nằm trong khoảng; nó được trừ khỏi cycle time (`totals`, cả bốn cặp của `cycle_times`) và cột Duration của Runs (cột này còn dừng khi đang chờ). Câu không bao giờ được trả lời không trừ gì. Can thiệp = lượt do người trả lời (`answered_by` khác `foreman:auto` và `autopilot`; một lượt nhiều câu hỏi tính một): `human_answers` và wait p50/p95 có trong `totals` (theo thời điểm trả lời) và `version_stats` (theo version đã hỏi), chỉ task thật (không benchmark). `session_facts.duration_ms` là thời gian chạy CLI của từng process nên không đổi.

`session_facts` là bảng "fact" phẳng — cũng là input chính cho improver. Khi dữ liệu lớn, đẩy sang DuckDB/ClickHouse.

### 5.5 Scorers (`wh-scorer`)
- Scorer = định nghĩa trong factory repo: `target` (agent nào), `prompt` chấm (rubric), `model`, `pass_threshold`, `sampling_rate`, `budget_usd`, `include_failed`.
- Nghe `AgentSessionCompleted` (và `AgentSessionFailed` nếu `include_failed`) → chạy LLM-as-judge (model rẻ, không tool) trên task + prompt agent + câu trả lời cuối + diff commit + transcript rút gọn → `ScoreRecorded{score 0..1, pass, classification, rationale, cost}` hoặc `ScoreFailed`. Tự ghi cost của chính scorer (như "All-time scorer cost" của Warp).
- Ví dụ scorer của Warp: *Redundant Tests*, *Status Update Nudge*, *Computer-Use Ask*. WorkHub dogfood: `scope-discipline`, `test-evidence` (implementation), `review-evidence` (code-review).

### 5.6 Self-improvement (`wh-improver`)

Vòng lặp:

```
Observe  → định kỳ/khi vượt ngưỡng: đọc session_facts + score fail + gate reject + transcript mẫu
Diagnose → agent phân tích pattern (vd. "implement fail ci 30% vì quên chạy fmt")
Propose  → ProposalCreated: diff vào factory repo (prompt, skill, CLAUDE.md, gate, model, budget)
           kèm evidence (session ids) + kỳ vọng định lượng
Review   → con người duyệt trong Inbox (Warp hiển thị approval rate, vd. 13/51)
Rollout  → merge → factory_version mới
Measure  → so sánh metrics trước/sau theo factory_version; benchmark suite nếu có
```

- Đề xuất **luôn là một commit trên branch riêng** (`wh/proposal/<id>`) của repo chứa factory → audit được, revert được (local-only nên chưa mở PR GitHub).
- Improver tự đo hiệu quả bản thân: approval rate, cost, và delta metrics sau rollout.
- Đã triển khai ở phase 5, xem "Ghi chú phase 5" bên dưới.
- Hỏi đáp trong Observe (phần 5c): `Observation.qa` là mục riêng "Questions agents asked and the answers" (không chiếm chỗ 20 dòng feedback), tối đa 12 lượt **đã được trả lời** trong cửa sổ (theo thời điểm trả lời, mọi factory_version, bỏ benchmark): người trả lời trước, rồi autopilot / `foreman:auto`, mỗi nhóm mới nhất trước. Mỗi `UserAnswered` ghép với `AgentAsked` gần nhất trước nó của cùng task. Nhãn chỉ nói loại người trả lời, không đưa tên user vào prompt. Không có lượt nào thì bỏ mục này.

### 5.7 Benchmarks (`wh-bench`)
Tập task cố định (có check chấm tự động) để chạy lại với các biến thể của factory (model, skill, prompt) → so sánh khách quan trước khi rollout, không phải chờ dữ liệu thật. Đã triển khai ở phase 6, xem "Ghi chú phase 6" bên dưới.

### 5.8 API & UI (`wh-api`, `web/`)
- **axum** REST + **SSE** để stream event live (timeline, trạng thái run).
- Hỏi đáp (phần 5a, lệnh trả lời ở §4.2): `GET /api/tasks/{id}` trả `state.pending_questions{stage, session, questions}` (chỉ khi `awaiting_input`) và `conversation[{stage, turns[{session, questions, asked_at, answers, answered_by, answered_at, auto}]}]`. `conversation` fold thẳng từ stream task: gộp theo tên stage (kể cả rework/chạy lại), stage xếp theo câu hỏi đầu tiên; câu chưa được trả lời có các trường trả lời null; `auto` chỉ đánh dấu `foreman:auto` (autopilot nhận ra qua `answered_by`). Resume handle không có trong hai trường này.
- Inbox (phần 5c): `GET /api/inbox` trả `{questions[{task, pending{stage, session, questions}}], gates[task]}`: task thật (không benchmark, kể cả autopilot, phân biệt bằng `task.autopilot`) đang `awaiting_input` / `awaiting_gate`, `task` cùng dạng với `GET /api/tasks`. Chờ lâu nhất đứng trước (`task.waiting_since` cho câu hỏi, `updated_at` cho gate), mỗi danh sách tối đa 200, không có tham số. Nội dung câu hỏi fold từ stream; task mà read model còn ghi `awaiting_input` nhưng stream đã hết chờ thì bị bỏ. Proposal và task blocked vẫn lấy từ endpoint cũ. UI (phần 6a): trang task hiện card trả lời khi `awaiting_input` (nút option chỉ chọn, một nút gửi tất cả, gửi kèm `session`) và hội thoại theo stage trong tab "Stage outputs"; trang Runs có filter "Needs input"; trang Inbox có mục "Needs input" lấy từ endpoint này (gate vẫn lấy từ danh sách task).
- Màn hình (theo Warp Factories): Inbox (gate + proposal cần duyệt), Runs, Run detail (transcript + Timeline/Agents/Artifacts/Metadata), Dashboard (Productivity / Spending / Scorers), Agents, Scorers, Self-improvement, Factory definition (read-only, link về repo).
- Phase 6 thêm Benchmarks (suite, danh sách run, chạy run, so sánh hai run), trang chi tiết run benchmark (từng case kèm output của check), thẻ Benchmark trên trang proposal (base vs proposal) và banner "benchmark case" trên trang task.
- Phase 3 đã làm: Runs, Run detail (pipeline strip, duyệt gate / resume / cancel, Gantt session theo stage, stage outputs, transcript, raw events), Inbox (gate + blocked; proposal đợi phase 5), Dashboard, Factory. Phase 4 thêm Scorers (pass rate / cost theo scorer, kết quả gần đây), điểm trên từng session, ô pass rate + judge cost trên Dashboard. Phase 5 thêm Self-improvement (track record của improver, proposal, metrics theo factory_version kèm delta), trang proposal (diff, evidence, duyệt/áp dụng, before → after) và proposal trong Inbox. Agents để phase sau.

### 5.9 Autopilot (`wh-autopilot`)
- `AutopilotService` (consumer `autopilot:<factory>`, chạy trong `wh foreman` / `serve --foreman`, tắt bằng `--no-autopilot`) nghe `GateRequested` và `AgentAsked`. Nó chỉ xử lý task có `autopilot`, thuộc factory của nó và không phải benchmark (benchmark đã tự duyệt gate).
- Claim bằng `AutopilotStarted` (`NoStream`, id theo (task, request version)) rồi chạy Claude Code **không tool** (`tools: []`, `Ephemeral`, thư mục tạm), giống judge của scorer. Prompt (`prompt.rs`, thuần, có unit test) gồm task, các stage của pipeline, output của các stage (output mới nhất đầy đủ), số rework loop đã dùng / giới hạn, `git diff --stat --patch <base_ref>...wh/task/<id>`, các lượt hỏi đáp trước đó, policy riêng của factory (`autopilot.prompt`) và loại yêu cầu: gate thường, `ship`, hay `conflict` (kèm base).
- Model trả lời bằng JSON ở cuối. Gate: `{"decision": "approve"|"reject", "comment", "rationale"}`, reject bắt buộc có comment. Câu hỏi: `{"answers": [{"option"}|{"text"}], "rationale"}`, kiểm bằng `wh_core::check_answers` (dùng chung với `commands::answer`). Option khớp không phân biệt hoa thường; option không có trong danh sách thì chuyển thành text.
- Quyết định được append `Exact` trên version hiện tại của task, nhưng chỉ khi task **vẫn chờ đúng yêu cầu đó** (event không liên quan như `TaskMoved` hay PR poll chen vào thì vẫn ghi được; người duyệt trước hoặc task bị huỷ thì bỏ). Sau đó append `AutopilotDecided` (`Exact(1)`). Model lỗi, câu trả lời không dùng được, hoặc task đã đi tiếp thì ghi `AutopilotFailed`: gate/câu hỏi để lại cho người, UI hiện lý do.
- Khởi động: lần đầu checkpoint nhảy tới head. `recover()` làm tiếp các claim dở (chỉ có `AutopilotStarted`, process trước chết giữa chừng; nếu task đã đi tiếp thì đóng bằng `AutopilotFailed`). Sau đó nó quyết định mọi yêu cầu đang chờ của task autopilot mà chưa có claim. Yêu cầu đã `AutopilotFailed` thì không thử lại.
- Cost của autopilot nằm trên stream `autopilot-*` (không phải session), nên không lẫn vào metrics của agent. Improver thấy gate bị autopilot reject với nhãn "autopilot gate rejected". API `GET /api/tasks/:id` trả `autopilot[]` (đọc stream theo từng `GateRequested`/`AgentAsked`). UI hiện badge, thẻ "Autopilot decisions" (quyết định, comment/câu trả lời, lý do, cost) và ghi chú trên thẻ gate.
- Chưa có: read model / tổng cost autopilot trên Dashboard, bật/tắt autopilot giữa chừng, chạy lại sau khi fail (người tự duyệt).

---

### 5.10 MCP server + trợ lý chat (`wh-mcp`, `wh-assistant`)

Mục tiêu: mọi thao tác người dùng làm với WorkHub (tạo/chạy task, duyệt gate, trả lời câu hỏi, tổng hợp tình hình, proposal, benchmark) đều làm được bằng cách chat với một agent.

- **`wh mcp`** (stdio, crate `wh-mcp`, SDK `rmcp`): mỗi tool là một lớp mỏng gọi router API **trong tiến trình**, nên validate, event và shape giống hệt API. Router chạy với `AuthConfig::acting_as(user, via)` → event ghi `Actor::Human { user, via }` (`via` = `mcp` hoặc `assistant:<thread>`; vẫn tính là human intervention vì người dùng ra lệnh). Kết quả được cắt gọn cho vừa context. Id nhận tiền tố 8 ký tự. Muốn thêm thao tác: thêm route API trước, rồi thêm tool.
- **Xác nhận hai bước**: tool nặng (cancel, resume, duyệt/apply proposal, chạy benchmark) gọi lần đầu chỉ trả `needs_confirmation` + `action` + `confirm_token`; token là MAC (sha256, secret của server) trên tool + tham số chuẩn hoá + trạng thái hiện tại của đối tượng, hết hạn 10 phút. Model không đoán được token, đổi tham số hay đối tượng đã đổi thì token vô hiệu.
- **Trợ lý** (`wh-assistant`, chạy trong `wh serve`, tắt bằng `--no-assistant`): luồng `assistant-<thread>`. API append `UserMessaged` + `TurnStarted` cùng lúc ở `Exact(version)` → mỗi thread chỉ một lượt. `AssistantService` (consumer `assistant`) chạy Claude Code không có tool built-in (`--tools ""`), chỉ MCP `workhub` (`--mcp-config` file 0600 tạm thời chứa `DATABASE_URL` cho riêng `wh mcp`, agent không nhận credential), `--resume` session của thread để giữ hội thoại; mất session thì chạy lại với lịch sử dựng từ event. Text, tool call, tool result được append ngay (`AssistantReplied`, `ToolCalled`, `ToolReturned{confirm}`) → UI theo dõi qua SSE sẵn có (`?task=<thread>`), rồi `TurnCompleted`/`TurnFailed`. `TurnStopRequested` → abort (kill process) → `TurnStopped`. Khởi động: `recover()` fail các lượt còn treo. Cùng một secret cho mọi lượt nên token từ lượt trước dùng được ở lượt sau. Chi phí trợ lý nằm trong luồng riêng, không lẫn vào metrics pipeline. Read model `assistant_threads`. Mỗi thread thuộc về người tạo (người khác nhận 404).
- **Streaming chữ** (mới có backend; UI chưa dùng): trợ lý chạy Claude Code với `--include-partial-messages` (`AgentRequest.partial_messages`). `StreamParser` đổi `stream_event`/`content_block_delta`/`text_delta` cấp cao nhất (bỏ thinking, tool input, subagent, text rỗng) thành `Signal::TextDelta{index, text}`; dòng `stream_event` không ghi vào transcript. Delta **không bao giờ ghi vào event store**: chỉ đi qua `wh_assistant::live::Hub` trong bộ nhớ (một `tokio::sync::broadcast` cho mỗi (thread, lượt), giữ text từng block kể từ `reset` gần nhất), dùng chung giữa `AssistantService` và API trong cùng tiến trình `wh serve`. Service gửi `reset` sau mỗi message có text (đã ghi `AssistantReplied`, kể cả khi ghi lỗi hoặc text trống), sau reply dự phòng từ summary, và trước khi chạy lại vì mất session; kênh bị xoá khi lượt kết thúc (xong, lỗi, stop, recover).
  - `GET /api/assistant/threads/:id/stream` (chỉ chủ thread, người khác 404): SSE `delta` `{"index","text"}` và `reset` `{}`, không có `id:`. Không có lượt chạy (hoặc `--no-assistant`) → 200 rỗng, đóng ngay; hết lượt → đóng. Client kết nối trước khi service nhận lượt vẫn nhận đủ.
  - Client đến muộn nhận trước một `delta` mỗi block chứa toàn bộ text từ `reset` gần nhất. Client chậm bị lag nhận `reset` rồi snapshot, không mất lặng lẽ.
  - Quy tắc client: xoá text tạm khi kết nối, khi `reset` và khi stream kết thúc; nối `delta.text` vào `index`; hiển thị theo thứ tự index. `index` là chỉ số content block trong một message (không liên tục, lặp lại ở message sau), không duy nhất trong lượt. `EventSource` tự kết nối lại sau khi đóng, nên UI chỉ mở khi lượt đang chạy và đóng khi hết.
- **UI** (`web/src/pages/Assistant.tsx`, route `/assistant[/:id]`): cột trái danh sách thread, bên phải hội thoại dựng từ event của thread (markdown, tool call là card thu gọn, link nội bộ `/runs/...` mở trong app). Tool trả `needs_confirmation` → card "Needs your confirmation" ở cuối lượt; nút Confirm/Cancel chỉ gửi một tin nhắn, agent mới là bên giữ `confirm_token` và gọi lại tool. Card chỉ còn nút khi chưa có tin nhắn nào sau nó. Nút Stop khi đang chạy; lượt nào cũng hiện cost + thời gian. Server không bật trợ lý (`/api/system` `assistant: false`) thì chỉ đọc được hội thoại cũ.

### 5.11 Orchestrator: task lớn tự chạy hết task con (`wh-orchestrator`)

Mục tiêu: giao một task lớn rồi để agent tự hoàn thành, không cần người: tự chia task con, chạy đúng thứ tự phụ thuộc, task sau có code mới nhất của task trước, tự merge, tự restart server, tự tạo task con còn thiếu.

- **Bật**: `wh task start <task> --orchestrate` (hoặc `task create --start --orchestrate`, nút "Orchestrate" trên trang task, `POST /api/tasks/:id/start {"orchestrate": true}`, MCP `start_task{orchestrate}`) → `TaskActivated { autopilot: true, orchestrate: true }`. Task orchestrated **không chạy pipeline của nó** (`decide` trả `None` khi `TaskState.orchestrate`); nó chỉ là vỏ chứa task con. Task con nháp vẫn là nháp cho tới khi orchestrator bật.
- **Vòng (round)**: `OrchestratorService` (consumer `orchestrator:<factory>`, trong `wh foreman` / `serve --foreman`, tắt bằng `--no-orchestrator`) chạy một vòng khi task được start/resume, và khi một task con được merge (`PrMerged`), xong (`TaskCompleted`), bị block, bị huỷ, hay PR bị đóng — trừ event do chính orchestrator ghi. Claim bằng `OrchestratorStarted` + `NoStream` trên `orchestrator-<UUIDv5(task, global_seq của trigger)>`; mỗi task chỉ chạy một vòng một lúc (mutex theo task). `OrchestratorStepped.seen` = head `global_seq` lúc vòng đọc trạng thái, nên trigger cũ hơn đã được vòng sau thấy thì bỏ qua.
- **Agent**: Claude Code (model `orchestrator.model`) trong một worktree detached của base mới fetch (`origin/main`), chỉ có tool đọc (`Read`, `Grep`, `Glob`, `git log/show`). Prompt (`prompt.rs`, thuần, có unit test): task, kế hoạch vòng trước, trigger, từng task con (id ngắn = 8 ký tự cuối của uuid, trạng thái, lý do block, output stage mới nhất, PR, số lần đã resume), giới hạn, policy của factory (`orchestrator.prompt`). Trả JSON: `summary`, `plan`, `create[{title, body, start}]`, `start[id]`, `resume[{task, comment}]`, `cancel[{task, reason}]`, `outcome: continue|done|blocked`, `reason`.
- **Kiểm tra** (thuần): id lạ/mơ hồ bị bỏ; chỉ start task nháp có pipeline; resume chỉ task blocked, có hướng dẫn, dưới `max_resumes`; tối đa `max_running` task con đang chạy (open/running/gate/chờ trả lời/PR mở) — start thừa bị bỏ, task tạo mới thừa thành nháp; tối đa `max_subtasks` task tạo thêm; `done` chỉ khi mọi task con đã done/cancelled; `continue` mà không còn gì đang chạy → block (tránh treo im lặng). Mọi điều chỉnh được ghi vào summary.
- **Áp dụng**: mỗi thay đổi ghi trên stream task con ở `Exact` version và chỉ khi task con còn ở trạng thái đã thấy: `TaskCancelled`, `TaskResumed{comment}`, `TaskActivated{autopilot: true, orchestrate: <task con có con>}` (task con có con thì tự orchestrate, đệ quy), `TaskCreated{source: orchestrator, parent, factory, draft: !start, autopilot: start}`. Rồi trên task cha: `OrchestratorStepped{run, summary, plan, created, started, resumed, cancelled, seen}` (+ `TaskCompleted` khi done, `TaskBlocked` khi blocked). Agent lỗi / JSON hỏng / quá `max_rounds` → block task cha; người resume (kèm hướng dẫn) → vòng mới. Cost/transcript nằm trên stream `orchestrator-*` (`OrchestratorDecided`/`OrchestratorFailed`).
- **Code mới nhất**: với factory có `github:`, `RunSpec.fetch_base` khiến runner `git fetch <remote> +refs/heads/<base>:refs/remotes/<remote>/<base>` và tạo task branch **từ đó** (khi branch chưa có) thay vì từ `main` local; fetch lỗi thì dùng `base_ref`. Orchestrator chỉ start task phụ thuộc khi task trước đã merge, nên task sau luôn thấy code của task trước. Xung đột phát sinh sau đó đi đường conflict sẵn có (autopilot duyệt `conflict-review`).
- **Tự merge** (`github.auto_merge: true`, `merge_method: merge|squash|rebase`): chỉ cho task autopilot (mọi task con orchestrator bật đều là autopilot); task thường vẫn chờ người. Poller (`GithubService::sync_task`) merge khi `poll::ready_to_merge` (thuần, có unit test): task `Shipped`, không có feedback/conflict đang chờ, PR head = commit WorkHub đã push, GitHub báo `MERGEABLE`, và check của commit đó đã pass (hoặc repo không có check nào và đã push ≥ 3 phút). Lệnh `gh pr merge <n> --<method> --match-head-commit <sha>`; thành công → `PrMerged{merged_by: "workhub"}` trong cùng lần append với các event của poll; GitHub từ chối (branch protection…) → `TaskBlocked{stage: "merge"}` (stage giả `MERGE_STAGE`, bị cấm làm id stage); resume stage đó → `Action::Ship` (push lại, tìm thấy PR cũ) → poll sau merge lại.
- **Tự restart server** (`github.restart_on_merge: true`, chỉ `wh serve` local có self-update và chạy từ chính repo của factory): consumer `restart-on-merge` thấy `PrMerged` của factory → `Updater::check` → `Updater::start` (pull ff-only, build, migrate, drain, exec), và **giữ event** (không checkpoint) tới khi process bị thay, nên merge đến lúc đang update sẽ được giao lại cho process mới. Orchestrator có `Barrier` (`UpdateBarrier`): trước mỗi vòng, nếu server còn sau `origin/main` và update đang/sắp chạy thì chờ (bỏ qua khi update lỗi, checkout bị chặn, hoặc 3 phút không ai update); rồi xin `Drain` guard. Nhờ vậy "merge → restart → bật task tiếp theo trên server mới" đúng thứ tự. Vòng bị restart cắt ngang được `recover()` chạy lại: lúc khởi động, mọi task orchestrated đang mở có trigger mới hơn `seen` của vòng cuối thì chạy vòng đó (claim dở được dùng lại).
- **Factory** `orchestrator:` (tuỳ chọn, mặc định): `prompt`, `model`, `budget_usd` (1.0), `timeout_min` (15), `max_rounds` (40), `max_subtasks` (15), `max_resumes` (2), `max_running` (2); policy được tính vào `factory_version`. Task orchestrated không có factory (nhóm task) được orchestrator nào cũng nhận; claim giữ cho chỉ một chạy.
- **Read model / UI**: `tasks_view.orchestrate` (migration 0018), `TaskStateDto.orchestrate`/`orchestrator_plan`. Trang task hiện badge "orchestrated", thẻ "Orchestrator" (kế hoạch + từng vòng: tóm tắt, task con tạo/bật/resume/huỷ), nút "Orchestrate" trên task nháp; hộp thoại tạo task có ô "Orchestrate".
- Chưa có: dependency khai báo tường minh giữa task con (orchestrator giữ thứ tự trong `plan`), tổng cost orchestrator trên Dashboard, giới hạn cost cho cả cây task.

## 6. Factory-as-code (ví dụ)

```yaml
# factory/factory.yaml
name: workhub-dev
repo: github.com/<org>/<repo>
defaults:
  model: claude-sonnet-5-5
  budget_usd_per_task: 5.0
  max_rework_loops: 3
  max_questions: 3          # số lượt agent được hỏi mỗi lần vào stage (> 0; agent ghi đè được)

stages:
  - id: triage
    agent: triage
  - id: spec
    agent: spec
    gate: { kind: human, name: spec-review }
    skip_if: "task.kind == 'bug' && task.estimate == 'small'"
  - id: implement
    agent: implementation
    timeout: 45m
  - id: code_review
    agent: code-review
    on_reject: implement
  - id: human_review
    gate: { kind: human, name: code-review }
  - id: verify
    agent: verify
    on_fail: implement

agents:
  triage:         { file: agents/triage.md,  model: claude-haiku-5-5 }
  spec:           { file: agents/spec.md }
  implementation: { file: agents/implementation.md, skills: [skills/rust-fmt-check] }
  code-review:    { file: agents/code-review.md, model: claude-opus-5-5 }
  verify:         { file: agents/verify.md }

scorers:
  - id: redundant-tests
    target: implementation          # agent có session được chấm
    prompt: scorers/redundant-tests.md
    model: claude-haiku-5-5         # mặc định
    pass_threshold: 0.7             # score >= ngưỡng là pass
    sampling_rate: 0.5              # xác định theo (session, scorer)
    budget_usd: 0.25

improvement:
  prompt: improver/improver.md
  model: claude-opus-5-5
  budget_usd: 3.0
  window_days: 14                  # dữ liệu improver được xem
  min_sessions: 8                  # ít dữ liệu hơn thì không tự chạy
  interval_hours: 24               # định kỳ, chỉ khi có session mới
  max_open_proposals: 2
  triggers:                        # mỗi trigger bắn tối đa 1 lần / factory_version
    - { metric: stage_failure_rate, stage: implement, above: 0.3 }
    - { metric: stage_reject_rate, stage: code_review, above: 0.5 }
    - { metric: scorer_fail_rate, scorer: test-evidence, above: 0.4 }

autopilot:                         # tuỳ chọn; chỉ dùng cho task start ở chế độ autopilot
  prompt: autopilot.md             # policy riêng (tuỳ chọn, tính vào factory_version)
  model: claude-sonnet-5-5         # mặc định: defaults.model, rồi claude-sonnet-5-5
  budget_usd: 0.5                  # mỗi quyết định
  timeout_min: 10
```

---

## 7. Cấu trúc Rust workspace

```
WorkHub/
├── Cargo.toml                # [workspace]
├── crates/
│   ├── wh-core/              # types, IDs, Event enum, Command enum, failure_class
│   ├── wh-eventstore/        # Postgres store, subscriptions, checkpoints, EventBus trait
│   ├── wh-factory/           # parse + validate factory.yaml, state machine definition
│   ├── wh-foreman/           # process manager
│   ├── wh-runner/            # sandbox + AgentRuntime trait + claude_code adapter
│   ├── wh-metrics/           # projections / read models
│   ├── wh-scorer/
│   ├── wh-improver/
│   ├── wh-bench/             # benchmark suites, runs, comparison
│   ├── wh-autopilot/         # agent quyết định gate / trả lời câu hỏi thay người (chế độ autopilot)
│   ├── wh-artifacts/         # transcript / diff / report storage
│   ├── wh-api/               # axum, SSE
│   └── wh-cli/               # `wh` binary: task create, run, replay projection…
├── bins/workhubd/            # binary chạy mọi component trong 1 process (MVP)
├── migrations/               # sqlx migrations
├── factory/                  # factory-as-code cho chính WorkHub (dogfooding)
└── web/                      # UI
```

MVP chạy **một binary** (`workhubd`) chứa mọi consumer dưới dạng tokio task; ranh giới crate cho phép tách thành service sau mà không đổi code miền.

**Stack**: `tokio`, `axum`, `sqlx` (Postgres), `serde`/`serde_json`, `uuid` (v7), `chrono`, `tracing` + OpenTelemetry, `thiserror`/`anyhow`, `clap` (CLI).

---

## 8. Lộ trình

| Phase | Mục tiêu | Kết quả kiểm chứng |
|---|---|---|
| **0. Nền** ✅ | Workspace, event store, envelope, migrations, CLI replay | Ghi/đọc event, dựng lại projection từ đầu |
| **1. Một agent** ✅ | Runner + adapter Claude Code, `session_facts` | `wh run "task…"` → thấy cost/tokens/duration/outcome |
| **2. Pipeline** ✅ | Foreman + factory.yaml, triage→spec→implement→review→verify, gate qua CLI | Một task đi hết vòng, có rework loop |
| **3. Quan sát** ✅ | API + SSE + UI: Runs, Run timeline, Dashboard | Xem live, metrics cycle time/cost/fail rate |
| **4. Chất lượng** ✅ | Scorers | Pass rate theo scorer, cost scorer |
| **5. Tự cải tiến** ✅ | Improver + Inbox duyệt + so sánh theo factory_version | Proposal → PR → đo delta |
| **6. Benchmarks** ✅ | Suite task cố định + check ẩn, chạy trên factory tại một git ref, so sánh run (proposal vs base) | Proposal → benchmark base/proposal → so sánh pass rate/cost trước khi duyệt |
| **7. Docker sandbox** ✅ | Agent chạy trong container (image riêng, giới hạn tài nguyên, git chỉ đọc), cấu hình theo agent trong factory | Pipeline + benchmark chạy trong container, metrics ghi rõ sandbox |
| **8. GitHub (local)** ✅ | Ship stage push branch + mở PR bằng `gh`, theo dõi PR bằng polling (review, CI, merge), task từ issue có label, cycle time kickoff→PR→merge | Task đi tới PR merged, CI fail/yêu cầu sửa quay lại implement, dashboard có cycle time |
| **9. Mở rộng** | Slack/Linear, NATS (khi chạy nhiều máy) | — |

### Kế hoạch phase 8 (GitHub, giữ local-only) — chốt 2026-11-25 (đã làm, xem "Ghi chú phase 8")

Mục tiêu: khép vòng task → PR → merge để đo được phần quan trọng nhất (thời gian tới merge, số lần người yêu cầu sửa) và feed cho improver. Không dùng webhook: mọi thứ đi qua `gh` CLI + polling, nên vẫn chạy local, không cần mở port.

1. **Cấu hình opt-in theo factory** (`github:` trong factory.yaml): `repo` (owner/name, mặc định lấy từ remote), `remote` (mặc định `origin`), `base` (branch đích của PR), `draft`, `labels`, `poll_interval_sec`, và tuỳ chọn `ship_gate` (gate của người trước khi push, vì push/mở PR là hành động ra bên ngoài). Không có block `github:` thì mọi thứ như phase 7 (task dừng ở branch local). Benchmark không bao giờ push.
2. **Ship**: sau stage cuối (và gate nếu có), WorkHub (không phải agent) `git push <remote> wh/task/<id>` rồi `gh pr create` với title/body từ task + tóm tắt các stage → `TaskShipped{pr_url, pr_number, branch, commit}`. Idempotent: id PR ghi trong event, chạy lại thì tìm PR đã có cho branch (`gh pr list --head`) thay vì tạo mới. Lỗi push/gh → task blocked với lý do rõ ràng (`infra`/`env_setup`), resume được.
3. **Theo dõi PR** (consumer/worker mới, chạy trong `wh foreman` / `wh serve --foreman`, tắt bằng `--no-github`): poll các task đã ship chưa đóng bằng `gh pr view --json state,reviews,statusCheckRollup,mergedAt,comments`, chỉ ghi event khi trạng thái đổi: `PrReviewed{reviewer, state, body}`, `PrChecksCompleted{conclusion, failed[]}`, `PrMerged{merged_at, merged_by}`, `PrClosed`. Event là nguồn sự thật, poller giữ trạng thái đã thấy bằng cách fold stream task (không cần bảng riêng).
4. **Vòng làm lại từ PR**: CI fail hoặc review `CHANGES_REQUESTED` → Foreman đưa task về stage `implement` với feedback (log check fail / nội dung review), giới hạn bằng `max_rework_loops` như review agent; commit mới được push lên cùng branch (PR tự cập nhật). Ghi `HumanInterventionRecorded` cho mỗi review của người để đếm human load. `PrMerged` → task `done` (trạng thái `shipped` trước đó là "chờ merge").
5. **Task từ GitHub issue**: poll `gh issue list --label <label>` (label cấu hình, mặc định `workhub`) → `TaskCreated{source: github, external_ref}`; id task xác định từ (repo, issue number) qua UUIDv5 + `NoStream` để không tạo trùng. Khi ship, PR body có `Closes #N`; comment link task lên issue (tuỳ chọn).
6. **Metrics**: `tasks_view` thêm `pr_url`, `pr_state`, `shipped_at`, `first_review_at`, `merged_at`, `pr_rework_loops`; query cycle time (kickoff→PR, PR→first review, review→merge, kickoff→merge, p50/p95) trên Dashboard; improver observation thêm review comment của người và CI failure làm bằng chứng; trigger mới `pr_changes_requested_rate`.
7. **UI/CLI/API**: link PR + trạng thái trên Runs/Run detail, ô cycle time trên Dashboard, `wh github check` (gh đã auth, repo/remote đúng), `wh github sync` (poll một lần), `wh task ship <task>` (ship tay/thử lại).
8. **Kiểm chứng**: test dùng fake `gh` (script trong PATH trả JSON cố định) + bare git repo làm remote, không gọi GitHub thật trong test; chạy thật trên một repo GitHub thử nghiệm riêng (không phải repo WorkHub) với factory Haiku: task → PR → review yêu cầu sửa → rework → merge.

Gộp thêm nếu còn thời gian: trang Agents trên UI, hot reload factory sau rollout (foreman nạp lại khi `ProposalRolledOut`).

Nên **dogfood** từ phase 2: dùng WorkHub để phát triển chính WorkHub.

---

## 9. Quyết định đã chốt (2026-11-24)

1. **UI**: React + TypeScript + shadcn/ui (thư mục `web/`, bắt đầu ở phase 3).
2. **Triển khai**: local một máy — Postgres trong Docker (`docker-compose.yml`) + binary Rust.
3. **Nguồn task**: task nội bộ WorkHub, tạo qua CLI `wh` (sau là UI). Từ phase 8 thêm issue GitHub có label (qua `gh` + polling, vẫn local-only).
4. **Sandbox**: git worktree mỗi agent session; từ phase 7 có thêm Docker trên worktree đó (chọn theo agent).

### Ghi chú triển khai event store
- Mọi lệnh append lấy một **advisory lock toàn cục** trong transaction → `global_seq` tăng đúng theo thứ tự commit, consumer đọc `global_seq > checkpoint` không bao giờ bỏ sót event. Đủ cho chạy local; khi cần throughput cao sẽ thay bằng cơ chế khác.
- Bảng `events` có trigger chặn UPDATE/DELETE.
- `factory_id`/`factory_version` trong `EventMeta` tạm là `Option` cho tới khi có `wh-factory` (phase 2).

### Ghi chú phase 1 (Runner)
- Chưa có aggregate `Run`: session gắn trực tiếp vào task qua `AgentDispatched.task_id`. Run sẽ do Foreman tạo ở phase 2.
- Runner chạy Claude Code với `--strict-mcp-config` (không nạp MCP cá nhân → tiết kiệm context), `--max-budget-usd` (chặn chi phí), `--no-session-persistence`; timeout do Runner tự kill process.
- `--max-turns` không có trong CLI hiện tại nên dùng budget + timeout để giới hạn.
- **Retry**: tối đa 2 lần chạy lại (tổng 3 lần) cho lỗi `retryable` (timeout, unknown); budget/env_setup không retry. Mỗi lần là session mới trên worktree sạch, `AgentDispatched` ghi `attempt` + `retry_of` → đo được retry rate. Task chỉ thấy một `StageEntered`/`StageExited`. Ở phase 2, chính sách retry sẽ chuyển vào `factory.yaml` do Foreman áp dụng.

### Ghi chú phase 2 (Foreman + factory)
- `factory_version` = sha256 (12 hex) của `factory.yaml` + toàn bộ prompt agent — đổi một chữ trong prompt là ra version mới.
- Mỗi task một branch `wh/task/<id>`; runner commit khi stage thành công → stage sau thấy code stage trước. Stage fail thì worktree bị xoá, thay đổi bị bỏ.
- Verdict: stage có `on_reject` bắt buộc kết thúc bằng `VERDICT: APPROVE|REJECT`; thiếu verdict = stage failed → blocked.
- Chính sách: thành công → gate (nếu có) hoặc stage kế / hoàn thành; REJECT → `on_reject` kèm feedback, quá `max_rework_loops` → blocked; failed (sau retry) → blocked; gate reject → chạy lại chính stage đó với comment.
- Khôi phục: foreman khởi động sẽ block task đang dở `StageEntered` (lý do `interrupted`) và fail session mồ côi; `wh task resume` chạy lại đúng stage đó.
- Chạy thật trên repo demo (Haiku, $0.029 cho 7 session) phát hiện vấn đề quy trình đầu tiên: agent implement thiếu quyền `chmod` (`acceptEdits`, không có `allowed_tools`) nên review reject liên tục tới khi chạm giới hạn — đúng loại dữ liệu mà improver (phase 5) sẽ dùng.

### Ghi chú phase 3 (API + SSE + UI)
- `wh serve` = binary "workhubd" của MVP: một process chạy API (axum) + projections, thêm `--foreman` để chạy luôn pipeline; phục vụ UI đã build từ `web/dist`. Mặc định chỉ bind `127.0.0.1:7070`, **không có auth** (local-only), lệnh từ UI ghi actor là `$USER` của server.
- Lệnh của người (create / gate / resume / cancel) chuyển từ CLI vào `wh_api::commands`, CLI và API dùng chung → cùng validate, cùng `ExpectedVersion::Exact` (quyết định trên state cũ → 409 thay vì ghi đè).
- Đọc: list/metrics lấy từ projection (`wh_metrics::queries`: tasks + cost, sessions, totals, daily, stage stats). Timeline event của task/session đọc thẳng stream (nguồn sự thật, không cần projection riêng). Chưa thêm bảng read-model mới: `task_cycle_times`/`stage_stats` trong §5.4 hiện là SQL trên `tasks_view` + `session_facts`; tách thành projection khi dữ liệu lớn.
- **Update & restart từ UI** (`wh_api::system`, chỉ khi không `--auth`, tắt bằng `--no-self-update`; production vẫn dùng `deploy/deploy.sh`): server nhớ binary đang chạy (phải nằm trong `<repo>/target/`, repo = thư mục làm việc) và tham số khởi động. `POST /api/system/update` chạy nền: kiểm tra repo đang ở `main` và sạch → `git fetch origin main` + `git merge --ff-only` → `cargo build --bin wh` (cùng profile) → `npm install` (chỉ khi lock đổi hoặc chưa có `node_modules`) + `npm run build` → `wh db migrate` bằng binary mới → **drain** → `exec` binary mới (cùng pid, cùng tham số). Drain (`wh_core::Drain`): foreman ngừng xử lý event mới (giữ event trong `handle`, không checkpoint, nên sau restart được giao lại) và chờ các stage run đã nhận chạy xong; nút "Restart now" bỏ qua việc chờ (stage bị ngắt thì `recover_interrupted` block như cũ). Scorer, improver và bench worker không tham gia drain: lượt đang chạy bị ngắt và được recovery của chúng xử lý. Lỗi ở bước nào thì dừng, server cũ chạy tiếp, log từng bước ở `GET /api/system`. `boot_id` đổi mỗi lần khởi động: tab bấm update tự reload, tab khác hiện toast "Reload". `index.html` trả `Cache-Control: no-cache` (asset có hash thì `immutable`) để reload luôn lấy UI mới.
- SSE `/api/events/stream`: một task LISTEN `wh_events` cập nhật `watch<head_seq>`; mỗi client giữ cursor riêng và tự `read_all(cursor)` → client chậm không mất event, lỡ NOTIFY chỉ trễ tối đa 5s. Hỗ trợ `Last-Event-ID` (EventSource tự resume), `?after=`, `?task=` (lọc theo correlation id).
- UI: React 19 + Vite + Tailwind v4 + shadcn/ui (radix-nova), TanStack Query; một EventSource cho cả app, mỗi event invalidate query liên quan (debounce 350ms để projection trong cùng process kịp cập nhật), polling 30s chỉ là lưới an toàn. Dev: `npm run dev` (proxy `/api` → 7070).

### Ghi chú phase 4 (Scorers)
- Crate `wh-scorer`: `ScorerService` là consumer (`scorer:<factory>`) chạy cùng foreman (`wh foreman`, `wh serve --foreman`; tắt bằng `--no-scorers`) hoặc riêng (`wh scorer`). Chỉ chấm session của task thuộc đúng factory (tên agent chỉ có nghĩa trong factory).
- **Judge**: dùng lại adapter Claude Code (`AgentRuntime`) với `--tools ""` (không tool, chạy trong thư mục tạm), model mặc định Haiku, `--max-budget-usd` theo scorer. Input: rubric + task + prompt agent + câu trả lời cuối + `git show` commit của session + transcript rút gọn (text, tool call, lỗi tool). Judge phải kết thúc bằng JSON `{"score", "classification", "rationale"}`; `pass = score >= pass_threshold` do WorkHub tính (không để model quyết). Không parse được → `ScoreFailed`, cost vẫn tính vào scorer cost. Transcript judge ở `transcripts/score-<id>.jsonl`.
- **Exactly-once**: score id tự động = UUIDv5(session, scorer); `ScoreStarted` append với `NoStream` → redelivery/hai process cùng chạy chỉ chấm một lần. Sampling cũng xác định theo id đó nên ổn định khi replay.
- **Không chấm lại lịch sử**: lần đầu consumer chạy, checkpoint được đặt ở head của log (bật scorer không tốn tiền cho mọi session cũ). Chấm session cũ / sau khi sửa rubric: `wh score session <id> [--scorer X]` (score mới, `manual = true`, bỏ qua sampling).
- **Khôi phục**: khởi động sẽ đánh `ScoreFailed` cho score còn ở `ScoreStarted` (process trước chết giữa chừng).
- Read model `score_results` (projection mới, rebuild được). Query: `scorer_stats` (pass rate all-time + 7 ngày, lỗi, cost), `scorer_stats_by_version` (pass rate theo `factory_version` của **session được chấm**, tín hiệu trước/sau cho improver phase 5), totals dashboard có `scorer_cost_usd` (tách khỏi spend của agent).
- API: `/api/scorers`, `/api/scores?scorer&task&session&failing`, scores trong task/session detail, `scorers` trong `/api/factory`. CLI: `wh scores [--scorer] [--failing]`, `wh stats` có bảng scorer.
- Kiểm chứng thật: chấm một session cũ bằng Haiku, $0.0013/lần, judge chạy với `tools: []`.

### Ghi chú phase 5 (Self-improvement)
- Crate `wh-improver`. Aggregate **Proposal** (`proposal-<id>`): mỗi lần improver chạy là một stream, kể cả khi không đề xuất gì (`ImprovementSkipped`) hoặc lỗi (`ImprovementFailed`), để cost và approval rate của chính improver đo được.
- **Yêu cầu chạy**: chỉ có một con đường là event `ImprovementRequested`. Người gọi `wh improve`, nút "Run improver" (API `POST /api/proposals`) hoặc `tick()` của improver (5 phút/lần) đều tạo event này. Lần chạy tự động có id xác định (`ProposalId::for_key`) và append với `NoStream`: trigger tính theo `(trigger, factory_version)` nên chỉ bắn một lần mỗi version (rollout là "nạp lại" trigger); schedule tính theo slot `interval_hours` và chỉ chạy khi có ≥ `min_sessions` session mới kể từ lần chạy trước. Không tự chạy khi đã có `max_open_proposals` proposal đang chờ/chạy/chờ duyệt. Lịch dùng `interval_hours` thay cho cron (khác với bản thiết kế ban đầu) để khỏi phải parse cron.
- **At most once**: consumer `improver:<factory>` claim request bằng `ImprovementStarted` với `Exact(1)`. Khởi động sẽ đánh `ImprovementFailed` cho run kẹt ở `Started` và chạy lại các request còn chờ. Improver chạy tuần tự (semaphore 1), vì mỗi lần cần thấy kết quả lần trước.
- **Observe** (`observe.rs`): metrics theo version và theo (version, stage) từ `session_facts` (có thêm cột `stage_outcome` lấy từ `StageExited` → reject rate), lỗi theo `failure_class` kèm message mẫu, kết quả scorer fail kèm rationale, feedback dạng text đọc thẳng từ task stream (review REJECT, gate bị từ chối, task blocked, comment khi resume), 10 proposal gần nhất kèm comment của reviewer (để không đề xuất lại ý đã bị từ chối), và tối đa 4 transcript rút gọn của session xấu. `wh improve --dry-run` in đúng báo cáo này, không tốn tiền.
- **Propose**: Claude Code (`acceptEdits`) chạy trong git worktree của repo chứa factory, trên branch `wh/proposal/<id>` tạo từ HEAD. Agent chỉ được sửa file trong thư mục của factory.yaml. Sau đó WorkHub kiểm tra lần lượt: phải có JSON trả lời (`title/rationale/expected_impact/evidence` hoặc `no_proposal`), không có file nào ngoài thư mục, `Factory::load` trên worktree phải hợp lệ, và `factory_version` phải đổi. Đạt hết mới commit và ghi `ProposalCreated` kèm diff + version dự kiến. Không đạt thì ghi `ImprovementFailed` (cost vẫn tính) và xoá branch. Worktree của checkout chính không bị đụng tới.
- **Review / Rollout**: `wh proposal approve|reject|apply`, hoặc UI. Từ chối bắt buộc phải có comment. `apply` cherry-pick commit lên branch hiện tại của repo factory: từ chối nếu các file liên quan đang có thay đổi chưa commit, abort nếu conflict. Sau đó nạp lại factory và ghi `ProposalRolledOut{factory_version}`. Merge tay cũng được: khi improver khởi động/tick mà factory đang nạp có đúng version dự kiến thì tự ghi rollout. Foreman đang chạy vẫn giữ factory cũ cho tới khi restart (chưa có hot reload).
  - Factory có `github:`: `apply` (CLI/API/MCP, qua `wh_github::proposal::apply_proposal`) **không** cherry-pick mà push `wh/proposal/<id>` và mở PR (`ProposalPrOpened{pr_url}`, status vẫn `approved`). Lý do: commit cherry-pick nằm ở `main` local không bao giờ được push, `main` local tách khỏi `origin/main` và self-update (chỉ fast-forward) hỏng. PR đi qua CI như mọi thay đổi khác; merge + update xong thì `detect_rollouts` ghi rollout. `--cherry-pick` để dùng cách cũ. Self-update cũng kiểm tra trước: `main` có commit local mà `origin/main` không có trong khi `origin/main` đã có commit mới → báo chặn kèm danh sách commit thay vì fail ở bước pull.
- **Measure**: `wh_metrics::proposals::version_stats` (fail%, reject%, retries, avg cost, p50, tool err%, scorer pass% theo `factory_version`), `wh versions`, bảng version trên UI kèm delta so với version trước, trang proposal hiện before (base version) → after (version đã rollout).
- Pool kết nối của CLI tăng lên 20, vì mỗi consumer chạy liên tục (4 projection, SSE, foreman, scorer, improver) giữ một connection LISTEN. Với 5 connection như trước, khi thêm projection thứ tư API đã bị treo khoảng 30s.
- Kiểm chứng thật: chạy improver bằng Haiku ($0.008, 27s) trên dữ liệu thật của task demo ở phase 2. Nó chẩn đoán đúng nguyên nhân (3 lần review REJECT vì `greet.sh` thiếu quyền thực thi, rồi task bị block ở rework limit), thêm đúng một dòng vào `agents/implementation.md`, trích 3 session làm evidence, và tự nói rõ là không nới quyền tool.

### Ghi chú phase 6 (Benchmarks)
- Lộ trình gốc gộp nhiều thứ vào phase 6 (benchmarks, GitHub/Slack/Linear, Docker sandbox, NATS). Phase này chỉ làm **benchmarks**, vì nó khép vòng tự cải tiến: đánh giá proposal trước khi rollout. Tích hợp ngoài, Docker và NATS chuyển sang phase 7 (GitHub/Slack trái với quyết định local-only; NATS chưa cần khi chạy một máy).
- Crate `wh-bench`. **Suite** (`benchmarks/*.yaml`) gồm: `factory` (đường dẫn tương đối tới factory.yaml), `max_cost_usd` (hết tiền thì không bắt đầu case mới), và danh sách `cases`. Mỗi case có `title/body`, nơi agent làm việc và `check`. Nơi làm việc là một trong ba: repo của factory (có thể kèm `base_ref`), một `repo` khác, hoặc một `fixture` (thư mục được copy thành git repo một commit mới cho mỗi lần chạy case). Suite nằm **ngoài** `factory/` vì improver chỉ được sửa factory, không được sửa thước đo.
- **Check**: lệnh `sh -c` chạy trên checkout của branch task sau khi task `done`, exit 0 = pass, có timeout. Có biến môi trường `WH_BENCH_SUITE_DIR` và `WH_BENCH_CASE`, nên test có thể nằm trong `benchmarks/checks/`, chỗ agent không thấy và không sửa được. `suite_version` = sha256 của file suite + fixture + `checks/`. Hai run chỉ "comparable" khi cùng file suite và cùng version.
- **Biến thể**: factory của suite tại một git ref, được checkout vào worktree detached (`<data>/bench/<run>/factory`) rồi `Factory::load`. Với proposal, `--proposal <id>` (hoặc nút trên UI) chạy hai run: `commit^` (label `base`) và `commit` (label `proposal`).
- **Chạy**: mỗi case là một task thật (`TaskCreated.benchmark = {run, case, repo, base_ref}`, `source = benchmark`), được một `Foreman::for_benchmark(run)` lái inline bằng `drive()`. Gate được duyệt tự động (vẫn ghi `GateRequested` + `GateDecided` với reviewer `benchmark`), vì benchmark đo agent chứ không đo độ trễ của người. Foreman live bỏ qua task benchmark và ngược lại (`Scope`). Cost/số session của case đọc thẳng từ log theo `correlation_id`.
- **Cách ly metrics**: `AgentDispatched.benchmark` → cột `benchmark_run` trên `session_facts` và `tasks_view`. Dashboard, stats, `version_stats`, observation và trigger của improver đều lọc `benchmark_run IS NULL`. Scorer không chấm session benchmark. Danh sách task cũng ẩn chúng, nhưng trang task/session vẫn mở được.
- **At most once / khôi phục**: giống improver. `BenchmarkRequested` (CLI/API) được claim bằng `BenchmarkStarted` ở `Exact(1)`. `wh bench run` ghi cả hai event trong một lần append rồi chạy luôn, nên daemon không giành được run đó. `BenchmarkStarted.pid` cho phép phần khôi phục lúc khởi động bỏ qua run của một process vẫn còn sống (`kill -0`). Run mồ côi bị đánh `BenchmarkFailed`, task đang dở bị block. Worker chạy tuần tự từng run một (semaphore 1), vì run dài, tốn tiền, và chạy song song sẽ làm sai lệch thời gian đo.
- Read model `benchmark_runs` + `benchmark_cases` (`wh_metrics::benchmarks`: `runs`, `run`, `cases`, `case_stats`, `compare`). CLI: `wh bench suites|run|runs|show|compare|worker`. Worker chạy trong `wh foreman` / `wh serve --foreman` (tắt bằng `--no-bench`). API: `GET/POST /api/benchmarks`, `/api/benchmarks/suites`, `/api/benchmarks/{id}`, `/api/benchmarks/compare?a&b`. Từ API chỉ chạy được suite nằm trong `--bench-dir`.
- Kiểm chứng thật (factory demo dùng Haiku, suite `smoke` có 2 case shell với check ẩn): bản factory tốt pass 2/2 với $0.014–0.016 mỗi run. Bản có prompt implement bị làm tệ đi (chỉ mô tả, không sửa file) được chạy qua `--ref HEAD`, rồi `wh bench compare` đặt hai bản cạnh nhau theo từng case.

### Ghi chú phase 7 (Docker sandbox)
- Phase 7 chỉ làm **Docker sandbox**. GitHub/Slack/Linear vẫn trái với quyết định local-only, còn NATS chưa cần khi chạy một máy, nên cả hai chuyển sang phase 8.
- **Mô hình**: worktree vẫn được tạo và commit **trên host** như cũ (branch task chung, commit khi stage thành công). Docker chỉ thay process chạy agent: `docker run --rm --init --pull never` với worktree mount **đúng đường dẫn như trên host** (rw). Git dir chung của repo mount **read-only**, còn git dir riêng của worktree (`.git/worktrees/<n>`, chứa index/HEAD) mount rw. Nhờ vậy agent đọc được `git log/diff/show/status`, nhưng không ghi được object hay ref, tức chỉ WorkHub commit. Container chạy bằng uid:gid của chủ worktree (file agent ghi ra vẫn thuộc user), với `--cap-drop ALL`, `no-new-privileges`, label `workhub.session=<id>`, tên `wh-<session>`.
- **Cấu hình** (`wh-factory`): `sandbox:` nằm trong `defaults` hoặc trên từng agent, và block của agent **thay thế cả block** mặc định (không merge từng field). Các field: `kind: worktree|docker`, `image` (mặc định `workhub-agent:latest`), `network` (mặc định `bridge`, vì agent cần gọi API; dùng `host` nếu cần Postgres trên localhost), `cpus`, `memory`, `pids_limit`, `env` (**tên** biến lấy từ host, truyền bằng `-e NAME` nên giá trị không lọt vào command line hay event), `volumes` (`host:container[:ro|rw]`, `~/` và đường dẫn tương đối theo file factory được resolve khi load), `copy_credentials`. Sandbox nằm trong yaml nên đổi sandbox cũng ra `factory_version` mới, và so sánh trước/sau hay benchmark được như mọi thay đổi khác.
- **Auth**: `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL` luôn được truyền theo tên nếu có trên host. Nếu không có biến auth nào và `copy_credentials` (mặc định bật), `~/.claude/.credentials.json` được **copy** vào home tạm của session (`<data>/sandbox-home/<session>`, mount làm `/home/wh`), và thư mục này bị xoá ngay khi session xong. Cách khuyến nghị là token dài hạn từ `claude setup-token` đặt trong `CLAUDE_CODE_OAUTH_TOKEN`.
- **Temp dir**: Docker tạo các thư mục cha còn thiếu của bind mount với owner root. Khi chạy thật, repo nằm dưới `/tmp/claude-1000/...` sinh ra `/tmp/claude-1000` thuộc root trong container, và Claude Code từ chối dùng thư mục đó làm temp dir. Vì vậy `TMPDIR`/`CLAUDE_CODE_TMPDIR` được trỏ vào `/home/wh/.tmp`.
- **Lỗi và dọn dẹp**: volume không tồn tại hay đường dẫn có `:` bị bắt trước khi chạy và ghi `env_setup`. Docker exit 125 (không có image, daemon lỗi) hoặc 126/127 (thiếu `claude` trong image) cũng là `env_setup`, không retry. Kill client `docker run` không dừng được container, nên khi timeout runner `docker rm -f` container, và một guard `Drop` làm việc tương tự khi future bị huỷ. Foreman khởi động lại (`recover_interrupted`) cũng xoá container của session mồ côi. `wh sandbox prune` dọn container và sandbox home của session không còn chạy.
- **Event / metrics**: `AgentSessionStarted.sandbox` (`#[serde(default)]`, event cũ = worktree) ghi lại toàn bộ cấu hình sandbox. Cột `session_facts.sandbox` (`worktree` | `docker:<image>`, migration 0009) hiện trên session sheet, còn trang Factory hiện sandbox của từng agent. Thêm `build.rs` cho `wh-eventstore` để migration mới làm `MIGRATOR` build lại.
- **Image**: `docker/agent.Dockerfile` (node 22 slim + git, ripgrep, jq + Claude Code từ npm). `wh sandbox build` pin Claude Code theo đúng `claude --version` của host. Factory nào cần toolchain thì `FROM workhub-agent:latest` rồi khai báo image riêng. Factory dogfood của WorkHub vẫn chạy worktree, vì agent cần cargo + Postgres; muốn dùng Docker thì cần image có Rust, `network: host` và volume cache cargo.
- **Chọn permission**: container là ranh giới, nên agent trong Docker có thể dùng `permission_mode: bypassPermissions` (đã thử: chạy bằng uid thường, không phải root). Lần chạy benchmark thật với `acceptEdits` cho thấy mọi tool error đều là bị từ chối quyền, không có lỗi nào do sandbox. Lưu ý improver được sửa `sandbox:` (nằm trong factory) như mọi setting khác, nên người duyệt cần xem kỹ proposal nới `network`/`volumes`.
- CLI: `wh run --docker [--image] [--network]`, `wh sandbox build|check [--factory] [--smoke]|ps|prune [--force]`. `check --smoke` chạy một session Haiku thật (~$0.002) theo đúng đường đi của runner (worktree → `docker::prepare` → Claude Code trong container), rồi kiểm tra agent đọc được repo, ghi được file và file thuộc đúng user. Session này không ghi event.
- Kiểm chứng thật: `wh sandbox check --smoke` pass ($0.0018). `wh run --docker` (Haiku) sửa `greet.sh`, file thuộc user, container và home đều bị xoá. Timeout 1 phút: container bị xoá, lỗi `timeout`. Image không tồn tại: `env_setup`, không retry. Benchmark `smoke` trên factory demo với mọi agent trong Docker (`memory: 2g`, `pids_limit: 512`) pass 2/2 với $0.012, reviewer đọc được `git diff HEAD~1` từ git dir read-only.

### Ghi chú phase 8 (GitHub, local-only)
- Crate mới `wh-github`. Mọi thứ đi qua `gh` và `git` (timeout 120s, `GH_PROMPT_DISABLED`), không webhook, không mở port. Lỗi mang `FailureClass` (`env_setup` khi thiếu `gh`/chưa login/remote không phải GitHub, `infra` khi gh/push lỗi) và được ghi vào lý do block, ví dụ `ship failed [infra] ...`.
- **Cấu hình** (`github:` trong factory.yaml, opt-in, nằm trong yaml nên thuộc `factory_version`): `repo` (mặc định parse từ URL của remote), `remote` (`origin`), `base` (mặc định branch mặc định của repo), `draft`, `labels`, `poll_interval_sec` (60, tối thiểu 5), `ship_gate`, `rework_stage` (mặc định: target `on_reject` đầu tiên, không có thì stage đầu), `issues: { label (workhub), comment }`. Khi có `github:`, id stage `ship` bị cấm (đó là stage giả cho gate/block lúc ship).
- **Ship** là một `Action::Ship` của `decide` (pure): sau stage cuối (và gate của stage đó), `ship_gate` nếu có thì `GateRequested{stage: "ship"}`, không thì ship luôn. Foreman (không phải agent) chạy `wh_github::ship` ngay trong handler: `git push <remote> refs/heads/wh/task/<id>` (không force), `gh pr list --head` để tìm PR đang mở, không có mới `gh pr create --body-file -`. PR body gồm body của task, `Closes #N` nếu task đến từ issue cùng repo, summary thành công mới nhất của từng stage (trong `<details>`), và id task. Lỗi → `TaskBlocked{stage: "ship"}`; `wh task resume` (hoặc chọn "ship" trên UI) ship lại mà không chạy lại stage nào. `wh task ship` ship tay (task blocked/done, ví dụ task đã xong trước khi bật GitHub). Benchmark không bao giờ ship (`decide` kiểm tra `state.benchmark`).
- **Trạng thái**: thêm `TaskStatus::Shipped` (UI: "PR open") = chờ review/CI/merge. `PrMerged` → `Done` (không có `TaskCompleted`), `PrClosed` → `Blocked`. `TaskState` có `pr`, `pr_rework_loops`, `external_ref`, `pr_feedback`.
- **Theo dõi PR**: `GithubService` (chạy trong `wh foreman` / `wh serve --foreman`, tắt bằng `--no-github`; `wh github sync` chạy một lần) lấy task có `pr_state = 'open'` từ `tasks_view`, `gh pr view --json state,mergedAt,mergedBy,closedAt,headRefOid,reviews,statusCheckRollup`, rồi so với cái đã ghi bằng cách fold stream task (`poll::Seen`: id review, commit đã có kết quả check, đã đóng). Phần so sánh (`poll::observe`) là pure và có unit test. Check chỉ được ghi khi **mọi** check của head commit đã xong (check run `COMPLETED`, status context khác `PENDING`), một lần mỗi commit. Review `CHANGES_REQUESTED` lấy thêm comment inline (`gh api .../reviews` để đổi node id ra id số, rồi `.../reviews/<id>/comments`). Check fail của GitHub Actions lấy thêm 4000 ký tự cuối của `gh run view <run> --log-failed`. Tất cả event mới của một lần poll được append **một lần** với `Exact(version)`, nên foreman chỉ thấy head: merge trong cùng lần poll với CI fail không gây rework.
- **Rework từ PR**: fold chỉ gom feedback (`pr_feedback`) khi task đang `Shipped`, và với check thì chỉ khi `commit` trùng commit vừa push. Feedback đến trong lúc đang rework bị bỏ qua (nó nói về bản push cũ, người review có thể yêu cầu lại), và bị xoá khi `TaskShipped`. `decide` trên `PrReviewed`/`PrChecksCompleted` khi có feedback → chạy `rework_stage` với toàn bộ feedback của lần poll đó, giới hạn `max_rework_loops` nhưng đếm riêng (`pr_rework_loops`, = `StageEntered` khi đang `Shipped`), vượt thì block. Sau rework pipeline chạy tiếp như thường rồi ship lại: push lên cùng branch, tìm thấy PR cũ, `TaskShipped{created: false}`.
- **Conflict với base**: poller đọc thêm `mergeable`, `mergeStateStatus`, `baseRefName`. Chỉ `mergeable = CONFLICTING` mới kích hoạt (`UNKNOWN` bỏ qua vì GitHub tính lười; `mergeStateStatus` không dùng để quyết định). `PrConflicted{base, commit}` được ghi một lần cho mỗi head commit, cùng lần append `Exact(version)` với các event PR khác, và chỉ khi task đang `Shipped` và head đúng bằng commit vừa push (nên một lần bị bỏ qua không đánh dấu commit là đã thấy). `github.conflict_gate` (tuỳ chọn) khiến foreman xin gate trên stage giả `conflict` (id bị cấm như `ship`): duyệt thì merge, từ chối thì `TaskBlocked{stage: "conflict"}`; resume một task như vậy được coi là duyệt. Sau đó `Action::ResolveConflict` chạy `rework_stage` với `RunSpec.merge`: WorkHub `git fetch <remote> <base>` rồi `git merge --no-ff --no-commit FETCH_HEAD` trong worktree của stage (không rebase, vì ship không bao giờ force push). Prompt có danh sách file conflict và các đoạn marker (giới hạn kích thước). Agent không có thêm quyền mạng hay ghi git; WorkHub commit merge khi session thành công, và session fail (`agent_gave_up`) nếu còn marker. Fetch/merge lỗi không phải do conflict → `env_setup`. Conflict đang chờ (`TaskState.conflict`) giữ đến khi stage merge thành công, nên resume sau lỗi sẽ merge lại; vòng này tính vào `pr_rework_loops`. Giới hạn: conflict kiểu xoá/sửa hoặc file binary agent có thể không xử lý được (block hoặc để review bắt); `tasks_view.pr_rework_loops` có thể đếm nhầm vào `rework_loops` khi resume sau một stage merge lỗi.
- **Khác bản kế hoạch**: không có event `HumanInterventionRecorded` riêng. Mỗi `PrReviewed` đã là một lần người can thiệp, nên đếm thẳng (`tasks_view.pr_reviews`, `changes_requested`).
- **Issue → task**: `gh issue list --label <label> --state open`, task id = UUIDv5 của `github:<owner/name>#<n>` (`TaskId::for_external`), `TaskCreated{source: github, external_ref}` append với `NoStream` nên poll lại không tạo trùng. `issues.comment: true` thì comment id task lên issue (chỉ khi vừa tạo task).
- **Metrics**: migration 0010 thêm vào `tasks_view` `external_ref, pr_url, pr_number, pr_state, shipped_at` (lần ship đầu), `first_review_at, merged_at, pr_reviews, changes_requested, ci_failures, pr_rework_loops`. `queries::cycle_times` cho kickoff→PR, PR→first review, first review→merge, kickoff→merge (p50/p95), tỉ lệ PR bị yêu cầu sửa / CI fail; trả trong `/api/dashboard` (`cycle`). Improver: observation thêm review của người (body + comment inline), CI fail (tên check + đuôi log) và PR bị đóng; trigger mới `pr_changes_requested_rate` (không có `stage`/`scorer`, cần `github:`, mẫu = task đã ship có session ở version hiện tại, ngưỡng mẫu vẫn là `min_sessions`).
- **UI/CLI/API**: link PR + trạng thái trên Runs (filter "PR open"), Run detail có bước `ship → merge` trên pipeline strip, thẻ Pull request (review, CI, merge theo thời gian), gate ship có mô tả riêng, resume chọn được "ship". Dashboard có thẻ Pull requests (chỉ hiện khi đã có task ship). Trang Factory hiện bước ship. `/api/factory` có `github`, task state có `pr`, `pr_rework_loops`, `external_ref`. CLI: `wh github check|sync`, `wh task ship`, `--no-github`, `--gh-bin`/`WH_GH_BIN`; `wh task list/show`, `wh factory` hiện PR/cấu hình GitHub.
- **Kiểm chứng**: `crates/wh-foreman/tests/github.rs` chạy foreman + runner giả với một script `gh` giả (trả JSON từ file, ghi log lệnh) và một bare repo làm remote: issue → task (không trùng, có comment) → pipeline → push + PR (`Closes #12`, label) → cùng một lần poll có review yêu cầu sửa (kèm comment inline) và CI fail (kèm log) → một lần rework nhận cả hai → push lên cùng PR → merge → `done`, projection và cycle time đúng. Thêm test ship gate + `gh pr create` lỗi → block ở `ship` → resume ship lại không chạy lại stage, và PR bị đóng → block, không poll nữa.
- **Chạy thật (2026-11-25)** trên repo private `thaibhoang/workhub-sandbox` (script `greet.sh`, `test.sh`, GitHub Actions có thêm bước `--help` mà issue không nói tới), factory Haiku implement → review: issue #1 → task (có comment lên issue) → PR #2 (`Closes #1`) sau 25s → CI fail ở bước `--help`, log lấy bằng `gh run view --log-failed` vào feedback → implement thêm `--help` → push lên cùng PR → CI pass → review dạng comment + squash merge → task `done`, issue tự đóng. Kickoff→merge 146s, 4 session, $0.014. Lần chạy này cho thấy log Actions có prefix `job/step`, timestamp và mã màu (`gh` in dạng chữ `^[[`), nên giờ được lọc bằng `poll::clean_actions_log` trước khi đưa cho agent. **Chưa kiểm chứng thật** luồng `CHANGES_REQUESTED`: GitHub không cho tác giả PR tự yêu cầu sửa, cần tài khoản thứ hai (luồng này đã có test với `gh` giả).
- Chưa làm (để sau): trang Agents, hot reload factory sau rollout.

### Ghi chú deploy (2026-11-25): lên server, có đăng nhập

- Khác quyết định "local-only, không auth" ở trên: WorkHub giờ chạy được sau một URL public (`workhub.buihoangthai.com`), với điều kiện bật đăng nhập. `wh serve` không có `--auth` thì từ chối bind địa chỉ không phải loopback.
- **Auth** (`wh-api/src/auth.rs`, migration 0011): bảng `users` (argon2id) và `auth_sessions` (chỉ lưu sha256 của token, hạn 30 ngày). Đây là dữ liệu thông tin đăng nhập, không phải read model, nên không suy ra từ event và `projections rebuild` không đụng tới. Cookie `wh_session` HttpOnly + SameSite=Strict, thêm Secure khi `--public-url` là https. Sai 5 lần trong 15 phút thì khoá theo IP (`--trust-proxy` lấy IP từ `X-Real-IP`, nginx đặt từ `CF-Connecting-IP`). Request ghi có `Origin` khác public URL, hoặc `Sec-Fetch-Site` khác `same-origin`, bị từ chối, vì SameSite coi các subdomain anh em là cùng site. Actor của lệnh từ UI là user đăng nhập, không còn là `$USER` của server. Quản lý user bằng `wh user add|passwd|remove|list`.
- **Hạ tầng** (`deploy/`): image nhiều stage (bookworm), compose project riêng có Postgres riêng, join vào network nginx sẵn có trên server, Cloudflare lo TLS. Agent chạy trong container app với sandbox worktree. Runbook: `deploy/README.md`.

### Ghi chú dogfood local (2026-11-26): WorkHub tự code WorkHub trên máy local

- Bỏ ý định chạy pipeline trên server prod: server (1 vCPU, 2 GB, không swap) không build và test nổi workspace Rust. Server chỉ còn chạy UI/API; agent chạy trên máy local (`wh foreman` hoặc `wh serve --foreman`).
- **Factory `workhub-dev`** giờ có `github:` (repo `thaibhoang/WorkHub`, base `main`, gate `ship-review` trước khi push, PR gắn label `workhub`, issue có label `workhub` thành task và được comment lại). `base_ref: main` là branch `main` local, nên cần `git pull` trước khi giao task. Bỏ `cargo fmt` khỏi `allowed_tools`: codebase chưa từng được rustfmt nên agent chạy fmt sẽ viết lại cả file.
- **CI** (`.github/workflows/ci.yml`): `cargo clippy -D warnings` + `cargo test` (Postgres service) và `npm run build` cho `web/`. Đây là check mà vòng rework của phase 8 đọc khi PR của agent fail. Không kiểm tra fmt (lý do như trên).
- **`env:` cho agent** (`defaults` hoặc từng agent, merge theo key, `~/` ở đầu giá trị = `$HOME/`): đặt vào process của agent (`AgentRequest.env`); với sandbox docker thì truyền vào container bằng tên (`-e NAME`), giá trị không xuất hiện trên command line. Nằm trong yaml nên thuộc `factory_version`. Factory dogfood dùng nó cho `CARGO_TARGET_DIR=~/.cache/workhub/cargo-target`: mỗi session có worktree mới, target dir chung giữ lại dependency đã build. Cargo băm path package tương đối với workspace root, nên các worktree khác nhau dùng chung artifact thay vì nhân bản.
- **Dọn dẹp** (`wh_foreman::cleanup`, `wh cleanup [--dry-run] [--grace-hours 24] [--cache-max-gb 30]`): xoá `worktrees/<session>` của session đã xong hoặc mồ côi sau thời gian grace (session chưa bao giờ kết thúc nhưng task của nó đã cancel/done/blocked cũng tính là mồ côi), `sandbox-home/<session>` của session đã xong ngay lập tức (có thể chứa bản copy credentials), `scorer-work/*` (grace tối thiểu 1 giờ) và `bench/<run>` của run đã xong sau grace (kèm `git worktree prune`), branch `wh/task/<id>` khi PR đã merge (ngay) hoặc task bị cancel (sau grace). Với factory có `github:`, branch trên remote (`github.remote`) cũng được xoá: PR đã merge thì xoá ngay; task bị cancel, hoặc PR bị đóng mà không merge, thì xoá sau grace (PR bị đóng vẫn giữ branch local, vì task đang blocked và có thể resume, lúc ship lại sẽ push lại). Xoá branch của task bị cancel mà PR còn mở sẽ làm GitHub đóng PR đó; commit người khác push thêm vào branch cũng mất khỏi remote (GitHub vẫn khôi phục được từ PR). Danh sách branch remote lấy từ `git ls-remote` nên lần xoá thất bại được thử lại ở lượt sau, branch đã bị xoá sẵn (GitHub tự xoá) không phải lỗi; sau đó chạy `git remote prune`. Chỉ xoá `wh/task/*`; `--dry-run` liệt kê dòng `remote-branch` mà không xoá. Ngoài ra, task xong local (không có PR), blocked hay đang mở thì không đụng tới branch. Cache build (mọi `CARGO_TARGET_DIR` trong `env` của agent) bị xoá khi vượt giới hạn và không có session nào đang chạy. Transcript được giữ. Foreman chạy janitor lúc khởi động, mỗi khi một task của nó done/cancelled (`Foreman::with_janitor` + `Notify`) và mỗi 30 phút; cấu hình qua `WH_CLEANUP_GRACE_HOURS`, `WH_CACHE_MAX_GB`, tắt bằng `WH_NO_CLEANUP=1`. Test: `crates/wh-foreman/tests/cleanup.rs`.
- **Database riêng cho mỗi task** (`task_database: { admin_url_env: WH_AGENT_DB_ADMIN_URL }`, `wh_foreman::task_db`): tên biến bắt buộc bắt đầu bằng `WH_AGENT_DB_`. Trước mỗi stage, Foreman tạo (nếu chưa có) `wh_task_<12 hex cuối của task id>` (12 hex đầu của UUIDv7 là timestamp, dễ trùng), chạy `MIGRATOR` **một lần** rồi đánh dấu ready (branch của task có thể đã thêm migration), và đặt `DATABASE_URL` cho session (factory `env:` thắng). Session cũng nhận `WH_DATA_DIR` tạm, để `wh cleanup` do agent chạy không xoá dữ liệu thật. Lỗi (thiếu biến, server chết, migrate hỏng) thì task bị block, không có session. Benchmark cũng vậy. **Sở hữu**: bảng `instance` (migration 0012) cho mỗi event store một uuid, ghi vào `COMMENT ON DATABASE`. Janitor chỉ drop database tên đúng `wh_task_<12 hex>` mang uuid của chính nó, khi task done/merged, cancelled quá grace, hoặc không còn task nào (`--dry-run` liệt kê). Nhờ vậy `cargo test` của agent không thể drop database thật. Đây là chống **tai nạn**, không phải ranh giới bảo mật: URL của task mang credentials admin. Cho phép `cargo run --bin wh:*` cũng cho phép `wh run`/`wh foreman`, tức agent có thể tự mở session tốn tiền trên database của nó, ngoài budget và metrics thật. Factory không có `task_database` thì test `#[sqlx::test]` của agent không có URL, trừ khi `env:` đặt. Test: `crates/wh-foreman/tests/task_db.rs`.

### Ghi chú tối ưu token (2026-11-27): factory gọn theo mô hình Osmani

- **Vấn đề**: 3 task chạy song song trên factory 5 stage chạm giới hạn 5 giờ của gói subscription. Số liệu 2 ngày (31 session): mỗi session tốn ~30k token context nền trước khi làm gì (system prompt + 24 tool definition + CLAUDE.md), và vì mỗi lượt gửi lại toàn bộ context, chi phí ≈ số lượt × độ lớn context. Session implement lớn nhất chạy 140 lượt, 3.9M token cache read. Lỗi limit bị xếp `unknown` nên bị retry ngay hai lần và làm phồng failure rate.
- **Pipeline 3 stage** (trước là 5): `spec` (Define + Plan của Osmani, gộp triage: chấm cỡ XS–XL, L/XL thì đề xuất chia task và chỉ spec phần đầu, liệt kê giả định cho người duyệt ở gate, plan theo lát dọc có lệnh kiểm tra) → `implement` (incremental implementation + test trước cho bug, bảng "rationalizations", rework chỉ sửa theo feedback từ `git diff main...HEAD`) → `code_review` (review năm trục + nhãn Critical/Important/Nit, gộp verify: tự chạy build/test/clippy và acceptance criteria). Không mượn các bước nặng token của Osmani (`/ship` fan-out persona, interview).
- **`tools:`** trong factory (`defaults` hoặc từng agent → `RunSpec.tools` → Claude Code `--tools`): factory dogfood chỉ cấp `Bash, Read, Edit, Write` (review: `Bash, Read`). Đo trên Haiku: context nền giảm từ 29.4k xuống 16.5k token mỗi lượt, và agent không còn mở subagent được.
- **`FailureClass::UsageLimit`**: thông báo "You've hit your … limit" / "usage limit" không retry, và bị loại khỏi failure rate của improver (observe) và `version_stats`.
- Prompt có mục "token discipline": không đọc lại CLAUDE.md (đã nằm trong context), tìm bằng `grep -n` rồi đọc theo đoạn, cắt output của cargo, test hẹp khi lặp và full suite một lần ở cuối, giữ `CARGO_TARGET_DIR` chung. `max_retries` 2 → 1, `max_rework_loops` 3 → 2.
