use sqlx::PgPool;
use wh_core::{RecordedEvent, TaskId, task::TaskEvent};
use wh_eventstore::EventHandler;

use crate::Projection;

/// `question_turns`: when an agent asked, and when and by whom it was answered.
/// Idempotent: a turn is keyed by its `AgentAsked` seq and answered only once.
pub struct QuestionsProjection {
    pool: PgPool,
}

impl QuestionsProjection {
    pub const NAME: &'static str = "question_turns";

    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl EventHandler for QuestionsProjection {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn handle(&mut self, ev: &RecordedEvent) -> anyhow::Result<()> {
        let Some(TaskId(task)) = TaskId::from_stream_id(&ev.stream_id) else {
            return Ok(());
        };
        let (seq, at) = (ev.global_seq, ev.meta.occurred_at);
        match ev.decode::<TaskEvent>()? {
            TaskEvent::AgentAsked { stage, session, .. } => {
                sqlx::query(
                    "INSERT INTO question_turns (task_id, asked_seq, stage, session_id, factory_version, asked_at) \
                     VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (task_id, asked_seq) DO NOTHING",
                )
                .bind(task)
                .bind(seq)
                .bind(stage)
                .bind(session.0)
                .bind(ev.meta.factory_version.as_deref())
                .bind(at)
                .execute(&self.pool)
                .await?;
            }
            TaskEvent::UserAnswered { user, .. } => {
                // Only the latest turn before this answer: a redelivered answer
                // must never close an older, abandoned one.
                sqlx::query(
                    "UPDATE question_turns SET answered_seq = $2, answered_at = $3, answered_by = $4 \
                     WHERE task_id = $1 AND answered_seq IS NULL AND asked_seq = \
                       (SELECT max(asked_seq) FROM question_turns WHERE task_id = $1 AND asked_seq < $2)",
                )
                .bind(task)
                .bind(seq)
                .bind(at)
                .bind(user)
                .execute(&self.pool)
                .await?;
            }
            _ => {}
        }
        Ok(())
    }
}

impl Projection for QuestionsProjection {
    async fn reset(&self) -> anyhow::Result<()> {
        sqlx::query("TRUNCATE question_turns").execute(&self.pool).await?;
        Ok(())
    }
}
