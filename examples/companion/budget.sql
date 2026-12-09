-- The first slice's one dollar budget: the ml-platform team (alice and bob in the example
-- Keycloak realm) may spend $1.00 a day. Money is counted in nano-dollars, so $1.00 is
-- 1,000,000,000. Run it once the companion service has created its tables, for example:
--   psql -h postgres -U companion -d companion -f examples/companion/budget.sql
-- Running it again adds nothing: the row is inserted only if the team has no daily budget yet.
-- A transaction-scoped advisory lock makes two runs at the same time take turns, so they cannot
-- both insert it. It is not a table lock: the companion service's statement that records
-- callers runs an insert into budgets at every gateway check, which a table lock would hold up.
BEGIN;
SELECT pg_advisory_xact_lock(hashtext('agw-plus example budget seed'));
INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
SELECT 'team', 'ml-platform', 'day', 1000000000
WHERE NOT EXISTS (
    SELECT 1 FROM budgets
    WHERE owner_kind = 'team' AND owner_id = 'ml-platform' AND period_kind = 'day'
);
COMMIT;
