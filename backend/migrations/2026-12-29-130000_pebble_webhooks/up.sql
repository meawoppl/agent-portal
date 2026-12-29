CREATE TABLE pebble_webhooks (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL UNIQUE REFERENCES users(id) ON DELETE CASCADE,
    enabled boolean NOT NULL DEFAULT false,
    target_session_id uuid REFERENCES sessions(id) ON DELETE SET NULL,
    signing_nonce uuid,
    last_test_at timestamptz,
    last_delivery_at timestamptz,
    last_error text
);

-- The target is immutable, even if it is deleted and the ring is retargeted.
-- Receipts carry no transcript or recording. The webhook's lifetime bounds
-- the deduplication namespace, including manual retries from the phone.
CREATE TABLE pebble_deliveries (
    webhook_id uuid NOT NULL REFERENCES pebble_webhooks(id) ON DELETE CASCADE,
    delivery_id text NOT NULL,
    target_session_id uuid,
    recorded_at bigint NOT NULL,
    attempt uuid,
    claimed_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    PRIMARY KEY(webhook_id, delivery_id)
);
