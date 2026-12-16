ALTER TABLE audit_log ADD COLUMN input_characters bigint CHECK (input_characters > 0);
ALTER TABLE audit_log ADD COLUMN audio_rate_nanos bigint CHECK (audio_rate_nanos >= 0);
