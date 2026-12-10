-- Charges go to the budgets a request was checked against, and only to requests a model could
-- have answered.

-- The ids of the budgets the budget stage read for a server check: a request's cost is charged
-- to those of its last allowed server check, so a budget added after the check is not charged
-- for it. Empty when the budget stage did not run (gateway checks, and checks refused before
-- it), and for server checks recorded before this column existed, whose requests are charged to
-- no budget.
ALTER TABLE audit_log ADD COLUMN budget_ids bigint[];

-- A charge needs a server allow as well as the gateway allow: without an allowed server attempt
-- no model answered. This finds a request's latest server allow without scanning the log.
CREATE INDEX audit_log_server_allow ON audit_log (request_id, id)
    WHERE point = 'server' AND allowed;
