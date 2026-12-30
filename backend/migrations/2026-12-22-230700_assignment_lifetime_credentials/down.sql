-- On downgrade, fence workers issued without an expiry before restoring the old check.
UPDATE proxy_auth_tokens
SET expires_at = CURRENT_TIMESTAMP AT TIME ZONE 'UTC', revoked = TRUE
WHERE scope = 'shared_worker' AND expires_at IS NULL;
ALTER TABLE proxy_auth_tokens DROP CONSTRAINT linked_token_scope;
ALTER TABLE proxy_auth_tokens ADD CONSTRAINT linked_token_scope CHECK (
    (scope IS NULL AND linked_grant_id IS NULL) OR
    (scope IS NOT NULL AND scope IN ('read','write') AND linked_grant_id IS NOT NULL AND expires_at IS NOT NULL) OR
    (scope IS NOT NULL AND scope = 'shared_worker' AND linked_grant_id IS NULL AND session_id IS NOT NULL AND expires_at IS NOT NULL)
);
