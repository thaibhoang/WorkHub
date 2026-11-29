use std::{collections::VecDeque, path::Path, process::Command, sync::Mutex};

use sqlx::PgPool;
use tokio::sync::mpsc::UnboundedSender;
use wh_core::{
    Actor, EventMeta, FailureClass, NewEvent, OrchestratorId, TaskId,
    session::TokenUsage,
    task::{TaskEvent, TaskSource, TaskState, TaskStatus},
};
use wh_eventstore::{EventStore, ExpectedVersion, Subscription};
use wh_factory::Factory;
use wh_orchestrator::{Dispatch, Handled, OrchestratorService, short_id};
use wh_runner::{AgentRequest, AgentRuntime, Outcome, OutcomeStatus, Signal};

/// A reply built from the prompt the model gets.
type Reply = Box<dyn Fn(&str) -> String + Send>;

/// Orchestrator model double: each reply is built from the prompt it gets.
struct Model {
    replies: Mutex<VecDeque<Reply>>,
    prompts: Mutex<Vec<String>>,
    workdirs: Mutex<Vec<(std::path::PathBuf, bool)>>,
}

impl Model {
    fn new(replies: Vec<Reply>) -> &'static Self {
        Box::leak(Box::new(Self { replies: Mutex::new(replies.into()), prompts: Mutex::default(), workdirs: Mutex::default() }))
    }
    fn calls(&self) -> usize {
        self.prompts.lock().unwrap().len()
    }
    fn prompt(&self, i: usize) -> String {
        self.prompts.lock().unwrap()[i].clone()
    }
}

impl AgentRuntime for &'static Model {
    fn name(&self) -> &str {
        "model"
    }
    async fn run(&self, req: &AgentRequest, _tx: UnboundedSender<Signal>) -> Outcome {
        self.prompts.lock().unwrap().push(req.prompt.clone());
        self.workdirs.lock().unwrap().push((req.workdir.clone(), req.workdir.join("README.md").exists()));
        let reply = self.replies.lock().unwrap().pop_front().map(|f| f(&req.prompt)).unwrap_or_default();
        if reply == "CRASH" {
            return Outcome {
                status: OutcomeStatus::Failed { class: FailureClass::UsageLimit, message: "limit".into(), retryable: false },
                usage: TokenUsage::default(),
                cost_usd: 0.0,
                num_turns: 1,
                duration_ms: 5,
                summary: None,
            };
        }
        Outcome {
            status: OutcomeStatus::Succeeded,
            usage: TokenUsage { input_tokens: 100, output_tokens: 10, ..Default::default() },
            cost_usd: 0.03,
            num_turns: 1,
            duration_ms: 5,
            summary: Some(reply),
        }
    }
}

fn reply(f: impl Fn(&str) -> String + Send + 'static) -> Reply {
    Box::new(f)
}

fn json(v: serde_json::Value) -> String {
    format!("Thinking it over.\n{v}")
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn setup() -> (tempfile::TempDir, Factory) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "hi").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "init"]);
    let f = dir.path().join("factory");
    std::fs::create_dir_all(&f).unwrap();
    std::fs::write(f.join("a.md"), "ROLE").unwrap();
    std::fs::write(f.join("orch.md"), "POLICY: small steps").unwrap();
    std::fs::write(
        f.join("factory.yaml"),
        "name: test\nrepo: ../repo\nbase_ref: main\nstages:\n  - { id: implement, agent: a }\nagents:\n  a: { prompt: a.md }\n\
         orchestrator: { prompt: orch.md, max_running: 1, max_resumes: 1 }\n",
    )
    .unwrap();
    (dir, Factory::load(&f.join("factory.yaml")).unwrap())
}

async fn append(store: &EventStore, task: TaskId, ev: TaskEvent) {
    let meta = EventMeta::new(task.0, Actor::System { component: "test".into() });
    store.append(&task.stream_id(), ExpectedVersion::Any, vec![NewEvent::from_domain(&ev, meta).unwrap()]).await.unwrap();
}

async fn create(store: &EventStore, title: &str, parent: Option<TaskId>, factory: Option<&str>) -> TaskId {
    let task = TaskId::new();
    let ev = TaskEvent::TaskCreated {
        title: title.into(),
        body: Some(format!("{title} body")),
        source: TaskSource::Cli,
        factory: factory.map(Into::into),
        benchmark: None,
        external_ref: None,
        parent,
        draft: true,
        autopilot: false,
    };
    append(store, task, ev).await;
    task
}

async fn state(store: &EventStore, task: TaskId) -> TaskState {
    let events = store.read_stream(&task.stream_id()).await.unwrap();
    TaskState::fold(events.iter().map(|e| (e.stream_version, e.decode::<TaskEvent>().unwrap())))
}

async fn children(store: &EventStore, task: TaskId) -> Vec<TaskId> {
    wh_metrics::catch_up_all(store).await.unwrap();
    wh_metrics::queries::children(store.pool(), task.0).await.unwrap().into_iter().map(|c| TaskId(c.task_id)).collect()
}

