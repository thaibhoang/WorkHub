//! `/api/assistant`: chat threads with the WorkHub assistant (`wh-assistant`).
//! Every thread belongs to the user who started it; others get 404.

use std::{collections::VecDeque, convert::Infallible};

use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::{StreamExt, stream::BoxStream};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast::{self, error::RecvError};
use wh_assistant::{
    Hub, Live,
    commands::{self as cmd, CommandError},
};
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

fn sse(events: BoxStream<'static, Result<Event, Infallible>>) -> Response {
    Sse::new(events).keep_alive(KeepAlive::default()).into_response()
}

/// The running turn's text as it is written: `delta` {index, text} and `reset`
/// (drop the partial text). Ends when the turn does, at once if none is running.
pub async fn stream(
    State(s): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let id: ThreadId = parse_id(&id, "thread")?;
    let (state, _) = cmd::load(&s.store, id, &user.name).await?;
    let idle = || sse(futures_util::stream::empty().boxed());
    let Some(turn) = state.running.filter(|_| s.assistant) else { return Ok(idle()) };
    let (snapshot, rx) = s.assistant_hub.subscribe(id, turn);
    // The turn may have ended before we subscribed: nothing would close the channel.
    let (state, _) = cmd::load(&s.store, id, &user.name).await?;
    if state.running != Some(turn) {
        s.assistant_hub.close(id, turn);
        return Ok(idle());
    }
    let follow = Follow { hub: s.assistant_hub.clone(), id, turn, pending: snapshot.into(), rx: Some(rx) };
    let events = futures_util::stream::unfold(follow, |mut f| async move {
        let live = f.next().await?;
        Some((Ok(sse_event(live)), f))
    });
    Ok(sse(events.boxed()))
}

fn sse_event(live: Live) -> Event {
    match live {
        Live::Delta { index, text } => Event::default().event("delta").data(json!({"index": index, "text": text}).to_string()),
        Live::Reset => Event::default().event("reset").data("{}"),
    }
}

/// One client's place in a turn's live text.
struct Follow {
    hub: Hub,
    id: ThreadId,
    turn: i64,
    /// A snapshot still to be sent.
    pending: VecDeque<Live>,
    rx: Option<broadcast::Receiver<Live>>,
}

impl Follow {
    async fn next(&mut self) -> Option<Live> {
        if let Some(live) = self.pending.pop_front() {
            return Some(live);
        }
        match self.rx.as_mut()?.recv().await {
            Ok(live) => Some(live),
            Err(RecvError::Closed) => None,
            // Never skip silently: start over from the text so far.
            Err(RecvError::Lagged(_)) => {
                match self.hub.resubscribe(self.id, self.turn) {
                    Some((snapshot, rx)) => (self.pending, self.rx) = (snapshot.into(), Some(rx)),
                    None => self.rx = None,
                }
                Some(Live::Reset)
            }
        }
    }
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
