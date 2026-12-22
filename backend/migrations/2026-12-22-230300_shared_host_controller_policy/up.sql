ALTER TABLE shared_host_sessions
    ADD CONSTRAINT shared_host_sessions_host_fkey FOREIGN KEY (host_id) REFERENCES shared_hosts(id);

ALTER TABLE shared_hosts
    ADD COLUMN controller_version text,
    ADD COLUMN observed_running integer CHECK (observed_running >= 0),
    ADD COLUMN restart_generation bigint NOT NULL DEFAULT 0,
    ADD COLUMN restart_ack_generation bigint NOT NULL DEFAULT 0,
    ADD CONSTRAINT shared_host_restart_generations CHECK (
        restart_ack_generation >= 0 AND restart_ack_generation <= restart_generation
    );
