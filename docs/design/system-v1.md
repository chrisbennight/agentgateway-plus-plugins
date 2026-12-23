# System design, version 1

**Status: built.** This was the plan. Where the service differs from it, the code and the
[companion service's README](../../crates/companion/README.md) are right. It says how the companion delivers the
approved product specification (`docs/spec/product.md`, pull request
[#162](https://github.com/chrisbennight/agentgateway-plus-plugins/pull/162)); requirement
identifiers such as PRC-5 refer to it, and its Decisions section is binding. The visual design of
the dashboard is reviewed separately. [docs/design.md](../design.md) remains the record of how
the gateway and the checks work today; this document describes only what changes.

Terms are those of the specification. Two more:

- **Usage report**: the record agentgateway writes for each finished request in its access log
  and sends over OpenTelemetry (OTLP) to the companion.
- **Server label**: the fixed name each provider in agentgateway's configuration passes to its
  server check (`protocol.grpc.context.server`). One provider route is one server label serving
  one model.

## Contents

1. [Facts established](#1-facts-established)
2. [Charging](#2-charging)
3. [Data model](#3-data-model)
4. [Gateway configuration and the registry](#4-gateway-configuration-and-the-registry)
5. [Trusted price sources](#5-trusted-price-sources)
6. [Sign-in](#6-sign-in)
7. [Permissions, admin API and MCP interface](#7-permissions-admin-api-and-mcp-interface)
8. [Roll-ups and retention](#8-roll-ups-and-retention)
9. [Dashboard backend](#9-dashboard-backend)
10. [Removals](#10-removals)
11. [Milestones](#11-milestones)
12. [Risks and questions for the owner](#12-risks-and-questions-for-the-owner)

## 1. Facts established

The behaviour test
`usage_kinds::reports_show_which_usage_counts_and_route_reach_the_companion`
(`crates/behaviour-tests/tests/behaviour/usage_kinds.rs`) sends one request of each kind through
the pinned agentgateway (v1.8.1) to a fake upstream that reports every usage detail the real API
reports, and checks each usage report field by field against
`usage_kinds.expected.json`. Kinds it covers: OpenAI chat completions (unary and streamed) and
Responses, Anthropic messages, embeddings, image generation, speech, and transcription by
duration and by tokens, through the `custom`, `openAI` and `anthropic` provider types. Realtime
and KServe come from existing tests (`request_types::realtime_keeps_only_the_last_responses_usage_and_logs_when_the_session_ends`,
`kserve`). Reading the v1.8.1 source (`telemetry/log.rs`, `cel/types.rs`) agrees.

### Usage counts

"Added field" means a field the access log configuration adds with a CEL expression
(`frontendPolicies.accessLog.add`); the test shows each one arrives in the OTLP export.

| Usage kind | In the usage report | How the companion gets it in version 1 |
|---|---|---|
| Input tokens | `gen_ai.usage.input_tokens`, always **including** cache reads and writes (Anthropic's 100 uncached + 40 written + 60 read arrive as 200) | Report |
| Cache read tokens | `gen_ai.usage.cache_read.input_tokens` | Report |
| Cache write tokens | `gen_ai.usage.cache_creation.input_tokens`, one number: Anthropic's split into 5-minute and 1-hour writes is lost | Report; one cache-write rate per route |
| Output tokens | `gen_ai.usage.output_tokens`, including reasoning and audio output | Report |
| Reasoning tokens | `gen_ai.usage.reasoning_tokens` | Report |
| Input and output audio tokens | `gen_ai.usage.input_audio_tokens`, `gen_ai.usage.output_audio_tokens` | Report |
| Image input tokens (text and image) | Not by default | Added fields `llm.inputTextTokens`, `llm.inputImageTokens` |
| Image output tokens | Counted in `gen_ai.usage.output_tokens`; `output_image_tokens` stays empty | Output rate of the image model's route |
| Number of images | Never | The gateway check already reads `n`, `size` and `quality` from the request |
| Audio seconds | `gen_ai.usage.audio_seconds` (transcription by duration) | Report |
| Characters (speech) | Never; speech reports no usage at all | The gateway check already counts the input characters |
| Requests | One report per request, also after a failover (`retry.attempt` shows the attempts) | The companion counts each charged request |
| Web searches | Never (Anthropic's `server_tool_use.web_search_requests` is dropped) | Not observable; see [risks](#12-risks-and-questions-for-the-owner) |
| Service tier | Not by default | Added field `llm.serviceTier`, filled for `openAI` and `anthropic` provider types only, not for `custom` |
| Model actually served | `gen_ai.response.model` (for example a dated name) | Report, recorded on the charge for explanation |
| KServe inference | Passed through; the report has a path and status, no usage | Per-request rate |
| Realtime (live voice) | Only the last response's usage, in one report when the session closes | The companion reads every response's usage itself; milestone 15 ([#156](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/156)) |

### Which provider route answered

- `route` and `backend.name` name only the gateway route and its `ai` backend, shared by every
  provider in it, so they cannot tell providers apart. `endpoint` is the upstream address that
  answered.
- The server check runs before every attempt with the provider's server label (existing test
  `model_groups::server_check_runs_before_every_attempt_including_retries_and_failover`), so the
  companion's **last allowed server check** for a request names the provider of the final
  attempt, which is the one that answered whenever a report carries usage.
- A header the server check sets on an attempt reaches the usage report of the attempt that
  answered: after a failover the report carried the fallback's label.

**Decision:** the route is the last allowed server check's label (already read today to find the
budgets to charge), because the companion wrote that record itself and nothing upstream can
change it. The header is not needed.

## 2. Charging

### Data flow

1. **Gateway check** (allows the request): its audit record holds the request id, the time
   (T_allow), caller, model, and the counts the check reads from the body (images, size,
   quality, speech characters, and, new, the requested service tier).
2. **Server check**, per attempt: audit record with the server label and the budgets read.
3. **Usage report** reaches the companion through the OpenTelemetry Collector's disk-backed queue
   (unchanged). The example access log adds three fields: `llm.inputTextTokens`,
   `llm.inputImageTokens` and `llm.serviceTier`.
4. **Charge**, in one database transaction per export, as today:
   1. Read the gateway allow and the last allowed server check for each request id.
   2. Find the provider route (model, server label) and the price version in effect at T_allow.
   3. Split the usage into kinds (below), price each kind, and record every kind without a route,
      price or rate as an unpriced-usage event.
   4. Insert the charge, its items, the unpriced events, a roll-up queue entry and the budget
      additions. The collector is answered after the commit.

The gateway's cost field and price list are not read.

### Splitting usage into kinds

Counts overlap (input includes cache and audio; output includes reasoning and audio), so the
companion splits them into parts that do not overlap before pricing:

| Part | Quantity |
|---|---|
| Cache read | cache read |
| Cache write | cache write |
| Input audio, input image | as reported |
| Input text | input − cache read − cache write − input audio − input image |
| Reasoning | reasoning, **only if the route has a reasoning rate**; otherwise it stays in output, as providers bill it |
| Output audio | as reported |
| Output | output − reasoning (when split off) − output audio |
| Images, characters, audio seconds, requests | from the check or report |

A negative remainder (counts that contradict each other) is recorded as an unpriced-usage event
with reason `inconsistent_counts`, and the parts that are consistent are charged.

### Prices at the time

- The price is the route's version with the latest effective time at or before T_allow.
- **A version cannot take effect earlier than two seconds after it is saved.** "Apply now"
  means two seconds from now. So a version can never apply to a request allowed before it
  existed, every instance has loaded it before it applies, and clock differences up to two
  seconds between instances and the database cannot move a request to the wrong version.
- Each instance holds the whole catalog in memory, history included (small: rates per route per
  version). The charge transaction reads the catalog's revision number and reloads first if its
  copy is older, so a charge always uses the committed catalog. Checks never read prices.
- Conditions (tiers) are matched on the request: service tier (the reported tier, else the
  requested one), and input tokens at or above a threshold. The most specific matching rate wins.

### Idempotency and failures

- A request is charged once, keyed by its request id (`charges` primary key); a repeated report
  changes nothing, including unpriced events and roll-up entries, which are written in the same
  transaction.
- **Missing price or count never refuses a request** (PRC-9). Unpriced usage is recorded with the
  route (or model and label when there is no route), usage kind, quantity and request, logged as
  a warning, counted in `companion_unpriced_usage_total{usage_kind,reason}` (reasons
  `no_route`, `no_price`, `no_rate`, `inconsistent_counts`), and never charged later.
- Charging failures keep today's rule: the export is answered `UNAVAILABLE` and the collector
  retries. A failing charge never affects checks (separate connection pool, as today).

### Reconciliation by counts (CHG-3)

The existing reconciler keeps its interval, settling and restart logic and changes what it
compares: agentgateway's `agentgateway_gen_ai_client_token_usage` histogram sums per token type
(`input`, `output`, `input_cache_read`, `input_cache_write`) and its count, against the same sums
and the number of charges with usage in the ledger. A shortfall means lost reports, an excess a
report counted twice. The dollar comparison and `price_source` filtering go.

## 3. Data model

All new tables arrive in additive migrations (0018 onwards) under the repository's rules: they
add tables, columns and indexes, and widen check constraints, so an older instance keeps working
during a rolling upgrade. Nothing is dropped in version 1; unused tables are listed for a later
"stop all instances" release.

**New migration step: indexes built without blocking.** `audit_log` reaches hundreds of millions
of rows; a plain `CREATE INDEX` in the startup transaction would block audit writes and so
refuse requests. Migrations gain a second kind of step, run after startup by one instance under
an advisory lock with `CREATE INDEX CONCURRENTLY`, recorded in `schema_migrations` when done.
Readiness does not wait for it.

### Models and routes

| Table | Holds |
|---|---|
| `model_groups` | Name (the group header value), description, version. Seeded once from settings `[model_groups]`. |
| `models` | Name as callers use it, group, status (`pending`, `approved`, `disabled`), expected usage kinds, who proposed it, version. |
| `provider_routes` | Model, server label (unique together), upstream provider (`openai`, `anthropic`, `openrouter`, `custom`, ...), upstream model name, trusted source (optional), status, version. |

### Prices

| Table | Holds |
|---|---|
| `rate_kinds` | Each usage kind and its unit (per million tokens, per image, per request, per character, per second, per search). New kinds are rows, not schema changes. |
| `price_versions` | Route, effective time, who or what set it (person, agent or source), who approved it, source kind, source address, time read, SHA-256 fingerprint of the evidence, proposal it came from. Insert-only: a trigger refuses updates and deletes, as for `admin_changes`. |
| `price_rates` | Version, rate kind, condition (`{}`, `{"service_tier": "priority"}`, `{"min_input_tokens": 272000}`), rate in US dollars as an exact decimal. A version is a complete price, never a change to the previous one, so history and comparisons need no reconstruction. |
| `price_proposals` | Route, proposed rates, effective time (empty means on approval), proposer, source and evidence (address, time read, fingerprint, excerpt shown as plain text), the version it was compared with, status (`pending`, `approved`, `rejected`, `superseded`), decision by and when. A check constraint keeps approver and proposer different. Approval creates the version in the same transaction. |
| `price_sources`, `price_source_runs` | Each trusted list (kind, address, interval, name of the secret holding any credential), last success, last error; each run with what it read, changed, could not map, and which served routes it no longer lists. |

Scheduled changes are versions whose effective time is in the future; they need no job.

### Charges and events

| Table | Holds |
|---|---|
| `charges` (existing) | Gains route, price version, served model, and the request's split counts. |
| `charge_items` | Request, part, quantity, rate, condition matched, exact amount. The request's total, rounded once to whole nano-dollars, is what budgets and roll-ups add, so every total is explainable rate by rate (CHG-1). |
| `unpriced_usage` | Request, time, model, server label, route if any, usage kind, quantity, reason; one per request and kind. |
| `rollup_queue` | Request ids charged and not yet rolled up. |
| `spend_rollups` | Level (`hour`, `day`, `week`, `month`), period start, user, team, organization, model, route, group: cost, requests, and per usage kind the priced and unpriced quantities. |

### People, agents and the interfaces

| Table | Holds |
|---|---|
| `role_mappings` | Claim name, claim value, role, and for team leads the teams (named, or taken from a claim). Seeded once from settings (`sign_in.admin_claims` and new entries). |
| `agents` | Issuer and subject of an agent identity, display name, permission sets, first and last seen, version. |
| `sessions` | SHA-256 of the session cookie value, issuer and subject, the claims used for roles, CSRF token, created, last used, idle and absolute expiry. No tokens. |
| `oidc_logins` | One row per sign-in in progress: hash of `state`, PKCE verifier, nonce, return path, expiry (10 minutes), deleted when used. |
| `idempotency_keys` | Actor, key, request fingerprint, stored answer; kept 24 hours. |
| `agent_calls` | Every MCP tool call: agent, tool, arguments, outcome, link to the change it made. Insert-only, kept six months like the audit log. |
| `admin_changes` (existing) | Gains actor kind (`person`, `agent`, `source`, `settings`), interface (`dashboard`, `api`, `mcp`, `source_job`, `settings`) and the idempotency key; its target kinds widen to models, groups, routes, prices, proposals, sources, role mappings and agents. |
| `data_revisions` | One row per area (registry, prices, roles, agents, budgets) with a revision number raised in every transaction that changes it. |
| `instances`, `job_runs` | Each companion instance's heartbeat and version; each background job's last start, finish, outcome and holder. |

**Applying changes within about a second (NFR-7):** each instance reads `data_revisions` every
500 ms (one small query) and reloads an area whose number moved. Checks read only memory.

## 4. Gateway configuration and the registry

| Stays in agentgateway's configuration file | Becomes data in the companion |
|---|---|
| Listeners, sign-in (`jwtAuth`, `apiKey`), the check relay | Models and their approval status |
| One route per model group, matching the group header | Which group serves each model |
| Each group's providers: address, provider type, credentials, server label, retries and failover | Provider routes (model × server label), their upstream model names and prices |
| The access log fields and OTLP export | Role mappings, agent permissions |

**How a newly approved model becomes routable.** The `custom` and hosted provider types pass the
model name through, so a model served by an existing group's providers needs **no gateway edit**:
an admin (or a permitted agent proposing it, then an admin approving) adds the model with its group and
routes, and every instance routes it within about a second. A **new group or a new upstream
provider still needs a gateway configuration edit** (agentgateway reloads the file without a
restart), because the gateway's routes and credentials stay in its file (MDL-5). To keep that
rare, the example groups providers by upstream vendor rather than by model.

The registry and the gateway cannot drift silently: the Models screen lists models callers asked
for that are not registered (from the gateway check's refusals) and server labels seen in server
checks that have no route.

**Check pipeline changes:** the gateway check refuses a model that is not registered, pending or
disabled (403, reasons `model_not_registered`, `model_pending_approval`, `model_disabled`). The
budget stage no longer looks at prices. A server check for a label with no route is allowed; its
usage becomes unpriced with reason `no_route`.

**Seeding a new deployment (MDL-4):** models in the settings file's groups are imported once as
proposals, with routes from the groups' server labels. There is no upgrade from earlier releases
to preserve: nothing is in production. Prices are seeded as proposals from the pinned agentgateway
release's built-in catalog (`catalog/model-catalog.json` at the release tag, checksum pinned in
`deploy/`) and from the deployment's own `modelCatalog` entries, matched by provider and
upstream model (PRC-13).

## 5. Trusted price sources

Version 1 ships one kind: **OpenRouter's model listing** (`GET /api/v1/models`, public, no
credential), trusted only for routes whose upstream provider is `openrouter` (a check constraint
enforces it).

- **Schedule:** hourly by default (a setting per source). Runs are claimed with a conditional
  update of the source's next run time, so exactly one instance runs each, and one that dies
  mid-run is retried after a lease expires.
- **Mapping:** the route's upstream model name is the listing's `id`. The listing gives US
  dollars per token as text; the companion stores per million tokens. `prompt` → input text,
  `completion` → output, `input_cache_read` → cache read, `input_cache_write` → cache write,
  `internal_reasoning` → reasoning, `audio` → input audio, `image` → per input image,
  `image_output` → output image tokens, `request` → per request, `web_search` → per search;
  each `overrides` entry with `min_prompt_tokens` becomes a tier condition. Fields the mapping
  does not know are listed in the run report and never applied.
- **Applying:** when the mapped rates differ from the route's current version, a new version is
  saved with the source, address, time read and the fingerprint and text of the listing entry,
  and recorded in the change history as done by the source.
- **Failures (PRC-11):** an unreadable or malformed listing fails the run; a served route
  missing from the listing is flagged. Both show on the Price sources and Overview screens and
  in `companion_price_source_last_success_timestamp`. Routes keep their last price.
- **Other sources** (official pricing pages, self-hosted models, corrections to a trusted route)
  arrive as proposals through the dashboard, admin API or MCP interface. Adding another trusted
  list later is a new source kind with its own mapping.

## 6. Sign-in

- **Flow:** OpenID Connect authorization code with PKCE (S256), completed on the server. The
  companion is a confidential client; its client secret is a deployment secret read from a file
  or environment variable. `/auth/login` stores state, verifier and nonce in `oidc_logins` and
  redirects; `/auth/callback` (on either instance) checks state, exchanges the code, verifies the
  ID token (issuer, audience, signature from the published keys, nonce, expiry), maps roles and
  creates a session. Access and refresh tokens are discarded: the companion calls nothing on the
  person's behalf.
- **Single sign-on (SGN-2):** an unauthenticated page load redirects straight to the identity
  provider; a person already signed in there comes back without typing anything.
- **Cookie:** `__Host-agwp_session`, a 256-bit random value from the operating system's secure
  generator; `HttpOnly`, `Secure`, `SameSite=Lax`, `Path=/`, no domain. Only its SHA-256 hash is
  stored. Idle expiry 30 minutes and absolute expiry 12 hours by default (settings).
- **Cross-site request forgery:** every state-changing request with a session must carry the
  session's CSRF token in a header and an `Origin` equal to the configured public address.
  Requests with a bearer token do not use the cookie and are exempt.
- **Roles from claims (SGN-4):** the session keeps the claims role mappings read; roles are
  computed on each request from the current mappings, so a mapping change applies within about a
  second. A person removed from a group at the identity provider keeps the old claims until the
  session ends (at most the absolute lifetime).
- **Logout:** deletes the session row (so it ends on both instances), clears the cookie, and
  redirects to the provider's `end_session_endpoint` with `client_id` and the return address.
- **Content security policy:** `default-src 'self'`, no inline scripts, no outside origins;
  `frame-ancestors 'none'`.
- **One public address:** both instances serve the dashboard, admin API and MCP interface on the
  admin port. A deployment puts one address in front (setting `public_url`); the example adds an
  agentgateway listener that forwards to both instances with the same instance failover as the
  check relay. The companion still verifies every request itself.

## 7. Permissions, admin API and MCP interface

### One permission model

Every operation declares one permission. Roles and agent permission sets are sets of permissions:

| Holder | Permissions |
|---|---|
| Platform admin | Everything except what is reserved below |
| Team lead | Read spending, budgets, requests and refusals of their teams and members |
| Finance viewer | Read spending of everything, prices, sources and export |
| Developer | Read own usage, budgets, requests; models they may use with prices |
| Agent: Read *(default)* | Read prices, models, groups, budgets, spending, audit, unpriced usage, change history |
| Agent: Propose prices *(default)* | Submit price proposals |
| Agent: any other permission (Manage budgets, Manage models, Approve models, Approve prices, Set prices, Approve tool definitions, Block callers, ...) | Granted by a platform admin, as in AGT-4 |

A platform admin may grant an agent any permission except two: changing role mappings and
changing agent permissions are refused for any agent in code, not in data, so no data change can
grant them and no agent can widen its own access. Work an admin trusts an agent with (approving
models or tool definitions, editing prices directly) needs no human approval. Team scope is
applied in the queries, and a request outside it is refused with 403 (TL-4).

### Admin API

- An **operation table** in code lists every operation: name, method, path, permission, input
  and output schema, handler. The router, the OpenAPI document and the MCP tool list are all
  built from it, so the dashboard, API and MCP interface cannot differ (API-1, AGT-1).
- **Safe to repeat (API-2):** every change accepts `Idempotency-Key`; the key, a fingerprint of
  the request and the answer are stored in the change's transaction, a repeat gets the stored
  answer, and the same key with a different request is refused (422). Edits carry the version
  they read; a stale one is refused (409, with the current state).
- Stable refusal reasons in every error body (`{"error": {"type": ..., "message": ...}}`).

### MCP interface

- **Served by the companion itself** at `/mcp` on the admin port, not through the gateway's MCP
  listener. Reasons: the gateway's MCP route applies Cedar tool rules and tool-definition reviews
  meant for outside servers, so the product's own admin tools would need to approve themselves;
  the admin port already verifies tokens itself; and each tool runs the same handler and
  permission check as the API.
- **Transport:** Streamable HTTP, stateless: each `POST` stands alone, no `Mcp-Session-Id` is
  issued, `GET` answers 405. Any instance can serve any call.
- **Authentication (AGT-2):** bearer tokens from the identity provider with the audience reserved
  for the admin API and MCP interface. A request without one gets 401 with
  `WWW-Authenticate` pointing at `/.well-known/oauth-protected-resource`, which names the
  identity provider, as the MCP authorization rules require. Agents get tokens with the OAuth
  client credentials grant.
- **Agent identity:** a token the role mappings mark as an agent (for example a client-credentials
  claim) is an agent; on first use it is recorded in `agents` with the default sets (Read,
  Propose prices). A platform admin changes its sets on the Access screen.
- **Tools** (one per operation; names are verbs on nouns): prices and history, proposals
  (submit, list, approve, reject), price sources and runs, models, routes and groups, budgets
  and defaults, spending queries, audit search and request trail, refusals, unpriced usage,
  tool reviews, change history, block and unblock. `tools/list` shows only the tools
  the agent's permissions allow (AG-4); every call is checked again.
- **Records:** every call is written to `agent_calls` before it is answered; changes are also in
  `admin_changes` in the same transaction, under the agent's identity and interface `mcp`.
- Text that came from outside (evidence, model names, tool definitions) is returned in data
  fields and described as untrusted in each tool's description (NFR-11).

## 8. Roll-ups and retention

- **Filling:** every charge adds its request id to `rollup_queue` in the charge transaction. A
  job on every instance runs every two seconds: it takes up to 10,000 queued ids with
  `FOR UPDATE SKIP LOCKED`, adds their totals into the hour, day, week (Monday start) and month
  rows of their T_allow, and deletes them from the queue, in one transaction. Two instances
  share the work without overlap; a crash rolls the batch back for the next run. Late reports
  land in the right period because the period comes from T_allow.
- **Exactness (SPD-6):** every level is filled from request detail that still exists, and stores
  sums and counts, so any coarser total is exact; months never come from weeks; deleting detail
  never touches a roll-up.
- **Retention:** a daily job, claimed by one instance under an advisory lock, deletes in batches:
  request detail (`charges`, `charge_items`, `unpriced_usage`) and hour rows after 7 days; day
  rows after 14 months, week rows after 27 months, month rows after 38 months. Detail is deleted
  only when its request is no longer queued. A detail window under 2 days is refused at startup.
  `budget_usage` (running budget totals) and the audit log keep their own rules.
- **Timeliness (NFR-16):** views read roll-ups only; with a two-second job a charge shows within
  about 5 seconds. System health shows the oldest queued charge.

## 9. Dashboard backend

Every list uses keyset paging (an opaque cursor; 50 rows by default, at most 500), every
figure can be exported as CSV from the same query, and every endpoint is in the operation table.
Target for each (NFR-15): 95% of answers within 2 seconds, measured by a test on a generated
data set of 10 million requests a week and 10,000 users with full retention.

| Screen | Read operations | Reads from |
|---|---|---|
| Overview | `overview` (spending this period, top teams and models, counts needing attention) | Roll-ups; small indexed counts, cached 10 s |
| Spending | `spending` (group by user, team, organization, model, route or group; by hour, day, week or month; filters), `requests` (drill-down) | Roll-up level of the bucket; `charges` within the detail window |
| Budgets | `budgets` (sort by percent used; filter by owner kind and period) | `budgets` with `budget_usage` |
| People and teams | `users`, `teams`, `organizations`, each with budgets, spending, recent requests | Existing tables, roll-ups |
| Models | `models` (routes, group, status, completeness warnings), `unregistered_models`, `unrouted_labels` | Registry; audit refusals and server checks of 30 days, by partial index |
| Prices | `prices` (in effect at a time, default now), `route_price_history`, `scheduled_prices` | In-memory catalog |
| Price proposals | `price_proposals`, `price_proposal` (rate-by-rate difference) | `price_proposals` |
| Price sources | `price_sources`, `price_source_runs` | Source tables |
| Unpriced usage | `unpriced_usage` (by route and kind over time), `unpriced_events` | Roll-ups; `unpriced_usage` within the detail window |
| Audit log | `decisions` (filters), `request_trail`, `refusals` (by reason over time) | `audit_log` with new concurrent indexes on time, model and refusal reason |
| Tool reviews | `tool_reviews`, `tool_review` | Existing |
| Change history | `changes` (actor, kind, target, time) | `admin_changes`, new indexes |
| Access | `role_mappings`, `agents` | Tables above |
| My usage | `my_models`, `my_spending`, `my_budgets`, `my_requests` | Same queries, scoped to the session |
| System health | `health` (instances, report delay, reconciliation, roll-up lag, jobs, sources) | `instances`, `job_runs`, reconciler state |

## 10. Removals

| Goes | Replaced by |
|---|---|
| Refusal `model_not_priced`, `src/unpriced.rs`, `GET /api/v1/unpriced-models`, `POST /api/v1/unpriced-models/{model}/lift` | Unpriced-usage events; the `unpriced_models` table stays unused until a later stop-all release |
| Charging from `agw.ai.usage.cost.total` | Charging from usage counts at the companion's prices |
| Dollar reconciliation against `agentgateway_gen_ai_client_cost_usd_total` | Reconciliation by token sums and counts |
| `modelCatalog` and its neutral tiers in `examples/agentgateway/config.yaml` | The price catalog (imported once as proposals) |
| Re-reading `[model_groups]` from the settings file every second | Seed at first start only |
| The token-paste admin page (`crates/companion/src/admin/ui/`) | The dashboard, removed in the first dashboard milestone (SGN-7) |

## 11. Milestones

Each milestone is one pull request, ships on its own, keeps a rolling upgrade possible, and is
done when its tests pass in CI against the pinned gateway, both companion instances and
PostgreSQL. Each also updates the operator documentation it affects.

| # | Delivers | Automated acceptance tests |
|---|---|---|
| 1 | Foundations: concurrent-index migration step; `data_revisions` reloads; operation table with permissions (existing admin and viewer roles mapped onto it); idempotency keys; actor kind and interface on `admin_changes` | A change at one instance applies at the other within 2 s; a repeated key returns the stored answer, a reused key with another request is refused; a stale version is refused; the index step runs once with two instances and does not block checks |
| 2 | Model registry, groups and routes as data; seeding from the settings file; refusals for unregistered, pending and disabled models; drift lists (MDL-1 to MDL-5, PA-13) | Each refusal reason reaches the caller; approval makes a model routable without a gateway edit |
| 3 | Price catalog: rate kinds, versions, conditions, history, scheduled versions, prices at a past date, completeness warnings, direct edits by admins (PRC-1 to PRC-6, PRC-10, PRC-12, PA-4, PA-7, FV-2, FV-3, DV-1) | Versions are immutable; a scheduled version lists as scheduled and then applies; a price change applies on both instances without a restart |
| 4 | Charging from counts; added access-log fields in the example; unpriced events and metric; per-request charges for KServe; removal of price refusals, lift endpoint and cost-based charging (CHG-1, CHG-2, CHG-4, CHG-5, PRC-9, PA-5) | Every rate kind; tiers; the version in effect at T_allow when a change lands mid-request; unpriced usage never refuses and is not charged later; a repeated report charges once |
| 5 | Reconciliation by counts; system health API (CHG-3, PA-14) | A dropped report raises a shortfall, a duplicated report an excess; a gateway restart is left out |
| 6 | Proposals and approvals, bulk approval, no self-approval; seeding from the gateway catalog (PRC-8, PRC-13, PA-6, AG-2 through the API) | Proposal not in effect until approved; self-approval refused; approved for a future time lists as scheduled |
| 7 | OpenRouter source, runs and health (PRC-7, PRC-11, PA-8) | Against a fake listing: changes apply automatically, only to OpenRouter routes; an unreadable listing or dropped route is flagged and the last price kept; a run is not repeated by the second instance |
| 8 | Roll-ups, retention, spending and CSV operations (SPD-1 to SPD-6, FV-1) | Totals match the ledger exactly at every level and in CSV; late reports land in their period; retention keeps roll-ups intact; a charge shows within 10 s; the 2-second target on the generated data set |
| 9 | Sign-in, sessions, CSRF, role mappings as data, logout (SGN-1 to SGN-6) | Browser tests: one-click sign-in through Keycloak in the CI test stack; session works on both instances and survives a restart; forged cross-site requests refused; mapping change applies within 2 s; no token in pages, URLs, logs |
| 10 | MCP interface and agent permissions (AGT-1 to AGT-5, AG-1 to AG-4) | An agent with client credentials lists only its tools, reads, proposes, applies a permitted change under its own identity, and is refused everything else; reserved actions are refused even when granted in data |
| 11 | Dashboard, part 1 after the visual design review: shell, sign-in, Overview, Spending, Budgets, People and teams, My usage; token-paste page removed | Browser tests of PA-1 to PA-3, PA-12, TL-1 to TL-4, FV-1, FV-4, DV-1 to DV-3 with screenshots; automated WCAG 2.2 AA check of each screen; keyboard-only run |
| 12 | Dashboard, part 2: Models, Prices, Price proposals, Price sources, Unpriced usage | Browser tests of PA-4 to PA-8, PA-13, FV-2, FV-3; WCAG check |
| 13 | Dashboard, part 3: Audit log, Tool reviews, Change history, Access, System health | Browser tests of PA-9 to PA-11, PA-14, TL-3; WCAG check |
| 14 | Portability: same release with a second identity provider and settings only; multi-platform images checked (NFR-1 to NFR-5) | Portability test; image platform test |
| 15 | Live voice: every response in a session charged, budgets enforced during a session, the realtime refusal removed (CHG-6, [#156](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/156)) | A multi-response session is charged for every response; a session past its budget is stopped; the audit log records the session |

## 12. Risks and questions for the owner

### Risks

- **Counts the gateway does not report.** Web searches and the 1-hour cache-write share are not
  observable through agentgateway 1.8.1, and the service tier is not reported for `custom`
  provider routes. Version 1 charges cache writes at one rate, uses the requested tier when none
  is reported, and shows web search as "not observable" on routes that expect it. We will ask
  upstream for these fields; each upgrade's behaviour test shows when they arrive.
- **Provider semantics.** The split of overlapping counts follows the providers' documented
  formats, verified with fakes, not real providers.
- **Roll-up size.** One row per user, team, organization, model and route per period could grow
  large; the generated-data test in milestone 8 decides whether narrower roll-ups are needed.
- **Audit log growth.** New indexes on a table of hundreds of millions of rows take hours to
  build concurrently; the screens that need them are slower until then.

### Owner decisions on this design

1. **Live voice** is built in version 1 so it works, as milestone 15
   ([#156](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/156)).
2. **No upgrade path.** Nothing is in production; a new deployment imports its settings file's
   models as proposals.
3. **Tests run only in the project's own continuous integration.** Sign-in is tested with Keycloak
   inside the test stack; no outside identity provider, service or account.
4. **Trusted price lists apply automatically, with no extra guard.** Every change appears in price
   history.
