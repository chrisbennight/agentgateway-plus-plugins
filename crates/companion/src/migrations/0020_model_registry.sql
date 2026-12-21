-- The model registry: model groups, models with their approval status, and provider routes, as
-- data the admin API changes. Every instance holds the groups and models in memory for its checks
-- and reads them again when the `registry` data revision moves.
--
-- Only tables are added and a check constraint widened, so a companion of the previous release
-- still running against this database keeps working.

-- Each model group: its name is the value of the group header one agentgateway route matches.
CREATE TABLE model_groups (
    name text PRIMARY KEY,
    description text NOT NULL DEFAULT '',
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1)
);

-- Each model, by the name callers use. A model is served only while it is approved; a pending
-- model waits for an admin's approval, and a disabled one was withdrawn by an admin.
CREATE TABLE models (
    name text PRIMARY KEY,
    group_name text NOT NULL REFERENCES model_groups (name),
    status text NOT NULL CHECK (status IN ('pending', 'approved', 'disabled')),
    -- The usage kinds the model is expected to report, such as `input_text` or `images`.
    usage_kinds text[] NOT NULL DEFAULT '{}',
    -- Who proposed it: `issuer#subject` of an admin, or `settings` for the settings file.
    proposed_by text NOT NULL,
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1)
);
CREATE INDEX models_by_group ON models (group_name);

-- Each provider route: one server label of agentgateway's configuration serving one model, with
-- the upstream provider and the model name that provider knows it by.
CREATE TABLE provider_routes (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    model text NOT NULL REFERENCES models (name),
    server_label text NOT NULL,
    upstream_provider text NOT NULL,
    upstream_model text NOT NULL,
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (model, server_label)
);

-- Whether the settings file's model groups have been imported. They are imported once, at the
-- first start of a new deployment, as models pending approval; later starts find this row and
-- leave the registry to the admin API.
CREATE TABLE registry_seeded (
    item text PRIMARY KEY CHECK (item = 'settings'),
    seeded_at timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_target_kind_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_target_kind_check
    CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization', 'mcp_tool',
                           'unpriced_model', 'role_mapping', 'model', 'model_group',
                           'provider_route'));
