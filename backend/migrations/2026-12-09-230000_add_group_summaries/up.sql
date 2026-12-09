ALTER TABLE working_groups ADD COLUMN summarizer_model TEXT;
ALTER TABLE working_group_lanes ADD COLUMN summary TEXT;
ALTER TABLE working_group_lanes ADD COLUMN summary_updated_at TIMESTAMP;
