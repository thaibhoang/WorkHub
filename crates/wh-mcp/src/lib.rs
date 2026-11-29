//! `wh-mcp`: WorkHub as an MCP server, so a chat agent can do what a person does in
//! the UI or the CLI: read the state of tasks, sessions, proposals and benchmarks, and
//! act on them (create, start, approve, answer, cancel, ...).
//!
//! Every tool goes through the HTTP API router, called in-process (no network), so the
//! validation, the actor recorded on events and the response shapes are exactly the
//! API's. The router acts as one user, with `via` marking the channel
//! (`Actor::Human { via }`). Responses are trimmed ([`view`]) to fit a model's context.
//! Tools with heavy or hard-to-undo effects need a confirmation token ([`confirm`]).

pub mod confirm;
pub mod view;

use axum::{
    Router,
    body::Body,
    http::{Method, Request, header},
};
use http_body_util::BodyExt;
use rmcp::{
    ErrorData, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

pub use confirm::Confirmer;
use view::{BENCH_ROW, PROPOSAL_ROW, SESSION_ROW, TASK_ROW, compact, pick};

type ToolResult = Result<CallToolResult, ErrorData>;
type Out = Result<Value, String>;

pub const INSTRUCTIONS: &str = "WorkHub is an agent factory: each task runs through the stages of a factory \
pipeline (e.g. spec -> implement -> review), each stage run by a Claude agent session. Task statuses: \
draft (created, not started: start_task), open/running (agents at work on a stage), awaiting_gate (a human must \
approve_gate or reject_gate), awaiting_input (an agent asked questions: answer_questions), blocked (needs \
resume_task), shipped (pull request open, waiting for review/merge), done, cancelled. Tasks form a tree \
(parent/subtasks). Ids: the full UUID, or its first 8+ characters as tools show them. \
Start with 'overview' for what needs the user's attention. \
Some tools (cancel_task, resume_task, decide_proposal, apply_proposal, run_benchmark) first answer with \
needs_confirmation, an action summary and a confirm_token: show the action to the user and call the tool again \
with the same arguments plus confirm_token only after the user explicitly agrees. Never make up a token. \
Report what tools actually returned; reply in the user's language.";

/// The WorkHub MCP server.
#[derive(Clone)]
pub struct WorkHub {
    api: Router,
    confirm: Confirmer,
    tool_router: ToolRouter<Self>,
}

// ---------- parameters ----------

#[derive(Debug, Deserialize, Serialize, JsonSchema, Default)]
pub struct NoArgs {}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct DaysArgs {
    /// Window in days (default 30).
    pub days: Option<i32>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ListTasksArgs {
    /// Only this status: draft, open, running, awaiting_gate, awaiting_input, blocked, shipped, done, cancelled.
    pub status: Option<String>,
    /// Only tasks whose title contains this text (case-insensitive).
    pub query: Option<String>,
    /// Max rows (default 50).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct TreeArgs {
    /// Only the subtree below this task.
    pub root: Option<String>,
    /// Include done and cancelled tasks (default false).
    #[serde(default)]
    pub include_finished: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetTaskArgs {
    /// Task id (UUID or its first 8+ characters).
    pub task: String,
    /// How many of the latest events to include (default 15, max 200).
    pub events: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct CreateTaskArgs {
    /// Short title.
    pub title: String,
    /// What to do, in detail: the agents work from this.
    pub body: Option<String>,
    /// Make it a subtask of this task.
    pub parent: Option<String>,
    /// Start it right away (default false: a draft that waits for start_task).
    #[serde(default)]
    pub start: bool,
    /// With start: an autopilot agent decides its gates and questions instead of the user.
    #[serde(default)]
    pub autopilot: bool,
    /// With start: orchestrate it (an agent splits it into subtasks, runs them in order on autopilot, merges, completes it).
    #[serde(default)]
    pub orchestrate: bool,
    /// Run it through the factory pipeline (default true). false = a manual task agents never touch.
    pub pipeline: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct StartTaskArgs {
    /// Task id (a draft).
    pub task: String,
    /// Also start every draft subtask below it.
    #[serde(default)]
    pub subtree: bool,
    /// Autopilot: an agent decides gates and questions instead of the user.
    #[serde(default)]
    pub autopilot: bool,
    /// Orchestrate this task (not with subtree): an agent plans and creates its subtasks, starts them in dependency order on autopilot, and completes it when all are merged.
    #[serde(default)]
    pub orchestrate: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ApproveGateArgs {
    /// Task id (status awaiting_gate).
    pub task: String,
    /// Optional note for the record or the next agent.
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct RejectGateArgs {
    /// Task id (status awaiting_gate).
    pub task: String,
    /// Required: what the agent must change (it is sent back to rework).
    pub comment: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct AnswerItem {
    /// The exact text of one of the question's options, if picking one.
    pub option: Option<String>,
    /// Free-text answer (or extra detail alongside the option).
    pub text: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct AnswerArgs {
    /// Task id (status awaiting_input).
    pub task: String,
    /// One answer per pending question, in order (see get_task: state.pending_questions).
    pub answers: Vec<AnswerItem>,
    /// pending_questions.session from get_task, so newer questions are never answered by mistake.
    pub session: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct MoveTaskArgs {
    pub task: String,
    /// New parent task; omit or null to move it to the top level.
    pub parent: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct CancelTaskArgs {
    pub task: String,
    /// Why (recorded on the task).
    #[serde(default)]
    pub reason: String,
    /// From the needs_confirmation answer, after the user agreed.
    pub confirm_token: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ResumeTaskArgs {
    /// Task id (status blocked).
    pub task: String,
    /// Restart at this stage instead of the one it was blocked at.
    pub stage: Option<String>,
    /// Guidance for the agent.
    pub comment: Option<String>,
    /// From the needs_confirmation answer, after the user agreed.
    pub confirm_token: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SessionArg {
    /// Session id (UUID or its first 8+ characters).
    pub session: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct TranscriptArgs {
    /// Session id (UUID or its first 8+ characters).
    pub session: String,
    /// How many of the last steps to show (default 40, max 300).
    pub tail: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ListSessionsArgs {
    /// Max rows (default 30).
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ScoresArgs {
    /// Only this scorer id.
    pub scorer: Option<String>,
    /// Only scores of this task.
    pub task: Option<String>,
    /// Only failing scores.
    #[serde(default)]
    pub failing: bool,
    /// Max rows (default 30).
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ProposalsArgs {
    /// open | approved | rejected | rolled_out | failed | skipped | running | requested | inbox (open + approved not rolled out).
    pub status: Option<String>,
    /// Max rows (default 30).
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ProposalArg {
    /// Proposal id (UUID or its first 8+ characters).
    pub proposal: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ImproveArgs {
    /// What the improver should look at (optional).
    pub focus: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct DecideProposalArgs {
    pub proposal: String,
    pub approve: bool,
    /// Required to reject: the improver reads it next time.
    pub comment: Option<String>,
    /// From the needs_confirmation answer, after the user agreed.
    pub confirm_token: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ApplyProposalArgs {
    pub proposal: String,
    /// From the needs_confirmation answer, after the user agreed.
    pub confirm_token: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct BenchRunsArgs {
    /// Only runs of this suite.
    pub suite: Option<String>,
    /// Max rows (default 20).
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct BenchRunArg {
    /// Benchmark run id (UUID or its first 8+ characters).
    pub run: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct BenchCompareArgs {
    /// Baseline run id.
    pub a: String,
    /// Candidate run id.
    pub b: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct RunBenchmarkArgs {
    /// Suite key (see bench_suites).
    pub suite: String,
    /// Git ref of the factory to benchmark (default: current).
    pub git_ref: Option<String>,
    /// Benchmark a proposal: without git_ref, queues its base and its commit.
    pub proposal: Option<String>,
    /// Runs per case (1-20, default 1).
    pub repeat: Option<u32>,
    /// Only these case ids.
    #[serde(default)]
    pub cases: Vec<String>,
    /// From the needs_confirmation answer, after the user agreed.
    pub confirm_token: Option<String>,
}

// ---------- plumbing ----------

#[derive(Clone, Copy)]
enum Kind {
    Task,
    Session,
    Proposal,
    Bench,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Task => "task",
            Kind::Session => "session",
            Kind::Proposal => "proposal",
            Kind::Bench => "benchmark run",
        }
    }

    /// List path, id field, label field.
    fn list(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Kind::Task => ("/tasks?limit=1000", "task_id", "title"),
            Kind::Session => ("/sessions?limit=1000", "session_id", "agent"),
            Kind::Proposal => ("/proposals?limit=1000", "proposal_id", "title"),
            Kind::Bench => ("/benchmarks?limit=1000", "run_id", "suite"),
        }
    }

    fn stream_prefix(self) -> &'static str {
        match self {
            Kind::Task => "task-",
            Kind::Session => "session-",
            Kind::Proposal => "proposal-",
            Kind::Bench => "bench-",
        }
    }
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

fn text(v: Value) -> String {
    match v {
        Value::String(s) => s,
        v => v.to_string(),
    }
}

fn out(r: Out) -> ToolResult {
    Ok(match r {
        Ok(v) => CallToolResult::success(vec![ContentBlock::text(text(v))]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(e)]),
    })
}

fn rows(v: &Value, keys: &[&str]) -> Value {
    Value::Array(v.as_array().into_iter().flatten().map(|r| pick(r, keys)).collect())
}

impl WorkHub {
    /// A server acting through the API of `state` (its `auth` decides the user).
    pub fn new(state: wh_api::AppState, confirm: Confirmer) -> Self {
        Self { api: wh_api::api(state), confirm, tool_router: Self::tool_router() }
    }

    /// Serve MCP over stdin/stdout until the client disconnects.
    pub async fn serve_stdio(self) -> anyhow::Result<()> {
        use rmcp::ServiceExt;
        let running = self.serve(rmcp::transport::stdio()).await?;
        running.waiting().await?;
        Ok(())
    }

    /// Names of all tools (for tests and docs).
    pub fn tool_names(&self) -> Vec<String> {
        self.tool_router.list_all().into_iter().map(|t| t.name.to_string()).collect()
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Out {
        let mut req = Request::builder().method(method).uri(path);
        let body = match body {
            Some(b) => {
                req = req.header(header::CONTENT_TYPE, "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let req = req.body(body).map_err(|e| e.to_string())?;
        let res = match self.api.clone().oneshot(req).await {
            Ok(r) => r,
            Err(never) => match never {},
        };
        let status = res.status();
        let bytes = res.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
        let v: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        if status.is_success() {
            Ok(v)
        } else {
            Err(v["error"].as_str().map(str::to_owned).unwrap_or_else(|| format!("{status}: {v}")))
        }
    }

    async fn get(&self, path: &str) -> Out {
        self.call(Method::GET, path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> Out {
        self.call(Method::POST, path, Some(body)).await
    }

    /// A full id from a UUID, a stream id or a unique prefix of 4+ characters.
    async fn resolve(&self, raw: &str, kind: Kind) -> Result<String, String> {
        let lower = raw.trim().to_lowercase();
        let s = lower.strip_prefix(kind.stream_prefix()).unwrap_or(&lower);
        if uuid::Uuid::parse_str(s).is_ok() {
            return Ok(s.to_owned());
        }
        if s.len() < 4 || !s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err(format!("'{raw}' is not a {} id (a UUID or its first 8+ characters)", kind.name()));
        }
        let (path, field, label) = kind.list();
        let list = self.get(path).await?;
        let hits: Vec<&Value> =
            list.as_array().into_iter().flatten().filter(|r| r[field].as_str().is_some_and(|id| id.starts_with(s))).collect();
        match hits.as_slice() {
            [one] => Ok(one[field].as_str().unwrap_or_default().to_owned()),
            [] => Err(format!("no {} with id starting '{raw}'", kind.name())),
            many => Err(format!(
                "'{raw}' matches {} {}s, give more characters: {}",
                many.len(),
                kind.name(),
                many.iter()
                    .take(10)
                    .map(|r| format!("{} ({})", r[field].as_str().unwrap_or_default(), r[label].as_str().unwrap_or_default()))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    async fn opt_task(&self, raw: &Option<String>) -> Result<Option<String>, String> {
        match raw.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "null") {
            Some(r) => Ok(Some(self.resolve(r, Kind::Task).await?)),
            None => Ok(None),
        }
    }

    /// `None` when `token` confirms this call; otherwise the answer asking for confirmation.
    fn confirmation(&self, tool: &str, args: &Value, token: Option<&str>, state: &str, action: String) -> Option<Value> {
        if token.is_some_and(|t| self.confirm.check(t, tool, args, state)) {
            return None;
        }
        let note = if token.is_some() {
            "The token was invalid, expired, or the target changed since it was issued; this is a new one. "
        } else {
            ""
        };
        Some(json!({
            "needs_confirmation": true,
            "action": action,
            "confirm_token": self.confirm.issue(tool, args, state),
            "instructions": format!(
                "{note}Nothing was done. Show the action to the user; only if they explicitly agree, call {tool} again with the same arguments plus this confirm_token (valid {} minutes).",
                confirm::TTL_SECS / 60
            ),
        }))
    }

    async fn task_detail(&self, id: &str) -> Out {
        self.get(&format!("/tasks/{id}")).await
    }

    fn task_label(d: &Value) -> String {
        let st = &d["state"];
        let stage = st["stage"].as_str().map(|s| format!(" at stage '{s}'")).unwrap_or_default();
        format!("'{}' ({}{stage})", d["task"]["title"].as_str().unwrap_or("?"), st["status"].as_str().unwrap_or("?"))
    }

    async fn proposal_state(&self, id: &str) -> Result<(Value, String), String> {
        let d = self.get(&format!("/proposals/{id}")).await?;
        let state = format!("{}:{}", d["proposal"]["status"], d["events"].as_array().map_or(0, Vec::len));
        Ok((d, state))
    }
}

// ---------- tools ----------

#[tool_router]
impl WorkHub {
    #[tool(
        description = "What needs the user's attention now: tasks waiting at a gate, waiting for answers, blocked, running, shipped (PR open), drafts; proposals to review; running benchmarks; last 24h totals. Start here.",
        annotations(read_only_hint = true)
    )]
    async fn overview(&self, Parameters(_): Parameters<NoArgs>) -> ToolResult {
        out(async {
            let tasks = self.get("/tasks?limit=1000").await?;
            let all = tasks.as_array().cloned().unwrap_or_default();
            let mut counts = serde_json::Map::new();
            for t in &all {
                let s = t["status"].as_str().unwrap_or("?").to_owned();
                let n = counts.get(&s).and_then(Value::as_i64).unwrap_or(0) + 1;
                counts.insert(s, json!(n));
            }
            let small = ["task_id", "title", "current_stage", "blocked_reason", "pr_url", "autopilot", "updated_at"];
            let group = |status: &str, max: usize| -> Value {
                Value::Array(all.iter().filter(|t| t["status"] == status).take(max).map(|t| pick(t, &small)).collect())
            };
            let inbox = self.get("/proposals?status=inbox&limit=20").await?;
            let bench = self.get("/benchmarks?limit=20").await?;
            let active_bench: Vec<Value> = bench
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| matches!(r["status"].as_str(), Some("requested" | "running")))
                .map(|r| pick(r, BENCH_ROW))
                .collect();
            let today = self.get("/dashboard?days=1").await?;
            Ok(compact(
                json!({
                    "counts_by_status": counts,
                    "awaiting_gate": group("awaiting_gate", 30),
                    "awaiting_input": group("awaiting_input", 30),
                    "blocked": group("blocked", 30),
                    "running": group("running", 30),
                    "shipped": group("shipped", 30),
                    "drafts": group("draft", 15),
                    "proposals_to_review": rows(&inbox, &["proposal_id", "status", "title", "requested_at"]),
                    "benchmarks_active": active_bench,
                    "last_24h": today["totals"],
                }),
                400,
                30,
            ))
        }
        .await)
    }

    #[tool(description = "List tasks, newest first, optionally by status or title text.", annotations(read_only_hint = true))]
    async fn list_tasks(&self, Parameters(p): Parameters<ListTasksArgs>) -> ToolResult {
        out(async {
            let status = p.status.as_deref().filter(|s| !s.is_empty()).map(|s| format!("&status={}", enc(s))).unwrap_or_default();
            let tasks = self.get(&format!("/tasks?limit=1000{status}")).await?;
            let q = p.query.as_deref().map(str::to_lowercase).filter(|q| !q.is_empty());
            let limit = p.limit.unwrap_or(50).clamp(1, 500);
            let list: Vec<Value> = tasks
                .as_array()
                .into_iter()
                .flatten()
                .filter(|t| q.as_ref().is_none_or(|q| t["title"].as_str().unwrap_or_default().to_lowercase().contains(q)))
                .take(limit)
                .map(|t| pick(t, TASK_ROW))
                .collect();
            Ok(compact(Value::Array(list), 300, 500))
        }
        .await)
    }

    #[tool(description = "Tasks as a tree (parents and subtasks) with status and stage.", annotations(read_only_hint = true))]
    async fn task_tree(&self, Parameters(p): Parameters<TreeArgs>) -> ToolResult {
        out(async {
            let root = self.opt_task(&p.root).await?;
            let tasks = self.get("/tasks?limit=1000").await?;
            let list: Vec<Value> = tasks
                .as_array()
                .into_iter()
                .flatten()
                .filter(|t| p.include_finished || root.is_some() || !matches!(t["status"].as_str(), Some("done" | "cancelled")))
                .cloned()
                .collect();
            Ok(Value::String(view::tree(&list, root.as_deref())))
        }
        .await)
    }

    #[tool(
        description = "Everything about one task: status, gate or pending questions, the body, each stage's result summary, PR, sessions (cost, failures), scores, subtasks, latest events.",
        annotations(read_only_hint = true)
    )]
    async fn get_task(&self, Parameters(p): Parameters<GetTaskArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.task, Kind::Task).await?;
            let d = self.task_detail(&id).await?;
            let n = p.events.unwrap_or(15).min(200);
            let events = d["events"].as_array().cloned().unwrap_or_default();
            let recent: Vec<Value> = events[events.len().saturating_sub(n)..]
                .iter()
                .map(|e| json!({"seq": e["seq"], "type": e["type"], "at": e["recorded_at"], "actor": e["meta"]["actor"], "payload": e["payload"]}))
                .collect();
            Ok(compact(
                json!({
                    "task": pick(&d["task"], TASK_ROW),
                    "state": d["state"],
                    "ancestors": rows(&d["ancestors"], &["task_id", "title", "status"]),
                    "subtasks": rows(&d["children"], &["task_id", "title", "status", "current_stage"]),
                    "sessions": rows(&d["sessions"], SESSION_ROW),
                    "scores": d["scores"],
                    "autopilot_decisions": d["autopilot"],
                    "events_total": events.len(),
                    "recent_events": recent,
                }),
                2000,
                40,
            ))
        }
        .await)
    }

    #[tool(description = "Create a task. By default it is a draft (start it with start_task) driven by the factory pipeline. Write a clear body: agents work from it.")]
    async fn create_task(&self, Parameters(p): Parameters<CreateTaskArgs>) -> ToolResult {
        out(async {
            let parent = self.opt_task(&p.parent).await?;
            let r = self
                .post(
                    "/tasks",
                    json!({"title": p.title, "body": p.body, "parent": parent, "start": p.start, "autopilot": p.autopilot, "orchestrate": p.orchestrate, "pipeline": p.pipeline}),
                )
                .await?;
            let state = if p.start { "started" } else { "created as a draft" };
            Ok(json!({"task_id": r["task_id"], "factory": r["factory"], "message": format!("task {state}")}))
        }
        .await)
    }

    #[tool(description = "Start a draft task (agents begin its first stage), optionally with all draft subtasks and/or in autopilot mode, or as an orchestrated big task (orchestrate).")]
    async fn start_task(&self, Parameters(p): Parameters<StartTaskArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.task, Kind::Task).await?;
            self.post(&format!("/tasks/{id}/start"), json!({"subtree": p.subtree, "autopilot": p.autopilot, "orchestrate": p.orchestrate})).await
        }
        .await)
    }

    #[tool(description = "Approve the gate a task is waiting at (status awaiting_gate); the pipeline continues. Check the stage result with get_task first.")]
    async fn approve_gate(&self, Parameters(p): Parameters<ApproveGateArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.task, Kind::Task).await?;
            self.post(&format!("/tasks/{id}/gate"), json!({"approved": true, "comment": p.comment})).await
        }
        .await)
    }

    #[tool(description = "Reject the gate a task is waiting at; the comment (required) is sent to the agent, which reworks the stage.")]
    async fn reject_gate(&self, Parameters(p): Parameters<RejectGateArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.task, Kind::Task).await?;
            self.post(&format!("/tasks/{id}/gate"), json!({"approved": false, "comment": p.comment})).await
        }
        .await)
    }

    #[tool(description = "Answer the questions an agent asked (task status awaiting_input; questions are in get_task state.pending_questions). One answer per question, in order.")]
    async fn answer_questions(&self, Parameters(p): Parameters<AnswerArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.task, Kind::Task).await?;
            let session = match p.session.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                // The asking session may not be in the read model yet, so a full UUID is taken as is.
                Some(s) => match uuid::Uuid::parse_str(s.strip_prefix("session-").unwrap_or(s)) {
                    Ok(u) => Some(u.to_string()),
                    Err(_) => Some(self.resolve(s, Kind::Session).await?),
                },
                None => None,
            };
            self.post(&format!("/tasks/{id}/answer"), json!({"answers": p.answers, "session": session})).await
        }
        .await)
    }

    #[tool(description = "Move a task under another task (or to the top level with no parent).")]
    async fn move_task(&self, Parameters(p): Parameters<MoveTaskArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.task, Kind::Task).await?;
            let parent = self.opt_task(&p.parent).await?;
            self.post(&format!("/tasks/{id}/move"), json!({"parent": parent})).await
        }
        .await)
    }

    #[tool(
        description = "Cancel a task (stops its pipeline). Needs confirmation: the first call returns needs_confirmation.",
        annotations(destructive_hint = true)
    )]
    async fn cancel_task(&self, Parameters(p): Parameters<CancelTaskArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.task, Kind::Task).await?;
            let d = self.task_detail(&id).await?;
            let args = json!({"task": id, "reason": p.reason});
            let reason = if p.reason.is_empty() { String::new() } else { format!(", reason: {}", p.reason) };
            let action = format!("Cancel task {}{reason}", Self::task_label(&d));
            if let Some(ask) = self.confirmation("cancel_task", &args, p.confirm_token.as_deref(), &d["state"]["version"].to_string(), action) {
                return Ok(ask);
            }
            self.post(&format!("/tasks/{id}/cancel"), json!({"reason": p.reason})).await
        }
        .await)
    }

    #[tool(description = "Resume a blocked task (agents run again, which costs money), optionally at another stage with guidance. Needs confirmation: the first call returns needs_confirmation.")]
    async fn resume_task(&self, Parameters(p): Parameters<ResumeTaskArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.task, Kind::Task).await?;
            let d = self.task_detail(&id).await?;
            let args = json!({"task": id, "stage": p.stage, "comment": p.comment});
            let action = format!(
                "Resume task {} (blocked: {}) at stage '{}'{}",
                Self::task_label(&d),
                d["state"]["blocked_reason"].as_str().unwrap_or("?"),
                p.stage.as_deref().or(d["state"]["blocked_stage"].as_str()).unwrap_or("?"),
                p.comment.as_deref().map(|c| format!(" with guidance: {c}")).unwrap_or_default()
            );
            if let Some(ask) = self.confirmation("resume_task", &args, p.confirm_token.as_deref(), &d["state"]["version"].to_string(), action) {
                return Ok(ask);
            }
            self.post(&format!("/tasks/{id}/resume"), json!({"stage": p.stage, "comment": p.comment})).await
        }
        .await)
    }

    #[tool(description = "Recent agent sessions across all tasks (agent, stage, status, cost, failure).", annotations(read_only_hint = true))]
    async fn list_sessions(&self, Parameters(p): Parameters<ListSessionsArgs>) -> ToolResult {
        out(async {
            let r = self.get(&format!("/sessions?limit={}", p.limit.unwrap_or(30).clamp(1, 500))).await?;
            Ok(compact(rows(&r, SESSION_ROW), 400, 500))
        }
        .await)
    }

    #[tool(description = "One agent session: details, tokens, cost, failure, its events.", annotations(read_only_hint = true))]
    async fn get_session(&self, Parameters(p): Parameters<SessionArg>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.session, Kind::Session).await?;
            Ok(compact(self.get(&format!("/sessions/{id}")).await?, 1500, 40))
        }
        .await)
    }

    #[tool(description = "What an agent session did, step by step (messages, tool calls, results); only the last steps.", annotations(read_only_hint = true))]
    async fn session_transcript(&self, Parameters(p): Parameters<TranscriptArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.session, Kind::Session).await?;
            let t = self.get(&format!("/sessions/{id}/transcript")).await?;
            let lines = t["lines"].as_array().cloned().unwrap_or_default();
            Ok(Value::String(view::transcript(&lines, p.tail.unwrap_or(40).clamp(1, 300), 600).join("\n")))
        }
        .await)
    }

    #[tool(description = "Totals for the last N days (tasks, sessions, cost, failure rate, cycle times) and per-day series.", annotations(read_only_hint = true))]
    async fn dashboard(&self, Parameters(p): Parameters<DaysArgs>) -> ToolResult {
        out(async { Ok(compact(self.get(&format!("/dashboard?days={}", p.days.unwrap_or(30).clamp(1, 365))).await?, 300, 60)) }.await)
    }

    #[tool(description = "Per-agent and per-stage stats (sessions, cost, failure %, p50/p95 durations) and failures by class.", annotations(read_only_hint = true))]
    async fn stats(&self, Parameters(_): Parameters<NoArgs>) -> ToolResult {
        out(async { Ok(compact(self.get("/stats").await?, 300, 60)) }.await)
    }

    #[tool(description = "The loaded factory: name, version, stages, agents, gates, scorers, GitHub settings.", annotations(read_only_hint = true))]
    async fn factory_info(&self, Parameters(_): Parameters<NoArgs>) -> ToolResult {
        out(async { Ok(compact(self.get("/factory").await?, 800, 60)) }.await)
    }

    #[tool(description = "LLM-as-judge scorers and their pass rates.", annotations(read_only_hint = true))]
    async fn list_scorers(&self, Parameters(_): Parameters<NoArgs>) -> ToolResult {
        out(async { Ok(compact(self.get("/scorers").await?, 500, 40)) }.await)
    }

    #[tool(description = "Recent scorer results (score, pass, rationale), optionally for one scorer, one task, or failing only.", annotations(read_only_hint = true))]
    async fn list_scores(&self, Parameters(p): Parameters<ScoresArgs>) -> ToolResult {
        out(async {
            let mut q = format!("/scores?limit={}&failing={}", p.limit.unwrap_or(30).clamp(1, 500), p.failing);
            if let Some(s) = p.scorer.as_deref().filter(|s| !s.is_empty()) {
                q.push_str(&format!("&scorer={}", enc(s)));
            }
            if let Some(t) = self.opt_task(&p.task).await? {
                q.push_str(&format!("&task={t}"));
            }
            Ok(compact(self.get(&q).await?, 600, 500))
        }
        .await)
    }

    #[tool(description = "Self-improvement proposals (changes to the factory proposed by the improver agent).", annotations(read_only_hint = true))]
    async fn list_proposals(&self, Parameters(p): Parameters<ProposalsArgs>) -> ToolResult {
        out(async {
            let status = p.status.as_deref().filter(|s| !s.is_empty()).map(|s| format!("&status={}", enc(s))).unwrap_or_default();
            let r = self.get(&format!("/proposals?limit={}{status}", p.limit.unwrap_or(30).clamp(1, 500))).await?;
            Ok(compact(rows(&r, PROPOSAL_ROW), 600, 500))
        }
        .await)
    }

    #[tool(description = "One proposal: rationale, diff, evidence sessions, before/after metrics, history.", annotations(read_only_hint = true))]
    async fn get_proposal(&self, Parameters(p): Parameters<ProposalArg>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.proposal, Kind::Proposal).await?;
            let mut d = self.get(&format!("/proposals/{id}")).await?;
            d["evidence"] = rows(&d["evidence"], SESSION_ROW);
            Ok(compact(d, 20_000, 40))
        }
        .await)
    }

    #[tool(description = "Self-improvement overview: improver config, stats, and metrics per factory version (before/after).", annotations(read_only_hint = true))]
    async fn improvement_overview(&self, Parameters(_): Parameters<NoArgs>) -> ToolResult {
        out(async { Ok(compact(self.get("/improvement").await?, 500, 40)) }.await)
    }

    #[tool(description = "Ask the improver agent for a new proposal, optionally with a focus. It runs in the background.")]
    async fn request_improvement(&self, Parameters(p): Parameters<ImproveArgs>) -> ToolResult {
        out(async { self.post("/proposals", json!({"focus": p.focus})).await }.await)
    }

    #[tool(description = "Approve or reject a proposal (a rejection needs a comment). Needs confirmation: the first call returns needs_confirmation.")]
    async fn decide_proposal(&self, Parameters(p): Parameters<DecideProposalArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.proposal, Kind::Proposal).await?;
            let (d, state) = self.proposal_state(&id).await?;
            let args = json!({"proposal": id, "approve": p.approve, "comment": p.comment});
            let action = format!(
                "{} proposal '{}'{}",
                if p.approve { "Approve" } else { "Reject" },
                d["proposal"]["title"].as_str().unwrap_or("?"),
                p.comment.as_deref().map(|c| format!(" with comment: {c}")).unwrap_or_default()
            );
            if let Some(ask) = self.confirmation("decide_proposal", &args, p.confirm_token.as_deref(), &state, action) {
                return Ok(ask);
            }
            self.post(&format!("/proposals/{id}/decide"), json!({"approved": p.approve, "comment": p.comment})).await
        }
        .await)
    }

    #[tool(
        description = "Roll out an approved proposal: for a factory with github: pushes its branch and opens a pull request (live once merged); otherwise cherry-picks its commit onto the factory repo's current branch. Needs confirmation: the first call returns needs_confirmation.",
        annotations(destructive_hint = true)
    )]
    async fn apply_proposal(&self, Parameters(p): Parameters<ApplyProposalArgs>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.proposal, Kind::Proposal).await?;
            let (d, state) = self.proposal_state(&id).await?;
            let args = json!({"proposal": id});
            let action = format!(
                "Apply proposal '{}' (files: {}) to the factory repository; the foreman uses it after a restart",
                d["proposal"]["title"].as_str().unwrap_or("?"),
                d["proposal"]["files"]
            );
            if let Some(ask) = self.confirmation("apply_proposal", &args, p.confirm_token.as_deref(), &state, action) {
                return Ok(ask);
            }
            self.post(&format!("/proposals/{id}/apply"), json!({})).await
        }
        .await)
    }

    #[tool(description = "Benchmark suites available to run (cases, factory).", annotations(read_only_hint = true))]
    async fn bench_suites(&self, Parameters(_): Parameters<NoArgs>) -> ToolResult {
        out(async { Ok(compact(self.get("/benchmarks/suites").await?, 300, 100)) }.await)
    }

    #[tool(description = "Benchmark runs (status, pass rate, cost).", annotations(read_only_hint = true))]
    async fn bench_runs(&self, Parameters(p): Parameters<BenchRunsArgs>) -> ToolResult {
        out(async {
            let suite = p.suite.as_deref().filter(|s| !s.is_empty()).map(|s| format!("&suite={}", enc(s))).unwrap_or_default();
            let r = self.get(&format!("/benchmarks?limit={}{suite}", p.limit.unwrap_or(20).clamp(1, 500))).await?;
            Ok(compact(rows(&r, BENCH_ROW), 400, 500))
        }
        .await)
    }

    #[tool(description = "One benchmark run with its cases.", annotations(read_only_hint = true))]
    async fn bench_run(&self, Parameters(p): Parameters<BenchRunArg>) -> ToolResult {
        out(async {
            let id = self.resolve(&p.run, Kind::Bench).await?;
            Ok(compact(self.get(&format!("/benchmarks/{id}")).await?, 800, 60))
        }
        .await)
    }

    #[tool(description = "Compare two benchmark runs case by case (a = baseline, b = candidate).", annotations(read_only_hint = true))]
    async fn bench_compare(&self, Parameters(p): Parameters<BenchCompareArgs>) -> ToolResult {
        out(async {
            let a = self.resolve(&p.a, Kind::Bench).await?;
            let b = self.resolve(&p.b, Kind::Bench).await?;
            Ok(compact(self.get(&format!("/benchmarks/compare?a={a}&b={b}")).await?, 600, 100))
        }
        .await)
    }

    #[tool(description = "Queue a benchmark run (real agents, real cost). Needs confirmation: the first call returns needs_confirmation.")]
    async fn run_benchmark(&self, Parameters(p): Parameters<RunBenchmarkArgs>) -> ToolResult {
        out(async {
            let proposal = match p.proposal.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(x) => Some(self.resolve(x, Kind::Proposal).await?),
                None => None,
            };
            let body = json!({"suite": p.suite, "git_ref": p.git_ref, "proposal": proposal, "repeat": p.repeat, "cases": p.cases});
            let action = format!(
                "Run benchmark suite '{}'{}{} x{}{} (runs real agents and costs money)",
                p.suite,
                p.git_ref.as_deref().map(|r| format!(" at ref {r}")).unwrap_or_default(),
                proposal.as_deref().map(|x| format!(" for proposal {x}")).unwrap_or_default(),
                p.repeat.unwrap_or(1),
                if p.cases.is_empty() { String::new() } else { format!(", cases {}", p.cases.join(", ")) }
            );
            if let Some(ask) = self.confirmation("run_benchmark", &body, p.confirm_token.as_deref(), "", action) {
                return Ok(ask);
            }
            self.post("/benchmarks", body).await
        }
        .await)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for WorkHub {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("workhub", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enc_escapes_query_values() {
        assert_eq!(enc("a b&c=é"), "a%20b%26c%3D%C3%A9");
    }
}
