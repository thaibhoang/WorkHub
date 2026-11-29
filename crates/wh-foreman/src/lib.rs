//! The Foreman: a process manager that drives tasks through the factory pipeline.
//!
//! It consumes task events, folds the task's state, asks the pure [`decide`]
//! function what to do next, and acts (dispatch a stage to the runner, request a
//! human gate, complete or block the task). Every action is appended with
//! `ExpectedVersion::Exact(state.version)`, so redelivered events never cause a
//! second dispatch.

pub mod cleanup;
mod decide;
mod prompt;
pub mod task_db;

use std::sync::Arc;

use anyhow::Context;

use tokio::sync::{Notify, Semaphore};
use wh_core::{
    AUTO_ANSWER_USER, Actor, Answer, BenchmarkRunId, EventMeta, FailureClass, NewEvent, RecordedEvent, Sandbox, SessionId, TaskId,
    format_answers,
    session::SessionEvent,
    task::{ResumeHandle, TaskEvent, TaskState, TaskStatus},
};
use wh_eventstore::{EventHandler, EventStore, ExpectedVersion, StoreError};
use wh_factory::Factory;
use wh_runner::{AgentRuntime, Merge, Paused, Resumed, RunSpec, Runner};

pub use decide::{Action, decide};
pub use prompt::build_prompt;

/// How stage runs are executed.
#[derive(Clone)]
pub enum Dispatch {
    /// Await the run inside the event handler (deterministic; used by tests and `--inline`).
    Inline,
    /// Spawn runs in the background, at most `n` at a time.
    Spawn(Arc<Semaphore>),
}

/// Which tasks a foreman drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Regular tasks of the factory (never benchmark cases).
    Live,
    /// Only the cases of one benchmark run. Human gates are approved automatically.
    Benchmark(BenchmarkRunId),
}

pub struct Foreman<R> {
    store: EventStore,
    factory: Arc<Factory>,
    runner: Arc<Runner<R>>,
    dispatch: Dispatch,
    scope: Scope,
    name: String,
    gh: wh_github::Gh,
    /// Woken when a task finishes, so [`cleanup::run_janitor`] sweeps right away.
    janitor: Option<Arc<Notify>>,
    /// Server for per-task databases: the value of `task_database.admin_url_env`.
    task_db_admin: Option<String>,
    /// Whether stages may pause on a question (see [`PAUSE_ENABLED`]).
    pause: bool,
    /// Restart coordination (`wh serve` self-update): while draining, no new event
    /// is handled (so none is checkpointed, and it is redelivered after the
    /// restart) and stage runs already accepted are counted until they finish.
    drain: Option<Arc<wh_core::Drain>>,
}

/// Reviewer recorded on gates a benchmark foreman approves.
pub const BENCHMARK_REVIEWER: &str = "benchmark";

/// Stages pause on a question and resume the same conversation. How the real
/// `claude` CLI reports a resumed turn (cost, turns, lost conversation): §5.3.
const PAUSE_ENABLED: bool = true;

/// Answers a question nobody will answer (limit reached, or a benchmark).
const AUTO_ANSWER: &str = "No answer is coming: decide yourself and record your assumptions.";

