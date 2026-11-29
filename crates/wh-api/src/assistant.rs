//! `/api/assistant`: chat threads with the WorkHub assistant (`wh-assistant`).
//! Every thread belongs to the user who started it; others get 404.

use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use wh_assistant::commands::{self as cmd, CommandError};
use wh_core::{ThreadId, assistant::ThreadState};
use wh_metrics::assistant::{self as threads, ThreadRow};

use crate::{ApiError, ApiResult, AppState, Ok_, auth::CurrentUser, dto::EventDto, ok, parse_id};

impl From<CommandError> for ApiError {
    fn from(e: CommandError) -> Self {
        let code = match &e {
            CommandError::NotFound | CommandError::NotYours => StatusCode::NOT_FOUND,
            CommandError::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            CommandError::Busy(_) => StatusCode::CONFLICT,
            CommandError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(code, format!("{e:#}"))
    }
}

fn enabled(s: &AppState) -> Result<(), ApiError> {
    if s.assistant {
        Ok(())
    } else {
        Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "the assistant is not running on this server".into()))
    }
}

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    archived: bool,
    limit: Option<i64>,
}

pub async fn list(
    State(s): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(q): Query<ListQuery>,
) -> ApiResult<Vec<ThreadRow>> {
    Ok(Json(threads::threads(s.pool(), &user.name, q.archived, q.limit.unwrap_or(100).clamp(1, 500)).await?))
}

#[derive(Deserialize)]
pub struct CreateBody {
    title: Option<String>,
    /// First message: starts a turn right away.
    message: Option<String>,
}

#[derive(Serialize)]
pub struct Created {
    thread_id: ThreadId,
}

pub async fn create(
    State(s): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Json(b): Json<CreateBody>,
) -> Result<(StatusCode, Json<Created>), ApiError> {
    if b.message.as_deref().is_some_and(|m| !m.trim().is_empty()) {
        enabled(&s)?;
    }
    let thread_id = cmd::create(&s.store, user.actor(), b.title, b.message).await?;
    Ok((StatusCode::CREATED, Json(Created { thread_id })))
}

#[derive(Serialize)]
pub struct ThreadStateDto {
    title: String,
    running: bool,
    stop_requested: bool,
    turns: u32,
    cost_usd: f64,
    archived: bool,
}

impl From<&ThreadState> for ThreadStateDto {
    fn from(t: &ThreadState) -> Self {
        Self {
            title: t.title.clone(),
            running: t.running.is_some(),
            stop_requested: t.stop_requested,
            turns: t.turns,
            cost_usd: t.cost_usd,
            archived: t.archived,
        }
    }
}

#[derive(Serialize)]
pub struct ThreadDetail {
    thread_id: ThreadId,
    state: ThreadStateDto,
    /// The conversation, oldest first.
    events: Vec<EventDto>,
    /// Whether this server answers messages.
    assistant: bool,
}

pub async fn get(
    State(s): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> ApiResult<ThreadDetail> {
    let thread_id: ThreadId = parse_id(&id, "thread")?;
    let (state, events) = cmd::load(&s.store, thread_id, &user.name).await?;
    Ok(Json(ThreadDetail {
        thread_id,
        state: ThreadStateDto::from(&state),
        events: events.iter().map(EventDto::from).collect(),
        assistant: s.assistant,
    }))
}

#[derive(Deserialize)]
pub struct MessageBody {
    text: String,
}

pub async fn post_message(
    State(s): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    Json(b): Json<MessageBody>,
) -> Result<(StatusCode, Json<Ok_>), ApiError> {
    enabled(&s)?;
    cmd::post(&s.store, user.actor(), parse_id(&id, "thread")?, &b.text).await?;
    Ok((StatusCode::ACCEPTED, ok("message sent")))
}

pub async fn stop(
    State(s): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> ApiResult<Ok_> {
    let stopping = cmd::stop(&s.store, user.actor(), parse_id(&id, "thread")?).await?;
    Ok(ok(if stopping { "stopping" } else { "nothing is running" }))
}

pub async fn archive(
    State(s): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> ApiResult<Ok_> {
    cmd::archive(&s.store, user.actor(), parse_id(&id, "thread")?).await?;
    Ok(ok("archived"))
}
