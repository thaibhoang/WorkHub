//! The orchestrator: drives orchestrated tasks (`TaskActivated.orchestrate`), the
//! "big task" mode. Such a task runs no pipeline of its own. Each round, an agent
//! sees the task, its plan from the previous round and the state of every direct
//! subtask, may read the repository at the latest merged code, and decides: create
//! missing subtasks, start drafts whose dependencies are merged (in autopilot mode,
//! orchestrated themselves when they have subtasks), resume or cancel blocked ones,
//! and finally complete the task, or block it for a human.
//!
//! Rounds are triggered by the task being started or resumed and by its subtasks
//! being merged, completed, blocked, cancelled or having their PR closed (except by
//! the orchestrator itself). Each is claimed with `OrchestratorStarted` +
//! `NoStream` on `orchestrator-<id>`, id = (task, trigger `global_seq`), so a
//! redelivered trigger never runs twice. Rounds of one task never overlap. Before a
//! round the service waits on a [`Barrier`] (the local server restarting onto newly
//! merged code) and takes part in draining, so a subtask is started by the updated
//! server. [`OrchestratorService::recover`] reruns triggers a previous process
//! never handled.

pub mod prompt;

use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Instant,
};

use tokio::sync::Semaphore;
use wh_core::{
    Actor, Drain, EventMeta, NewEvent, OrchestratorId, RecordedEvent, TaskId,
    orchestrator::OrchestratorEvent,
    task::{StageOutcome, TaskEvent, TaskSource, TaskState, TaskStatus},
};
use wh_eventstore::{EventHandler, EventStore, ExpectedVersion, StoreError};
use wh_factory::Factory;
use wh_runner::{AgentRequest, AgentRuntime, OutcomeStatus, SessionMode};

pub use prompt::{Context, Decision, NewSubtask, Outcome, Subtask, build_prompt, parse_decision, short_id};

/// Actor component of everything the orchestrator records.
pub const COMPONENT: &str = "orchestrator";