impl<R: AgentRuntime + 'static> Foreman<R> {
    pub fn new(store: EventStore, factory: Factory, runner: Runner<R>, dispatch: Dispatch) -> Self {
        let name = format!("foreman:{}", factory.name);
        Self {
            task_db_admin: task_db_admin(&factory),
            store,
            factory: Arc::new(factory),
            runner: Arc::new(runner),
            dispatch,
            scope: Scope::Live,
            name,
            gh: wh_github::Gh::default(),
            janitor: None,
            pause: PAUSE_ENABLED,
            drain: None,
        }
    }

    /// Override whether stages may pause on a question (tests).
    pub fn with_pause(mut self, pause: bool) -> Self {
        self.pause = pause;
        self
    }

    /// Take part in draining before a restart (see the `drain` field).
    pub fn with_drain(mut self, drain: Arc<wh_core::Drain>) -> Self {
        self.drain = Some(drain);
        self
    }

    /// Notify `wake` whenever one of this foreman's tasks is done or cancelled.
    pub fn with_janitor(mut self, wake: Arc<Notify>) -> Self {
        self.janitor = Some(wake);
        self
    }

    /// Use this server for per-task databases instead of the variable the factory
    /// names (tests).
    pub fn with_task_db_admin(mut self, url: impl Into<String>) -> Self {
        self.task_db_admin = Some(url.into());
        self
    }

    /// The task's own database, created if needed. `None` without `task_database:`.
    pub async fn task_database_url(&self, task: TaskId) -> anyhow::Result<Option<String>> {
        provision_for(&self.store, &self.factory, self.task_db_admin.as_deref(), task).await
    }

    /// Use another `gh` binary for shipping (tests use a fake one).
    pub fn with_gh(mut self, gh: wh_github::Gh) -> Self {
        self.gh = gh;
        self
    }

    /// A foreman for the cases of one benchmark run, driven with [`Self::drive`].
    pub fn for_benchmark(store: EventStore, factory: Factory, runner: Runner<R>, run: BenchmarkRunId) -> Self {
        let name = format!("foreman:{}:bench-{run}", factory.name);
        Self {
            task_db_admin: task_db_admin(&factory),
            store,
            factory: Arc::new(factory),
            runner: Arc::new(runner),
            dispatch: Dispatch::Inline,
            scope: Scope::Benchmark(run),
            name,
            gh: wh_github::Gh::default(),
            janitor: None,
            pause: PAUSE_ENABLED,
            drain: None,
        }
    }

    /// Whether this foreman drives `state`'s task.
    fn owns(&self, state: &TaskState) -> bool {
        if state.factory.as_deref() != Some(self.factory.name.as_str()) {
            return false;
        }
        match self.scope {
            Scope::Live => state.benchmark.is_none(),
            Scope::Benchmark(run) => state.benchmark.as_ref().is_some_and(|b| b.run == run),
        }
    }

    /// Drive one task inline until it needs nothing more from the foreman
    /// (done, blocked, cancelled, or waiting on a human gate in live scope).
    /// Requires `Dispatch::Inline`.
    pub async fn drive(&mut self, task: TaskId) -> anyhow::Result<TaskState> {
        anyhow::ensure!(matches!(self.dispatch, Dispatch::Inline), "drive requires Dispatch::Inline");
        loop {
            let events = self.store.read_stream(&task.stream_id()).await?;
            let head = events.last().with_context(|| format!("task {task} has no events"))?;
            let before = head.stream_version;
            self.handle(head).await?;
            let state = self.load(task).await?;
            if state.version == before {
                return Ok(state);
            }
        }
    }

    pub fn task_branch(task: TaskId) -> String {
        wh_core::task::task_branch(task)
    }

    /// Call once at startup, before subscribing. A stage that was running when the
    /// previous foreman process died has no runner any more: mark its orphaned
    /// sessions failed and block the task so a human can `wh task resume` it.
    /// Returns the tasks that were blocked.
    pub async fn recover_interrupted(&self) -> anyhow::Result<Vec<TaskId>> {
        const REASON: &str = "interrupted: the foreman stopped while this stage was running";
        let version = Some(self.factory.version.clone());
        recover_interrupted(&self.store, REASON, version, |s| self.owns(s)).await
    }

    fn meta(&self, task: TaskId, cause: Option<&RecordedEvent>) -> EventMeta {
        let mut meta = EventMeta::new(task.0, Actor::System { component: "foreman".into() });
        meta.causation_id = cause.map(|c| c.event_id);
        meta.factory_version = Some(self.factory.version.clone());
        meta
    }

    async fn load(&self, task: TaskId) -> anyhow::Result<TaskState> {
        load_state(&self.store, task).await
    }

    async fn append(&self, task: TaskId, state: &TaskState, cause: &RecordedEvent, ev: TaskEvent) -> anyhow::Result<()> {
        let meta = self.meta(task, Some(cause));
        match self
            .store
            .append(&task.stream_id(), ExpectedVersion::Exact(state.version), vec![NewEvent::from_domain(&ev, meta)?])
            .await
        {
            Ok(_) => Ok(()),
            Err(StoreError::Conflict { .. }) => Ok(()), // someone acted first; the newer event will be handled
            Err(e) => Err(e.into()),
        }
    }

    fn run_spec(&self, task: TaskId, state: &TaskState, stage_id: &str, feedback: Option<String>) -> RunSpec {
        let f = &self.factory;
        let stage = f.stage(stage_id).expect("decide only returns known stages");
        let agent = f.agent(stage);
        let bench = state.benchmark.as_ref();
        RunSpec {
            task_id: task,
            agent: agent.name.clone(),
            stage: stage.id.clone(),
            prompt: build_prompt(agent, stage, state, feedback.as_deref(), &[]),
            repo: bench.and_then(|b| b.repo.clone()).map_or_else(|| f.repo.clone(), Into::into),
            base_ref: bench.and_then(|b| b.base_ref.clone()).unwrap_or_else(|| f.base_ref.clone()),
            model: agent.model.clone(),
            budget_usd: Some(agent.budget_usd),
            permission_mode: Some(agent.permission_mode.clone()),
            allowed_tools: agent.allowed_tools.clone(),
            tools: agent.tools.clone(),
            with_user_mcp: false,
            timeout: agent.timeout,
            keep_worktree: false,
            max_retries: agent.max_retries,
            retry_backoff: std::time::Duration::from_secs(10),
            branch: Some(Self::task_branch(task)),
            commit_on_success: true,
            verdict_required: stage.requires_verdict(),
            task_expected_version: Some(state.version),
            feedback,
            continuation: false,
            factory_version: Some(f.version.clone()),
            benchmark: bench.map(|b| b.run),
            sandbox: agent.sandbox.clone(),
            env: agent.env.clone(),
            merge: None,
            // New task branches start from the latest merged code on GitHub.
            fetch_base: match &f.github {
                Some(g) if bench.is_none() => {
                    Some(Merge { remote: g.remote.clone(), base: g.base.clone().unwrap_or_else(|| f.base_ref.clone()) })
                }
                _ => None,
            },
            // A new stage run has asked nothing yet; `resume_stage` applies the limit.
            pause_on_question: self.pause,
        }
    }

    /// The spec that runs a paused `stage` again from scratch, should its session turn
    /// out to be lost: same feedback and merge, plus what was already answered.
    fn restart_spec(&self, task: TaskId, state: &TaskState, stage_id: &str) -> RunSpec {
        let mut spec = self.run_spec(task, state, stage_id, state.stage_feedback.clone());
        let stage = self.factory.stage(stage_id).expect("decide only returns known stages");
        let agent = self.factory.agent(stage);
        spec.prompt = build_prompt(agent, stage, state, state.stage_feedback.as_deref(), &state.dialogue);
        spec.continuation = true;
        if let (Some(g), Some(c)) = (&self.factory.github, &state.conflict) {
            spec.merge = Some(Merge { remote: g.remote.clone(), base: c.base.clone() });
        }
        spec
    }

    /// `leftover` is the home session of an earlier paused run of this task: its
    /// worktree still holds the task branch, so it is discarded before running.
    async fn run_stage(&self, mut spec: RunSpec, leftover: Option<SessionId>) -> anyhow::Result<()> {
        let (task, stage) = (spec.task_id, spec.stage.clone());
        tracing::info!(%task, stage, "dispatching stage");
        let runner = self.runner.clone();
        let (store, factory, admin) = (self.store.clone(), self.factory.clone(), self.task_db_admin.clone());
        let meta = self.meta(task, None);
        let run = async move {
            if let Err(e) = prepare_env(&store, &factory, admin.as_deref(), &mut spec).await {
                tracing::warn!(%task, stage, "task database: {e:#}");
                let ev = TaskEvent::TaskBlocked { stage: Some(stage), reason: format!("task database: {e:#}") };
                let expected = spec.task_expected_version.map_or(ExpectedVersion::Any, ExpectedVersion::Exact);
                let events = vec![NewEvent::from_domain(&ev, meta)?];
                return match store.append(&task.stream_id(), expected, events).await {
                    Ok(_) | Err(StoreError::Conflict { .. }) => Ok(()),
                    Err(e) => Err(e.into()),
                };
            }
            if let Some(home) = leftover
                && let Err(e) = runner.discard(&spec.repo, home).await
            {
                // If the branch is still held, creating the worktree reports it.
                tracing::warn!(%task, stage, "discard the paused worktree of {home}: {e:#}");
            }
            let max_questions = max_questions(&factory, &stage);
            match runner.run(spec, |_| {}).await {
                Ok(r) => {
                    tracing::info!(%task, stage, outcome = r.stage_outcome.map_or("paused", |o| o.as_str()), cost = r.total_cost_usd(), "stage finished");
                    match r.paused {
                        Some(p) => record_pause(&store, task, &stage, &meta, p, max_questions).await,
                        None => Ok(()),
                    }
                }
                Err(e) if is_conflict(&e) => Ok(()), // already dispatched by an earlier delivery
                Err(e) => Err(e),
            }
        };
        self.dispatch(task, run).await
    }

    /// Claim the resume with `StageResumed` (so it happens once), then hand the
    /// answers to the paused session. Everything needed comes from the task's events.
    async fn resume_stage(&self, task: TaskId, state: &TaskState, cause: &RecordedEvent, stage: String) -> anyhow::Result<()> {
        let claim = TaskEvent::StageResumed { stage: stage.clone() };
        let events = vec![NewEvent::from_domain(&claim, self.meta(task, Some(cause)))?];
        match self.store.append(&task.stream_id(), ExpectedVersion::Exact(state.version), events).await {
            Ok(_) => {}
            Err(StoreError::Conflict { .. }) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        tracing::info!(%task, stage, "resuming stage");
        let max_questions = max_questions(&self.factory, &stage);
        // Conflicts of a merge travel in the resume handle, and the agent already has the feedback.
        let mut spec = self.run_spec(task, state, &stage, None);
        spec.pause_on_question = self.pause && state.question_rounds <= max_questions;
        let paused = state.paused.as_ref().and_then(|p| {
            let handle = p.resume.clone()?;
            let exchange = state.dialogue.last()?;
            let paused = Paused {
                session: p.session,
                home_session: handle.home_session,
                runtime_session_id: handle.runtime_session_id,
                branch: handle.branch,
                conflicts: handle.conflicts,
                questions: exchange.questions.clone(),
                cost_total_usd: handle.cost_total_usd,
            };
            Some((paused, format_answers(&exchange.questions, &exchange.answers)))
        });
        let mut restart = self.restart_spec(task, state, &stage);
        restart.pause_on_question = spec.pause_on_question;
        let continued = state.continued;
        let runner = self.runner.clone();
        let (store, factory, admin) = (self.store.clone(), self.factory.clone(), self.task_db_admin.clone());
        let meta = self.meta(task, None);
        let run = async move {
            let turn: Result<Option<Paused>, String> = async {
                let (paused, answer) = paused.ok_or("the task's events hold nothing to resume from")?;
                prepare_env(&store, &factory, admin.as_deref(), &mut spec)
                    .await
                    .map_err(|e| format!("task database: {e:#}"))?;
                let (repo, home) = (spec.repo.clone(), paused.home_session);
                match runner.resume(spec, &paused, &answer, |_| {}).await {
                    Ok(Resumed::Ran(r)) => Ok(r.paused),
                    Ok(Resumed::Lost { reason, .. }) => {
                        // Uncommitted work is lost; the task branch must be free again.
                        if let Err(e) = runner.discard(&repo, home).await {
                            tracing::warn!(%task, stage, "discard the paused worktree of {home}: {e:#}");
                        }
                        if continued {
                            return Err(format!("lost again after the stage was already restarted: {reason}"));
                        }
                        tracing::warn!(%task, stage, reason, "paused session lost; restarting the stage");
                        prepare_env(&store, &factory, admin.as_deref(), &mut restart)
                            .await
                            .map_err(|e| format!("task database: {e:#}"))?;
                        run_restart(&store, &runner, restart).await.map_err(|e| format!("restart failed: {e:#}"))
                    }
                    Err(e) => Err(format!("{e:#}")),
                }
            }
            .await;
            match turn {
                Ok(Some(p)) => record_pause(&store, task, &stage, &meta, p, max_questions).await,
                Ok(None) => Ok(()),
                Err(why) => {
                    let reason = format!("cannot resume the paused conversation: {why}");
                    tracing::warn!(%task, stage, reason, "task blocked");
                    let blocked = |_: &TaskState| {
                        vec![TaskEvent::TaskBlocked { stage: Some(stage.clone()), reason: reason.clone() }]
                    };
                    append_while_running(&store, task, &stage, &meta, blocked).await
                }
            }
        };
        self.dispatch(task, run).await
    }

    /// Await a stage run, or spawn it, as [`Dispatch`] says.
    async fn dispatch(
        &self,
        task: TaskId,
        run: impl Future<Output = anyhow::Result<()>> + Send + 'static,
    ) -> anyhow::Result<()> {
        match &self.dispatch {
            Dispatch::Inline => run.await,
            Dispatch::Spawn(limit) => {
                let limit = limit.clone();
                let guard = self.drain.as_ref().map(|d| d.track());
                tokio::spawn(async move {
                    let _guard = guard;
                    let _permit = limit.acquire_owned().await;
                    if let Err(e) = run.await {
                        tracing::error!(%task, "stage run failed: {e:#}");
                    }
                });
                Ok(())
            }
        }
    }
}

