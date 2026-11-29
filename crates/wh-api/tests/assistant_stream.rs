//! `GET /api/assistant/threads/:id/stream`: the running turn's text as it is written.

use std::{path::PathBuf, time::Duration};

use axum::{Router, body::Body, http::Request, http::StatusCode, response::Response};
use http_body_util::BodyExt;
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;
use wh_api::{AppState, Live, auth::AuthConfig};
use wh_assistant::{AssistantService, Config, Dispatch, Hub, McpLaunch, commands};
use wh_core::{Actor, ThreadId, assistant::ThreadState, session::TokenUsage};
use wh_eventstore::{EventStore, Subscription};
use wh_runner::{AgentRequest, AgentRuntime, Outcome, OutcomeStatus, Signal};

/// Writes one reply in two pieces.
struct Fake;

impl AgentRuntime for Fake {
    fn name(&self) -> &str {
        "fake"
    }

    async fn run(&self, _: &AgentRequest, tx: tokio::sync::mpsc::UnboundedSender<Signal>) -> Outcome {
        for text in ["Hel", "lo"] {
            tx.send(Signal::TextDelta { index: 0, text: text.into() }).unwrap();
        }
        tx.send(Signal::Message(json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Hello"}]}})))
            .unwrap();
        Outcome {
            status: OutcomeStatus::Succeeded,
            usage: TokenUsage::default(),
            cost_usd: 0.0,
            num_turns: 1,
            duration_ms: 1,
            summary: Some("Hello".into()),
        }
    }
}

fn app(store: &EventStore, hub: &Hub, user: &str, assistant: bool) -> Router {
    let state = AppState {
        store: store.clone(),
        factory: None,
        live: Live::detached(0),
        bench_dir: PathBuf::from("benchmarks"),
        auth: AuthConfig::acting_as(user, None),
        self_update: Default::default(),
        assistant,
        assistant_hub: hub.clone(),
    };
    wh_api::app(state, None)
}

async fn open(app: &Router, id: ThreadId) -> Response {
    let uri = format!("/api/assistant/threads/{id}/stream");
    app.clone().oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap()
}

/// The whole body; fails if the stream does not end.
async fn body(res: Response) -> String {
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "text/event-stream");
    let body = tokio::time::timeout(Duration::from_secs(5), res.into_body().collect()).await.expect("the stream ends");
    String::from_utf8(body.unwrap().to_bytes().to_vec()).unwrap()
}

fn delta(text: &str) -> String {
    format!("event: delta\ndata: {}\n\n", json!({"index": 0, "text": text}))
}

const RESET: &str = "event: reset\ndata: {}\n\n";

async fn thread(store: &EventStore) -> (ThreadId, i64) {
    let id = commands::create(store, Actor::human("thai"), None, Some("hi".into())).await.unwrap();
    let turn = ThreadState::fold(&store.read_stream(&id.stream_id()).await.unwrap()).unwrap().running.unwrap();
    (id, turn)
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn assistant_stream_follows_a_turn_for_its_owner(pool: PgPool) {
    let store = EventStore::new(pool);
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::default();
    let (id, turn) = thread(&store).await;

    assert_eq!(open(&app(&store, &hub, "eve", true), id).await.status(), StatusCode::NOT_FOUND);
    let thai = app(&store, &hub, "thai", true);
    assert_eq!(open(&thai, ThreadId::new()).await.status(), StatusCode::NOT_FOUND);
    assert!(!hub.is_open(id, turn), "nothing is opened for others");

    // Connected before the service has picked the turn up.
    let res = open(&thai, id).await;
    let config = Config {
        model: None,
        budget_usd: 0.5,
        timeout: Duration::from_secs(30),
        data_dir: tmp.path().to_owned(),
        mcp: McpLaunch { command: "/bin/wh".into(), args: vec![], env: Default::default() },
    };
    let mut svc = AssistantService::new(store.clone(), Fake, config, Dispatch::Inline).with_hub(hub.clone());
    Subscription::new(store.clone()).catch_up(&mut svc).await.unwrap();
    assert_eq!(body(res).await, [delta("Hel"), delta("lo"), RESET.into()].concat());

    // Idle now.
    assert_eq!(body(open(&thai, id).await).await, "");
    assert!(!hub.is_open(id, turn));
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn assistant_stream_ends_at_once_without_an_assistant(pool: PgPool) {
    let store = EventStore::new(pool);
    let hub = Hub::default();
    let (id, turn) = thread(&store).await;
    assert_eq!(body(open(&app(&store, &hub, "thai", false), id).await).await, "");
    assert!(!hub.is_open(id, turn));
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn assistant_stream_resets_and_replays_when_it_lags(pool: PgPool) {
    let store = EventStore::new(pool);
    let hub = Hub::default();
    let (id, turn) = thread(&store).await;
    let running = hub.open(id, turn);
    hub.delta(id, turn, 0, "so far ");
    // A late client first gets the text so far.
    let res = open(&app(&store, &hub, "thai", true), id).await;
    // More than the channel holds, while the client reads nothing.
    let more = wh_assistant::live::CAPACITY + 10;
    for _ in 0..more {
        hub.delta(id, turn, 0, "x");
    }
    let all = format!("so far {}", "x".repeat(more));
    let mut res = res.into_body();
    let mut got = String::new();
    let want = [delta("so far "), RESET.into(), delta(&all)].concat();
    while got.len() < want.len() {
        let frame = tokio::time::timeout(Duration::from_secs(5), res.frame()).await.unwrap().unwrap().unwrap();
        got.push_str(std::str::from_utf8(&frame.into_data().unwrap()).unwrap());
    }
    assert_eq!(got, want);
    drop(running);
    let end = tokio::time::timeout(Duration::from_secs(5), res.collect()).await.unwrap().unwrap();
    assert!(end.to_bytes().is_empty());
}
