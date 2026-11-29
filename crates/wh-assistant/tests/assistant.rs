use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::json;
use sqlx::PgPool;
use tokio::sync::broadcast::{self, error::TryRecvError};
use wh_assistant::{AssistantService, Config, Dispatch, Hub, Live, McpLaunch, commands};
use wh_core::{
    Actor, FailureClass, ThreadId,
    assistant::{AssistantEvent, ThreadState},
    session::TokenUsage,
};
use wh_eventstore::{EventStore, Subscription};
use wh_runner::{AgentRequest, AgentRuntime, Outcome, OutcomeStatus, SessionMode, Signal};

/// What the fake saw: the request and the MCP config file's content at run time.
type Seen = Arc<Mutex<Vec<(AgentRequest, String)>>>;

#[derive(Clone, Default)]
struct Fake {
    seen: Seen,
    /// Fail a resume with SessionLost.
    lose_sessions: bool,
    /// Take this long (to be stopped).
    slow: bool,
    /// Report a piece of text before anything else happens.
    stream: bool,
    /// End with a failure and no messages.
    fail: bool,
}

fn piece(text: &str) -> Signal {
    Signal::TextDelta { index: 0, text: text.into() }
}

fn delta(text: &str) -> Live {
    Live::Delta { index: 0, text: text.into() }
}

/// Everything a receiver got; the channel must be closed after it.
fn drain(rx: &mut broadcast::Receiver<Live>) -> Vec<Live> {
    let mut out = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(m) => out.push(m),
            Err(TryRecvError::Closed) => return out,
            Err(e) => panic!("channel left open: {e:?} after {out:?}"),
        }
    }
}

impl AgentRuntime for Fake {
    fn name(&self) -> &str {
        "fake"
    }

    async fn run(&self, req: &AgentRequest, tx: tokio::sync::mpsc::UnboundedSender<Signal>) -> Outcome {
        let cfg = std::fs::read_to_string(req.mcp_config.as_ref().unwrap()).unwrap_or_default();
        self.seen.lock().unwrap().push((req.clone(), cfg));
        let n = self.seen.lock().unwrap().len();
        if self.stream {
            tx.send(piece("Noth")).unwrap();
        }
        if self.fail {
            return Outcome::failed(FailureClass::Unknown, "boom", false, Duration::ZERO);
        }
        if self.lose_sessions && matches!(req.session, SessionMode::Resume(_)) {
            return Outcome::failed(FailureClass::SessionLost, "No conversation found", false, Duration::ZERO);
        }
        if self.slow {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        tx.send(Signal::Ready { runtime_session_id: Some(format!("rt-{n}")), model: None }).unwrap();
        tx.send(Signal::Message(json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "tu", "name": "mcp__workhub__overview", "input": {}},
        ]}})))
        .unwrap();
        tx.send(Signal::Message(json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "tu", "content": "{\"blocked\":[]}"},
        ]}})))
        .unwrap();
        if self.stream {
            tx.send(piece("ing")).unwrap();
        }
        tx.send(Signal::Message(json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Nothing is blocked."}]}})))
            .unwrap();
        Outcome {
            status: OutcomeStatus::Succeeded,
            usage: TokenUsage::default(),
            cost_usd: 0.1,
            num_turns: 2,
            duration_ms: 5,
            summary: Some("Nothing is blocked.".into()),
        }
    }
}

fn config(dir: &std::path::Path) -> Config {
    Config {
        model: Some("m".into()),
        budget_usd: 0.5,
        timeout: Duration::from_secs(30),
        data_dir: dir.to_owned(),
        mcp: McpLaunch {
            command: "/bin/wh".into(),
            args: vec!["--factory".into(), "f.yaml".into()],
            env: BTreeMap::from([("DATABASE_URL".into(), "postgres://secret".into())]),
        },
    }
}

fn thai() -> Actor {
    Actor::human("thai")
}

async fn events(store: &EventStore, id: ThreadId) -> Vec<AssistantEvent> {
    store.read_stream(&id.stream_id()).await.unwrap().iter().map(|e| e.decode().unwrap()).collect()
}

