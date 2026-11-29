-- Orchestrated tasks (TaskActivated.orchestrate): the orchestrator drives their subtasks.
ALTER TABLE tasks_view ADD COLUMN orchestrate boolean NOT NULL DEFAULT false;
