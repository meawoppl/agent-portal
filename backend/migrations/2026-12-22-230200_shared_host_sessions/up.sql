CREATE TABLE shared_host_sessions (
    session_id uuid PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    host_id uuid NOT NULL,
    generation bigint NOT NULL DEFAULT 1 CHECK (generation > 0),
    desired_running boolean NOT NULL DEFAULT TRUE,
    resume boolean NOT NULL DEFAULT FALSE,
    token_id uuid REFERENCES proxy_auth_tokens(id) ON DELETE SET NULL
);
CREATE INDEX shared_host_sessions_host_active ON shared_host_sessions(host_id, desired_running);
