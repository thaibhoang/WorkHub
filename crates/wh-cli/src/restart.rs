//! Self-update after merges (factory `github.restart_on_merge`), for a local `wh serve`:
//! when a pull request of the factory merges, the server pulls, rebuilds and
//! restarts itself (`wh_api::system::Updater`), and the orchestrator waits for
//! that before it starts the next subtask, so new work runs on the new code.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use wh_api::system::{JobState, Updater};
use wh_core::{RecordedEvent, TaskId, task::{TaskEvent, TaskState}};
use wh_eventstore::{EventHandler, EventStore};

/// Consumer that starts a self-update on every merged PR of `factory`. It holds the
/// event (never checkpointed) until the process is replaced, so a merge that lands
/// while an update already runs is redelivered to the new process and pulled then.
pub struct RestartOnMerge {
    pub store: EventStore,
    pub updater: Arc<Updater>,
    pub factory: String,
}

impl RestartOnMerge {
    pub const NAME: &'static str = "restart-on-merge";
}

impl EventHandler for RestartOnMerge {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn handle(&mut self, ev: &RecordedEvent) -> anyhow::Result<()> {
        if ev.event_type != "PrMerged" {
            return Ok(());
        }
        let Some(task) = TaskId::from_stream_id(&ev.stream_id) else { return Ok(()) };
        let events = self.store.read_stream(&task.stream_id()).await?;
        let state = TaskState::fold(events.iter().filter_map(|e| Some((e.stream_version, e.decode::<TaskEvent>().ok()?))));
        if state.factory.as_deref() != Some(self.factory.as_str()) || state.benchmark.is_some() {
            return Ok(());
        }
        match self.updater.check().await {
            Err(e) => {
                tracing::warn!(%task, "restart on merge: cannot check for updates: {e:#}");
                return Ok(());
            }
            Ok(c) if c.commits.is_empty() => return Ok(()),
            Ok(c) if c.blocked.is_some() => {
                tracing::warn!(%task, "restart on merge: cannot update: {}", c.blocked.unwrap_or_default());
                return Ok(());
            }
            Ok(c) => tracing::info!(%task, commits = c.commits.len(), "restart on merge: updating the server"),
        }
        if let Err(e) = self.updater.start(false) {
            tracing::info!("restart on merge: {e}; waiting for it");
        }
        // The update ends by replacing this process; only a failure (or Ctrl+C) comes back.
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            if let Some(j) = self.updater.job().filter(|j| j.state == JobState::Failed) {
                tracing::warn!("restart on merge: update failed: {}", j.error.unwrap_or_default());
                return Ok(());
            }
        }
    }
}

/// The orchestrator's barrier: wait while the server is behind the remote branch and
/// an update runs (or is about to start); go on once current, or when no update
/// comes (blocked checkout, failed update, nobody started one within a few minutes).
pub struct UpdateBarrier(pub Arc<Updater>);

impl wh_orchestrator::Barrier for UpdateBarrier {
    fn wait(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            const PATIENCE: Duration = Duration::from_secs(180);
            let (start, began) = (tokio::time::Instant::now(), chrono::Utc::now());
            loop {
                match self.0.job().map(|j| (j.state, j.started_at)) {
                    Some((JobState::Running | JobState::Restarting, _)) => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        continue;
                    }
                    // An update started for this merge failed: go on with this server.
                    Some((JobState::Failed, at)) if at >= began => return,
                    _ => {}
                }
                if start.elapsed() >= PATIENCE {
                    return;
                }
                match self.0.check().await {
                    Ok(c) if c.commits.is_empty() || c.blocked.is_some() => return,
                    // Behind (the update is about to start), or the check raced another fetch.
                    _ => tokio::time::sleep(Duration::from_secs(10)).await,
                }
            }
        })
    }
}
