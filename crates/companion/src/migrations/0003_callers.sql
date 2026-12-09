-- The users, teams, and organizations the service has seen, and the budgets each new one
-- receives.
--
-- A record is created the first time a signed-in caller names it (see `callers.rs`); creating
-- records never changes or removes an existing one. Which team and organization a user's
-- spending counts toward comes from their token on every request, and is recorded with each
-- decision in the audit log, so these tables hold no membership.

-- Users, as `issuer#subject`. A blocked user's requests are refused.
CREATE TABLE users (
    id text PRIMARY KEY,
    blocked boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- Teams, from a token's team claim or an API key's team. A blocked team's requests, including
-- those made with its API keys, are refused.
CREATE TABLE teams (
    id text PRIMARY KEY,
    blocked boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE organizations (
    id text PRIMARY KEY,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- The budgets every new user, team, or organization receives: when a record is created, each
-- default budget of its kind is copied into `budgets` for it. Changing a default later changes
-- only the budgets of records created afterwards.
CREATE TABLE default_budgets (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner_kind text NOT NULL CHECK (owner_kind IN ('user', 'team', 'org')),
    period_kind text NOT NULL CHECK (period_kind IN ('hour', 'day', 'week', 'month', 'custom')),
    -- The same rules as in `budgets`.
    period_seconds bigint CHECK (period_seconds BETWEEN 1 AND 31622400),
    period_anchor timestamptz CHECK (isfinite(period_anchor)),
    limit_nanos bigint NOT NULL CHECK (limit_nanos >= 0),
    CHECK ((period_kind = 'custom') = (period_seconds IS NOT NULL AND period_anchor IS NOT NULL))
);
