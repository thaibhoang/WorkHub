use std::{collections::BTreeMap, future::Future, path::PathBuf, time::Duration};

use tokio::sync::mpsc::UnboundedSender;
use wh_core::{FailureClass, session::TokenUsage};

use crate::docker::Container;

/// Whether the runtime keeps the conversation after the session ends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SessionMode {
    /// Nothing is saved; the conversation cannot be continued.
    #[default]
    Ephemeral,
    /// Saved, so a later request can resume it.
    Persist,
    /// Continue the saved conversation with this runtime session id. Run it in the
    /// same `workdir` (and sandbox home) as the session being resumed.
    Resume(String),
}

/// Everything a runtime needs to execute one agent session.
#[derive(Debug, Clone)]
pub struct AgentRequest {
    pub prompt: String,
    pub workdir: PathBuf,
    pub transcript_path: PathBuf,
    pub model: Option<String>,
    pub budget_usd: Option<f64>,
    pub permission_mode: Option<String>,
    pub allowed_tools: Vec<String>,
    /// Load the user's MCP servers too (off by default: they cost context tokens).
    pub with_user_mcp: bool,
    pub timeout: Duration,
    /// Restrict the built-in tool set (`Some(vec![])` = no tools, e.g. for a judge).
    /// `None` keeps the runtime's default tools.
    pub tools: Option<Vec<String>>,
    /// Run the agent inside this container instead of directly on the host.
    pub container: Option<Container>,
    /// Extra environment for the agent process. With a container, each variable is
    /// also passed in by name (values never appear on the docker command line).
    pub env: BTreeMap<String, String>,
    pub session: SessionMode,
    /// MCP servers for this session (`--mcp-config`); with `--strict-mcp-config` they
    /// are the only ones loaded.
    pub mcp_config: Option<PathBuf>,
    /// Appended to the runtime's system prompt.
    pub append_system_prompt: Option<String>,
    /// Report the text as it is written ([`Signal::TextDelta`]).
    pub partial_messages: bool,
}

/// Live progress reported while the session runs.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    Ready {
        runtime_session_id: Option<String>,
        model: Option<String>,
    },
    ToolCalled {
        tool: String,
        ok: bool,
        duration_ms: u64,
    },
    /// A raw `assistant` or `user` message of the conversation (text, tool calls and
    /// their results), for consumers that show the conversation as it happens.
    Message(serde_json::Value),
    /// A piece of text of the message being written (only with
    /// [`AgentRequest::partial_messages`]). `index` is the content block's index
    /// within that message. The whole text still arrives as a `Message`.
    TextDelta { index: u64, text: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum OutcomeStatus {
    Succeeded,
    Failed {
        class: FailureClass,
        message: String,
        retryable: bool,
    },
}

/// Final result of a session. Runtimes never return `Err`: every failure is
/// classified into an `Outcome` so it shows up in metrics.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub status: OutcomeStatus,
    pub usage: TokenUsage,
    /// A runtime reports the conversation's total so far (what `claude` does on
    /// `--resume`); the runner turns it into this turn's cost before recording it.
    /// `num_turns` and `usage` are per run.
    pub cost_usd: f64,
    pub num_turns: u32,
    pub duration_ms: u64,
    pub summary: Option<String>,
}

impl Outcome {
    pub fn failed(class: FailureClass, message: impl Into<String>, retryable: bool, duration: Duration) -> Self {
        Self {
            status: OutcomeStatus::Failed { class, message: message.into(), retryable },
            usage: TokenUsage::default(),
            cost_usd: 0.0,
            num_turns: 0,
            duration_ms: duration.as_millis() as u64,
            summary: None,
        }
    }
}

pub trait AgentRuntime: Send + Sync {
    /// Short identifier recorded on `AgentDispatched` (e.g. "claude-code").
    fn name(&self) -> &str;
    fn run(&self, req: &AgentRequest, signals: UnboundedSender<Signal>) -> impl Future<Output = Outcome> + Send;
}
