CREATE SEQUENCE session_retention_generation;

CREATE TABLE session_retention_queue (
    session_id UUID PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    generation BIGINT NOT NULL DEFAULT nextval('session_retention_generation'),
    inserts BIGINT NOT NULL,
    dirty_since TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    last_attempted_at TIMESTAMPTZ
);

CREATE FUNCTION queue_session_retention() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO session_retention_queue (session_id, inserts)
    SELECT session_id, count(*) FROM inserted_messages GROUP BY session_id ORDER BY session_id
    ON CONFLICT (session_id) DO UPDATE SET
        generation = EXCLUDED.generation,
        inserts = session_retention_queue.inserts + EXCLUDED.inserts;
    RETURN NULL;
END;
$$;

CREATE TRIGGER queue_session_retention
AFTER INSERT ON messages
REFERENCING NEW TABLE AS inserted_messages
FOR EACH STATEMENT EXECUTE FUNCTION queue_session_retention();

-- Seed existing sessions once, including quiet sessions missed by the in-memory
-- queue. Leave them immediately eligible without scanning old messages.
INSERT INTO session_retention_queue (session_id, inserts, dirty_since)
SELECT id, 0, '-infinity'::timestamptz FROM sessions;
