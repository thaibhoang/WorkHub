//! The assistant: a chat agent that acts on WorkHub for a user.
//!
//! The API appends `UserMessaged` + `TurnStarted` ([`commands::post`]).
//! [`AssistantService`] consumes `assistant-*` events: on `TurnStarted` it runs
//! Claude Code with no built-in tools and only the WorkHub MCP server (`wh mcp`
//! acting as the thread's user, `via = assistant:<thread>`), resuming the
//! thread's runtime session so the conversation carries over. The agent's text,
//! tool calls and tool results are appended as they arrive (the UI follows them
//! over SSE), then `TurnCompleted` / `TurnFailed`. `TurnStopRequested` aborts
//! the turn (killing the process) and appends `TurnStopped`.
//!
//! Text still being written is only published in memory ([`live::Hub`]).
//!
//! Turns run in the process that consumes the events (`wh serve`); on startup
//! [`AssistantService::recover`] fails turns a previous process left running.
//! Assistant cost is not part of the pipeline metrics (its own streams).

pub mod commands;
pub mod live;
pub mod prompt;
pub mod stream;

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Context;
use serde_json::json;
use tokio::task::AbortHandle;
use wh_core::{
    Actor, EventMeta, FailureClass, NewEvent, RecordedEvent, ThreadId,
    assistant::{AssistantEvent, ThreadState},
};
use wh_eventstore::{EventHandler, EventStore, ExpectedVersion};
use wh_runner::{AgentRequest, AgentRuntime, Outcome, OutcomeStatus, SessionMode, Signal};

pub use live::{Hub, Live};

/// Consumer name (checkpoint key).
pub const CONSUMER: &str = "assistant";

/// How to start the WorkHub MCP server for a turn.
#[derive(Debug, Clone)]
pub struct McpLaunch {
    /// The `wh` binary.
    pub command: PathBuf,
    /// Arguments after `mcp` (e.g. `--factory F --bench-dir B`); `--actor` and
    /// `--via` are added per thread.
    pub args: Vec<String>,
    /// Environment of the MCP server only (`DATABASE_URL`, `WH_MCP_SECRET`): the
    /// agent process itself never gets them.
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub model: Option<String>,
    /// Per turn.
    pub budget_usd: f64,
    pub timeout: Duration,
    /// Turn workdirs live in `<data_dir>/assistant/<thread>`, transcripts in `<data_dir>/transcripts`.
    pub data_dir: PathBuf,
    pub mcp: McpLaunch,
}

/// How turns are executed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// Await the turn inside the event handler (deterministic; tests).
    Inline,
    /// Run turns in the background (they can be stopped).
    Spawn,
}

pub struct AssistantService<R> {
    inner: Arc<Inner<R>>,
    dispatch: Dispatch,
}

struct Inner<R> {
    store: EventStore,
    runtime: R,
    cfg: Config,
    running: Mutex<HashMap<ThreadId, (AbortHandle, Instant)>>,
    hub: Hub,
}

