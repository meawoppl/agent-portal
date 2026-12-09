CREATE TABLE working_groups (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    goal TEXT,
    created_at TIMESTAMP NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMP NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_working_groups_owner ON working_groups (owner_id);

CREATE TABLE working_group_lanes (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    group_id UUID NOT NULL REFERENCES working_groups(id) ON DELETE CASCADE,
    session_id UUID NOT NULL UNIQUE REFERENCES sessions(id) ON DELETE CASCADE,
    role VARCHAR(16) NOT NULL,
    position INTEGER NOT NULL,
    status_line TEXT,
    status_updated_at TIMESTAMP,
    created_at TIMESTAMP NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_working_group_lanes_group ON working_group_lanes (group_id, position);

CREATE UNIQUE INDEX idx_working_group_lanes_one_lead
    ON working_group_lanes (group_id) WHERE role = 'lead';
