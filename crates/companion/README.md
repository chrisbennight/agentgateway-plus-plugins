# companion: the companion service

The service agentgateway calls before each request and before each server attempt (see
[the design](../../docs/design.md)). This first part provides the service's foundation: its
settings, its Postgres schema and migrations, health and readiness, Prometheus metrics, and a
container image.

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

## Tests

Unit tests need no database: `cargo test -p companion`. Tests against a real Postgres are in
[`crates/behaviour-tests/tests/companion/`](../behaviour-tests/tests/companion/), because they
need Docker: `cargo test -p behaviour-tests --test companion`.
