ALTER TABLE shared_host_sessions
    ADD CONSTRAINT shared_host_sessions_host_fk
    FOREIGN KEY (host_id) REFERENCES shared_hosts(id) ON DELETE RESTRICT;