impl<R: AgentRuntime + 'static> AssistantService<R> {
    pub fn new(store: EventStore, runtime: R, cfg: Config, dispatch: Dispatch) -> Self {
        let (running, hub) = (Mutex::new(HashMap::new()), Hub::default());
        Self { inner: Arc::new(Inner { store, runtime, cfg, running, hub }), dispatch }
    }

    /// Publish the text of running turns to `hub` (call right after [`Self::new`]).
    pub fn with_hub(mut self, hub: Hub) -> Self {
        Arc::get_mut(&mut self.inner).expect("no turn has started yet").hub = hub;
        self
    }

    /// On the very first start, skip the history (old turns are settled by [`Self::recover`]).
    pub async fn start_from_head_if_new(&self) -> anyhow::Result<()> {
        let store = &self.inner.store;
        if store.load_checkpoint(CONSUMER).await? == 0 {
            store.save_checkpoint(CONSUMER, store.head_seq().await?).await?;
        }
        Ok(())
    }

    /// Call once at startup, before subscribing: fail every turn still marked
    /// running (the process that ran it is gone). Returns those threads.
    pub async fn recover(&self) -> anyhow::Result<Vec<ThreadId>> {
        const SETTLED: [&str; 5] = ["ThreadStarted", "TurnCompleted", "TurnFailed", "TurnStopped", "ThreadArchived"];
        let store = &self.inner.store;
        let mut out = Vec::new();
        for (stream, _, head) in store.stream_heads(&format!("{}-", ThreadId::STREAM_PREFIX)).await? {
            if SETTLED.contains(&head.as_str()) {
                continue;
            }
            let Some(id) = ThreadId::from_stream_id(&stream) else { continue };
            let state = ThreadState::fold(&store.read_stream(&stream).await?)?;
            if state.running.is_none() {
                continue;
            }
            let ev = AssistantEvent::TurnFailed {
                class: FailureClass::Infra,
                message: "interrupted: WorkHub restarted during this answer; send the message again".into(),
                cost_usd: 0.0,
                duration_ms: 0,
                runtime_session_id: None,
            };
            self.inner.append(id, &[ev]).await?;
            // A client may have connected before this ran.
            if let Some(turn) = state.running {
                self.inner.hub.close(id, turn);
            }
            out.push(id);
        }
        Ok(out)
    }

    /// Threads with a turn running in this process.
    pub fn running(&self) -> Vec<ThreadId> {
        self.inner.running.lock().expect("lock").keys().copied().collect()
    }

    async fn on_turn_started(&self, id: ThreadId, version: i64) -> anyhow::Result<()> {
        let state = ThreadState::fold(&self.inner.store.read_stream(&id.stream_id()).await?)?;
        // Already settled (redelivery), or a newer turn claimed since.
        if state.running != Some(version) || state.stop_requested {
            return Ok(());
        }
        match self.dispatch {
            Dispatch::Inline => self.inner.clone().turn(id, state).await,
            Dispatch::Spawn => {
                let mut running = self.inner.running.lock().expect("lock");
                if running.contains_key(&id) {
                    return Ok(());
                }
                let inner = self.inner.clone();
                let task = tokio::spawn(async move {
                    let turn = state.running;
                    if let Err(e) = inner.clone().turn(id, state).await {
                        tracing::error!(thread = %id, "assistant turn: {e:#}");
                        let ev = AssistantEvent::TurnFailed {
                            class: FailureClass::Infra,
                            message: format!("{e:#}"),
                            cost_usd: 0.0,
                            duration_ms: 0,
                            runtime_session_id: None,
                        };
                        let _ = inner.append(id, &[ev]).await;
                        // Again: a client may have reopened it before that append.
                        if let Some(turn) = turn {
                            inner.hub.close(id, turn);
                        }
                    }
                    inner.running.lock().expect("lock").remove(&id);
                });
                running.insert(id, (task.abort_handle(), Instant::now()));
                Ok(())
            }
        }
    }

    async fn on_stop_requested(&self, id: ThreadId) -> anyhow::Result<()> {
        let taken = self.inner.running.lock().expect("lock").remove(&id);
        let state = ThreadState::fold(&self.inner.store.read_stream(&id.stream_id()).await?)?;
        if !state.stop_requested {
            return Ok(()); // already settled
        }
        let duration_ms = match taken {
            Some((handle, started)) => {
                handle.abort(); // drops the runtime future, which kills the process
                started.elapsed().as_millis() as u64
            }
            // Not running here (this process restarted, or Inline): just settle it.
            None => 0,
        };
        self.inner.append(id, &[AssistantEvent::TurnStopped { duration_ms }]).await?;
        // After the append, so a client that reconnects meanwhile is closed too.
        if let Some(turn) = state.running {
            self.inner.hub.close(id, turn);
        }
        Ok(())
    }
}

impl<R: AgentRuntime + 'static> EventHandler for AssistantService<R> {
    fn name(&self) -> &str {
        CONSUMER
    }

    async fn handle(&mut self, ev: &RecordedEvent) -> anyhow::Result<()> {
        let Some(id) = ThreadId::from_stream_id(&ev.stream_id) else { return Ok(()) };
        match ev.event_type.as_str() {
            "TurnStarted" => self.on_turn_started(id, ev.stream_version).await,
            "TurnStopRequested" => self.on_stop_requested(id).await,
            _ => Ok(()),
        }
    }
}

