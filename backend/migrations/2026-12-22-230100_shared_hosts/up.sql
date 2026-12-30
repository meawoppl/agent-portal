CREATE TABLE shared_host_organization (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    name text NOT NULL
);

-- One organization per Portal instance. Membership is explicit.
CREATE UNIQUE INDEX shared_host_organization_singleton ON shared_host_organization ((true));
INSERT INTO shared_host_organization (name) VALUES ('Portal organization');

CREATE TABLE shared_host_org_members (
    organization_id uuid NOT NULL REFERENCES shared_host_organization(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role text NOT NULL CHECK (role IN ('admin', 'member')),
    PRIMARY KEY (organization_id, user_id)
);

CREATE TABLE shared_hosts (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    name text NOT NULL,
    owner_user_id uuid REFERENCES users(id),
    organization_id uuid REFERENCES shared_host_organization(id),
    audience text NOT NULL DEFAULT 'private' CHECK (audience IN ('private', 'selected', 'organization')),
    max_sessions integer NOT NULL CHECK (max_sessions BETWEEN 1 AND 1000),
    draining boolean NOT NULL DEFAULT false,
    machine_token_hash text UNIQUE,
    enrollment_code_hash text UNIQUE,
    enrollment_expires_at timestamptz,
    last_seen_at timestamptz,
    CHECK (num_nonnulls(owner_user_id, organization_id) = 1),
    CHECK (audience <> 'organization' OR organization_id IS NOT NULL),
    CHECK ((enrollment_code_hash IS NULL) = (enrollment_expires_at IS NULL))
);

CREATE TABLE shared_host_grants (
    host_id uuid NOT NULL REFERENCES shared_hosts(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role text NOT NULL CHECK (role IN ('manager', 'member')),
    PRIMARY KEY (host_id, user_id)
);
