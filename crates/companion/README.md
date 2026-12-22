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
charge_pool_size = 4          # optional: connections of their own for charging cost reports

# Each server group and the models it serves, imported once at the first start, with every
# model pending approval (see "Model groups" below). A model belongs to at most one group. Group names become the value of the x-agw-plus-model-group header,
# so they are printable ASCII without spaces. Neither group nor model names may hold control
# characters, quotes, or backslashes.
[model_groups]
group-a = ["model-a", "model-b"]
group-k = ["fraud-detector"]

# Required, with no default. "cedar" asks the Cedar policy service on every check (see
# "The policy check" below).
[policy]
kind = "cedar"
url = "http://cedar-pdp:8180"   # http://host:port only; plain HTTP on a private network
timeout_ms = 150              # optional; 1 to 250, well inside the time agentgateway allows a check
tool_call_timeout_ms = 1500   # optional: for the question about one MCP tool call
tool_list_timeout_ms = 5000   # optional: for all questions about one MCP tool list together
# kind = "allow-signed-in"    # instead: every signed-in caller may use every model in a group.
#                             # Only for tests and trying things out; never a default.

[sign_in]
model_resource = "https://models.example"  # required with admin or MCP
# mcp_resource = "https://mcp.example.test/mcp"
# mcp_api_keys = true         # optional: accept API keys for MCP; off by default

[sign_in.claims]              # Optional top-level names shared across issuers
user = "sub"                  # the caller is issuer#<this claim>
team = "team"                 # also read from an API key's metadata; of several values, the first
organization = "organization" # also read from an API key's metadata
roles = "roles"               # Only a flat list of strings grants roles, including in API key metadata

[[sign_in.admin_claims]]      # optional; none by default: claim values that grant admin rights
issuer = "https://issuer.example"
claim = "roles"
value = "gateway-admin"
role = "admin"                # "admin" may make changes, "viewer" may only read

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

[[admin.issuers]]             # whose access tokens admins sign in with
issuer = "https://issuer.example"
jwks_url = "https://issuer.example/keys"   # its published signing keys; https only
# audiences = ["admin-id"]                 # optional additional admin identifiers
# allow_insecure_http_for_demo = true      # DEMO ONLY: permits an http:// jwks_url (see below)

[admin.browser_sign_in]       # optional: people sign in in a browser (see "Browser sign-in" below)
public_url = "https://gateway-admin.example"   # the one address people open the admin interface at
issuer = "https://issuer.example"   # the identity provider; must also be in admin.issuers
client_id = "gateway-admin"   # the companion's client at the identity provider
display_name = "Example ID"   # shown on the sign-in page as "Sign in with Example ID"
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

[log]
level = "info"                # optional: error, warn, info, debug, or trace
```

Unknown settings are refused, so a misspelt setting cannot silently fall back to a default. An error names the file, the line and column, and one of
these categories: invalid syntax, wrong type, unknown
setting, missing setting, or invalid value (or, for the checks the service adds, the rule
broken). It never repeats the file's text, the parser's message, or a configured value.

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

The relay checks budgets before opening the upstream connection, before each response
request, after each completion and once a second during all sessions. A response
can carry spending over the limit. Its completion is returned and the session closes with
an audit record. A changed budget assignment or period also requires reconnecting. The
session ends after `max_seconds` even if it still has budget. A refusal includes an error event
with the reason and, if the budget was spent, when it resets.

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

| Step | Interface | What runs now | Completed by |
|---|---|---|---|
| Request id | built in | The gateway check hands out a new random id in `x-agw-plus-request-id`; the server check refuses (403) a request without an id the gateway check could have handed out. | |
| Identity | `IdentityStage` | `SignInRule`: a verified access token whose type its issuer is configured to accept and whose issuer is an http or https URL with a host and no query or fragment, or a verified API key with a team, but not both; otherwise 401. The user, team, organization, and roles come from claims (and API key metadata fields) named in `sign_in.claims`. Identity values longer than 512 bytes or containing NUL refuse only their own check. `CallerRecords` then, at the gateway check only, creates the caller's records when first seen and refuses a blocked user or team with 403 (see [Users, teams, and organizations](#users-teams-and-organizations)). | |
| Model routing | built in | The gateway check refuses a body marked as larger than the gateway holds (`frontendPolicies.http.maxBufferSize`) with 413 (`body_too_large`). It maps the model (from the body, or from the path under `/v2/`) to its group in the model registry and sets `x-agw-plus-model-group` and `x-agw-plus-model` (the model it routed on); a model the registry lacks, one pending approval, and a disabled one get 403 (`model_not_registered`, `model_pending_approval`, `model_disabled`) with the model recorded (see [Model groups](#model-groups)). Requests to `/v1/models`, `/models`, `/v2`, `/v2/health/live`, and `/v2/health/ready` are allowed, whatever model the body names, with the group header removed and a new request id (the model list finds the caller by it). Any other path is refused with 404 (`unsupported_path`) unless the policies have an action for it (see [The policy check](#the-policy-check)), whichever policy is configured, so APIs this deployment does not check and price (image variations, audio translations, files, MCP, and others) never reach a server group; a supported path naming no model gets 400. Protocol switches are refused except for [live voice](#live-voice). The server check requires the model the gateway check routed on (`x-agw-plus-model`); any other gets 400 (`model_mismatch`). | |
| Policy | `PolicyStage` | `CedarAuthzen`: asks the Cedar policy service over AuthZEN (see [The policy check](#the-policy-check)); a deny is 403. `AllowSignedIn` only when the settings name it. | |
| Budget | `BudgetStage` | `LedgerBudgets`: at the server check, every budget of the caller's user, team, and organization is read in one query, and their ids are recorded with the decision; a used-up one refuses with 429, a body naming the budget, its period, and its reset time in the configured time zone, and `retry-after` (see [Budgets](#budgets)). | |
| Audit | `AuditStage` | `AuditLog`: the decision is written to Postgres with group commit before it is returned (see [The audit log](#the-audit-log)). | reconciling the audit log with agentgateway's access log |

The first step that refuses decides, and later steps do not run; the decision is always
recorded. If any step fails (returns an error), the request is refused with 503 and a
`retry-after: 1` header; if the audit record cannot be written, even an allow is refused with
503, so nothing is allowed without a durable record. Each stage is a trait with one method, so
later work replaces one implementation without touching the others; the tests wrap the
service's own stages to break each one.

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
The `[model_groups]` section must still list at least one group, but changing it after the first
start has no effect.

**Existing deployments are not upgraded.** A deployment from before the registry that starts
this version imports its settings file's models pending, like a new one, and serves none of them
until an admin approves each; the steps below do not change that.

**Upgrading to this version.** Prices come only from the companion's price catalog (see
[Prices](#prices)); agentgateway's `modelCatalog` no longer decides what is charged. Before
upgrading, save a price for each provider route you want charged: usage without one is served and
recorded as unpriced, never charged later. This version starts with a `[prices]` or `[realtime]`
section in the settings, ignores it, and logs a warning naming it; remove both. The migration adds
columns and tables only.

### Users, teams, and organizations

[`src/callers.rs`](src/callers.rs) keeps a record of every user (`issuer#subject`), team, and
organization a signed-in caller has named, in the `users`, `teams`, and `organizations` tables.
At each gateway check of a signed-in caller, one statement, using the connection pool the checks
already use:

- creates the user, team, and organization records that do not exist yet (an API key has a team
  and maybe an organization, but no user, except that a named key gets a user record of its own
  when first used for MCP, so an admin can block that key). Each insert skips an id that already exists (`ON
  CONFLICT DO NOTHING`), and an insert that collides with one not yet committed waits for it and
  then skips, so many first requests at the same time create each record exactly once;
