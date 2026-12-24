-- API keys as identities of their own, beside people, in the `users` records that budgets,
-- charges and the audit log already name.
--
-- A key's id is `key:<name>` and never changes. A record is never removed, so a name is never
-- used again, also after its key is revoked. A person's id is `issuer#subject`, and their team
-- comes from their token on every request, so only a key's record holds a team, an organization,
-- roles and access.

-- Instances that go on running write users and agents as they check requests, and an import of
-- budgets may hold these tables for a while. So this waits for all of them without keeping any:
-- an attempt that takes too long lets go of them all, and a request waits for one attempt at
-- most. A change that holds one table while it waits for another gets its turn too.
--
-- The next migration changes `sessions` and `admin_changes` in the same transaction, so those
-- are taken here as well: waiting for a long read of the change history while holding `users`
-- would stop the requests being checked.
DO $$
BEGIN
    LOOP
        BEGIN
            SET LOCAL lock_timeout = '50ms';
            LOCK TABLE organizations, teams IN SHARE ROW EXCLUSIVE MODE;
            LOCK TABLE users, agents, sessions, admin_changes IN ACCESS EXCLUSIVE MODE;
            EXIT;
        EXCEPTION WHEN lock_not_available THEN
            PERFORM pg_sleep(0.2);
        END;
    END LOOP;
END;
$$;
SET LOCAL lock_timeout TO DEFAULT;

ALTER TABLE users
    ADD COLUMN kind text NOT NULL DEFAULT 'person' CHECK (kind IN ('person', 'key')),
    -- A key with no team stores none.
    ADD COLUMN team_id text REFERENCES teams (id),
    ADD COLUMN org_id text REFERENCES organizations (id),
    -- The role names the key carries, for access policies, as a token's claims give them.
    ADD COLUMN roles text[] NOT NULL DEFAULT '{}',
    -- What a key may reach.
    ADD COLUMN model_access boolean,
    ADD COLUMN tool_access boolean,
    -- The role a key holds in the admin interface, if any. A key with limited permissions instead
    -- has a row in `agents`.
    ADD COLUMN dashboard_role text
        CHECK (dashboard_role IN ('admin', 'viewer', 'finance_viewer', 'team_lead', 'developer')),
    ADD COLUMN expires_at timestamptz CHECK (isfinite(expires_at)),
    ADD COLUMN revoked_at timestamptz,
    -- Counts changes to a key; a change must give the version it read. Blocking has a count of
    -- its own, `block_version`.
    ADD COLUMN version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    ADD CONSTRAINT users_key_settings CHECK (
        CASE kind
            WHEN 'key' THEN id LIKE 'key:%' AND model_access IS NOT NULL
                AND tool_access IS NOT NULL
            ELSE team_id IS NULL AND org_id IS NULL AND roles = '{}' AND model_access IS NULL
                AND tool_access IS NULL AND dashboard_role IS NULL AND expires_at IS NULL
                AND revoked_at IS NULL
        END);

-- The secrets of each key, only as SHA-256 digests. A request presents a secret, and one lookup
-- of its digest finds the key. A secret is long and random, so a fast hash is enough; it is not a
-- password. Replaced secrets stay, so a request with an old one can still be told apart from an
-- unknown one.
CREATE TABLE key_secrets (
    hash bytea PRIMARY KEY CHECK (octet_length(hash) = 32),
    key_id text NOT NULL REFERENCES users (id),
    -- The last four characters of the secret, to tell secrets apart. Not secret.
    hint text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    -- When a replaced secret stops working; empty for the key's current secret.
    ends_at timestamptz CHECK (isfinite(ends_at))
);
CREATE UNIQUE INDEX key_secrets_current ON key_secrets (key_id) WHERE ends_at IS NULL;
CREATE INDEX key_secrets_by_key ON key_secrets (key_id);

-- A key's limited admin permissions are permission sets, kept with the agents' own. Such a row
-- names the key instead of an issuer and subject.
ALTER TABLE agents
    ALTER COLUMN issuer DROP NOT NULL,
    ALTER COLUMN subject DROP NOT NULL,
    ADD COLUMN key_id text UNIQUE REFERENCES users (id),
    ADD CONSTRAINT agents_one_identity CHECK (
        (key_id IS NULL AND issuer IS NOT NULL AND subject IS NOT NULL)
        OR (key_id IS NOT NULL AND issuer IS NULL AND subject IS NULL));
