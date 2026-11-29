//! Drives the MCP server through a real MCP client over an in-memory pipe.

use std::path::PathBuf;

use rmcp::{ServiceExt, model::CallToolRequestParams, service::RunningService, RoleClient};
use serde_json::{Value, json};
use sqlx::PgPool;
use wh_api::{AppState, Live, auth::AuthConfig};
use wh_core::{
    Actor, EventMeta, NewEvent, TaskId,
    task::TaskEvent,
};
use wh_eventstore::{EventStore, ExpectedVersion};
use wh_mcp::{Confirmer, WorkHub};

struct Client {
    inner: RunningService<RoleClient, ()>,
}

impl Client {
    /// The tool's text output parsed as JSON (or as a string), and whether it is an error.
    async fn call(&self, tool: &'static str, args: Value) -> (Value, bool) {
        let args = args.as_object().cloned().unwrap_or_default();
        let res = self.inner.call_tool(CallToolRequestParams::new(tool).with_arguments(args)).await.unwrap();
        let text = serde_json::to_value(&res.content[0]).unwrap()["text"].as_str().unwrap_or_default().to_owned();
        let v = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (v, res.is_error == Some(true))
    }

    async fn ok(&self, tool: &'static str, args: Value) -> Value {
        let (v, err) = self.call(tool, args.clone()).await;
        assert!(!err, "{tool} {args} failed: {v}");
        v
    }
}

async fn connect(pool: &PgPool) -> (Client, EventStore) {
    let store = EventStore::new(pool.clone());
    let state = AppState {
        store: store.clone(),
        factory: None,
        live: Live::detached(0),
        bench_dir: PathBuf::from("benchmarks"),
        auth: AuthConfig::acting_as("thai", Some("mcp".into())),
        self_update: Default::default(),
        assistant: false,
        assistant_hub: Default::default(),
    };
    let server = WorkHub::new(state, Confirmer::new("test"));
    let (a, b) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
        if let Ok(s) = server.serve(a).await {
            let _ = s.waiting().await;
        }
    });
    let inner = ().serve(b).await.unwrap();
    (Client { inner }, store)
}

async fn system_event(store: &EventStore, task: TaskId, e: TaskEvent) {
    let meta = EventMeta::new(task.0, Actor::System { component: "test".into() });
    store.append(&task.stream_id(), ExpectedVersion::Any, vec![NewEvent::from_domain(&e, meta).unwrap()]).await.unwrap();
    wh_metrics::catch_up_all(store).await.unwrap();
}

