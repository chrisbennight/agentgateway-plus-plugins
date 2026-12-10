-- KServe inference charges: where each charge's cost comes from.

-- `cost_report`: the cost agentgateway reported for the request, which its cost metric also
-- counts. `price_list`: a price per request from our price list, charged by the companion service
-- for a KServe inference call, which agentgateway reports without a cost and leaves out of its
-- cost metric. The comparison of the ledger with that metric adds up `cost_report` charges only.
-- Every charge made before this column existed came from a cost report.
ALTER TABLE charges
    ADD COLUMN price_source text NOT NULL DEFAULT 'cost_report'
        CHECK (price_source IN ('cost_report', 'price_list'));
