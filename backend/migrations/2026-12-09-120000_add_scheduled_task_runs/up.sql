CREATE TABLE scheduled_task_runs (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    task_id UUID NOT NULL REFERENCES scheduled_tasks(id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    session_id UUID NOT NULL,
    started_at TIMESTAMP NOT NULL DEFAULT NOW(),
    ended_at TIMESTAMP,
    duration_secs BIGINT,
    exit_code INTEGER,
    outcome VARCHAR(32),
    turns INTEGER,
    last_turn_at TIMESTAMP,
    stop_reason VARCHAR(64)
);

CREATE INDEX idx_scheduled_task_runs_task_started
    ON scheduled_task_runs (task_id, started_at DESC);

CREATE UNIQUE INDEX idx_scheduled_task_runs_open_session
    ON scheduled_task_runs (task_id, session_id) WHERE ended_at IS NULL;
