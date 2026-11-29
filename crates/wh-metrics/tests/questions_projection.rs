use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use wh_core::{
    AUTO_ANSWER_USER, Actor, EventMeta, NewEvent, SessionId, TaskId,
    session::SessionEvent,
    task::{AUTOPILOT_REVIEWER, TaskEvent, TaskSource},
};
use wh_eventstore::{EventStore, ExpectedVersion, Subscription};
use wh_metrics::{proposals::version_stats, queries, questions::QuestionsProjection};

/// Test clock: `n` seconds after a base one hour ago.
fn at(base: DateTime<Utc>, n: i64) -> DateTime<Utc> {
    base + Duration::seconds(n)
}

fn base() -> DateTime<Utc> {
    let t = Utc::now() - Duration::hours(1);
    DateTime::from_timestamp(t.timestamp(), 0).unwrap()
}

async fn append(store: &EventStore, task: TaskId, when: DateTime<Utc>, version: &str, e: TaskEvent) {
    let mut meta = EventMeta::new(task.0, Actor::System { component: "test".into() });
    meta.occurred_at = when;
    meta.factory_version = Some(version.into());
    store
        .append(&task.stream_id(), ExpectedVersion::Any, vec![NewEvent::from_domain(&e, meta).unwrap()])
        .await
        .unwrap();
}

fn created(benchmark: bool) -> TaskEvent {
    let mut v = serde_json::to_value(TaskEvent::TaskCreated {
        title: "T".into(),
        body: None,
        source: TaskSource::Cli,
        factory: Some("f".into()),
        benchmark: None,
        external_ref: None,
        parent: None,
        draft: false,
        autopilot: false,
    })
    .unwrap();
    if benchmark {
        v["benchmark"] = serde_json::json!({ "run": uuid::Uuid::now_v7(), "case": "c" });
    }
    serde_json::from_value(v).unwrap()
}

fn asked() -> TaskEvent {
    TaskEvent::AgentAsked { stage: "spec".into(), session: SessionId::new(), questions: vec![], resume: None }
}

fn answered(user: &str) -> TaskEvent {
    TaskEvent::UserAnswered { stage: "spec".into(), answers: vec![], user: user.into() }
}

type Row = (uuid::Uuid, i64, String, Option<String>, DateTime<Utc>, Option<DateTime<Utc>>, Option<String>);