- copies each default budget of the record's kind from `default_budgets` into `budgets` for each
  record it created, so every new record gets the defaults exactly once. Defaults changed later
  apply only to records created afterwards. The settings file's `budgets.defaults` fill
  `default_budgets` at startup (see [Budgets](#budgets));
- reads whether the user or the team is blocked. A blocked caller is refused with 403 and an
  error of type `blocked`, and the audit record names them. Nothing is cached, so a block (setting
  `blocked` in `users` or `teams`) applies from the next request; blocking a team also refuses its
  API keys. The server checks of a request already allowed do not read the records again.

Creating records never changes or removes an existing one. Which team and organization a user's
spending counts toward still comes from their token on every request (and is recorded in the audit
log), so the tables hold no membership. Organizations cannot be blocked. Existing records are read
without locks, so callers of one team do not wait for each other; a gateway check of a caller
already seen costs one round trip to Postgres that writes nothing. A first request that collides
with another's record not yet committed waits for it and then finds it: every connection of the
service runs its transactions at read committed, whatever the database's or the role's default.

**Admin rights from claims.** Which token claim values grant a role in the admin interface,
`admin` or `viewer`, is data: the role mappings, changed through the admin API (see [Role
mappings](#role-mappings)). Each mapping names the issuer, the claim, and the value; a claim
matches when it is that text or a list containing it. A role is a set of permissions, and every
operation of the admin API needs one permission, listed with it in the operation table
(`OPERATIONS` in [`src/admin/mod.rs`](src/admin/mod.rs), and `x-permission` in the OpenAPI
document): the viewer role holds only the read permissions, the finance viewer, team lead and
developer narrower reads (a team lead's limited to its teams), and the admin role holds every
permission (see
[The admin interface](#the-admin-interface)). No claim grants anything unless a mapping names it,
and an API key never does. `sign_in.admin_claims` in the settings only seeds the role mappings, at
the first start with an admin interface; after that it is ignored. With an admin interface
configured, every issuer named there must be in `admin.issuers`, since only those issuers' tokens
are verified.

```toml
[[sign_in.admin_claims]]
issuer = "http://keycloak:8080/realms/agw-plus"
claim = "roles"
value = "gateway-admin"
role = "admin"                # or "viewer"
```

### The policy check

[`src/check/policy.rs`](src/check/policy.rs) asks the Cedar policy service
([`crates/cedar-pdp`](../cedar-pdp/README.md)) one AuthZEN question, `POST
/access/v1/evaluation`, at the gateway check and again at every server check:

| AuthZEN | Sent |
|---|---|
| subject | type `user`. With an access token, id `issuer#subject` (the user the budgets and audit log name). With an API key, id `apikey:<team>`: agentgateway passes on the key's metadata but nothing identifying the key, so all keys of a team are one subject, and policies allow keys by team. On an MCP request, a key whose metadata has a `name` has the id `key:<team>#<name>`, so policies can also allow one key. Properties `team` and `organization` when known, and `roles` (possibly empty). |
| action | From the path: `/v1/chat/completions` is `chat`, `/v1/responses` (the Responses API) is `responses`, speech is `speech`, transcription is `transcribe`, `/v1/images/generations` is `generate_image`, `/v1/images/edits` is `edit_image`, `/v1/embeddings` is `embeddings`, `/v1/messages` is `messages`, `/v2/models/{name}/infer` (optionally with `/versions/{version}` before `infer`) is `infer`, and KServe's model metadata and readiness paths (`/v2/models/{name}`, `.../ready`) are `list`, since they only show the model exists. The gateway check refuses every other path with 404 before the policy step; should one reach the policy step, it is refused with 403 without asking. |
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
before the decision is returned (see [The audit writer](#the-audit-writer)). A request has a
record for its gateway check and one for each server attempt (every retry and fallback), and
all of them carry the request id the gateway check handed out. A model list adds, under the same
id, one record per model it asked about, or one record saying why the list was refused (see
[The model list](#the-model-list)). Each record holds:

| Column | What it says |
|---|---|
| `decision_id` | A random id (a UUID) for this record alone, to name it outside the database. |
| `recorded_at` | When the decision was made. |
| `request_id` | The request id; empty only for a check that carried no id the gateway check handed out. |
| `point` | `gateway`, `server` (a server attempt), `list` (a model list), `mcp` (a request the MCP hook decided), or `mcp_list` (a tool list, see `tool_counts`). |
| `server_label` | The server about to be tried, at a server check; the MCP server, for a tool call. |
| `tool` | The MCP tool called, as its server names it. |
| `tool_counts` | For an MCP tool list, a JSON array with one object for each server the list came from: how many tools it offered (`offered`), and how many of them were shown (`shown`), hidden because the policy does not allow them (`hidden_by_policy`), waiting for approval in review (`awaiting_review`) or rejected in review (`rejected`). A tool hidden by policy is counted there, whatever its review says. An object without a server counts tools whose name fits no server. |
| `action` | What the request asked to do: the policy action (`chat`, `responses`, `embeddings`, `messages`, `speech`, `transcribe`, `generate_image`, `edit_image`, `infer`, `list`), `list_models` for a model list path at the gateway check, `server_status` for KServe's server-level paths; empty for any other path. For MCP, the method, such as `tools/call` or `tools/list`. |
| `caller_kind`, `user_id`, `team_id`, `org_id`, `roles` | Who asked: `token` or `api_key`, the user (`issuer#subject`), team, organization, and roles (a JSON array), once a caller is identified. |
| `model`, `model_group` | The model and its server group. |
| `allowed`, `status`, `reason` | The decision, the HTTP status answered (200 for an allow), and why, in fixed words. For a model in a served model list: whether it was shown, 200, and `shown in the model list` or `hidden from the model list`. |
| `policy_version`, `policy_reason` | The version of the Cedar policies that decided and the policy service's reason, when it was asked. |
| `input_characters` | Unicode scalar count for speech at the gateway. |
| `image_count`, `image_size`, `image_quality` | Requested image count, size, and quality. |
| `audio_rate_nanos`, `image_rate_nanos` | Historical rates. New approvals leave these empty. |
| `price_version` | No longer written (each charge records the companion price version it used); older records keep the version of the price list the service used then. A later migration can drop the column. |

No record holds a token, an API key, or a request or response body, and so no MCP tool argument
or result: identity comes from the verified claims agentgateway sends, and only the claims named
above are kept.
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
allowed them. The gateway has removed the caller's token by then, so the service finds the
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

Each check's `extAuthz` policy sends the model and the verified identity in four metadata entries
and keeps agentgateway's default failure mode, which refuses the request when the service is slow
or unreachable. The [listener configuration](../../examples/agentgateway/config.yaml)
uses conditional authorization. Legacy metadata-only configurations cannot serve audio or images.
Authenticated multipart transcription and image editing send the complete upload as raw bytes
to the companion. Blocked callers are refused before parsing the upload, so their audit record can omit the model and group. The fallback sends no raw body. Authenticated speech metadata contains the input string
so the companion can count its Unicode scalar values. Neither the text nor uploaded audio goes
into the audit log. Set `maxRequestBytes` equal to `maxBufferSize`. Both must be at most 16 MiB with multipart authorization enabled. The authorization
message limit is 17 MiB including metadata. Each check service admits up to 64 MiB of decoded upload bytes across active checks. It drops excess upload bytes immediately and records a capacity refusal (503) for eligible callers. This bound excludes transport buffers and messages being decoded.

Each server of a group's `ai` backend has the same policy with `context: {server: <label>}` and
`agw-plus: "{'model': llm.requestModel}"` (for KServe groups,
`"{'model': request.path.split('/')[3]}"`). The tested configuration is in
[`crates/behaviour-tests/tests/companion/gateway.rs`](../behaviour-tests/tests/companion/gateway.rs)
and, with every group and path rule, in the behaviour tests' `model_groups`.

## The MCP hook

The service answers agentgateway's `ExtMcp` hook on the check address. Use the routes in the [MCP example](../../examples/agentgateway/mcp.yaml), which its [tests](../behaviour-tests/tests/companion/mcp.rs) run. They serve clients of protocol 2026-07-28, 2025-11-25, 2025-06-18 and 2025-03-26 on one address, without sessions. `initialize`, `server/discover`, `tools/list` and `tools/call` come to this hook. The gateway answers every other method itself, so none reaches a server unchecked, and the hook refuses any that arrives. See [which clients and servers work](../../examples/agentgateway/README.md#which-clients-and-servers-work).

- **Sign-in.** Set `sign_in.mcp_resource` to the public gateway MCP URL. Use the same URL for the route's protected resource metadata and as an incoming audience. The companion accepts a token for MCP if any of its audiences is that URL or is listed in the issuer's `mcp_audiences`, whatever else the token names. With `mcp_api_keys = true` it also accepts the API keys listed on the gateway's route for keys. A named key is the caller `key:<team>#<name>`, and one without a name is its team's. See [Credentials for MCP](../../examples/agentgateway/README.md#credentials-for-mcp). The processor forwards the verified claims and token type, or the key's metadata, on every request. Blocked callers and teams are refused.
- **Discovery and tool lists.** After sign-in, `initialize`, `server/discover` and `tools/list` can run. The companion does not see `server/discover` on paths where [the gateway answers it itself](../../examples/agentgateway/README.md#a-server-that-answers-404). Tool names start with the server's name and an underscore, as in `tickets_read`. The metadata entry `namesPrefixed` tells the companion so. Without it, the companion takes the names in a list from one server as that server's own (see [Tool names](../../examples/agentgateway/README.md#tool-names)). The companion lists a tool if Cedar could permit the caller to call it and [review](#review-mcp-tool-definitions) does not withhold it. By default, review withholds only rejected tools. When agentgateway leaves out a server that failed, callers are not told. Administrators see it in the [metrics](#metrics).
- **Calls.** On each `tools/call`, the companion asks Cedar to evaluate the caller, server, tool, and arguments, and then checks that review does not withhold the tool. A policy that permits the server is enough: neither tools nor arguments need a declaration. The tool need not be listed first, unless its server requires approval. A refused caller is told [why and what to do next](#why-an-mcp-request-was-refused). If the policy refuses a tool that review withholds too, the audit log gives the policy's reason. See [MCP tools](../cedar-pdp/README.md#mcp-tools).
- **Records and failures.** The audit log stores one `mcp` record per checked request and one `mcp_list` record per tool list, omitting arguments and results. The record of a list counts the tools of each server and does not name them. To find out why a caller does not see a certain tool, ask [`GET /tool-access`](#the-admin-interface) or open **Tool access** in the dashboard. Earlier releases wrote one `mcp_list` record per listed tool; these stay as they are. The reason of a refused call names a policy that could not be decided and an argument that is missing or has another type, and a call can be recorded as `allowed; policies skipped because an argument has another type than they expect: ...` (see [Missing arguments and other types](../cedar-pdp/README.md#missing-arguments-and-other-types)). A person's own history (`GET /my/requests`) does not show these reasons, or which tools a list left out. Tool calls and lists require Cedar. If the policy service, the database or the audit log fails, the companion refuses the request as `temporarily_unavailable`. If the companion itself cannot be reached or takes longer than the processor's `requestTimeout`, the default `failClosed` setting refuses it with JSON-RPC error -32603, `guardrail check failed`.

One processor checks each tool call. The other checks everything else and filters the returned tool list, which can take longer.

```yaml
mcpGuardrails:
  processors:
  - kind: remote
    host: companion:9000
    methods:
      tools/call: request
    metadata: &metadata
      claims: jwt
      apiKey: apiKey
      tokenType: >-
        unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ
      namesPrefixed: 'true'  # with `prefixMode: always` on the MCP backends
    policies: {http: {requestTimeout: 2s}}
  - kind: remote
    host: companion:9000
    methods:
      initialize: request
      server/discover: request
      tools/list: full
    metadata: *metadata
    policies: {http: {requestTimeout: 10s}}
```

The tested configuration is in
[`crates/behaviour-tests/tests/companion/mcp.rs`](../behaviour-tests/tests/companion/mcp.rs).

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
| `credential_not_valid` | Your access token or API key is not valid for MCP. Sign in again; if that does not help, ask an administrator. | The gateway accepted the credential and the companion does not, for example because of the token's type. |
| `temporarily_unavailable` | The gateway could not check this request. Wait a few seconds and try again; if it keeps failing, ask an administrator. | The policy service, the database or the audit log did not answer. |
| `list_too_large` | The tool list is over a limit of the gateway. Do not retry; ask an administrator. | The list has more tools than [`mcp.max_tools_per_list`](#limits-for-mcp). |
| `invalid_request` | Says what is wrong with the request. | For example, the arguments are not a JSON object, or the request has a session ID. The example gateway answers these itself, so clients rarely see this code. |
| `not_supported` | This gateway serves tools only. Do not retry. | A method that no policy can permit. As above, clients rarely see this code. |

An argument is named only when it is the one reason: no other policy refuses the call, and the policies that cannot use an argument all want the same of the same one. A missing argument is named only if a single `permit` misses it. Otherwise the caller reads `not_permitted`, as it does when a value is wrong: with `context.input.id == 7`, the text `"7"` is another value and no error.

**How it arrives.** A refused `tools/call` is a tool result with `isError: true`, which client libraries hand to the program for the model to read. Any other refused method gets a JSON-RPC error whose `data` also holds `code` and `requestId`: -32603 for `temporarily_unavailable`, and -32001 for the rest. A missing or invalid token gets HTTP 401 from the gateway itself, so that clients start sign-in.

**Finding a refusal.** Look up the request ID on the dashboard, in the [admin interface](#the-admin-interface) or through the [MCP interface](#agents-and-the-mcp-interface). The record can say more than the caller learned, such as which policy could not be decided, or that the caller is not shown the tool. If the audit log could not be written, there is no record and the text has no request ID.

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

`/changes?target_kind=mcp_tool` and `/changes?target_kind=mcp_review_mode` show who made each decision or changed a mode, when, and through which interface. The `target_id` of a mode is `server:NAME`, or `deployment` for the whole deployment. Approving together records one change for each tool.

**When recording fails.** If new and changed definitions cannot be recorded, the log says so, the caller still gets the list, and the next list tries again. With `record`, the tools are shown as listed. With `require`, the list leaves out the new and changed tools, even if only an icon changed, and the others stay usable. No note is kept of a change that could not be recorded, so until a list is recorded a call by name to a changed tool is checked against the definition recorded before. If the database is down, the audit log cannot be written either, and the list is refused for that reason.

**Limits.** Definitions are recorded when a caller lists tools, not on a schedule. So with `require` a tool must be listed once before it can be approved, and if a server changes an approved tool, the tool can still be called by name until the next list shows the change. If a server lists one name several times with different definitions, they share one review, which shows the one that differs most from the approved definition, or the last one if none is approved. Which of them a call reaches is up to the server, and the companion cannot know it. So with `require`, a name listed with two behaviours comes up for review again after each approval, until the server lists only one. The companion does not judge whether a definition is malicious, inspect tool results, or check the code a server runs.

**Upgrading from a release without modes.** Earlier releases hid every tool until its exact definition was approved. After the upgrade the default is `record`: tools that were pending become usable by callers the policy permits, and approved tools keep working. A tool whose last decision was a rejection stays unusable. If its server changed the tool after that, the rejection is found in the change history, so reject the tool again if you have deleted that record. To keep strict review, add `mode = "require"` as above just before you start the rolling upgrade. An instance of the earlier release keeps running with that file but cannot restart with it. Until every instance runs the new release, calls that reach an earlier one follow its rules. Check your policies first if you relied on review to hide tools, because review was never meant to decide who may use one.

## Budgets

Each budget belongs to a user, a team, or an organization, and has a dollar limit and a period:
an hour, a day, a week (from Monday), a month, or a custom length counted from a chosen start
([`src/ledger.rs`](src/ledger.rs), [`src/period.rs`](src/period.rs)).

- **Several budgets apply at once.** At each server check, every budget of the caller's user,
  team, and organization is read (an API key has a team and maybe an organization, but no user),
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
  warning that they are ignored. A database used before this rule existed already had the
  settings written at every start, so it counts as written. To load budgets from a file after the
  first start, import a budget file through the admin interface.

## Usage reports

The receiver is an OpenTelemetry (OTLP) log receiver over gRPC ([`src/charging.rs`](src/charging.rs))
for agentgateway's access log records, which reach it through an OpenTelemetry Collector with a
disk-backed queue and unlimited retries (agentgateway itself does not resend a failed export).
Each record carries the request id (`agw_plus.request_id`, copied by the access log from
`x-agw-plus-request-id`) and the usage counts agentgateway reports. Three of the counts are not
written by default, so the access log adds them:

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
  two-second rule as a direct save); until then it is listed in `/scheduled-prices`.
  `POST /api/v1/price-proposals/{id}/reject` rejects it. `POST /api/v1/price-proposal-approvals`
  with `{"proposals": [{"id": 1, "version": 1}, ...], "effective_at": "..."}` approves up to 100
  at once, all or none; a batch that takes so long that its first prices would apply before it
  commits is refused, so approve fewer or give a later `effective_at`.
- **Nobody decides their own proposal,** neither a person nor an agent: the service refuses it
  with 403 and the type `own_proposal` (a bulk approval holding one approves none), and a check in
  the database refuses it too.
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
  is proposed by the caller, so someone else approves it;
- the built-in price list of the pinned agentgateway release, kept compressed in
  [`catalog/agentgateway-model-catalog.json.gz`](catalog/agentgateway-model-catalog.json.gz), the
  checksum of the published file pinned in [`deploy/agentgateway-model-catalog.sha256`](../../deploy/agentgateway-model-catalog.sha256).
  Proposals from this list alone are proposed by the list itself (`agentgateway v1.8.1 built-in price list`, actor kind
  `source`), so whoever imported them may approve them.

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
again.

## Restarting and upgrading

agentgateway refuses every request whose check cannot be made. Run at least two instances behind
agentgateway's [check relay](../../examples/agentgateway/README.md#the-check-relay), as the
Compose stack does (`companion-1` and `companion-2`), and follow three rules:

1. **Restart or update one instance at a time.** Wait until it is healthy (`/readyz` answers 200)
   and about 10 seconds more before the next: the relay leaves out an instance whose connection
   failed for 2 seconds. In the Compose stack:

   ```sh
   for instance in companion-1 companion-2; do
     docker compose up --detach --wait --no-deps --force-recreate "$instance" || break
     sleep 10
   done
   ```

   A rolling restart refuses no request except an upload larger than the relay's retry buffer
   that lands on the instance being stopped (`compose::rolling::a_rolling_restart_refuses_no_request` tests this under steady traffic).
2. **Migrations only add tables or columns.** An older instance still running keeps working, and
   a restarted older instance refuses to start against the newer schema, so finish the roll.
3. **A release whose migration changes or removes something says "stop all instances" in its
   release notes**, and is upgraded that way.

During a roll both versions read the same settings file, so it must be one both accept. The one
exception is `mode = "require"` for [tool reviews](#review-mcp-tool-definitions): to keep strict
review, add it before the roll that brings review modes, or pending tools become usable.

Upgrade from 1.1 or earlier while nobody is reading admin reports. Otherwise MCP requests, and under
heavy load model requests too, can be refused until the report ends, after 10 seconds at most.

The first move from a single `companion` service to two instances changes agentgateway's
configuration too: run `docker compose up --detach --wait --remove-orphans`, then
`docker compose up --detach --wait --no-deps --force-recreate agentgateway`.

## HTTP endpoints

| Path | Answer |
|---|---|
| `GET /healthz` | 200 while the process runs. |
| `GET /readyz` | 200 once migrations are applied, Postgres answers within a second, and audit records can be written; 503 with the reason otherwise. |
| `GET /metrics` | Prometheus metrics. |
| `GET /v1/models`, `GET /models` | The model list (see [The model list](#the-model-list)); other methods get 405 and use up their request id. |
| `GET /v2`, `GET /v2/health/live`, `GET /v2/health/ready` | KServe's server-level paths, for the whole deployment, once the request's gateway check is found by its request id (claimed once, within 10 seconds, as for the model list; 403 otherwise): the server metadata (`{"name": "agentgateway-plus-plugins", "version": ..., "extensions": []}`), `{"live": true}`, and `{"ready": true}` while the service is ready to check requests (503 and `{"ready": false}` otherwise). Other methods get 405 and use up their request id. Whether one model's servers are ready is `/v2/models/{name}/ready`, which goes to the model's server group. |
| `/budgets/...` | 501 until budget reading is built. |

The admin interface is on a port of its own; see [The admin interface](#the-admin-interface).

## The admin interface

With an `[admin]` section in the settings, the service serves an HTTP JSON API for budgets,
users, teams, organizations, the model registry, and the price catalog on `admin.listen` (127.0.0.1:9200 by default), described in
OpenAPI at `/api/v1/openapi.json` ([`src/admin/openapi.json`](src/admin/openapi.json)), a small
web page on it at `/` ([`src/admin`](src/admin/mod.rs)), and the same operations as tools of an
MCP interface for agents at `/mcp` (see [Agents and the MCP interface](#agents-and-the-mcp-interface)). It is not agentgateway's admin port
(15000, kept on localhost). The example uses a dedicated listener on port 9200 to forward
requests to both companion instances. The companion verifies sessions and tokens itself.

**Signing in.**

The admin API requires `Authorization: Bearer <token>` (or a browser session, see [Browser
sign-in](#browser-sign-in)), and the service [verifies each token](src/admin/auth.rs). The issuer must appear in `admin.issuers`. The service looks up the signing key by `kid` from `jwks_url`, checks the signature with the matching RSA, elliptic-curve, or Ed25519 algorithm, and rejects shared-secret algorithms. The `iss` claim must match the issuer. The `aud` claim must include the admin URL or one of its issuer-specific aliases, and must not include the model URL, its aliases or the MCP URL. An audience you list for both the admin API and MCP works for both. Every token must include `exp`, remain unexpired, and have reached `nbf` when present, allowing 30 seconds for clock skew. Token type rules from `sign_in.issuers` apply, defaulting to `at+jwt` and `application/at+jwt`. The user claim (`sign_in.claims.user`) identifies the admin as `issuer#user`. Only claim values listed in the role mappings grant a role (see [Role mappings](#role-mappings)). An **admin** can read and change settings, and a **viewer** can only read. A **finance viewer** reads spending and prices of everyone. A **team lead** reads the spending, budgets, requests and refusals of its teams only. A **developer** reads only their own usage. A person may hold several roles and holds the permissions of each. A token a mapping marks as an **agent**'s holds the permission sets granted to that agent (see [Agents and the MCP interface](#agents-and-the-mcp-interface)).

- **Permissions.** Every operation needs one permission, named in the table below and in the
  OpenAPI document (`x-permission`). The viewer role holds only the read permissions (`read`,
  `read_access`, `read_health`, `read_spending`, `read_prices`, `read_own_usage`, `read_identity`). The finance viewer holds
  `read_spending`, `read_prices` and `read_identity`. The team lead holds `read` and
  `read_spending` over its teams only. Every human role holds `read_identity`. The developer also holds
  `read_own_usage`. The admin role holds every permission (`read`, `read_access`, `read_health`, `propose_prices`, `manage_budgets`,
  `remove_budgets`, `manage_models`, `remove_models`, `approve_models`, `approve_prices`,
  `set_prices`, `block_callers`, `review_tool_definitions`, `manage_tool_review_modes`,
  `manage_role_mappings`, `manage_agents`, and the read permissions above).
- **Team scope.** A permission held over teams only reaches the operations the OpenAPI document
  marks `x-team-scoped` (budgets, requests, decisions and spending), and only the data of those
  teams: a list holds only their rows, and naming another team, another kind of budget owner, or
  a user with no retained records in those teams, or a request with a decision of another team is refused with 403. Every other operation is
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
| `POST /users/{id}/block`, `/unblock`; `POST /teams/{id}/block`, `/unblock` | `block_callers` | Send `{"version": 1}` with the version read from the user or team. A stale version returns 409. A blocked one's next request is refused with 403. |
| `GET /budgets` | `read` | Budgets with their spending in the current period: `spent`, `remaining`, `period_start`, and `resets_at`; filter by `owner` (`user`, `team`, `organization`) and `owner_id`. A team lead sees its teams' budgets. |
| `POST /budgets` | `manage_budgets` | Add a budget for a named owner, written as in the settings file (`owner`, `id`, `period`, `limit`, and for a custom period `length` and `start`). One owner may have several budgets with different periods; a second with the same periods is refused with 409. An owner not seen yet is created as on its first request, with the default budgets of its kind (recorded as `user.create`, `team.create`, or `organization.create`); if one of those has the same periods as the new budget, it takes the new budget's limit instead. Answers with the budget as written, without spending. |
| `GET /budgets/{id}` | `read` | One budget with its spending. |
| `PATCH /budgets/{id}` | `manage_budgets` | Change the limit: `{"version": 1, "limit": "7.50"}`. Answers with the budget as written. |
| `DELETE /budgets/{id}?version=1` | `remove_budgets` | Remove a budget and its spending. |
| `GET /default-budgets` | `read` | The budgets every new user, team, or organization receives. |
| `POST /default-budgets`, `PATCH /default-budgets/{id}` | `manage_budgets` | Add or change one; records created from then on receive the defaults as they are then. |
| `DELETE /default-budgets/{id}` | `remove_budgets` | Remove one; records created from then on no longer receive it. |
| `GET /requests?user=` or `?team=` | `read` | Recent model and MCP requests for a caller, newest first. Each request lists the start time, outcome, and last decision when available. Model requests also show the model, gateway check, and cost once charged. |
| `GET /decisions?request_id=` | `read` | All audit decisions for one request with retained charges and price versions. Use `user` or `team` instead to view decisions for the latest requests from a caller. For MCP, `action` holds the method. A tool call lists the server, tool, and policy version when recorded. |
| `GET /decisions?view=decisions` | `read` | Search decisions by `user`, `team`, `model`, `server`, `tool`, `outcome` (allowed or refused), `reason`, `from` (inclusive) and `until` (exclusive), in Unix seconds. Page with `before` and `limit`. Use `view=refusals` for totals by UTC day and reason. Team leads see their teams only. |
| `GET /tool-access?user=&server=&tool=` | `read` | Why a caller does or does not see one MCP tool: whether they are blocked, what the policy says, and whether review withholds the tool. It asks the same questions as a tool list, with the team and roles of the caller's latest MCP request, and records nothing. A change at the identity provider therefore shows here only after the caller's next MCP request. Name a key with a name as `user` (`key:support#ticket-bot`), and use `team` for a team's keys without one. Not for team leads. |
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
| `GET /my/models` | `read_own_usage` | The signed-in person's policy-filtered model list and current prices. |
| `GET /spending/months` | `read_spending` | Retained calendar month boundaries, newest first. The current month has an open end. |
| `GET /team-members?team=...` | `read` | Observed members and their personal budget warnings for a team in scope. Page with `after` and `limit`. |
| `POST /import` | `remove_budgets` | Import a budget file (see below). |

A caller's request history counts whole requests per page. A tool list check (`mcp`) and response filtering (`mcp_list`) use separate request IDs. The filter logs one decision for the whole list, allowed when the list was answered. Filtering decisions by `server` also finds the lists that came from that server. Filtering by `tool` finds calls, because a list does not name its tools; releases up to 1.1 also recorded each listed tool, as `mcp_list`. To load the next page of that history, pass the first decision ID of the oldest request as `before`. In `view=decisions`, each page counts individual decisions instead. Pass its `next_before` as `before`. Records leave out tool arguments and results.

**Changes are safe to repeat.** Every change accepts an `Idempotency-Key` header: any text the
client chooses (1 to 255 printable ASCII characters without spaces), the same for every attempt
at one change. The key is claimed, and the answer stored, in the change's own transaction. A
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
error, or with two budgets of one owner and period, is refused whole.

### Dashboard

Open `/` or `/dashboard` at the public admin address. Set up [browser sign-in](#browser-sign-in)
first. The dashboard uses the shared session and loads its scripts, fonts, icons and styles
from this address. Sign out ends the session at both instances.

- Overview shows this month's totals and warnings. Spending lets you choose a retained month
  in the deployment time zone, change how totals are grouped, follow a value to its breakdown
  and download the filtered report as CSV. Finer intervals need their own retained totals.
- Budgets shows those closest to a limit first. Administrators can change limits and manage
  defaults, export settings as JSON or import a budget file. People and teams links spending,
  requests and refusals to a caller. Blocking takes effect on the next request.
- Team leads see their teams and members observed in retained activity. A warning shows
  when a personal budget reaches 80% without disclosing the limit or individual spending
  outside those teams.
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
record expires, so a delayed retry cannot charge it again. Existing totals already made keep their periods if the time zone changes.

### Browser sign-in

With `[admin.browser_sign_in]`, people sign in to the admin interface in a browser with the
deployment's identity provider, using OpenID Connect's authorization code flow with PKCE,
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
  ("Sign in with `display_name`") appears only after signing out, when the provider cannot be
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
  (`csrf`). Requests with a bearer token do not use the cookie and need neither. Changes made
  with a session are recorded with the interface `dashboard`.
- **Signing out** (the Sign out button, `POST /auth/logout`) deletes the session, so it ends at
  both instances, clears the cookie, and sends the browser to the provider's sign-out
  (`end_session_endpoint`), which returns it to the sign-in page.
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
a change within about a second. Removing the last admin mapping leaves no one able to change
mappings through the API. If that happens, add one back with SQL and raise the revision in the
same transaction, so the running instances read it:

```sql
BEGIN;
INSERT INTO role_mappings (issuer, claim, value, role)
  VALUES ('https://issuer.example.com', 'roles', 'gateway-admin', 'admin');
UPDATE data_revisions SET revision = revision + 1 WHERE area = 'role_mappings';
COMMIT;
```

**Looking up requests** by caller and by request id uses three indexes on the audit log: one
on the request id of every record, and one each on the user and the team of gateway check
records. Each audit record written therefore updates up to three more indexes. See the
[measurement of the index cost](#why-the-prototype-is-faster).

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
`mcp_agents_only = true` under `[admin]` to accept only tokens mapped to the `agent` role
at this endpoint. People then receive HTTP 403 at `/mcp` and keep their existing dashboard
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
| `read` | Read budgets and spending, users, teams, requests and audit decisions, tool reviews, refusals, the model registry, prices and the change history; holds `read_spending`, `read_prices` and `read_own_usage` too | Yes |
| `read_spending` | Read spending reports, their CSV export and the charged requests behind them | No |
| `read_prices` | Read the rate kinds, prices, sources and source runs | No |
| `read_identity` | Read its identity and roles | No |
| `read_own_usage` | Read its own spending, requests and budgets | No |
| `propose_prices` | Submit price proposals, and import agentgateway's price lists as proposals | Yes |
| `manage_budgets` | Create and change budgets and default budgets | No |
| `manage_models` | Propose models, change them, add provider routes, and add and change model groups | No |
| `approve_prices` | Approve or reject others' price proposals, never its own | No |
| `block_callers` | Block and unblock users and teams | No |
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
agent with `set_prices` edits prices directly; one without it proposes them, and nobody, person
or agent, approves their own proposal. An agent may also call the admin API directly with the
same token and the same permissions.

**The MCP interface.**

- **Transport:** Streamable HTTP, stateless. Each `POST /mcp` holds one JSON-RPC message; no
  `Mcp-Session-Id` is handed out, and either instance answers any request. `GET` and `DELETE`
  answer 405. Protocol revisions 2025-11-25, 2025-06-18 and 2025-03-26 are served.
- **Signing in:** `Authorization: Bearer <token>`, verified as for the admin API. Without a valid
  token the answer is 401 with `WWW-Authenticate: Bearer
  resource_metadata="<origin of admin.resource>/.well-known/oauth-protected-resource"`; that
  document
  (RFC 9728) names `admin.resource` as the resource and `admin.issuers` as the authorization
  servers. A request with an `Origin` other than that of `admin.resource` is refused with 403.
  A person's admin token works too, with the person's role.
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

**Upgrading.** A release from before agents does not know the role `agent`: an instance still on
it fails to read the role mappings once one has that role. Finish upgrading every instance before
adding an agent role mapping.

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
| `companion_checks_total` | `point` (`gateway`, `server`, `mcp`), `outcome` (`allowed`, `refused`, `failed`) | Checks answered, `mcp` counting the MCP hook's requests and tool lists. `failed` means a stage failed or the audit record could not be written, and the request was refused (503, or for MCP `temporarily_unavailable`), or a tool list is over `mcp.max_tools_per_list`. |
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

In the spending metrics, `user` is `issuer#subject` and is empty for an API key; `team` and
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
crates/companion/container-test.sh companion   # starts it with Postgres and checks its health
```

The image is distroless and runs as an unprivileged user. Mount the settings file at
`/etc/companion/companion.toml` (or set `COMPANION_CONFIG`), with the listen addresses set to
`0.0.0.0` so the service is reachable from outside the container, and keep the container on a
private network: the service has no authentication of its own on these ports.

## Logs

Logs go to standard error. They carry the request id the service handed out, the check point,
the failing stage, and SQLSTATE codes with a fixed category, but never Postgres's own message
(which can quote the bytes it refused), a token, a claim, an API
key's metadata, a model name, or Postgres's error detail, which can quote a row's values.

## Tests

Unit tests need no database: `cargo test -p companion`. Tests against a real Postgres and the
pinned agentgateway image are in
[`crates/behaviour-tests/tests/companion/`](../behaviour-tests/tests/companion/), because they
need Docker: `cargo test -p behaviour-tests --test companion`. The behaviour tests'
[README](../behaviour-tests/README.md#companion-service-tests) lists what each one shows.

## Speed

**Target.** The gateway check and the server check together add at most 10 ms at the median and
50 ms for the slowest 1% of requests at 64 concurrent requests; the service handles at least
5,000 requests per second across two gateway instances on comparable hardware; and it causes no
refusals in steady state.

**The first standard run on 2026-12-16 met the target, including with Cedar.**
At 64 concurrent requests on [cb589ea](https://github.com/chrisbennight/agentgateway-plus-plugins/commit/cb589ea787f1bea954b9571d08492e6743d92bab2b957eb991bf4fad7498dec9),
the two gateways returned HTTP 200 for all 226,720 requests with the
companion alone and all 195,711 with Cedar. A cold start was different. In the first 20 seconds
of the Cedar run the gateways refused 96 requests. Later tests also saw refusals under load.
The service cannot guarantee this rate on shared hardware.

### Measurements on a quieter host

The Apple M6 host (12 cores) had a one-minute load average of 2.66 before the build, compared
with 13 to 21 during the [earlier busy run](#earlier-measurements). This was still a shared
machine. Docker 29.5.2 ran in Colima with 8 CPUs and 12.5 GB of memory. Both
implementations used the same load generator, instant fake model, two agentgateway 1.8.1
instances, PostgreSQL 19 and four audit writers. The prototype shared up to 48 database
connections across checks, audit writes and charges. The companion had separate pools of up
to 48 general connections, eight for audit writes and four for charges. In both cases the
gateways sent cost reports directly to the service, bypassing the collector.

Run from the repository root with Docker Compose and cosign available. Use dedicated
Compose project names. The scripts remove those projects and their volumes.

```sh
COMPOSE_PROJECT_NAME=companion-bench-47 crates/companion/bench/run.sh build
COMPOSE_PROJECT_NAME=companion-bench-47 crates/companion/bench/run.sh throughput baseline companion
COMPOSE_PROJECT_NAME=ledger-prototype-bench-47 crates/ledger-prototype/bench/run.sh throughput direct
COMPOSE_PROJECT_NAME=companion-bench-47 crates/companion/bench/run.sh throughput cedar
```

Each configuration starts with a fresh database, 20 seconds of traffic and a checkpoint.
Each row below is the 30-second measurement at 64 concurrent requests after the runs at 1 and
16, with an additional five seconds of warm-up at each concurrency. Throughput counts successful
responses. Latency covers those successes only. Added latency subtracts the corresponding
percentile of the companion's gateway baseline, before rounding. The prototype uses a
different route, so the comparison with that baseline includes the route difference.
The load columns are the one-minute averages on the host and VM just before each run. Flush
time is the separate `pg_test_fsync` measurement of a single `fdatasync` call.

| Configuration | Requests/s | Median / 99th percentile | Added median / 99th percentile | Host / VM load | Flush |
|---|---:|---|---|---|---:|
| Gateways alone | 67,187 | 0.90 / 2.18 ms | — | 5.58 / 6.43 | 0.159 ms |
| Companion, allow signed-in callers | 7,557 | 7.35 / 26.94 ms | 6.45 / 24.76 ms | 4.75 / 5.93 | 0.175 ms |
| Ledger prototype, direct | 11,146 | 5.33 / 12.47 ms | 4.43 / 10.29 ms | 6.57 / 7.04 | 0.826 ms |
| Companion with Cedar | 6,524 | 8.55 / 33.47 ms | 7.65 / 31.29 ms | 6.85 / 5.52 | 0.207 ms |

**Startup and storage.** With Cedar, the first 20 seconds at 32 concurrent requests returned
102,985 successes and three bursts of 32 HTTP 403s. By the first histogram snapshot, eight
audit batches had taken over 500 ms. Checks wait for those writes, and the gateway waited only
300 ms for a check in this benchmark. The audit log recorded only allows. The counts are consistent with
timeouts, but do not identify the cause of each refusal.

The benchmark starts the timer for the first histogram snapshot before launching the load
container. The generator starts its own timer after setup. The interval between snapshots
can therefore include part of the warm-up and extend beyond the 30-second measurement.
For the 64-client runs the snapshots showed a median audit batch time of about 1.4 ms
with or without Cedar and no batch over 250 ms. Check startup separately before admitting traffic. Monitor
gateway refusals as well as audit write latency, especially when PostgreSQL is
[allocating new log files](../../docs/ledger-prototype.md#findings-along-the-way).

### Why the prototype is faster

The companion handled 32% fewer requests per second than the direct prototype in the first
standard run. To narrow down the cost, we also changed one factor at a time on disposable
benchmark stacks at cb589ea. Each started from an empty database, ran 32 clients
for 20 seconds and checkpointed. We then went straight to 64 clients for five seconds of
warm-up and 30 seconds of measurement. We repeated each comparison in reverse order. The
numbers below are successful requests per second. Parentheses show HTTP 403 counts where
nonzero. The modified settings were diagnostic only.

| Configuration | First pass | Second pass | Database log bytes per decision, first / second |
|---|---:|---:|---:|
| Companion without Cedar | 7,762 | 5,807 (50) | 1,568 / 1,338 |
| Same, with the test model name fixed at the listener | 7,253 | 7,529 | 1,594 / 1,578 |
| Same as original companion, with smaller identity metadata | 8,070 (49) | 7,640 | 1,559 / 1,534 |
| Direct prototype | 11,357 | 11,543 | 675 / 673 |
| Prototype with larger audit rows | 11,149 | 11,318 (12) | 831 / 826 |
| Larger rows plus five audit indexes | 9,413 | 9,175 | 1,479 / 1,481 |

- **Audit rows and indexes.** Adding a generated UUID and 59 bytes of text to each
  prototype decision increased its average row size from 158 to 234 bytes
  (`pg_column_size`), matching the companion without Cedar. Throughput fell about 2%.
  Adding indexes for the decision ID, request lookup, allowed server attempts, user and
  team histories then cost another 16–19%. These follow the companion's
  [audit migrations](src/migrations/), using the prototype's route and backend stages.
  Index space rose from about 60 to 299 bytes per decision, close to the companion's
  295–303. These indexes support charge matching and administrator lookups. Keeping them
  is worth the measured cost.
- **Reading the request.** Substituting the single test model for
  `json(request.body).model` at the listener made throughput worse in one pass and
  better in the other. Sending only issuer, subject, team and organization instead of
  all claims and omitting the unused key field at both checks kept token type checks
  intact. It gained 4% in the first pass. The second comparison includes the slower
  companion run with refusals. Neither change consistently recovered the gap to the
  prototype. Keep the model and identity checks for the full range of callers.
- **Storage.** Both databases used `fsync`, synchronous commits, full page writes,
  `fdatasync` and the same 80 MB minimum and 1 GB maximum write-ahead log sizes.
  The last column divides the change in the log insertion position by new audit rows
  from the checkpoint through the timed load, including its warm-up and a second to
  drain reports. It includes all database writes, including charges. The extra
  indexes account for much of the increase. Three audit batches exceeded 250 ms in
  the slower companion pass after the checkpoint, compared with none in the first
  pass. The shorter warm-up did not consistently prevent refusals. Keep durable writes
  and check both flush times and the slowest audit batches on the deployment's storage.

These short trials cannot assign the remaining difference to a single cause. Even with
similar audit rows and indexes, the prototype handles a narrower check and charge path.
It lacks the companion's model routing and administrative block checks. We accept the
remaining throughput difference for this workload because the companion met the target
in the first standard run while retaining those checks.

### Repeat on a busier host

On [e7278f9](https://github.com/chrisbennight/agentgateway-plus-plugins/commit/e7278f93af9d793b249017bba632c1c11d9b6930f5922cf6541743bed12f3e8f)
we repeated the standard runs with Cedar before the prototype. At 64 clients the baseline
was 59,988 requests/s (0.98 ms median, 2.72 ms at the 99th percentile). The companion
managed 4,609 requests/s with 9.31 / 63.70 ms added and 136 HTTP 403s. With Cedar it managed
2,677 requests/s with 16.21 / 121.33 ms added and 120 HTTP 403s. Both missed the target.
Both recorded only allows in their audit logs. Each pair of 64-client histogram snapshots
showed eight audit batches over 250 ms. The snapshots cannot establish how many occurred
during the timed requests.

Host load rose from 6.08 before the baseline to 12.22 before the prototype, with VM load
reaching 15.29. Another Compose test was active when the run ended. Even the unchanged
prototype fell to 2,929 requests/s and the flush test took 0.948 ms. The revision and load
both changed, so this is unsuitable for measuring the effect of the code change.

### Earlier measurements

Two runs on the same shared laptop
within an hour gave opposite answers (see below). Both used
[`bench/run.sh`](bench/run.sh) (`run.sh build`, then `run.sh throughput`) on 2026-12-09:
Postgres, the service, two agentgateway 1.8.1 instances, and a fake model that answers at once, all in Docker
on one private network, with the gateway configuration in [`bench/gateway/`](bench/gateway/).
The load generator and fake model are the ledger prototype's `ledger-bench` tool, used unchanged:
1,000 users in 50 teams in 5 organizations, so each server check reads 6 budgets; every check
writes its audit record before answering, and every request is charged from its cost report.
Each row is 30 seconds after 5 seconds of warm-up. "Added" is the latency with the service
minus the gateways alone (`baseline.yaml`: the same sign-in and route, without checks or cost
reports) at the same concurrency. The first run:

| Concurrent requests | Gateways alone | | | With the service | | | Added | |
|---|---|---|---|---|---|---|---|---|
| | requests/s | median | slowest 1% | requests/s | median | slowest 1% | median | slowest 1% |
| 1 | 1,355 | 0.22 ms | 6.2 ms | 517 | 1.6 ms | 6.4 ms | 1.4 ms | 0.2 ms |
| 16 | 9,977 | 0.87 ms | 9.3 ms | 1,642 | 7.9 ms | 41 ms | 7.0 ms | 32 ms |
| 64 | 23,666 | 2.2 ms | 10 ms | 2,526 | 21.7 ms | 68 ms | 19.5 ms | 58 ms |

- **No refusals:** every one of the 207,679 measured and warm-up requests was allowed at both
  checks and answered 200, and no stage failed. 206,856 had been charged when the counters were
  read; the rest of the cost reports were still on their way.
- **Not CPU-bound:** at 64 concurrent requests the service used about 0.26 CPU cores, Postgres
  0.38, and each gateway 0.3. Each check waits for its audit batch to be flushed to disk, and on
  this machine at that time an audit batch took about 5 ms at the median (a few hundred
  microseconds when the prototype was measured).
- **The machine was much busier than during the prototype's measurement:** an Apple M6 laptop
  with 12 cores (Docker in a Colima virtual machine with 8 CPUs), shared with other jobs, with a
  load average of 13 to 21 against 5 to 10 then; one disk flush took 0.16 to 1.7 ms. The gateways
  alone handled 23,666 requests per second against 54,160 then. Run again right afterwards on the
  same machine, the prototype handled 4,158 requests per second at 64 concurrent requests (7,251
  in its own measurement) with a 13.5 ms median and 50 ms for the slowest 1%, and refused 67
  requests by the gateway's timeout. A short repeat of the service's run minutes later gave 805
  requests per second with a 27 ms median. The numbers above therefore say more about this
  machine at that moment than about the service; the comparison with the prototype, which met
  the speed now set as the target on a quieter machine, is the more reliable signal.
- The service is slower than the prototype under the same conditions (2,526 against 4,158
  requests per second). Known differences: the gateway check runs at the listener and buffers
  the body to read the model, each check carries three more metadata entries (decoding the token
  header twice), and audit records are larger. See the [later comparison](#why-the-prototype-is-faster) for the measured costs.

**Time each check takes.** A second run of the service alone (`run.sh throughput companion`),
about half an hour after the first, saved the service's own check duration histogram before
and after each measured period and read each check's median and 99th percentile from it
(interpolated within the histogram's buckets, so they are only as fine as the buckets: 0.5, 1,
2, 3, 5, 7.5, 10, 15, 25, 50 ms, ...). These are the times inside the service, from receiving a
check to answering it, without the gateway's own work:

| Concurrent requests | Requests/s (end to end) | Median / slowest 1% (end to end) | Gateway check: median / 99th percentile | Server check: median / 99th percentile |
|---|---|---|---|---|
| 1 | 531 | 1.7 ms / 5.3 ms | 0.37 ms / 2.4 ms | 0.69 ms / 2.9 ms |
| 16 | 1,387 | 8.0 ms / 43 ms | 2.1 ms / 24 ms | 2.6 ms / 24 ms |
| 64 | 5,533 | 8.9 ms / 43 ms | 2.2 ms / 23 ms | 2.8 ms / 24 ms |

The laptop's load average was 17 to 26, and one disk flush took 0.2 to 0.29 ms. Every one of the
287,147 requests was allowed at both checks. In this run, at 64 concurrent requests, the service
handled more than 5,000 requests per second, and against the gateways-alone baseline of the
first run (2.2 ms median, 10 ms slowest 1%) it added about 6.7 ms at the median and 33 ms for the
slowest 1%, within the target; the two checks' own times (about 5 ms together at the median)
account for most of that. The first run, on the same machine, missed the target by a factor of
two, so neither run settles it. The 16-request row, with fewer requests per second than the
64-request row, shows how much the machine's load changed from minute to minute.

### With the Cedar policy service

The two December 9 runs immediately above used `kind = "allow-signed-in"`, so no check asked the Cedar policy service.
`run.sh throughput cedar` measures the same setup with
[`bench/companion-cedar.toml`](bench/companion-cedar.toml): both checks ask the policy service
([`crates/cedar-pdp`](../cedar-pdp/README.md), the example schema, and the one policy in
[`bench/cedar/`](bench/cedar/bench.cedar), which allows every request), with the deployment's
150 ms limit. `run.sh throughput baseline companion cedar` measures all three one after another.

Since the service began refusing token issuers that are not http or https URLs, it had refused
every request of the load generator, whose tokens named the issuer `ledger-bench`, with 401. The
tool now names `http://ledger-bench`, and both measurement settings read the organization from
the tokens' `org` claim, so each server check reads all 6 budgets as described above.

Measured on 2026-12-09 (between 22:57 and 23:15 local time), in two runs about ten minutes apart:
`run.sh throughput baseline companion cedar`, then `run.sh throughput cedar baseline`. The machine
was the same shared Apple M6 laptop (12 cores; Docker in a Colima virtual machine with 8 CPUs and
12 GB), with a host load average of 4.3 to 6.3 and a virtual machine load average of 3.7 to 12;
one disk flush took 0.14 to 0.28 ms. Each row is 30 seconds after 5 seconds of warm-up. "Added"
is the time the two checks add to a request: the latency with the checks minus the gateways
alone (`baseline`) in the same run and at the same concurrency. The latencies are of answered
requests (status 200) only; requests refused with 403, such as those in the first run below, are
counted separately and are not in these percentiles.

| Concurrent requests | Run | Gateways alone: median / slowest 1% | Both checks with Cedar: requests/s, median / slowest 1% | Added by both checks with Cedar: median / slowest 1% | Without Cedar (`companion`, first run): added median / slowest 1% |
|---|---|---|---|---|---|
| 1 | first | 0.11 ms / 0.17 ms | 397, 1.7 ms / 13.9 ms | 1.6 ms / 13.8 ms | 0.86 ms / 2.1 ms |
| 1 | second | 0.12 ms / 0.20 ms | 690, 1.4 ms / 2.9 ms | 1.3 ms / 2.7 ms | |
| 16 | first | 0.32 ms / 1.2 ms | 3,199, 3.8 ms / 10.7 ms | 3.5 ms / 9.5 ms | 2.6 ms / 9.6 ms |
| 16 | second | 0.30 ms / 0.72 ms | 3,521, 4.2 ms / 10.1 ms | 3.9 ms / 9.4 ms | |
| 64 | first | 0.90 ms / 2.3 ms | 7,015, 8.1 ms / 31.3 ms | 7.2 ms / 29.0 ms | 5.4 ms / 9.6 ms |
| 64 | second | 0.89 ms / 2.2 ms | 7,340, 8.2 ms / 17.4 ms | 7.3 ms / 15.2 ms | |

Inside the service (its check duration histogram, interpolated within buckets), each check with
Cedar took 0.4 to 0.75 ms at the median with one request at a time, 1.5 ms at 16, and 2.6 ms at
64; the slowest 1% took 1.1 to 6.2 ms, 4.9 ms, and 7.6 to 12 ms. Without Cedar the same checks
took 0.26 ms, 1.1 to 1.2 ms, and 1.9 ms at the median. The policy service used about half a CPU
core at 64 concurrent requests.

- **Within the target, with one exception:** at 64 concurrent requests both runs handled more
  than 5,000 requests per second, with 7.2 to 7.3 ms added at the median and 15 to 29 ms for
  the slowest 1%. But in the first run agentgateway refused 143 requests with 403 (20 at 16
  concurrent requests, 123 at 64), while the companion service's audit log shows every check it
  answered allowed. These are agentgateway's own refusals when a check gets no answer within its
  300 ms limit (`failureMode: deny`). They came in bursts: 123 of them in one second, in which
  the gateways answered a fifth of their usual number of requests, so something stalled for
  longer than 300 ms. The second run, and the run without Cedar, had no refusals. The prototype
  had refusals of the same kind on this machine (see above). See the [quieter run](#measurements-on-a-quieter-host) for the startup results.
- **Noisy at one request at a time:** the two runs' slowest 1% at one request differ fivefold
  (13.8 ms and 2.7 ms added), while the medians agree within 0.3 ms. The machine's load changed
  from minute to minute (see [the measurements above](#speed)).
- Cedar adds about 0.4 to 0.7 ms at the median per request at one request at a time, and about
  1.9 ms at 64, over the same checks without it: two HTTP calls to the policy service per
  request, each about 10 µs of evaluation (see [cedar-pdp's latency](../cedar-pdp/README.md#latency)).

## The first slice

[`examples/companion/companion.toml`](../../examples/companion/companion.toml) is the settings
file for the first working slice, matching the other examples: the `general` group with the chat
model `general-chat` and the embedding model `general-embed`, the `premium` group with the chat
model `frontier-large`, and the `kserve-fraud` group with the KServe model `fraud-detector` (the
groups of [`examples/agentgateway`](../../examples/agentgateway/README.md), imported at the first
start with every model pending until an admin approves it; a model in none of them gets 403), the
Cedar policy service at `cedar-pdp:8180` loaded with
[`examples/cedar`](../../examples/cedar/README.md), and Postgres at `postgres:5432`. Its
`budgets.initial` gives the `ml-platform` team (alice and bob in
[`examples/keycloak`](../../examples/keycloak/README.md)) $1.00 a day, in UTC; it is added at the
first start, and starting again adds nothing. Its `[admin]` section turns on the admin interface
for Keycloak's tokens: the demo user erin has the admin role and frank the viewer role.

With the example rules, alice (ml-platform, researcher) may use both models, dave (support, no
role) may chat but is refused the KServe model with 403 at the gateway check, and once
ml-platform's charges reach $1.00 its members get 429 until the next day (UTC).
`first_slice::the_first_slice_runs_end_to_end_and_refuses_when_the_policy_service_is_down` runs
exactly this behind agentgateway.

## Not built yet

These belong to later work; the places they plug in are in place:

- **Linking refusals and timeouts to requests**: a request refused at the gateway check gets an
  id only in its audit record (the refusal does not carry it), and a check the gateway timed out
  is recorded with the service's decision, not what the caller received.
- **Budget reading**: its HTTP routes answer 501.
- **`GET /v1/models/{id}`** (one model's details) is not served: the gateway check refuses it
  with 404 (`unsupported_path`); the model list shows each caller the models they may use.
- **Connections to Postgres are not encrypted.** Run Postgres on a private network until TLS is
  added.
