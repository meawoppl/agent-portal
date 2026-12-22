ALTER TABLE proxy_auth_tokens DROP CONSTRAINT linked_token_scope;
ALTER TABLE proxy_auth_tokens ADD CONSTRAINT linked_token_scope CHECK (
    (scope IS NULL AND linked_grant_id IS NULL) OR
    (scope IS NOT NULL AND scope IN ('read','write') AND linked_grant_id IS NOT NULL AND expires_at IS NOT NULL) OR
    (scope IS NOT NULL AND scope = 'shared_worker' AND linked_grant_id IS NULL AND session_id IS NOT NULL AND expires_at IS NOT NULL)
);
