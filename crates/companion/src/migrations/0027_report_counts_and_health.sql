-- Reconciliation by usage counts, and the system health view.
--
-- Only columns and tables are added, so a companion of the previous release still running against
-- this database keeps working.

-- The token counts each charged report gave, as agentgateway reported them, before they were
-- split into parts. The reconciliation adds them up and compares them with agentgateway's own
-- token counters. Keep the checks on new writes without scanning historical rows. Empty for
-- charges made before this release and for reports without the count.
ALTER TABLE charges
    ADD COLUMN reported_input_tokens bigint,
    ADD COLUMN reported_output_tokens bigint,
    ADD COLUMN reported_cache_read_tokens bigint,
    ADD COLUMN reported_cache_write_tokens bigint,
    ADD CHECK (reported_input_tokens >= 0) NOT VALID,
    ADD CHECK (reported_output_tokens >= 0) NOT VALID,
    ADD CHECK (reported_cache_read_tokens >= 0) NOT VALID,
    ADD CHECK (reported_cache_write_tokens >= 0) NOT VALID;

-- Each running companion instance, written by the instance itself every few seconds: who it is,
-- when it started, when it was last seen, and what it knows about its own health (usage report
-- delay, reconciliation, background jobs). An instance that stops removes its row; one that
-- disappeared is removed by the others a day after it was last seen.
CREATE TABLE companion_instances (
    id text PRIMARY KEY,
    host text NOT NULL,
    version text NOT NULL,
    started_at timestamptz NOT NULL,
    seen_at timestamptz NOT NULL,
    state jsonb NOT NULL DEFAULT '{}'
);
CREATE INDEX companion_instances_by_seen ON companion_instances (seen_at);

