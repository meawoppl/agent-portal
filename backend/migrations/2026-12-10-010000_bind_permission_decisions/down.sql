DROP TABLE managed_permission_decisions;
ALTER TABLE pending_permission_requests
    DROP COLUMN fresh_human_required,
    DROP COLUMN proxy_generation;
