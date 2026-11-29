//! User commands on threads, shared by the API (and tests). Each validates against
//! the folded thread and appends at its exact version, so a thread never runs two
//! turns at once and a stale command is refused.

use wh_core::{
    Actor, EventMeta, NewEvent, RecordedEvent, ThreadId,
    assistant::{AssistantEvent, ThreadState},
};
use wh_eventstore::{EventStore, ExpectedVersion, StoreError};

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("thread not found")]
    NotFound,
    /// Someone else's thread (reported as not found by the API).
    #[error("thread not found")]
    NotYours,
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Busy(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<StoreError> for CommandError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Conflict { .. } => Self::Busy("the thread changed meanwhile; reload and try again".into()),
            e => Self::Other(e.into()),
        }
    }
}

pub type Result<T> = std::result::Result<T, CommandError>;

/// Longest message accepted.
pub const MAX_MESSAGE: usize = 20_000;

/// The thread's state and events, if it belongs to `user`.
pub async fn load(store: &EventStore, id: ThreadId, user: &str) -> Result<(ThreadState, Vec<RecordedEvent>)> {
    let events = store.read_stream(&id.stream_id()).await?;
    if events.is_empty() {
        return Err(CommandError::NotFound);
    }
    let state = ThreadState::fold(&events).map_err(anyhow::Error::from)?;
    if state.user != user {
        return Err(CommandError::NotYours);
    }
    Ok((state, events))
}

fn user_name(actor: &Actor) -> String {
    match actor {
        Actor::Human { user, .. } => user.clone(),
        Actor::Agent { session } => format!("agent:{session}"),
        Actor::System { component } => component.clone(),
    }
}

fn check_text(text: &str) -> Result<String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(CommandError::Invalid("the message is empty".into()));
    }
    if text.chars().count() > MAX_MESSAGE {
        return Err(CommandError::Invalid(format!("the message is longer than {MAX_MESSAGE} characters")));
    }
    Ok(text.to_owned())
}

fn title_from(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("New chat").trim();
    match line.char_indices().nth(60) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

async fn append(store: &EventStore, id: ThreadId, expected: ExpectedVersion, actor: &Actor, evs: &[AssistantEvent]) -> Result<()> {
    let news = evs
        .iter()
        .map(|e| NewEvent::from_domain(e, EventMeta::new(id.0, actor.clone())))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(anyhow::Error::from)?;
    store.append(&id.stream_id(), expected, news).await?;
    wh_metrics::catch_up_all(store).await?;
    Ok(())
}

/// Start a thread for the acting user, optionally with its first message (which
/// starts a turn right away). The title defaults to the message's first line.
pub async fn create(store: &EventStore, actor: Actor, title: Option<String>, message: Option<String>) -> Result<ThreadId> {
    let message = message.filter(|m| !m.trim().is_empty()).map(|m| check_text(&m)).transpose()?;
    let title = title
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| message.as_deref().map(title_from).unwrap_or_else(|| "New chat".into()));
    let id = ThreadId::new();
    let mut evs = vec![AssistantEvent::ThreadStarted { user: user_name(&actor), title }];
    if let Some(text) = message {
        evs.push(AssistantEvent::UserMessaged { text });
        evs.push(AssistantEvent::TurnStarted { model: None });
    }
    append(store, id, ExpectedVersion::NoStream, &actor, &evs).await?;
    Ok(id)
}

/// Post a message: it starts a turn, unless one is running.
pub async fn post(store: &EventStore, actor: Actor, id: ThreadId, text: &str) -> Result<()> {
    let text = check_text(text)?;
    let (state, _) = load(store, id, &user_name(&actor)).await?;
    if state.archived {
        return Err(CommandError::Invalid("the thread is archived".into()));
    }
    if state.running.is_some() {
        return Err(CommandError::Busy("the assistant is still answering; wait or stop it".into()));
    }
    let evs = [AssistantEvent::UserMessaged { text }, AssistantEvent::TurnStarted { model: None }];
    append(store, id, ExpectedVersion::Exact(state.version), &actor, &evs).await
}

/// Ask the running turn to stop. Returns false when nothing was running.
pub async fn stop(store: &EventStore, actor: Actor, id: ThreadId) -> Result<bool> {
    let (state, _) = load(store, id, &user_name(&actor)).await?;
    if state.running.is_none() || state.stop_requested {
        return Ok(state.running.is_some());
    }
    append(store, id, ExpectedVersion::Exact(state.version), &actor, &[AssistantEvent::TurnStopRequested {}]).await?;
    Ok(true)
}

pub async fn archive(store: &EventStore, actor: Actor, id: ThreadId) -> Result<()> {
    let (state, _) = load(store, id, &user_name(&actor)).await?;
    if state.archived {
        return Ok(());
    }
    if state.running.is_some() {
        return Err(CommandError::Busy("stop the running answer first".into()));
    }
    append(store, id, ExpectedVersion::Exact(state.version), &actor, &[AssistantEvent::ThreadArchived {}]).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_is_the_first_line_cut() {
        assert_eq!(title_from("\n  Approve the spec of task X  \nmore"), "Approve the spec of task X");
        assert_eq!(title_from(&"a".repeat(70)), format!("{}…", "a".repeat(60)));
    }
}
