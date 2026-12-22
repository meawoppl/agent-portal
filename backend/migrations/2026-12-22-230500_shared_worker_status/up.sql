ALTER TABLE shared_host_sessions
  ADD COLUMN phase text NOT NULL DEFAULT 'pending' CHECK (phase IN ('pending','running','stopping','stopped','failed')),
  ADD COLUMN failure_reason text;