/// Waits until the running server has the latest merged code, or until that will
/// not happen (no self-update, update failed). Held before every round.
pub trait Barrier: Send + Sync + 'static {
    fn wait(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

#[derive(Clone)]
pub enum Dispatch {
    /// Await rounds inside the event handler (deterministic; tests).
    Inline,
    /// Run rounds in the background, at most n at a time.
    Spawn(Arc<Semaphore>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Handled {
    /// A round ran and was applied (`outcome`: continue, done or blocked).
    Decided { outcome: String, cost_usd: f64 },
    /// The round failed; the task was blocked for a human.
    Failed { message: String, cost_usd: f64 },
    /// Not an orchestrated task of this factory that waits for a round, or already claimed.
    Skipped,
}

pub struct OrchestratorService<R> {
    inner: Arc<Inner<R>>,
    dispatch: Dispatch,
    name: String,
}

struct Inner<R> {
    store: EventStore,
    factory: Arc<Factory>,
    runtime: R,
    data_dir: PathBuf,
    barrier: Option<Arc<dyn Barrier>>,
    drain: Option<Arc<Drain>>,
    /// One round at a time per orchestrated task.
    locks: Mutex<HashMap<TaskId, Arc<tokio::sync::Mutex<()>>>>,
}

/// A task's state with the global position of its events.
struct Loaded {
    state: TaskState,
    /// `global_seq` of its last `OrchestratorStepped` (or of a block by the orchestrator).
    last_round_seq: i64,
    /// Latest event that triggers a round of this task, if it is the parent: (seq, description).
    self_trigger: Option<(i64, String)>,
    /// Latest event of this task that triggers a round of its parent.
    child_trigger: Option<(i64, String)>,
}

impl<R: AgentRuntime + 'static> OrchestratorService<R> {
    pub fn new(store: EventStore, factory: Factory, runtime: R, data_dir: PathBuf, dispatch: Dispatch) -> Self {
        let name = format!("orchestrator:{}", factory.name);
        let inner = Inner {
            store,
            factory: Arc::new(factory),
            runtime,
            data_dir,
            barrier: None,
            drain: None,
            locks: Mutex::default(),
        };
        Self { inner: Arc::new(inner), dispatch, name }
    }

    /// Wait on `barrier` before each round (see [`Barrier`]).
    pub fn with_barrier(mut self, barrier: Arc<dyn Barrier>) -> Self {
        Arc::get_mut(&mut self.inner).expect("configure before use").barrier = Some(barrier);
        self
    }

    /// Hold rounds while the server drains for a restart, and count running ones.
    pub fn with_drain(mut self, drain: Arc<Drain>) -> Self {
        Arc::get_mut(&mut self.inner).expect("configure before use").drain = Some(drain);
        self
    }

    pub fn consumer_name(&self) -> &str {
        &self.name
    }

    /// On the very first start, skip the history: [`Self::recover`] finds what waits.
    pub async fn start_from_head_if_new(&self) -> anyhow::Result<()> {
        let store = &self.inner.store;
        if store.load_checkpoint(&self.name).await? == 0 {
            store.save_checkpoint(&self.name, store.head_seq().await?).await?;
        }
        Ok(())
    }

    /// Call once at startup, before subscribing: run the round of every orchestrated
    /// task of this factory whose latest trigger has no round after it (a previous
    /// process died before or during it). Returns what was handled.
    pub async fn recover(&self) -> anyhow::Result<Vec<(TaskId, Handled)>> {
        let inner = &self.inner;
        let mut out = Vec::new();
        for (stream, _, _) in inner.store.stream_heads(&format!("{}-", TaskId::STREAM_PREFIX)).await? {
            let Some(task) = TaskId::from_stream_id(&stream) else { continue };
            let parent = inner.load(task).await?;
            if !inner.waits(&parent.state) {
                continue;
            }
            let mut latest = parent.self_trigger.clone();
            wh_metrics::catch_up_all(&inner.store).await?;
            for c in wh_metrics::queries::children(inner.store.pool(), task.0).await? {
                if let Some(t) = inner.load(TaskId(c.task_id)).await?.child_trigger
                    && latest.as_ref().is_none_or(|l| t.0 > l.0)
                {
                    latest = Some(t);
                }
            }
            if let Some((seq, why)) = latest.filter(|(seq, _)| *seq > parent.last_round_seq) {
                let handled = inner.consider(task, seq, why, true).await?;
                if handled != Handled::Skipped {
                    out.push((task, handled));
                }
            }
        }
        Ok(out)
    }

    /// Run a round for `task` now, as if triggered by its latest event (tests, tools).
    pub async fn round_now(&self, task: TaskId) -> anyhow::Result<Handled> {
        let head = self.inner.store.read_stream(&task.stream_id()).await?.last().map_or(0, |e| e.global_seq);
        self.inner.consider(task, head, "requested".into(), false).await
    }
}

impl<R: AgentRuntime + 'static> Inner<R> {
    fn meta(&self, task: TaskId, cause: Option<uuid::Uuid>) -> EventMeta {
        let mut meta = EventMeta::new(task.0, Actor::System { component: COMPONENT.into() });
        meta.causation_id = cause;
        meta.factory_version = Some(self.factory.version.clone());
        meta
    }

    /// An orchestrated task of this factory that is ready for a round. A task with
    /// no factory (a group of subtasks) is taken by any orchestrator: the claim on
    /// the round keeps it to one, and its new subtasks get that one's factory.
    fn waits(&self, s: &TaskState) -> bool {
        s.orchestrate
            && s.benchmark.is_none()
            && s.factory.as_deref().is_none_or(|f| f == self.factory.name)
            && s.status == TaskStatus::Open
    }

    fn lock_for(&self, task: TaskId) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().unwrap().entry(task).or_default().clone()
    }

    async fn load(&self, task: TaskId) -> anyhow::Result<Loaded> {
        let mut l = Loaded { state: TaskState::default(), last_round_seq: 0, self_trigger: None, child_trigger: None };
        for e in self.store.read_stream(&task.stream_id()).await? {
            let ev: TaskEvent = e.decode()?;
            let ours = matches!(&e.meta.actor, Actor::System { component } if component == COMPONENT);
            let seq = e.global_seq;
            let name = format!("subtask [{}] \"{}\"", short_id(task), l.state.title);
            match &ev {
                TaskEvent::OrchestratorStepped { seen, .. } => l.last_round_seq = l.last_round_seq.max(*seen),
                TaskEvent::TaskBlocked { .. } if ours => l.last_round_seq = l.last_round_seq.max(seq),
                TaskEvent::TaskActivated { orchestrate: true, .. } => l.self_trigger = Some((seq, "the task was started".into())),
                TaskEvent::TaskResumed { comment, .. } => {
                    let c = comment.as_deref().map(|c| format!(" with this guidance: {c}")).unwrap_or_default();
                    l.self_trigger = Some((seq, format!("a human resumed the task{c}")));
                }
                _ => {}
            }
            if !ours {
                let what = match &ev {
                    TaskEvent::PrMerged { .. } => Some(format!("{name} was merged")),
                    TaskEvent::TaskCompleted { .. } => Some(format!("{name} completed")),
                    TaskEvent::TaskBlocked { reason, .. } => Some(format!("{name} was blocked: {reason}")),
                    TaskEvent::TaskCancelled { reason } => Some(format!("{name} was cancelled: {reason}")),
                    TaskEvent::PrClosed { .. } => Some(format!("{name} had its pull request closed without merging")),
                    _ => None,
                };
                if let Some(w) = what {
                    l.child_trigger = Some((seq, w));
                }
            }
            l.state.apply(e.stream_version, ev);
        }
        Ok(l)
    }

    /// Run the round triggered at `seq` for `task` if it still waits for one.
    async fn consider(&self, task: TaskId, seq: i64, why: String, take_over: bool) -> anyhow::Result<Handled> {
        let lock = self.lock_for(task);
        let _one_at_a_time = lock.lock().await;
        let ready = |l: &Loaded| self.waits(&l.state) && l.last_round_seq < seq;
        if !ready(&self.load(task).await?) {
            return Ok(Handled::Skipped);
        }
        if let Some(b) = &self.barrier {
            b.wait().await;
        }
        let _drain = match &self.drain {
            Some(d) => Some(loop {
                match d.enter() {
                    Some(g) => break g,
                    None => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
                }
            }),
            None => None,
        };
        let parent = self.load(task).await?;
        if !ready(&parent) {
            return Ok(Handled::Skipped);
        }
        let id = OrchestratorId::for_trigger(task, seq);
        let stream = id.stream_id();
        let started = OrchestratorEvent::OrchestratorStarted {
            task_id: task,
            trigger: why.clone(),
            trigger_seq: seq,
            model: Some(self.factory.orchestrator.model.clone()),
        };
        let claim = self.store.append(&stream, ExpectedVersion::NoStream, vec![NewEvent::from_domain(&started, self.meta(task, None))?]).await;
        let started_id = match claim {
            Ok(r) => r.last().map(|r| r.event_id),
            Err(StoreError::Conflict { .. }) if take_over => {
                let events = self.store.read_stream(&stream).await?;
                if events.len() != 1 {
                    return Ok(Handled::Skipped);
                }
                Some(events[0].event_id)
            }
            Err(StoreError::Conflict { .. }) => return Ok(Handled::Skipped),
            Err(e) => return Err(e.into()),
        };
        let t0 = Instant::now();
        let (result, handled) = match self.round(task, &parent.state, id, &why).await {
            Ok(r) => r,
            Err(e) => {
                let message = format!("{e:#}");
                self.block(task, format!("orchestrator failed: {message}")).await?;
                let ev = OrchestratorEvent::OrchestratorFailed {
                    message: message.clone(),
                    cost_usd: 0.0,
                    duration_ms: t0.elapsed().as_millis() as u64,
                    transcript: None,
                };
                (ev, Handled::Failed { message, cost_usd: 0.0 })
            }
        };
        match &handled {
            Handled::Decided { outcome, cost_usd } => tracing::info!(%task, outcome, cost_usd, "orchestrator round"),
            Handled::Failed { message, .. } => tracing::warn!(%task, "orchestrator round failed, task blocked: {message}"),
            Handled::Skipped => {}
        }
        self.store.append(&stream, ExpectedVersion::Exact(1), vec![NewEvent::from_domain(&result, self.meta(task, started_id))?]).await?;
        Ok(handled)
    }

    /// Block the orchestrated task (only while it is still open).
    async fn block(&self, task: TaskId, reason: String) -> anyhow::Result<()> {
        self.append_parent(task, vec![TaskEvent::TaskBlocked { stage: None, reason }]).await
    }

    /// Append to the orchestrated task while it is open (other events may land meanwhile).
    async fn append_parent(&self, task: TaskId, events: Vec<TaskEvent>) -> anyhow::Result<()> {
        for _ in 0..5 {
            let l = self.load(task).await?;
            if l.state.status != TaskStatus::Open {
                return Ok(());
            }
            let new = events.iter().map(|e| NewEvent::from_domain(e, self.meta(task, None))).collect::<Result<Vec<_>, _>>()?;
            match self.store.append(&task.stream_id(), ExpectedVersion::Exact(l.state.version), new).await {
                Ok(_) => return Ok(()),
                Err(StoreError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("task {task} kept changing")
    }

    /// Append `make(state)` to a subtask at its current version. `false` when `make`
    /// refused (the subtask is no longer in the expected state).
    async fn append_child(&self, task: TaskId, make: impl Fn(&TaskState) -> Option<TaskEvent>) -> anyhow::Result<bool> {
        for _ in 0..5 {
            let state = self.load(task).await?.state;
            let Some(ev) = make(&state) else { return Ok(false) };
            let new = vec![NewEvent::from_domain(&ev, self.meta(task, None))?];
            match self.store.append(&task.stream_id(), ExpectedVersion::Exact(state.version), new).await {
                Ok(_) => return Ok(true),
                Err(StoreError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(false)
    }

    /// Build the context, run the agent, apply its decision.
    async fn round(
        &self,
        task: TaskId,
        state: &TaskState,
        id: OrchestratorId,
        why: &str,
    ) -> anyhow::Result<(OrchestratorEvent, Handled)> {
        let t0 = Instant::now();
        let f = &self.factory;
        let o = &f.orchestrator;
        if state.orchestrator_rounds >= o.max_rounds {
            let reason = format!("orchestrator round limit reached ({} rounds)", o.max_rounds);
            self.block(task, reason.clone()).await?;
            let ev = OrchestratorEvent::OrchestratorDecided {
                summary: reason,
                outcome: "blocked".into(),
                cost_usd: 0.0,
                usage: Default::default(),
                duration_ms: 0,
                transcript: None,
            };
            return Ok((ev, Handled::Decided { outcome: "blocked".into(), cost_usd: 0.0 }));
        }
        let seen = self.store.head_seq().await?;
        let ctx = self.context(task, state, why).await?;

        let workdir = self.data_dir.join("orchestrator-work").join(id.to_string());
        let checkout = checkout(&f.repo, &self.fresh_base().await, &workdir).await;
        if let Err(e) = &checkout {
            tracing::warn!(%task, "orchestrator: no checkout of the repository, planning without it: {e:#}");
            tokio::fs::create_dir_all(&workdir).await?;
        }
        let transcripts = self.data_dir.join("transcripts");
        tokio::fs::create_dir_all(&transcripts).await?;
        let transcript_path = transcripts.join(format!("orchestrator-{id}.jsonl"));
        let req = AgentRequest {
            prompt: build_prompt(&ctx),
            workdir: workdir.clone(),
            transcript_path: transcript_path.clone(),
            model: Some(o.model.clone()),
            budget_usd: Some(o.budget_usd),
            permission_mode: None,
            allowed_tools: ["Read", "Grep", "Glob", "Bash(git log:*)", "Bash(git show:*)", "Bash(ls:*)"].map(String::from).to_vec(),
            with_user_mcp: false,
            timeout: o.timeout,
            tools: Some(["Read", "Grep", "Glob", "Bash"].map(String::from).to_vec()),
            container: None,
            env: Default::default(),
            session: SessionMode::Ephemeral,
            mcp_config: None,
            append_system_prompt: None,
            partial_messages: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let out = self.runtime.run(&req, tx).await;
        match checkout {
            Ok(()) => remove_checkout(&f.repo, &workdir).await,
            Err(_) => {
                let _ = tokio::fs::remove_dir_all(&workdir).await;
            }
        }
        let transcript = transcript_path.exists().then(|| transcript_path.display().to_string());
        let cost_usd = out.cost_usd;
        let fail = |message: String| OrchestratorEvent::OrchestratorFailed {
            message,
            cost_usd,
            duration_ms: t0.elapsed().as_millis() as u64,
            transcript: transcript.clone(),
        };
        let decision = match &out.status {
            OutcomeStatus::Failed { class, message, .. } => Err(format!("agent run failed [{}]: {message}", class.as_str())),
            OutcomeStatus::Succeeded => parse_decision(out.summary.as_deref().unwrap_or_default(), &ctx),
        };
        let d = match decision {
            Ok(d) => d,
            Err(message) => {
                self.block(task, format!("orchestrator failed: {message}")).await?;
                return Ok((fail(message.clone()), Handled::Failed { message, cost_usd }));
            }
        };

        let applied = self.apply(task, &ctx, &d).await?;
        let mut summary = d.full_summary();
        for n in &applied.notes {
            summary.push_str(&format!("\n- {n}"));
        }
        let mut events = vec![TaskEvent::OrchestratorStepped {
            run: id.0,
            summary: summary.clone(),
            plan: d.plan.clone(),
            created: applied.created,
            started: applied.started,
            resumed: applied.resumed,
            cancelled: applied.cancelled,
            seen,
        }];
        match &d.outcome {
            Outcome::Done => events.push(TaskEvent::TaskCompleted { branch: None }),
            Outcome::Blocked(reason) => events.push(TaskEvent::TaskBlocked { stage: None, reason: reason.clone() }),
            Outcome::Continue => {}
        }
        self.append_parent(task, events).await?;
        let outcome = d.outcome.as_str().to_owned();
        let ev = OrchestratorEvent::OrchestratorDecided {
            summary,
            outcome: outcome.clone(),
            cost_usd,
            usage: out.usage,
            duration_ms: t0.elapsed().as_millis() as u64,
            transcript,
        };
        Ok((ev, Handled::Decided { outcome, cost_usd }))
    }

    /// Where new subtask branches start: `<remote>/<base>` for a GitHub factory
    /// (fetched first), else the factory's `base_ref`.
    async fn fresh_base(&self) -> String {
        let f = &self.factory;
        match &f.github {
            Some(g) => {
                let base = g.base.clone().unwrap_or_else(|| f.base_ref.clone());
                wh_runner::worktree::Worktree::fetch_base(&f.repo, &g.remote, &base).await.unwrap_or_else(|e| {
                    tracing::warn!("orchestrator: fetching {}/{base} failed: {e:#}", g.remote);
                    f.base_ref.clone()
                })
            }
            None => f.base_ref.clone(),
        }
    }

    async fn context(&self, task: TaskId, state: &TaskState, why: &str) -> anyhow::Result<Context> {
        let f = &self.factory;
        let o = &f.orchestrator;
        wh_metrics::catch_up_all(&self.store).await?;
        let pool = self.store.pool();
        let mut subtasks = Vec::new();
        for c in wh_metrics::queries::children(pool, task.0).await? {
            let id = TaskId(c.task_id);
            let s = self.load(id).await?.state;
            let has_children = !wh_metrics::queries::children(pool, c.task_id).await?.is_empty();
            subtasks.push(Subtask {
                id,
                title: s.title.clone(),
                body: s.body.clone(),
                status: status_name(&s.status).into(),
                stage: match &s.status {
                    TaskStatus::Running { stage } | TaskStatus::AwaitingInput { stage } | TaskStatus::AwaitingGate { stage, .. } => {
                        Some(stage.clone())
                    }
                    _ => None,
                },
                blocked_reason: match &s.status {
                    TaskStatus::Blocked { reason } => Some(reason.clone()),
                    _ => None,
                },
                last_summary: s
                    .results
                    .iter()
                    .rev()
                    .find(|r| r.outcome != StageOutcome::Skipped)
                    .and_then(|r| r.summary.clone()),
                pr_url: s.pr.as_ref().map(|p| p.url.clone()),
                merged: s.status == TaskStatus::Done && s.pr.is_some(),
                has_children,
                resumes: state.orchestrator_resumes.get(&id).copied().unwrap_or(0),
                no_factory: s.factory.is_none() && !has_children,
            });
        }
        let base = match &f.github {
            Some(g) => format!("{}/{}", g.remote, g.base.clone().unwrap_or_else(|| f.base_ref.clone())),
            None => f.base_ref.clone(),
        };
        Ok(Context {
            title: state.title.clone(),
            body: state.body.clone(),
            plan: state.orchestrator_plan.clone(),
            round: state.orchestrator_rounds + 1,
            max_rounds: o.max_rounds,
            trigger: why.to_owned(),
            subtasks,
            max_running: o.max_running,
            subtasks_left: o.max_subtasks.saturating_sub(state.orchestrator_created),
            max_resumes: o.max_resumes,
            base,
            auto_merge: f.github.as_ref().is_some_and(|g| g.auto_merge),
            guidelines: o.guidelines.clone(),
        })
    }

    /// Apply a validated decision to the subtasks. Each change is made only if the
    /// subtask is still in the state the decision saw.
    async fn apply(&self, task: TaskId, ctx: &Context, d: &Decision) -> anyhow::Result<Applied> {
        let mut a = Applied::default();
        let has_children = |id: TaskId| ctx.subtasks.iter().any(|s| s.id == id && s.has_children);
        for (id, reason) in &d.cancel {
            let ok = self
                .append_child(*id, |s| {
                    (!matches!(s.status, TaskStatus::Done | TaskStatus::Cancelled))
                        .then(|| TaskEvent::TaskCancelled { reason: format!("orchestrator: {reason}") })
                })
                .await?;
            push(&mut a.cancelled, &mut a.notes, *id, ok, "cancel");
        }
        for (id, comment) in &d.resume {
            let ok = self
                .append_child(*id, |s| {
                    matches!(s.status, TaskStatus::Blocked { .. })
                        .then(|| TaskEvent::TaskResumed { stage: None, comment: Some(comment.clone()) })
                })
                .await?;
            push(&mut a.resumed, &mut a.notes, *id, ok, "resume");
        }
        for id in &d.start {
            let orchestrate = has_children(*id);
            let ok = self
                .append_child(*id, |s| {
                    (s.status == TaskStatus::Draft).then_some(TaskEvent::TaskActivated { autopilot: true, orchestrate })
                })
                .await?;
            push(&mut a.started, &mut a.notes, *id, ok, "start");
        }
        for n in &d.create {
            let id = TaskId::new();
            let ev = TaskEvent::TaskCreated {
                title: n.title.clone(),
                body: Some(n.body.clone()),
                source: TaskSource::Orchestrator,
                factory: Some(self.factory.name.clone()),
                benchmark: None,
                external_ref: None,
                parent: Some(task),
                draft: !n.start,
                autopilot: n.start,
            };
            self.store.append(&id.stream_id(), ExpectedVersion::NoStream, vec![NewEvent::from_domain(&ev, self.meta(id, None))?]).await?;
            a.created.push(id);
            if n.start {
                a.started.push(id);
            }
        }
        Ok(a)
    }
}

/// What a decision actually changed.
#[derive(Debug, Default)]
struct Applied {
    created: Vec<TaskId>,
    started: Vec<TaskId>,
    resumed: Vec<TaskId>,
    cancelled: Vec<TaskId>,
    notes: Vec<String>,
}

fn push(done: &mut Vec<TaskId>, notes: &mut Vec<String>, id: TaskId, ok: bool, what: &str) {
    if ok {
        done.push(id);
    } else {
        notes.push(format!("[{}] changed meanwhile: did not {what} it", short_id(id)));
    }
}

fn status_name(s: &TaskStatus) -> &'static str {
    match s {
        TaskStatus::Draft => "draft",
        TaskStatus::Open => "open",
        TaskStatus::Running { .. } => "running",
        TaskStatus::AwaitingGate { .. } => "awaiting_gate",
        TaskStatus::AwaitingInput { .. } => "awaiting_input",
        TaskStatus::Blocked { .. } => "blocked",
        TaskStatus::Shipped => "shipped",
        TaskStatus::Done => "done",
        TaskStatus::Cancelled => "cancelled",
    }
}

async fn git(repo: &Path, args: &[&str]) -> anyhow::Result<()> {
    let out = tokio::process::Command::new("git").arg("-C").arg(repo).args(args).output().await?;
    anyhow::ensure!(out.status.success(), "git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// A detached, read-only-by-convention worktree of `git_ref` at `path`.
async fn checkout(repo: &Path, git_ref: &str, path: &Path) -> anyhow::Result<()> {
    if let Some(p) = path.parent() {
        tokio::fs::create_dir_all(p).await?;
    }
    let path = path.to_str().ok_or_else(|| anyhow::anyhow!("path is not UTF-8"))?;
    git(repo, &["worktree", "add", "--quiet", "--detach", path, git_ref]).await
}

async fn remove_checkout(repo: &Path, path: &Path) {
    let p = path.display().to_string();
    if let Err(e) = git(repo, &["worktree", "remove", "--force", &p]).await {
        tracing::warn!("orchestrator: removing {p}: {e:#}");
        let _ = tokio::fs::remove_dir_all(path).await;
    }
}

/// Events that can trigger a round (of the task itself, or of its parent).
const TRIGGERS: [&str; 7] = ["TaskActivated", "TaskResumed", "PrMerged", "TaskCompleted", "TaskBlocked", "TaskCancelled", "PrClosed"];

impl<R: AgentRuntime + 'static> EventHandler for OrchestratorService<R> {
    fn name(&self) -> &str {
        &self.name
    }

    async fn handle(&mut self, ev: &RecordedEvent) -> anyhow::Result<()> {
        if !TRIGGERS.contains(&ev.event_type.as_str()) {
            return Ok(());
        }
        if matches!(&ev.meta.actor, Actor::System { component } if component == COMPONENT) {
            return Ok(());
        }
        let Some(task) = TaskId::from_stream_id(&ev.stream_id) else { return Ok(()) };
        let l = self.inner.load(task).await?;
        let (target, why) = match ev.event_type.as_str() {
            "TaskActivated" | "TaskResumed" => match l.self_trigger {
                Some((seq, why)) if seq == ev.global_seq && l.state.orchestrate => (task, why),
                _ => return Ok(()),
            },
            _ => match (l.state.parent, l.child_trigger) {
                (Some(parent), Some((seq, why))) if seq == ev.global_seq => (parent, why),
                _ => return Ok(()),
            },
        };
        let (inner, seq) = (self.inner.clone(), ev.global_seq);
        let run = async move {
            if let Err(e) = inner.consider(target, seq, why, false).await {
                tracing::error!(task = %target, "orchestrator failed: {e:#}");
            }
        };
        match &self.dispatch {
            Dispatch::Inline => run.await,
            Dispatch::Spawn(limit) => {
                let limit = limit.clone();
                tokio::spawn(async move {
                    let _permit = limit.acquire_owned().await;
                    run.await
                });
            }
        }
        Ok(())
    }
}