async fn state(store: &EventStore, id: ThreadId) -> ThreadState {
    ThreadState::fold(&store.read_stream(&id.stream_id()).await.unwrap()).unwrap()
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn turns_record_the_conversation_and_resume_it(pool: PgPool) {
    let store = EventStore::new(pool.clone());
    let tmp = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let mut svc = AssistantService::new(store.clone(), fake.clone(), config(tmp.path()), Dispatch::Inline);

    let id = commands::create(&store, thai(), None, Some("What is blocked?".into())).await.unwrap();
    // A turn is running until the service handles it: a second message waits.
    let busy = commands::post(&store, thai(), id, "and?").await;
    assert!(matches!(busy, Err(commands::CommandError::Busy(_))), "{busy:?}");

    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();
    let evs = events(&store, id).await;
    assert!(matches!(&evs[0], AssistantEvent::ThreadStarted { user, title } if user == "thai" && title == "What is blocked?"));
    assert!(matches!(&evs[3], AssistantEvent::ToolCalled { tool, .. } if tool == "overview"));
    assert!(matches!(&evs[4], AssistantEvent::ToolReturned { is_error: false, .. }));
    assert!(matches!(&evs[5], AssistantEvent::AssistantReplied { text } if text == "Nothing is blocked."));
    assert!(matches!(&evs[6], AssistantEvent::TurnCompleted { runtime_session_id: Some(s), .. } if s == "rt-1"));
    assert_eq!(evs.len(), 7, "the summary is not recorded twice");

    {
        let seen = fake.seen.lock().unwrap();
        let (req, cfg) = &seen[0];
        assert_eq!(req.prompt, "What is blocked?");
        assert_eq!(req.session, SessionMode::Persist);
        assert_eq!(req.tools, Some(vec![]));
        assert_eq!(req.allowed_tools, vec!["mcp__workhub".to_owned()]);
        assert!(req.env.is_empty(), "the agent itself gets no credentials");
        assert!(req.append_system_prompt.as_deref().unwrap().contains("assistant for thai"));
        let cfg: serde_json::Value = serde_json::from_str(cfg).unwrap();
        let server = &cfg["mcpServers"]["workhub"];
        assert_eq!(server["command"], "/bin/wh");
        assert_eq!(server["args"], json!(["mcp", "--factory", "f.yaml", "--actor", "thai", "--via", format!("assistant:{id}")]));
        assert_eq!(server["env"]["DATABASE_URL"], "postgres://secret");
        assert!(!req.mcp_config.as_ref().unwrap().exists(), "the config with credentials is removed after the turn");
    }

    commands::post(&store, thai(), id, "Thanks").await.unwrap();
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();
    {
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen[1].0.session, SessionMode::Resume("rt-1".into()));
        assert_eq!(seen[1].0.prompt, "Thanks");
    }
    let s = state(&store, id).await;
    assert_eq!((s.turns, s.running, s.runtime_session_id.as_deref()), (2, None, Some("rt-2")));

    // Read model (`wh serve` keeps it following the log).
    wh_metrics::catch_up_all(&store).await.unwrap();
    let rows = wh_metrics::assistant::threads(&pool, "thai", false, 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].status.as_str(), rows[0].turns), ("idle", 2));
    assert!((rows[0].cost_usd - 0.2).abs() < 1e-9);
    assert_eq!(rows[0].last_message.as_deref(), Some("Nothing is blocked."));

    // Someone else cannot use the thread.
    let other = commands::post(&store, Actor::human("eve"), id, "hi").await;
    assert!(matches!(other, Err(commands::CommandError::NotYours)));
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn a_lost_session_is_replayed_into_a_new_one(pool: PgPool) {
    let store = EventStore::new(pool);
    let tmp = tempfile::tempdir().unwrap();
    let fake = Fake { lose_sessions: true, ..Default::default() };
    let mut svc = AssistantService::new(store.clone(), fake.clone(), config(tmp.path()), Dispatch::Inline);
    let id = commands::create(&store, thai(), None, Some("first".into())).await.unwrap();
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();
    commands::post(&store, thai(), id, "second").await.unwrap();
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();

    {
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "first turn, failed resume, replay");
        assert_eq!(seen[2].0.session, SessionMode::Persist);
        assert!(seen[2].0.prompt.contains("User: first") && seen[2].0.prompt.ends_with("second"), "{}", seen[2].0.prompt);
    }
    assert!(matches!(events(&store, id).await.last(), Some(AssistantEvent::TurnCompleted { runtime_session_id: Some(s), .. }) if s == "rt-3"));
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn stop_aborts_a_running_turn(pool: PgPool) {
    let store = EventStore::new(pool);
    let tmp = tempfile::tempdir().unwrap();
    let fake = Fake { slow: true, ..Default::default() };
    let mut svc = AssistantService::new(store.clone(), fake, config(tmp.path()), Dispatch::Spawn);
    let id = commands::create(&store, thai(), None, Some("slow one".into())).await.unwrap();
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();
    assert_eq!(svc.running(), vec![id]);

    assert!(commands::stop(&store, thai(), id).await.unwrap());
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();
    assert!(svc.running().is_empty());
    assert!(matches!(events(&store, id).await.last(), Some(AssistantEvent::TurnStopped { .. })));
    assert_eq!(state(&store, id).await.running, None);
    assert!(!commands::stop(&store, thai(), id).await.unwrap(), "nothing left to stop");
    // The thread takes messages again.
    commands::post(&store, thai(), id, "again").await.unwrap();
}

