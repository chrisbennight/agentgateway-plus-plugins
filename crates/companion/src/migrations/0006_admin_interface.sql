-- The admin interface: versions that make admin changes conditional on what the admin saw, the
-- record of every admin change, the settings file's budgets written only once, and indexes for
-- looking up decisions by request and by caller.

-- Each budget and default budget counts its changes. An admin changes or removes one only if it
-- is still at the version they read, so the record of the change says exactly what it replaced.
ALTER TABLE budgets ADD COLUMN version bigint NOT NULL DEFAULT 1 CHECK (version >= 1);
ALTER TABLE default_budgets ADD COLUMN version bigint NOT NULL DEFAULT 1 CHECK (version >= 1);

-- One record for every change made in the admin interface, written in the same transaction as
-- the change, so no change is ever committed without its record. It belongs to the audit log:
-- it only grows, under the same rule as `audit_log` (see migration 0004).
CREATE TABLE admin_changes (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    -- A random id, so one change can be named outside this database.
    change_id uuid NOT NULL DEFAULT gen_random_uuid() UNIQUE,
    recorded_at timestamptz NOT NULL DEFAULT now(),
    -- Who made the change: `issuer#subject` of the admin's verified access token.
    admin text NOT NULL,
    -- What was done, such as `budget.create`, `budget.change`, `budget.remove`, `user.block`,
    -- `team.unblock`, `user.create`, `default_budget.create`, or `budget.import`.
    action text NOT NULL,
    -- What was changed: `budget`, `default_budget`, `user`, `team`, or `organization`, and its
    -- id.
    target_kind text NOT NULL
        CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization')),
    target_id text NOT NULL,
    -- The target as it was before the change and as it is after it; empty before a creation
    -- and after a removal.
    before jsonb,
    after jsonb,
    CHECK (before IS NOT NULL OR after IS NOT NULL)
);
CREATE INDEX admin_changes_by_target ON admin_changes (target_kind, target_id, id);
CREATE INDEX admin_changes_by_admin ON admin_changes (admin, id);
CREATE TRIGGER admin_changes_append_only
    BEFORE UPDATE OR DELETE ON admin_changes
    FOR EACH ROW EXECUTE FUNCTION audit_log_refuse_change();
CREATE TRIGGER admin_changes_no_truncate
    BEFORE TRUNCATE ON admin_changes
    FOR EACH STATEMENT EXECUTE FUNCTION audit_log_refuse_change();

-- Whether the settings file's budgets have been written. The file gives the budgets of the
-- first start only; after that the database holds them, and the admin interface changes them.
-- The first start that writes them adds the one row `settings`; later starts find it and ignore
-- the file's budgets.
CREATE TABLE budget_settings_written (
    item text PRIMARY KEY CHECK (item = 'settings'),
    written_at timestamptz NOT NULL DEFAULT now()
);
-- A database used before this migration has had the settings' budgets written at every start
-- (a used database has records or budgets); for it, that was the first start.
INSERT INTO budget_settings_written (item)
SELECT 'settings'
WHERE EXISTS (SELECT 1 FROM budgets) OR EXISTS (SELECT 1 FROM default_budgets)
   OR EXISTS (SELECT 1 FROM users) OR EXISTS (SELECT 1 FROM teams)
   OR EXISTS (SELECT 1 FROM organizations);

-- Looking up decisions by request id, and a caller's requests, newest first. Only gateway
-- checks are indexed by caller: each request has exactly one, and its id leads to the others.
CREATE INDEX audit_log_by_request ON audit_log (request_id, id);
CREATE INDEX audit_log_gateway_by_user ON audit_log (user_id, id) WHERE point = 'gateway';
CREATE INDEX audit_log_gateway_by_team ON audit_log (team_id, id) WHERE point = 'gateway';