async fn load_state(store: &EventStore, task: TaskId) -> anyhow::Result<TaskState> {
    let mut state = TaskState::default();
    for e in store.read_stream(&task.stream_id()).await? {
        state.apply(e.stream_version, e.decode::<TaskEvent>()?);
    }
    Ok(state)
}

fn max_questions(factory: &Factory, stage: &str) -> u32 {
    factory.agent(factory.stage(stage).expect("decide only returns known stages")).max_questions
}

/// Append what `events` returns, only while the task still runs `stage`. Retried
/// when another writer got there first: giving up would leave it `Running` forever.
async fn append_while_running(
    store: &EventStore,
    task: TaskId,
    stage: &str,
    meta: &EventMeta,
    events: impl Fn(&TaskState) -> Vec<TaskEvent>,
) -> anyhow::Result<()> {
    loop {
        let state = load_state(store, task).await?;
        if !matches!(&state.status, TaskStatus::Running { stage: s } if s == stage) {
            return Ok(());
        }
        let new = events(&state)
            .iter()
            .map(|ev| NewEvent::from_domain(ev, meta.clone()))
            .collect::<Result<Vec<_>, _>>()?;
        match store.append(&task.stream_id(), ExpectedVersion::Exact(state.version), new).await {
            Ok(_) => return Ok(()),
            Err(StoreError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Run the restart of a lost stage, only while the task still runs it. Retried when
/// another event (a move, a poll) got in before `StageEntered`.
async fn run_restart<R: AgentRuntime>(
    store: &EventStore,
    runner: &Runner<R>,
    mut spec: RunSpec,
) -> anyhow::Result<Option<Paused>> {
    loop {
        let state = load_state(store, spec.task_id).await?;
        if !matches!(&state.status, TaskStatus::Running { stage } if *stage == spec.stage) {
            return Ok(None);
        }
        spec.task_expected_version = Some(state.version);
        match runner.run(spec.clone(), |_| {}).await {
            Ok(r) => return Ok(r.paused),
            Err(e) if is_conflict(&e) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Record the agent's questions. Past `max_questions`, and in benchmarks, nobody is
/// asked: the answers are appended together with the questions.
async fn record_pause(
    store: &EventStore,
    task: TaskId,
    stage: &str,
    meta: &EventMeta,
    paused: Paused,
    max_questions: u32,
) -> anyhow::Result<()> {
    let events = |state: &TaskState| {
        let mut events = vec![TaskEvent::AgentAsked {
            stage: stage.into(),
            session: paused.session,
            questions: paused.questions.clone(),
            resume: Some(ResumeHandle {
                home_session: paused.home_session,
                runtime_session_id: paused.runtime_session_id.clone(),
                branch: paused.branch.clone(),
                conflicts: paused.conflicts.clone(),
                cost_total_usd: paused.cost_total_usd,
            }),
        }];
        if state.benchmark.is_some() || state.question_rounds >= max_questions {
            let answer = Answer { option: None, text: Some(AUTO_ANSWER.into()) };
            events.push(TaskEvent::UserAnswered {
                stage: stage.into(),
                answers: vec![answer; paused.questions.len()],
                user: AUTO_ANSWER_USER.into(),
            });
        }
        events
    };
    append_while_running(store, task, stage, meta, events).await
}

/// Give the session its task database and the environment that goes with it.
async fn prepare_env(
    store: &EventStore,
    factory: &Factory,
    admin: Option<&str>,
    spec: &mut RunSpec,
) -> anyhow::Result<()> {
    let task = spec.task_id;
    if let Some(url) = provision_for(store, factory, admin, task).await? {
        // The factory's own `env:` wins.
        spec.env.entry("DATABASE_URL".into()).or_insert(url);
        // A `wh` run by the agent against its database knows none of our
        // sessions: it must not clean up the live data directory.
        let data = std::env::temp_dir().join(format!("wh-agent-{}", task_db::db_name(task)));
        spec.env.entry("WH_DATA_DIR".into()).or_insert_with(|| data.display().to_string());
    }
    Ok(())
}

fn task_db_admin(factory: &Factory) -> Option<String> {
    let env = &factory.task_database.as_ref()?.admin_url_env;
    std::env::var(env).ok().filter(|v| !v.is_empty())
}

async fn provision_for(
    store: &EventStore,
    factory: &Factory,
    admin: Option<&str>,
    task: TaskId,
) -> anyhow::Result<Option<String>> {
    let Some(config) = &factory.task_database else { return Ok(None) };
    let admin = admin.with_context(|| format!("{} is not set", config.admin_url_env))?;
    task_db::provision(store, admin, task).await.map(Some)
}

/// Block every task matching `owned` whose stream ends at `StageEntered` or
/// `StageResumed` (its runner is gone) and fail its unfinished sessions with `reason`. Returns the blocked tasks.
pub async fn recover_interrupted(
    store: &EventStore,
    reason: &str,
    factory_version: Option<String>,
    owned: impl Fn(&TaskState) -> bool,
) -> anyhow::Result<Vec<TaskId>> {
    let meta = |task: TaskId| {
        let mut meta = EventMeta::new(task.0, Actor::System { component: "foreman".into() });
        meta.factory_version = factory_version.clone();
        meta
    };
    let mut blocked = Vec::new();
    for (stream, _, head) in store.stream_heads(&format!("{}-", TaskId::STREAM_PREFIX)).await? {
        let Some(task) = TaskId::from_stream_id(&stream) else { continue };
        // Not `AgentAsked` (waiting for a person) or `UserAnswered` (redelivered later).
        if head != "StageEntered" && head != "StageResumed" {
            continue;
        }
        let mut state = TaskState::default();
        for e in store.read_stream(&stream).await? {
            state.apply(e.stream_version, e.decode::<TaskEvent>()?);
        }
        if !owned(&state) {
            continue;
        }
        let ev = TaskEvent::TaskBlocked { stage: state.last_stage_entered(), reason: reason.into() };
        let rec = store
            .append(&stream, ExpectedVersion::Exact(state.version), vec![NewEvent::from_domain(&ev, meta(task))?])
            .await;
        if rec.is_ok() {
            blocked.push(task);
        }
    }
    if blocked.is_empty() {
        return Ok(blocked);
    }
    for (stream, version, head) in store.stream_heads(&format!("{}-", SessionId::STREAM_PREFIX)).await? {
        if matches!(head.as_str(), "AgentSessionCompleted" | "AgentSessionFailed") {
            continue;
        }
        let events = store.read_stream(&stream).await?;
        let Some(SessionEvent::AgentDispatched { task_id, .. }) = events.first().and_then(|e| e.decode().ok()) else {
            continue;
        };
        if !blocked.contains(&task_id) {
            continue;
        }
        let ev = SessionEvent::AgentSessionFailed {
            failure_class: FailureClass::Infra,
            message: reason.into(),
            retryable: true,
            num_turns: 0,
            duration_ms: 0,
            transcript: None,
        };
        let _ = store.append(&stream, ExpectedVersion::Exact(version), vec![NewEvent::from_domain(&ev, meta(task_id))?]).await;
        // A container outlives the `docker run` client of a crashed process.
        let in_container = events.iter().any(|e| {
            matches!(e.decode(), Ok(SessionEvent::AgentSessionStarted { sandbox: Some(Sandbox::Docker(_)), .. }))
        });
        if let (true, Some(session)) = (in_container, SessionId::from_stream_id(&stream)) {
            wh_runner::docker::remove(std::path::Path::new("docker"), &wh_runner::docker::container_name(session)).await;
        }
    }
    Ok(blocked)
}

fn is_conflict(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<StoreError>(), Some(StoreError::Conflict { .. }))
}

impl<R: AgentRuntime + 'static> EventHandler for Foreman<R> {
    fn name(&self) -> &str {
        &self.name
    }

    async fn handle(&mut self, ev: &RecordedEvent) -> anyhow::Result<()> {
        // While draining, hold the event (never checkpointed) until the process is replaced.
        let _guard = match &self.drain {
            Some(d) => loop {
                match d.enter() {
                    Some(g) => break Some(g),
                    None => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
                }
            },
            None => None,
        };
        let Some(task) = TaskId::from_stream_id(&ev.stream_id) else {
            return Ok(());
        };
        let state = self.load(task).await?;
        // Only the newest event of a task triggers a decision; older (redelivered)
        // events are superseded.
        if ev.stream_version != state.version || !self.owns(&state) {
            return Ok(());
        }
        if let Some(wake) = &self.janitor
            && matches!(state.status, wh_core::task::TaskStatus::Done | wh_core::task::TaskStatus::Cancelled)
        {
            wake.notify_one();
        }
        let Some(action) = decide(&state, &self.factory) else {
            return Ok(());
        };
        let leftover = state.paused.as_ref().and_then(|p| p.resume.as_ref()).map(|r| r.home_session);
        match action {
            Action::RunStage { stage, feedback } => {
                self.run_stage(self.run_spec(task, &state, &stage, feedback), leftover).await
            }
            Action::ResumeStage { stage } => self.resume_stage(task, &state, ev, stage).await,
            Action::ResolveConflict { stage, feedback } => {
                let (Some(g), Some(c)) = (&self.factory.github, &state.conflict) else {
                    return Ok(());
                };
                let mut spec = self.run_spec(task, &state, &stage, Some(feedback));
                spec.merge = Some(Merge { remote: g.remote.clone(), base: c.base.clone() });
                self.run_stage(spec, leftover).await
            }
            Action::RequestGate { gate, stage } if matches!(self.scope, Scope::Benchmark(_)) => {
                // Benchmarks measure the agents, not human latency: approve the gate
                // right away (still recorded, so the pipeline shape is unchanged).
                let requested = TaskEvent::GateRequested { gate: gate.clone(), stage: stage.clone() };
                let decided = TaskEvent::GateDecided {
                    gate,
                    stage,
                    approved: true,
                    reviewer: BENCHMARK_REVIEWER.into(),
                    comment: None,
                };
                let events = vec![
                    NewEvent::from_domain(&requested, self.meta(task, Some(ev)))?,
                    NewEvent::from_domain(&decided, self.meta(task, Some(ev)))?,
                ];
                match self.store.append(&task.stream_id(), ExpectedVersion::Exact(state.version), events).await {
                    Ok(_) | Err(StoreError::Conflict { .. }) => Ok(()),
                    Err(e) => Err(e.into()),
                }
            }
            Action::RequestGate { gate, stage } => {
                self.append(task, &state, ev, TaskEvent::GateRequested { gate, stage }).await
            }
            Action::Complete => {
                let branch = Some(Self::task_branch(task));
                self.append(task, &state, ev, TaskEvent::TaskCompleted { branch }).await
            }
            Action::Ship => {
                // Pushing is idempotent and the PR is looked up before being created,
                // so a redelivered event at worst pushes again and finds the same PR.
                let next = match wh_github::ship(&self.gh, &self.factory, task, &state).await {
                    Ok(shipped) => {
                        if let TaskEvent::TaskShipped { pr_url, .. } = &shipped {
                            tracing::info!(%task, pr_url, "shipped");
                        }
                        shipped
                    }
                    Err(e) => {
                        tracing::warn!(%task, "ship failed: {e}");
                        TaskEvent::TaskBlocked {
                            stage: Some(wh_core::task::SHIP_STAGE.into()),
                            reason: format!("ship failed {e}"),
                        }
                    }
                };
                self.append(task, &state, ev, next).await
            }
            Action::Block { stage, reason } => {
                tracing::warn!(%task, reason, "task blocked");
                self.append(task, &state, ev, TaskEvent::TaskBlocked { stage, reason }).await
            }
        }
    }
}
