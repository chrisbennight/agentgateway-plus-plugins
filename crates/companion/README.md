# companion: the companion service

The service agentgateway calls before each request and before each server attempt (see
[the design](../../docs/design.md)). It provides:

- a gRPC `ext_authz` service for the gateway check and the server check, running one request
  pipeline that the outcomes plug into (see [The check pipeline](#the-check-pipeline));
- its Postgres schema and migrations, applied at startup;
- health, readiness, and Prometheus metrics over HTTP, and the HTTP routes later work fills in;
- a container image.

## Running

```sh
cargo run --release -p companion -- --config companion.toml
```

| Flag | Environment variable | Meaning |
|---|---|---|
| `--config` | `COMPANION_CONFIG` | The settings file, in TOML. Required. |
| `--check` | | Check the settings file and exit. |
| `--ready` | | Ask the running service (at the HTTP address in the settings) whether it is ready, and exit with success only if it is. The container image uses this as its health check. |
| | `COMPANION_DATABASE_PASSWORD` | The database password, if Postgres needs one. Passwords are never read from the settings file; a database URL there that contains one is refused. |

## Settings

```toml
[listen]                      # all optional; the defaults listen on 127.0.0.1 only
checks = "0.0.0.0:9000"       # ext_authz checks (gRPC)
cost_reports = "0.0.0.0:4317" # cost reports (OTLP logs over gRPC)
http = "0.0.0.0:9100"         # health, readiness, metrics, and the HTTP routes

[database]
url = "postgres://companion@postgres:5432/companion"   # no password here
pool_size = 48                # optional
audit_writers = 4             # optional; must be smaller than pool_size
startup_wait_seconds = 60     # optional: how long to wait for Postgres at startup

# Each server group and the models it serves. A model belongs to at most one group. Group names
# become the value of the x-agw-plus-model-group header, so they are printable ASCII without spaces.
[model_groups]
group-a = ["model-a", "model-b"]
group-k = ["fraud-detector"]

# Required, with no default. "allow-signed-in" lets every signed-in caller use every model in a
# group; it stands in until the Cedar policy service is connected.
[policy]
kind = "allow-signed-in"

[log]
level = "info"                # optional: error, warn, info, debug, or trace
```

Unknown settings are refused, so a misspelt setting cannot silently fall back to a default.

## The check pipeline

agentgateway calls the same service at two points, told apart by the policy's
`protocol.grpc.context`: `check: gateway` for the listener-level check before a route is chosen,
and `server: <label>` for the check before each attempt at that server. Both run the same steps,
in this order ([`src/check/pipeline.rs`](src/check/pipeline.rs)):

| Step | Interface | What runs now | Completed by |
|---|---|---|---|
| Request id | built in | The gateway check hands out a new random id in `x-agw-plus-request-id`; the server check refuses (403) a request without an id the gateway check could have handed out. | |
| Identity | `IdentityStage` | `SignInRule`: a verified access token whose type its issuer is configured to accept, or a verified API key with a team; otherwise 401. Identity values longer than 512 bytes or containing NUL refuse only their own check. | user and team records, blocking |
| Model routing | built in | The gateway check maps the model (from the body, or from the path under `/v2/`) to its group and sets `x-agw-plus-model-group`; a model in no group gets 404; a request naming no model is allowed only on `/v1/models`, `/models`, `/v2`, `/v2/health/live`, and `/v2/health/ready`, with both headers removed, and gets 400 elsewhere. The server check requires a model in a group. | |
| Policy | `PolicyStage` | `AllowSignedIn`, chosen explicitly in the settings. | the Cedar policy check |
| Budget | `BudgetStage` | `LedgerBudgets`: at the server check, every budget of the caller's user, team, and organization is read in one query; a used-up one refuses with 429, a body naming the budget and its reset time, and `retry-after`. | budget charging and limits |
| Audit | `AuditStage` | `AuditLog`: the decision is written to Postgres with group commit before it is returned. | the audit log and its reconciliation |

The first step that refuses decides, and later steps do not run; the decision is always
recorded. If any step fails (returns an error), the request is refused with 503 and a
`retry-after: 1` header; if the audit record cannot be written, even an allow is refused with
503, so nothing is allowed without a durable record. Each stage is a trait with one method, so
later work replaces one implementation without touching the others; the tests wrap the
service's own stages to break each one.

### The audit writer

Checks queue their records; writer tasks each take everything queued (up to 2,000 records) and
insert it in one statement and one commit, and tell each waiting check once its record is
durable. When Postgres refuses a batch:

- a failure of the whole batch (SQLSTATE classes other than 22 and 23: a lost connection,
  missing permission, a full disk, a server shutting down, or no free connection) refuses every
  check in the batch at once, with one statement;
- a record's data (classes 22 and 23: a value Postgres cannot store, or a broken constraint)
  splits the batch in halves, written at the same time, and splits further only the halves that
  are refused. Each half's checks are told as soon as their half is written. One bad record in a
  batch of 2,000 costs at most 23 statements and refuses only its own check; measured against a
  local Postgres, a clean batch took 18 ms and, with one bad record, good records waited 39 ms at
  the median and 45 ms at the longest
  (`audit::one_bad_record_in_a_large_batch_is_found_by_splitting`).

### Configuring agentgateway

Each check's `extAuthz` policy sends the model and the verified identity in four metadata entries
and keeps agentgateway's default failure mode, which refuses the request when the service is slow
or unreachable. The gateway check, at the listener:

```yaml
gateways:
  default:
    jwtAuth: {mode: permissive, ...}   # sign-in runs before the check
    apiKey: {mode: optional, ...}
    extAuthz:
      host: companion:9000
      policies: {http: {requestTimeout: 300ms}}
      protocol:
        grpc:
          context: {check: gateway}
          metadata:
            agw-plus: "{'model': json(request.body).model}"
            agw-plus-token: "{'claims': jwt}"
            agw-plus-token-type: >-
              {'typ': unvalidatedJwtPayload("x." +
              jwt.rawToken.unredacted().split(".")[0] + ".x").typ}
            agw-plus-key: "{'apiKey': apiKey}"
```

Each server of a group's `ai` backend has the same policy with `context: {server: <label>}` and
`agw-plus: "{'model': llm.requestModel}"` (for KServe groups,
`"{'model': request.path.split('/')[3]}"`). The tested configuration is in
[`crates/behaviour-tests/tests/companion/gateway.rs`](../behaviour-tests/tests/companion/gateway.rs)
and, with every group and path rule, in the behaviour tests' `model_groups`.

## Database migrations

Migrations are numbered SQL files in [`src/migrations/`](src/migrations/), built into the
binary. At startup the service applies, in one transaction, every migration the database has not
seen yet, and records each in `schema_migrations` with a SHA-256 checksum of its text. Running
again applies nothing. A Postgres advisory lock makes instances that start at the same time take
turns. Startup stops if an applied migration's text has changed, or if the database has a
migration this version does not know (it was migrated by a newer version).

Plain SQL files are used rather than a migration library because the service needs only a
handful of migrations, Postgres runs schema changes inside transactions, and this needs no
dependency beyond the database client the service already uses.

## HTTP endpoints

| Path | Answer |
|---|---|
| `GET /healthz` | 200 while the process runs. |
| `GET /readyz` | 200 once migrations are applied and Postgres answers within a second; 503 with the reason otherwise. |
| `GET /metrics` | Prometheus metrics. |
| `/v1/models`, `/models`, `/v2`, `/v2/health/live`, `/v2/health/ready`, `/budgets/...`, `/admin/...` | 501 until the model list, budget reading, and admin interface are built. |

## Container image

```sh
docker build -f crates/companion/Dockerfile -t companion .
crates/companion/container-test.sh companion   # starts it with Postgres and checks its health
```

The image is distroless and runs as an unprivileged user. Mount the settings file at
`/etc/companion/companion.toml` (or set `COMPANION_CONFIG`), with the listen addresses set to
`0.0.0.0` so the service is reachable from outside the container, and keep the container on a
private network: the service has no authentication of its own on these ports.

## Logs

Logs go to standard error. They carry the request id the service handed out, the check point,
the failing stage, and SQLSTATE codes with Postgres's message, but never a token, a claim, an API
key's metadata, a model name, or Postgres's error detail, which can quote a row's values.

## Tests

Unit tests need no database: `cargo test -p companion`. Tests against a real Postgres are in
[`crates/behaviour-tests/tests/companion/`](../behaviour-tests/tests/companion/), because they
need Docker: `cargo test -p behaviour-tests --test companion`.
