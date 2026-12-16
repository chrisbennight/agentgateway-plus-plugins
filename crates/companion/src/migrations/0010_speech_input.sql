ALTER TABLE audit_log ADD COLUMN input_characters bigint CHECK (input_characters > 0);
