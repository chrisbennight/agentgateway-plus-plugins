-- Foundations shared by every kind of admin change: who made each change and through which
-- interface, keys that make a change safe to repeat, and the revision numbers that tell each
-- instance which data held in its memory to read again.
--
-- Only tables and columns are added, so a companion of the previous release still running
-- against this database keeps working: the new columns have defaults it fills without naming
-- them.

-- What kind of actor made each change, and through which interface. Every change recorded before
-- this migration was made by a person through the admin API.
ALTER TABLE admin_changes
    ADD COLUMN actor_kind text NOT NULL DEFAULT 'person'
        CHECK (actor_kind IN ('person', 'agent', 'source', 'settings')),
    ADD COLUMN interface text NOT NULL DEFAULT 'api'
        CHECK (interface IN ('dashboard', 'api', 'mcp', 'source_job', 'settings')),
    -- The key the change was requested with, if any (see `idempotency_keys`).
    ADD COLUMN idempotency_key text;

-- The answer to each change requested with an `Idempotency-Key`, written in the change's own
-- transaction, so a repeated request gets the stored answer instead of applying again. The
-- fingerprint is a SHA-256 digest of the request's method, path and body: the same key with a
-- different request is refused. Rows are kept for 24 hours.
CREATE TABLE idempotency_keys (
    -- `issuer#subject` of whoever sent the request; keys are scoped to them.
    actor text NOT NULL,
    key text NOT NULL,
    PRIMARY KEY (actor, key),
    fingerprint text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    -- Both are filled before the change's transaction commits.
    status smallint,
    answer jsonb
);

-- One row per area of data each instance holds in memory, with a number raised in every
-- transaction that changes the area. Each instance reads this small table twice a second and
-- reads an area again when its number has moved. A row is added the first time its area changes.
CREATE TABLE data_revisions (
    area text PRIMARY KEY,
    revision bigint NOT NULL CHECK (revision >= 1)
);
