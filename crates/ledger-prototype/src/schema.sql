-- The spend ledger and audit log. Meant to carry over to the companion service.
--
-- Money is counted in whole nano-dollars (billionths of a dollar) so that sums are exact.
-- Every statement is safe to run again on an existing database.

-- A dollar limit on the spending of one user, team, or organization in each period.
CREATE TABLE IF NOT EXISTS budgets (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner_kind text NOT NULL CHECK (owner_kind IN ('user', 'team', 'org')),
    owner_id text NOT NULL,
    period_kind text NOT NULL CHECK (period_kind IN ('hour', 'day', 'week', 'month', 'custom')),
    -- Only custom periods have a length and a starting point. The length is at most 366 days,
    -- the same limit the code applies.
    period_seconds bigint CHECK (period_seconds BETWEEN 1 AND 31622400),
    period_anchor timestamptz CHECK (isfinite(period_anchor)),
    limit_nanos bigint NOT NULL CHECK (limit_nanos >= 0),
    CHECK ((period_kind = 'custom') = (period_seconds IS NOT NULL AND period_anchor IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS budgets_by_owner ON budgets (owner_kind, owner_id);

-- The running total of each budget in each period. A check reads the latest row of each budget
-- that applies; a charge adds to the row of the period in which the request started.
CREATE TABLE IF NOT EXISTS budget_usage (
    budget_id bigint NOT NULL REFERENCES budgets (id) ON DELETE CASCADE,
    period_start timestamptz NOT NULL,
    spent_nanos bigint NOT NULL,
    PRIMARY KEY (budget_id, period_start)
);

-- One record for every decision of the check service, written before the decision is returned.
-- It records what the service decided; what the caller received (for example a refusal by the
-- gateway's own timeout) is in agentgateway's access log under the same request id.
CREATE TABLE IF NOT EXISTS audit_log (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    recorded_at timestamptz NOT NULL,
    request_id text NOT NULL,
    stage text NOT NULL CHECK (stage IN ('route', 'backend')),
    user_id text,
    team_id text,
    org_id text,
    allowed boolean NOT NULL,
    reason text NOT NULL,
    -- For the overspend measurement only (empty unless MEASURE_OVERSPEND is set): the snapshot
    -- the check's budget read saw, so it can be tested exactly whether a given charge batch was
    -- visible to it.
    budgets_snapshot pg_snapshot
);
-- The route-level allow of a request says who made it and when it started, which is what a
-- charge needs. There is at most one per request id.
CREATE UNIQUE INDEX IF NOT EXISTS audit_log_route_allow ON audit_log (request_id)
    WHERE stage = 'route' AND allowed;

-- For the overspend measurement only (filled when MEASURE_OVERSPEND is set): one row for every
-- charging transaction, with its transaction id, so a check's snapshot shows whether it saw the
-- batch, and the time of its last statement before the commit. Batches charging the same budget
-- update the same running-total row, so they commit one after another in that order.
CREATE TABLE IF NOT EXISTS charge_batches (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    xid xid8 NOT NULL DEFAULT pg_current_xact_id(),
    commit_after timestamptz
);

-- One row for every request charged. The primary key makes charging idempotent: a cost report
-- delivered twice finds its row already there and charges nothing.
CREATE TABLE IF NOT EXISTS charges (
    request_id text PRIMARY KEY,
    cost_nanos bigint NOT NULL CHECK (cost_nanos >= 0),
    started_at timestamptz NOT NULL,
    -- Set only when MEASURE_OVERSPEND is set.
    batch_id bigint REFERENCES charge_batches (id)
);
