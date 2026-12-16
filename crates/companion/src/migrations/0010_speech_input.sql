-- Existing rows have NULL in both new columns. Enforce the checks on new rows
-- without scanning the append-only history during startup.
ALTER TABLE audit_log
    ADD COLUMN input_characters bigint,
    ADD COLUMN audio_rate_nanos bigint,
    ADD CONSTRAINT positive_input_characters CHECK (input_characters > 0) NOT VALID,
    ADD CONSTRAINT nonnegative_audio_rate CHECK (audio_rate_nanos >= 0) NOT VALID;
