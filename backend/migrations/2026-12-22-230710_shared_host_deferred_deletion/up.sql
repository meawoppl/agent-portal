ALTER TABLE shared_host_sessions ADD COLUMN delete_record_costs boolean;

CREATE FUNCTION preserve_shared_worker_until_teardown() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.desired_running OR OLD.phase = 'stopping' THEN
        RAISE EXCEPTION 'Shared worker teardown has not been acknowledged'
            USING ERRCODE = '23514';
    END IF;
    RETURN OLD;
END;
$$;

CREATE TRIGGER preserve_shared_worker_until_teardown
    BEFORE DELETE ON shared_host_sessions
    FOR EACH ROW EXECUTE FUNCTION preserve_shared_worker_until_teardown();
