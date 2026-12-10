CREATE TABLE scheduled_input_receipts (
    id UUID PRIMARY KEY,
    run_id UUID NOT NULL REFERENCES scheduled_task_runs(id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    launcher_id UUID NOT NULL,
    session_id UUID NOT NULL,
    input_seq BIGINT NOT NULL
);

CREATE INDEX scheduled_input_receipts_run ON scheduled_input_receipts (run_id);
