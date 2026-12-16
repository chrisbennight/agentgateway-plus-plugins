CREATE TABLE realtime_sessions (request_id text PRIMARY KEY);
CREATE INDEX charges_by_parent ON charges (split_part(request_id, ':', 1));
