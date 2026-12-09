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
    -- When the check read the budgets, on Postgres's clock: the read's snapshot was taken no
    -- earlier than the first time and no later than the second. Together with the charge batch
    -- times below, this tells whether a check could have seen a given charge.
    budgets_read_from timestamptz,
    budgets_read_until timestamptz
);
-- The route-level allow of a request says who made it and when it started, which is what a
-- charge needs. There is at most one per request id.
CREATE UNIQUE INDEX IF NOT EXISTS audit_log_route_allow ON audit_log (request_id)
    WHERE stage = 'route' AND allowed;

-- For the overspend measurement only (the service fills it when RECORD_CHARGE_TIMES is set):
-- one row for every charging transaction, on Postgres's clock. The transaction commits after
-- `commit_after` (written as its last statement) and before `committed_by` (written right after
-- the commit; empty if that write failed). Checks whose budget read ended before `commit_after`
-- cannot have seen the batch; checks whose read began after `committed_by` must have.
CREATE TABLE IF NOT EXISTS charge_batches (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    began_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    commit_after timestamptz,
    committed_by timestamptz
);

-- One row for every request charged. The primary key makes charging idempotent: a cost report
-- delivered twice finds its row already there and charges nothing.
CREATE TABLE IF NOT EXISTS charges (
    request_id text PRIMARY KEY,
    cost_nanos bigint NOT NULL CHECK (cost_nanos >= 0),
    started_at timestamptz NOT NULL,
    -- Set only when charge batch times are recorded.
    batch_id bigint REFERENCES charge_batches (id)
);
