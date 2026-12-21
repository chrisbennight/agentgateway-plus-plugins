-- Spending roll-ups and the roles scoped to teams.
--
-- Every charge records whom it counts toward and is queued for the roll-up job, which adds it to
-- the hour, day, week and month totals of the period in which its request started. Reports read
-- the totals, never the detail, so they stay fast with years of data; the detail of each request
-- is kept for a shorter time, so a figure inside that window can be opened to its requests.
--
-- Role mappings may now grant the team lead, finance viewer and developer roles; a team lead's
-- mapping names the teams it may read, or the claim that holds them.
--
-- The triggers cover both writers during a rolling upgrade.

-- Whom each charge counts toward and what it asked for, copied from its gateway allow when it is
-- charged, so the roll-up job and the list of requests behind a figure read one table. Empty for
-- charges made before this release.
ALTER TABLE charges
    ADD COLUMN user_id text,
    ADD COLUMN team_id text,
    ADD COLUMN org_id text,
    ADD COLUMN model text,
    ADD COLUMN model_group text;
-- The requests behind a figure, newest first, and the detail past its retention.
CREATE INDEX charges_by_start ON charges (started_at);
CREATE INDEX charges_by_team ON charges (team_id, started_at);
CREATE INDEX charges_by_user ON charges (user_id, started_at);

-- The charges not yet added to the roll-ups. A charge adds its row in its own transaction; the
-- roll-up job adds a batch to the totals and removes it from here in one transaction. A charge
-- still queued is never removed by retention.
CREATE TABLE rollup_queue (
    request_id text PRIMARY KEY REFERENCES charges (request_id),
    queued_at timestamptz NOT NULL DEFAULT now()
);

-- Keep only the id of the gateway decision after request detail expires. The same
-- decision can never fund two charges, even if an exporter retries after cleanup.
-- Removing that decision also removes the marker and makes charging impossible.
CREATE TABLE charged_allows (
    allow_id bigint PRIMARY KEY REFERENCES audit_log (id) ON DELETE CASCADE
);

CREATE FUNCTION claim_charge() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    decision_id bigint;
BEGIN
    SELECT id, user_id, team_id, org_id, model, model_group
      INTO decision_id, NEW.user_id, NEW.team_id, NEW.org_id, NEW.model, NEW.model_group
      FROM audit_log
     WHERE request_id = NEW.request_id AND point = 'gateway' AND allowed;
    IF FOUND THEN
        INSERT INTO charged_allows VALUES (decision_id) ON CONFLICT DO NOTHING;
        IF NOT FOUND THEN
            RETURN NULL;
        END IF;
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER claim_charge BEFORE INSERT ON charges
    FOR EACH ROW EXECUTE FUNCTION claim_charge();

CREATE FUNCTION queue_charges() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO rollup_queue (request_id) SELECT request_id FROM inserted_charges;
    RETURN NULL;
END
$$;
CREATE TRIGGER queue_charges AFTER INSERT ON charges
    REFERENCING NEW TABLE AS inserted_charges FOR EACH STATEMENT EXECUTE FUNCTION queue_charges();

-- Totals per period (`hour`, `day`, `week` starting Monday, calendar `month`, in the budgets'
-- time zone) and per combination of user, team, organization, model, provider route and model
-- group, any of which may be empty. Each level is filled from the charges themselves, never from
-- another level, and holds only sums and counts, so every total is exact: the cost in whole
-- nano-dollars, the number of requests, and per usage kind the quantity priced and the quantity
-- left unpriced (JSON objects of exact decimal numbers, such as `{"input_text": 1200}`).
CREATE TABLE spend_rollups (
    level text NOT NULL CHECK (level IN ('hour', 'day', 'week', 'month')),
    period_start timestamptz NOT NULL,
    user_id text,
    team_id text,
    org_id text,
    model text,
    route_id bigint,
    model_group text,
    cost_nanos bigint NOT NULL CHECK (cost_nanos >= 0),
    requests bigint NOT NULL CHECK (requests >= 0),
    priced jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(priced) = 'object'),
    unpriced jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(unpriced) = 'object'),
    -- The key also holds each row's cost and count, so a report without usage quantities reads
    -- only this index, not the wider rows (an index-only scan).
    CONSTRAINT spend_rollups_key UNIQUE NULLS NOT DISTINCT
        (level, period_start, team_id, user_id, org_id, model, route_id, model_group)
        INCLUDE (cost_nanos, requests)
);
-- Reports of one team or one user over time.
CREATE INDEX spend_rollups_by_team ON spend_rollups (level, team_id, period_start);
CREATE INDEX spend_rollups_by_user ON spend_rollups (level, user_id, period_start);

-- The sum of two objects of quantities by usage kind: each kind's quantities added exactly.
CREATE FUNCTION spend_quantities_add(a jsonb, b jsonb) RETURNS jsonb
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN (
        SELECT coalesce(jsonb_object_agg(kind, total), '{}'::jsonb)
        FROM (
            SELECT kind, sum(quantity::numeric) AS total
            FROM (
                SELECT * FROM jsonb_each_text(coalesce(a, '{}'::jsonb))
                UNION ALL
                SELECT * FROM jsonb_each_text(coalesce(b, '{}'::jsonb))
            ) AS each_kind (kind, quantity)
            GROUP BY kind
        ) AS totals
    );

-- The sum of many objects of quantities, for reports that add up several roll-up rows.
CREATE AGGREGATE spend_quantities_sum(jsonb) (
    SFUNC = spend_quantities_add,
    STYPE = jsonb,
    INITCOND = '{}',
    PARALLEL = SAFE
);

-- A role mapping may now grant the roles scoped to teams or to the person. A team lead's mapping
-- names its teams, or the claim whose values are the teams; no other role's mapping has either.
ALTER TABLE role_mappings DROP CONSTRAINT role_mappings_role_check;
ALTER TABLE role_mappings ADD CONSTRAINT role_mappings_role_check
    CHECK (role IN ('admin', 'viewer', 'agent', 'team_lead', 'finance_viewer', 'developer'));
ALTER TABLE role_mappings
    ADD COLUMN teams text[] CHECK (cardinality(teams) >= 1),
    ADD COLUMN team_claim text CHECK (team_claim <> '' AND length(team_claim) <= 512),
    ADD CONSTRAINT role_mappings_team_scope
        CHECK ((role = 'team_lead') = ((teams IS NULL) <> (team_claim IS NULL)));
