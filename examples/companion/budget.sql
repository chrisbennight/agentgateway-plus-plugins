-- The first slice's one dollar budget: the ml-platform team (alice and bob in the example
-- Keycloak realm) may spend $1.00 a day. Money is counted in nano-dollars, so $1.00 is
-- 1,000,000,000. Run it once the companion service has created its tables, for example:
--   psql -h postgres -U companion -d companion -f examples/companion/budget.sql
-- Running it again adds nothing: the row is inserted only if the team has no daily budget yet.
-- The table lock makes two runs at the same time take turns, so they cannot both insert it.
BEGIN;
LOCK TABLE budgets IN SHARE ROW EXCLUSIVE MODE;
INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
SELECT 'team', 'ml-platform', 'day', 1000000000
WHERE NOT EXISTS (
    SELECT 1 FROM budgets
    WHERE owner_kind = 'team' AND owner_id = 'ml-platform' AND period_kind = 'day'
);
COMMIT;
