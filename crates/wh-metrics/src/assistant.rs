use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;
use wh_core::{RecordedEvent, ThreadId, assistant::AssistantEvent};
use wh_eventstore::EventHandler;

use crate::Projection;

/// `assistant_threads`: one row per assistant thread. Idempotent via `last_seq`.
pub struct AssistantThreadsProjection {
    pool: PgPool,
}

impl AssistantThreadsProjection {
    pub const NAME: &'static str = "assistant_threads";

    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn preview(s: &str) -> String {
    let s = s.trim();
    match s.char_indices().nth(200) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}

impl EventHandler for AssistantThreadsProjection {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn handle(&mut self, ev: &RecordedEvent) -> anyhow::Result<()> {
        let Some(ThreadId(id)) = ThreadId::from_stream_id(&ev.stream_id) else {
            return Ok(());
        };
        let (seq, at) = (ev.global_seq, ev.meta.occurred_at);
        let update = |set: &str| {
            format!("UPDATE assistant_threads SET {set}, updated_at = $3, last_seq = $2 WHERE thread_id = $1 AND last_seq < $2")
        };
        match ev.decode::<AssistantEvent>()? {
            AssistantEvent::ThreadStarted { user, title } => {
                sqlx::query(
                    "INSERT INTO assistant_threads (thread_id, user_name, title, status, created_at, updated_at, last_seq) \
                     VALUES ($1, $2, $3, 'idle', $4, $4, $5) ON CONFLICT (thread_id) DO NOTHING",
                )
                .bind(id)
                .bind(user)
                .bind(title)
                .bind(at)
                .bind(seq)
                .execute(&self.pool)
                .await?;
            }
            AssistantEvent::UserMessaged { text } | AssistantEvent::AssistantReplied { text } => {
                sqlx::query(&update("last_message = $4")).bind(id).bind(seq).bind(at).bind(preview(&text)).execute(&self.pool).await?;
            }
            AssistantEvent::TurnStarted { .. } => {
                sqlx::query(&update("status = 'running'")).bind(id).bind(seq).bind(at).execute(&self.pool).await?;
            }
            AssistantEvent::TurnCompleted { cost_usd, .. } | AssistantEvent::TurnFailed { cost_usd, .. } => {
                sqlx::query(&update("status = 'idle', turns = turns + 1, cost_usd = cost_usd + $4"))
                    .bind(id)
                    .bind(seq)
                    .bind(at)
                    .bind(cost_usd)
                    .execute(&self.pool).await?;
            }
            AssistantEvent::TurnStopped { .. } => {
                sqlx::query(&update("status = 'idle', turns = turns + 1")).bind(id).bind(seq).bind(at).execute(&self.pool).await?;
            }
            AssistantEvent::ThreadArchived {} => {
                sqlx::query(&update("archived = TRUE")).bind(id).bind(seq).bind(at).execute(&self.pool).await?;
            }
            AssistantEvent::ToolCalled { .. } | AssistantEvent::ToolReturned { .. } | AssistantEvent::TurnStopRequested {} => {}
        }
        Ok(())
    }
}

impl Projection for AssistantThreadsProjection {
    async fn reset(&self) -> anyhow::Result<()> {
        sqlx::query("TRUNCATE assistant_threads").execute(&self.pool).await?;
        Ok(())
    }
}

// ---------- queries ----------

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ThreadRow {
    pub thread_id: Uuid,
    pub user_name: String,
    pub title: String,
    pub status: String,
    pub archived: bool,
    pub turns: i32,
    pub cost_usd: f64,
    pub last_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const COLS: &str = "thread_id, user_name, title, status, archived, turns, cost_usd, last_message, created_at, updated_at";

/// A user's threads, most recently active first.
pub async fn threads(pool: &PgPool, user: &str, archived: bool, limit: i64) -> anyhow::Result<Vec<ThreadRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM assistant_threads WHERE user_name = $1 AND archived = $2 ORDER BY updated_at DESC LIMIT $3"
    ))
    .bind(user)
    .bind(archived)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

pub async fn thread(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<ThreadRow>> {
    Ok(sqlx::query_as(&format!("SELECT {COLS} FROM assistant_threads WHERE thread_id = $1")).bind(id).fetch_optional(pool).await?)
}

/// Threads whose turn is running (for startup recovery).
pub async fn running(pool: &PgPool) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar("SELECT thread_id FROM assistant_threads WHERE status = 'running'").fetch_all(pool).await?)
}
