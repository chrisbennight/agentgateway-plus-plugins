ALTER TABLE audit_log ADD COLUMN image_rate_nanos bigint CHECK (image_rate_nanos >= 0);
ALTER TABLE audit_log ADD COLUMN image_count bigint CHECK (image_count > 0);
