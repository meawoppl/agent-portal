CREATE TABLE shared_host_transfer_offers (
    host_id UUID PRIMARY KEY REFERENCES shared_hosts(id) ON DELETE CASCADE,
    offer_id UUID NOT NULL,
    requested_by UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    recipient_user_id UUID REFERENCES users(id) ON DELETE CASCADE,
    recipient_org_id UUID REFERENCES shared_host_organization(id) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ NOT NULL,
    CHECK (num_nonnulls(recipient_user_id, recipient_org_id) = 1)
);

ALTER TABLE shared_hosts ADD COLUMN recovery_required BOOLEAN NOT NULL DEFAULT FALSE;
