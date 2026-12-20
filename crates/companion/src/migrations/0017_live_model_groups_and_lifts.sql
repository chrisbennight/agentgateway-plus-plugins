-- Model groups held in the database, changed through the admin interface while the service runs,
-- and the record of each lifted refusal of a model without a price.
--
-- Every change here only adds: a companion of the previous release, still running against this
-- database during an upgrade, reads none of these tables and keeps working. Columns the service no
-- longer writes (`charges.price_version`, `audit_log.price_version`, `unpriced_models.price_version`)
-- are left in place; a later migration can drop them once no older release runs.

-- Each server group. Its version counts its changes, so an admin changes or removes it only if it
-- is still as they read it.
CREATE TABLE model_groups (
    name text PRIMARY KEY,
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1)
);

-- The model each group serves. The key on `model` keeps a model in at most one group.
CREATE TABLE model_group_models (
    model text PRIMARY KEY,
    group_name text NOT NULL REFERENCES model_groups (name) ON DELETE CASCADE
);
CREATE INDEX model_group_models_by_group ON model_group_models (group_name);

-- Whether the settings file's `model_groups` have been written. As for budgets, the file gives the
-- groups of the first start only; after that the database holds them.
CREATE TABLE model_group_settings_written (
    item text PRIMARY KEY CHECK (item = 'settings'),
    written_at timestamptz NOT NULL DEFAULT now()
);

-- The last time an admin lifted the refusal of each model, and the newest audit log record at that
-- moment. A cost report can refuse the model again only for a request whose gateway check was
-- recorded after that record: a report still queued from before the lift belongs to an earlier
-- request, which agentgateway answered before the model had a price.
CREATE TABLE unpriced_model_lifts (
    model text PRIMARY KEY,
    lifted_at timestamptz NOT NULL DEFAULT now(),
    last_audit_id bigint NOT NULL
);

-- Admin changes may now name model groups and lifted refusals. The check is added unvalidated and
-- then validated, which reads the table without blocking writes to it.
ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_target_kind_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_target_kind_check
    CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization', 'mcp_tool',
                           'model_group', 'unpriced_model')) NOT VALID;
ALTER TABLE admin_changes VALIDATE CONSTRAINT admin_changes_target_kind_check;

-- The service no longer has a price per request of its own, so a refusal for lacking one means
-- nothing now. Refusals found from reports (`tokens`, `images`) stay.
DELETE FROM unpriced_models WHERE price_kind = 'per_request';
