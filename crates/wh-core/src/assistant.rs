//! The assistant: a chat thread in which a Claude agent acts on WorkHub for one
//! user through the `wh mcp` tools. Events live on `assistant-<thread>`.
//!
//! A turn starts when the user posts a message: `UserMessaged` and `TurnStarted`
//! are appended together at the thread's exact version, so a thread runs at most
//! one turn at a time. The agent's messages and tool calls are appended as they
//! happen, and the turn ends with `TurnCompleted` or `TurnFailed`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{FailureClass, RecordedEvent, event::DomainEvent, session::TokenUsage};

/// A tool asking the user to confirm before it acts (`needs_confirmation`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfirmRequest {
    /// What the tool would do, in words.
    pub action: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AssistantEvent {
    ThreadStarted {
        /// The user the thread belongs to (and acts as).
        user: String,
        title: String,
    },
    UserMessaged {
        text: String,
    },
    /// Claims the turn for the latest message.
    TurnStarted {
        model: Option<String>,
    },
    /// Text the agent wrote.
    AssistantReplied {
        text: String,
    },
    ToolCalled {
        tool_use_id: String,
        /// Without the `mcp__workhub__` prefix.
        tool: String,
        input: Value,
    },
    ToolReturned {
        tool_use_id: String,
        /// Cut to a few thousand characters.
        output: String,
        is_error: bool,
        #[serde(default)]
        confirm: Option<ConfirmRequest>,
    },
    /// The user asked to stop the running turn.
    TurnStopRequested {},
    TurnCompleted {
        /// Claude Code's session id; the next turn resumes it.
        runtime_session_id: Option<String>,
        cost_usd: f64,
        usage: TokenUsage,
        duration_ms: u64,
        num_turns: u32,
    },
    TurnFailed {
        class: FailureClass,
        message: String,
        cost_usd: f64,
        duration_ms: u64,
        /// Set when the runtime session can still be resumed.
        #[serde(default)]
        runtime_session_id: Option<String>,
    },
    /// The turn was stopped at the user's request.
    TurnStopped {
        duration_ms: u64,
    },
    ThreadArchived {},
}

impl DomainEvent for AssistantEvent {
    fn event_type(&self) -> &'static str {
        match self {
            Self::ThreadStarted { .. } => "ThreadStarted",
            Self::UserMessaged { .. } => "UserMessaged",
            Self::TurnStarted { .. } => "TurnStarted",
            Self::AssistantReplied { .. } => "AssistantReplied",
            Self::ToolCalled { .. } => "ToolCalled",
            Self::ToolReturned { .. } => "ToolReturned",
            Self::TurnStopRequested { .. } => "TurnStopRequested",
            Self::TurnCompleted { .. } => "TurnCompleted",
            Self::TurnFailed { .. } => "TurnFailed",
            Self::TurnStopped { .. } => "TurnStopped",
            Self::ThreadArchived { .. } => "ThreadArchived",
        }
    }
}

/// A thread folded from its events. Pure.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThreadState {
    /// Stream version of the last event applied.
    pub version: i64,
    pub user: String,
    pub title: String,
    /// Stream version of the running turn's `TurnStarted`.
    pub running: Option<i64>,
    pub stop_requested: bool,
    /// The latest user message (the running turn's prompt).
    pub last_user_text: Option<String>,
    /// Resume this runtime session on the next turn.
    pub runtime_session_id: Option<String>,
    pub turns: u32,
    pub cost_usd: f64,
    pub archived: bool,
}

impl ThreadState {
    pub fn fold(events: &[RecordedEvent]) -> Result<Self, serde_json::Error> {
        let mut s = Self::default();
        for e in events {
            s.apply(e.stream_version, e.decode()?);
        }
        Ok(s)
    }

    pub fn apply(&mut self, version: i64, ev: AssistantEvent) {
        self.version = version;
        match ev {
            AssistantEvent::ThreadStarted { user, title } => {
                self.user = user;
                self.title = title;
            }
            AssistantEvent::UserMessaged { text } => self.last_user_text = Some(text),
            AssistantEvent::TurnStarted { .. } => {
                self.running = Some(version);
                self.stop_requested = false;
            }
            AssistantEvent::TurnStopRequested {} => self.stop_requested = self.running.is_some(),
            AssistantEvent::TurnCompleted { runtime_session_id, cost_usd, .. } => {
                self.end(cost_usd);
                if runtime_session_id.is_some() {
                    self.runtime_session_id = runtime_session_id;
                }
            }
            AssistantEvent::TurnFailed { cost_usd, runtime_session_id, .. } => {
                self.end(cost_usd);
                if runtime_session_id.is_some() {
                    self.runtime_session_id = runtime_session_id;
                }
            }
            AssistantEvent::TurnStopped { .. } => self.end(0.0),
            AssistantEvent::ThreadArchived {} => self.archived = true,
            AssistantEvent::AssistantReplied { .. } | AssistantEvent::ToolCalled { .. } | AssistantEvent::ToolReturned { .. } => {}
        }
    }

    fn end(&mut self, cost_usd: f64) {
        if self.running.take().is_some() {
            self.turns += 1;
        }
        self.stop_requested = false;
        self.cost_usd += cost_usd;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completed(sid: Option<&str>, cost: f64) -> AssistantEvent {
        AssistantEvent::TurnCompleted {
            runtime_session_id: sid.map(Into::into),
            cost_usd: cost,
            usage: TokenUsage::default(),
            duration_ms: 1,
            num_turns: 1,
        }
    }

    #[test]
    fn fold_tracks_turns_and_resume_id() {
        let mut s = ThreadState::default();
        s.apply(1, AssistantEvent::ThreadStarted { user: "thai".into(), title: "t".into() });
        s.apply(2, AssistantEvent::UserMessaged { text: "hi".into() });
        s.apply(3, AssistantEvent::TurnStarted { model: None });
        assert_eq!(s.running, Some(3));
        s.apply(4, AssistantEvent::TurnStopRequested {});
        assert!(s.stop_requested);
        s.apply(5, completed(Some("rt-1"), 0.25));
        assert_eq!((s.running, s.stop_requested, s.turns), (None, false, 1));
        assert_eq!(s.runtime_session_id.as_deref(), Some("rt-1"));
        // A turn without a session id (failed early) keeps the previous one.
        s.apply(6, AssistantEvent::UserMessaged { text: "again".into() });
        s.apply(7, AssistantEvent::TurnStarted { model: None });
        s.apply(8, AssistantEvent::TurnFailed {
            class: FailureClass::Timeout,
            message: "x".into(),
            cost_usd: 0.5,
            duration_ms: 1,
            runtime_session_id: None,
        });
        assert_eq!(s.runtime_session_id.as_deref(), Some("rt-1"));
        assert_eq!((s.turns, s.cost_usd, s.version), (2, 0.75, 8));
        assert_eq!(s.last_user_text.as_deref(), Some("again"));
        // A stop with nothing running is a no-op.
        s.apply(9, AssistantEvent::TurnStopRequested {});
        assert!(!s.stop_requested);
        s.apply(10, AssistantEvent::UserMessaged { text: "3".into() });
        s.apply(11, AssistantEvent::TurnStarted { model: None });
        s.apply(12, AssistantEvent::TurnStopRequested {});
        s.apply(13, AssistantEvent::TurnStopped { duration_ms: 5 });
        assert_eq!((s.running, s.stop_requested, s.turns), (None, false, 3));
    }
}
