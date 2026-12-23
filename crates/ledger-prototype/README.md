# Ledger prototype

**This is the prototype of an early experiment, not the service that ships**, which is
[`crates/companion`](../companion/README.md). It checked, before the
companion service was built, that the budget design in [the design](../../docs/design.md#budgets)
works in Postgres, and how fast. The companion's benchmark still uses its load generator. The setup, how to rerun it, the results, and the verdict
are in [docs/ledger-prototype.md](../../docs/ledger-prototype.md).

## What it does

- **Checks** (`src/authz.rs`): an Envoy external authorization (`ext_authz`) gRPC service that
  agentgateway calls before choosing a backend (route check) and before each server attempt
  (backend check). Each check reads the caller's identity from the check's metadata, reads every
  budget of the user, their team, and their organization in one query, writes an audit record,
  waits until it is durable, and only then answers. The route check also hands out the request id
  `x-agw-plus-request-id`. A used-up budget gets a 429 naming the budget, its period, and its reset
  time; any error gets a 503 refusal. The service has no deadline of its own: if it is slow, the
  gateway's own timeout (300 ms here) refuses the request. The audit record is the service's
  decision; what the caller received is in the gateway's access log under the same request id.
  The service answers `GET /ready` on port 9100 once its schema is applied.
- **Audit log with group commit** (`src/audit.rs`): records are queued, and a few writer tasks
  each insert everything queued so far in one statement, so many checks share one commit while
  each still waits for its own record.
- **Charging** (`src/charging.rs`): an OpenTelemetry (OTLP) log receiver for agentgateway's access
  log records. It reads the cost (`agw.ai.usage.cost.total`) and the request id
  (`agw_plus.request_id`), and charges a whole export in one transaction before answering, so a
  sender with a retry queue resends anything not charged.
- **Ledger** (`src/schema.sql`, `src/store.rs`): one row per budget and period start with a running
  total, and a `charges` table whose primary key is the request id, so a report delivered twice is
  charged once.
- **Measurement tool** (`src/bin/ledger-bench.rs`) and setup (`bench/`): a fake model server, a
  load generator, and the checks run after each measurement.

## What carries over to the companion service

Meant to be kept, and written to the project's normal standards:

- `src/period.rs`: budget period arithmetic (hour, day, week starting Monday, month, custom) in
  UTC, with unit tests. Time zones other than UTC are not handled yet.
- `src/money.rs`: costs as whole nano-dollars, parsed exactly from agentgateway's text.
- `src/schema.sql` and `src/store.rs`: the schema, the one-query budget read, and the idempotent
  batch charge (insert-if-absent into `charges`, then add to running totals in key order).
- `src/audit.rs`: the group-commit approach for audit records.
- `src/charging.rs`: the record parser and the retry rule (answer only after the commit, and
  `UNAVAILABLE` on failure so the collector sends the export again).

Throwaway: `src/authz.rs` (no Cedar, no users or API keys), `src/charging.rs`'s alerting (it only
counts unknown, refused, and unpriced reports), `src/stats.rs`, `src/server.rs`, everything under
`src/bin/`, and `bench/`.

The prototype uses `tokio-postgres` with the `deadpool-postgres` pool rather than `sqlx`: it needs
only a handful of hand-written statements, sends arrays as parameters for batch inserts, and pulls
in far fewer crates.

## Running it

Docker must be running. From the repository root:

```sh
crates/ledger-prototype/bench/run.sh all
```

See [docs/ledger-prototype.md](../../docs/ledger-prototype.md) for each measurement and what it
reports. Unit tests run with the rest of the workspace (`cargo test -p ledger-prototype`) and need
no database.
