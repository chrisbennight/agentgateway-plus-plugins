# companion: the companion service

The service agentgateway calls before each request and before each server attempt (see
[the design](../../docs/design.md)). It provides:

- a gRPC `ext_authz` service for the gateway check and the server check, running one request
  pipeline that the outcomes plug into (see [The check pipeline](#the-check-pipeline));
- a receiver for agentgateway's usage reports, which charges each request once from its usage
  counts and the companion's own prices (see [Usage reports](#usage-reports));
- its Postgres schema and migrations, applied at startup;
- the model list, showing each caller only the models the policies let them use (see
  [The model list](#the-model-list));
- health, readiness, and Prometheus metrics over HTTP;
- checks of MCP tool calls and tool lists (see [The MCP hook](#the-mcp-hook));
- an admin interface: a dashboard, an HTTP API and an MCP interface (see
  [The admin interface](#the-admin-interface));
- a container image.

## Running

```sh
# With environment variables only.
COMPANION_DATABASE_URL=postgres://companion@localhost:5432/companion \
COMPANION_ADMIN_RESOURCE=http://localhost:9200 \
  cargo run --release -p companion

# With a settings file, which variables can add to and override.
cargo run --release -p companion -- --config companion.toml
```

| Flag | Meaning |
|---|---|
| `--config` | The settings file, in TOML. Also `COMPANION_CONFIG`. Without either, the service reads `/etc/companion/companion.toml` if there is a file there, and otherwise needs none. |
| `--check` | Check the settings and exit. |
| `--ready` | Ask the running service (at `listen.http`) whether it is ready, and exit with success only if it is. The container image uses this as its health check. |
| `--create-admin-key [NAME]` | Create an [API key](#signing-in-with-an-api-key) with the admin role, print its secret once, and exit. |

### A deployment without an identity provider

It needs no settings file, only these variables:

| Variable | What to give |
|---|---|
| `COMPANION_DATABASE_URL` | The Postgres database, without a password. |
| `COMPANION_DATABASE_PASSWORD` | The database password, if Postgres needs one. |
| `COMPANION_ADMIN_RESOURCE` | The address people open the admin interface at. Keys sign in to the dashboard at an https address, or at plain http on `localhost`, `127.0.0.1` or `[::1]` (see [Signing in with an API key](#signing-in-with-an-api-key)). Without it there is no admin interface. |

The service listens on this machine only, so in a container also set
`COMPANION_LISTEN_CHECKS=0.0.0.0:9000`, `COMPANION_LISTEN_COST_REPORTS=0.0.0.0:4317`,
`COMPANION_LISTEN_HTTP=0.0.0.0:9100` and `COMPANION_ADMIN_LISTEN=0.0.0.0:9200`. Access rules are
decided by the [Cedar policy service](#the-policy-check), looked for at
`http://127.0.0.1:8180`; set `COMPANION_POLICY_URL` where it runs elsewhere. Until it answers,
model requests are refused.

It starts with no model groups. After `--create-admin-key`, the admin adds groups and models in
the [dashboard](#dashboard) or the API, and approves them.

## Settings

Settings come from environment variables and an optional settings file. **A variable wins over
the file.** At startup the service logs each setting that both give, by the variable's name, and
`--check` prints the same. A setting's variable that is empty counts as not set. A variable
starting with `COMPANION_` that is not a setting is logged, printed by `--check` and ignored, so
look there for a misspelt name. `COMPANION_POLICY_KIND=allow-signed-in` replaces the file's whole
`[policy]` section, whose other settings belong to the Cedar policy.

A setting's variable is its name in capitals, with `_` for each `.` and `COMPANION_` in front.
Lists are comma-separated. Lists whose entries have several parts, and tables with names of your
choosing, are in the file only; a deployment without an identity provider needs none of them.
Secrets come from variables only, never from the file.

A missing or wrong setting stops startup with a message naming the setting and its variable, and
never its value. A mistake the file holds by itself, such as a wrong type or an unknown setting,
is reported with the file's line and column instead.

"First start" means the value is written to the database at a deployment's first start; after
that the database holds it, admins change it there, and the setting is ignored. Every other
setting is read at every start.

| Setting | Variable | Default | First start only |
|---|---|---|---|
| `database.url` | `COMPANION_DATABASE_URL` | Required | No |
| Database password | `COMPANION_DATABASE_PASSWORD` | None | No |
| `database.pool_size` | `COMPANION_DATABASE_POOL_SIZE` | 48 | No |
| `database.audit_writers` | `COMPANION_DATABASE_AUDIT_WRITERS` | 4 | No |
| `database.startup_wait_seconds` | `COMPANION_DATABASE_STARTUP_WAIT_SECONDS` | 60 | No |
| `database.charge_pool_size` | `COMPANION_DATABASE_CHARGE_POOL_SIZE` | 4 | No |
| `listen.checks` | `COMPANION_LISTEN_CHECKS` | `127.0.0.1:9000` | No |
| `listen.cost_reports` | `COMPANION_LISTEN_COST_REPORTS` | `127.0.0.1:4317` | No |
| `listen.http` | `COMPANION_LISTEN_HTTP` | `127.0.0.1:9100` | No |
| `policy.kind` | `COMPANION_POLICY_KIND` | `cedar` | No |
| `policy.url` | `COMPANION_POLICY_URL` | `http://127.0.0.1:8180` | No |
| `policy.timeout_ms` | `COMPANION_POLICY_TIMEOUT_MS` | 150 | No |
| `policy.tool_call_timeout_ms` | `COMPANION_POLICY_TOOL_CALL_TIMEOUT_MS` | 1500 | No |
| `policy.tool_list_timeout_ms` | `COMPANION_POLICY_TOOL_LIST_TIMEOUT_MS` | 5000 | No |
| `sign_in.model_resource` | `COMPANION_SIGN_IN_MODEL_RESOURCE` | None; required with admin issuers, MCP, or an issuer's `audiences` | No |
| `sign_in.mcp_resource` | `COMPANION_SIGN_IN_MCP_RESOURCE` | None | No |
| `sign_in.claims.user` | `COMPANION_SIGN_IN_CLAIMS_USER` | `sub` | No |
| `sign_in.claims.team` | `COMPANION_SIGN_IN_CLAIMS_TEAM` | `team` | No |
| `sign_in.claims.organization` | `COMPANION_SIGN_IN_CLAIMS_ORGANIZATION` | `organization` | No |
| `sign_in.claims.roles` | `COMPANION_SIGN_IN_CLAIMS_ROLES` | `roles` | No |
| `sign_in.issuers` | File only | None | No |
| `sign_in.issuers[].issuer` | File only | Required in each entry | No |
| `sign_in.issuers[].audiences` | File only | None | No |
| `sign_in.issuers[].mcp_audiences` | File only | None | No |
| `sign_in.issuers[].mcp_required_claims` | File only | None | No |
| `sign_in.issuers[].token_types` | File only | `at+jwt`, `application/at+jwt` | No |
| `sign_in.issuers[].accept_untyped` | File only | `false` | No |
| `sign_in.admin_claims` | File only | None | Yes, the first start with an admin interface |
| `sign_in.admin_claims[].issuer` | File only | Required in each entry | Yes, the first start with an admin interface |
| `sign_in.admin_claims[].claim` | File only | Required in each entry | Yes, the first start with an admin interface |
| `sign_in.admin_claims[].value` | File only | Required in each entry | Yes, the first start with an admin interface |
| `sign_in.admin_claims[].role` | File only | Required in each entry | Yes, the first start with an admin interface |
| `sign_in.admin_claims[].teams` | File only | None; a team lead needs this or `team_claim` | Yes, the first start with an admin interface |
| `sign_in.admin_claims[].team_claim` | File only | None; a team lead needs this or `teams` | Yes, the first start with an admin interface |
| `admin.resource` | `COMPANION_ADMIN_RESOURCE` | None; without it there is no admin interface | No |
| `admin.listen` | `COMPANION_ADMIN_LISTEN` | `127.0.0.1:9200` | No |
| `admin.mcp_agents_only` | `COMPANION_ADMIN_MCP_AGENTS_ONLY` | `false` | No |
| `admin.issuers` | File only | None | No |
| `admin.issuers[].issuer` | File only | Required in each entry | No |
| `admin.issuers[].jwks_url` | File only | Required in each entry | No |
| `admin.issuers[].audiences` | File only | None beside `admin.resource` | No |
| `admin.issuers[].allow_insecure_http_for_demo` | File only | `false` | No |
| `admin.browser_sign_in.public_url` | `COMPANION_ADMIN_BROWSER_SIGN_IN_PUBLIC_URL` | The origin of `admin.resource`; required with any other `browser_sign_in` setting | No |
| `admin.browser_sign_in.issuer` | `COMPANION_ADMIN_BROWSER_SIGN_IN_ISSUER` | None: keys only | No |
| `admin.browser_sign_in.client_id` | `COMPANION_ADMIN_BROWSER_SIGN_IN_CLIENT_ID` | None | No |
| `admin.browser_sign_in.display_name` | `COMPANION_ADMIN_BROWSER_SIGN_IN_DISPLAY_NAME` | None | No |
| `admin.browser_sign_in.additional_scopes` | `COMPANION_ADMIN_BROWSER_SIGN_IN_ADDITIONAL_SCOPES` | None | No |
| Sign-in client secret | `COMPANION_SIGN_IN_CLIENT_SECRET` | Required with a sign-in issuer | No |
| `admin.browser_sign_in.idle_minutes` | `COMPANION_ADMIN_BROWSER_SIGN_IN_IDLE_MINUTES` | 30 | No |
| `admin.browser_sign_in.max_hours` | `COMPANION_ADMIN_BROWSER_SIGN_IN_MAX_HOURS` | 12 | No |
| `model_groups` | File only | None | Yes |
| `budgets.time_zone` | `COMPANION_BUDGETS_TIME_ZONE` | `UTC` | No |
| `budgets.defaults` | File only | None | Yes |
| `budgets.initial` | File only | None | Yes |
| `owner`, `period` and `limit` of each budget in either list | File only | Required in each entry | Yes |
| `id` of each budget | File only | Required in `budgets.initial`; not given in `budgets.defaults` | Yes |
| `length` and `start` of each budget | File only | None; for the `custom` period only | Yes |
| `mcp.max_tools_per_list` | `COMPANION_MCP_MAX_TOOLS_PER_LIST` | 10000 | No |
| `mcp.max_message_bytes` | `COMPANION_MCP_MAX_MESSAGE_BYTES` | 17825792 | No |
| `mcp.tool_reviews.mode` | `COMPANION_MCP_TOOL_REVIEWS_MODE` | `record` | No; a mode an admin chooses wins |
| `mcp.tool_reviews.servers` | File only | None | No; a mode an admin chooses wins |
| `live_voice.model` | `COMPANION_LIVE_VOICE_MODEL` | None: no live voice | No |
| `live_voice.endpoint` | `COMPANION_LIVE_VOICE_ENDPOINT` | None | No |
| `live_voice.max_seconds` | `COMPANION_LIVE_VOICE_MAX_SECONDS` | 3600 | No |
| `reconciliation.gateways` | `COMPANION_RECONCILIATION_GATEWAYS` | None: no reconciliation | No |
| `reconciliation.interval_seconds` | `COMPANION_RECONCILIATION_INTERVAL_SECONDS` | 15 | No |
| `reconciliation.settle_seconds` | `COMPANION_RECONCILIATION_SETTLE_SECONDS` | 60 | No |
| `reconciliation.horizon_seconds` | `COMPANION_RECONCILIATION_HORIZON_SECONDS` | 86400 | No |
| `reconciliation.tolerance_reports` | `COMPANION_RECONCILIATION_TOLERANCE_REPORTS` | 0 | No |
| `reconciliation.tolerance_tokens` | `COMPANION_RECONCILIATION_TOLERANCE_TOKENS` | 0 | No |
| `price_sources.<name>` | File only | None | No |
| `price_sources.<name>.kind` | File only | Required in each entry | No |
| `price_sources.<name>.url` | File only | `https://openrouter.ai/api/v1/models` | No |
| `price_sources.<name>.interval_seconds` | File only | 3600 | No |
| `retention.detail_days` | `COMPANION_RETENTION_DETAIL_DAYS` | 7 | No |
| `retention.daily_months` | `COMPANION_RETENTION_DAILY_MONTHS` | 14 | No |
| `retention.weekly_months` | `COMPANION_RETENTION_WEEKLY_MONTHS` | 27 | No |
| `retention.monthly_months` | `COMPANION_RETENTION_MONTHLY_MONTHS` | 38 | No |
| `log.level` | `COMPANION_LOG_LEVEL` | `info` | No |

### The settings file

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
charge_pool_size = 4          # optional: connections of their own for charging cost reports

# Optional. Each server group and the models it serves, imported once at the first start, with every
# model pending approval (see "Model groups" below). A model belongs to at most one group. Group names become the value of the x-agw-plus-model-group header,
# so they are printable ASCII without spaces. Neither group nor model names may hold control
# characters, quotes, or backslashes.
[model_groups]
group-a = ["model-a", "model-b"]
group-k = ["fraud-detector"]

# Optional. "cedar", the default, asks the Cedar policy service on every check (see
# "The policy check" below).
[policy]
kind = "cedar"
url = "http://cedar-pdp:8180"   # optional: http://host:port only; plain HTTP on a private network
timeout_ms = 150              # optional; 1 to 250, well inside the time agentgateway allows a check
tool_call_timeout_ms = 1500   # optional: for the question about one MCP tool call
tool_list_timeout_ms = 5000   # optional: for all questions about one MCP tool list together
# kind = "allow-signed-in"    # instead: every signed-in caller may use every model in a group.
#                             # Only for tests and trying things out; never a default.

[sign_in]
model_resource = "https://models.example"  # required with MCP and with admin.issuers
# mcp_resource = "https://mcp.example.test/mcp"

[sign_in.claims]              # Optional top-level names shared across issuers
user = "sub"                  # the caller is issuer#<this claim>
team = "team"                 # of several values, the first
organization = "organization"
roles = "roles"               # Only a flat list of strings grants roles

[[sign_in.admin_claims]]      # optional; none by default: claim values that grant admin rights
issuer = "https://issuer.example"
claim = "roles"
value = "gateway-admin"
role = "admin"                # or another role, see "Role mappings" below

[[sign_in.issuers]]           # optional: an issuer whose tokens have other types
issuer = "https://legacy.example"
token_types = ["JWT"]
accept_untyped = false
# audiences = ["client-id"]     # optional: more audiences for models, beside model_resource
# mcp_audiences = ["client-id"] # optional: more audiences for MCP, beside mcp_resource; may repeat one of the above
# mcp_required_claims = { scope = "tools" }   # optional: what a token must also hold for MCP; a scope is matched as a word

[budgets]                     # optional; see "Budgets" below
time_zone = "UTC"             # optional: the IANA time zone periods start in; the same on every instance

[[budgets.defaults]]          # optional: what each new user, team, or organization receives
owner = "user"                # user, team, or organization
period = "hour"               # hour, day, week, month, or custom
limit = "0.50"                # dollars, as text

[[budgets.initial]]           # optional: budgets of named owners, added once
owner = "team"
id = "ml-platform"            # issuer#subject for a user
period = "custom"
length = "6h"                 # custom only: such as "6h", "90m", or "1h 30m"
start = "2026-01-01T06:00:00" # custom only: when one period starts, local time in time_zone
limit = "2.00"

[reconciliation]              # optional: find lost or twice-recorded usage reports; see "Reconciliation" below
gateways = ["http://agentgateway:15020/metrics"]   # every agentgateway instance's metrics
interval_seconds = 15         # optional: how often to compare
settle_seconds = 60           # optional: how long a report may take; also how long a difference must last
horizon_seconds = 86400       # optional: how far back the comparison adds up; at least 2 × settle + 2 intervals
tolerance_reports = 0         # optional: reports of disagreement that raise no alert
tolerance_tokens = 0          # optional: tokens of disagreement, per token count, that raise no alert

[price_sources.openrouter]    # optional; none by default; see "Trusted price sources" below
kind = "openrouter"           # OpenRouter's model listing, for routes whose upstream provider is openrouter
url = "https://openrouter.ai/api/v1/models"  # optional: this by default
interval_seconds = 3600       # optional: how often to read it, 1 to 604800; hourly by default

[admin]                       # optional: the admin interface; left out, there is none
resource = "https://admin.example"
listen = "127.0.0.1:9200"     # optional; this machine only by default
mcp_agents_only = false       # optional: true accepts only agents' tokens at /mcp

[[admin.issuers]]             # optional: whose access tokens admins sign in with; API keys work without
issuer = "https://issuer.example"
jwks_url = "https://issuer.example/keys"   # its published signing keys; https only
# audiences = ["admin-id"]                 # optional additional admin identifiers
# allow_insecure_http_for_demo = true      # DEMO ONLY: permits an http:// jwks_url (see below)

[admin.browser_sign_in]       # optional (see "Browser sign-in" below). issuer, client_id and
                              # display_name go together: leave them out to sign in with keys only
public_url = "https://gateway-admin.example"   # the one address people open the admin interface at
issuer = "https://issuer.example"   # the identity provider; must also be in admin.issuers
client_id = "gateway-admin"   # the companion's client at the identity provider
display_name = "Example ID"   # shown on the sign-in page as "Sign in with Example ID"
# additional_scopes = ["profile"]   # optional: scopes to request beside openid
idle_minutes = 30             # optional: a session ends after this long without use
max_hours = 12                # optional: and this long after signing in, at most 720
# The client secret is read from COMPANION_SIGN_IN_CLIENT_SECRET, never from this file.

[mcp]                         # optional: limits for MCP (see "Limits for MCP" below)
max_tools_per_list = 10000    # the most tools one tool list may hold
max_message_bytes = 17825792  # the largest call or list taken from the gateway: 17 MiB

[retention]                   # optional: how long spending data is kept (see "Spending" below)
detail_days = 7               # each charged request's detail; at least 2
daily_months = 14             # daily totals
weekly_months = 27            # weekly totals
monthly_months = 38           # monthly totals

[mcp.tool_reviews]            # optional (see "Review MCP tool definitions" below)
mode = "record"               # off, record (the default) or require

[mcp.tool_reviews.servers]    # optional: MCP servers with a mode of their own
payments = "require"

# [live_voice]                # optional; see "Live voice" below

[log]
level = "info"                # optional: error, warn, info, debug, or trace
```

Unknown settings are refused, so a misspelt setting cannot silently fall back to a default. An
error names the file, the line and column, and what kind of mistake it is. It never repeats the
file's text or a configured value.

## Live voice

To enable OpenAI Realtime, configure the same model and private endpoint on each instance.

```toml
[live_voice]
model = "gpt-realtime"
endpoint = "ws://voice-backend:9010/v1/realtime"
max_seconds = 3600
```

1. Send `/v1/realtime` to the companion HTTP service as in the example gateway configuration.
   Keep the normal sign-in and gateway check. Approve the model in the registry and allow the
   `realtime` action for its group in Cedar. Set rates on the model's `realtime` server label.
2. On the same gateway, configure a separate internal listener for the private endpoint above.
   Set `bindAddress` to its IP on a network shared only with companion instances. Do not publish
   that port. Route only `/v1/realtime` on that listener to `api.openai.com:443` using the
   gateway's TLS verification, upstream host rewrite and provider authentication. Use an
   ordinary HTTP backend that passes WebSocket frames unchanged. Keep provider credentials
   in the gateway. Anyone who could reach the internal listener could bypass the checks.
3. Connect over WebSocket through the public gateway using
   `GET /v1/realtime?model=gpt-realtime` with the usual sign-in header. Use a secure connection
   outside the private network. The only query parameter is `model`. The companion makes a
   fresh upstream connection with that model. It does not forward the caller's headers.

The relay supports text WebSocket frames for audio buffer append, commit and clear,
conversation item creation, response creation and cancellation. Use one explicit response
at a time. It also reads responses initiated by the provider. Other client events, including
session reconfiguration, close the socket. Missing or unreadable completion usage closes the
session because there is no reliable count to charge.

Each `response.done` is priced at the version in effect when the session was allowed. The
response ID prevents repeat charges within the session. Unknown rates produce unpriced
usage as usual. If a mixed input has cached tokens without a full breakdown, the ledger
charges only the quantities that can be assigned to a rate with certainty. It records the
uncertain input remainder as unpriced (`input_text`, `inconsistent_counts`).
The gateway's end-of-session log cannot charge the session again. The
gateway counter comparison excludes relay responses because the gateway does not count
them individually.

The relay checks budgets, and whether the caller may still make requests, before opening the
upstream connection, before each response request, after each completion and once a second during
all sessions. A response can carry spending over the limit. Its completion is returned and the
session closes with an audit record. A session also closes when its user or team is blocked, or its
API key is revoked, blocked, expired or no longer allowed to use models. A changed budget
assignment or period requires reconnecting, and so does a key moved to another team or
organization or given other roles. A change to the policy files or to the model's group applies
from the next session.
Replacing a key's secret does not close a session opened with the earlier secret; revoke the key to
end it. The session ends after `max_seconds` even if it still has budget. A refusal includes an
error event with the reason and, if the budget was spent, when it resets.

If the database is unavailable for five seconds, the connection closes and the writer keeps
retrying the response in memory. A process failure or an outage that lasts beyond the shutdown
deadline can still lose an uncommitted response. Only completions received from the provider
can be charged. The relay allows up to five seconds for queued completion frames on closure.

## Connections

Each instance opens up to `pool_size` + 2 × `audit_writers` + `charge_pool_size` connections,
plus 4 for the admin interface, 2 for spending jobs and up to 6 for live voice. Pools open
connections only as needed. The defaults without live voice use up to 48 + 8 + 4 + 4 + 2 =
66. Add this up over every instance during rolling upgrades too, and keep the total below
Postgres's `max_connections` (100 by default, 3 of them reserved for superusers) with room
for administration and migrations. The example with `pool_size = 16` needs 34 per instance
or 40 with live voice enabled.

When all of a pool's connections are in use, a request waits up to 250 ms for one, and is then
refused with 503. Audit records wait up to 1 second, because model lists are recorded on the audit
writers' connections too and can use all of them while writes are slow.

## Stopping

On SIGTERM or Ctrl-C the service stops accepting connections on all its ports, lets the calls
in progress finish (checks waiting for their audit record, cost report exports waiting for their
charge), and then exits. If they have not finished within 20 seconds it exits with an error. A
deployment must give the container more than 20 seconds between the stop signal and killing it
(Docker's default is 10 seconds; set `stop_grace_period: 25s` in Compose, as
[`bench/compose.yaml`](bench/compose.yaml) does, or a longer termination grace period
elsewhere). A
stop that comes while startup is still waiting, for Postgres or for another instance's
migration, ends it at once: a migration waiting for the lock is cancelled inside Postgres, and
the service exits without taking any checks. Until startup is done, the check and cost report
ports refuse connections, so agentgateway and the collector send to another instance (see
[Restarting and upgrading](#restarting-and-upgrading)).

## The check pipeline

agentgateway calls the same service at two points, told apart by the policy's
`protocol.grpc.context`: `check: gateway` for the listener-level check before a route is chosen,
and `server: <label>` for the check before each attempt at that server. Both run the same steps,
in this order ([`src/check/pipeline.rs`](src/check/pipeline.rs)):

| Step | Interface | What runs |
|---|---|---|
| Request id | built in | The gateway check hands out a new random id in `x-agw-plus-request-id`; the server check refuses (403) a request without an id the gateway check could have handed out. |
| Identity | `IdentityStage` | `SignInRule`: at the gateway check, a verified access token whose type its issuer is configured to accept and whose issuer is an http or https URL with a host and no query or fragment, or a usable [API key](#api-keys), but not both; otherwise 401. A key that is blocked or may not use models gets 403. The user, team, organization, and roles of a token come from claims named in `sign_in.claims`, and those of a key from its record. A server check takes the caller the gateway check named and refuses (403) without one; it never looks a key up. A credential header that signs nobody in, or a key that could not be looked up, is counted but not recorded. (On MCP routes a check of its own names the caller: see [The MCP hook](#the-mcp-hook).) Identity values longer than 512 bytes or containing NUL refuse only their own check. `CallerRecords` then, at the gateway check only, creates the caller's records when first seen and refuses a blocked user or team with 403 (see [Users, teams, and organizations](#users-teams-and-organizations)). |
| Model routing | built in | The gateway check refuses a body marked as larger than the gateway holds (`frontendPolicies.http.maxBufferSize`) with 413 (`body_too_large`). It maps the model (from the body, or from the path under `/v2/`) to its group in the model registry and sets `x-agw-plus-model-group` and `x-agw-plus-model` (the model it routed on); a model the registry lacks, one pending approval, and a disabled one get 403 (`model_not_registered`, `model_pending_approval`, `model_disabled`) with the model recorded (see [Model groups](#model-groups)). Requests to `/v1/models`, `/models`, `/v2`, `/v2/health/live`, and `/v2/health/ready` are allowed, whatever model the body names, with the group header removed and a new request id (the model list finds the caller by it). Any other path is refused with 404 (`unsupported_path`) unless the policies have an action for it (see [The policy check](#the-policy-check)), whichever policy is configured, so APIs this deployment does not check and price (image variations, audio translations, files, MCP, and others) never reach a server group; a supported path naming no model gets 400. Protocol switches are refused except for [live voice](#live-voice). The server check requires the model the gateway check routed on (`x-agw-plus-model`); any other gets 400 (`model_mismatch`). |
| Policy | `PolicyStage` | `CedarAuthzen`: asks the Cedar policy service over AuthZEN (see [The policy check](#the-policy-check)); a deny is 403. `AllowSignedIn` only when the settings name it. |
| Budget | `BudgetStage` | `LedgerBudgets`: at the server check, every budget of the caller's user, team, and organization is read in one query, and their ids are recorded with the decision; a used-up one refuses with 429, a body naming the budget, its period, and its reset time in the configured time zone, and `retry-after` (see [Budgets](#budgets)). |
| Audit | `AuditStage` | `AuditLog`: the decision is written to Postgres with group commit before it is returned (see [The audit log](#the-audit-log)). |

The first step that refuses decides, and later steps do not run. The decision is recorded,
except for a credential that signs nobody in, as the table says. If any step fails (returns an error), the request is refused with 503 and a
`retry-after: 1` header; if the audit record cannot be written, even an allow is refused with
503, so nothing is allowed without a durable record. A check message that cannot be read at all is
also refused with 503, but only logged.

### Model groups

Which server group serves each model is the **model registry**: model groups, models, and
provider routes in the database (`model_groups`, `models`, `provider_routes`), changed through
the [admin API](#the-admin-interface). Each instance holds the models in memory
([`src/groups.rs`](src/groups.rs)) and reads them again whenever the registry's data revision
moves, so a change at any instance applies at every instance within about a second, with no
restart.

- **A model is served only once approved.** A model has a status: `pending` (proposed, waiting
  for an admin), `approved`, or `disabled`. The gateway check refuses a model the registry lacks
  with 403 `model_not_registered`, a pending one with 403 `model_pending_approval`, and a
  disabled one with 403 `model_disabled`; each refusal is recorded with the model. Approving a
  model (`POST /api/v1/models/{name}/approve`) makes it routable: when its group's route and
  providers already exist in agentgateway's configuration, which pass the model name through,
  nothing there changes. Only the `approve_models` permission approves or disables a model.
- **Groups.** A group's name is the value of the group header its agentgateway route matches, so
  a new group also needs its route in agentgateway's configuration, which agentgateway reloads
  while running. A group with models cannot be removed.
- **Provider routes** say which server label (`context: {server: <label>}` of a provider in
  agentgateway's configuration) serves a model, with its upstream provider (such as `openai`,
  `anthropic`, `openrouter`, or `custom`) and the model's name there. A model has at most one
  route per label. Routes do not decide what is served; a server check for a label with no route
  is allowed.
- **Drift.** `GET /api/v1/unregistered-models` lists the models callers asked for in the last 30
  days that the registry lacks, with how often and when last, and `GET /api/v1/unrouted-labels`
  the server labels seen at a server check, allowed or refused, in the last 30 days for a model
  they have no route for. Both read the audit log through partial indexes built after startup (see
  [Database migrations](#database-migrations)); until they are built the lists are slower. Model names in the first
  list are what callers sent: untrusted text.

**A new deployment.** At the first start, the settings file's `[model_groups]` are imported
once: each group, and each of its models pending approval, recorded in the change history as
made by the settings. An admin then approves each model before it is served (`GET
/api/v1/models?status=pending` lists them). Later starts, and the other instances starting at the
same time, import nothing; edit the registry through the admin API instead. The settings file
names no server labels, so provider routes are added through the API. The registry holds at most
1,000 pending and approved models; disabled models do not count, so disabling one makes room.
The `[model_groups]` section is optional, and changing it after the first start has no effect.
Without it, a deployment starts with no groups and no models: every model request is refused as
not registered, and the model list is empty, until an admin adds a group, registers a model in it
and approves the model.

**Upgrading from a release before 1.0.0.** Such a deployment has no model registry yet. Its first
start with 1.0.0 or later imports the models of its settings file as pending, and serves none of
them until an admin approves each. Requests are charged from the companion's price catalog (see
[Prices](#prices)), not from agentgateway's `modelCatalog`. Right after the upgrade, save a price
for each provider route you want charged: usage without one is served and recorded as unpriced,
never charged later. Remove the `[prices]` and `[realtime]` sections from the settings: a file
that still has one stops startup.

### Users, teams, and organizations

[`src/callers.rs`](src/callers.rs) keeps a record of every user (`issuer#subject`), team, and
organization a signed-in caller has named, in the `users`, `teams`, and `organizations` tables.
At each gateway check of a signed-in caller, one statement, using the connection pool the checks
already use:

- creates the user, team, and organization records that do not exist yet (a key has its records
  from when it was created). Each insert skips an id that already exists (`ON
  CONFLICT DO NOTHING`), and an insert that collides with one not yet committed waits for it and
  then skips, so many first requests at the same time create each record exactly once;
- copies each default budget of the record's kind from `default_budgets` into `budgets` for each
  record it created, so every new record gets the defaults exactly once. Defaults changed later
  apply only to records created afterwards. The settings file's `budgets.defaults` fill
  `default_budgets` at startup (see [Budgets](#budgets));
- reads whether the user or the team is blocked. A blocked caller is refused with 403 and an
  error of type `blocked`, and the audit record names them. Nothing is cached, so a block (setting
  `blocked` in `users` or `teams`) applies from the next request; blocking a team also refuses its
  API keys. The server checks of a request already allowed do not read the records again. An
  open [live voice](#live-voice) session does, and ends.

A key managed through the admin API has a user record of its own, which only creating the key
makes (see [API keys](#api-keys)).

Creating records never changes or removes an existing one. Which team and organization a user's
spending counts toward still comes from their token on every request (and is recorded in the audit
log), so the tables hold no membership. Organizations cannot be blocked. Existing records are read
without locks, so callers of one team do not wait for each other; a gateway check of a caller
already seen costs one round trip to Postgres that writes nothing. A first request that collides
with another's record not yet committed waits for it and then finds it: every connection of the
service runs its transactions at read committed, whatever the database's or the role's default.

**Admin rights from claims.** Which token claim values grant a role in the admin interface is data:
the [role mappings](#role-mappings). No claim grants anything unless a mapping names it, and an API
key never does. `sign_in.admin_claims` in the settings only fills the role mappings at the first
start with an admin interface; after that it is ignored. Every issuer named there must be in
`admin.issuers`, since only those issuers' tokens are verified.

### The policy check

[`src/check/policy.rs`](src/check/policy.rs) asks the Cedar policy service
([`crates/cedar-pdp`](../cedar-pdp/README.md)) one AuthZEN question, `POST
/access/v1/evaluation`, at the gateway check and again at every server check:

| AuthZEN | Sent |
|---|---|
| subject | type `user`, id the caller's own: `issuer#subject` with an access token, or `key:<name>` with an API key (the id the budgets and audit log name), so policies can allow one key. Property `kind` is `person` or `key`; `team` and `organization` when known, and `roles` (possibly empty). |
| action | From the path: `/v1/chat/completions` is `chat`, `/v1/responses` (the Responses API) is `responses`, speech is `speech`, transcription is `transcribe`, `/v1/images/generations` is `generate_image`, `/v1/images/edits` is `edit_image`, `/v1/embeddings` is `embeddings`, `/v1/messages` is `messages`, `/v1/realtime` is `realtime`, `/v2/models/{name}/infer` (optionally with `/versions/{version}` before `infer`) is `infer`, and KServe's model metadata and readiness paths (`/v2/models/{name}`, `.../ready`) are `list`, since they only show the model exists. The gateway check refuses every other path with 404 before the policy step; should one reach the policy step, it is refused with 403 without asking. |
| resource | type `model`, id the model name, properties `group` and, at a server check only, `server` (the server's label). |

Requests that name no model (the model list and KServe's server-level paths) reach no model
server and are allowed without asking; the model list then asks about every model itself (see
[The model list](#the-model-list)). Only a 200 answer with a JSON `decision` of `true` or
`false` and a `context.policy_version` counts: `true` allows and `false` refuses with 403. No
answer within `timeout_ms`, a refused connection, any other status, or an unclear body (including
one that repeats `decision`, `context`, or a field inside it) is a
failure of the policy step, which refuses the request with 503. The service is called over plain
HTTP, without a proxy or redirects. Each audit record stores the policy service's
`policy_version` and `reason` (empty when it was not asked).

Every request is refused while the policy service cannot answer, so run two copies of it under
one host name, as [`compose.yaml`](../../compose.yaml) does with `replicas: 2`. The policy step
connects to a copy that accepts the connection. When a connection breaks before the answer
arrives, it asks the question once more on a new connection, within the same time limit, and logs a
warning. The limit is `timeout_ms`, or one of the two [limits for MCP](#limits-for-mcp).

| What happens | Result |
|---|---|
| Either copy stops, crashes or restarts | Tool lists, tool calls and model requests keep working. |
| Both copies are down | Every request that needs a decision is refused: model requests with 503, tool lists and calls as [`temporarily_unavailable`](#why-an-mcp-request-was-refused). |
| A copy accepts connections but does not answer | Questions sent to it are refused after the time limit; the other copy is not asked. |
| A policy has a mistake | Both copies read the same files, so both apply it. |
| The machine or its Docker service stops | Both copies stop with it. |

### The audit writer

Checks queue their records; writer tasks each take everything queued (up to 2,000 records) and
insert it in one statement and one commit, and tell each waiting check once its record is
durable. When Postgres refuses a batch:

- a failure of the whole batch (SQLSTATE classes other than 22 and 23: a lost connection,
  missing permission, a full disk, a server shutting down, no free connection, or a statement
  that ran past its time limit) refuses every check in the batch at once, with one statement,
  and `/readyz` reports not ready until a write (or a rolled-back trial insert that readiness
  makes) succeeds;
- a record's data (classes 22 and 23: a value Postgres cannot store, or a broken constraint)
  splits the batch in halves, written at the same time, and splits further only the halves that
  are refused. Each half's checks are told as soon as their half is written. One bad record in a
  batch of 2,000 costs at most 23 statements and refuses only its own check; measured against a
  local Postgres, a clean batch took 18 ms and, with one bad record, good records waited 39 ms at
  the median and 45 ms at the longest
  (`audit::one_bad_record_in_a_large_batch_is_found_by_splitting`).

Every connection the service opens sets `synchronous_commit = on` and
`default_transaction_isolation = read committed` when it connects, after any options the
database URL sets, which overrides the database's and the role's defaults (the service's
statements are written for read committed), so an
answered check's audit record and an acknowledged export's charge are on disk. The audit
writers use their own connections (two per writer, in addition to `pool_size`), on which every
statement has a 3-second time limit (`statement_timeout`): far beyond a normal batch, and short
enough that a lock held on the audit log refuses checks rather than letting them pile up.

### The audit log

Every decision is one row of the `audit_log` table in the service's Postgres database, written
before the decision is returned (see [The audit writer](#the-audit-writer)). A refusal for a
credential that signs nobody in, such as an unknown key or a key that could not be looked up, is
only counted, and so are the MCP requests the
[product specification](../../docs/spec/product.md) lists. A model request has a
record for its gateway check and one for each server attempt (every retry and fallback), and
all of them carry the request id the gateway check handed out. A model list adds, under the same
id, one record per model it asked about, or one record saying why the list was refused (see
[The model list](#the-model-list)). An MCP request that agentgateway asks the companion about has
one record with an id of its own, and the filtering of a tool list another. A request that fails
before that, for example because a server does not answer, is only in agentgateway's log. Each
record holds:

| Column | What it says |
|---|---|
| `decision_id` | A random id (a UUID) for this record alone, to name it outside the database. |
| `recorded_at` | When the decision was made. |
| `request_id` | The request id; empty only for a check that carried no id the gateway check handed out. |
| `point` | `gateway`, `server` (a server attempt), `list` (a model list), `mcp` (a request the MCP hook decided), or `mcp_list` (a tool list, see `tool_counts`). |
| `server_label` | The server about to be tried, at a server check; the MCP server, for a tool call. |
| `tool` | The MCP tool called, as its server names it. |
| `tool_counts` | For an MCP tool list, a JSON array with one object for each server the list came from: how many tools it offered (`offered`), and how many of them were shown (`shown`), hidden because the policy does not allow them (`hidden_by_policy`), waiting for approval in review (`awaiting_review`) or rejected in review (`rejected`). A tool hidden by policy is counted there, whatever its review says. An object without a server counts tools whose name fits no server. |
| `action` | What the request asked to do: the policy action (`chat`, `responses`, `embeddings`, `messages`, `speech`, `transcribe`, `generate_image`, `edit_image`, `realtime`, `infer`, `list`), `list_models` for a model list path at the gateway check, `server_status` for KServe's server-level paths; empty for any other path. For MCP, the method, such as `tools/call` or `tools/list`. |
| `caller_kind`, `user_id`, `team_id`, `org_id`, `roles` | Who asked: `token` or `api_key`, the user (`issuer#subject`), team, organization, and roles (a JSON array), once a caller is identified. |
| `model`, `model_group` | The model and its server group. |
| `allowed`, `status`, `reason` | The decision, the HTTP status answered (200 for an allow), and why, in fixed words. An MCP refusal has the status a model request would get (401, 403 or 503); the caller receives [something else](#why-an-mcp-request-was-refused). For a model in a served model list: whether it was shown, 200, and `shown in the model list` or `hidden from the model list`. |
| `policy_version`, `policy_reason` | The version of the Cedar policies that decided and the policy service's reason, when it was asked. |
| `budget_ids` | The budgets a server check read. The request's cost is added to those of its last allowed server check. |
| `service_tier` | The service tier the request asked for. Used for pricing when the usage report gives none. |
| `input_characters` | The number of characters (Unicode code points) of a speech request. |
| `image_count`, `image_size`, `image_quality` | Requested image count, size, and quality. |
| `audio_rate_nanos`, `image_rate_nanos` | Historical rates. New approvals leave these empty. |
| `price_version` | No longer written (each charge records the companion price version it used); older records keep the version of the price list the service used then. A later migration can drop the column. |

No record holds a token, an API key, or a request or response body, and so no MCP tool argument
or result: identity comes from the verified claims agentgateway sends, or from the key's record,
and only the fields named above are kept.
`compose::the_stack_starts_healthy_serves_the_first_slice_and_is_removed` searches every
service's log and the whole database for the credentials it used.

**Append-only.** A trigger refuses every `UPDATE`, every `TRUNCATE`, and every `DELETE` of a
record younger than six months, whoever runs it. The table's owner can still disable the
trigger, so it stops mistakes and the service's own code, not the database's owner; keep the
owner's credentials apart from the service's, or copy the log to storage the service cannot
change, if that matters.

**Location and retention.** The log lives in the service's own database (`database.url`), in
the `audit_log` table. Keep it at least six months: that is the shortest time the EU AI Act
(Articles 19 and 26) asks deployers of high-risk AI systems to keep their logs. A gateway on its
own is not a high-risk system, but six months is a reasonable default, and the trigger allows
nothing shorter. Nothing in the service deletes records; to keep the table from growing without
end, run a job such as this once a day, with a longer interval to keep records longer:

```sql
DELETE FROM audit_log WHERE recorded_at < now() - interval '6 months';
DELETE FROM model_list_claims WHERE claimed_at < now() - interval '1 day';
DELETE FROM realtime_sessions WHERE claimed_at < now() - interval '1 day';
```

`model_list_claims` holds the model list request ids already used (see
[The model list](#the-model-list)); a row is needed only for seconds, so old rows can go.
The `realtime_sessions` claim must stay until the session and its charge writes finish.
The daily example assumes that takes under a day. Allow longer for longer sessions or
delayed writes.

**A request's cost and its records.** The `charges` table holds each request's final cost under
the request id. Live voice appends a colon and the digest of the response ID to the session
request ID for each response. The query below adds those charges up too.

```sql
SELECT a.decision_id, a.recorded_at, a.point, a.server_label, a.action, a.allowed, a.status,
       a.reason, c.cost_nanos
FROM audit_log a LEFT JOIN LATERAL (SELECT sum(cost_nanos) AS cost_nanos FROM charges WHERE split_part(request_id, ':', 1) = a.request_id) c ON true
WHERE a.request_id = $1
ORDER BY a.id;
```

### The model list

`GET /v1/models` and `GET /models` ([`src/models.rs`](src/models.rs)) answer with the models
the caller may use, in OpenAI's list format (`{"object": "list", "data": [{"id": ...,
"object": "model", "created": 0, "owned_by": <group>, "prices": [...]}]}`), chat and KServe
models alike. `prices` lists the price in effect now of each of the model's provider routes that
has one, from the [price catalog](#the-price-catalog): its server label, upstream provider,
effective time and rates.
agentgateway sends both paths here through exact-path routes, after the gateway check has
allowed them. The gateway has removed the caller's token or key by then, so the service finds the
caller by the request id the gateway check set: that check's audit record names the caller and
their roles. Before deciding anything, the list claims the id in the `model_list_claims` table,
in the same statement that reads the caller, and only within 10 seconds of the gateway check
(agentgateway sends the request on at once; the margin covers the trip and small clock
differences between instances, whose clocks should be synchronized). So an id serves at most one
listing attempt, whatever its outcome (a list refused because the policy service failed uses it
up too), and an id read from a log is of no use. Of two attempts with one id at the same time,
the second waits for the first's claim and is refused. A request without an id the gateway check
handed out, with an id already used, or with one more than 10 seconds old is refused with 403,
and the refusal is recorded. Both paths take every method, so a request that does not read the
list (anything but `GET` or `HEAD`) claims its id too, and is refused with 405.

The service then asks the Cedar policy service about every model in one AuthZEN batch request
(`POST /access/v1/evaluations`, action `list`, one entry per model, all evaluated), with the
same subject as a check, and lists the models it allows. As for a check, anything but a clear
answer for every model within `timeout_ms` refuses the list with 503. Before the answer, the
audit log gets one record per model asked about (point `list`, action `list`, the model and its
group, `allowed` true if it was shown, the policy service's reason in `policy_reason`, and the
policies' version), so the log says which models each caller was shown or not shown, and why;
the records of one list are written in one statement, so either all are recorded and the list
is answered, or none is and the list is refused with 503. To list what a request showed:

```sql
SELECT model, allowed, policy_reason FROM audit_log
WHERE request_id = $1 AND point = 'list' ORDER BY model;
```

The model list shows approved models only. The policy service accepts at most 1,000 questions
in one request, so the registry holds at most 1,000 pending and approved models. The batch answer is read up to 16 KiB per model plus 1 KiB (about 16 MiB for
1,000 models): the policy service's largest decision is about 9 KiB, and an ordinary one about
150 bytes; a larger answer refuses the list with 503. With the allow-signed-in policy, every
model is listed.

A model missing from the list can still be called by name; the call is checked on its own, so
hiding a model does not replace checking it.

### Configuring agentgateway

Each check's `extAuthz` policy sends the model and the caller in metadata entries and keeps agentgateway's default failure mode, which refuses the request when the service is slow
or unreachable. The [listener configuration](../../examples/agentgateway/config.yaml)
has two forms of this policy, chosen by a condition. For transcription and image editing by a
caller with a verified token or a value that starts like an API key, the first sends the whole upload to the companion; without it, neither works. The
second serves every other request and sends only metadata. Unknown, revoked and blocked callers are
refused before the upload is parsed, so a blocked caller's audit record can lack the model and
group. The metadata of a speech
request holds its text, so that the companion can count the characters. Neither the text nor
uploaded audio goes into the audit log. The gateway check's entries are the token's claims and
type (`agw-plus-token`, `agw-plus-token-type`); a key arrives in its header. Its allowing answer
removes the credential headers and names the caller, which each server check receives as
`agw-plus-identity: "extauthz.identity"`. Set `maxRequestBytes` equal to `maxBufferSize`. Both must be at most 16 MiB with multipart authorization enabled. The authorization
message limit is 17 MiB including metadata. Each check service admits up to 64 MiB of decoded upload bytes across active checks. It drops excess upload bytes immediately and records a capacity refusal (503) for eligible callers. This bound excludes transport buffers and messages being decoded.

Each server of a group's `ai` backend has the same policy with `context: {server: <label>}` and
`agw-plus: "{'model': llm.requestModel}"` (for KServe groups,
`"{'model': request.path.split('/')[3]}"`). The tested configuration is in
[`crates/behaviour-tests/tests/companion/gateway.rs`](../behaviour-tests/tests/companion/gateway.rs)
and, with every group and path rule, in the behaviour tests' `model_groups`.

## The MCP hook

The service answers agentgateway's `ExtMcp` hook on the check address. Use the routes in the [MCP example](../../examples/agentgateway/mcp.yaml), which its [tests](../behaviour-tests/tests/companion/mcp.rs) run. They serve clients of protocol 2026-07-28, 2025-11-25, 2025-06-18 and 2025-03-26 on one address, without sessions. `initialize`, `tools/list` and `tools/call` come to this hook. The gateway answers every other method itself, so none reaches a server unchecked. The hook also accepts `server/discover`, for gateways that pass it on, and refuses any other method that arrives. See [which clients and servers work](../../examples/agentgateway/README.md#which-clients-and-servers-work).

- **Sign-in.** Set `sign_in.mcp_resource` to the public gateway MCP URL. Use the same URL for the route's protected resource metadata and as an incoming audience. The companion accepts a token for MCP if any of its audiences is that URL or is listed in the issuer's `mcp_audiences`, whatever else the token names. It also accepts [API keys](#api-keys) with `tool_access`. A key is the caller `key:<name>`. See [Credentials for MCP](../../examples/agentgateway/README.md#credentials-for-mcp). The gateway asks once for each request who is calling (`extAuthz` with `check: mcp`, [`src/mcp/route_check.rs`](src/mcp/route_check.rs)), with the verified token's claims and type and the request's headers. The answer names the caller, or refuses a request that has no valid credential or more than one, and always tells the gateway to remove the credential. The gateway sends that caller with every request to this hook, which refuses one that comes without. Blocked callers and teams are refused.
- **Discovery and tool lists.** After sign-in, `initialize` and `tools/list` can run. The hook does not see `server/discover`, because [the gateway answers it itself](../../examples/agentgateway/README.md#the-gateway-answers-discovery-itself). Tool names start with the server's name and an underscore, as in `tickets_read`. The metadata entry `namesPrefixed` tells the companion so. Without it, the companion takes the names in a list from one server as that server's own (see [Tool names](../../examples/agentgateway/README.md#tool-names)). The companion lists a tool if Cedar could permit the caller to call it and [review](#review-mcp-tool-definitions) does not withhold it. By default, review withholds only rejected tools. When agentgateway leaves out a server that failed, callers are not told. Administrators see it in the [metrics](#metrics).
- **Calls.** On each `tools/call`, the companion asks Cedar to evaluate the caller, server, tool, and arguments, and then checks that review does not withhold the tool. A policy that permits the server is enough: neither tools nor arguments need a declaration. The tool need not be listed first, unless its server requires approval. A refused caller is told [why and what to do next](#why-an-mcp-request-was-refused). If the policy refuses a tool that review withholds too, the audit log gives the policy's reason. See [MCP tools](../cedar-pdp/README.md#mcp-tools).
- **Records and failures.** The audit log stores one `mcp` record per checked request and one `mcp_list` record per tool list, omitting arguments and results. A request refused for its credential is recorded with the reason and, if known, the caller, but without the server and tool: the check that refuses it is not sent the message. Without a verified token, a credential that signs nobody in leaves no record, and only the metrics count the refusal. The record of a list counts the tools of each server and does not name them. To find out why a caller does not see a certain tool, ask [`GET /tool-access`](#the-admin-interface) or open **Tool access** in the dashboard. Earlier releases wrote one `mcp_list` record per listed tool; these stay as they are. The reason of a refused call names a policy that could not be decided and an argument that is missing or has another type, and a call can be recorded as `allowed; policies skipped because an argument has another type than they expect: ...` (see [Missing arguments and other types](../cedar-pdp/README.md#missing-arguments-and-other-types)). A person's own history (`GET /my/requests`) does not show these reasons, or which tools a list left out. Tool calls and lists require Cedar. If the policy service, the database or the audit log fails, the companion refuses the request as `temporarily_unavailable`. If the companion itself cannot be reached, the gateway refuses every request with status 503. If it stops answering after it named the caller, the default `failClosed` setting of the processor refuses with JSON-RPC error -32603, `guardrail check failed`.

The `mcpGuardrails` section of the example has two processors. One checks each tool call. The other checks everything else and filters the returned tool list, which can take longer.

### Why an MCP request was refused

The caller is usually a model, which cannot read the audit log. So a refusal starts with a code, says what to do next, and ends with a request ID:

```text
invalid_argument: Argument "id" must be a string. Correct it and call the tool again. Request ID: 0123456789abcdef0123456789abcdef
```

A program can rely on the codes. These are all of them, with their texts:

| Code | Text | When |
|---|---|---|
| `unknown_tool` | You have no tool with this name. List the tools again and use a name from that list. | The policy does not show the caller this tool, whether or not it exists. Or the server requires approval and the tool has been in no list yet: listing the tools brings it to review if it exists. |
| `invalid_argument` | Argument "id" must be a string. Correct it and call the tool again. | A policy that names the tool cannot compare the argument, because it has another type. |
| `invalid_argument` | Argument "id" is missing. Add it and call the tool again. | A `permit` that names the tool needs the argument. |
| `not_permitted` | Policy does not permit this call. Do not repeat it unchanged. If you need it, ask an administrator. | The caller is shown the tool, and the policy refuses this call of it. |
| `awaiting_review` | This tool is not approved yet. An administrator has to approve it before you can use it. Do not retry until then. | The policy permits the call, and the server [requires approval](#review-mcp-tool-definitions). |
| `rejected_in_review` | An administrator rejected this tool. Do not retry; use another tool or ask an administrator. | The policy permits the call. |
| `caller_blocked` | An administrator has blocked your user or team. Do not retry; ask an administrator. | |
| `caller_blocked` | This API key is blocked. Ask an administrator to unblock it. | The key itself is blocked, not its team. |
| `credential_not_valid` | Says what is wrong with the credential, for example: This API key has expired or was replaced. Ask an administrator for a new one. | The request has no credential or two, the API key is unknown, revoked or expired, or the gateway accepted the token and the companion does not, for example because of its type. |
| `credential_not_valid` | Your access token or API key is not valid for MCP. Sign in again; if that does not help, ask an administrator. | The gateway did not say who is calling, because its configuration lacks the check that finds out. |
| `no_tool_access` | This API key may not use tools. Ask an administrator to allow it. | The key has no `tool_access`. |
| `temporarily_unavailable` | The gateway could not check this request. Wait a few seconds and try again; if it keeps failing, ask an administrator. | The policy service, the database or the audit log did not answer. |
| `list_too_large` | The tool list is over a limit of the gateway. Do not retry; ask an administrator. | The list has more tools than [`mcp.max_tools_per_list`](#limits-for-mcp). |
| `invalid_request` | Says what is wrong with the request. | For example, the arguments are not a JSON object, or the request has a session ID. The example gateway answers these itself, so clients rarely see this code. |
| `not_supported` | This gateway serves tools only. Do not retry. | A method that no policy can permit. As above, clients rarely see this code. |

An argument is named only when it is the one reason: no other policy refuses the call, and the policies that cannot use an argument all want the same of the same one. A missing argument is named only if a single `permit` misses it. Otherwise the caller reads `not_permitted`, as it does when a value is wrong: with `context.input.id == 7`, the text `"7"` is another value and no error.

**How it arrives.** A refused `tools/call` is a tool result with `isError: true`, which client libraries hand to the program for the model to read. Any other refused method gets a JSON-RPC error whose `data` also holds `code` and `requestId`: -32603 for `temporarily_unavailable`, and -32001 for the rest. A request whose credential is refused is an HTTP error with such a JSON-RPC error as its body: 401 for `credential_not_valid`, with the header that tells clients where to sign in, 403 for `no_tool_access` and for a blocked API key, and 503 if the check failed. The gateway itself refuses a token that is expired or not genuine with 401.

**Finding a refusal.** Look up the request ID on the dashboard, in the [admin interface](#the-admin-interface) or through the [MCP interface](#agents-and-the-mcp-interface). The record can say more than the caller learned, such as which policy could not be decided, or that the caller is not shown the tool. If the audit log could not be written, there is no record and the text has no request ID. The same is true of a request with no credential or an unknown key, which is only counted in the [metrics](#metrics): otherwise anyone who can reach the address could fill the log.

**What a caller cannot learn.** The text never holds the value of an argument, a policy, or anything about another caller. A tool the policy hides and a tool that does not exist get the same answer, and review is mentioned only to callers whom the policy permits the call. One difference remains where a policy permits a whole server except some tools. Any other name goes to the server, which answers for itself, unless the server requires approval. So `unknown_tool` there means that a policy refuses the name. It does not say whether the tool exists. The gateway does not refuse names it has not seen in a list, because that would lock permitted callers out of new tools.

### Limits for MCP

The defaults allow many servers with thousands of tools behind one address, and calls and results of several megabytes. Over a limit, the caller gets an error. A server whose own list is over `maxBufferSize` is left out of the list like a server that is down, and the others stay. No list is ever cut short.

| Limit | Default | What it covers | How it relates to the others |
|---|---|---|---|
| `frontendPolicies.http.maxBufferSize` of agentgateway | 16 MiB in [mcp.yaml](../../examples/agentgateway/mcp.yaml) | One request, one tool result, or the list of one server | The gateway holds each such message in memory. |
| `mcp.max_message_bytes` | 17 MiB | One call, or one list of all servers together, as the gateway sends it here | At least 1 MiB more than `maxBufferSize`, for the metadata sent with it. Raise it further if the lists of all servers together are larger. |
| `--max-request-bytes` of the [policy service](../cedar-pdp/README.md) | 17 MiB | The question about one call, with its arguments | As `mcp.max_message_bytes` |
| `mcp.max_tools_per_list` | 10,000 | The tools of all servers in one list. Over it, callers are told `list_too_large`. | |
| `policy.tool_call_timeout_ms` | 1.5 s | The policy's answer about one call, including a second attempt if a copy of the service stops | Below `requestTimeout` of the processor for `tools/call` |
| `policy.tool_list_timeout_ms` | 5 s | All answers about one list together, asked in batches of 1,000 tools, including second attempts | Below `requestTimeout` of the processor for `tools/list` |
| `requestTimeout` of each `mcpGuardrails` processor | 2 s for calls, 10 s for lists | The whole check: sending the message to the companion, the policy, the review and the audit record. The tool's own work is not included. | |

When the companion refuses for a limit, its log names the setting, its value and, for a number or a size, what was measured. The policy service does the same in its own log for `--max-request-bytes`.

### Review MCP tool definitions

The companion records the definition of every tool a server lists: its title, description, schemas, behaviour hints and any extra fields. A new tool or a changed definition appears for review. Reviewing never grants access: the policy decides who may use a tool, in every mode.

**Modes.** Choose how strictly review applies, for the whole deployment and for single servers:

| | `off` | `record` (default) | `require` |
|---|---|---|---|
| New tool | Usable, not recorded | Usable, listed for review | Hidden and refused until approved |
| Icons, whitespace in text, or key order changed | Usable | Usable, no review | Usable, no review |
| Titles, descriptions or examples changed, at any depth of the schemas | Usable | Usable, listed for review | Usable. Callers see the last approved definition until the change is approved |
| Input or output schema, behaviour hints or `execution` changed | Usable | Usable, listed for review | Hidden and refused until approved |
| Rejected tool | Usable | Hidden and refused | Hidden and refused |

```toml
[mcp.tool_reviews]
mode = "record"               # optional: off, record or require

[mcp.tool_reviews.servers]    # optional: servers with a mode of their own
payments = "require"
```

A mode chosen in the dashboard, the admin API or the MCP interface comes before the one in this file, and a server's own mode comes before the deployment's. You can set a server's mode before it has listed any tools. It applies to the next request at every instance, without a restart, and keeps every decision already made. Choose `inherit` to return to the file's mode.

**What `record` means for safety.** With `record`, an agent can see a changed description or use a new tool before a person has looked at it. A server that turns malicious could use that to mislead a model. Security guidance such as OWASP's advises pinning, which means using only definitions someone approved. `record` is looser than that, because pinning by default stops everyone's work each time a server ships a routine release. Use `require` for servers where you want pinning, and [alert on recorded changes](#metrics) for the rest.

**Rejecting.** A rejection belongs to the tool, not to one version of it. The tool stays unusable when its server changes the definition, until an admin approves it. The dashboard and `rejected` list these tools, and either decision can be reversed. If a server returns to the last approved definition, no new approval is needed unless the tool was rejected since.

**Approving together.** One action approves everything pending for a server. It names the set of pending definitions that was shown and is refused with 409 if any was added, changed or decided since.

Use the dashboard's Tool reviews page, the [admin API](#the-admin-interface), the [MCP interface](#agents-and-the-mcp-interface) or the [review command](../../examples/clients/mcp-review.py), which needs Python 3. Pass it the admin service's origin with `--url`: HTTPS for remote access, or plain HTTP on loopback. Pipe an admin API access token to standard input for each command.

| Command | Does |
|---|---|
| `pending [--server NAME]` | Lists definitions waiting for review, and with `--server` the `pending_set` that `approve-all` needs. Pass `--before` with `next_before` for the next page. |
| `rejected [--server NAME]` | Lists rejected tools. |
| `compare 42` | Shows the current definition beside the last approved one. Treat both as untrusted text. |
| `approve 42`, `reject 42` | Decides one definition. To reverse an earlier decision, add `--version` with the version shown. |
| `approve-all NAME PENDING_SET` | Approves everything pending for a server. |
| `modes` | Shows the modes, how many tools of each server are pending, approved and rejected, and the `version` that `mode` needs. |
| `mode MODE VERSION [--server NAME]` | Changes a mode. Refused if any mode changed since `modes` showed that version. |

`GET /api/v1/changes?target_kind=mcp_tool` and `GET /api/v1/changes?target_kind=mcp_review_mode` show who made each decision or changed a mode, when, and through which interface. The `target_id` of a mode is `server:NAME`, or `deployment` for the whole deployment. Approving together records one change for each tool.

**When recording fails.** If new and changed definitions cannot be recorded, the log says so, the caller still gets the list, and the next list tries again. With `record`, the tools are shown as listed. With `require`, the list leaves out the new and changed tools, even if only an icon changed, and the others stay usable. No note is kept of a change that could not be recorded, so until a list is recorded a call by name to a changed tool is checked against the definition recorded before. If the database is down, the audit log cannot be written either, and the list is refused for that reason.

**Limits.** Definitions are recorded when a caller lists tools, not on a schedule. So with `require` a tool must be listed once before it can be approved, and if a server changes an approved tool, the tool can still be called by name until the next list shows the change. If a server lists one name several times with different definitions, they share one review, which shows the one that differs most from the approved definition, or the last one if none is approved. Which of them a call reaches is up to the server, and the companion cannot know it. So with `require`, a name listed with two behaviours comes up for review again after each approval, until the server lists only one. The companion does not judge whether a definition is malicious, inspect tool results, or check the code a server runs.

**Upgrading from a release without modes.** Earlier releases hid every tool until its exact definition was approved. After the upgrade the default is `record`: tools that were pending become usable by callers the policy permits, and approved tools keep working. A tool whose last decision was a rejection stays unusable. If its server changed the tool after that, the rejection is found in the change history, so reject the tool again if you have deleted that record. To keep strict review, add `mode = "require"` as above just before you start the rolling upgrade. An instance of the earlier release keeps running with that file but cannot restart with it. Until every instance runs the new release, calls that reach an earlier one follow its rules. Check your policies first if you relied on review to hide tools, because review was never meant to decide who may use one.

## Budgets

Each budget belongs to a user, a team, or an organization, and has a dollar limit and a period:
an hour, a day, a week (from Monday), a month, or a custom length counted from a chosen start
([`src/ledger.rs`](src/ledger.rs), [`src/period.rs`](src/period.rs)).

- **Several budgets apply at once.** At each server check, every budget of the caller's user,
  team, and organization is read (a key's user is the key, `key:<name>`, and it may have no team),
  and one owner may have several, for example $5 an hour and $100 a week. If any is used up the
  attempt is refused with 429 before it reaches a model. When several are used up, the refusal
  names the one that resets last. Every charge counts toward every budget the check read, and each
  budget resets on its own schedule.
- **Check first, charge after.** Nothing is reserved and the budget check uses recorded spending: the cost is
  charged when agentgateway's usage report arrives (see [Usage reports](#usage-reports)). A caller can
  therefore go over a limit by the cost of their requests not yet charged when it ran out.
- **A request can cross into a new period.** Each server check uses the budget period of the moment
  it runs, and the charge goes to the period in which the request started (its gateway check). A
  request that is in progress when a period changes can therefore be allowed against the new period
  and charged to the old one, even if the old period's budget was used up.
- **Periods start in one time zone.** `budgets.time_zone` (an IANA name, UTC by default) decides
  where hours, days, weeks, and months start, so a daily budget in `Europe/Berlin` resets at
  midnight in Berlin, and the hours of `Asia/Kolkata` start at half past in UTC. On the days the
  clocks change, a local day is 23 or 25 hours long. Custom periods count real seconds from their
  `start` (read as a local time in that zone), whatever the clocks do. The time zone database is
  built into the service, so every instance of one build agrees. Every instance must use the same
  time zone: a charge is added to the period its boundaries name. Spending is kept per budget and per period start, as a moment in time. After a change of time
  zone, a period whose start moves (a day in UTC and a day in India start at different moments)
  begins again from zero; a period whose start is the same moment in both zones (an hour in UTC and
  in `Europe/Berlin`, for example) keeps what it has spent.
  Stored custom periods are not affected, since their boundaries do not depend on the zone; but
  an initial custom budget's `start` is read in the new zone at the next start, and if that moves
  its boundaries, a second budget is added beside the old one, which should then be removed.
- **The refusal says which budget and when it resets**, without naming the owner (an API key's
  caller may not know its team's name):

  ```json
  {"error": {"type": "budget_exceeded",
             "message": "The team budget of $2.00 per 6 hours is used up. It resets at 2026-12-08T00:00:00+05:30.",
             "budget": {"owner": "team", "period": "custom", "period_seconds": 21600,
                        "limit": "$2.00", "resets_at": "2026-12-08T00:00:00+05:30"}}}
  ```

  with a `retry-after` header giving the seconds until then. `owner` is `user`, `team`, or
  `organization`; `period` is `hour`, `day`, `week`, `month`, or `custom` (with
  `period_seconds`).
- **The settings file provides the budgets of the first start only; after that the database
  holds them** ([`src/budgets.rs`](src/budgets.rs)), and [the admin interface](#the-admin-interface)
  changes them. The first start, in one transaction that instances starting together take turns
  at, writes:
  - `budgets.defaults`, when listed (even empty), in place of the stored default budgets, which
    each user, team, or organization receives when first seen. Owners seen earlier keep the
    budgets they have.
  - `budgets.initial`: each listed budget of a named owner, unless that owner already has a budget
    with the same period. The owner's record is created too, so an owner named here does not also
    receive the defaults: it has exactly the budgets listed for it (plus any added later), never
    the defaults of its kind, even when its first request comes later.

  The first start that writes the settings' budgets sets one marker in
  `budget_settings_written`, whatever the settings list (even nothing). Every later start ignores
  the settings' budgets entirely: it never replaces or adds to what admins have changed (which
  the admin interface records), and when the settings differ from what is stored it logs a
  warning that they are ignored. To load budgets from a file after the
  first start, import a budget file through the admin interface.

## Usage reports

The receiver is an OpenTelemetry (OTLP) log receiver over gRPC ([`src/charging.rs`](src/charging.rs))
for agentgateway's access log records, which reach it through an OpenTelemetry Collector with a
disk-backed queue and unlimited retries (agentgateway itself does not resend a failed export).
Each record carries the request id (`agw_plus.request_id`, copied by the access log from
`x-agw-plus-request-id`) and the usage counts agentgateway reports. It does not write the image
input tokens or the service tier by default, so the access log adds them. It also adds the text input
tokens, which only show in the log: the service computes them itself.

```yaml
frontendPolicies:
  accessLog:
    add:
      agw_plus.request_id: 'request.headers["x-agw-plus-request-id"]'
      agw_plus.llm.input_text_tokens: 'llm.inputTextTokens'
      agw_plus.llm.input_image_tokens: 'llm.inputImageTokens'
      agw_plus.llm.service_tier: 'llm.serviceTier'
    otlp:
      host: otel-collector:4317   # which forwards to the companion service's cost_reports port
```

- **Every charge is computed here**, from the request's usage counts and the price of the provider
  route that answered it, in the [price catalog](#the-price-catalog), never from a cost
  agentgateway reports ([`src/pricing.rs`](src/pricing.rs)). The route is the model the gateway
  check routed on and the server label of the request's last allowed server check. The price is
  the route's version in effect when the gateway check allowed the request, so a price change
  that takes effect while a request is answered does not change its charge.
- **The counts.** agentgateway reports input tokens (`gen_ai.usage.input_tokens`, which include
  cache reads and writes, audio and image tokens), cache reads and writes, input and output audio
  tokens, output tokens (which include reasoning and audio tokens), reasoning tokens, seconds of
  transcribed audio, the image input tokens and the service tier the provider answered at. The
  counts agentgateway never reports come from the companion's own gateway check: the number of
  images a generation asks for (with their size and quality, kept in the audit log), the
  characters of a speech request, the service tier the request asked for (used when the report
  gives none), and one request for every successful model call, which is how KServe inference
  is charged. A failed call (not 2xx) and a model list or KServe metadata call count no request.
- **Parts.** Overlapping counts are split so nothing is charged twice: `input_text` is the input
  tokens less cache reads, cache writes, audio and image tokens; `output` is the output tokens
  less audio tokens, and less reasoning tokens only when the price has a `reasoning` rate.
  Counts that contradict each other (a part below zero) are unpriced (`inconsistent_counts`).
  A rate per request is charged when the price has one; otherwise the request is unpriced only
  if it has no other usage.
- **Arithmetic.** Rates and quantities are exact decimals; each part's amount is kept exact and
  the total is rounded once, half up, to the nano-dollar.
- **What a charge records.** Each charge records its route, price version, the model that
  answered (`served_model`) and its split counts (`counts`); each priced part is a row of
  `charge_items` with its quantity, rate, rate condition and amount.
- **Usage without a price** is never refused and never charged later (see [Usage without a
  price](#usage-without-a-price)).
- A whole export is charged in one transaction, and the receiver answers only after it commits.
  If charging fails it answers `UNAVAILABLE`, which the collector retries; it never answers with
  a code the collector treats as permanent. Exports compressed with gzip, the collector's default,
  are accepted.
- Each request is charged once, keyed by its request id, however often its report arrives and at
  whichever instance. A request is charged only if its gateway check and at least one server
  check allowed it (without an allowed server attempt no model answered). The cost is added to
  exactly the budgets its last allowed server check read, recorded with that decision in the
  audit log (`budget_ids`), so a budget added after the check is not charged for it and one
  removed since is skipped; it counts in the period in which the request started (its gateway
  allow). Charges are inserted in request id order and running totals updated in key order, so
  overlapping exports cannot deadlock. A report with nothing to charge or record (no usage) is
  counted, not stored.
- Charging uses a connection pool of its own (`database.charge_pool_size`), so a burst of checks
  cannot keep usage reports from being charged, nor a burst of reports keep checks waiting.
- One record cannot fail an export: a request id the gateway check could not have handed out, or
  a usage count that is not a non-negative whole number (seconds of audio may be fractional), is
  refused, logged, and counted; running totals stop at the largest 64-bit count; a report whose
  request id has no gateway allow or no server allow is counted as unmatched when it carries
  usage, and as without usage when it carries none. Each outcome is a
  value of `companion_cost_report_records_total`.
- Each charge adds to the spending metrics (see [Metrics](#metrics)), with the token counts the
  report gives (`gen_ai.usage.input_tokens` and `gen_ai.usage.output_tokens`).

## Prices

### Prices in the dashboard

After signing in at `/dashboard`, open **Models** to check approval, groups, routes and missing
rates. An admin can register a model, add its routes and approve it there. For a matching
unpriced route, **Price proposals** can import the built-in prices. Open a proposal to compare
rates and inspect its evidence before approving, scheduling or rejecting it.

**Prices** shows current rates and scheduled changes. Choose a date and time in UTC to see past
prices or select a route for its history. Admins can use **Propose price** there to send a
change and its evidence for review. **Price sources** shows automatic changes and failed
updates. Finance viewers can read both pages. To add a missing rate, an admin can follow
**Set price** from **Unpriced usage**. Save the complete set of rates for the route. Earlier
requests stay unpriced. Choose a month to see unpriced quantities by route and usage kind
even after the detailed events expire.

### The price catalog

The companion keeps its own price catalog, data in its database
([`src/prices.rs`](src/prices.rs), [`src/admin/prices.rs`](src/admin/prices.rs)), and charges
every request from it (see [Usage reports](#usage-reports)). The catalog is read and changed
through the [admin API](#the-admin-interface).

- **Per provider route.** A price belongs to a provider route of the model registry (a model
  served through one server label), so the same model from two providers has two prices.
- **Rates.** A price is a set of rates in US dollars, each for one rate kind (`GET
  /api/v1/rate-kinds`): `input_text`, `cache_read`, `cache_write`, `input_image`, `input_audio`,
  `output`, `reasoning`, `output_image` and `output_audio` per million tokens; `images` per
  image, `requests` per request, `characters` per character, `audio_seconds` per second and
  `web_searches` per search. A new kind is a row in `rate_kinds`, not a schema change. Rates are
  exact decimals written as strings (`"3.00"`); zero means free. A rate may be narrowed to a
  condition: `{"service_tier": "priority"}`, `{"min_input_tokens": 272000}`, and for image
  generation `{"image_size": "1024x1024"}` and `{"image_quality": "hd"}` (the size and quality the
  request asked for, as it wrote them, `auto` when it gave none), or any of these together; `{}`
  (the default) applies to every request. Of the rates that match a request, the one with the
  most conditions applies, then the one with the highest input token threshold. Remaining ties
  favor a matching image size, then a matching image quality.
- **Versions.** Each save is a new, complete version with an effective time; versions are never
  changed or removed (triggers refuse it, even with SQL), and a route with versions cannot be
  removed. A route's price at a moment is its version with the latest effective time at or before
  it; of versions with the same effective time, the one saved last. So a scheduled version is
  replaced by saving another at the same time (with the old rates, to cancel it).
- **Effective times.** A version takes effect no earlier than two seconds after it is saved:
  leaving out `effective_at` means two seconds from now, and an earlier time is refused. Every
  instance has read the version by then. A version with a later effective time is listed as
  scheduled until it applies; nothing has to run for it to apply.
- **Provenance.** Each version records who set it (`issuer#subject`, or a price list's name) and
  what kind of actor, when it was saved, and its source: a person, a provider's pricing page, a
  provider's price list, or agentgateway's price list (`gateway_catalog`, from an import), with
  the source's address, when it was read, and the SHA-256 digest of the evidence (all three
  needed for a pricing page or a price list; an address may not carry a user name or password).
  A version saved by approving a [proposal](#price-proposals) also records who approved it
  (`approved_by`) and the proposal (`proposal_id`); `set_by` is then the proposer.
- **Completeness warnings.** A model's reads (`GET /api/v1/models`) show each route's price now
  and, for an approved model, `price_warnings`: no provider route (`no_route`), a route with no
  price now (`no_price`), or a price without a rate for every request of a usage kind the model
  is expected to report (`no_rate`). A warning never stops a model being served.
- **Applying everywhere.** Each instance holds the whole catalog, history included, in memory and
  reads it again when the `prices` data revision moves (see [Data held in
  memory](#data-held-in-memory)), so a saved version is held by every instance within about a
  second, before it takes effect, with no restart.

### Price proposals

Prices that need review arrive as proposals ([`src/admin/proposals.rs`](src/admin/proposals.rs)):
from a person or an agent reading a pricing page, for a self-hosted model, or as a correction. A
proposal is never in effect; only its approval saves it as a price version.

- **Proposing** (`propose_prices`): `POST /api/v1/price-proposals` with `{"route_id": 7,
  "based_on": 12, "rates": [...], "source": {...}, "evidence": "..."}`: a complete price as for a
  direct save, compared with the route's latest version (`based_on`, left out if it has none; a
  stale one is refused with 409), with optional `effective_at` and evidence text of at most
  16 KiB. Evidence is shown as plain text and never interpreted.
- **Reviewing:** `GET /api/v1/price-proposals?status=pending` lists them;
  `GET /api/v1/price-proposals/{id}` adds the price in effect now (`current`) and the difference
  from it rate by rate (`added`, `removed`, `changed` or `unchanged`).
- **Deciding** (`approve_prices`): `POST /api/v1/price-proposals/{id}/approve` with
  `{"version": 1}` saves it as a version in the same transaction, effective at `effective_at` if
  the approver gives one, else the proposal's time, else two seconds from now (the same
  two-second rule as a direct save); until then it is listed at `GET /api/v1/scheduled-prices`.
  `POST /api/v1/price-proposals/{id}/reject` rejects it. `POST /api/v1/price-proposal-approvals`
  with `{"proposals": [{"id": 1, "version": 1}, ...], "effective_at": "..."}` approves up to 100
  at once, all or none; a batch that takes so long that its first prices would apply before it
  commits is refused, so approve fewer or give a later `effective_at`.
- **Your own proposals:** a person or an agent with `approve_prices` may approve or reject a
  proposal they made, alone or in a bulk approval. The proposal and the change history then name
  them as both proposer and decider, and a version saved by approving it names them as `set_by`
  and `approved_by`.
- **Superseded:** any new version of a route, approved or saved directly, marks the route's other
  pending proposals `superseded`, since they were compared with an older price; propose again
  against the new one.
- A route with versions cannot be removed; removing an unpriced route removes its proposals.
  Every proposal, decision and version is in the change history (`price_proposal.create`,
  `.approve`, `.reject`, `.supersede`).

**Importing agentgateway's price lists (new deployments).** `POST /api/v1/price-proposal-imports`
(`propose_prices`) makes a proposal for every provider route with no price and no pending
proposal, from the entries for the route's upstream provider and upstream model. As agentgateway
does, the deployment's entry is laid over the built-in one: its base rates replace the built-in
ones field by field, keeping those it does not give, and its tiers for a service tier replace
every built-in tier for that service tier (a tier with no rates leaves those requests at the base
rates). A tier whose condition cannot be read skips the route as `unreadable_rates`.

- the deployment's own entries, if given as `{"deployment_catalog": {"providers": ...}}`: the
  `inline` part of a `modelCatalog` in agentgateway's configuration, as JSON (for example
  `yq -o json '.config.modelCatalog[0].inline' config.yaml`); a proposal with any rate from these
  is proposed by the caller;
- the built-in price list of the pinned agentgateway release, kept compressed in
  [`catalog/agentgateway-model-catalog.json.gz`](catalog/agentgateway-model-catalog.json.gz), the
  checksum of the published file pinned in [`deploy/agentgateway-model-catalog.sha256`](../../deploy/agentgateway-model-catalog.sha256).
  Proposals from this list alone are proposed by the list itself (`agentgateway v1.8.1 built-in price list`, actor kind
  `source`).

agentgateway's rates per million tokens become the rate kinds of the same meaning (`input` →
`input_text`, `cacheRead` → `cache_read`, `cacheWrite` → `cache_write`, `inputAudio`,
`outputAudio`, `reasoning`, `output`), `perAudioMinute` becomes `audio_seconds` (divided by 60),
and each tier becomes rates under a condition (`serviceTier` → `service_tier`, `contextOver: n` →
`min_input_tokens: n + 1`). Fields with no rate kind (the 1-hour cache write rate, per-page rates)
are left out. The answer lists the proposals made and, for every other route, why none was:
`priced`, `proposal_pending`, `not_in_catalog`, `no_rates` or `unreadable_rates`. Importing
again adds nothing for routes already priced or with a pending proposal. Upstream provider names
in the registry are lowercase letters, digits, `_` and `-`, so the list's providers with a dot in
their name (`aws.bedrock`, `gcp.gemini`, ...) are not matched.

### Trusted price sources

A trusted price source is an upstream provider's published price list, read on a schedule, whose
prices are saved as new versions of that provider's routes without review
([`src/sources.rs`](src/sources.rs), [`src/admin/sources.rs`](src/admin/sources.rs)). This
release has one kind: **OpenRouter's model listing** (`GET /api/v1/models`, public, no credential),
trusted only for provider routes whose upstream provider is `openrouter`. Its prices never set the
price of the same model from its maker or another vendor; a trigger in the database refuses a
version a source saved for a route of another provider. Each source is named in the settings
(`[price_sources.<name>]`, see [Settings](#settings)); a deployment without one reads nothing.

- **Schedule.** Every instance looks for due runs every second. A run is claimed in the
  database, so each due time is run by exactly one instance. A run that does not finish within
  five minutes (an instance that stopped mid-run) is taken over by the next claim and recorded as
  `abandoned`; anything the stopped run had not saved is not applied. A new source runs at once.
- **Mapping.** A route's entry is the one whose `id` is the route's upstream model name. The
  listing gives US dollars per token, stored per million tokens: `prompt` → `input_text`,
  `completion` → `output`, `input_cache_read` → `cache_read`, `input_cache_write` → `cache_write`,
  `internal_reasoning` → `reasoning`, `audio` → `input_audio`, `audio_output` → `output_audio`,
  `image_output` → `output_image`; and per unit: `request` → `requests`, `web_search` →
  `web_searches`. `prompt` and `completion` must be given. Every known field given is applied,
  zero included (free), except a zero `internal_reasoning`: OpenRouter writes that for models
  that bill reasoning tokens as output, and a zero reasoning rate would make them free. Each
  `overrides` entry whose only condition is `min_prompt_tokens: n` becomes rates for
  `{"min_input_tokens": n + 1}` (OpenRouter applies it above `n`), mapped like the base prices;
  an entry that prices a kind already priced above the same threshold is not applied. Fields with a price the
  mapping does not know (such as `image`, per input image, and 1-hour cache writes), a discount,
  and overrides with any other condition (such as a time window) are listed in the run's
  `not_mapped` and never applied. An entry with no price of its own (`-1`, as routers such as
  `openrouter/auto` list) applies nothing to its route.
- **Applying.** Every version a run saves takes effect at one time: two seconds after the run
  starts saving, plus a quarter of a second for each of the source's routes, so a run with many
  changes commits before they apply. When a route's mapped rates differ from its version in
  effect at that time (a version scheduled for later is not compared), a new version is saved.
  Each has `set_by` the source's
  name, actor kind `source`, source kind `provider_list`, the listing's address, when it was read,
  and the SHA-256 digest of the entry's `id` and `pricing` (whose text the run keeps). It is in the
  change history under the source, through the interface `source_job`, and supersedes the route's
  pending proposals like any new version. Everything a run applies is saved in one transaction
  with its record, with the source's routes locked first; a run that would take so long that its
  first prices could apply before it commits applies nothing and fails. A price saved or approved by hand for such a route is replaced by the next run
  when it differs from the listing.
- **Failures.** A listing that cannot be reached, answers other than 2xx (redirects are not
  followed), takes over a minute, is over 64 MiB, is not a JSON object with a `data` array, or
  has an entry for one of the source's routes whose prices, base or long-prompt, cannot be read
  fails the run, naming those routes, and nothing is applied. A route of an approved model that the listing no longer has is flagged as
  dropped. Either way, routes keep their last price.
- **Health.** `GET /api/v1/price-sources` shows each source with when it last succeeded (read
  and applied its list with every served route listed) and failed, its last error, how many
  routes of its provider there are, its last finished run, and its standing: `inactive` when the
  settings no longer name it (an instance starting without it retires it, and its run under way
  is abandoned), `failing` when that run failed, `routes_dropped` when it no longer lists a route
  of an approved model, `not_run_yet`, or `ok`. `GET /api/v1/price-source-runs` lists every run,
  newest first, with what it read, the versions it saved (`changed`), how many routes were
  `unchanged`, what it could not map, and the routes dropped. Every instance exports
  `companion_price_source_last_success_timestamp` for each active source from the database (zero
  until it first succeeds).
- The listing gives one price per model: OpenRouter's top provider's at the time it is read. A
  model whose price follows a time window has the window's price of the moment each run reads it.

### Usage without a price

Usage that has no route, no price in effect, or no rate for its part is served like any other
request: the check never refuses a model for a missing price.

- Each such part is recorded in `unpriced_usage` with the request id, model, server label,
  route (if any), usage kind, quantity and reason: `no_route`, `no_price`, `no_rate`, or
  `inconsistent_counts`. The request's charge has a cost of zero for that part. A warning is
  logged, and `companion_unpriced_usage_total` counts it by usage kind and reason.
- It is never charged later: a price added afterwards applies only from its effective time, and
  a report delivered again charges nothing more.
- The model's reads show a completeness warning for a route without a price or without a rate
  its expected usage needs (see [The price catalog](#the-price-catalog)), so it can be priced
  before it is used.
- `GET /api/v1/unpriced-usage` (and the MCP tool `list_unpriced_usage`) lists it newest first,
  with its reason, route and model, filtered by `reason`, `model`, `route_id` or `usage_kind`,
  one page at a time: pass a page's `next_cursor` as `cursor` for the next.

agentgateway's own model catalog (`config.modelCatalog` in its configuration) is not read by the
companion service and does not change what is charged.

### Reconciliation

The reconciliation ([`src/reconcile.rs`](src/reconcile.rs)) compares the usage counts the
companion recorded with agentgateway's own request and token counters, to find usage reports that
were lost on the way or recorded twice. agentgateway observes every finished request's token
counts in its histogram `agentgateway_gen_ai_client_token_usage`, one series per token type
(`input`, `output`, `input_cache_read`, `input_cache_write`), read from the metrics port (15020)
of every gateway in `[reconciliation] gateways`. Each charge records the token counts its report
gave (`charges.reported_*`). For the same requests, the histogram's sum of each token type equals
the recorded sum, and the number of successful model calls matches the number of
charges with a request count. For this comparison, give model routes names starting with
`group-` as in the example and reserve that prefix for model routes. A route may also use the exact name of a group with approved models. The companion reads
`agentgateway_requests_total` for POST requests with a 2xx status on those routes, including
calls with no token counts, such as speech and KServe inference. Dollars are not compared: the companion prices usage itself, and agentgateway's cost
figure is neither read nor compared. The OpenTelemetry Collector's disk-backed queue, which keeps
records through a collector or companion restart and retries them until the companion service
accepts them, is what guards against losses in the first place; the reconciliation shows whether
it worked.

Both sides are dated by completion: the histogram grows when a request finishes, and a charge is
recorded (`charges.charged_at`) when its report arrives a moment later.

- Every `interval_seconds` it reads every gateway's series and records the interval since the
  last reading with how much each counter grew in it (a reading that fails makes the next interval
  cover the gap).
- Each round compares the intervals that ended at least `settle_seconds` ago and within the last
  `horizon_seconds`, counter by counter (`reports`, `input_tokens`, `output_tokens`,
  `cache_read_tokens`, `cache_write_tokens`): what the counters grew by in them minus what the
  ledger recorded in them. Positive is a **shortfall** (reports lost or late); negative an
  **excess** (the companion recorded more than agentgateway counted, such as one report's usage
  recorded twice). A report delivered twice is charged once, so it raises nothing.
- Differences add up over the whole horizon, so many small losses raise the alert once together
  they pass the tolerance, newer traffic recorded correctly does not hide older losses, and nothing
  is forgotten until it is older than the horizon. `horizon_seconds` must be at least twice
  `settle_seconds` plus two intervals (the settings are refused otherwise): a loss is compared
  once its interval is `settle_seconds` old and must then last `settle_seconds` more to raise the
  alert, so it must still be within the horizon by then. Intervals leave the horizon by their end
  time.
- Each round reads the counters first and only then takes the time that ends the interval, so a
  request the counters include finished before that boundary, and its charge is never dated
  before the interval its count is in.
- The alert is raised once a difference has stayed beyond its tolerance (`tolerance_reports` for
  the report count, `tolerance_tokens` for each token count, both 0 by default) for
  `settle_seconds`, and cleared when every difference is back within it; an error is logged when
  it is raised and an info line when it clears.
- **Gateway restarts.** agentgateway 1.8.1 exposes no process start time. A series that went down
  or disappeared marks a restart, after which what the old process counted since the last reading
  is unknown. Such an interval is left out on both sides (its counter growth and the charges
  recorded in it), logged, and counted in
  `companion_reconciliation_intervals_not_compared_total`. A restart after which every series the
  old process had has already grown past its old value by the next reading is not recognised;
  short intervals make that unlikely.
- **The remaining limit.** A report is charged a moment after its request is counted, so at each
  end of the compared time, and around an interval left out, up to one report delay's worth of
  traffic is on one side only. With steady traffic the ends cancel; when traffic changes, the
  difference can move by that much for a while. On a busy deployment, set the tolerances above
  one report delay's worth of traffic.
- Every instance makes the same comparison, from when it started, and shows its latest result in
  the [system health](#system-health) view and the metrics below. List every agentgateway
  instance: one left out shows as an excess. The ledger side is one indexed sum over the
  horizon's charges each round; shorten `horizon_seconds` if that is too much.


### System health

The field `rollup_lag_seconds` gives the age in seconds of the oldest charge still waiting
for spending totals. An empty queue reports zero.

The `price_sources` list gives the name, standing and running flag of each trusted price source.

`GET /api/v1/health` (and the MCP tool `show_system_health`) shows every companion instance seen
in the last day ([`src/health.rs`](src/health.rs), [`src/admin/health.rs`](src/admin/health.rs)).
Every instance writes its own row of `companion_instances` every five seconds; any instance
answers for all of them. For each instance:

- its id (new at every start), host name (`HOSTNAME`), version, when it started and was last
  seen, and `up`: seen within the last 15 seconds. An instance that stops removes its row; a row
  not seen for a day is removed.
- `usage_reports`: when it last charged usage reports, and the usage report delay: from the time
  agentgateway wrote the oldest newly charged report of an export to the moment this instance charged it, the
  latest and the largest in the last five minutes. It includes time spent in the collector's
  queue, and depends on the gateway's and the companion's clocks agreeing.
- `reconciliation`: its latest [reconciliation](#reconciliation) round, when `[reconciliation]`
  is set: the compared time, each counter's counted and recorded totals with the shortfall or
  excess, whether the alert is raised, and how many intervals a gateway restart left out.
- `jobs`: when reading changed data into memory (`reload_data`) and the reconciliation last
  started, succeeded and failed, with the last error.

The view also gives when the newest charge was recorded, at any instance.

## Database migrations

Migrations are numbered SQL files in [`src/migrations/`](src/migrations/), built into the
binary. At startup the service applies, in one transaction, every migration the database has not
seen yet, and records each in `schema_migrations` with a SHA-256 checksum of its text. Running
again applies nothing. A Postgres advisory lock makes instances that start at the same time take
turns; the transaction runs at read committed whatever the database's default, so an instance
that waited sees what the one before it recorded. Startup stops if an applied migration's text has changed, or if the database has a migration this
version does not know (it was migrated by a newer version).

Plain SQL files are used rather than a migration library because the service needs only a
handful of migrations, Postgres runs schema changes inside transactions, and this needs no
dependency beyond the database client the service already uses.

**Indexes on large tables are built after startup.** A plain `CREATE INDEX` on a table as large
as `audit_log` would stop audit records from being written until it finished, and so refuse
requests. Such an index is an index step instead (`INDEXES` in
[`src/migrations.rs`](src/migrations.rs)), built with `CREATE INDEX CONCURRENTLY`, which lets
writes go on, once the migrations are applied and while the service already answers checks.
Readiness does not wait for it; until it is built, the reads that would use it are slower. One
instance builds at a time, holding a Postgres advisory lock; an instance that finds the lock
taken leaves the work to the one holding it. Each built index is recorded in `schema_migrations`
like a migration, under the same rules for changed text and newer databases. A build that fails
or is interrupted (for example by a stop) leaves an unusable index that the next start drops and
builds again; the log says `could not build an index` with the reason. An index build on a
large table can take hours; it waits for transactions already open on the table to finish
first.

## Data held in memory

Each instance holds some data in memory so that checks never wait for the database for it: the
model registry's models, with their groups and status, the price catalog, and the admin
interface's role mappings. The `data_revisions` table has one row per area of such
data, with a number that every transaction changing the area raises. Every instance reads that
table every half second (one small query) and reads an area again when its number has moved, so
a change made through any instance applies at every instance within about a second, with no
restart ([`src/revisions.rs`](src/revisions.rs)). If the database cannot be read, an instance
keeps what it last read and logs `could not read the data revisions` once until reading works
again. [API keys](#api-keys) are not held in memory: each look-up reads the database. Their
changes raise a number of their own all the same, for anything that does keep them.

## Restarting and upgrading

agentgateway refuses every request whose check cannot be made. Run at least two instances behind
agentgateway's [check relay](../../examples/agentgateway/README.md#the-check-relay), as the
Compose stack does (`companion-1` and `companion-2`), and follow three rules:

1. **Restart or update one instance at a time.** Wait until it is healthy (`/readyz` answers 200)
   and about 10 seconds more before the next: the relay leaves out an instance whose connection
   failed for 2 seconds. [Operating the
   stack](../../docs/operating.md#restarting-or-upgrading-the-companion-service) has the commands
   for the Compose stack.

   A rolling restart is meant to refuse no model request except an upload larger than the relay's
   retry buffer that lands on the instance being stopped
   (`compose::rolling::a_rolling_restart_refuses_no_request` tests this under steady traffic).
   The MCP gateway sends its checks through the same relay, so a restart is meant to refuse no
   tool call or tool list either. An instance that crashes while it holds a check may already have
   recorded it; the check is then tried on the other instance, and the audit log can hold two
   records for one request.
2. **Migrations only add tables or columns.** An older instance still running keeps working, and
   a restarted older instance refuses to start against the newer schema, so finish the roll.
3. **A release whose migration changes or removes something says "stop all instances" in its
   release notes**, and is upgraded that way.

**Upgrading from 1.x is not a rolling restart.** API keys move from the gateway files to the
companion, so the companion, the gateway files, and the policy service with its schema and rules
change together, and requests are refused while the companion and a gateway file are of different
versions. Stop every companion instance, make all the changes, then start them. Stopping all of
them also keeps an old instance that is importing budgets from holding up the database upgrade.
Remove `mcp_api_keys` from the settings file, which the new release does not accept. Then follow
[Upgrading the model gateway from 1.x](../../examples/agentgateway/README.md#upgrading-the-model-gateway-from-1x) and
[the MCP listener's steps](../../examples/agentgateway/README.md#mcp-listener).

During a roll both versions read the same settings file, so it must be one both accept. A file
with a `[prices]` or `[realtime]` section is not accepted by this release: remove them, and use
`[live_voice]` for live voice, before the roll. The one
exception is `mode = "require"` for [tool reviews](#review-mcp-tool-definitions): to keep strict
review, add it before the roll that brings review modes, or pending tools become usable.

Upgrade from 1.1 or earlier while nobody is reading admin reports. Otherwise MCP requests, and under
heavy load model requests too, can be refused until the report ends, after 10 seconds at most.

## HTTP endpoints

| Path | Answer |
|---|---|
| `GET /healthz` | 200 while the process runs. |
| `GET /readyz` | 200 once migrations are applied, Postgres answers within a second, and audit records can be written; 503 with the reason otherwise. |
| `GET /metrics` | Prometheus metrics. |
| `GET /v1/models`, `GET /models` | The model list (see [The model list](#the-model-list)); other methods get 405 and use up their request id. |
| `GET /v2`, `GET /v2/health/live`, `GET /v2/health/ready` | KServe's server-level paths, for the whole deployment, once the request's gateway check is found by its request id (claimed once, within 10 seconds, as for the model list; 403 otherwise): the server metadata (`{"name": "agentgateway-plus-plugins", "version": ..., "extensions": []}`), `{"live": true}`, and `{"ready": true}` while the service is ready to check requests (503 and `{"ready": false}` otherwise). Other methods get 405 and use up their request id. Whether one model's servers are ready is `/v2/models/{name}/ready`, which goes to the model's server group. |
| `/budgets/...` | 501: not built. Read budgets through [the admin interface](#the-admin-interface). |

The admin interface is on a port of its own; see [The admin interface](#the-admin-interface).

## The admin interface

With `admin.resource` set (an `[admin]` section or `COMPANION_ADMIN_RESOURCE`), the service serves an HTTP JSON API for budgets,
users, teams, organizations, the model registry, and the price catalog on `admin.listen` (127.0.0.1:9200 by default), described in
OpenAPI at `/api/v1/openapi.json` ([`src/admin/openapi.json`](src/admin/openapi.json)), the
[dashboard](#dashboard) at `/`, and the same operations as tools of an
MCP interface for agents at `/mcp` (see [Agents and the MCP interface](#agents-and-the-mcp-interface)). It is not agentgateway's admin port
(15000, kept on localhost). The example uses a dedicated listener on port 9200 to forward
requests to both companion instances. The companion verifies sessions and tokens itself.

**Signing in.**

The admin API requires an access token of an identity provider as `Authorization: Bearer <token>`,
an [API key](#signing-in-with-an-api-key) with admin access, or a browser session. The service
[verifies each token](src/admin/auth.rs). The issuer must appear in `admin.issuers`. The service looks up the signing key by `kid` from `jwks_url`, checks the signature with the matching RSA, elliptic-curve, or Ed25519 algorithm, and rejects shared-secret algorithms. The `iss` claim must match the issuer. The `aud` claim must include the admin URL or one of its issuer-specific aliases, and must not include the model URL, its aliases or the MCP URL. An audience you list for both the admin API and MCP works for both. Every token must include `exp`, remain unexpired, and have reached `nbf` when present, allowing 30 seconds for clock skew. Token type rules from `sign_in.issuers` apply, defaulting to `at+jwt` and `application/at+jwt`. The user claim (`sign_in.claims.user`) identifies the admin as `issuer#user`. Only claim values listed in the role mappings grant a role (see [Role mappings](#role-mappings)). An **admin** can read and change settings, and a **viewer** can only read. A **finance viewer** reads spending and prices of everyone. A **team lead** reads the spending, budgets, requests and refusals of its teams only. A **developer** reads only their own usage. A person may hold several roles and holds the permissions of each. A token a mapping marks as an **agent**'s holds the permission sets granted to that agent (see [Agents and the MCP interface](#agents-and-the-mcp-interface)).

- **Permissions.** Every operation needs one permission, named in the table below and in the
  OpenAPI document (`x-permission`). The viewer role holds only the read permissions (`read`,
  `read_access`, `read_health`, `read_spending`, `read_prices`, `read_own_usage`, `read_identity`). The finance viewer holds
  `read_spending`, `read_prices` and `read_identity`. The team lead holds `read` and
  `read_spending` over its teams only. Every human role holds `read_identity`. The developer also holds
  `read_own_usage`. The admin role holds every permission (`read`, `read_access`, `read_health`, `propose_prices`, `manage_budgets`,
  `remove_budgets`, `manage_models`, `remove_models`, `approve_models`, `approve_prices`,
  `set_prices`, `block_callers`, `manage_keys`, `review_tool_definitions`,
  `manage_tool_review_modes`, `manage_role_mappings`, `manage_agents`, and the read permissions
  above).
- **Team scope.** A permission held over teams only reaches the operations the OpenAPI document
  marks `x-team-scoped` (budgets, requests, decisions and spending), and only the data of those
  teams: a list holds only their rows, and naming another team, another kind of budget owner, a
  user with no retained records in those teams who is not a key now in one of them, or a request
  with a decision of another team is refused with 403. Every other operation is
  refused with 403.
- No valid token: 401 with `WWW-Authenticate: Bearer`. A valid token without a listed claim, or
  whose role (or agent's permission sets) does not hold the operation's permission (a viewer on
  any change): 403. Both are decided before anything else in the request is read.
- Signing keys are fetched over https (TLS with rustls, checking certificates against the
  operating system's trusted ones). A `jwks_url` that is plain http is refused, because anyone
  who could change the keys on the way could sign admin tokens of their own, unless the issuer
  sets `allow_insecure_http_for_demo = true`: for a local demo only (the Compose stack's Keycloak
  serves plain http), and warned about in the log at every start. Keys are cached per issuer, fetched again after 15 minutes or when a
  token names a key not yet seen (at most once a minute), without following redirects. A key set the issuer answers with replaces the cached
  keys, even when it holds no usable key, so a key the issuer withdraws stops being trusted at
  the next fetch. Only when a fetch fails (no answer, an HTTP error, or a body that is not a key
  set) are the keys of the last successful fetch used, for up to an hour; past that, or with no
  successful fetch yet, tokens are refused with 503, because the service cannot tell a valid one
  from an invalid one. Tokens are never logged or stored.

**What admins can do.** Every path below is under `/api/v1`.

| Method and path | Permission | What it does |
|---|---|---|
| `GET /me` | `read_identity` | Who is signed in, with their roles (`role` is the first), a team lead's teams, and an agent's permissions. |
| `GET /overview` | `read` | How many users, teams, organizations, and budgets there are, and how many are blocked. |
| `GET /users`, `/teams`, `/organizations` | `read` | List records by id, with `search` (part of the id, ignoring case), `after`, and `limit`. |
| `GET /users/{id}`, `/teams/{id}`, `/organizations/{id}` | `read` | One record, with its budgets and their spending. Ids are percent-encoded (`issuer#subject` for a user). |
| `POST /users/{id}/block`, `/unblock`; `POST /teams/{id}/block`, `/unblock` | `block_callers` | Send `{"version": 1}` with the version read from the user or team. A stale version returns 409. A blocked one's next request is refused with 403. A key is blocked here as a user; one with admin access only by a full admin. |
| `GET /keys` | `read` | The [API keys](#api-keys), by id, with `search`, `after`, and `limit`. No secret is shown. |
| `GET /keys/{name}` | `read` | One key, with its budgets and their spending. |
| `POST /keys` | `manage_keys` | Create a key. The answer holds its `secret`, this once. |
| `PATCH /keys/{name}` | `manage_keys` | Change the key's team, organization, roles, expiry, model and tool access, dashboard role or permission sets: `{"version": 1, "team": "blue"}`. A field left out stays; `null` clears one that can be empty. |
| `POST /keys/{name}/secret` | `manage_keys` | Give the key a new secret: `{"version": 1}`, or with `old_secret_ends_at` to let the old one work until then. The answer holds the new `secret`, this once. |
| `POST /keys/{name}/revoke` | `manage_keys` | Revoke the key for good: `{"version": 1}`. |
| `POST /teams` | `manage_keys` | Create a team before anyone uses it: `{"id": "blue"}`. It receives the default budgets of a new team; 409 if it exists. |
| `GET /budgets` | `read` | Budgets with their spending in the current period: `spent`, `remaining`, `period_start`, and `resets_at`; filter by `owner` (`user`, `team`, `organization`) and `owner_id`. A team lead sees its teams' budgets. |
| `POST /budgets` | `manage_budgets` | Add a budget for a named owner, written as in the settings file (`owner`, `id`, `period`, `limit`, and for a custom period `length` and `start`). One owner may have several budgets with different periods; a second with the same periods is refused with 409. An owner not seen yet is created as on its first request, with the default budgets of its kind (recorded as `user.create`, `team.create`, or `organization.create`); if one of those has the same periods as the new budget, it takes the new budget's limit instead. A key is not created this way: a budget for a key that does not exist is refused with 404. Answers with the budget as written, without spending. |
| `GET /budgets/{id}` | `read` | One budget with its spending. |
| `PATCH /budgets/{id}` | `manage_budgets` | Change the limit: `{"version": 1, "limit": "7.50"}`. Answers with the budget as written. |
| `DELETE /budgets/{id}?version=1` | `remove_budgets` | Remove a budget and its spending. |
| `GET /default-budgets` | `read` | The budgets every new user, team, or organization receives. |
| `POST /default-budgets`, `PATCH /default-budgets/{id}` | `manage_budgets` | Add or change one; records created from then on receive the defaults as they are then. |
| `DELETE /default-budgets/{id}` | `remove_budgets` | Remove one; records created from then on no longer receive it. |
| `GET /requests?user=` or `?team=` | `read` | Recent model and MCP requests for a caller, newest first. Each request lists the start time, outcome, and last decision when available. Model requests also show the model, gateway check, and cost once charged. |
| `GET /decisions?request_id=` | `read` | All audit decisions for one request with retained charges and price versions. Use `user` or `team` instead to view decisions for the latest requests from a caller. For MCP, `action` holds the method. A tool call lists the server, tool, and policy version when recorded. |
| `GET /decisions?view=decisions` | `read` | Search decisions by `user`, `team`, `model`, `server`, `tool`, `outcome` (allowed or refused), `reason`, `from` (inclusive) and `until` (exclusive), in Unix seconds. Page with `before` and `limit`. Use `view=refusals` for totals by UTC day and reason. Team leads see their teams only. |
| `GET /tool-access?user=&server=&tool=` | `read` | Why a caller does or does not see one MCP tool: whether they are blocked, what the policy says, and whether review withholds the tool. It asks the same questions as a tool list, and records nothing. For a person it takes the team and roles of their latest MCP request, so a change at the identity provider shows here only after their next one. For a key, named by its id such as `key:ticket-bot`, it takes the key's record as it is now, so a key that was never used can be asked about too. A key that is revoked, has expired, is blocked or may not use tools is said to be so. Not for team leads. |
| `GET /tool-reviews` | `read` | Lists pending reviews, newest first. Filter by `server`, or use `state=rejected` for rejected tools. Page with `before` and `limit`. With `server`, `pending_set` identifies everything pending for it. |
| `GET /tool-reviews/{id}` | `read` | Returns the current definition and the last approved definition for comparison. |
| `POST /tool-reviews/{id}/approve`, `/reject` | `review_tool_definitions` | Approves or rejects a pending definition. To reverse a decision, send the `version` you saw: `{"version": 2}`. Returns 409 if the review changed since. |
| `POST /tool-reviews/approve-pending` | `review_tool_definitions` | Approves everything pending for a server: `{"server": "docs", "pending_set": "..."}`. Returns 409, and changes nothing, if the pending definitions are not the ones shown. |
| `GET /tool-review-modes` | `read` | The `version` of the modes, the deployment's review mode, each server's, where each comes from, how many tools are pending, approved and rejected, and the `pending_set` of each server. |
| `PATCH /tool-review-modes` | `manage_tool_review_modes` | Changes a mode: `{"mode": "require", "version": "..."}` for the deployment, with `"server": "docs"` for one server. `inherit` returns to the settings file's. `version` is required: the one `GET` showed. Returns 409 if any mode has changed since. |
| `GET /model-groups` | `read` | Every model group, with its description and version. |
| `POST /model-groups` | `manage_models` | Add a group: `{"name": "group-b", "description": "..."}`. It also needs its route in agentgateway's configuration. |
| `PATCH /model-groups/{name}` | `manage_models` | Change a group's description: `{"version": 1, "description": "..."}`. |
| `DELETE /model-groups/{name}?version=1` | `remove_models` | Remove a group with no models. |
| `GET /models` | `read` | Models with their status, group, expected usage kinds, who proposed them, and their provider routes with each route's price now (`price`), by name, and an approved model's completeness warnings (`price_warnings`, see [The price catalog](#the-price-catalog)); filter by `status`, page with `after` and `limit`. |
| `GET /models/{name}` | `read` | One model. Names are percent-encoded (`/` as `%2F`). |
| `POST /models` | `manage_models` | Propose a model in an existing group: `{"name": "model-c", "group": "group-a", "usage_kinds": ["input_text", "output"]}`. It is refused at the gateway until approved. |
| `PATCH /models/{name}` | `manage_models` | Move a model to another group, or change its usage kinds: `{"version": 2, "group": "group-b"}`. |
| `POST /models/{name}/approve`, `/disable` | `approve_models` | Approve a model, so every instance serves it within about a second, or disable it: `{"version": 1}`. |
| `POST /models/{name}/routes` | `manage_models` | Add a provider route: `{"server_label": "general-primary", "upstream_provider": "openai", "upstream_model": "gpt-4o"}` (the upstream model defaults to the model's name). |
| `DELETE /provider-routes/{id}?version=1` | `remove_models` | Remove a provider route. A route with prices is kept, with its price history (409). |
| `GET /rate-kinds` | `read_prices` | The kinds of usage a price can have a rate for, each with its unit. |
| `GET /prices` | `read_prices` | Every provider route, by id, with its price version in effect now, or at `at` (a time in RFC 3339 such as `2026-06-01T00:00:00Z`, for the price on a past date), or null; filter by `model`, page with `after` and `limit`. Each version shows its rates, effective time, who set it and its source. |
| `GET /scheduled-prices` | `read_prices` | Price versions whose effective time has not come yet, soonest first. |
| `GET /provider-routes/{id}/prices` | `read_prices` | A route's price history: every version, latest effective time first, each `scheduled`, `in_effect` or `superseded`. |
| `POST /provider-routes/{id}/prices` | `set_prices` | Save a new price version directly: `{"based_on": 12, "effective_at": "2027-01-01T00:00:00Z", "rates": [{"kind": "input_text", "rate": "2.50"}, {"kind": "input_text", "rate": "5.00", "condition": {"service_tier": "priority"}}, {"kind": "output", "rate": "10.00"}], "source": {"kind": "pricing_page", "url": "https://...", "read_at": "...", "evidence_sha256": "..."}}`. `based_on` is the id of the route's most recently saved version as read (left out when it has none); a stale one is refused with 409. Leave out `effective_at` to apply in two seconds, and `source` for a person. |
| `/price-proposals...`, `/price-proposal-approvals`, `/price-proposal-imports` | `read`, `propose_prices`, `approve_prices` | Propose, review and decide prices, and import price lists (see [Price proposals](#price-proposals)). |
| `GET /unpriced-usage` | `read` | Usage that could not be priced, newest first, with its reason, route and model (see [Usage without a price](#usage-without-a-price)); filter by `reason`, `model`, `route_id` and `usage_kind`, page with `cursor` (the previous page's `next_cursor`) and `limit`. |
| `GET /health` | `read_health` | The [system health](#system-health): every companion instance, how late usage reports arrive, the reconciliation of report counts, and background jobs. |
| `GET /price-sources` | `read_prices` | The [trusted price sources](#trusted-price-sources), each with its settings, health and last finished run. |
| `GET /price-source-runs` | `read_prices` | The sources' runs, newest first, with what each read, the versions it saved, what it could not map and the routes it dropped; filter by `source`, page with `before` and `limit`. |
| `GET /unregistered-models`, `GET /unrouted-labels` | `read` | The drift lists (see [Model groups](#model-groups)), most recent first, up to `limit`. |
| `GET /role-mappings` | `read_access` | Which claim values grant which role (see [Role mappings](#role-mappings)). |
| `POST /role-mappings` | `manage_role_mappings` | Add one: `{"issuer": "https://issuer.example", "claim": "roles", "value": "gateway-admin", "role": "admin"}`. The same mapping twice is refused with 409. |
| `DELETE /role-mappings/{id}` | `manage_role_mappings` | Remove one. |
| `GET /agents` | `read_access` | The agents that have signed in, with the permission sets granted to each (see [Agents and the MCP interface](#agents-and-the-mcp-interface)). |
| `PATCH /agents/{id}` | `manage_agents` | Replace an agent's permission sets: `{"version": 1, "permission_sets": ["read", "manage_budgets"]}`. A stale version is refused with 409, a set agents may not hold with 400. Applies from the agent's next request. |
| `GET /changes` | `read` | The record of admin changes, newest first; filter by `admin`, `actor_kind`, `action`, `target_kind`, `target_id`, `from` and `until` (Unix seconds). |
| `GET /export` | `read` | Every default budget and budget as a budget file; refused with 422 (`too_large`) beyond what one file may hold. |
| `GET /spending` | `read_spending` | Spending totals by `period` (`hour`, `day` (the default), `week` or `month`) and the dimensions in `by` (comma-separated: `user`, `team`, `organization`, `model`, `route`, `group`), from `from` (the start of this month by default) to before `to`; filter by any dimension; `usage=true` adds the quantities by usage kind, priced and unpriced. Rows page with `after` (the answer's `next_after`) and `limit`; `totals` covers the whole report. See [Spending](#spending). |
| `GET /spending/export` | `read_spending` | The same report as CSV, up to 100,000 rows at once (422 beyond). For a larger report export each page using the same `limit` and `after` as that page. |
| `GET /spending/requests` | `read_spending` | The charged requests behind a figure (use `missing=route,user` for a group with neither route nor user), newest first, within the detail window, each with its priced items and unpriced usage; the same filters with `from` and `to`, paged with `before` and `limit`. |
| `GET /my/spending`, `/my/spending/export` | `read_own_usage` | The signed-in person's own spending report and its CSV, with the same parameters except `user`, `team` and `organization`. |
| `GET /my/spending/requests` | `read_own_usage` | Charged requests behind one of the signed-in person’s figures, including route and group filters. |
| `GET /my/requests`, `/my/budgets` | `read_own_usage` | The signed-in person's own latest requests, and spending this period against their personal, team and organization budgets. |
| `GET /my/models` | `read_own_usage` | The policy-filtered model list of the signed-in person or key, and current prices; empty for a key without model access. |
| `GET /spending/months` | `read_spending` | Retained calendar month boundaries, newest first. The current month has an open end. |
| `GET /team-members?team=...` | `read` | The members of a team in scope: people seen on its requests, and the keys now assigned to it. Each has a warning for its own budgets, and a key has its `blocked`, `expires_at` and `revoked_at`. Page with `after` and `limit`. |
| `POST /import` | `remove_budgets` | Import a budget file (see below). |

A caller's request history counts whole requests per page. A tool list check (`mcp`) and response filtering (`mcp_list`) use separate request IDs. The filter logs one decision for the whole list, allowed when the list was answered. Filtering decisions by `server` also finds the lists that came from that server. Filtering by `tool` finds calls, because a list does not name its tools; releases up to 1.1 also recorded each listed tool, as `mcp_list`. To load the next page of that history, pass the first decision ID of the oldest request as `before`. In `view=decisions`, each page counts individual decisions instead. Pass its `next_before` as `before`. Records leave out tool arguments and results.

**Changes are safe to repeat.** Every change accepts an `Idempotency-Key` header: any text the
client chooses (1 to 255 printable ASCII characters without spaces, and not the secret of an API
key), the same for every attempt at one change. The key is claimed, and the answer stored, in the change's own transaction. A
repeat with the same key and the same request (method, path with query, and body) gets the first
answer, from either instance, and changes nothing; one that arrives while the first is still
running waits for it. The same key with a different request is refused with 422
(`idempotency_key_reused`). A change that is refused (for example with 409 for a stale version)
stores nothing, so its repeat is decided again. Keys belong to whoever sent them and are kept for
24 hours (`idempotency_keys`); an expired key is deleted when its sender next makes a change
with a key.

A budget, default budget, model group, model, or provider route answer includes its `version`,
which counts its changes. A new price version gives instead, as `based_on`, the id of the route's
latest version it read.
A change or removal must give the version it read, and is refused with 409 (with the target as it
is now) if it has changed since, so each change record says exactly what it replaced.

**Every change is recorded.** Each change is written to `admin_changes` in the same transaction
as the change itself, so no change is committed without its record: who made it (`issuer#user`),
what kind of actor they are (`person`, or `agent` for an agent's token), the interface
(`api` with a token, `dashboard` with a browser session, `mcp` through the MCP interface, with the
id of the tool call in `mcp_call`), the `Idempotency-Key` it was requested with, if any, when, the action (such as `budget.change`, `user.block`, or `price_version.create`), the target, and the target before and
after the change as JSON (empty before a creation and after a removal). A request that changes
nothing (blocking a blocked user, setting a limit to its current value) records nothing. Like the
audit log, the table only grows: the same trigger refuses every update, truncation, and removal
of a record younger than six months. `GET /changes` shows the records.

**Removing a budget and charging.** Charging locks the budgets it adds to against removal
until it commits. A removal in progress makes a charge wait and then skip the removed budget, so
it never fails the other charges of its batch; a limit change does not make charging wait.

**Changes apply at once.** The gateway check reads the blocked flags of the caller's user and team
on every request, and the server check reads every budget of the caller on every attempt. So a
budget or block change applies from the first check that starts after the API has answered, at
every instance; there is no delay to wait for. Role mapping and model registry changes are held
in memory and read again when their data revision moves (see
[Data held in memory](#data-held-in-memory)), so they apply at every instance within about a
second. A new
price version reaches every instance the same way, and applies at its effective time. No change
needs a restart. A request already allowed
at its gateway check is not stopped by a block (its retries and failovers continue), and a budget
change applies from its next server check.

**Budget files.** `GET /export` writes every budget as a file such as:

```json
{"format": "agentgateway-plus budgets 1",
 "time_zone": "UTC",
 "defaults": [{"owner": "user", "period": "hour", "limit": "0.50"}],
 "budgets": [{"owner": "team", "id": "ml-platform", "period": "day", "limit": "1.00"},
             {"owner": "team", "id": "blue", "period": "custom", "length": "21600s",
              "start": "2026-01-01T06:00:00Z", "limit": "2.00"}]}
```

Each entry is written as in the settings file. Custom starts are written with their offset from
UTC, so a start in an hour the clocks repeat names one moment and reads back exactly; a start
without an offset is read as local time in `time_zone` (the earlier moment of a repeated hour).
One file holds at most 10,000 entries and 16 MiB, on export and on import alike, so every export
can be imported again; with more budgets than that, the export is refused rather than written
in a form that could not be restored. An import of 10,000 entries takes about a minute and holds
up other budget changes meanwhile.
`POST /import` takes such a file and, in one transaction: gives each named owner's budget the
file's limit if the owner has a budget with the same periods, or adds it otherwise (budgets the
file does not name are kept); and, if the file has `defaults`, replaces the stored defaults with
them. Owners not seen yet are created without default budgets, so the file restores exactly the
budgets it lists, and each creation is recorded (`user.create`, `team.create`, or
`organization.create`). An owner whose first request is being recorded at the same time is
waited for; a default budget that request gave it, with the same periods as the file's, takes
the file's limit. Each change is recorded like the same change made by hand. A file with an
error, with two budgets of one owner and period, or with a budget for a key that does not exist,
is refused whole: create a deployment's keys before importing their budgets.

### API keys

An API key is an identity of its own, kept in `users` with the id `key:<name>` beside people
([`src/admin/keys.rs`](src/admin/keys.rs), [`src/keys.rs`](src/keys.rs)). Model requests accept a
key that has `model_access`, sent as `x-api-key` (see [The check pipeline](#the-check-pipeline)),
and MCP requests one that has `tool_access` (see [The MCP hook](#the-mcp-hook)). A key with a
dashboard role or permission sets [signs in to the admin interface](#signing-in-with-an-api-key).
Model servers whose access needs the caller's own token, through token exchange, refuse a key.

```sh
curl -X POST http://127.0.0.1:9200/api/v1/keys \
  -H "Authorization: Bearer $ADMIN_TOKEN" -H "Idempotency-Key: ci-pipeline-1" \
  -d '{"name": "ci-pipeline", "team": "blue", "budgets": [{"period": "day", "limit": "5.00"}]}'
```

| Field | Meaning | When left out |
|---|---|---|
| `name` | 1 to 128 ASCII letters, digits, `.`, `_` and `-`, other than `.` and `..`. It never changes and is never used again, also after the key is revoked. | Required |
| `team`, `organization` | Whose budgets the key's requests also count toward. One not seen yet is created, with the default budgets of its kind. | None |
| `roles` | Role names for access policies, as a token's claims give them. | None |
| `expires_at` | When the key stops working, such as `2027-01-01T00:00:00Z`. | Never |
| `model_access`, `tool_access` | What the key may reach. | Models yes, tools no |
| `dashboard_role` | `admin`, `viewer`, `finance_viewer`, `team_lead` or `developer`. | None |
| `permission_sets` | Limited admin permissions, as for [agents](#agents-and-the-mcp-interface). Not with `dashboard_role`. | None |
| `budgets` | The key's own budgets, at most 500, each a `period` and `limit`, and for a custom period `length` and `start`. Setting them needs `manage_budgets` as well. | The default budgets of a new user |

- **The secret** is `agwp_` followed by 64 hexadecimal digits (256 bits from the operating
  system's secure generator). Only its SHA-256 digest and its last four characters (`hint`) are
  stored, so it cannot be shown again. A request repeated with the same `Idempotency-Key` answers
  as the first did, with `secret_note` in place of the secret; the same name without it is
  refused with 409. Both say to replace the secret. The secret is in no log, error or change
  record.
- **A secret sent by mistake.** An admin request whose body holds a key's secret is refused, on
  every operation and also as a tool call, so it is not stored.
- **Replacing a secret** keeps the key's id, budgets and history. Every earlier secret stops at
  `old_secret_ends_at`, or at once without it, and never later than it was already going to.
  `replaced_secrets` lists those that still work.
- **Stopping a key.** Block it, and unblock it later, with `POST /users/{id}/block` and
  `/unblock` (`key%3Aci-pipeline`), giving the key's `block_version` as `version`. Revoke it to
  stop it for good: a revoked key cannot be changed or given a secret.
- **Admin access.** Only a full admin, a caller with the `admin` role, can create a key with a
  `dashboard_role` or `permission_sets`, or change, block or revoke one in any way. An agent is
  not a full admin, whatever permission sets it holds. A tool call's record keeps the tool's name
  and its arguments with every key secret removed, so one sent by mistake is not stored.
- **Versions.** A change states the key's `version` as read, and is refused with 409 if the key
  has changed since.
- **In the dashboard.** People and teams lists the keys and creates them. A key's page moves,
  limits and replaces it, changes its access, and blocks and revokes it. A key's organization is
  shown there and set only through the API.
- **History.** Changes are recorded as `key.create`, `key.change`, `key.secret_replace` and
  `key.revoke` with the target `user` and the key's id; a block as for any user.
- **Budgets** of an existing key are read and changed like any user's (`owner` `user`, its id).
  `budgets.initial` in the settings cannot name a key: a key's budget is set when it is created.

### Signing in with an API key

A deployment needs no identity provider to be administered. A key that was given a
`dashboard_role` or `permission_sets` signs in to the admin interface, alone or beside an
identity provider's sign-in.

**The first key.** Run the service's own binary with `--create-admin-key`, with the settings the
service uses (the same variables, settings file, or both); in the Compose stack:

```sh
docker compose exec companion-1 /usr/local/bin/companion --create-admin-key
```

It creates a key with the `admin` role and no model or tool access, records that in the change
history (`key.create` by `command-line`, interface `settings`), and writes the secret, and nothing
else, to standard output. It works against the configured database whether or not the service is
running; on a new database it first applies the migrations and the settings' budgets, as a
starting instance does. Each run makes another key, so a lost key never locks a deployment. A name
may be given (`--create-admin-key ops`). Keep the secret as you keep the database password:
whoever runs this command against the database administers the deployment. There is no default
key and no setup page.

**The dashboard.** Paste a key with a dashboard role into the sign-in page. That starts an
ordinary session (see [Browser sign-in](#browser-sign-in) for the cookie, the CSRF token and the
lifetimes): the browser keeps the session cookie and never the key. Without an identity provider
`/dashboard` shows the sign-in page; with one it goes to the provider, and the page with the key
field is at `/auth/sign-in`. A key that is unknown, revoked, blocked or expired, or has no
dashboard role, gets one and the same refusal. A sign-in form from another site is refused.

A key's session ends at both instances from the next request after the key is revoked, blocked or
expired, the secret that started it stops working, or its dashboard role is changed or removed,
and does not come back when the key is unblocked or given the role again. Other changes keep the
session, which holds what the key holds at each request. A session never lasts past an expiry the
key has had since it began, so giving a key a later expiry, or none, does not lengthen its
sessions: sign in again.

**Programs and agents** send the key as `Authorization: Bearer <key>` or in `x-api-key`, to the
admin API and to `/mcp`. A request that sends a key beside an
`Authorization` header or a second key is refused.

```sh
curl -s http://127.0.0.1:9200/api/v1/me -H "x-api-key: $ADMIN_KEY"
```

**What a key holds.**

- With a `dashboard_role`: what a person with that role holds, `team_lead` over the key's own team
  only, and nothing of any team if it has none. Changes are recorded under the key's id as a
  person's.
- With `permission_sets`: what an [agent](#agents-and-the-mcp-interface) with those sets holds.
  It cannot change role mappings or anyone's permissions, or create or change a key with admin
  access. Changes are recorded under the key's id as an agent's.
- With neither: nothing here, even if it may use models.

A key's `roles` are for access policies. They grant no admin access, not through the role mappings
either. A blocked team stops its members' requests to models and tools, not their administration,
for a key in the team as for a person in it: block the key itself to stop it.

**Without an identity provider**, give no `[[admin.issuers]]` and no `[[sign_in.admin_claims]]`
(a mapping for an issuer the admin interface does not accept is refused). The admin interface needs
only `admin.resource` (`COMPANION_ADMIN_RESOURCE`), its address. Browsers keep the session cookie
only from https, or from plain http at `localhost`, `127.0.0.1` or `[::1]`, and the sign-in page
asks for a key only over such a connection: it looks for the `Sec-Fetch-Site` header, which
browsers send over nothing else, so a proxy in front of the service must pass it on. Where people
open the interface at another address than `resource`, set it as `public_url` under
`[admin.browser_sign_in]`, which may also set the session lifetimes there:

```sh
COMPANION_ADMIN_RESOURCE=http://127.0.0.1:9200
```

### Dashboard

Open `/` or `/dashboard` at the public admin address and sign in with an identity provider (see
[browser sign-in](#browser-sign-in)) or an [API key](#signing-in-with-an-api-key). The dashboard uses the shared session and loads its scripts, fonts, icons and styles
from this address. Sign out ends the session at both instances.

- Overview shows this month's totals and warnings. For an administrator it first lists what a
  new deployment still needs: an approved model, a route and price for every approved model, and
  a key that may use models or MCP tools. The list is read from the records each time and goes
  away when all of it is done. A route without a price is served, but its use never counts against
  a budget.
- Spending lets you choose a retained month
  in the deployment time zone, change how totals are grouped, follow a value to its breakdown
  and download the filtered report as CSV. Finer intervals need their own retained totals.
- Budgets shows those closest to a limit first. Administrators can change limits and manage
  defaults, export settings as JSON or import a budget file. People and teams links spending,
  requests and refusals to a caller. Blocking takes effect on the next request.
- People and teams lists API keys, people, teams and organizations. Administrators create teams
  and keys there. The page of a person or key shows its own budgets and spending, with its team's
  budgets beside them. A key's page also changes it (see [API keys](#api-keys)) and says what a
  full admin key can do. A person's page says their team and role come from the identity
  provider; the team shown is that of their latest request. A new secret is shown once, in a
  dialog of its own that stays until you close it or leave the dashboard.
- Keys are shown as active, blocked, expired or revoked. Someone without a team is shown as
  "Personal"; a team really called that is written "Personal (team)". The dashboard does not take
  "Personal" as a team name you type.
- Team leads see their teams, the people observed in retained activity and the keys in those
  teams. A warning shows when a member's own budget reaches 80% without disclosing the limit or
  individual spending outside those teams.
- My usage shows the signed-in person's spending, recent decisions, applicable budgets and
  models visible to the model listing policy with current route prices. Supply the same
  team, organization and policy role claims on the dashboard ID token as on model access
  tokens. An identity provider that omits those claims cannot show the same policy view.
- Audit log searches decisions, counts refusals by day and opens a request's checks in
  order. Times are UTC. Team leads see only their own teams.
- Tool access tells administrators and viewers why a caller sees or does not see one MCP tool.
- Administrators and viewers can inspect the change history, tool definitions, access and
  health. Administrators can approve or reject a tool definition, approve everything pending for
  a server, reverse a decision, change the review mode, add or remove a role
  mapping and change an agent's permission sets. Treat tool definitions as untrusted text.
- System health shows the companion instances, report delays, reconciliation results,
  spending rollup lag and job status. A missing comparison does not confirm delivery.

### Spending

In the CSV exports the `team` column says `Personal` where there is no team; the JSON reports give
`null`. A team whose name is "Personal", in any case, is written with ` (team)` after it.

A report uses the requested periods for complete intervals. For partial weeks and months it
uses daily totals while they are retained, and for partial days it uses available hourly totals.
For a boundary inside a retained hour, only that partial hour uses individual charges already
included in the totals. This exception keeps the report, CSV and request list consistent.
The report starts no earlier than the oldest retained bucket at the requested level. If an
edge would split a historical bucket whose finer data has expired, both the report and CSV
return 400 with the boundary to use. For example, select whole calendar months once daily
totals have expired.
For example, a weekly report starting on the first of the current month includes that month's
share of the opening week. The request list accepts precise times within the detail window.

Every charge is added, by a job each instance runs every two seconds, to totals by hour, day,
week and month in the budgets' time zone, for every combination of user, team, organization,
model, provider route and model group (`spend_rollups`). The charge itself queues the request
in the same transaction (`rollup_queue`), and an instance claims queued requests so that no other
instance adds them too, so a charge shows in the reports within a few seconds and counts exactly
once. A request counts in the period in which it started, even when its usage report arrives
later. Totals equal the sum of the charges exactly.

Retention runs hourly on one instance at a time (an advisory lock decides which), with the
lengths in `[retention]`: each request's detail (`charges`, its items and unpriced usage) for 7
days, hourly totals for as long as the detail, daily totals for 14 months, weekly for 27 and
monthly for 38. A total is removed once its whole period is older than its retention, and never
changed before that, so removing detail leaves every kept total as it was. A request not yet
added to the totals is kept until it is.

After removing detail the service retains only the gateway decision's number until the audit
record expires, so a delayed retry cannot charge it again. If the time zone changes, totals
already made keep their old periods.

### Browser sign-in

With `issuer`, `client_id` and `display_name` under `[admin.browser_sign_in]`, people sign in to
the admin interface in a browser with the deployment's identity provider, using OpenID Connect's authorization code flow with PKCE,
completed on the server ([`src/admin/session.rs`](src/admin/session.rs)). Register the companion
at the provider as a confidential client with the redirect address `<public_url>/auth/callback`
and, if the provider asks for one, the address after signing out `<public_url>/auth/signed-out`;
its ID tokens must carry the user claim (`sign_in.claims.user`) and the claims the role mappings
read. By default the companion requests only `openid`. If the provider needs another scope
to include those claims, set `additional_scopes = ["profile"]` (or the scopes the provider
requires) under `[admin.browser_sign_in]`. This changes only browser sign-in.

Put the client secret in `COMPANION_SIGN_IN_CLIENT_SECRET`; the service does not start
without it. The provider's addresses are read from `<issuer>/.well-known/openid-configuration`
at each sign-in, and its ID tokens are verified with the keys of its `admin.issuers` entry, so
the provider must be listed there too; plain http is allowed only when that entry sets
`allow_insecure_http_for_demo`.

- **Signing in.** Opening `/dashboard` without a session sends the browser straight to the
  provider; a person already signed in there comes back without typing anything. The sign-in
  starts at either instance and may finish at the other. The companion exchanges the code for
  tokens with its client secret, verifies the ID token (issuer, audience, signature, nonce and
  expiry), keeps only its claims, and drops the access and refresh tokens unread. A sign-in page
  ("Sign in with `display_name`", and a field for an [API key](#signing-in-with-an-api-key))
  appears only when asked for at `/auth/sign-in`, after signing out, when the provider cannot be
  reached, and when a sign-in fails. The [dashboard](#dashboard) shows the pages available to the signed-in person's roles.
- **Sessions.** The browser gets only a cookie, `__Host-agwp_session`: 256 random bits,
  `HttpOnly`, `Secure`, `SameSite=Lax`, `Path=/`. The `sessions` table keeps its SHA-256 digest,
  never the value, so both instances share sessions and they survive restarts. A session ends
  after `idle_minutes` without use or `max_hours` after signing in. Roles are worked out on every
  request from the session's claims and the current role mappings, so a mapping change applies
  to people already signed in within about a second. A person whose claims change at the
  provider keeps the old ones until the session ends.
- **The API with a session.** Every operation in the table above also accepts the session
  cookie. A change made with it must carry the session's CSRF token in the `X-CSRF-Token` header
  (the page holds it) and an `Origin` equal to `public_url`; otherwise it is refused with 403
  (`csrf`). Requests with a token or a key do not use the cookie and need neither. Changes made
  with a session are recorded with the interface `dashboard`.
- **Signing out** (the Sign out button, `POST /auth/logout`) deletes the session, so it ends at
  both instances and clears the cookie. A session from the provider is then sent to its sign-out
  (`end_session_endpoint`), which returns it to the sign-in page; a key's session goes to that
  page directly.
- No token from the provider is put in a page, an address or the log. The session keeps only
  the claims a role mapping can match (text, or lists of text).
- `public_url` must be https, except at `localhost`, `127.0.0.1` or `[::1]` for a demo: browsers
  keep the Secure session cookie from plain http only there, so `--check` refuses any other
  http address.

### Role mappings

When upgrading, complete the rollout on every instance before granting a new role. An older
instance cannot read mappings with an unfamiliar role and keeps its previous grants, including
grants revoked since its last successful refresh. Confirm all instances have updated before
editing mappings.

Which claim values grant which role are data, in the `role_mappings` table: an issuer, a claim
name, a value (the claim's text, or one entry of its list), and a role (`admin`, `viewer`,
`finance_viewer`, `team_lead`, `developer`, or `agent`, which marks the token as an agent's; a
token any `agent` mapping matches is an agent even if a mapping for people matches too). A
`team_lead` mapping names its teams, either as a list (`"teams": ["blue", "green"]`) or as a claim
of the token that holds them (`"team_claim": "team"`, its text or list of texts); no other role
names teams. A person holds the role of every mapping that matches, and a team lead the teams of
all of them. The
settings' `sign_in.admin_claims` are written there at the first start with an admin interface;
after that the settings' list is ignored (the log says so at startup), and the role mappings are
changed through `/api/v1/role-mappings`, recorded like every other change. Every instance applies
a change within about a second. Removing the last admin mapping leaves nobody signed in at an
identity provider able to change mappings. An [API key with the admin role](#signing-in-with-an-api-key)
still can, so add the mapping back with it. If no such key exists, `--create-admin-key` makes one.

```sh
curl -s http://127.0.0.1:9200/api/v1/role-mappings -H "x-api-key: $ADMIN_KEY" \
  -H "content-type: application/json" \
  -d '{"issuer": "https://issuer.example.com", "claim": "roles", "value": "gateway-admin", "role": "admin"}'
```

Without access to the admin port, add it with SQL instead and raise the revision in the same
transaction, so the running instances read it:

```sql
BEGIN;
INSERT INTO role_mappings (issuer, claim, value, role)
  VALUES ('https://issuer.example.com', 'roles', 'gateway-admin', 'admin');
UPDATE data_revisions SET revision = revision + 1 WHERE area = 'role_mappings';
COMMIT;
```


**Where to run it.** Keep the admin port separate from model traffic and on a network only admins
reach. The example stack publishes it on 127.0.0.1 only (see `compose.yaml`); the admin interface
uses a small connection pool of its own (four connections, ten seconds per statement), so it can
never take the connections checks need. The price catalog every request is charged from is
managed here (see [Prices](#prices)).

### Agents and the MCP interface

Agents are programs, such as AI agents, that administer the gateway through an MCP interface the
companion serves at `/mcp` on the admin port ([`src/admin/mcp.rs`](src/admin/mcp.rs)), with the
permission sets a platform admin grants them ([`src/admin/agents.rs`](src/admin/agents.rs)).

By default, people can also use their admin access tokens at `/mcp`. Set
`mcp_agents_only = true` under `[admin]` to accept only tokens mapped to the `agent` role, and
keys with `permission_sets`, at this endpoint. People, and keys with a `dashboard_role`, then
receive HTTP 403 at `/mcp` and keep their existing dashboard
and HTTP API access. The setting grants no permissions.

**Registering an agent.**

1. At the identity provider, register the agent as a confidential client with the OAuth client
   credentials grant. Its access tokens must carry, as people's admin tokens do, the admin
   audience (`admin.resource` or one of the issuer's `audiences`), an accepted token type (`at+jwt`
   by default), the user claim (`sign_in.claims.user`, `sub` by default), and a claim value that
   marks it as an agent: for example a role `gateway-agent` given to the client's service
   account. Keep its client secret with the agent, as a secret of its deployment.
2. Add a role mapping with the role `agent` for that claim value, once for all agents:
   `POST /api/v1/role-mappings` with `{"issuer": "...", "claim": "roles", "value":
   "gateway-agent", "role": "agent"}`, or `role = "agent"` in the settings' `sign_in.admin_claims`
   before the first start.
3. The agent gets a token with the client credentials grant and calls `/mcp` with it. On its
   first request it is recorded as an agent (`issuer#subject`, named by the token's `azp`) with
   the default permission sets.
4. Grant it more: `GET /api/v1/agents` shows its id and version, and
   `PATCH /api/v1/agents/{id}` with `{"version": 1, "permission_sets": ["read", "propose_prices",
   "manage_budgets"]}` replaces its sets. The change is recorded (`agent.change`) and applies
   from the agent's next request. To shut an agent out, disable its client at the identity
   provider, or grant it no sets.

**Permission sets.** Each set grants the permission of the same name.

| Set | Lets the agent | New agents |
|---|---|---|
| `read` | Read budgets and spending, users, teams, requests and audit decisions, tool reviews, refusals, the model registry, prices and the change history; holds `read_spending`, `read_prices`, `read_identity` and `read_own_usage` too | Yes |
| `read_spending` | Read spending reports, their CSV export and the charged requests behind them | No |
| `read_prices` | Read the rate kinds, prices, sources and source runs | No |
| `read_identity` | Read its identity and roles | No |
| `read_own_usage` | Read its own spending, requests and budgets, and the models it may use | No |
| `propose_prices` | Submit price proposals, and import agentgateway's price lists as proposals | Yes |
| `manage_budgets` | Create and change budgets and default budgets | No |
| `manage_models` | Propose models, change them, add provider routes, and add and change model groups | No |
| `approve_prices` | Approve or reject price proposals, its own included | No |
| `block_callers` | Block and unblock users and teams | No |
| `manage_keys` | Create and change [API keys](#api-keys) without admin access, replace their secrets and revoke them; create teams | No |
| `read_health` | Inspect system health, including host names and job results | No |
| `read_access` | Read the role mappings and the agents with their permission sets | No |
| `remove_budgets` | Remove budgets and default budgets, and import budgets | No |
| `remove_models` | Remove provider routes and model groups | No |
| `approve_models` | Approve models so they are served, and disable them | No |
| `set_prices` | Save a route's price directly, without a proposal, as people with the permission do | No |
| `review_tool_definitions` | Approve or reject MCP tool definitions | No |
| `manage_tool_review_modes` | Change the review modes of MCP tool definitions, which can switch review off for every server | No |

A platform admin may grant an agent any of these sets; a name outside them in an agent's row
grants nothing. Only two permissions are never available to agents: changing role mappings
(`manage_role_mappings`) and changing agents' permission sets (`manage_agents`). The service
refuses them to every agent in code, even if the `agents` table is edited to grant them, and the
API refuses to grant them, so an agent can never widen its own access or another agent's. An
agent with `set_prices` edits prices directly; one without it proposes them. An agent may also
call the admin API directly with the same token and the same permissions.

**The MCP interface.**

- **Transport:** Streamable HTTP, stateless. Each `POST /mcp` holds one JSON-RPC message; no
  `Mcp-Session-Id` is handed out, and either instance answers any request. `GET` and `DELETE`
  answer 405. Protocol revisions 2025-11-25, 2025-06-18 and 2025-03-26 are served.
- **Signing in:** an access token or an [API key](#signing-in-with-an-api-key), as for the admin
  API. Where `admin.issuers` lists providers, a request without a valid one is answered 401 with
  `WWW-Authenticate: Bearer
  resource_metadata="<origin of admin.resource>/.well-known/oauth-protected-resource"`; that
  document
  (RFC 9728) names `admin.resource` as the resource and `admin.issuers` as the authorization
  servers. Without providers there is no such document. A request with an `Origin` other than
  that of `admin.resource` is refused with 403. A person's admin token works too, with the
  person's role.
- **Tools:** one per admin API operation, named after it (`list_budgets`, `create_budget`,
  `block_team`, ...), built from the operation table and the OpenAPI document, so an operation
  added to the API is a tool with nothing more to do. A tool's arguments are the operation's
  path and query parameters, its JSON body as `body`, and for a change an optional
  `idempotency_key`, which works as the `Idempotency-Key` header does. `tools/list` shows only
  the tools the caller's permissions allow. A call runs the operation through the admin API's
  own routes, with the same permission check, handler and records; the result holds the API's
  JSON answer, and a refusal is a tool error holding the API's error, such as `forbidden` with
  the permission it needs, or `conflict` with the target as it is now.
- **Records:** every tool call is written to `agent_calls` before it is answered, also one naming
  no tool or with arguments that do not fit: its id, who called and whether a person or an agent,
  the tool, its arguments, and the status and error type the operation answered with. Like the
  audit log, the table only grows, under the same six-month rule. Every change a call makes is in
  `admin_changes` with the caller, the interface `mcp`, and the call's id (`mcp_call`), written in
  the same transaction as the call's record. If a call's record cannot be written, the call is
  answered with an error; repeat it with the same `idempotency_key`.
- Text that came from outside the service (names, tool definitions, the record of changes) is
  returned as data, and every tool's description says so.


The example stack registers a demo agent at its Keycloak, `agw-plus-demo-agent` (see
[examples/keycloak](../../examples/keycloak/README.md#demo-agent)):

```sh
token=$(curl -s http://127.0.0.1:8080/realms/agw-plus/protocol/openid-connect/token \
  -d grant_type=client_credentials -d client_id=agw-plus-demo-agent \
  -d client_secret=demo-agent-secret-change-me | jq -r .access_token)
curl -s http://127.0.0.1:9200/mcp -H "Authorization: Bearer $token" \
  -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc": "2.0", "id": 1, "method": "tools/list"}'
```

## Metrics

`GET /metrics` serves, in the Prometheus text format. Labels carry only fixed words, except those of the three spending metrics, which carry the user, team, organization, and model each charge was recorded under, and of the MCP server, tool change and price source metrics, which carry names from your configuration:

| Metric | Labels | Meaning |
|---|---|---|
| `companion_checks_total` | `point` (`gateway`, `server`, `mcp`), `outcome` (`allowed`, `refused`, `failed`) | Checks answered, `mcp` counting the MCP hook's requests and tool lists, and the MCP requests refused for their credential. `failed` means a stage failed or the audit record could not be written, and the request was refused (503, or for MCP `temporarily_unavailable`), or a tool list is over `mcp.max_tools_per_list`. |
| `companion_check_duration_seconds` | `point` | Time from receiving a check to answering it. |
| `companion_stage_errors_total` | `stage` (`request`, `identity`, `policy`, `budget`, `audit`) | Checks refused because a stage failed. `request` counts check requests the gateway's configuration made unreadable, and tool lists over `mcp.max_tools_per_list`. |
| `companion_mcp_tool_changes_total` | `server`, `change` (`new`, `wording`, `behaviour`) | New and changed MCP tool definitions recorded for review. |
| `companion_audit_records_total` | `outcome` (`written`, `failed`) | Audit records. |
| `companion_audit_insert_statements_total` | | Insert statements for audit batches, including those that split a refused batch. |
| `companion_audit_batch_duration_seconds` | | Time to write one audit batch. |
| `companion_cost_report_records_total` | `outcome` (`charged`, `duplicate`, `unmatched`, `without_id`, `without_usage`, `rejected`) | Usage report records received. `without_usage`: nothing to charge, as for a failed call or a KServe model's metadata. |
| `companion_cost_report_exports_failed_total` | | Exports answered with `UNAVAILABLE`. |
| `companion_ready` | | 1 once migrations are applied. |
| `companion_spend_dollars_total` | `user`, `team`, `organization`, `model` | Dollars charged. |
| `companion_charged_requests_total` | `user`, `team`, `organization`, `model` | Requests charged. |
| `companion_tokens_total` | `user`, `team`, `organization`, `model`, `kind` (`input`, `output`) | Reported input and output tokens of the requests charged. |
| `companion_unpriced_usage_total` | `usage_kind`, `reason` (`no_route`, `no_price`, `no_rate`, `inconsistent_counts`) | Parts of charged requests that could not be priced (see [Usage without a price](#usage-without-a-price)). |
| `companion_reconciliation_alert` | | 1 once the recorded usage counts and agentgateway's counters have disagreed by more than the tolerance for `settle_seconds`, until they are within it again. |
| `companion_reconciliation_alerts_total` | | Times that disagreement began. |
| `companion_reconciliation_shortfall`, `companion_reconciliation_excess` | `counter` (`reports`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`) | The latest difference over the horizon (see [Reconciliation](#reconciliation)): counted but not recorded, or recorded but not counted; zero when they agree. |
| `companion_reconciliation_failures_total` | | Comparisons skipped because a gateway's metrics or the ledger could not be read. |
| `companion_price_source_last_success_timestamp` | `source` | When each active [trusted price source](#trusted-price-sources) last read its list and applied it with every served route listed, in seconds since 1970 (zero until it first does), as the database records it, so every instance shows the same. |
| `companion_mcp_server_lists_total` | `server`, `outcome` (`listed`, `missing`) | MCP tool lists, by server and whether the server's tools were in agentgateway's list. A server that fails, or has no tools, is `missing`. |
| `companion_mcp_server_last_listed_timestamp` | `server` | When a list last had tools of each MCP server, in seconds since 1970 (zero if none has since this instance started). |
| `companion_mcp_server_last_missing_timestamp` | `server` | When a list last lacked the tools of each MCP server, in seconds since 1970 (zero if none has since this instance started). |
| `companion_reconciliation_intervals_not_compared_total` | | Intervals left out of the comparison because an agentgateway instance restarted in them. |

In the spending metrics, `user` is `issuer#subject`, or `key:<name>` for an API key; `team` and
`organization` are empty when the caller has none; `model` is the configured model name. Each
instance counts the charges it made, from when it started, so sum them across instances
(`sum by (team) (rate(companion_spend_dollars_total[1h]))`, for example). They have one series for
every combination that has spent money, so with many users they are large. Do not drop the `user`
label while scraping: series that then share their labels overwrite each other and counts are
lost. To keep fewer series for long, add up with a recording rule instead, such as
`sum without (user) (rate(companion_spend_dollars_total[5m]))`, and keep only its result.

A request charged with unpriced usage counts in the dollar and charged-request counters with
the cost of the parts that were priced (zero when none was). Each request is counted once, by the
instance that charged it, however often its report is delivered.

Alerts should watch `failed` checks, `unmatched` and `rejected` usage records, failed exports,
`companion_unpriced_usage_total`, and a `companion_price_source_last_success_timestamp` older
than a few of the source's intervals. If you serve MCP tools, add the alerts for
[MCP servers that fail](../../docs/operating.md#mcp-servers-that-fail). To hear about MCP tools that changed while in use, alert on
`sum by (server) (increase(companion_mcp_tool_changes_total{change!="new"}[1h])) > 0`. A counter
that first appears with a value is not an increase to Prometheus, so also watch for a new series:
`companion_mcp_tool_changes_total{change!="new"} unless companion_mcp_tool_changes_total offset 1h`.
A server that returns to the approved definition is not counted, because that needs no review.
A change is counted once the database confirms that it is stored. If the connection breaks before
that answer, the change may appear for review without being counted.

## Container image

```sh
docker build -f crates/companion/Dockerfile -t companion .
crates/companion/container-test.sh companion   # starts it with Postgres, with a file and without
```

The image is distroless and runs as an unprivileged user. Give it
[environment variables](#settings), or mount a settings file at
`/etc/companion/companion.toml` (or set `COMPANION_CONFIG`). Set the listen addresses to
`0.0.0.0` so the service is reachable from outside the container, and keep the container on a
private network: the service has no authentication of its own on these ports.

## Logs

Logs go to standard error. They carry the request id the service handed out, the check point,
the failing stage, and SQLSTATE codes with a fixed category. The warning about usage that could not
be priced also names the model and the server label. The logs never hold a token, a claim, an API
key, or Postgres's own message or error detail, which can quote stored values.

## Tests

Unit tests need no database: `cargo test -p companion`. Tests against a real Postgres and the
pinned agentgateway image are in
[`crates/behaviour-tests/tests/companion/`](../behaviour-tests/tests/companion/), because they
need Docker: `cargo test -p behaviour-tests --test companion`. The behaviour tests'
[README](../behaviour-tests/README.md#companion-service-tests) says what each file covers.

## Speed

**Target.** The gateway check and the server check together add at most 10 ms at the median and
50 ms for the slowest 1% of requests at 64 concurrent requests; the service handles at least
5,000 requests per second across two gateway instances on comparable hardware; and it causes no
refusals in steady state.

**Measured on 2026-12-16** at
[cb589ea](https://github.com/chrisbennight/agentgateway-plus-plugins/commit/cb589ea787f1bea954b9571d08492e6743d92bab2b957eb991bf4fad7498dec9),
the service met the target, with and without Cedar. All requests of the 30-second measurements
were answered with 200:

| At 64 concurrent requests | Requests/s | Median / slowest 1% | Added median / slowest 1% |
|---|---:|---|---|
| Gateways alone | 67,187 | 0.90 / 2.18 ms | — |
| With the checks, allowing every signed-in caller | 7,557 | 7.35 / 26.94 ms | 6.45 / 24.76 ms |
| With the checks, asking the Cedar policy service | 6,524 | 8.55 / 33.47 ms | 7.65 / 31.29 ms |

These are results of one shared machine, not a guarantee: an Apple M6 with 12 cores, of which
Docker had 8, a model server that answers at once, two agentgateway 1.8.1 instances and one
PostgreSQL 19. On the same machine under heavier load, a later run missed the target (4,609
requests per second without Cedar and 2,677 with it) and refused some requests.

Every check waits until Postgres has written its audit record to disk, so storage with short and
steady flush times matters most. In the first 20 seconds after a cold start, with an empty
database, the gateways refused 96 requests while single audit writes took over 500 ms. The
gateways of the benchmark wait 300 ms for a check; the [example
configuration](../../examples/agentgateway/config.yaml) allows 2 seconds. Test a cold start and
steady traffic separately on the storage you intend to use, and watch refusals at the gateway as
well as `companion_audit_batch_duration_seconds`.

To repeat the measurement, with Docker Compose and cosign available, run this from the repository
root. It removes the Compose project it names, with its volumes:

```sh
COMPOSE_PROJECT_NAME=companion-bench crates/companion/bench/run.sh build
COMPOSE_PROJECT_NAME=companion-bench crates/companion/bench/run.sh throughput baseline companion cedar
```

## The example settings

[`examples/companion/companion.toml`](../../examples/companion/companion.toml) is the settings file
of the example stack. It matches the other examples:

- the model groups `general` (`general-chat` and `general-embed`), `premium` (`frontier-large`) and
  `kserve-fraud` (`fraud-detector`), all pending until an admin approves them;
- the Cedar policy service with the policies of
  [`examples/cedar`](../../examples/cedar/README.md);
- a budget of $1.00 a day, in UTC, for the team `ml-platform` (alice and bob in
  [`examples/keycloak`](../../examples/keycloak/README.md));
- the admin interface for Keycloak's tokens: erin is an admin and frank a viewer.

With the example policies, alice (ml-platform, researcher) may use all four models once they are
approved. Dave (support, no role) may use the `general` models only. Once ml-platform's charges
reach $1.00, its members get 429 until the next day (UTC); this needs [prices](#prices), because
usage without a price is not charged.
`first_slice::the_first_slice_runs_end_to_end_and_refuses_when_the_policy_service_is_down` runs the
chat and KServe models of these settings behind agentgateway.

## Not built yet

- **Linking refusals and timeouts to requests**: a model request refused at the gateway check gets
  an id only in its audit record (the refusal does not carry it), and a check the gateway timed out
  is recorded with the service's decision, not what the caller received.
- **`GET /v1/models/{id}`** (one model's details) is not served: the gateway check refuses it
  with 404 (`unsupported_path`); the model list shows each caller the models they may use.
- **Connections to Postgres are not encrypted.** Run Postgres on a private network until TLS is
  added.