/// A thread whose turn is waiting, followed before the service runs it.
async fn followed(store: &EventStore, hub: &Hub) -> (ThreadId, i64, broadcast::Receiver<Live>) {
    let id = commands::create(store, thai(), None, Some("What is blocked?".into())).await.unwrap();
    let turn = state(store, id).await.running.unwrap();
    (id, turn, hub.subscribe(id, turn).1)
}

fn service(store: &EventStore, fake: Fake, dir: &std::path::Path, hub: &Hub, dispatch: Dispatch) -> AssistantService<Fake> {
    AssistantService::new(store.clone(), fake, config(dir), dispatch).with_hub(hub.clone())
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn hub_gets_the_text_then_a_reset_and_closes(pool: PgPool) {
    let store = EventStore::new(pool);
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::default();
    let fake = Fake { stream: true, ..Default::default() };
    let mut svc = service(&store, fake.clone(), tmp.path(), &hub, Dispatch::Inline);
    let (id, turn, mut rx) = followed(&store, &hub).await;
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();

    assert_eq!(drain(&mut rx), vec![delta("Noth"), delta("ing"), Live::Reset]);
    assert!(!hub.is_open(id, turn));
    assert!(fake.seen.lock().unwrap()[0].0.partial_messages);
    assert_eq!(events(&store, id).await.len(), 7, "deltas are not recorded");
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn hub_closes_after_a_failed_turn(pool: PgPool) {
    let store = EventStore::new(pool);
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::default();
    let fake = Fake { stream: true, fail: true, ..Default::default() };
    let mut svc = service(&store, fake, tmp.path(), &hub, Dispatch::Inline);
    let (id, turn, mut rx) = followed(&store, &hub).await;
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();

    assert_eq!(drain(&mut rx), vec![delta("Noth"), Live::Reset]);
    assert!(!hub.is_open(id, turn));
    assert!(matches!(events(&store, id).await.last(), Some(AssistantEvent::TurnFailed { .. })));
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn hub_resets_between_a_lost_session_and_its_replay(pool: PgPool) {
    let store = EventStore::new(pool);
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::default();
    let fake = Fake { stream: true, lose_sessions: true, ..Default::default() };
    let mut svc = service(&store, fake, tmp.path(), &hub, Dispatch::Inline);
    let (id, _, _) = followed(&store, &hub).await;
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();
    commands::post(&store, thai(), id, "second").await.unwrap();
    let turn = state(&store, id).await.running.unwrap();
    let (_, mut rx) = hub.subscribe(id, turn);
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();

    assert_eq!(drain(&mut rx), vec![delta("Noth"), Live::Reset, delta("Noth"), delta("ing"), Live::Reset]);
    assert!(!hub.is_open(id, turn));
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn hub_closes_when_a_turn_is_stopped(pool: PgPool) {
    let store = EventStore::new(pool);
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::default();
    let fake = Fake { stream: true, slow: true, ..Default::default() };
    let mut svc = service(&store, fake, tmp.path(), &hub, Dispatch::Spawn);
    let (id, turn, mut rx) = followed(&store, &hub).await;
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();
    // `slow` sleeps before anything but the first piece.
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap(), Ok(delta("Noth")));

    commands::stop(&store, thai(), id).await.unwrap();
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();
    assert!(!hub.is_open(id, turn));
    assert_eq!(drain(&mut rx), vec![]);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn recover_fails_turns_left_running(pool: PgPool) {
    let store = EventStore::new(pool);
    let tmp = tempfile::tempdir().unwrap();
    let svc = AssistantService::new(store.clone(), Fake::default(), config(tmp.path()), Dispatch::Inline);
    let dangling = commands::create(&store, thai(), None, Some("lost".into())).await.unwrap();
    let idle = commands::create(&store, thai(), Some("empty".into()), None).await.unwrap();
    assert_eq!(svc.recover().await.unwrap(), vec![dangling]);
    assert!(matches!(events(&store, dangling).await.last(), Some(AssistantEvent::TurnFailed { class: FailureClass::Infra, .. })));
    assert_eq!(events(&store, idle).await.len(), 1);
    assert!(svc.recover().await.unwrap().is_empty());
}
