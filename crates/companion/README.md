# companion: the companion service

The service agentgateway calls before each request and before each server attempt (see
[the design](../../docs/design.md)). It provides:

- a gRPC `ext_authz` service for the gateway check and the server check, running one request
  pipeline that the outcomes plug into (see [The check pipeline](#the-check-pipeline));
- a receiver for agentgateway's cost reports, which charges each request once (see
  [Cost reports](#cost-reports));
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

# Each server group and the models it serves. A model belongs to at most one group. Group names
# become the value of the x-agw-plus-model-group header, so they are printable ASCII without spaces.
# Neither group nor model names may hold control characters, quotes, or backslashes.
[model_groups]
group-a = ["model-a", "model-b"]
group-k = ["fraud-detector"]

# Required, with no default. "cedar" asks the Cedar policy service on every check (see
# "The policy check" below).
[policy]
kind = "cedar"
url = "http://cedar-pdp:8180"   # http://host:port only; plain HTTP on a private network
timeout_ms = 150              # optional; 1 to 250, inside agentgateway's shortest example check timeout of 300 ms
# kind = "allow-signed-in"    # instead: every signed-in caller may use every model in a group.
#                             # Only for tests and trying things out; never a default.

[sign_in]
model_resource = "https://models.example"  # required with admin or MCP
# mcp_resource = "https://mcp.example.test/mcp"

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

[prices]                      # optional; see "Prices" below
file = "/etc/companion/prices.toml"   # our price list (crates/price-list)

[reconciliation]              # optional; see "Prices" below
gateways = ["http://agentgateway:15020/metrics"]   # every agentgateway instance's metrics
interval_seconds = 15         # optional: how often to compare
settle_seconds = 60           # optional: how long a report may take; also how long a difference must last
horizon_seconds = 86400       # optional: how far back the comparison adds up; at least 2 × settle + 2 intervals
tolerance = "0.01"            # optional: dollars of disagreement that raise no alert

[admin]                       # optional: the admin interface; left out, there is none
resource = "https://admin.example"
listen = "127.0.0.1:9200"     # optional; this machine only by default

[[admin.issuers]]             # whose access tokens admins sign in with
issuer = "https://issuer.example"
jwks_url = "https://issuer.example/keys"   # its published signing keys; https only
# audiences = ["admin-id"]                 # optional additional admin identifiers
# allow_insecure_http_for_demo = true      # DEMO ONLY: permits an http:// jwks_url (see below)

[log]
level = "info"                # optional: error, warn, info, debug, or trace
```

Unknown settings are refused, so a misspelt setting cannot silently fall back to a default. An error names the file, the line and column, and one of
these categories: invalid syntax, wrong type, unknown
setting, missing setting, or invalid value (or, for the checks the service adds, the rule
broken). It never repeats the file's text, the parser's message, or a configured value.

## Connections

Each instance opens up to `pool_size` + 2 × `audit_writers` + `charge_pool_size` connections,
plus 4 for the admin interface and 6 for realtime sessions, each pool only as it needs them.
With the defaults that is 48 + 8 + 4 + 4 + 6 = 70. Add this up over every instance that uses the
database, during a rolling upgrade too, and keep the total below Postgres's `max_connections`
(100 by default, 3 of them reserved for superusers) with room left for administration and
migrations. The example settings run two instances with `pool_size = 16`: 38 each, 76 together.

## Stopping

On SIGTERM or Ctrl-C the service stops accepting connections on all its ports, lets the calls
in progress finish (checks waiting for their audit record, cost report exports waiting for their
charge), and then exits. If they have not finished within 20 seconds it exits with an error. A
deployment must give the container more than 20 seconds between the stop signal and killing it
(Docker's default is 10 seconds; set `stop_grace_period: 25s` in Compose, as
[`bench/compose.yaml`](bench/compose.yaml) does, or a longer termination grace period
elsewhere). A
stop that comes while startup is still waiting, for Postgres or for another instance's
migration, ends it at once: a migration in progress is cancelled inside Postgres, an instance
waiting for another's migration stops asking for the lock, and the service exits without taking
any checks. Until startup is done, the check and cost report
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
| Model routing | built in | The gateway check refuses a body marked as larger than the gateway holds (`frontendPolicies.http.maxBufferSize`) with 413 (`body_too_large`). It maps the model (from the body, or from the path under `/v2/`) to its group and sets `x-agw-plus-model-group` and `x-agw-plus-model` (the model it routed on); a model in no group gets 404. Requests to `/v1/models`, `/models`, `/v2`, `/v2/health/live`, and `/v2/health/ready` are allowed, whatever model the body names, with the group header removed and a new request id (the model list finds the caller by it). Any other path is refused with 404 (`unsupported_path`) unless the policies have an action for it (see [The policy check](#the-policy-check)), whichever policy is configured, so APIs this deployment does not check and price (image variations, audio translations, files, MCP, and others) never reach a server group; a supported path naming no model gets 400. Except for [realtime sessions](#realtime-sessions), a request asking to switch protocols (an `upgrade` header, such as WebSocket) is refused with 400 (`upgrade_not_supported`) at both checks. The server check requires a model in a group that is the model the gateway check routed on (`x-agw-plus-model`); any other gets 400 (`model_mismatch`). | |
| Policy | `PolicyStage` | `CedarAuthzen`: asks the Cedar policy service over AuthZEN (see [The policy check](#the-policy-check)); a deny is 403. `AllowSignedIn` only when the settings name it. | |
| Budget | `BudgetStage` | `LedgerBudgets`: at the server check, every budget of the caller's user, team, and organization is read in one query, and their ids are recorded with the decision; a used-up one refuses with 429, a body naming the budget, its period, and its reset time in the configured time zone, and `retry-after` (see [Budgets](#budgets)). | |
| Audit | `AuditStage` | `AuditLog`: the decision is written to Postgres with group commit before it is returned (see [The audit log](#the-audit-log)). | reconciling the audit log with agentgateway's access log |

The first step that refuses decides, and later steps do not run; the decision is always
recorded. If any step fails (returns an error), the request is refused with 503 and a
`retry-after: 1` header; if the audit record cannot be written, even an allow is refused with
503, so nothing is allowed without a durable record. Each stage is a trait with one method, so
later work replaces one implementation without touching the others; the tests wrap the
service's own stages to break each one.

### Users, teams, and organizations

[`src/callers.rs`](src/callers.rs) keeps a record of every user (`issuer#subject`), team, and
organization a signed-in caller has named, in the `users`, `teams`, and `organizations` tables.
At each gateway check of a signed-in caller, one statement, using the connection pool the checks
already use:

- creates the user, team, and organization records that do not exist yet (an API key has a team
  and maybe an organization, but no user). Each insert skips an id that already exists (`ON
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

**Admin rights from claims.** `sign_in.admin_claims` lists the token claim values that grant a
role in the admin interface: `admin` (may make changes) or `viewer` (may only read). Each entry
names the issuer, the claim, and the value; a claim matches when it is that text or a list
containing it. The list is empty by default, so no claim grants anything unless named, and an API
key never does. `AdminAccess` in [`src/check/identity.rs`](src/check/identity.rs) applies it in
[the admin interface](#the-admin-interface). With an admin interface configured, every issuer
named here must be in `admin.issuers`, since only those issuers' tokens are verified.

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
| subject | type `user`. With an access token, id `issuer#subject` (the user the budgets and audit log name). With an API key, id `apikey:<team>`: agentgateway passes on the key's metadata but nothing identifying the key, so all keys of a team are one subject, and policies allow keys by team. Properties `team` and `organization` when known, and `roles` (possibly empty). |
| action | From the path: `/v1/chat/completions` is `chat`, `/v1/responses` (the Responses API) is `responses`, realtime is `realtime`, speech is `speech`, transcription is `transcribe`, `/v1/images/generations` is `generate_image`, `/v1/images/edits` is `edit_image`, `/v1/embeddings` is `embeddings`, `/v1/messages` is `messages`, `/v2/models/{name}/infer` (optionally with `/versions/{version}` before `infer`) is `infer`, and KServe's model metadata and readiness paths (`/v2/models/{name}`, `.../ready`) are `list`, since they only show the model exists. The gateway check refuses every other path with 404 before the policy step; should one reach the policy step, it is refused with 403 without asking. |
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
| `point` | `gateway`, `server` (a server attempt), `list` (a model list), `mcp` (a request the MCP hook decided), or `mcp_list` (whether one tool was shown in a tool list). |
| `server_label` | The server about to be tried, at a server check; the MCP server, for a tool call or a tool in a tool list. |
| `tool` | The MCP tool called or listed, as its server names it. |
| `action` | What the request asked to do: the policy action (`chat`, `responses`, `embeddings`, `messages`, `speech`, `transcribe`, `generate_image`, `edit_image`, `realtime`, `infer`, `list`), `list_models` for a model list path at the gateway check, `server_status` for KServe's server-level paths; empty for any other path. For MCP, the method, such as `tools/call` or `tools/list`. |
| `caller_kind`, `user_id`, `team_id`, `org_id`, `roles` | Who asked: `token` or `api_key`, the user (`issuer#subject`), team, organization, and roles (a JSON array), once a caller is identified. |
| `model`, `model_group` | The model and its server group. |
| `allowed`, `status`, `reason` | The decision, the HTTP status answered (200 for an allow), and why, in fixed words. For a model in a served model list: whether it was shown, 200, and `shown in the model list` or `hidden from the model list`. |
| `policy_version`, `policy_reason` | The version of the Cedar policies that decided and the policy service's reason, when it was asked. |
| `input_characters` | Unicode scalar count for speech at the gateway. |
| `image_count`, `image_size`, `image_quality` | Requested image count, size, and quality. |
| `audio_rate_nanos`, `image_rate_nanos` | Historical rates. New approvals leave these empty. |
| `price_version` | The SHA-256 digest of the price list at decision time, prefixed with `sha256:`. Empty when no list is configured. New local audio and image charges record the list version used when the completion report arrives. |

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
DELETE FROM realtime_sessions WHERE claimed_at < now() - interval '1 day';
DELETE FROM model_list_claims WHERE claimed_at < now() - interval '1 day';
```

`realtime_sessions` prevents upgrade approvals from being reused. Charges require both the session claim and the audit records. The example cleanup intervals assume the 60-second session limit. If you allow longer sessions, keep both sets of records until every session ends and its final charge finishes.

`model_list_claims` holds the model list request ids already used (see
[The model list](#the-model-list)); a row is needed only for seconds, so old rows can go.

**A request's cost and its records.** The `charges` table holds each request's final cost under
the request id. Realtime charges append a colon and the SHA-256 digest of the response id. Sum those charges for a session.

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
"object": "model", "created": 0, "owned_by": <group>}]}`), chat and KServe models alike.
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

The policy service accepts at most 1,000 questions in one request, so `model_groups` may list at
most 1,000 models. The batch answer is read up to 16 KiB per model plus 1 KiB (about 16 MiB for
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

The service answers agentgateway's `ExtMcp` hook on the check address. The [tested route](../behaviour-tests/tests/companion/mcp.rs) uses a `remote` processor and the [HTTP transport rule](../../examples/agentgateway/mcp-transport.cel) as its sole `policies.authorization.rules` entry under `allow`. Set `statefulMode: stateless` on the MCP backend. The rule allows GET requests for the protected resource metadata and POST requests for MCP 2026-07-28 on `/mcp` that include an ID and omit a session header. Before dispatch, it blocks initialization, session reuse, event stream GETs, deletion, notifications, subscriptions, and completions. Agentgateway verifies that the method header matches the JSON body. No session key is needed.

Use upstream servers that handle 2026-07-28 requests without initialization. A server that requires a legacy session cannot participate, including alongside a modern server.

- **Sign-in.** Set `sign_in.mcp_resource` to the public gateway MCP URL. Use the same URL for the route's protected resource metadata and as the sole incoming audience across all upstreams. The companion also requires `sign_in.model_resource` to distinguish model tokens and rejects mixed API audiences before dispatch. The processor forwards verified claims and the token type on every request. Blocked callers and teams are refused.
- **Discovery and tool lists.** After sign-in, `server/discover` and `tools/list` can run. With multiple servers, tool names use the server name and an underscore as a prefix. The companion lists a tool only if an admin has approved that exact definition and Cedar could permit a call.
- **Calls.** On each `tools/call`, the companion checks for recorded approval and asks Cedar to evaluate the caller, server, tool, and arguments. A direct call before discovery is refused. Hidden, unknown, and refused tools all return `This request is not allowed.` See [MCP tools](../cedar-pdp/README.md#mcp-tools).
- **Records and failures.** The audit log stores one `mcp` record per checked request and one `mcp_list` record per listed tool, omitting arguments and results. Tool calls and lists require Cedar. If the companion cannot answer, the default `failClosed` setting refuses the request with JSON-RPC error -32603. Use a short timeout because the gateway otherwise waits up to 10 seconds.

The processor checks each supported request and filters the returned tool list.

```yaml
mcpGuardrails:
  processors:
  - kind: remote
    host: companion:9000
    methods:
      server/discover: request
      tools/call: request
      tools/list: full
    metadata:
      claims: jwt
      tokenType: >-
        unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ
    policies: {http: {requestTimeout: 300ms}}
```

The tested configuration is in
[`crates/behaviour-tests/tests/companion/mcp.rs`](../behaviour-tests/tests/companion/mcp.rs).

### Review MCP tool definitions

Every server requires review. For each ordinary `tools/list` response, the companion creates a fingerprint of the entire tool definition, including descriptions, schemas, annotations, and extra fields. It sorts object keys before computing the SHA-256 digest. After PostgreSQL records a new or changed version, that version receives a new review ID and calls are blocked. Discovering the same version again keeps the existing decision. A rejected version stays hidden until PostgreSQL records another version.

If the database cannot record discovery, the companion rejects the list. After recovery, calls continue using the last recorded approval until discovery succeeds. Each server must give its tools distinct names. If a server returns multiple definitions for the same name, only one version is available for review. Before returning any definition, the companion checks every one against the approved fingerprint.

Run the [review command](../../examples/clients/mcp-review.py) with Python 3. Pass the admin service origin using `--url`. HTTPS works for remote access, while plain HTTP works only on loopback. Pipe an admin API access token to standard input for each command. The examples use 42 as the review ID.

Run `pending` to find a review, and pass `--before` with `next_before` to fetch another page. Run `compare 42` to view the current definition alongside the last approved version. Treat the content as untrusted data. Run `approve 42` or `reject 42` only after checking the definition. A stale decision returns 409. Read `/changes?target_kind=mcp_tool` to see who made each decision, when it happened, and which server, tool, review ID, and fingerprint were involved.

This check covers only versions seen during normal discovery. The companion trusts the server to run the tool and does not monitor tool code, inspect tool results, poll for updates, or fetch definitions on each call.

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
  charged when agentgateway's cost report arrives (see [Cost reports](#cost-reports)). A caller can
  therefore go over a limit by the cost of their requests not yet charged when it ran out.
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

## Cost reports

The receiver is an OpenTelemetry (OTLP) log receiver over gRPC ([`src/charging.rs`](src/charging.rs))
for agentgateway's access log records, which reach it through an OpenTelemetry Collector with a
disk-backed queue and unlimited retries (agentgateway itself does not resend a failed export).
Each record carries the request's cost (`agw.ai.usage.cost.total`, as text such as `"0.025"`) and
the request id (`agw_plus.request_id`, copied by the access log from `x-agw-plus-request-id`):

```yaml
frontendPolicies:
  accessLog:
    add:
      agw_plus.request_id: 'request.headers["x-agw-plus-request-id"]'
    otlp:
      host: otel-collector:4317   # which forwards to the companion service's cost_reports port
```

- A whole export is charged in one transaction, and the receiver answers only after it commits.
  If charging fails it answers `UNAVAILABLE`, which the collector retries; it never answers with
  a code the collector treats as permanent. Exports compressed with gzip, the collector's default,
  are accepted.
- Each request is charged once, keyed by its request id, however often its report arrives. A
  request is charged only if its gateway check and at least one server check allowed it (without
  an allowed server attempt no model answered). The cost is added to exactly the budgets its last
  allowed server check read, recorded with that decision in the audit log (`budget_ids`), so a
  budget added after the check is not charged for it and one removed since is skipped; it counts
  in the period in which the request started (its gateway allow). Charges are inserted in request
  id order and running totals updated in key order, so overlapping exports cannot deadlock.
- Charging uses a connection pool of its own (`database.charge_pool_size`), so a burst of checks
  cannot keep cost reports from being charged, nor a burst of reports keep checks waiting.
- One record cannot fail an export: a request id the gateway check could not have handed out, or
  a provider cost used for billing that is present but not a non-negative decimal (text such as `"0.025"`, or a number) or
  is above $10,000, is refused, logged, and counted, and marks no model as unpriced; running totals
  stop at the largest 64-bit count; a report whose request id has no gateway allow or no server
  allow is counted as unmatched. Each outcome is a value of `companion_cost_report_records_total`. Speech and locally priced images use the saved quantity and the rate in effect when the report arrives.
- Each charge adds to the spending metrics (see [Metrics](#metrics)), with the token counts the
  report gives (`gen_ai.usage.input_tokens` and `gen_ai.usage.output_tokens`), and records the
  price version in `charges.price_version`. Local media charges record the version used at report time. Older image approvals with a rate but no size or quality still use their original rate and gateway version. Other charges use the last allowed server version.
- A token report without a cost can show that a model has no price (see [Prices](#prices)). If the service cannot save the refusal, it returns `UNAVAILABLE` so the collector retries.
- **KServe inference calls** are passed through unchanged, so agentgateway reads no token counts
  and their records carry no cost. Their record still arrives when the call finishes, with the
  request id, the path (`url.path`), and the status answered to the caller
  (`http.response.status_code`). A record for an inference path
  (`/v2/models/{name}[/versions/{version}]/infer`) with a 2xx status is charged the model's price
  per request from the price list, in the same transaction as the export's other charges and
  with the same rules (once per request, to the budgets of the last allowed server check), if the
  request's gateway check recorded the action `infer` and a server check allowed an attempt. The
  charge is recorded with `charges.price_source = 'price_list'` (also used for per-image charges, speech and locally priced transcription) and counted in the spending metrics under the model's name. Failed calls (any other
  status) and the metadata, readiness, and health paths are not charged. A successful call of a
  model the price list has no price per request for is not charged, and the model is refused
  from then on, as above. The price is the one in the list the service runs with when the
  record arrives.

## Prices

Our price list ([`examples/companion/prices.toml`](../../examples/companion/prices.toml); the
format is described in [`crates/price-list`](../price-list/src/lib.rs)) holds token prices keyed
by provider and model name, and prices per request of KServe models (`[inference.<model>]
per_request = "..."`, in dollars per inference call). agentgateway applies the token prices: each
entry is copied into its configuration's `config.modelCatalog`, with tiers that replace
agentgateway's built-in price tiers so only our rates apply. Nothing checks the copy, and the
service charges the cost agentgateway reports, so keep the two equal by hand. The service charges the prices per request itself
(see [Cost reports](#cost-reports)). The service reads the file named by `[prices] file` at
startup ([`src/prices.rs`](src/prices.rs)):

- **Version.** When a price list is configured, every audit record and charge identifies it by the file's SHA-256 digest (`price_version`).
- **Missing prices.** For standard token-billed calls, a report with token counts and no cost identifies an unpriced model. Image calls also require evidence of a provider mismatch, as described below. The companion writes the model, request, and price version to `unpriced_models`, logs an error, increments `companion_unpriced_model_reports_total`, and refuses later calls with 403 (`model_not_priced`) at both checks. Every instance reads the table once a second. Only requests checked under the current price list can trigger a refusal. A report from an earlier list is logged and counted without blocking the model.
- **Each refusal applies to a single price kind** (`unpriced_models.price_kind`). The service records `tokens` when token counts arrive without a cost, and `per_request` when a successful KServe call has no per-request rate. Images use a separate `images` refusal when the report identifies a provider with no applicable rate.
- **Lifting a refusal.** Stop agentgateway and the companion (Postgres keeps running), add the model's price, and start them again, as for any
  price change (below), so agentgateway and the companion start on the same prices. A
  token-priced model goes in both the price list (`[tokens.<provider>.<model>]`) and agentgateway's
  `modelCatalog`; a KServe model priced per request goes in the price list only
  (`[inference.<model>]`). At startup the service removes
  from `unpriced_models` every refusal whose kind of price the list now gives the model, if it
  was recorded under an earlier version of the list, and logs them. A refusal recorded under the version in force
  stays: that list already named the model, yet agentgateway had no price for it (for example,
  the catalog in agentgateway's file is missing the entry, or names it under another provider).
  After fixing the catalog, the refusal for that model and price kind stays after a restart until its row (`model` and `price_kind`) is deleted from `unpriced_models`. Delete only that row, so the model's other refusals
  stay, and delete it before restarting: a running instance never drops a refusal it has read. Each instance stops refusing it once restarted; until then the instances that had read it
  keep refusing it.
- **Images** use `generate_image` for `/v1/images/generations` and `edit_image` for multipart `/v1/images/edits`. Add both actions to the Cedar schema on upgrade. In the price list, `[images.general-chat."1024x1024"]` with `standard = "0.04"` charges four cents per image. An image table requires an exact match for size and quality, with omitted values defaulting to `auto`. The gateway records these options and the requested count (default one). On success, the service applies the current rate to all requested images. Within one export, a reported cost with positive token counts takes precedence. If a custom exporter omits those counts, the local image rate still applies and the gateway cost can appear as a reconciliation shortfall. Without an image table, the model needs token prices. A positive cost is enough even without token counts, while a zero cost requires positive token counts. An incomplete report leaves the request uncharged. Only a report identifying an unpriced provider under the current list can disable later token-billed image requests. Across exports, the first committed charge stands.
- **Speech** at `/v1/audio/speech` uses `per_character = "0.000015"` in `[speech.<model>]` for character-billed models. The service multiplies the recorded Unicode scalar count by the rate in effect when a successful report arrives.
- **Transcription** at `/v1/audio/transcriptions` requires a multipart upload with one `model` field. Set `per_audio_minute` in each token entry for that model and `perAudioMinute` in the gateway catalog. Providers can have different rates. A positive reported cost takes precedence. When the cost is zero or missing, the service uses `gen_ai.usage.audio_seconds` and the current rate for `gen_ai.provider.name`. Without a matching provider, all listed rates for the model must agree. Missing duration or ambiguous pricing leaves the report uncharged and logs an error. Both audio paths refuse missing rates even without a price list. Local calculations must fit in a signed 64-bit count of nanodollars. The $10,000 ceiling applies only to raw provider costs. Failed requests are free, and duplicates cannot add a second charge.

- **Upgrading.** Remove `strict` from `[prices]`. With a configured list, both checks now
  refuse the first request missing the required rate (403, `model_not_priced`). Add any models
  previously relying on built-in prices before restarting. KServe needs a per-request price,
  transcription a minute rate and speech a character rate. Images need either matching per-image rates or token prices with reported costs. Other model APIs need token prices. Without a list, the service
  still checks reports for missing costs.
- Models are matched by name alone, whatever their provider, because the checks see the model a
  request names, not the provider agentgateway prices it under.
- To change prices: stop the stack first, then edit the price list and agentgateway's `modelCatalog`, then start it again. agentgateway may reload its file while running, so an edit made while the stack runs could charge the new rate under the companion's old price version. The same applies to adding, renaming or removing a model or group.

**Reconciliation** ([`src/reconcile.rs`](src/reconcile.rs)) compares the ledger with
agentgateway's own cost counter, `agentgateway_gen_ai_client_cost_usd_total`, read from the
metrics port (15020) of every gateway in `[reconciliation] gateways`. Both sides are dated by
completion: the counter grows when a request finishes, and a charge is recorded
(`charges.charged_at`) when its report arrives a moment later. Only charges of reported costs are
compared (`charges.price_source = 'cost_report'`): agentgateway's counter does not count KServe
inference calls, which are charged from the price list.

**KServe charges are outside the reconciliation.** agentgateway exposes no counter of KServe calls
or their cost, so there is nothing to compare them with: a KServe call whose access log record is
lost is neither charged nor detected. The OpenTelemetry Collector's disk-backed queue, which keeps
records through a collector or companion restart and retries them until the companion service
accepts them, is what guards against such losses.

- Every `interval_seconds` it reads every gateway's counter series and records the interval since
  the last reading with how much the counters grew in it (a reading that fails makes the next
  interval cover the gap).
- Each round compares the intervals that ended at least `settle_seconds` ago and within the last
  `horizon_seconds`: what the counters grew by in them minus what the ledger recorded in them.
  Positive is a **shortfall** (reports lost or late); negative an **excess** (the ledger charged
  more than agentgateway counted, such as one report charged twice).
- Differences add up over the whole horizon, so many small losses raise the alert once together
  they pass `tolerance`, newer traffic charged correctly does not hide older losses, and nothing
  is forgotten until it is older than the horizon. `horizon_seconds` must be at least twice
  `settle_seconds` plus two intervals (the settings are refused otherwise): a loss is compared
  once its interval is `settle_seconds` old and must then last `settle_seconds` more to raise the
  alert, so it must still be within the horizon by then. Intervals leave the horizon by their end
  time.
- Each round reads the counters first and only then takes the time that ends the interval, so a
  request the counters include finished before that boundary, and its charge is never dated
  before the interval its count is in.
- The alert is raised once the difference has stayed beyond the tolerance for `settle_seconds`,
  and cleared when it is back within it; an error is logged when it is raised and an info line
  when it clears.
- **Gateway restarts.** agentgateway 1.8.1 exposes no process start time. A counter series that
  went down or disappeared marks a restart, after which what the old process counted since the
  last reading is unknown. Such an interval is left out on both sides (its counter growth and the
  charges recorded in it), logged, and counted in
  `companion_reconciliation_intervals_not_compared_total`. A restart after which every series the
  old process had has already grown past its old value by the next reading is not recognised;
  short intervals make that unlikely.
- **The remaining limit.** A report is charged a moment after its request is counted, so at each
  end of the compared time, and around an interval left out, up to one report delay's worth of
  traffic is on one side only. With steady traffic the ends cancel; when traffic changes, the
  difference can move by that much. Set `tolerance` above the cost of one report delay's worth of
  traffic.
- Every instance makes the same comparison, from when it started. List every agentgateway
  instance: one left out shows as an excess. The ledger side is one indexed sum over the
  horizon's charges each round; shorten `horizon_seconds` if that is too much.

## Database migrations

Migrations are numbered SQL files in [`src/migrations/`](src/migrations/), built into the
binary and listed in [`src/migrations.rs`](src/migrations.rs). At startup the service applies
every migration the database has not seen yet, and records each in `schema_migrations` with a
SHA-256 checksum of its text and the oldest version it still works with. Running again applies
nothing. A Postgres advisory lock makes instances that start at the same time take turns, so one
migrates and the others then find nothing left to do. Startup stops if an applied migration's
text has changed.

Instances of an old and a new version run against one database during a
[rolling upgrade](#restarting-and-upgrading), so migrations follow these rules:

- **Each migration says which older versions still work with it** (`oldest_compatible`, named by
  the highest migration such a version knows). A migration that only adds (a table, a column that
  may be empty or has a default, an index, a constraint added `NOT VALID`) keeps the value of the
  migration before it. One that removes or changes something older versions use raises it, and
  comes in a later release than the change that stopped using it: first add the new form and use
  it, then, in a later release, remove the old one.
- **An instance that finds migrations it does not know** (written by a newer version) starts only
  if every one of them still works with it, and reports them in its startup log
  (`newer_compatible`). Otherwise it stops with an error naming the version it needs, so it never
  runs against a schema it cannot use. An unknown migration recorded before this rule existed
  (with no such value) stops it too.
- **A migration that older versions cannot work with is not applied while one is connected.**
  Every connection names the highest migration its instance knows in its `application_name`
  (`agentgateway-plus-companion/<number>`). An instance that would apply such a migration while an
  older instance is connected to the same database stops with an error instead; replace the older
  instances first. This is checked before each attempt at such a migration, as a safeguard rather
  than a lock: an older instance that connects during the attempt is not seen.
  Versions from before this rule do not name their migration, so this check cannot see them.
- **No long locks on the tables checks write.** Migrations in a transaction run with a lock
  timeout of 100 milliseconds: a schema change that would have to wait for a table in use gives
  up, instead of making every check's write queue behind it, and is tried again after a pause
  that grows to 5 seconds. The new instance stays not ready meanwhile, while the old ones keep
  answering. A change that rewrites or scans a busy table while holding a lock (an index built
  without `CONCURRENTLY`, as migration 0006 did, a column type change, `SET NOT NULL`, a
  constraint checked as it is added) is not allowed in new migrations.
- **Indexes on existing tables are built with `CREATE INDEX CONCURRENTLY IF NOT EXISTS`**, which
  does not block writes but cannot run in a transaction. Such a migration is marked
  `Runs::Alone` and is exactly one statement, with an index name no earlier migration used. If a
  build is interrupted, the next start drops the invalid index it left and builds it again.
- **No unique indexes built concurrently.** A concurrent unique index starts refusing duplicate
  values as soon as its build finishes, before the migration is recorded; if startup stops in
  between, an older version that does not expect the rule can start and have its writes refused.
  A unique index goes on a new table, created in the same migration, until that is made safe
  ([issue 159](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/159)).

Each migration is applied by itself, a transactional one in a transaction of its own: a lock a
statement takes is held until its transaction ends, so a constraint is validated in a later
migration than the one that adds it `NOT VALID` (validating scans the table, which then does not
block writes). A column added with a default that must be computed for each row (such as
`gen_random_uuid()`, as migration 0004 did) rewrites the table under a lock that blocks writes;
add it without a default, or with a constant one, instead. Nothing checks a migration's SQL
against these rules: they are for its author and reviewer.

Plain SQL files are used rather than a migration library because the service needs only a
handful of migrations, Postgres runs most schema changes inside transactions, and this needs no
dependency beyond the database client the service already uses.

## Restarting and upgrading

agentgateway refuses every request whose check cannot be made, so the service must be restarted
and upgraded without a moment in which no instance answers. Run at least two instances behind
agentgateway's [check relay](../../examples/agentgateway/README.md#the-check-relay), which sends
each check to an instance that answers, as the Compose stack does (`companion-1` and
`companion-2`), and restart or upgrade them **one at a time**:

1. Restart one instance, or replace it with the new version. A stopping instance stops accepting
   connections at once and finishes the checks and cost reports it has (see
   [Stopping](#stopping)); a starting instance accepts check and cost report connections only
   once it is ready. Meanwhile the other instance answers.
2. Wait until it is healthy (`/readyz` answers 200; in Compose, the service is `healthy`).
3. Wait about 10 more seconds: the check relay leaves an instance out for 2 seconds after its
   connection failed, and uses it again after that.
4. Go on with the next instance.

In the Compose stack, for example:

```sh
docker compose build companion-1         # an upgrade: build the new version first
for instance in companion-1 companion-2; do
  # Stop at once if this instance does not become healthy: the other must keep answering.
  docker compose up --detach --wait --no-deps --force-recreate "$instance" \
    || { echo "$instance is not healthy; not touching the others" >&2; break; }
  sleep 10
done
```

If an instance does not become healthy (a migration that fails, for example), stop there and
find out why before touching the next: the other instance is the only one answering.

**Moving from a single instance.** A stack from before two instances ran one service named
`companion`. The first time, agentgateway's configuration changes too (it gains the check
relay), and agentgateway restarts, which refuses requests while it starts:
`docker compose up --detach --wait --remove-orphans` replaces the old `companion` container,
which also frees its admin port, with both instances, and
`docker compose up --detach --wait --no-deps --force-recreate agentgateway` then restarts
agentgateway, so it reads the new configuration even if it kept the old file. Every later
restart or upgrade follows the procedure above.

`compose::rolling` in [`crates/behaviour-tests`](../behaviour-tests/README.md) does this under
steady traffic, for a restart and for an upgrade to a version with a migration that adds a column
and one that builds an index on the audit log concurrently, and checks that no request is refused.
A rolling restart refuses no request except an upload larger than the check relay's retry buffer
that lands on the instance being stopped (see
[the check relay](../../examples/agentgateway/README.md#the-check-relay)), and except an MCP
request through a gateway set up from [`mcp.yaml`](../../examples/agentgateway/mcp.yaml), whose
tool checks go to one address without the relay.

The first new instance applies the new migrations while the old instances keep answering, which
the rules in [Database migrations](#database-migrations) make safe. An old instance that restarts
in the middle starts again if the new migrations still work with it. Two limits:

- **Versions from before these rules.** They refuse to start against any migration they do not
  know. This version adds no migration of its own, so an older instance can still restart during
  the upgrade to it. But when upgrading from such a version straight to one that adds
  migrations, do not restart an instance of the older version once the first new instance has
  started; finish the upgrade. Instances already running are not affected.
- **Settings both versions accept.** During the upgrade, both versions read the settings file, so
  it must be one both accept. A setting the new version adds is written into the file after the
  upgrade, unless the old version accepts it too; a setting the new version no longer uses is
  removed after the upgrade, once no old instance needs it. For the version that moves prices out
  of the companion service: roll every instance to the new version first, which accepts the
  `[prices]` and `[realtime]` settings for one release and ignores them with a warning naming each,
  and then remove both sections from `companion.toml`.

Until every instance runs the new version, a request may be checked by either version, so keep
the roll short. A single agentgateway is still one point that a restart of agentgateway itself
interrupts; that is outside this procedure.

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
users, teams, and organizations on `admin.listen` (127.0.0.1:9200 by default), described in
OpenAPI at `/api/v1/openapi.json` ([`src/admin/openapi.json`](src/admin/openapi.json)), and a small
web page on it at `/` ([`src/admin`](src/admin/mod.rs)). It is not agentgateway's admin port
(15000, kept on localhost), and it is not reached through the gateway: it verifies admins' tokens
itself.

**Signing in.**

The admin API requires `Authorization: Bearer <token>`, and the service [verifies each token](src/admin/auth.rs). The issuer must appear in `admin.issuers`. The service looks up the signing key by `kid` from `jwks_url`, checks the signature with the matching RSA, elliptic-curve, or Ed25519 algorithm, and rejects shared-secret algorithms. The `iss` claim must match the issuer. The `aud` claim must include the admin URL or one of its issuer-specific aliases and exclude model and MCP audiences. Every token must include `exp`, remain unexpired, and have reached `nbf` when present, allowing 30 seconds for clock skew. Token type rules from `sign_in.issuers` apply, defaulting to `at+jwt` and `application/at+jwt`. The user claim (`sign_in.claims.user`) identifies the admin as `issuer#user`. Only claims listed in `sign_in.admin_claims` grant a role. An **admin** can read and change settings, and a **viewer** can only read.

- No valid token: 401 with `WWW-Authenticate: Bearer`. A valid token without a listed claim, or a
  viewer on a changing endpoint (every `POST`, `PATCH`, and `DELETE`): 403. Both are decided
  before anything else in the request is read.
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

| Method and path | Role | What it does |
|---|---|---|
| `GET /me` | viewer | Who is signed in, and with which role. |
| `GET /overview` | viewer | How many users, teams, organizations, and budgets there are, and how many are blocked. |
| `GET /users`, `/teams`, `/organizations` | viewer | List records by id, with `search` (part of the id, ignoring case), `after`, and `limit`. |
| `GET /users/{id}`, `/teams/{id}`, `/organizations/{id}` | viewer | One record, with its budgets and their spending. Ids are percent-encoded (`issuer#subject` for a user). |
| `POST /users/{id}/block`, `/unblock`; `POST /teams/{id}/block`, `/unblock` | admin | Block or unblock a user or team seen before. A blocked one's next request is refused with 403. |
| `GET /budgets` | viewer | Budgets with their spending in the current period: `spent`, `remaining`, `period_start`, and `resets_at`; filter by `owner` (`user`, `team`, `organization`) and `owner_id`. |
| `POST /budgets` | admin | Add a budget for a named owner, written as in the settings file (`owner`, `id`, `period`, `limit`, and for a custom period `length` and `start`). One owner may have several budgets with different periods; a second with the same periods is refused with 409. An owner not seen yet is created as on its first request, with the default budgets of its kind (recorded as `user.create`, `team.create`, or `organization.create`); if one of those has the same periods as the new budget, it takes the new budget's limit instead. Answers with the budget as written, without spending. |
| `GET /budgets/{id}` | viewer | One budget with its spending. |
| `PATCH /budgets/{id}` | admin | Change the limit: `{"version": 1, "limit": "7.50"}`. Answers with the budget as written. |
| `DELETE /budgets/{id}?version=1` | admin | Remove a budget and its spending. |
| `GET /default-budgets` | viewer | The budgets every new user, team, or organization receives. |
| `POST /default-budgets`, `PATCH` and `DELETE /default-budgets/{id}` | admin | Add, change, or remove one; records created from then on receive the defaults as they are then. |
| `GET /requests?user=` or `?team=` | viewer | Recent model and MCP requests for a caller, newest first. Each request lists the start time, outcome, and last decision when available. Model requests also show the model, gateway check, and cost once charged. |
| `GET /decisions?request_id=` | viewer | All audit decisions for one request. Use `user` or `team` instead to view decisions for the latest requests from a caller. For MCP, `action` holds the method. A tool call lists the server, tool, and policy version when recorded. |
| `GET /tool-reviews` | viewer | Lists pending reviews, newest first. Use `before` and `limit` for paging. |
| `GET /tool-reviews/{id}` | viewer | Returns the current definition and the last approved definition for comparison. |
| `POST /tool-reviews/{id}/approve`, `/reject` | admin | Approves or rejects a pending version. Returns 409 if the review changed or was already decided. |
| `GET /changes` | viewer | The record of admin changes, newest first; filter by `admin`, `target_kind`, and `target_id`. |
| `GET /export` | viewer | Every default budget and budget as a budget file; refused with 422 (`too_large`) beyond what one file may hold. |
| `POST /import` | admin | Import a budget file (see below). |

Each page counts requests. A tool list check (`mcp`) and response filtering (`mcp_list`) use separate request IDs. The filter logs one decision per tool under the same ID. A hidden tool counts as a refusal for that tool, while the list still succeeds if the service returns 200. To load the next page of decisions, pass the `id` of the first decision from the oldest request as `before`. Records leave out tool arguments and results.

A budget or default budget answer includes its `version`, which counts its changes. A change or
removal must give the version it read, and is refused with 409 (with the budget as it is now) if
the budget has changed since, so each change record says exactly what it replaced.

**Every change is recorded.** Each change is written to `admin_changes` in the same transaction
as the change itself, so no change is committed without its record: who made it (`issuer#user`),
when, the action (such as `budget.change` or `user.block`), the target, and the target before and
after the change as JSON (empty before a creation and after a removal). A request that changes
nothing (blocking a blocked user, setting a limit to its current value) records nothing. Like the
audit log, the table only grows: the same trigger refuses every update, truncation, and removal
of a record younger than six months. `GET /changes` shows the records.

**Removing a budget and charging.** Charging locks the budgets it adds to against removal
until it commits. A removal in progress makes a charge wait and then skip the removed budget, so
it never fails the other charges of its batch; a limit change does not make charging wait.

**Changes apply at once.** Nothing the checks read is cached: the gateway check reads the
blocked flags of the caller's user and team on every request, and the server check reads every
budget of the caller on every attempt. So a change applies from the first check that starts after
the API has answered, at every instance; there is no delay to wait for. A request already allowed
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

**The web page.** `/` serves a page (static HTML, a script, and a style sheet built into the
binary, loading nothing from elsewhere) that calls the API above with a token the admin pastes.
It keeps the token in memory only, so reloading the page signs out. It lists and searches users,
teams, and organizations and blocks or unblocks them; lists budgets with their spending, the
start of the current period, and when it resets, and changes, removes, or adds them (also as
defaults), a page at a time with a "More" button; shows a caller's requests, the audit log
decisions of a request or of a user's or team's latest requests, and the record of changes; and
exports and imports budget files. A viewer sees no
buttons that change anything (and the API refuses them anyway). The page, its script and style,
and the OpenAPI document hold no data and are served without a token. Every answer carries a
content security policy that allows only this address, so the page can load nothing else and
cannot be framed. An end-to-end test drives the page in a headless browser against the
Compose stack, as an admin and as a viewer, and checks that it requests nothing from elsewhere.

**Looking up requests** by caller and by request id uses three indexes on the audit log: one
on the request id of every record, and one each on the user and the team of gateway check
records. Each audit record written therefore updates up to three more indexes. See the
[measurement of the index cost](#why-the-prototype-is-faster).

**Where to run it.** Keep the admin port off the gateway's path and on a network only admins
reach. The example stack publishes it on 127.0.0.1 only (see `compose.yaml`); the admin interface
uses a small connection pool of its own (four connections, ten seconds per statement), so it can
never take the connections checks need. Prices are not managed here; they stay a reviewed file.

## Metrics

`GET /metrics` serves, in the Prometheus text format. Labels carry only fixed words, except the
three spending metrics at the end, which carry the user, team, organization, and model each charge
was recorded under:

| Metric | Labels | Meaning |
|---|---|---|
| `companion_checks_total` | `point` (`gateway`, `server`, `mcp`), `outcome` (`allowed`, `refused`, `failed`) | Checks answered, `mcp` counting the MCP hook's requests and tool lists. `failed` means a stage failed or the audit record could not be written, and the request was refused (503, or for MCP a gRPC error). |
| `companion_check_duration_seconds` | `point` | Time from receiving a check to answering it. |
| `companion_stage_errors_total` | `stage` (`request`, `identity`, `policy`, `budget`, `audit`) | Checks refused because a stage failed. `request` counts check requests the gateway's configuration made unreadable. |
| `companion_audit_records_total` | `outcome` (`written`, `failed`) | Audit records. |
| `companion_audit_insert_statements_total` | | Insert statements for audit batches, including those that split a refused batch. |
| `companion_audit_batch_duration_seconds` | | Time to write one audit batch. |
| `companion_cost_report_records_total` | `outcome` (`charged`, `duplicate`, `unmatched`, `without_id`, `without_cost`, `rejected`) | Cost report records received. |
| `companion_cost_report_exports_failed_total` | | Exports answered with `UNAVAILABLE`. |
| `companion_ready` | | 1 once migrations are applied. |
| `companion_spend_dollars_total` | `user`, `team`, `organization`, `model` | Dollars charged. |
| `companion_charged_requests_total` | `user`, `team`, `organization`, `model` | Requests charged. |
| `companion_tokens_total` | `user`, `team`, `organization`, `model`, `kind` (`input`, `output`) | Reported tokens on server-approved requests, including successful audio responses without a cost. Failed audio responses and malformed costs used for billing are excluded. |
| `companion_unpriced_model_reports_total` | `model` | Reports showing a missing price. Only reports checked against the current list can trigger a refusal. |
| `companion_unpriced_models` | | Models this instance refuses for having no price. |
| `companion_reconciliation_alert` | | 1 once the ledger and agentgateway's cost metric have disagreed by more than the tolerance for `settle_seconds`, until they are within it again. |
| `companion_reconciliation_alerts_total` | | Times that disagreement began. |
| `companion_reconciliation_shortfall_dollars`, `companion_reconciliation_excess_dollars` | | The latest difference over the horizon (see [Prices](#prices)): cost counted but not charged, or charged but not counted; zero when they agree. |
| `companion_reconciliation_failures_total` | | Comparisons skipped because a gateway's metrics or the ledger could not be read. |
| `companion_reconciliation_intervals_not_compared_total` | | Intervals left out of the comparison because an agentgateway instance restarted in them. |

In the spending metrics, `user` is `issuer#subject` and is empty for an API key; `team` and
`organization` are empty when the caller has none; `model` is the configured model name. Each
instance counts the charges it made, from when it started, so sum them across instances
(`sum by (team) (rate(companion_spend_dollars_total[1h]))`, for example). They have one series for
every combination that has spent money, so with many users they are large. Do not drop the `user`
label while scraping: series that then share their labels overwrite each other and counts are
lost. To keep fewer series for long, add up with a recording rule instead, such as
`sum without (user) (rate(companion_spend_dollars_total[5m]))`, and keep only its result.

A report without a cost (a model without a price) is not charged and adds nothing to the dollar
and charged-request counters, but the tokens it reports are counted, under the caller and model
of its gateway allow. A successful KServe inference call is charged its price per request and
counted in the dollar and charged-request counters, with no tokens. The receiver ignores incomplete records for already charged requests. If an incomplete record arrives before the charge, its token counts can be included again when the complete record arrives. For an uncharged request nothing records such a report as seen, so one the
collector delivers twice counts its tokens twice; tokens of charged requests are counted once.

Alerts should watch `failed` checks, `unmatched` and `rejected` cost records, failed exports,
`companion_unpriced_model_reports_total`, `companion_reconciliation_alert`, and
`companion_reconciliation_failures_total`.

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
audit batches had taken over 500 ms. Checks wait for those writes and the gateway waits only
300 ms for a check. The audit log recorded only allows. The counts are consistent with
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
groups of [`examples/agentgateway`](../../examples/agentgateway/README.md); a model in none of them
gets 404), the Cedar policy service at `cedar-pdp:8180` loaded with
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

## Realtime sessions

Leave out `[realtime]` to disable WebSockets. The example accepts only
`GET /v1/realtime?model=general-chat` with a WebSocket upgrade.
Configure one routed model, a provider with flat input and output token rates in the price list, a private `ws://` endpoint, and a positive `max_seconds` value.
Use a trusted adapter with
manual response creation, no separately billed transcription, and the same rates for
cached, audio and text tokens. The example uses an isolated test fixture. Only trusted
services may share a network with the companion's authorization and cost ports.

Add the `realtime` Cedar action to the schema. The companion checks the signed-in caller
at the gateway and again for server `realtime`, including recorded spending. The relay
claims those approvals once and opens a fresh upstream socket without caller credentials.
For incoming client traffic, the relay uses the WebSocket library defaults of 16 MiB per frame and 64 MiB per complete message. Include the base64 data and JSON wrapper when sizing an audio append.
It accepts text JSON messages to create conversation items, append, commit or clear
input audio, and create or cancel a response. Session changes and concurrent response
requests close the socket. A rejected create can be retried when the adapter echoes its event ID in the error. Each `response.done` needs a unique nonempty string id and nonnegative input and
output integer token counts that fit signed 64-bit counters and charges in `response.usage`. The ledger records each response once under
`session-request-id:sha256-of-response-id` using the session's approved budgets and price version.
The session closes if usage is incomplete or a socket write blocks for five seconds. Received charges retry database errors for up to ten seconds. The service waits for them on graceful shutdown. A longer outage or process crash can lose a charge. A disconnect before the backend reports usage can
leave work unbilled.

The relay checks spending before each response, after charging, and once a second while idle for callers with budgets. A dedicated pool of up to four connections serves these reads. Two separate connections handle upgrade claims. Both pools limit statements to one second. Budget refusals including idle and post-charge closures are audited under the session ID. For callers without budgets, newly added limits are detected before the next response. It closes when applicable budget IDs change, at budget exhaustion, period rollover or the session deadline (60 seconds
in the example). **Maximum overspend per session is the cost of one in-flight response**
with a manual backend that emits one response per request. There is no fixed dollar
ceiling without a backend limit on response cost. Concurrent sessions can each overshoot.
The relay does not reserve funds or predict charges.
