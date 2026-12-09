-- The pending row's UUID is the one-use checkpoint shown to a browser.
-- Legacy rows have no live proxy generation and cannot authorize work.
ALTER TABLE pending_permission_requests
    ADD COLUMN proxy_generation UUID,
    ADD COLUMN fresh_human_required BOOLEAN NOT NULL DEFAULT FALSE;

CREATE TABLE managed_permission_decisions (
    checkpoint_id UUID PRIMARY KEY,
    session_id UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    request_id VARCHAR(255) NOT NULL,
    proxy_generation UUID NOT NULL,
    actor_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    decision TEXT NOT NULL CHECK (decision IN ('allow', 'deny', 'cancel')),
    decided_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
