//! JSON shapes returned by the API that are not plain read-model rows.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
use wh_core::{
    AUTO_ANSWER_USER, Answer, EventMeta, Question, RecordedEvent, SessionId, TaskId,
    task::{TaskEvent, TaskState, TaskStatus},
};
use wh_factory::Factory;
use wh_metrics::{
    proposals::{ProposalRow, VersionStats},
    queries::{SessionDetail, TaskSummary},
    scores::ScoreRow,
};

/// One event of the log, as sent over REST and SSE.
#[derive(Debug, Clone, Serialize)]
pub struct EventDto {
    pub seq: i64,
    pub event_id: Uuid,
    pub stream_id: String,
    pub stream_version: i64,
    #[serde(rename = "type")]
    pub event_type: String,
    pub payload: Value,
    pub meta: EventMeta,
    pub recorded_at: DateTime<Utc>,
}

impl From<&RecordedEvent> for EventDto {
    fn from(e: &RecordedEvent) -> Self {
        Self {
            seq: e.global_seq,
            event_id: e.event_id,
            stream_id: e.stream_id.clone(),
            stream_version: e.stream_version,
            event_type: e.event_type.clone(),
            payload: e.payload.clone(),
            meta: e.meta.clone(),
            recorded_at: e.recorded_at,
        }
    }
}

/// The task aggregate (folded from its stream) — what actions are possible now.
#[derive(Debug, Clone, Serialize)]
pub struct TaskStateDto {
    pub version: i64,
    pub status: &'static str,
    pub stage: Option<String>,
    pub gate: Option<String>,
    /// The current gate has a decision the foreman has not acted on yet.
    pub gate_decided: bool,
    pub blocked_reason: Option<String>,
    pub blocked_stage: Option<String>,
    pub body: Option<String>,
    pub rework_loops: u32,
    pub results: Vec<StageResultDto>,
    /// The task's pull request (phase 8).
    pub pr: Option<PrDto>,
    pub pr_rework_loops: u32,
    /// `owner/name#N` of the issue the task came from.
    pub external_ref: Option<ExternalRefDto>,
    /// Parent task (tasks form a tree).
    pub parent: Option<TaskId>,
    /// Gates and questions are decided by the autopilot agent.
    pub autopilot: bool,
    /// Driven by the orchestrator (subtasks) instead of the pipeline.
    pub orchestrate: bool,
    /// The orchestrator's plan for its next rounds.
    pub orchestrator_plan: Option<String>,
    /// Questions an agent asked that wait for an answer (`POST /tasks/:id/answer`);
    /// set only while the task is `awaiting_input`.
    pub pending_questions: Option<PendingQuestionsDto>,
}

/// Questions of a paused session (the resume handle stays server-side).
#[derive(Debug, Clone, Serialize)]
pub struct PendingQuestionsDto {
    pub stage: String,
    /// The asking session; pass it back when answering.
    pub session: SessionId,
    pub questions: Vec<Question>,
}

impl PendingQuestionsDto {
    /// The questions `s` waits on, only while it is `AwaitingInput`.
    pub fn of(s: &TaskState) -> Option<Self> {
        s.pending_questions
            .as_ref()
            .filter(|_| matches!(s.status, TaskStatus::AwaitingInput { .. }))
            .map(|p| Self { stage: p.stage.clone(), session: p.session, questions: p.questions.clone() })
    }
}

/// `GET /inbox`: live tasks waiting for a human, oldest-waiting first.
#[derive(Debug, Serialize)]
pub struct InboxDto {
    pub questions: Vec<InboxQuestionDto>,
    pub gates: Vec<TaskSummary>,
}

/// A task waiting for answers (`task.waiting_since` = when they were asked).
#[derive(Debug, Serialize)]
pub struct InboxQuestionDto {
    pub task: TaskSummary,
    pub pending: PendingQuestionsDto,
}

/// Every question turn of one stage, across its reruns, oldest first.
#[derive(Debug, Clone, Serialize)]
pub struct StageConversationDto {
    pub stage: String,
    pub turns: Vec<TurnDto>,
}

/// One `AgentAsked` and its `UserAnswered` (all answer fields null if it never came).
#[derive(Debug, Clone, Serialize)]
pub struct TurnDto {
    pub session: SessionId,
    pub questions: Vec<Question>,
    pub asked_at: DateTime<Utc>,
    pub answers: Option<Vec<Answer>>,
    pub answered_by: Option<String>,
    pub answered_at: Option<DateTime<Utc>>,
    /// Answered by the foreman itself (question limit, benchmark).
    pub auto: bool,
}

