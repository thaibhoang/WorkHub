-- Question/answer turns (read model, derived from task events): one row per `AgentAsked`.
CREATE TABLE question_turns (
    task_id         UUID        NOT NULL,
    asked_seq       BIGINT      NOT NULL,
    stage           TEXT        NOT NULL,
    session_id      UUID        NOT NULL,
    factory_version TEXT,
    asked_at        TIMESTAMPTZ NOT NULL,
    answered_seq    BIGINT,
    answered_at     TIMESTAMPTZ,
    answered_by     TEXT,
    PRIMARY KEY (task_id, asked_seq)
);

-- Time within [from_at, to_at] that the task spent waiting for answers it later got.
CREATE FUNCTION wh_answer_wait(task UUID, from_at TIMESTAMPTZ, to_at TIMESTAMPTZ) RETURNS INTERVAL
LANGUAGE sql STABLE AS $$
    SELECT COALESCE(sum(LEAST(answered_at, to_at) - GREATEST(asked_at, from_at)), INTERVAL '0')
    FROM question_turns
    WHERE task_id = task AND answered_at IS NOT NULL AND asked_at < to_at AND answered_at > from_at
$$;