async fn rows(pool: &PgPool) -> Vec<Row> {
    sqlx::query_as(
        "SELECT task_id, asked_seq, stage, factory_version, asked_at, answered_at, answered_by \
         FROM question_turns ORDER BY asked_seq",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn questions_are_idempotent_and_rebuild_identically(pool: PgPool) {
    let store = EventStore::new(pool.clone());
    let task = TaskId::new();
    let t = base();
    // The first question is abandoned (blocked while waiting), the second answered.
    append(&store, task, t, "v1", created(false)).await;
    append(&store, task, at(t, 10), "v1", asked()).await;
    append(&store, task, at(t, 20), "v1", TaskEvent::TaskBlocked { stage: Some("spec".into()), reason: "x".into() }).await;
    append(&store, task, at(t, 30), "v1", asked()).await;
    append(&store, task, at(t, 90), "v1", answered("alice")).await;

    let mut proj = QuestionsProjection::new(pool.clone());
    let sub = Subscription::new(store.clone());
    sub.catch_up(&mut proj).await.unwrap();
    let first = rows(&pool).await;
    assert_eq!(first.len(), 2);
    assert_eq!((first[0].4, first[0].5, first[0].6.clone()), (at(t, 10), None, None));
    assert_eq!((first[1].4, first[1].5, first[1].6.as_deref()), (at(t, 30), Some(at(t, 90)), Some("alice")));
    assert_eq!(first[1].3.as_deref(), Some("v1"));

    store.reset_checkpoint(QuestionsProjection::NAME).await.unwrap();
    sub.catch_up(&mut proj).await.unwrap();
    assert_eq!(rows(&pool).await, first);

    wh_metrics::rebuild(&store, &mut proj).await.unwrap();
    assert_eq!(rows(&pool).await, first);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn answer_wait_is_subtracted_from_durations(pool: PgPool) {
    let store = EventStore::new(pool.clone());
    let task = TaskId::new();
    let t = base();
    append(&store, task, t, "v1", created(false)).await;
    append(&store, task, at(t, 10), "v1", asked()).await;
    append(&store, task, at(t, 70), "v1", answered(AUTOPILOT_REVIEWER)).await; // 60 s before the PR
    append(&store, task, at(t, 80), "v1", asked()).await; // abandoned: subtracts nothing
    append(&store, task, at(t, 85), "v1", TaskEvent::TaskBlocked { stage: None, reason: "x".into() }).await;
    append(&store, task, at(t, 90), "v1", asked()).await; // straddles shipped_at (100)
    append(&store, task, at(t, 130), "v1", answered("alice")).await;
    wh_metrics::catch_up_all(&store).await.unwrap();
    // Milestones are set directly: only the queries are under test here.
    sqlx::query(
        "UPDATE tasks_view SET status = 'done', shipped_at = $1, first_review_at = $2, merged_at = $3, completed_at = $3",
    )
    .bind(at(t, 100))
    .bind(at(t, 160))
    .bind(at(t, 200))
    .execute(&pool)
    .await
    .unwrap();

    let totals = queries::totals(&pool, 7).await.unwrap();
    // 200 s - (60 + 40)
    assert_eq!((totals.cycle_p50_ms, totals.cycle_p90_ms), (Some(100_000.0), Some(100_000.0)));
    let c = queries::cycle_times(&pool, 7).await.unwrap();
    assert_eq!(c.kickoff_to_pr_p50_ms, Some(30_000.0)); // 100 - 60 - 10 (clipped)
    assert_eq!(c.pr_to_first_review_p50_ms, Some(30_000.0)); // 60 - 30
    assert_eq!(c.review_to_merge_p50_ms, Some(40_000.0));
    assert_eq!(c.kickoff_to_merge_p50_ms, Some(100_000.0));
    assert_eq!(c.kickoff_to_merge_p95_ms, Some(100_000.0));
    let summary = queries::task(&pool, task.0).await.unwrap().unwrap();
    assert_eq!((summary.answer_wait_ms, summary.waiting_since), (100_000, None));

    // A pending question: `waiting_since` is set, nothing more is subtracted.
    sqlx::query("UPDATE tasks_view SET status = 'running'").execute(&pool).await.unwrap();
    append(&store, task, at(t, 300), "v1", asked()).await;
    wh_metrics::catch_up_all(&store).await.unwrap();
    let summary = queries::task(&pool, task.0).await.unwrap().unwrap();
    assert_eq!(summary.status, "awaiting_input");
    assert_eq!((summary.answer_wait_ms, summary.waiting_since), (100_000, Some(at(t, 300))));
}

async fn session(store: &EventStore, task: TaskId, id: SessionId, benchmark: bool) {
    let mut meta = EventMeta::new(task.0, Actor::System { component: "test".into() });
    meta.factory_version = Some("v1".into());
    let mut dispatched = serde_json::json!({
        "type": "AgentDispatched", "task_id": task.0, "stage": "spec", "agent": "spec",
        "runtime": "fake", "prompt": "p", "timeout_secs": 60
    });
    if benchmark {
        dispatched["benchmark"] = serde_json::json!(uuid::Uuid::now_v7());
    }
    let events: Vec<SessionEvent> = vec![
        serde_json::from_value(dispatched).unwrap(),
        serde_json::from_value(serde_json::json!({ "type": "AgentSessionCompleted", "duration_ms": 1000, "num_turns": 1 })).unwrap(),
    ];
    let events = events.iter().map(|e| NewEvent::from_domain(e, meta.clone()).unwrap()).collect();
    store.append(&id.stream_id(), ExpectedVersion::Any, events).await.unwrap();
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn interventions_count_only_human_answers_of_live_tasks(pool: PgPool) {
    let store = EventStore::new(pool.clone());
    let t = base();
    let (live, bench) = (TaskId::new(), TaskId::new());
    append(&store, live, t, "v1", created(false)).await;
    append(&store, bench, t, "v1", created(true)).await;
    for (n, (user, wait)) in [("alice", 10), ("bob", 30), (AUTO_ANSWER_USER, 500), (AUTOPILOT_REVIEWER, 700)].into_iter().enumerate() {
        let start = n as i64 * 1000;
        append(&store, live, at(t, start), "v1", asked()).await;
        append(&store, live, at(t, start + wait), "v1", answered(user)).await;
    }
    append(&store, live, at(t, 4000), "v1", asked()).await; // never answered
    append(&store, bench, t, "v1", asked()).await;
    append(&store, bench, at(t, 900), "v1", answered("alice")).await;
    session(&store, live, SessionId::new(), false).await;
    wh_metrics::catch_up_all(&store).await.unwrap();

    let totals = queries::totals(&pool, 7).await.unwrap();
    assert_eq!(totals.human_answers, 2);
    assert_eq!((totals.answer_wait_p50_ms, totals.answer_wait_p95_ms), (Some(20_000.0), Some(29_000.0)));
    for factory in [None, Some("f")] {
        let v = version_stats(&pool, factory).await.unwrap().remove(0);
        assert_eq!((v.human_answers, v.sessions), (2, 1));
        assert_eq!((v.answer_wait_p50_ms, v.answer_wait_p95_ms), (Some(20_000.0), Some(29_000.0)));
    }
    assert!(version_stats(&pool, Some("other")).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn session_duration_is_per_process_not_wall_clock(pool: PgPool) {
    let store = EventStore::new(pool.clone());
    let task = TaskId::new();
    // A paused session and its resume are separate sessions, a long wait apart.
    let (paused, resumed) = (SessionId::new(), SessionId::new());
    for (id, when, duration) in [(paused, base() - Duration::days(1), 1500), (resumed, base(), 2500)] {
        let mut meta = EventMeta::new(task.0, Actor::System { component: "test".into() });
        meta.occurred_at = when;
        let events: Vec<SessionEvent> = [
            serde_json::json!({ "type": "AgentDispatched", "task_id": task.0, "stage": "spec", "agent": "spec",
                "runtime": "fake", "prompt": "p", "timeout_secs": 60 }),
            serde_json::json!({ "type": "AgentSessionCompleted", "duration_ms": duration, "num_turns": 1 }),
        ]
        .into_iter()
        .map(|v| serde_json::from_value(v).unwrap())
        .collect();
        let events = events.iter().map(|e| NewEvent::from_domain(e, meta.clone()).unwrap()).collect();
        store.append(&id.stream_id(), ExpectedVersion::Any, events).await.unwrap();
    }
    wh_metrics::catch_up_all(&store).await.unwrap();
    for (id, duration) in [(paused, 1500), (resumed, 2500)] {
        assert_eq!(queries::session(&pool, id.0).await.unwrap().unwrap().duration_ms, Some(duration));
    }
}