impl<R: AgentRuntime + 'static> Inner<R> {
    async fn append(&self, id: ThreadId, evs: &[AssistantEvent]) -> anyhow::Result<()> {
        let actor = Actor::System { component: CONSUMER.into() };
        let news = evs
            .iter()
            .map(|e| NewEvent::from_domain(e, EventMeta::new(id.0, actor.clone())))
            .collect::<Result<Vec<_>, _>>()?;
        self.store.append(&id.stream_id(), ExpectedVersion::Any, news).await?;
        Ok(())
    }

    /// Run one turn to its end and record it. `Err` only for WorkHub-side problems.
    async fn turn(self: Arc<Self>, id: ThreadId, state: ThreadState) -> anyhow::Result<()> {
        let t0 = Instant::now();
        let turn = state.running.context("no turn is running")?;
        let _open = self.hub.open(id, turn); // closed however this ends
        let dir = self.cfg.data_dir.join("assistant").join(id.to_string());
        let transcripts = self.cfg.data_dir.join("transcripts");
        tokio::fs::create_dir_all(&dir).await.context("create assistant workdir")?;
        tokio::fs::create_dir_all(&transcripts).await.context("create transcripts dir")?;
        let mcp_path = dir.join("mcp.json");
        write_private(&mcp_path, &self.mcp_config(id, &state.user)).await?;
        let prompt = state.last_user_text.clone().unwrap_or_default();
        let session = state.runtime_session_id.clone().map(SessionMode::Resume).unwrap_or(SessionMode::Persist);
        let transcript = transcripts.join(format!("assistant-{id}-{turn}.jsonl"));

        let mut run = self.run_once(id, &state, prompt, session.clone(), &dir, &mcp_path, &transcript).await;
        if matches!(&run.0.status, OutcomeStatus::Failed { class: FailureClass::SessionLost, .. }) {
            // The saved conversation is gone: start a new one that carries the history.
            let history: Vec<AssistantEvent> =
                self.store.read_stream(&id.stream_id()).await?.iter().filter_map(|e| e.decode().ok()).collect();
            let prompt = prompt::replay_prompt(&history);
            self.hub.reset(id, turn);
            run = self.run_once(id, &state, prompt, SessionMode::Persist, &dir, &mcp_path, &transcript).await;
        }
        let _ = tokio::fs::remove_file(&mcp_path).await; // holds the database URL
        let (o, sid, replied) = run;
        let duration_ms = t0.elapsed().as_millis() as u64;
        let mut evs = Vec::new();
        if !replied && let Some(text) = o.summary.clone().filter(|t| !t.trim().is_empty()) {
            evs.push(AssistantEvent::AssistantReplied { text });
        }
        evs.push(match o.status {
            OutcomeStatus::Succeeded => AssistantEvent::TurnCompleted {
                runtime_session_id: sid,
                cost_usd: o.cost_usd,
                usage: o.usage,
                duration_ms,
                num_turns: o.num_turns,
            },
            OutcomeStatus::Failed { class, message, .. } => AssistantEvent::TurnFailed {
                class,
                message,
                cost_usd: o.cost_usd,
                duration_ms,
                runtime_session_id: sid.filter(|_| class != FailureClass::SessionLost),
            },
        });
        let appended = self.append(id, &evs).await;
        if !replied {
            self.hub.reset(id, turn);
        }
        appended
    }

    /// One runtime run, appending messages as they arrive. Returns the outcome, the
    /// runtime session id and whether any text reply was recorded.
    #[allow(clippy::too_many_arguments)]
    async fn run_once(
        &self,
        id: ThreadId,
        state: &ThreadState,
        prompt: String,
        session: SessionMode,
        dir: &std::path::Path,
        mcp_path: &std::path::Path,
        transcript: &std::path::Path,
    ) -> (Outcome, Option<String>, bool) {
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let req = AgentRequest {
            prompt,
            workdir: dir.to_owned(),
            transcript_path: transcript.to_owned(),
            model: self.cfg.model.clone(),
            budget_usd: Some(self.cfg.budget_usd),
            permission_mode: None,
            allowed_tools: vec!["mcp__workhub".into()],
            with_user_mcp: false,
            timeout: self.cfg.timeout,
            tools: Some(Vec::new()),
            container: None,
            env: Default::default(),
            session,
            mcp_config: Some(mcp_path.to_owned()),
            append_system_prompt: Some(prompt::system_prompt(&state.user, &today)),
            partial_messages: true,
        };
        let turn = state.running.unwrap_or_default(); // `turn` checked it
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let forward = async {
            let (mut sid, mut replied) = (None, false);
            while let Some(sig) = rx.recv().await {
                match sig {
                    Signal::Ready { runtime_session_id, .. } => sid = runtime_session_id.or(sid),
                    Signal::Message(msg) => {
                        let evs = stream::events(&msg);
                        replied |= evs.iter().any(|e| matches!(e, AssistantEvent::AssistantReplied { .. }));
                        if !evs.is_empty()
                            && let Err(e) = self.append(id, &evs).await
                        {
                            tracing::warn!(thread = %id, "assistant: cannot record a message: {e:#}");
                        }
                        // After the append (recorded or not): its partial text is over.
                        if stream::has_text(&msg) {
                            self.hub.reset(id, turn);
                        }
                    }
                    Signal::TextDelta { index, text } => self.hub.delta(id, turn, index, &text),
                    Signal::ToolCalled { .. } => {}
                }
            }
            (sid, replied)
        };
        let (o, (sid, replied)) = tokio::join!(self.runtime.run(&req, tx), forward);
        (o, sid, replied)
    }

    fn mcp_config(&self, id: ThreadId, user: &str) -> String {
        let m = &self.cfg.mcp;
        let mut args = vec!["mcp".to_owned()];
        args.extend(m.args.iter().cloned());
        args.extend(["--actor".into(), user.to_owned(), "--via".into(), format!("assistant:{id}")]);
        json!({"mcpServers": {"workhub": {"type": "stdio", "command": m.command, "args": args, "env": m.env}}}).to_string()
    }
}

/// Write a file only its owner can read (it holds credentials).
async fn write_private(path: &std::path::Path, content: &str) -> anyhow::Result<()> {
    let (path, content) = (path.to_owned(), content.to_owned());
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&path).with_context(|| format!("write {}", path.display()))?;
        f.write_all(content.as_bytes())?;
        Ok(())
    })
    .await?
}
