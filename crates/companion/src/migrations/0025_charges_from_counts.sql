-- Charging from usage counts: every charge is computed by the companion from the request's usage
-- counts and the price version in effect when the gateway check allowed the request. A charge
-- records its provider route, its price version, the model that served it and its split counts;
-- each priced part is an item with its quantity, rate and exact amount; and each part that has no
-- route, price or rate is an unpriced-usage event, never charged later.
--
-- Only columns and tables are added, so a companion of the previous release still running against
-- this database keeps working.

-- The service tier the request asked for, read by the gateway check from the request body. A
-- price's service tier condition matches the tier the report gives, or else this one.
ALTER TABLE audit_log ADD COLUMN service_tier text;

-- What each charge was computed from. Empty for charges made before this release. The route is
-- not a reference, so a route without prices can still be removed; its id is kept for history.
ALTER TABLE charges
    ADD COLUMN route_id bigint,
    ADD COLUMN price_version_id bigint REFERENCES price_versions (id),
    ADD COLUMN served_model text,
    -- The usage split into parts that do not overlap, each with its quantity, and the request's
    -- values that rate conditions match: `{"parts": {"input_text": "693", ...},
    -- "input_tokens": 1000, "service_tier": "priority"}`.
    ADD COLUMN counts jsonb;

-- Each priced part of a charge: its quantity, the rate and condition it was priced at, and the
-- exact amount in US dollars. The charge's cost is the sum of its items, rounded once to whole
-- nano-dollars.
CREATE TABLE charge_items (
    request_id text NOT NULL REFERENCES charges (request_id),
    part text NOT NULL REFERENCES rate_kinds (name),
    quantity numeric NOT NULL CHECK (quantity > 0),
    rate numeric NOT NULL CHECK (rate >= 0),
    condition jsonb NOT NULL,
    amount numeric NOT NULL CHECK (amount >= 0),
    PRIMARY KEY (request_id, part)
);

-- Usage that could not be priced: no provider route for the model and server label, no price
-- version in effect when the request was allowed, no rate for the part, or counts that
-- contradict each other. Written with the charge, once per request and usage kind, and never
-- charged later.
CREATE TABLE unpriced_usage (
    request_id text NOT NULL REFERENCES charges (request_id),
    recorded_at timestamptz NOT NULL DEFAULT now(),
    model text,
    server_label text,
    route_id bigint,
    usage_kind text NOT NULL REFERENCES rate_kinds (name),
    quantity numeric NOT NULL CHECK (quantity > 0),
    reason text NOT NULL
        CHECK (reason IN ('no_route', 'no_price', 'no_rate', 'inconsistent_counts')),
    PRIMARY KEY (request_id, usage_kind)
);
CREATE INDEX unpriced_usage_by_time ON unpriced_usage (recorded_at);
