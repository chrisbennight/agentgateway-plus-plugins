-- Prices: the version of the price list each charge was made under, the models found to have no
-- price, and an index for comparing the ledger with agentgateway's cost metric.

-- The version of the price list (`sha256:<digest of the file>`) recorded with the request's last
-- allowed server check, the check whose attempt was charged. Empty for charges made before this
-- column existed, and when the settings name no price list.
ALTER TABLE charges ADD COLUMN price_version text;

-- Charges by when their request started (its gateway allow): the reconciliation adds up the
-- charges for requests that started within the time it compares, without reading the whole
-- table.
CREATE INDEX charges_by_start ON charges (started_at);

-- Models refused because a cost report showed agentgateway has no price for them: agentgateway
-- then reports token counts but no cost, so nothing could be charged. Every instance reads this
-- table and refuses these models. A model is lifted from it when the service starts with a price
-- list that prices the model; an administrator may also delete its row (every instance then
-- stops refusing it once restarted).
CREATE TABLE unpriced_models (
    model text PRIMARY KEY,
    -- When the first report without a cost arrived, the request it was for, and the version of
    -- the price list in force on the instance that received it.
    found_at timestamptz NOT NULL DEFAULT now(),
    request_id text NOT NULL,
    price_version text
);
