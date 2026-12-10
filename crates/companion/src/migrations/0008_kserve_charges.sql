-- KServe inference charges: where each charge's cost comes from, and which kind of price a model
-- refused for having no price lacks.

-- `cost_report`: the cost agentgateway reported for the request, which its cost metric also
-- counts. `price_list`: a price per request from our price list, charged by the companion service
-- for a KServe inference call, which agentgateway reports without a cost and leaves out of its
-- cost metric. The comparison of the ledger with that metric adds up `cost_report` charges only.
-- Every charge made before this column existed came from a cost report.
ALTER TABLE charges
    ADD COLUMN price_source text NOT NULL DEFAULT 'cost_report'
        CHECK (price_source IN ('cost_report', 'price_list'));

-- The kind of price a model was found to lack: `tokens` (agentgateway reported token counts but
-- no cost) or `per_request` (a KServe inference call succeeded and the price list has no price
-- per request for the model). A model is refused only for requests that need the price it lacks,
-- and its refusal is lifted only when the price list prices it that way. Every row made before
-- this column existed came from a report without a token price.
ALTER TABLE unpriced_models
    ADD COLUMN price_kind text NOT NULL DEFAULT 'tokens'
        CHECK (price_kind IN ('tokens', 'per_request'));
ALTER TABLE unpriced_models
    DROP CONSTRAINT unpriced_models_pkey,
    ADD PRIMARY KEY (model, price_kind);
