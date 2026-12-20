-- Admin changes may now record lifted refusals of models without a price. Replacing the check
-- locks `admin_changes` until the migration commits, while it reads the table once; only admin
-- changes wait for it, never a model request's checks. A companion of the previous release still
-- running against this database writes none of the new kind, so it keeps working.
ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_target_kind_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_target_kind_check
    CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization', 'mcp_tool',
                           'unpriced_model'));

-- The service no longer has a price per request of its own, so a refusal for lacking one means
-- nothing now, and refusals are keyed by model alone. The `price_version` columns are no longer
-- written or read; a later migration can drop them once no older release runs.
DELETE FROM unpriced_models WHERE price_kind = 'per_request';
