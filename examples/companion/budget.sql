-- The first slice's one dollar budget: the ml-platform team (alice and bob in the example
-- Keycloak realm) may spend $1.00 a day. Money is counted in nano-dollars, so $1.00 is
-- 1,000,000,000. Run it once after the companion service has created its tables, for example:
--   psql -h postgres -U companion -d companion -f examples/companion/budget.sql
INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
VALUES ('team', 'ml-platform', 'day', 1000000000);
