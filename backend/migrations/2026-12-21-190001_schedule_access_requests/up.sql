CREATE TABLE schedule_access_requests (
    id UUID PRIMARY KEY,
    session_id UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    can_edit BOOLEAN NOT NULL,
    expires_at TIMESTAMP NOT NULL,
    approved BOOLEAN
);
CREATE INDEX schedule_access_requests_session ON schedule_access_requests(session_id);
