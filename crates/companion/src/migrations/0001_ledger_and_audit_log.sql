-- Budgets, their running totals, the audit log, and the charges made from cost reports.
--
-- Money is counted in whole nano-dollars (billionths of a dollar) so that sums are exact.

-- A dollar limit on the spending of one user, team, or organization in each period.
CREATE TABLE budgets (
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
CREATE INDEX budgets_by_owner ON budgets (owner_kind, owner_id);

-- The running total of each budget in each period. A check reads the latest row of each budget
-- that applies; a charge adds to the row of the period in which the request started.
CREATE TABLE budget_usage (
    budget_id bigint NOT NULL REFERENCES budgets (id) ON DELETE CASCADE,
    period_start timestamptz NOT NULL,
    spent_nanos bigint NOT NULL,
    PRIMARY KEY (budget_id, period_start)
);

-- One record for every decision of the check service, written before the decision is returned.
-- It records what the service decided; what the caller received (for example a refusal by the
-- gateway's own timeout) is in agentgateway's access log under the same request id.
CREATE TABLE audit_log (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    recorded_at timestamptz NOT NULL,
    -- Empty only for a server check that arrived without a request id the gateway check could
    -- have handed out; such a check is refused.
    request_id text,
    -- 'gateway': the check before a route is chosen. 'server': the check before each server
    -- attempt, made for the server named in server_label.
    point text NOT NULL CHECK (point IN ('gateway', 'server')),
    server_label text,
    -- How the caller signed in, when they did: an access token or an API key.
    caller_kind text CHECK (caller_kind IN ('token', 'api_key')),
    user_id text,
    team_id text,
    org_id text,
    model text,
    model_group text,
    allowed boolean NOT NULL,
    -- The HTTP status the service answered with: 200 for an allow.
    status smallint NOT NULL,
    reason text NOT NULL
);
-- The gateway-level allow of a request says who made it and when it started, which is what a
-- charge needs. There is at most one per request id.
CREATE UNIQUE INDEX audit_log_gateway_allow ON audit_log (request_id)
    WHERE point = 'gateway' AND allowed;

-- One row for every request charged. The primary key makes charging idempotent: a cost report
-- delivered twice finds its row already there and charges nothing.
CREATE TABLE charges (
    request_id text PRIMARY KEY,
    cost_nanos bigint NOT NULL CHECK (cost_nanos >= 0),
    started_at timestamptz NOT NULL,
    charged_at timestamptz NOT NULL DEFAULT now()
);
