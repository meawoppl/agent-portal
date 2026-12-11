CREATE TABLE launcher_daemon_epochs (
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    launcher_id UUID NOT NULL,
    epoch UUID NOT NULL,
    PRIMARY KEY (user_id, launcher_id)
);

CREATE TABLE launcher_launch_receipts (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    launcher_id UUID NOT NULL,
    daemon_epoch UUID NOT NULL,
    request_hash BYTEA NOT NULL,
    succeeded BOOLEAN,
    session_id UUID,
    finished_at TIMESTAMPTZ
);

CREATE INDEX launcher_launch_receipts_pending
ON launcher_launch_receipts (user_id, launcher_id) WHERE finished_at IS NULL;
