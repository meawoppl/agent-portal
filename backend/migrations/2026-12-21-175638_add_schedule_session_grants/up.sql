CREATE TABLE schedule_session_grants (
    task_id uuid NOT NULL REFERENCES scheduled_tasks(id) ON DELETE CASCADE,
    session_id uuid NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    can_edit boolean NOT NULL,
    PRIMARY KEY (task_id, session_id)
);
CREATE INDEX schedule_session_grants_by_session ON schedule_session_grants(session_id);
