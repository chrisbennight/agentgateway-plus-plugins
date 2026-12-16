CREATE TABLE realtime_sessions (request_id text PRIMARY KEY, claimed_at timestamptz NOT NULL DEFAULT now());
CREATE INDEX charges_by_parent ON charges (split_part(request_id, ':', 1));