fn service(store: &EventStore, f: &Factory, model: &'static Model) -> OrchestratorService<&'static Model> {
    OrchestratorService::new(store.clone(), f.clone(), model, std::env::temp_dir().join("wh-orch-test"), Dispatch::Inline)
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn plans_starts_subtasks_in_order_and_completes(pool: PgPool) {
    let (_dir, f) = setup();
    let store = EventStore::new(pool);
    let parent = create(&store, "Big feature", None, Some("test")).await;
    let schema = create(&store, "Schema", Some(parent), Some("test")).await;
    let api = create(&store, "API", Some(parent), Some("test")).await;
    let (s, a) = (short_id(schema), short_id(api));
    let model = Model::new(vec![
        // Round 1: schema first, API depends on it; a UI subtask is missing.
        reply(move |_| json(serde_json::json!({
            "summary": "schema first", "plan": "schema, then API, then UI",
            "start": [s.clone()],
            "create": [{"title": "UI", "body": "Screens for it", "start": false}],
            "outcome": "continue"
        }))),
        // Round 2: schema merged; start API.
        reply(move |_| json(serde_json::json!({"summary": "API next", "plan": "API, then UI", "start": [a.clone()], "outcome": "continue"}))),
        // Round 3: API blocked; resume it.
        reply(move |p| {
            let id = p.split("## [").find(|s| s.contains("] API")).unwrap()[..8].to_owned();
            json(serde_json::json!({"summary": "retry", "resume": [{"task": id, "comment": "run the migration first"}], "outcome": "continue"}))
        }),
        // Round 4: API merged; start the UI it created.
        reply(|p| {
            let id = p.split("## [").find(|s| s.contains("] UI")).unwrap()[..8].to_owned();
            json(serde_json::json!({"summary": "UI last", "start": [id], "outcome": "continue"}))
        }),
        // Round 5: everything merged.
        reply(|_| json(serde_json::json!({"summary": "all merged", "outcome": "done"}))),
    ]);
    let mut svc = service(&store, &f, model);
    let sub = Subscription::new(store.clone());

    append(&store, parent, TaskEvent::TaskActivated { autopilot: true, orchestrate: true }).await;
    sub.catch_up(&mut svc).await.unwrap();
    assert_eq!(model.calls(), 1);
    let p0 = model.prompt(0);
    for needle in ["Big feature body", "] Schema", "] API", "POLICY: small steps", "the task was started", "At most 1 subtasks"] {
        assert!(p0.contains(needle), "missing {needle:?}");
    }
    assert!(model.workdirs.lock().unwrap()[0].1, "the agent reads a checkout of the repository");
    assert!(!model.workdirs.lock().unwrap()[0].0.exists(), "the checkout is removed afterwards");
    let st = state(&store, schema).await;
    assert_eq!((st.status.clone(), st.autopilot, st.orchestrate), (TaskStatus::Open, true, false));
    assert_eq!(state(&store, api).await.status, TaskStatus::Draft);
    let kids = children(&store, parent).await;
    assert_eq!(kids.len(), 3);
    let ui = kids[2];
    assert_eq!((state(&store, ui).await.title, state(&store, ui).await.status), ("UI".to_owned(), TaskStatus::Draft));
    let ps = state(&store, parent).await;
    assert_eq!((ps.status.clone(), ps.orchestrator_rounds, ps.orchestrator_created), (TaskStatus::Open, 1, 1));
    assert_eq!(ps.orchestrator_plan.as_deref(), Some("schema, then API, then UI"));

    // Redelivery: nothing runs twice.
    let mut again = service(&store, &f, model);
    store.save_checkpoint(again.consumer_name(), 0).await.unwrap();
    sub.catch_up(&mut again).await.unwrap();
    assert_eq!(model.calls(), 1);

    append(&store, schema, TaskEvent::PrMerged { merged_at: None, merged_by: None }).await;
    sub.catch_up(&mut svc).await.unwrap();
    assert_eq!(model.calls(), 2);
    assert!(model.prompt(1).contains("was merged") && model.prompt(1).contains("schema, then API, then UI"));
    assert_eq!(state(&store, api).await.status, TaskStatus::Open);

    append(&store, api, TaskEvent::TaskBlocked { stage: Some("implement".into()), reason: "tests fail".into() }).await;
    sub.catch_up(&mut svc).await.unwrap();
    assert_eq!(model.calls(), 3);
    assert!(model.prompt(2).contains("Blocked because: tests fail"));
    let resumed = store.read_stream(&api.stream_id()).await.unwrap().last().unwrap().decode::<TaskEvent>().unwrap();
    assert_eq!(resumed, TaskEvent::TaskResumed { stage: None, comment: Some("run the migration first".into()) });

    append(&store, api, TaskEvent::TaskCompleted { branch: None }).await;
    sub.catch_up(&mut svc).await.unwrap();
    assert_eq!(state(&store, ui).await.status, TaskStatus::Open);
    append(&store, ui, TaskEvent::TaskCompleted { branch: None }).await;
    sub.catch_up(&mut svc).await.unwrap();
    assert_eq!(model.calls(), 5);
    let ps = state(&store, parent).await;
    assert_eq!((ps.status, ps.orchestrator_rounds), (TaskStatus::Done, 5));
    assert_eq!(ps.orchestrator_resumes.get(&api), Some(&1));
    let run = OrchestratorId::for_trigger(parent, store.read_stream(&ui.stream_id()).await.unwrap().last().unwrap().global_seq);
    let types: Vec<String> = store.read_stream(&run.stream_id()).await.unwrap().into_iter().map(|e| e.event_type).collect();
    assert_eq!(types, ["OrchestratorStarted", "OrchestratorDecided"]);

    // Done: later events of subtasks start nothing.
    append(&store, schema, TaskEvent::TaskCancelled { reason: "x".into() }).await;
    sub.catch_up(&mut svc).await.unwrap();
    assert_eq!(model.calls(), 5);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn failures_and_stalls_block_the_task_and_a_resume_runs_a_round(pool: PgPool) {
    let (_dir, f) = setup();
    let store = EventStore::new(pool);
    let parent = create(&store, "Big", None, Some("test")).await;
    let model = Model::new(vec![
        reply(|_| "CRASH".into()),
        reply(|_| json(serde_json::json!({"summary": "nothing to do yet", "outcome": "continue"}))),
        reply(|_| json(serde_json::json!({"summary": "split", "create": [{"title": "Only step", "body": "b"}], "outcome": "continue"}))),
    ]);
    let mut svc = service(&store, &f, model);
    let sub = Subscription::new(store.clone());
    append(&store, parent, TaskEvent::TaskActivated { autopilot: true, orchestrate: true }).await;
    sub.catch_up(&mut svc).await.unwrap();
    assert!(matches!(state(&store, parent).await.status, TaskStatus::Blocked { reason } if reason.contains("orchestrator failed")));

    append(&store, parent, TaskEvent::TaskResumed { stage: None, comment: Some("try again".into()) }).await;
    sub.catch_up(&mut svc).await.unwrap();
    assert!(model.prompt(1).contains("a human resumed the task with this guidance: try again"));
    assert!(matches!(state(&store, parent).await.status, TaskStatus::Blocked { reason } if reason.contains("nothing underway")));

    append(&store, parent, TaskEvent::TaskResumed { stage: None, comment: None }).await;
    sub.catch_up(&mut svc).await.unwrap();
    let kids = children(&store, parent).await;
    assert_eq!(kids.len(), 1);
    let k = state(&store, kids[0]).await;
    assert_eq!((k.status, k.autopilot, k.factory.as_deref()), (TaskStatus::Open, true, Some("test")));
    assert_eq!(state(&store, parent).await.status, TaskStatus::Open);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn recover_runs_unhandled_triggers_once_and_nested_subtasks_are_orchestrated(pool: PgPool) {
    let (_dir, f) = setup();
    let store = EventStore::new(pool);
    let parent = create(&store, "Big", None, Some("test")).await;
    let group = create(&store, "Group", Some(parent), None).await;
    let _leaf = create(&store, "Leaf", Some(group), Some("test")).await;
    let other = create(&store, "Other factory", None, Some("nope")).await;
    let g = short_id(group);
    let model = Model::new(vec![
        reply(move |_| json(serde_json::json!({"summary": "go", "start": [g.clone()], "outcome": "continue"}))),
        reply(|p| {
            assert!(p.contains("] Leaf"), "the group's own round sees its subtasks");
            json(serde_json::json!({"summary": "leaf", "outcome": "blocked", "reason": "stop here"}))
        }),
    ]);
    append(&store, parent, TaskEvent::TaskActivated { autopilot: true, orchestrate: true }).await;
    append(&store, other, TaskEvent::TaskActivated { autopilot: true, orchestrate: true }).await;

    let svc = service(&store, &f, model);
    svc.start_from_head_if_new().await.unwrap();
    let mut handled = svc.recover().await.unwrap();
    handled.sort_by_key(|(t, _)| *t);
    // The parent's round starts the group, which (no factory, has subtasks) is
    // orchestrated itself and gets its own round.
    assert_eq!(handled, vec![
        (parent, Handled::Decided { outcome: "continue".into(), cost_usd: 0.03 }),
        (group, Handled::Decided { outcome: "blocked".into(), cost_usd: 0.03 }),
    ]);
    let gs = state(&store, group).await;
    assert!(gs.orchestrate && gs.autopilot);
    assert!(matches!(gs.status, TaskStatus::Blocked { .. }));
    assert!(svc.recover().await.unwrap().is_empty(), "nothing new");
    assert_eq!(model.calls(), 2);
}
