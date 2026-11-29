use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    event::DomainEvent,
    ids::{OrchestratorId, TaskId},
    session::TokenUsage,
};

/// Events on an `orchestrator-<id>` stream: one decision round of the orchestrator
/// of an orchestrated task (`TaskActivated.orchestrate`). A round is triggered by an
/// event (the parent started or resumed, a subtask merged, finished, blocked or was
/// cancelled) and claimed with `OrchestratorStarted` appended with
/// `ExpectedVersion::NoStream` on an id derived from (task, trigger `global_seq`),
/// so a redelivered trigger never pays for a second round. What the round did lands
/// on the subtasks' streams (created, started, resumed, cancelled) and on the parent
/// (`OrchestratorStepped`, then `TaskCompleted` / `TaskBlocked` when it ends).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum OrchestratorEvent {
    OrchestratorStarted {
        task_id: TaskId,
        /// Type and stream of the event that triggered the round.
        trigger: String,
        trigger_seq: i64,
        model: Option<String>,
    },
    /// The decision was applied.
    OrchestratorDecided {
        summary: String,
        /// `continue`, `done` or `blocked`.
        outcome: String,
        cost_usd: f64,
        usage: TokenUsage,
        duration_ms: u64,
        transcript: Option<String>,
    },
    /// No decision (runtime failure or unusable answer); the parent is blocked for a human.
    OrchestratorFailed {
        message: String,
        cost_usd: f64,
        duration_ms: u64,
        transcript: Option<String>,
    },
}

impl DomainEvent for OrchestratorEvent {
    fn event_type(&self) -> &'static str {
        match self {
            Self::OrchestratorStarted { .. } => "OrchestratorStarted",
            Self::OrchestratorDecided { .. } => "OrchestratorDecided",
            Self::OrchestratorFailed { .. } => "OrchestratorFailed",
        }
    }
}

impl OrchestratorId {
    /// Stable id for the round of `task`'s orchestrator triggered by the event at `seq`.
    pub fn for_trigger(task: TaskId, seq: i64) -> Self {
        Self(Uuid::new_v5(&task.0, format!("orchestrator:{seq}").as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_ids_and_tags() {
        let t = TaskId::new();
        assert_eq!(OrchestratorId::for_trigger(t, 3), OrchestratorId::for_trigger(t, 3));
        assert_ne!(OrchestratorId::for_trigger(t, 3), OrchestratorId::for_trigger(t, 4));
        let e = OrchestratorEvent::OrchestratorFailed { message: "x".into(), cost_usd: 0.0, duration_ms: 1, transcript: None };
        assert_eq!(serde_json::to_value(&e).unwrap()["type"], e.event_type());
    }
}