impl StageConversationDto {
    /// From a task stream: stages ordered by their first question.
    pub fn from_events(events: &[RecordedEvent]) -> Vec<Self> {
        let mut stages: Vec<Self> = Vec::new();
        // (stage, turn) of the latest question still without an answer.
        let mut open: Option<(usize, usize)> = None;
        for e in events {
            match e.decode::<TaskEvent>() {
                Ok(TaskEvent::AgentAsked { stage, session, questions, .. }) => {
                    let at = stages.iter().position(|s| s.stage == stage).unwrap_or_else(|| {
                        stages.push(Self { stage, turns: Vec::new() });
                        stages.len() - 1
                    });
                    open = Some((at, stages[at].turns.len()));
                    stages[at].turns.push(TurnDto {
                        session,
                        questions,
                        asked_at: e.meta.occurred_at,
                        answers: None,
                        answered_by: None,
                        answered_at: None,
                        auto: false,
                    });
                }
                Ok(TaskEvent::UserAnswered { answers, user, .. }) => {
                    if let Some((s, t)) = open.take() {
                        let turn = &mut stages[s].turns[t];
                        turn.auto = user == AUTO_ANSWER_USER;
                        turn.answers = Some(answers);
                        turn.answered_by = Some(user);
                        turn.answered_at = Some(e.meta.occurred_at);
                    }
                }
                _ => {}
            }
        }
        stages
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PrDto {
    pub repo: String,
    pub number: u64,
    pub url: String,
    pub branch: String,
    pub commit: String,
    pub closed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalRefDto {
    pub repo: String,
    pub issue: u64,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StageResultDto {
    pub stage: String,
    pub outcome: &'static str,
    pub summary: Option<String>,
}

impl From<&TaskState> for TaskStateDto {
    fn from(s: &TaskState) -> Self {
        let (stage, gate, blocked_reason) = match &s.status {
            TaskStatus::Running { stage } | TaskStatus::AwaitingInput { stage } => (Some(stage.clone()), None, None),
            TaskStatus::AwaitingGate { gate, stage } => (Some(stage.clone()), Some(gate.clone()), None),
            TaskStatus::Blocked { reason } => (s.blocked_stage.clone(), None, Some(reason.clone())),
            _ => (None, None, None),
        };
        Self {
            version: s.version,
            status: crate::commands::status_name(&s.status),
            stage,
            gate,
            gate_decided: matches!(s.status, TaskStatus::AwaitingGate { .. }) && s.gate_decided,
            blocked_reason,
            blocked_stage: s.blocked_stage.clone(),
            body: s.body.clone(),
            rework_loops: s.rework_loops,
            results: s
                .results
                .iter()
                .map(|r| StageResultDto { stage: r.stage.clone(), outcome: r.outcome.as_str(), summary: r.summary.clone() })
                .collect(),
            pr: s.pr.as_ref().map(|p| PrDto {
                repo: p.repo.clone(),
                number: p.number,
                url: p.url.clone(),
                branch: p.branch.clone(),
                commit: p.commit.clone(),
                closed: p.closed,
            }),
            pr_rework_loops: s.pr_rework_loops,
            parent: s.parent,
            autopilot: s.autopilot,
            orchestrate: s.orchestrate,
            orchestrator_plan: s.orchestrator_plan.clone(),
            pending_questions: PendingQuestionsDto::of(s),
            external_ref: s
                .external_ref
                .as_ref()
                .map(|e| ExternalRefDto { repo: e.repo.clone(), issue: e.issue, url: e.url.clone() }),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TaskDetail {
    /// `None` while the projection has not caught up with a brand-new task.
    pub task: Option<TaskSummary>,
    pub state: TaskStateDto,
    /// Direct subtasks, oldest first.
    pub children: Vec<TaskSummary>,
    /// Ancestors from the root down to the parent.
    pub ancestors: Vec<TaskSummary>,
    pub events: Vec<EventDto>,
    pub sessions: Vec<SessionDetail>,
    pub scores: Vec<ScoreRow>,
    /// What the autopilot decided for this task (autopilot tasks only), oldest first.
    pub autopilot: Vec<AutopilotRunDto>,
    /// Questions and answers per stage.
    pub conversation: Vec<StageConversationDto>,
}

/// One gate decision / question set handled by the autopilot (`autopilot-<id>` stream).
#[derive(Debug, Clone, Serialize)]
pub struct AutopilotRunDto {
    /// Task stream version of the `GateRequested` / `AgentAsked` it handled.
    pub request_version: i64,
    /// `gate` | `questions`
    pub kind: &'static str,
    pub stage: String,
    pub gate: Option<String>,
    pub model: Option<String>,
    /// `running` | `decided` | `failed` (failed = left to a human)
    pub status: &'static str,
    /// `approve` | `reject` | `answered`
    pub decision: Option<String>,
    /// Comment for the agent, or the answers.
    pub detail: Option<String>,
    pub rationale: Option<String>,
    /// Why it could not decide.
    pub message: Option<String>,
    pub cost_usd: f64,
    pub started_at: DateTime<Utc>,
}

impl AutopilotRunDto {
    /// From the events of one `autopilot-<id>` stream (None if it has no start).
    pub fn from_events(events: &[RecordedEvent]) -> Option<Self> {
        use wh_core::autopilot::AutopilotEvent as E;
        let first = events.first()?;
        let E::AutopilotStarted { kind, stage, gate, request_version, model, .. } = first.decode().ok()? else {
            return None;
        };
        let mut dto = Self {
            request_version,
            kind: kind.as_str(),
            stage,
            gate,
            model,
            status: "running",
            decision: None,
            detail: None,
            rationale: None,
            message: None,
            cost_usd: 0.0,
            started_at: first.meta.occurred_at,
        };
        match events.get(1).and_then(|e| e.decode().ok()) {
            Some(E::AutopilotDecided { decision, detail, rationale, cost_usd, .. }) => {
                dto.status = "decided";
                dto.decision = Some(decision);
                dto.detail = Some(detail).filter(|d| !d.is_empty());
                dto.rationale = Some(rationale).filter(|r| !r.is_empty());
                dto.cost_usd = cost_usd;
            }
            Some(E::AutopilotFailed { message, cost_usd, .. }) => {
                dto.status = "failed";
                dto.message = Some(message);
                dto.cost_usd = cost_usd;
            }
            _ => {}
        }
        Some(dto)
    }
}

#[derive(Debug, Serialize)]
pub struct SessionDetailResponse {
    pub session: SessionDetail,
    pub events: Vec<EventDto>,
    pub scores: Vec<ScoreRow>,
}

#[derive(Debug, Serialize)]
pub struct ProposalDetail {
    /// `None` while the projection has not caught up.
    pub proposal: Option<ProposalRow>,
    pub events: Vec<EventDto>,
    /// Sessions the improver cited.
    pub evidence: Vec<SessionDetail>,
    /// Metrics of the version the proposal was based on, and of the version it rolled out as.
    pub before: Option<VersionStats>,
    pub after: Option<VersionStats>,
}

/// `improvement:` settings from factory.yaml.
#[derive(Debug, Clone, Serialize)]
pub struct ImprovementDto {
    pub model: String,
    pub budget_usd: f64,
    pub window_days: u32,
    pub min_sessions: u64,
    pub interval_hours: Option<u64>,
    pub max_open_proposals: u32,
    pub triggers: Vec<TriggerDto>,
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TriggerDto {
    pub metric: &'static str,
    pub subject: String,
    pub above: f64,
}

impl From<&wh_factory::Improvement> for ImprovementDto {
    fn from(i: &wh_factory::Improvement) -> Self {
        Self {
            model: i.model.clone(),
            budget_usd: i.budget_usd,
            window_days: i.window_days,
            min_sessions: i.min_sessions,
            interval_hours: i.interval_hours,
            max_open_proposals: i.max_open_proposals,
            triggers: i
                .triggers
                .iter()
                .map(|t| TriggerDto { metric: t.metric.as_str(), subject: t.subject.clone(), above: t.above })
                .collect(),
            prompt: i.prompt.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ImproveBody {
    pub focus: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct FactoryDto {
    pub name: String,
    pub version: String,
    pub repo: String,
    pub base_ref: String,
    pub max_rework_loops: u32,
    pub stages: Vec<StageDto>,
    pub scorers: Vec<ScorerDto>,
    pub improvement: Option<ImprovementDto>,
    pub github: Option<GithubDto>,
}

/// `github:` from factory.yaml (phase 8).
#[derive(Debug, Clone, Serialize)]
pub struct GithubDto {
    pub repo: Option<String>,
    pub remote: String,
    pub base: Option<String>,
    pub draft: bool,
    pub labels: Vec<String>,
    pub poll_interval_sec: u64,
    pub ship_gate: Option<String>,
    pub conflict_gate: Option<String>,
    pub rework_stage: String,
    pub issue_label: Option<String>,
}

impl From<&wh_factory::Github> for GithubDto {
    fn from(g: &wh_factory::Github) -> Self {
        Self {
            repo: g.repo.clone(),
            remote: g.remote.clone(),
            base: g.base.clone(),
            draft: g.draft,
            labels: g.labels.clone(),
            poll_interval_sec: g.poll_interval.as_secs(),
            ship_gate: g.ship_gate.clone(),
            conflict_gate: g.conflict_gate.clone(),
            rework_stage: g.rework_stage.clone(),
            issue_label: g.issues.as_ref().map(|i| i.label.clone()),
        }
    }
}

/// A scorer definition from factory.yaml.
#[derive(Debug, Clone, Serialize)]
pub struct ScorerDto {
    pub id: String,
    pub target: String,
    pub description: Option<String>,
    pub model: String,
    pub pass_threshold: f64,
    pub sampling_rate: f64,
    pub budget_usd: f64,
    pub include_failed: bool,
    pub prompt: String,
}

impl From<&wh_factory::Scorer> for ScorerDto {
    fn from(s: &wh_factory::Scorer) -> Self {
        Self {
            id: s.id.clone(),
            target: s.target.clone(),
            description: s.description.clone(),
            model: s.model.clone(),
            pass_threshold: s.pass_threshold,
            sampling_rate: s.sampling_rate,
            budget_usd: s.budget_usd,
            include_failed: s.include_failed,
            prompt: s.prompt.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StageDto {
    pub id: String,
    pub gate: Option<String>,
    pub on_reject: Option<String>,
    pub agent: AgentDto,
}

#[derive(Debug, Serialize)]
pub struct AgentDto {
    pub name: String,
    pub description: Option<String>,
    pub model: Option<String>,
    pub budget_usd: f64,
    pub timeout_min: u64,
    pub max_retries: u32,
    pub permission_mode: String,
    pub allowed_tools: Vec<String>,
    /// Full sandbox config: `{"kind":"worktree"}` or `{"kind":"docker","image":...}`.
    pub sandbox: wh_core::Sandbox,
    pub prompt: String,
}

impl From<&Factory> for FactoryDto {
    fn from(f: &Factory) -> Self {
        Self {
            name: f.name.clone(),
            version: f.version.clone(),
            repo: f.repo.display().to_string(),
            base_ref: f.base_ref.clone(),
            max_rework_loops: f.max_rework_loops,
            stages: f
                .stages
                .iter()
                .map(|st| {
                    let a = f.agent(st);
                    StageDto {
                        id: st.id.clone(),
                        gate: st.gate.clone(),
                        on_reject: st.on_reject.clone(),
                        agent: AgentDto {
                            name: a.name.clone(),
                            description: a.description.clone(),
                            model: a.model.clone(),
                            budget_usd: a.budget_usd,
                            timeout_min: a.timeout.as_secs() / 60,
                            max_retries: a.max_retries,
                            permission_mode: a.permission_mode.clone(),
                            allowed_tools: a.allowed_tools.clone(),
                            sandbox: a.sandbox.clone(),
                            prompt: a.prompt.clone(),
                        },
                    }
                })
                .collect(),
            scorers: f.scorers.iter().map(ScorerDto::from).collect(),
            improvement: f.improvement.as_ref().map(ImprovementDto::from),
            github: f.github.as_ref().map(GithubDto::from),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateTaskBody {
    pub title: String,
    pub body: Option<String>,
    /// Hand the task to the server's factory pipeline (default true when a factory is loaded).
    pub pipeline: Option<bool>,
    /// Create it as a subtask of this task.
    #[serde(default)]
    pub parent: Option<TaskId>,
    /// Start it right away (default: a draft that waits for `/start`).
    #[serde(default)]
    pub start: bool,
    /// Start in autopilot mode (needs `start`).
    #[serde(default)]
    pub autopilot: bool,
    /// Start as an orchestrated task (needs `start`): an agent plans, creates and
    /// starts its subtasks in order, on autopilot.
    #[serde(default)]
    pub orchestrate: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct StartBody {
    /// Also start every draft subtask below it.
    #[serde(default)]
    pub subtree: bool,
    /// Run the started tasks in autopilot mode.
    #[serde(default)]
    pub autopilot: bool,
    /// Start only this task, as an orchestrated task (implies autopilot; not with `subtree`).
    #[serde(default)]
    pub orchestrate: bool,
}

#[derive(Debug, Deserialize)]
pub struct MoveBody {
    /// New parent; null = top level.
    pub parent: Option<TaskId>,
}

#[derive(Debug, Deserialize)]
pub struct GateBody {
    pub approved: bool,
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AnswerBody {
    /// `answers[i]` answers question `i`.
    pub answers: Vec<Answer>,
    /// The session whose questions these answer (from `pending_questions.session`), so
    /// newer questions are never answered by mistake (409 if they are no longer pending).
    #[serde(default)]
    pub session: Option<SessionId>,
}

#[derive(Debug, Deserialize)]
pub struct ResumeBody {
    pub stage: Option<String>,
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CancelBody {
    #[serde(default)]
    pub reason: String,
}