async fn last_event(store: &EventStore, task: TaskId) -> (TaskEvent, Actor) {
    let events = store.read_stream(&task.stream_id()).await.unwrap();
    let last = events.last().unwrap();
    (last.decode().unwrap(), last.meta.actor.clone())
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn lists_its_tools(pool: PgPool) {
    let (c, _) = connect(&pool).await;
    let names: Vec<String> = c.inner.list_all_tools().await.unwrap().into_iter().map(|t| t.name.to_string()).collect();
    for want in ["overview", "create_task", "get_task", "approve_gate", "answer_questions", "cancel_task", "apply_proposal"] {
        assert!(names.iter().any(|n| n == want), "{want} missing from {names:?}");
    }
    let info = c.inner.peer_info().unwrap();
    assert!(info.instructions.as_deref().unwrap_or_default().contains("needs_confirmation"));
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn task_lifecycle_acts_as_the_user_via_mcp(pool: PgPool) {
    let (c, store) = connect(&pool).await;
    let created = c.ok("create_task", json!({"title": "Add SSE", "body": "details"})).await;
    let id = created["task_id"].as_str().unwrap().to_owned();
    let task: TaskId = id.parse().unwrap();
    let short = &id[..8];

    // A prefix works as an id; the draft shows up in the overview.
    let detail = c.ok("get_task", json!({"task": short})).await;
    assert_eq!(detail["state"]["status"], "draft");
    let ov = c.ok("overview", json!({})).await;
    assert_eq!(ov["drafts"][0]["task_id"], id.as_str());

    c.ok("start_task", json!({"task": short})).await;
    let (_, actor) = last_event(&store, task).await;
    assert_eq!(actor, Actor::Human { user: "thai".into(), via: Some("mcp".into()) });

    // Gate: approve through the tool.
    system_event(&store, task, TaskEvent::StageEntered { stage: "spec".into(), feedback: None, continuation: false }).await;
    system_event(&store, task, TaskEvent::GateRequested { gate: "spec_ok".into(), stage: "spec".into() }).await;
    let (msg, err) = c.call("reject_gate", json!({"task": short, "comment": ""})).await;
    assert!(err, "a rejection needs a comment: {msg}");
    c.ok("approve_gate", json!({"task": short, "comment": "lgtm"})).await;
    let (ev, _) = last_event(&store, task).await;
    assert!(matches!(ev, TaskEvent::GateDecided { approved: true, ref reviewer, .. } if reviewer == "thai"));

    // Questions show in get_task and are answered through the tool.
    system_event(&store, task, TaskEvent::StageEntered { stage: "impl".into(), feedback: None, continuation: false }).await;
    let session = wh_core::SessionId::new();
    let questions = vec![wh_core::Question { text: "Which DB?".into(), options: vec!["pg".into(), "sqlite".into()] }];
    system_event(&store, task, TaskEvent::AgentAsked { stage: "impl".into(), session, questions, resume: None }).await;
    let detail = c.ok("get_task", json!({"task": id})).await;
    assert_eq!(detail["state"]["pending_questions"]["questions"][0]["text"], "Which DB?");
    c.ok("answer_questions", json!({"task": short, "answers": [{"option": "pg"}], "session": session.to_string()})).await;
    let (ev, _) = last_event(&store, task).await;
    assert!(matches!(ev, TaskEvent::UserAnswered { .. }));

    // Unknown ids and bad prefixes are tool errors, not crashes.
    let (msg, err) = c.call("get_task", json!({"task": "ffffffff"})).await;
    assert!(err && msg.as_str().unwrap().contains("no task"), "{msg}");
    let (_, err) = c.call("get_task", json!({"task": "x"})).await;
    assert!(err);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn cancel_needs_a_matching_confirmation(pool: PgPool) {
    let (c, store) = connect(&pool).await;
    let created = c.ok("create_task", json!({"title": "Doomed", "start": true})).await;
    let id = created["task_id"].as_str().unwrap().to_owned();
    let task: TaskId = id.parse().unwrap();
    let before = store.read_stream(&task.stream_id()).await.unwrap().len();

    let ask = c.ok("cancel_task", json!({"task": id, "reason": "dup"})).await;
    assert_eq!(ask["needs_confirmation"], true);
    assert!(ask["action"].as_str().unwrap().contains("Doomed"), "{ask}");
    let token = ask["confirm_token"].as_str().unwrap().to_owned();
    assert_eq!(store.read_stream(&task.stream_id()).await.unwrap().len(), before, "nothing done without a token");

    // A made-up token, or the token with other arguments, only yields a new request.
    let again = c.ok("cancel_task", json!({"task": id, "reason": "dup", "confirm_token": "123.abc"})).await;
    assert_eq!(again["needs_confirmation"], true);
    let other = c.ok("cancel_task", json!({"task": id, "reason": "other", "confirm_token": token})).await;
    assert_eq!(other["needs_confirmation"], true);
    assert_eq!(store.read_stream(&task.stream_id()).await.unwrap().len(), before);

    // A prefix resolves to the same task, so the token still matches.
    let done = c.ok("cancel_task", json!({"task": &id[..8], "reason": "dup", "confirm_token": token})).await;
    assert_eq!(done["ok"], true, "{done}");
    let (ev, actor) = last_event(&store, task).await;
    assert!(matches!(ev, TaskEvent::TaskCancelled { ref reason } if reason == "dup"));
    assert_eq!(actor, Actor::Human { user: "thai".into(), via: Some("mcp".into()) });

    // The task changed, so the old token is spent.
    let again = c.ok("cancel_task", json!({"task": id, "reason": "dup", "confirm_token": token})).await;
    assert_eq!(again["needs_confirmation"], true, "{again}");
}
