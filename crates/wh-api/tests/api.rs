use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use wh_api::{
    AppState, Live,
    commands::{self, CommandError, NewTask},
};
use wh_core::{
    Actor, Answer, EventMeta, NewEvent, ProposalId, Question, ScoreId, SessionId, TaskId,
    proposal::ProposalEvent,
    score::ScoreEvent,
    session::{SessionEvent, TokenUsage},
    task::{StageOutcome, TaskEvent, TaskSource},
};
use wh_eventstore::{EventStore, ExpectedVersion};
use wh_factory::Factory;

fn factory() -> Factory {
    Factory::load(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../factory/factory.yaml"))).unwrap()
}

fn app(pool: &PgPool, factory: Option<Factory>) -> (Router, EventStore) {
    let store = EventStore::new(pool.clone());
    let state = AppState { store: store.clone(), factory: factory.map(Arc::new), live: Live::detached(0), bench_dir: PathBuf::from("benchmarks"), auth: Default::default(), self_update: Default::default(), assistant: false, assistant_hub: Default::default() };
    (wh_api::app(state, None), store)
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder().method(method).uri(uri).header("content-type", "application/json");
    let req = req.body(body.map(|b| Body::from(b.to_string())).unwrap_or_default()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn append(store: &EventStore, stream: &str, ev: NewEvent) {
    store.append(stream, ExpectedVersion::Any, vec![ev]).await.unwrap();
}

fn sys(task: TaskId) -> EventMeta {
    EventMeta::new(task.0, Actor::System { component: "test".into() })
}

async fn task_ev(store: &EventStore, task: TaskId, e: TaskEvent) {
    append(store, &task.stream_id(), NewEvent::from_domain(&e, sys(task)).unwrap()).await;
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn answer_is_validated_and_recorded_once(pool: PgPool) {
    let (_, store) = app(&pool, None);
    let user = || Actor::human("thai");
    let new = NewTask { title: "t".into(), body: None, source: TaskSource::Cli, factory: None, parent: None, start: true, autopilot: false };
    let task = commands::create_task(&store, user(), new).await.unwrap();
    let one = |option: Option<&str>, text: Option<&str>| {
        vec![Answer { option: option.map(Into::into), text: text.map(Into::into) }]
    };
    let events = async || store.read_stream(&task.stream_id()).await.unwrap();

    let res = commands::answer(&store, user(), task, None, one(None, Some("x"))).await;
    assert!(matches!(res, Err(CommandError::InvalidState(m)) if m.contains("not waiting")));

    let session = SessionId::new();
    task_ev(&store, task, TaskEvent::StageEntered { stage: "impl".into(), feedback: None, continuation: false }).await;
    let questions = vec![Question { text: "Which?".into(), options: vec!["A".into(), "B".into()] }];
    task_ev(&store, task, TaskEvent::AgentAsked { stage: "impl".into(), session, questions, resume: None }).await;
    let before = events().await.len();

    let two = [one(Some("A"), None), one(Some("B"), None)].concat();
    for bad in [vec![], two, one(None, None), one(None, Some("  ")), one(Some("C"), None)] {
        let res = commands::answer(&store, user(), task, None, bad.clone()).await;
        assert!(matches!(res, Err(CommandError::InvalidState(_))), "{bad:?}");
    }
    let res = commands::answer(&store, user(), task, Some(SessionId::new()), one(Some("A"), None)).await;
    assert!(matches!(res, Err(CommandError::Conflict)));
    assert_eq!(events().await.len(), before, "nothing appended by refused answers");

    commands::answer(&store, user(), task, Some(session), one(Some("B"), Some("because"))).await.unwrap();
    let all = events().await;
    assert_eq!(all.len(), before + 1);
    let last = all.last().unwrap();
    assert_eq!(last.meta.actor, user());
    assert_eq!(
        last.decode::<TaskEvent>().unwrap(),
        TaskEvent::UserAnswered { stage: "impl".into(), answers: one(Some("B"), Some("because")), user: "thai".into() }
    );

    let res = commands::answer(&store, user(), task, None, one(Some("A"), None)).await;
    assert!(matches!(res, Err(CommandError::InvalidState(_))), "answering twice");
    assert_eq!(events().await.len(), before + 1);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn answer_to_several_questions_takes_one_value_each(pool: PgPool) {
    let (_, store) = app(&pool, None);
    let user = || Actor::human("thai");
    let task = TaskId::new();
    task_ev(&store, task, TaskEvent::StageEntered { stage: "impl".into(), feedback: None, continuation: false }).await;
    let q = |text: &str| Question { text: text.into(), options: vec!["A".into()] };
    let asked = TaskEvent::AgentAsked {
        stage: "impl".into(),
        session: SessionId::new(),
        questions: vec![q("one"), q("two")],
        resume: None,
    };
    task_ev(&store, task, asked).await;
    let option = Answer { option: Some("A".into()), text: None };
    let both = Answer { option: Some("A".into()), text: Some("and".into()) };
    let res = commands::answer(&store, user(), task, None, vec![both, option.clone()]).await;
    assert!(matches!(res, Err(CommandError::InvalidState(_))));
    let text = Answer { option: None, text: Some("free".into()) };
    commands::answer(&store, user(), task, None, vec![option, text]).await.unwrap();
}

async fn ask(store: &EventStore, task: TaskId, stage: &str, questions: Vec<Question>) -> SessionId {
    let session = SessionId::new();
    task_ev(store, task, TaskEvent::AgentAsked { stage: stage.into(), session, questions, resume: None }).await;
    session
}

/// Decoded as stored, so optional fields of `StageEntered` take their defaults.
fn stage_entered(stage: &str) -> TaskEvent {
    serde_json::from_value(json!({ "type": "StageEntered", "stage": stage })).unwrap()
}

fn question(text: &str, options: &[&str]) -> Question {
    Question { text: text.into(), options: options.iter().map(|o| o.to_string()).collect() }
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn answer_endpoint_records_the_current_user_once(pool: PgPool) {
    wh_api::auth::add_user(&pool, "thai", "correct horse battery").await.unwrap();
    let (app, store) = auth_app(&pool);
    let (_, headers, _) = raw(&app, login_req("thai", "correct horse battery", "1.1.1.1")).await;
    let cookie = headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let post = |task: TaskId, body: Value| {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/tasks/{task}/answer"))
            .header("content-type", "application/json")
            .header("cookie", &cookie)
            .header("origin", "https://wh.example.com")
            .body(Body::from(body.to_string()))
            .unwrap();
        let app = app.clone();
        async move { raw(&app, req).await.0 }
    };

    let task = TaskId::new();
    task_ev(&store, task, stage_entered("impl")).await;
    let session = ask(&store, task, "impl", vec![question("Which?", &["A", "B"])]).await;
    let len = async || store.read_stream(&task.stream_id()).await.unwrap().len();
    let before = len().await;
    let body = |session: SessionId, answers: Value| json!({ "session": session, "answers": answers });
    let good = json!([{ "option": "B" }]);

    assert_eq!(post(TaskId::new(), body(session, good.clone())).await, StatusCode::NOT_FOUND);
    assert_eq!(post(task, body(SessionId::new(), good.clone())).await, StatusCode::CONFLICT);
    for bad in [json!([]), json!([{ "option": "B" }, { "option": "A" }]), json!([{ "option": "C" }]), json!([{}])] {
        assert_eq!(post(task, body(session, bad.clone())).await, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    assert_eq!(len().await, before,"nothing appended by refused answers");

    assert_eq!(post(task, body(session, good.clone())).await, StatusCode::OK);
    let events = store.read_stream(&task.stream_id()).await.unwrap();
    assert_eq!(events.len(), before + 1);
    let last = events.last().unwrap();
    assert_eq!(serde_json::to_value(&last.meta.actor).unwrap(), json!({ "kind": "human", "user": "thai" }));
    assert!(matches!(last.decode::<TaskEvent>().unwrap(), TaskEvent::UserAnswered { user, .. } if user == "thai"));
    let state = commands::load_task(&store, task).await.unwrap();
    assert_eq!(commands::status_name(&state.status), "running", "no longer awaiting_input");

    assert_eq!(post(task, body(session, good.clone())).await, StatusCode::CONFLICT, "second identical request");
    assert_eq!(len().await, before + 1);

    // `session` is optional: without it the pending questions are answered, and a task
    // that no longer waits is a 422 (there is no named session to be stale).
    task_ev(&store, task, stage_entered("impl")).await;
    ask(&store, task, "impl", vec![question("Again?", &["A", "B"])]).await;
    assert_eq!(post(task, json!({ "answers": good })).await, StatusCode::OK, "no session");
    assert_eq!(post(task, json!({ "answers": good })).await, StatusCode::UNPROCESSABLE_ENTITY, "not waiting");
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn conversation_is_grouped_by_stage(pool: PgPool) {
    let (app, store) = app(&pool, None);
    let task = TaskId::new();
    let answered = |stage: &str, option: Option<&str>, text: Option<&str>, user: &str| TaskEvent::UserAnswered {
        stage: stage.into(),
        answers: vec![Answer { option: option.map(Into::into), text: text.map(Into::into) }],
        user: user.into(),
    };
    let show = async || call(&app, "GET", &format!("/api/tasks/{task}"), None).await.1;

    task_ev(&store, task, stage_entered("spec")).await;
    let d = show().await;
    assert_eq!(d["state"]["pending_questions"], Value::Null);
    assert_eq!(d["conversation"], json!([]));

    let first = ask(&store, task, "spec", vec![question("Which?", &["A", "B"])]).await;
    let d = show().await;
    assert_eq!(
        d["state"]["pending_questions"],
        json!({ "stage": "spec", "session": first, "questions": [{ "text": "Which?", "options": ["A", "B"] }] })
    );
    task_ev(&store, task, answered("spec", Some("A"), None, "thai")).await;
    assert_eq!(show().await["state"]["pending_questions"], Value::Null, "answered");

    task_ev(&store, task, stage_entered("impl")).await;
    let second = ask(&store, task, "impl", vec![question("Name?", &[])]).await;
    task_ev(&store, task, answered("impl", None, Some("decide"), wh_core::AUTO_ANSWER_USER)).await;
    // A rerun of the first stage joins its group; this question is never answered.
    task_ev(&store, task, stage_entered("spec")).await;
    let third = ask(&store, task, "spec", vec![question("Sure?", &[])]).await;
    task_ev(&store, task, TaskEvent::TaskCancelled { reason: "no".into() }).await;

    let d = show().await;
    assert_eq!(d["state"]["pending_questions"], Value::Null, "cancelled");
    let c = &d["conversation"];
    assert_eq!(c.as_array().unwrap().len(), 2);
    assert_eq!((c[0]["stage"].as_str(), c[1]["stage"].as_str()), (Some("spec"), Some("impl")));
    let spec = c[0]["turns"].as_array().unwrap();
    assert_eq!(spec.len(), 2);
    assert_eq!(spec[0]["session"], json!(first));
    assert_eq!(spec[0]["questions"][0]["options"], json!(["A", "B"]));
    assert_eq!(spec[0]["answers"], json!([{ "option": "A", "text": null }]));
    assert_eq!((spec[0]["answered_by"].as_str(), spec[0]["auto"].as_bool()), (Some("thai"), Some(false)));
    assert!(spec[0]["asked_at"].is_string() && spec[0]["answered_at"].is_string());
    assert_eq!(spec[1]["session"], json!(third));
    for field in ["answers", "answered_by", "answered_at"] {
        assert_eq!(spec[1][field], Value::Null, "{field}");
    }
    let auto = &c[1]["turns"][0];
    assert_eq!((&auto["session"], auto["auto"].as_bool()), (&json!(second), Some(true)));
    assert_eq!(auto["answers"][0]["text"], "decide");
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn inbox_is_empty_when_nothing_waits(pool: PgPool) {
    let (app, _) = app(&pool, None);
    let (st, inbox) = call(&app, "GET", "/api/inbox", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(inbox, json!({ "questions": [], "gates": [] }));
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn inbox_lists_waiting_questions_and_gates(pool: PgPool) {
    let (app, store) = app(&pool, None);
    let create = async |title: &str, benchmark: bool| {
        let task = TaskId::new();
        let mut created = json!({ "type": "TaskCreated", "task_id": task, "title": title, "source": "cli" });
        if benchmark {
            created["benchmark"] = json!({ "run": SessionId::new(), "suite": "smoke", "case": "one" });
        }
        task_ev(&store, task, serde_json::from_value(created).unwrap()).await;
        task_ev(&store, task, stage_entered("impl")).await;
        task
    };
    // The task query returns newest-created first. Both lists are created so that this
    // is the wrong order: only sorting by waiting time gives oldest-waiting first.
    let first = create("first", false).await;
    let later = create("later", false).await;
    let bench = create("bench", true).await;
    let answered = create("answered", false).await;
    let gated = create("gated", false).await;
    let gated_later = create("gated later", false).await;
    let yes = || TaskEvent::UserAnswered {
        stage: "impl".into(),
        answers: vec![Answer { option: None, text: Some("yes".into()) }],
        user: "thai".into(),
    };

    let session = ask(&store, first, "impl", vec![question("Which?", &["A", "B"])]).await;
    ask(&store, later, "impl", vec![question("Why?", &[])]).await;
    ask(&store, bench, "impl", vec![question("Bench?", &[])]).await;
    ask(&store, answered, "impl", vec![question("Done?", &[])]).await;
    task_ev(&store, answered, yes()).await;
    for task in [gated, gated_later] {
        task_ev(&store, task, TaskEvent::GateRequested { gate: "review".into(), stage: "impl".into() }).await;
    }
    wh_metrics::catch_up_all(&store).await.unwrap();

    let (st, inbox) = call(&app, "GET", "/api/inbox", None).await;
    assert_eq!(st, StatusCode::OK);
    let q = inbox["questions"].as_array().unwrap();
    let titles: Vec<_> = q.iter().map(|e| e["task"]["title"].as_str().unwrap()).collect();
    assert_eq!(titles, ["first", "later"]);
    assert_eq!(q[0]["task"]["task_id"], first.0.to_string());
    assert!(q[0]["task"]["waiting_since"].is_string());
    assert_eq!(
        q[0]["pending"],
        json!({ "stage": "impl", "session": session, "questions": [{ "text": "Which?", "options": ["A", "B"] }] })
    );
    let gates = inbox["gates"].as_array().unwrap();
    let ids: Vec<_> = gates.iter().map(|g| g["task_id"].as_str().unwrap()).collect();
    assert_eq!(ids, [gated.0.to_string(), gated_later.0.to_string()]);

    // Answered on the stream while the read model still says it waits.
    task_ev(&store, first, yes()).await;
    let (_, inbox) = call(&app, "GET", "/api/inbox", None).await;
    assert_eq!(inbox["questions"].as_array().unwrap().len(), 1);
    assert_eq!(inbox["questions"][0]["task"]["title"], "later");
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn create_list_and_show_task(pool: PgPool) {
    let (app, _) = app(&pool, Some(factory()));
    let (st, created) = call(&app, "POST", "/api/tasks", Some(json!({"title": "  Add SSE ", "body": "details"}))).await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(created["factory"], "workhub-dev");
    let id = created["task_id"].as_str().unwrap().to_owned();

    let (st, list) = call(&app, "GET", "/api/tasks", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list[0]["title"], "Add SSE");
    assert_eq!(list[0]["status"], "draft", "new tasks wait to be started");
    assert_eq!(list[0]["source"], "web");

    let (_, drafts) = call(&app, "GET", "/api/tasks?status=draft", None).await;
    assert_eq!(drafts.as_array().unwrap().len(), 1);
    let (_, done) = call(&app, "GET", "/api/tasks?status=done", None).await;
    assert!(done.as_array().unwrap().is_empty());

    let (st, detail) = call(&app, "GET", &format!("/api/tasks/{id}"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(detail["state"]["status"], "draft");
    assert_eq!(detail["state"]["body"], "details");
    assert_eq!(detail["events"][0]["type"], "TaskCreated");
    assert_eq!(detail["events"][0]["meta"]["actor"]["kind"], "human");

    let (st, _) = call(&app, "POST", "/api/tasks", Some(json!({"title": "   "}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, _) = call(&app, "GET", &format!("/api/tasks/{}", TaskId::new()), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = call(&app, "GET", "/api/tasks/not-a-uuid", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn drafts_start_on_demand_and_tasks_form_a_tree(pool: PgPool) {
    let (app, store) = app(&pool, Some(factory()));
    let create = |body: Value| {
        let app = app.clone();
        async move {
            let (st, r) = call(&app, "POST", "/api/tasks", Some(body)).await;
            assert_eq!(st, StatusCode::CREATED, "{r}");
            r["task_id"].as_str().unwrap().to_owned()
        }
    };
    let root = create(json!({"title": "root"})).await;
    let child = create(json!({"title": "child", "parent": root})).await;
    let grandchild = create(json!({"title": "grandchild", "parent": child})).await;
    let other = create(json!({"title": "other", "start": true})).await;

    let (st, _) = call(&app, "POST", "/api/tasks", Some(json!({"title": "x", "parent": TaskId::new()}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "unknown parent");

    let (_, d) = call(&app, "GET", &format!("/api/tasks/{child}"), None).await;
    assert_eq!((d["state"]["status"].as_str(), d["state"]["parent"].as_str()), (Some("draft"), Some(root.as_str())));
    assert_eq!(d["children"][0]["task_id"], grandchild.as_str());
    assert_eq!(d["ancestors"][0]["task_id"], root.as_str());
    let (_, d) = call(&app, "GET", &format!("/api/tasks/{grandchild}"), None).await;
    let ancestors: Vec<_> = d["ancestors"].as_array().unwrap().iter().map(|a| a["title"].as_str().unwrap()).collect();
    assert_eq!(ancestors, ["root", "child"]);
    let (_, d) = call(&app, "GET", &format!("/api/tasks/{other}"), None).await;
    assert_eq!(d["state"]["status"], "open", "start: true skips the draft");

    // Tree only: no task may become its own ancestor.
    let mv = |task: &str, parent: Value| {
        let (app, uri) = (app.clone(), format!("/api/tasks/{task}/move"));
        async move { call(&app, "POST", &uri, Some(json!({ "parent": parent }))).await }
    };
    assert_eq!(mv(&root, json!(root)).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, err) = mv(&root, json!(grandchild)).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(err["error"].as_str().unwrap().contains("tree"), "{err}");
    assert_eq!(mv(&grandchild, json!(other)).await.0, StatusCode::OK);
    assert_eq!(mv(&grandchild, json!(other)).await.0, StatusCode::OK, "moving to the same parent is a no-op");
    let (_, d) = call(&app, "GET", &format!("/api/tasks/{child}"), None).await;
    assert!(d["children"].as_array().unwrap().is_empty());
    assert_eq!(mv(&root, json!(grandchild)).await.0, StatusCode::OK, "no longer below root");
    assert_eq!(mv(&root, Value::Null).await.0, StatusCode::OK);
    assert_eq!(mv(&grandchild, json!(child)).await.0, StatusCode::OK);

    // Start one task, then a whole subtree; only drafts are started.
    let start = |task: &str, body: Option<Value>| {
        let (app, uri) = (app.clone(), format!("/api/tasks/{task}/start"));
        async move { call(&app, "POST", &uri, body).await }
    };
    let (st, r) = start(&child, None).await;
    assert_eq!((st, r["message"].as_str()), (StatusCode::OK, Some("task started")));
    assert_eq!(start(&child, None).await.0, StatusCode::UNPROCESSABLE_ENTITY, "already started");
    let (st, r) = start(&root, Some(json!({"subtree": true}))).await;
    assert_eq!((st, r["message"].as_str()), (StatusCode::OK, Some("2 tasks started")), "root and grandchild");
    for t in [&root, &child, &grandchild] {
        let (_, d) = call(&app, "GET", &format!("/api/tasks/{t}"), None).await;
        assert_eq!(d["state"]["status"], "open", "{t}");
    }
    let types: Vec<_> =
        store.read_stream(&format!("task-{grandchild}")).await.unwrap().iter().map(|e| e.event_type.clone()).collect();
    assert_eq!(types, ["TaskCreated", "TaskMoved", "TaskMoved", "TaskActivated"], "the no-op move wrote nothing");
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn orchestrate_is_chosen_when_starting_and_starts_only_the_task(pool: PgPool) {
    let (app, _store) = app(&pool, Some(factory()));
    let (st, _) = call(&app, "POST", "/api/tasks", Some(json!({"title": "x", "orchestrate": true}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "chosen when starting");
    let (st, r) = call(&app, "POST", "/api/tasks", Some(json!({"title": "big now", "start": true, "orchestrate": true}))).await;
    assert_eq!(st, StatusCode::CREATED);
    let now = r["task_id"].as_str().unwrap().to_owned();

    let (_, r) = call(&app, "POST", "/api/tasks", Some(json!({"title": "big later"}))).await;
    let later = r["task_id"].as_str().unwrap().to_owned();
    let (_, r) = call(&app, "POST", "/api/tasks", Some(json!({"title": "step", "parent": later}))).await;
    let step = r["task_id"].as_str().unwrap().to_owned();
    let (st, _) = call(&app, "POST", &format!("/api/tasks/{later}/start"), Some(json!({"orchestrate": true, "subtree": true}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = call(&app, "POST", &format!("/api/tasks/{later}/start"), Some(json!({"orchestrate": true}))).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(&app, "POST", &format!("/api/tasks/{later}/start"), Some(json!({"orchestrate": true}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "only drafts");

    for t in [&now, &later] {
        let (_, d) = call(&app, "GET", &format!("/api/tasks/{t}"), None).await;
        assert_eq!(d["state"]["status"], "open", "{d}");
        assert_eq!((d["state"]["orchestrate"].as_bool(), d["state"]["autopilot"].as_bool()), (Some(true), Some(true)));
        assert_eq!(d["task"]["orchestrate"].as_bool(), Some(true));
    }
    let (_, d) = call(&app, "GET", &format!("/api/tasks/{step}"), None).await;
    assert_eq!(d["state"]["status"], "draft", "the orchestrator starts subtasks, not the command");
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn autopilot_is_chosen_when_starting(pool: PgPool) {
    let (app, store) = app(&pool, Some(factory()));
    let (st, err) = call(&app, "POST", "/api/tasks", Some(json!({"title": "x", "autopilot": true}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "a draft cannot pick autopilot yet");
    assert!(err["error"].as_str().unwrap().contains("autopilot"), "{err}");
    let (st, _) = call(&app, "POST", "/api/tasks", Some(json!({"title": "x", "pipeline": false, "start": true, "autopilot": true}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "no pipeline, nothing to decide");

    let (st, r) = call(&app, "POST", "/api/tasks", Some(json!({"title": "now", "start": true, "autopilot": true}))).await;
    assert_eq!(st, StatusCode::CREATED);
    let now = r["task_id"].as_str().unwrap().to_owned();
    let (_, r) = call(&app, "POST", "/api/tasks", Some(json!({"title": "later"}))).await;
    let later = r["task_id"].as_str().unwrap().to_owned();
    let (_, r) = call(&app, "POST", "/api/tasks", Some(json!({"title": "manual"}))).await;
    let manual = r["task_id"].as_str().unwrap().to_owned();
    let (st, r) = call(&app, "POST", &format!("/api/tasks/{later}/start"), Some(json!({"autopilot": true}))).await;
    assert_eq!((st, r["message"].as_str()), (StatusCode::OK, Some("task started on autopilot")));
    call(&app, "POST", &format!("/api/tasks/{manual}/start"), None).await;

    for (t, on) in [(&now, true), (&later, true), (&manual, false)] {
        let (_, d) = call(&app, "GET", &format!("/api/tasks/{t}"), None).await;
        assert_eq!((d["state"]["autopilot"].as_bool(), d["task"]["autopilot"].as_bool()), (Some(on), Some(on)), "{t}");
    }

    // The autopilot's decisions show on the task.
    let task: TaskId = later.parse().unwrap();
    task_ev(&store, task, TaskEvent::GateRequested { gate: "g".into(), stage: "spec".into() }).await;
    let version = store.read_stream(&task.stream_id()).await.unwrap().len() as i64;
    let stream = wh_core::AutopilotId::for_request(task, version).stream_id();
    let meta = || EventMeta::new(task.0, Actor::System { component: "autopilot".into() });
    let started = wh_core::autopilot::AutopilotEvent::AutopilotStarted {
        task_id: task,
        kind: wh_core::autopilot::AutopilotKind::Gate,
        stage: "spec".into(),
        gate: Some("g".into()),
        request_version: version,
        model: Some("m".into()),
    };
    let failed = wh_core::autopilot::AutopilotEvent::AutopilotFailed { message: "no JSON".into(), cost_usd: 0.03, duration_ms: 1, transcript: None };
    let evs = vec![NewEvent::from_domain(&started, meta()).unwrap(), NewEvent::from_domain(&failed, meta()).unwrap()];
    store.append(&stream, ExpectedVersion::NoStream, evs).await.unwrap();
    let (_, d) = call(&app, "GET", &format!("/api/tasks/{later}"), None).await;
    let run = &d["autopilot"][0];
    assert_eq!((run["status"].as_str(), run["kind"].as_str(), run["message"].as_str()), (Some("failed"), Some("gate"), Some("no JSON")));
    assert_eq!(run["cost_usd"], 0.03);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn pipeline_task_needs_a_factory(pool: PgPool) {
    let (app, _) = app(&pool, None);
    let (st, _) = call(&app, "POST", "/api/tasks", Some(json!({"title": "x", "pipeline": true}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    // Default without a factory: a manual task.
    let (st, created) = call(&app, "POST", "/api/tasks", Some(json!({"title": "x"}))).await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(created["factory"], Value::Null);
    let (_, f) = call(&app, "GET", "/api/factory", None).await;
    assert_eq!(f, Value::Null);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn gate_resume_and_cancel(pool: PgPool) {
    let (app, store) = app(&pool, Some(factory()));
    let (_, created) = call(&app, "POST", "/api/tasks", Some(json!({"title": "t"}))).await;
    let id = created["task_id"].as_str().unwrap().to_owned();
    let task: TaskId = id.parse().unwrap();

    // Not at a gate yet.
    let (st, err) = call(&app, "POST", &format!("/api/tasks/{id}/gate"), Some(json!({"approved": true}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{err}");

    task_ev(&store, task, TaskEvent::StageEntered { stage: "spec".into(), feedback: None, continuation: false }).await;
    task_ev(&store, task, TaskEvent::StageExited {
        stage: "spec".into(),
        outcome: StageOutcome::Succeeded,
        summary: Some("wrote docs/specs/x.md".into()),
        session: None,
    })
    .await;
    task_ev(&store, task, TaskEvent::GateRequested { gate: "spec-review".into(), stage: "spec".into() }).await;

    let (_, detail) = call(&app, "GET", &format!("/api/tasks/{id}"), None).await;
    assert_eq!(detail["state"]["status"], "awaiting_gate");
    assert_eq!(detail["state"]["gate"], "spec-review");
    assert_eq!(detail["state"]["results"][0]["summary"], "wrote docs/specs/x.md");

    // Rejecting needs a comment.
    let (st, _) = call(&app, "POST", &format!("/api/tasks/{id}/gate"), Some(json!({"approved": false}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, res) = call(&app, "POST", &format!("/api/tasks/{id}/gate"), Some(json!({"approved": true, "comment": "lgtm"}))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["message"], "gate 'spec-review' approved");
    let (_, detail) = call(&app, "GET", &format!("/api/tasks/{id}"), None).await;
    let last = detail["events"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["type"], "GateDecided");
    assert_eq!(last["payload"]["approved"], true);
    assert_eq!(last["payload"]["comment"], "lgtm");

    // Resume only works on blocked tasks.
    let (st, _) = call(&app, "POST", &format!("/api/tasks/{id}/resume"), Some(json!({}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    task_ev(&store, task, TaskEvent::TaskBlocked { stage: Some("implement".into()), reason: "budget".into() }).await;
    let (st, _) = call(&app, "POST", &format!("/api/tasks/{id}/resume"), Some(json!({"comment": "try smaller"}))).await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = call(&app, "POST", &format!("/api/tasks/{id}/cancel"), Some(json!({"reason": "dup"}))).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(&app, "POST", &format!("/api/tasks/{id}/cancel"), Some(json!({}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, list) = call(&app, "GET", "/api/tasks", None).await;
    assert_eq!(list[0]["status"], "cancelled");
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn double_gate_decision_is_rejected(pool: PgPool) {
    let (app, store) = app(&pool, Some(factory()));
    let (_, created) = call(&app, "POST", "/api/tasks", Some(json!({"title": "t"}))).await;
    let id = created["task_id"].as_str().unwrap().to_owned();
    let task: TaskId = id.parse().unwrap();
    let url = format!("/api/tasks/{id}/gate");
    let detail_url = format!("/api/tasks/{id}");
    let gate = || TaskEvent::GateRequested { gate: "spec-review".into(), stage: "spec".into() };
    let decisions = |detail: &Value| detail["events"].as_array().unwrap().iter().filter(|e| e["type"] == "GateDecided").count();

    task_ev(&store, task, TaskEvent::StageEntered { stage: "spec".into(), feedback: None, continuation: false }).await;
    task_ev(&store, task, gate()).await;
    let (st, _) = call(&app, "POST", &url, Some(json!({"approved": true}))).await;
    assert_eq!(st, StatusCode::OK);
    let (_, detail) = call(&app, "GET", &detail_url, None).await;
    assert_eq!(detail["state"]["status"], "awaiting_gate");
    assert_eq!(detail["state"]["gate_decided"], true);

    for body in [json!({"approved": true}), json!({"approved": false, "comment": "no"})] {
        let (st, err) = call(&app, "POST", &url, Some(body)).await;
        assert_eq!(st, StatusCode::CONFLICT, "{err}");
    }
    let (_, detail) = call(&app, "GET", &detail_url, None).await;
    assert_eq!(decisions(&detail), 1);

    // A new request for the same gate can be decided again.
    task_ev(&store, task, gate()).await;
    let (_, detail) = call(&app, "GET", &detail_url, None).await;
    assert_eq!(detail["state"]["gate_decided"], false);
    let (st, _) = call(&app, "POST", &url, Some(json!({"approved": true}))).await;
    assert_eq!(st, StatusCode::OK);
    let (_, detail) = call(&app, "GET", &detail_url, None).await;
    assert_eq!(decisions(&detail), 2);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn sessions_stats_and_dashboard(pool: PgPool) {
    let (app, store) = app(&pool, Some(factory()));
    let (_, created) = call(&app, "POST", "/api/tasks", Some(json!({"title": "t"}))).await;
    let task: TaskId = created["task_id"].as_str().unwrap().parse().unwrap();

    let dir = tempfile_dir();
    let transcript = dir.join("s.jsonl");
    std::fs::write(&transcript, "{\"type\":\"system\"}\n\n{\"type\":\"result\",\"result\":\"done\"}\nnot json\n").unwrap();

    let session = SessionId::new();
    let s = session.stream_id();
    let evs = [
        SessionEvent::AgentDispatched {
            task_id: task,
            agent: "spec".into(),
            stage: "spec".into(),
            runtime: "fake".into(),
            model: Some("claude-haiku-5-5".into()),
            prompt: "p".into(),
            budget_usd: Some(1.0),
            timeout_secs: 60,
            attempt: 1,
            retry_of: None,
            resume_of: None,
            benchmark: None,
        },
        SessionEvent::AgentToolCalled { tool: "Read".into(), ok: true, duration_ms: 10 },
        SessionEvent::AgentUsageReported { usage: TokenUsage { input_tokens: 10, ..Default::default() }, cost_usd: 0.25 },
        SessionEvent::AgentSessionCompleted {
            num_turns: 3,
            duration_ms: 1500,
            summary: Some("ok".into()),
            transcript: Some(transcript.display().to_string()),
            commit: None,
            paused: false,
        },
    ];
    for e in &evs {
        append(&store, &s, NewEvent::from_domain(e, sys(task)).unwrap()).await;
    }
    wh_metrics::catch_up_all(&store).await.unwrap();

    let (_, list) = call(&app, "GET", "/api/sessions", None).await;
    assert_eq!(list[0]["agent"], "spec");
    assert_eq!(list[0]["cost_usd"], 0.25);
    let (_, one) = call(&app, "GET", &format!("/api/sessions/{session}"), None).await;
    assert_eq!(one["session"]["status"], "succeeded");
    assert_eq!(one["events"].as_array().unwrap().len(), 4);
    let (st, t) = call(&app, "GET", &format!("/api/sessions/{session}/transcript"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(t["lines"].as_array().unwrap().len(), 2, "blank and non-JSON lines are skipped");
    assert_eq!(t["lines"][1]["result"], "done");

    let (_, tasks) = call(&app, "GET", "/api/tasks", None).await;
    assert_eq!(tasks[0]["sessions"], 1);
    assert_eq!(tasks[0]["cost_usd"], 0.25);
    let (_, detail) = call(&app, "GET", &format!("/api/tasks/{task}"), None).await;
    assert_eq!(detail["sessions"][0]["num_turns"], 3);

    let (st, stats) = call(&app, "GET", "/api/stats", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(stats["agents"][0]["runs"], 1);
    assert_eq!(stats["stages"][0]["stage"], "spec");

    let (st, dash) = call(&app, "GET", "/api/dashboard?days=7", None).await;
    assert_eq!(st, StatusCode::OK, "{dash}");
    assert_eq!(dash["daily"].as_array().unwrap().len(), 7);
    assert_eq!(dash["totals"]["tasks_created"], 1);
    assert_eq!(dash["totals"]["cost_usd"], 0.25);
    assert_eq!(dash["daily"][6]["sessions_succeeded"], 1);

    let (_, f) = call(&app, "GET", "/api/factory", None).await;
    assert_eq!(f["name"], "workhub-dev");
    assert_eq!(f["stages"][0]["gate"], "spec-review");
    assert_eq!(f["scorers"][0]["target"], "implementation");

    // A scorer graded the session: it shows up on the session, the task, /scores and /scorers.
    let score = ScoreId::for_session(session, "review-evidence");
    let evs = [
        ScoreEvent::ScoreStarted {
            scorer: "review-evidence".into(),
            target_session: session,
            task_id: task,
            agent: "spec".into(),
            stage: "spec".into(),
            model: Some("claude-haiku-5-5".into()),
            pass_threshold: 0.6,
            manual: false,
        },
        ScoreEvent::ScoreRecorded {
            score: 0.4,
            pass: false,
            classification: Some("vague_evidence".into()),
            rationale: "no file:line".into(),
            cost_usd: 0.003,
            usage: TokenUsage::default(),
            duration_ms: 900,
            transcript: None,
        },
    ];
    for e in &evs {
        append(&store, &score.stream_id(), NewEvent::from_domain(e, sys(task)).unwrap()).await;
    }
    wh_metrics::catch_up_all(&store).await.unwrap();

    let (_, one) = call(&app, "GET", &format!("/api/sessions/{session}"), None).await;
    assert_eq!(one["scores"][0]["classification"], "vague_evidence");
    let (_, detail) = call(&app, "GET", &format!("/api/tasks/{task}"), None).await;
    assert_eq!(detail["scores"][0]["pass"], false);
    let (_, failing) = call(&app, "GET", "/api/scores?failing=true&scorer=review-evidence", None).await;
    assert_eq!(failing[0]["task_title"], "t");
    let (_, none) = call(&app, "GET", "/api/scores?scorer=test-evidence", None).await;
    assert!(none.as_array().unwrap().is_empty());

    let (st, sc) = call(&app, "GET", "/api/scorers", None).await;
    assert_eq!(st, StatusCode::OK, "{sc}");
    let list = sc["scorers"].as_array().unwrap();
    assert_eq!(list.len(), 3, "every defined scorer is listed, run or not");
    let re = list.iter().find(|x| x["id"] == "review-evidence").unwrap();
    assert_eq!(re["definition"]["pass_threshold"], 0.6);
    assert_eq!((re["stats"]["scored"].as_i64(), re["stats"]["pass_rate"].as_f64()), (Some(1), Some(0.0)));
    assert!(list.iter().find(|x| x["id"] == "scope-discipline").unwrap()["stats"].is_null());
    assert_eq!(sc["by_version"][0]["scored"], 1);

    let (_, dash) = call(&app, "GET", "/api/dashboard?days=7", None).await;
    assert_eq!((dash["totals"]["scores"].as_i64(), dash["totals"]["scorer_cost_usd"].as_f64()), (Some(1), Some(0.003)));
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn proposals_request_review_and_improvement_overview(pool: PgPool) {
    let f = factory();
    let version = f.version.clone();
    let (app, store) = app(&pool, Some(f));

    // A human request queues an improver run for the server's factory.
    let (st, req) = call(&app, "POST", "/api/proposals", Some(json!({"focus": "review rejects"}))).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{req}");
    let requested = req["proposal_id"].as_str().unwrap().to_owned();
    let (_, inbox) = call(&app, "GET", "/api/proposals?status=inbox", None).await;
    assert!(inbox.as_array().unwrap().is_empty(), "queued runs are not in the inbox");
    let (_, all) = call(&app, "GET", "/api/proposals", None).await;
    assert_eq!((all[0]["status"].as_str(), all[0]["focus"].as_str()), (Some("requested"), Some("review rejects")));

    // An open proposal (as the improver would leave it).
    let id = ProposalId::new();
    let sys = || {
        let mut m = EventMeta::new(id.0, Actor::System { component: "improver".into() });
        m.factory_version = Some(version.clone());
        m
    };
    let evs = [
        ProposalEvent::ImprovementRequested { factory: "workhub-dev".into(), trigger: "schedule".into(), focus: None },
        ProposalEvent::ImprovementStarted { base_factory_version: version.clone(), window_days: 14, sessions_observed: 9 },
        ProposalEvent::ProposalCreated {
            title: "Tell implement to run cargo fmt".into(),
            rationale: "ci fails on fmt".into(),
            expected_impact: Some("fail 30% -> 5%".into()),
            evidence: vec![SessionId::new()],
            files: vec!["factory/agents/implementation.md".into()],
            diff: "+run cargo fmt".into(),
            branch: format!("wh/proposal/{id}"),
            commit: "abc".into(),
            proposed_factory_version: "ffffffffffff".into(),
            factory_repo: "/nonexistent".into(),
            factory_file: "factory/factory.yaml".into(),
            cost_usd: 0.4,
            usage: TokenUsage::default(),
            duration_ms: 1000,
            transcript: None,
        },
    ];
    for e in evs {
        append(&store, &id.stream_id(), NewEvent::from_domain(&e, sys()).unwrap()).await;
    }
    wh_metrics::catch_up_all(&store).await.unwrap();

    let (_, inbox) = call(&app, "GET", "/api/proposals?status=inbox", None).await;
    assert_eq!(inbox.as_array().unwrap().len(), 1);
    let (st, d) = call(&app, "GET", &format!("/api/proposals/{id}"), None).await;
    assert_eq!(st, StatusCode::OK, "{d}");
    assert_eq!(d["proposal"]["title"], "Tell implement to run cargo fmt");
    assert_eq!(d["events"].as_array().unwrap().len(), 3);
    assert!(d["evidence"].as_array().unwrap().is_empty(), "unknown sessions are skipped");

    // Review: reject needs a comment; apply needs approval; stale decisions fail.
    let uri = format!("/api/proposals/{id}/decide");
    let (st, _) = call(&app, "POST", &uri, Some(json!({"approved": false}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, _) = call(&app, "POST", &format!("/api/proposals/{id}/apply"), None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, r) = call(&app, "POST", &uri, Some(json!({"approved": false, "comment": "fmt is in CI already"}))).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let (st, _) = call(&app, "POST", &uri, Some(json!({"approved": true}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, d) = call(&app, "GET", &format!("/api/proposals/{id}"), None).await;
    assert_eq!((d["proposal"]["status"].as_str(), d["proposal"]["decision_comment"].as_str()), (Some("rejected"), Some("fmt is in CI already")));
    let (st, _) = call(&app, "POST", &format!("/api/proposals/{id}/withdraw"), Some(json!({"comment": "gone"}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "only approved proposals can be withdrawn");

    let (st, _) = call(&app, "GET", "/api/proposals/not-a-uuid", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = call(&app, "GET", &format!("/api/proposals/{}", ProposalId::new()), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, im) = call(&app, "GET", "/api/improvement", None).await;
    assert_eq!(st, StatusCode::OK, "{im}");
    assert_eq!(im["current_version"].as_str(), Some(version.as_str()));
    assert_eq!(im["config"]["triggers"].as_array().unwrap().len(), 3);
    assert_eq!((im["stats"]["proposals"].as_i64(), im["stats"]["rejected"].as_i64()), (Some(1), Some(1)));
    assert_eq!(im["stats"]["approval_rate"].as_f64(), Some(0.0));
    assert!(all.as_array().unwrap().iter().any(|p| p["proposal_id"] == requested.as_str()));

    // Without an improvement section the request is refused.
    let (app2, _) = self::app(&pool, None);
    let (st, _) = call(&app2, "POST", "/api/proposals", Some(json!({}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn sse_replays_after_cursor_and_filters_by_task(pool: PgPool) {
    let (app, store) = app(&pool, None);
    let (a, b) = (TaskId::new(), TaskId::new());
    let created = |t: &str| TaskEvent::TaskCreated {
        title: t.into(),
        body: None,
        source: wh_core::task::TaskSource::Cli,
        factory: None,
        benchmark: None,
        external_ref: None,
        parent: None,
        draft: false,
        autopilot: false,
    };
    task_ev(&store, a, created("a")).await;
    task_ev(&store, b, created("b")).await;
    task_ev(&store, a, TaskEvent::TaskCancelled { reason: "x".into() }).await;

    let req = Request::builder().uri(format!("/api/events/stream?after=0&task={a}")).body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
    let mut body = res.into_body();
    let mut text = String::new();
    while text.matches("\n\n").count() < 2 {
        let frame = tokio::time::timeout(Duration::from_secs(5), body.frame()).await.unwrap().unwrap().unwrap();
        if let Some(d) = frame.data_ref() {
            text.push_str(std::str::from_utf8(d).unwrap());
        }
    }
    assert!(text.contains("id: 1\n") && text.contains("id: 3\n"), "{text}");
    assert!(!text.contains("id: 2\n"), "other task's event leaked: {text}");
    assert!(text.contains("\"type\":\"TaskCancelled\""));

    // Last-Event-ID resumes after the given seq.
    let req = Request::builder().uri("/api/events/stream").header("last-event-id", "2").body(Body::empty()).unwrap();
    let mut body = app.clone().oneshot(req).await.unwrap().into_body();
    let frame = tokio::time::timeout(Duration::from_secs(5), body.frame()).await.unwrap().unwrap().unwrap();
    let text = std::str::from_utf8(frame.data_ref().unwrap()).unwrap().to_owned();
    assert!(text.contains("id: 3\n") && !text.contains("id: 1\n"), "{text}");
}

fn tempfile_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("wh-api-test-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn benchmark_suites_queue_and_runs(pool: PgPool) {
    let dir = tempfile::tempdir().unwrap();
    let factory = concat!(env!("CARGO_MANIFEST_DIR"), "/../../factory/factory.yaml");
    std::fs::write(
        dir.path().join("smoke.yaml"),
        format!("name: smoke\nfactory: {factory}\ncases:\n  - {{ id: one, title: One, check: \"true\" }}\n"),
    )
    .unwrap();
    std::fs::write(dir.path().join("broken.yaml"), "name: broken\n").unwrap();
    let store = EventStore::new(pool.clone());
    let state = AppState { store: store.clone(), factory: None, live: Live::detached(0), bench_dir: dir.path().to_owned(), auth: Default::default(), self_update: Default::default(), assistant: false, assistant_hub: Default::default() };
    let app = wh_api::app(state, None);

    let (st, suites) = call(&app, "GET", "/api/benchmarks/suites", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(suites[0]["key"], "broken");
    assert!(suites[0]["error"].is_string());
    assert_eq!(suites[1]["name"], "smoke");
    assert_eq!(suites[1]["cases"][0]["repo"], "factory");

    let (st, _) = call(&app, "POST", "/api/benchmarks", Some(json!({"suite": "../etc/passwd"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = call(&app, "POST", "/api/benchmarks", Some(json!({"suite": "nope"}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, err) = call(&app, "POST", "/api/benchmarks", Some(json!({"suite": "smoke", "cases": ["zz"]}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{err}");

    let (st, queued) = call(&app, "POST", "/api/benchmarks", Some(json!({"suite": "smoke", "repeat": 2, "git_ref": "HEAD"}))).await;
    assert_eq!(st, StatusCode::ACCEPTED);
    let id = queued["run_ids"][0].as_str().unwrap().to_owned();
    wh_metrics::catch_up_all(&store).await.unwrap();
    let (_, runs) = call(&app, "GET", "/api/benchmarks", None).await;
    assert_eq!((runs[0]["status"].as_str(), runs[0]["repeat"].as_i64()), (Some("requested"), Some(2)));
    let (st, detail) = call(&app, "GET", &format!("/api/benchmarks/{id}"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(detail["events"][0]["type"], "BenchmarkRequested");
    assert_eq!(detail["run"]["git_ref"], "HEAD");
    let (st, cmp) = call(&app, "GET", &format!("/api/benchmarks/compare?a={id}&b={id}"), None).await;
    assert_eq!((st, cmp["comparable"].as_bool()), (StatusCode::OK, Some(true)));
    let (st, _) = call(&app, "GET", &format!("/api/benchmarks/{}", uuid::Uuid::now_v7()), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

// ---------- auth (wh serve --auth) ----------

fn auth_app(pool: &PgPool) -> (Router, EventStore) {
    let store = EventStore::new(pool.clone());
    let state = AppState {
        store: store.clone(),
        factory: None,
        live: Live::detached(0),
        bench_dir: PathBuf::from("benchmarks"),
        auth: wh_api::auth::AuthConfig::new(true, Some("https://wh.example.com".into()), true),
        self_update: Default::default(),
        assistant: false,
        assistant_hub: Default::default(),
    };
    (wh_api::app(state, None), store)
}

async fn raw(app: &Router, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Value) {
    let res = app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn login_req(user: &str, pw: &str, ip: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/auth/login")
        .header("content-type", "application/json")
        .header("x-real-ip", ip)
        .body(Body::from(
            json!({"username": user, "password": pw}).to_string(),
        ))
        .unwrap()
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn auth_login_actor_and_logout(pool: PgPool) {
    wh_api::auth::add_user(&pool, "thai", "correct horse battery")
        .await
        .unwrap();
    let (app, store) = auth_app(&pool);

    // Public routes stay open; everything else needs a session.
    assert_eq!(
        call(&app, "GET", "/api/health", None).await.0,
        StatusCode::OK
    );
    let (st, me) = call(&app, "GET", "/api/auth/me", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me, json!({"auth_enabled": true, "user": null}));
    assert_eq!(
        call(&app, "GET", "/api/tasks", None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&app, "GET", "/api/events/stream", None).await.0,
        StatusCode::UNAUTHORIZED
    );

    let (st, _, _) = raw(&app, login_req("thai", "wrong password!!", "1.1.1.1")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _, _) = raw(
        &app,
        login_req("nobody", "correct horse battery", "1.1.1.1"),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let (st, headers, body) =
        raw(&app, login_req("thai", "correct horse battery", "1.1.1.1")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["user"], "thai");
    let set_cookie = headers["set-cookie"].to_str().unwrap().to_owned();
    assert!(
        set_cookie.contains("HttpOnly")
            && set_cookie.contains("SameSite=Strict")
            && set_cookie.contains("Secure")
    );
    let cookie = set_cookie.split(';').next().unwrap().to_owned();

    let authed = |method: &str, uri: &str, body: Option<Value>, origin: Option<&str>| {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("cookie", &cookie);
        if let Some(o) = origin {
            b = b.header("origin", o);
        }
        b.body(body.map(|v| Body::from(v.to_string())).unwrap_or_default())
            .unwrap()
    };

    let (st, _, me) = raw(&app, authed("GET", "/api/auth/me", None, None)).await;
    assert_eq!((st, me["user"].as_str()), (StatusCode::OK, Some("thai")));

    // Writes from another origin are refused even with the cookie.
    let (st, _, _) = raw(
        &app,
        authed(
            "POST",
            "/api/tasks",
            Some(json!({"title": "x"})),
            Some("https://evil.example.com"),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Commands record the logged-in user as the actor.
    let (st, _, created) = raw(
        &app,
        authed(
            "POST",
            "/api/tasks",
            Some(json!({"title": "from the web"})),
            Some("https://wh.example.com"),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let task: TaskId = created["task_id"].as_str().unwrap().parse().unwrap();
    let events = store.read_stream(&task.stream_id()).await.unwrap();
    assert_eq!(
        serde_json::to_value(&events[0].meta.actor).unwrap(),
        json!({"kind": "human", "user": "thai"})
    );

    let (st, headers, _) = raw(
        &app,
        authed(
            "POST",
            "/api/auth/logout",
            None,
            Some("https://wh.example.com"),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(
        headers["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    let (st, _, _) = raw(&app, authed("GET", "/api/tasks", None, None)).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "session is gone after logout");
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn auth_locks_out_after_repeated_failures(pool: PgPool) {
    wh_api::auth::add_user(&pool, "thai", "correct horse battery")
        .await
        .unwrap();
    let (app, _) = auth_app(&pool);
    for _ in 0..5 {
        assert_eq!(
            raw(&app, login_req("thai", "nope nope nope", "2.2.2.2"))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }
    // Even the right password is refused from that client until the window passes...
    assert_eq!(
        raw(&app, login_req("thai", "correct horse battery", "2.2.2.2"))
            .await
            .0,
        StatusCode::TOO_MANY_REQUESTS
    );
    // ...but other clients are unaffected.
    assert_eq!(
        raw(&app, login_req("thai", "correct horse battery", "3.3.3.3"))
            .await
            .0,
        StatusCode::OK
    );
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn password_change_logs_out_everywhere(pool: PgPool) {
    wh_api::auth::add_user(&pool, "thai", "correct horse battery")
        .await
        .unwrap();
    assert!(
        wh_api::auth::add_user(&pool, "thai", "another long password")
            .await
            .is_err()
    );
    let (app, _) = auth_app(&pool);
    let (_, headers, _) = raw(&app, login_req("thai", "correct horse battery", "4.4.4.4")).await;
    let cookie = headers["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    wh_api::auth::set_password(&pool, "thai", "a brand new password")
        .await
        .unwrap();
    let req = Request::builder()
        .uri("/api/tasks")
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(raw(&app, req).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        raw(&app, login_req("thai", "a brand new password", "4.4.4.4"))
            .await
            .0,
        StatusCode::OK
    );
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn the_ui_is_revalidated_but_hashed_assets_are_cached(pool: PgPool) {
    let dir = std::env::temp_dir().join(format!("wh-web-{}", TaskId::new().0));
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("index.html"), "<html></html>").unwrap();
    std::fs::write(dir.join("assets/index-abc.js"), "1").unwrap();
    let store = EventStore::new(pool.clone());
    let state = AppState { store, factory: None, live: Live::detached(0), bench_dir: PathBuf::from("benchmarks"), auth: Default::default(), self_update: Default::default(), assistant: false, assistant_hub: Default::default() };
    let app = wh_api::app(state, Some(dir.clone()));
    let cache = |uri: &'static str| {
        let app = app.clone();
        async move {
            let res = app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
            res.headers().get("cache-control").map(|v| v.to_str().unwrap().to_owned())
        }
    };
    assert_eq!(cache("/").await.as_deref(), Some("no-cache"));
    assert_eq!(cache("/runs/123").await.as_deref(), Some("no-cache"));
    assert_eq!(cache("/assets/index-abc.js").await.as_deref(), Some("public, max-age=31536000, immutable"));
    assert_eq!(cache("/api/health").await, None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn self_update_is_refused_when_disabled(pool: PgPool) {
    let (app, _) = app(&pool, None);
    let (s, v) = call(&app, "GET", "/api/system", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["self_update"]["enabled"], false);
    assert!(v["self_update"]["reason"].as_str().is_some());
    assert!(!v["boot_id"].as_str().unwrap().is_empty());
    let (s, _) = call(&app, "POST", "/api/system/update", None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = call(&app, "POST", "/api/system/update/check", None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn assistant_threads_belong_to_their_user(pool: PgPool) {
    let store = EventStore::new(pool.clone());
    let state = |user: &str, assistant: bool| AppState {
        store: store.clone(),
        factory: None,
        live: Live::detached(0),
        bench_dir: PathBuf::from("benchmarks"),
        auth: wh_api::auth::AuthConfig::acting_as(user, None),
        self_update: Default::default(),
        assistant,
        assistant_hub: Default::default(),
    };
    let thai = wh_api::app(state("thai", true), None);
    let eve = wh_api::app(state("eve", true), None);
    let off = wh_api::app(state("thai", false), None);

    let (st, _) = call(&off, "POST", "/api/assistant/threads", Some(json!({"message": "hi"}))).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "no assistant to answer");

    let (st, created) = call(&thai, "POST", "/api/assistant/threads", Some(json!({"message": "What is blocked?"}))).await;
    assert_eq!(st, StatusCode::CREATED);
    let id = created["thread_id"].as_str().unwrap().to_owned();

    let (st, detail) = call(&thai, "GET", &format!("/api/assistant/threads/{id}"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(detail["state"]["title"], "What is blocked?");
    assert_eq!(detail["state"]["running"], true);
    let types: Vec<&str> = detail["events"].as_array().unwrap().iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["ThreadStarted", "UserMessaged", "TurnStarted"]);

    let (st, _) = call(&thai, "POST", &format!("/api/assistant/threads/{id}/messages"), Some(json!({"text": "and?"}))).await;
    assert_eq!(st, StatusCode::CONFLICT, "one turn at a time");

    let (st, _) = call(&eve, "GET", &format!("/api/assistant/threads/{id}"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "someone else's thread");
    let (_, list) = call(&eve, "GET", "/api/assistant/threads", None).await;
    assert!(list.as_array().unwrap().is_empty());
    let (_, list) = call(&thai, "GET", "/api/assistant/threads", None).await;
    assert_eq!(list[0]["thread_id"], id.as_str());
    assert_eq!(list[0]["status"], "running");

    let (st, r) = call(&thai, "POST", &format!("/api/assistant/threads/{id}/stop"), None).await;
    assert_eq!((st, r["message"].as_str()), (StatusCode::OK, Some("stopping")));
    let (_, sys) = call(&thai, "GET", "/api/system", None).await;
    assert_eq!(sys["assistant"], true);
}
