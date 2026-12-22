ALTER TABLE shared_hosts
    DROP CONSTRAINT shared_host_restart_generations,
    DROP COLUMN restart_ack_generation,
    DROP COLUMN restart_generation,
    DROP COLUMN observed_running,
    DROP COLUMN controller_version;

ALTER TABLE shared_host_sessions DROP CONSTRAINT shared_host_sessions_host_fkey;
