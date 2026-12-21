-- Agents: programs that sign in with the identity provider's client credentials grant and use the
-- MCP interface (or the admin API) with the permissions a platform admin grants them, and the
-- record of every MCP tool call.
--
-- Only tables and a column are added and two checks are widened, so a companion of the previous
-- release still running against this database keeps working: it reads none of the new tables and
-- writes neither the new role nor the new kind of change.

-- A role mapping may now mark a token as an agent's.
ALTER TABLE role_mappings DROP CONSTRAINT role_mappings_role_check;
ALTER TABLE role_mappings ADD CONSTRAINT role_mappings_role_check
    CHECK (role IN ('admin', 'viewer', 'agent'));

-- One row per agent identity, added the first time a token the role mappings mark as an agent's
-- is used. The agent is `issuer#subject`, as people are.
CREATE TABLE agents (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    issuer text NOT NULL,
    subject text NOT NULL,
    UNIQUE (issuer, subject),
    -- The client the token was issued to (its `azp` or `client_id` claim), to tell agents apart.
    display_name text NOT NULL,
    -- The permission sets granted, by name, such as `read` and `propose_prices`. New agents get
    -- the default sets. Names are not checked here: the service ignores names it does not know,
    -- and refuses agents the actions reserved for people whatever this column holds.
    permission_sets text[] NOT NULL,
    first_seen_at timestamptz NOT NULL DEFAULT now(),
    last_seen_at timestamptz NOT NULL DEFAULT now(),
    -- Counts changes to the permission sets; a change must give the version it read.
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1)
);

-- One record for every MCP tool call, written before the call is answered. Part of the audit
-- log: it only grows, under the same rule as `audit_log` (see migration 0004), so records younger
-- than six months cannot be changed or removed.
CREATE TABLE agent_calls (
    -- A random id, also written in `admin_changes.mcp_call` of every change the call made.
    call_id text PRIMARY KEY,
    recorded_at timestamptz NOT NULL DEFAULT now(),
    -- `issuer#subject` of whoever called, and what kind of actor they are.
    actor text NOT NULL,
    actor_kind text NOT NULL CHECK (actor_kind IN ('person', 'agent')),
    tool text NOT NULL,
    arguments jsonb NOT NULL,
    -- The HTTP status the tool's admin API operation answered, and, for a refusal or failure,
    -- the error type it gave (such as `forbidden` or `conflict`).
    status smallint NOT NULL,
    error_type text
);
CREATE INDEX agent_calls_by_actor ON agent_calls (actor, recorded_at);
CREATE TRIGGER agent_calls_append_only
    BEFORE UPDATE OR DELETE ON agent_calls
    FOR EACH ROW EXECUTE FUNCTION audit_log_refuse_change();
CREATE TRIGGER agent_calls_no_truncate
    BEFORE TRUNCATE ON agent_calls
    FOR EACH STATEMENT EXECUTE FUNCTION audit_log_refuse_change();

-- The MCP tool call that made a change, if one did.
ALTER TABLE admin_changes ADD COLUMN mcp_call text;

-- Admin changes may now record changes to agents' permission sets.
ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_target_kind_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_target_kind_check
    CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization', 'mcp_tool',
                           'unpriced_model', 'role_mapping', 'model', 'model_group',
                           'provider_route', 'price_version', 'agent'));
