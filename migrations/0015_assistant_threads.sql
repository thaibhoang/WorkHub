-- Read model: one row per assistant thread (assistant-* streams). Rebuildable.
CREATE TABLE assistant_threads (
    thread_id       UUID PRIMARY KEY,
    user_name       TEXT             NOT NULL,
    title           TEXT             NOT NULL,
    -- idle | running
    status          TEXT             NOT NULL,
    archived        BOOLEAN          NOT NULL DEFAULT FALSE,
    turns           INT              NOT NULL DEFAULT 0,
    cost_usd        DOUBLE PRECISION NOT NULL DEFAULT 0,
    -- Start of the latest message (user or assistant), for the thread list.
    last_message    TEXT,
    created_at      TIMESTAMPTZ      NOT NULL,
    updated_at      TIMESTAMPTZ      NOT NULL,
    last_seq        BIGINT           NOT NULL
);

CREATE INDEX assistant_threads_user_idx ON assistant_threads (user_name, updated_at DESC);
