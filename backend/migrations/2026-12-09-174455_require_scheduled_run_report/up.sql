ALTER TABLE scheduled_task_runs
    ADD COLUMN report_required boolean NOT NULL DEFAULT false,
    ADD COLUMN reported_success boolean;
