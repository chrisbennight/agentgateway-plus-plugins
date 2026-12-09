# Design

This project is an LLM gateway made of three parts:

- **agentgateway**, run unmodified from its signed open-source release image, pinned by digest
  with its signature verified before use. It handles routing, retries, fallbacks, OAuth token
  checks, API keys, token exchange, pricing, logs, and metrics.
- **The companion service**, which we write. agentgateway calls it before each request and before
  each server attempt. It manages users and teams, the audit log, dollar budgets, spend metrics, and
  pricing for KServe calls.
- **The Cedar policy service**, which we write. It evaluates [Cedar](https://www.cedarpolicy.com/)
  policies. The companion service calls it over AuthZEN (the OpenID Authorization API 1.0), so the
  policy engine can be replaced later without changing the companion service.

Both services will be written in Rust (see [Language](#language)).

agentgateway calls the companion service using Envoy's external authorization protocol (gRPC
`ext_authz`). Because that protocol is widely used and stable, the companion service can later run
behind Envoy or another gateway that supports it.

Items marked **tested** were verified on agentgateway v1.8.1, the image pinned in
[`deploy/agentgateway.image`](../deploy/agentgateway.image), on 2026-12-04, 2026-12-05, and 2026-12-07. The
behaviour tests in [`crates/behaviour-tests`](../crates/behaviour-tests/README.md) recheck the items
listed in that README against the pinned image; the remaining behaviour-test issues add tests for
the other items, such as token exchange and custom prices.

## Outcomes

| Outcome | agentgateway provides | We build |
|---|---|---|
| OAuth sign-in | Token validation: signature, issuer, audience, expiry, key rotation | Configuration and tests |
| Token exchange | OAuth token exchange (RFC 8693) per server group | Configuration and tests |
| Cedar model access | Calls to an external authorization service on the route and on every server attempt | The Cedar policy service, the policy check, the audit log, and the policy-filtered model list |
| Dollar budgets per user, team, and organization | Cost and token counts per request; custom prices; dollar budgets per API key only | The spend ledger with overlapping budget periods, our price list, user and team records, and spend metrics |
| Admin interface | An admin port with no sign-in, kept on localhost | An admin API and web interface in the companion service |
| KServe v2 | Routing and failover | Per-request pricing and tests verifying each outcome for KServe |

## What agentgateway already provides

- **Model routing.** Supports chat completions, embeddings, Anthropic `/v1/messages`, the Responses
  API, and rerank, with translation between those formats. Supported providers include OpenAI,
  Anthropic, Bedrock, Vertex, Gemini, Azure, and any OpenAI-compatible server via the `custom`
  provider. (Tested: chat, streaming, embeddings, `/v1/messages`.)
- **Retries and fallback** across priority groups of model servers. (Tested.)
- **Token checks.** Fetches signing keys from the identity provider and refreshes them every 15
  minutes by default, checks issuer and audience, and rejects requests without a token in strict
  mode. The default mode is optional, which allows requests without a token. (Tested: strict mode.)
- **API keys** with metadata, written in the configuration file or (standalone mode only) stored in
  Postgres, with per-key dollar or token budgets. (Tested.)
- **External authorization calls** on the listener, route, and backend. The backend call runs on
  every server attempt, including retries and fallbacks; this is not documented. By default, the
  gateway rejects the request if the authorization service is slow or unreachable. The default
  timeout is 2 seconds; this deployment uses 300 ms. (Tested.)
- **OAuth token exchange** (RFC 8693) per server group, each with its own audience. (Tested.)
- **Token rate limits per user** through an external rate-limit service. These count tokens, not
  dollars.
- **Prices.** Includes a built-in price list fixed at build time, a downloadable list of about 1,150
  models regenerated from the main branch, and custom prices. Per-request costs are sent to logs,
  OpenTelemetry, and Prometheus. (Tested: custom prices.)
- **High availability.** Multiple instances can share one Postgres database. Configuration files
  reload without a restart. (Tested: reload takes about 3 seconds.)
- **Signed releases.** Release images are signed with cosign by the project's release workflow.
  (Tested.)

## What we build

| Need | How |
|---|---|
| Token type check | A rule in agentgateway's configuration reads the token header and accepts `at+jwt` and `application/at+jwt` (tested with both values). The check is set per identity provider, because some providers do not set the token type. |
| Users, teams, and organizations | The companion service creates them from token claims when first seen. An API key is charged to the team named in its metadata; a key without a team is refused. |
| API keys | Each key is written in agentgateway's configuration file under the route-level `apiKey` policy, with `team` metadata. Keys in agentgateway's database are not used, because their requests get no check before each server attempt (tested). The file holds only each key's SHA-256 hash (`keyHash`), so it contains no usable key; it is generated at deployment and never committed. |
| Cedar model access | The companion service queries the Cedar policy service on every route check and every server attempt. |
| Audit log | The companion service records every decision before responding. |
| Dollar budgets | The companion service checks every budget that applies before each server attempt and charges the actual cost from agentgateway's cost reports afterward (see [Budgets](#budgets)). |
| Price overrides | Our price list, keyed by provider and model name (the provider names agentgateway uses for price lookup, such as `openai` or `custom`), replaces agentgateway's built-in price for each model it names. Each entry becomes a `config.modelCatalog` entry for that provider and model, so agentgateway's reported cost already includes it. |
| Admin interface | The companion service serves an admin API and web interface for budgets, users, teams, and organizations, and records every change in the audit log. Admins sign in with OAuth access tokens; only claims on an allow list grant the admin role, which can make changes, or the viewer role, which can only read. |
| Spend metrics | Tokens and dollars by user, team, organization, and model. |
| KServe pricing | The companion service prices each `/infer` call from our price list. |
| Policy-filtered model list | The companion service serves `/v1/models` and `/models` through exact-path routes (tested). |

## How a request flows

1. agentgateway validates the access token or API key.
2. The route check calls the companion service to resolve identity, get the Cedar decision, and
   write the audit record. It allows the request with a new request id in the header
   `x-agw-plus-request-id`, replacing any value the caller sent.
3. agentgateway selects a model server. Before each attempt, including retries and fallbacks, the
   server check calls the companion service again to get the Cedar decision for that server,
   check that every budget that applies has money left, and write the audit record.
4. If the server needs caller identity, agentgateway exchanges the token for one issued to that
   server. A failed exchange refuses the request. API-key callers have no token to exchange, so
   their requests to such servers are refused.
5. After the response, agentgateway reports the request; the access log copies the request id from
   the header. The companion service charges the cost to every budget that applies and links it to
   the audit records by that id. For chat and embeddings the cost
   comes from the report; KServe inference calls carry no cost in the report, so the companion
   service charges the price from our price list. KServe metadata, readiness, and health calls are
   checked but not charged.

## Budgets

- **Periods.** Each budget has a dollar amount, an owner (a user, team, or organization, or the
  default for new ones), and a period: hour, day, week, month, or a custom length. Periods start at
  fixed boundaries, such as the top of the hour or Monday, in a configured time zone (UTC by
  default), and spending resets to zero when a period ends.
- **Overlapping budgets.** One owner can have several budgets, for example $5 per hour and $100 per
  week. Every request counts toward every budget that applies to the caller, including those of
  their team and organization. Each budget resets on its own schedule. A charge counts in the
  period in which the request started, even if the response arrives after that period ends.
- **Check first, charge after.** A request is refused with a 429 when any budget that applies is
  used up. Nothing is reserved in advance, so requests need no output limit and the request body is
  not read. Budgets are therefore approximate: a caller can go over by the cost of their requests
  not yet charged when the budget ran out, meaning requests still running or finished requests
  whose cost report is still in the collector's queue. agentgateway sends reports about once a
  second, so this is roughly the cost of the caller's concurrent requests plus about a second of
  their requests (measured in [the ledger prototype](ledger-prototype.md#overspend-at-a-limit):
  50 concurrent one-second requests went over by exactly those 50). A lost report is found when
  the ledger is compared with agentgateway's cost metric, which raises an alert.
- **Prices.** Our price list overrides agentgateway's built-in prices by provider and model name
  (the `custom` provider is looked up as `custom`, `openAI` as `openai`); other models use
  agentgateway's price. Reports give the cost as text, such as `"0.025"`. A model with no price at all raises an alert and is refused after its
  first cost report. An optional strict setting refuses every model that is not in our own list.
- **Availability.** Because the gateway denies when it cannot confirm a request is allowed, all
  model traffic is refused while Postgres or the companion service is unavailable. This is intended.

## agentgateway behaviours the design must account for

- **Budgets apply to API keys only.** They work in standalone mode only, charge after the response
  (so the request that crosses the limit still completes), and track counts in memory with a
  database write every 5 seconds. Pull request 4314, which proposed sharing one budget across keys,
  was closed without merging. Because of this, the companion service maintains its own ledger.
- **Models without a price are not charged** against a dollar budget (agentgateway issue 4143; the
  documentation now states this). The companion service refuses unpriced models, as described in
  [Budgets](#budgets).
- **Logs and OpenTelemetry exports can drop entries** under load, and a disk-backed collector queue
  can deliver a report more than once. agentgateway does not resend an OTLP export that failed
  (tested in [the ledger prototype](ledger-prototype.md#postgres-restart-under-load)), so cost
  reports go through an OpenTelemetry Collector with a disk-backed queue. The companion service
  writes the audit log itself; the ledger ignores duplicate reports and reconciles against
  agentgateway's cost metric.
- **Cost reports carry our prices** (tested). A price in our list, applied as a
  `config.modelCatalog` entry without `metadata`, replaces agentgateway's built-in price for that
  provider and model name. The cost appears as `agw.ai.usage.cost.total` in the access log and its
  OpenTelemetry export (written as text, such as `"0.025"`) and in the
  `agentgateway_gen_ai_client_cost_usd_total` metric, which the ledger is compared with. A model
  with no price is reported with its token counts and no cost field, adds nothing to the cost
  metric, and counts as `Missing` in `agentgateway_cost_catalog_lookups_total`, so the companion
  service can recognise it.
- **Cost reports are matched to checks by an id the route check hands out** (tested). agentgateway
  has no request id that both the checks and the report carry and a caller cannot influence: the
  check's `id` field is new for every check, and the trace id is shared only with tracing on and is
  chosen by any caller that sends a `traceparent` header. So the companion service's route check
  allows the request with a header `x-agw-plus-request-id: <new random id>` that replaces any
  caller-sent header of that name. The backend check before each attempt sees that header, and the
  access log copies it into the field `agw_plus.request_id` with the CEL expression
  `request.headers["x-agw-plus-request-id"]`, which the OpenTelemetry export also carries.
  Every backend check of a request carries the same id, on each retry and on failover to another
  priority group (tested).
- **Refusals reach the caller unchanged** (tested). A check denied with 429, a body, and a
  `retry-after` header gives the caller exactly that, from the route check and from the backend
  check, and the model server is not called.
- **The recorded user is set explicitly** (tested). Since 1.8 agentgateway records the token's email
  as the user by default; `config.standardAttributes.user` (for example
  `jwt.iss + '#' + jwt.sub`) makes the access log and its export record the chosen value instead.
- **API key metadata reaches the check only when the policy sends it** (tested). With the
  `extAuthz` policy setting `protocol.grpc.metadata` to `{'apiKey': apiKey}`, the check carries the
  key's metadata, including its team, with the key itself redacted; the key's header is removed
  before the check.
- **Keys in agentgateway's database get no check before each server attempt** (tested). Keys stored
  in Postgres work only with the `apiKey` policy of the `llm` section, which has no backend-level
  check, and its models cannot use a backend that has one. So API keys are written in the
  configuration file under the route-level `apiKey` policy, where both checks see their metadata
  (tested). A key written as `keyHash: sha256:<hex>` instead of `key` works the same way (tested).
  agentgateway also expands `${VAR}` references from its environment in the configuration file
  (documented, not yet tested).
- **A dollar sign followed by a name or digit is expanded as an environment variable anywhere in
  the configuration file, even in comments** (tested: a comment mentioning "$1" stopped the
  gateway from starting with "environment variable not found").
- **The decision cache skips both the decision and the audit record**, so it stays disabled.
- **Anthropic-format requests sent to the `openAI` provider go upstream as `/v1/responses`**
  (since 1.6) when the provider is configured with `baseUrl` (tested); with only `hostOverride`,
  the body was converted but the caller's `/v1/messages` path was kept when checked by hand.
  OpenAI-compatible servers such as vLLM are configured as `custom` providers instead.
- **The token type is not available to CEL directly.** `jwt` holds only the verified claims, so the
  token type rule decodes the header from `jwt.rawToken` (tested; see
  `crates/behaviour-tests/README.md`).
- **A plain route with multiple backends does not fail over** to a second backend (tested). KServe
  server groups are configured as AI providers that pass requests through unchanged, which enables
  failover and preserves the path and body byte for byte (tested). According to agentgateway's
  documentation, the first request to a failing server still returns its error and failover applies
  from the next request. Without a retry policy, the first request got the error, and failover
  applied within a few requests in testing (usually the very next one, but not always). With a
  route `retry` policy for 5xx answers, the first request fails over within the same request and
  succeeds (tested), so KServe routes retry 5xx answers.
- **Every provider in an `ai` backend has the same backend name**, so the backend-level check
  cannot tell servers apart by itself. Each provider gets its own `extAuthz` policy with a fixed
  server label in `protocol.grpc.context` (sent as `context_extensions`), and the requested model is
  sent through `protocol.grpc.metadata` from `llm.requestModel` (tested).
- **Token exchange reads the caller's token with `jwt.rawToken.unredacted()`.** The plain
  `jwt.rawToken` is redacted, and with it agentgateway refuses the request with a 400 (tested).
- **Unsafe defaults to avoid.** Token checks default to optional mode, authorization checks can be
  configured to allow requests on failure, and the admin port has no authentication. This
  deployment uses strict mode, rejects requests on failure, and binds the admin port to localhost.
- **Rapid release pace.** Version 1.0 was released in March 2026 and 1.8 on December 1, with
  breaking changes in 1.6, 1.7, and 1.8 and no long-term-support releases in the open-source build.
  Every upgrade runs the behaviour tests first.

## Open-source and paid features

Solo.io sells an Enterprise edition. Its comparison page lists these features as Enterprise-only:
budgets on Kubernetes by user or group, the cost management interface, a built-in authorization
service with OPA, access control for the management interface, and long-term-support releases. MCP
tool modes, including Code Mode, are also Enterprise-only. This project assumes those features will
remain Enterprise-only and builds what it needs in its own services.

## Language

Both services will be written in Rust.

- Cedar's main implementation is the Rust `cedar-policy` crate, including its policy validator. The
  Cedar policy service validates policies against a schema at startup. In Go's `cedar-go`, schema
  validation is still experimental (`x/exp/schema/validate`, with no API stability promise), and
  policy templates are not supported.
- agentgateway itself is written in Rust.
- The companion service limits throughput under load (see [Speed](#speed)), which favours a
  compiled language without a garbage collector.

## Speed

Measured on a shared laptop against an instant fake model server, with two gateways and the
[ledger prototype](ledger-prototype.md) doing both checks (6 budgets read from Postgres and an
audit record written and committed before each answer) and charging every request:

- One request at a time: 0.75 ms added at the median and 5.6 ms for the slowest 1%.
- 64 concurrent requests: about 7,200 requests per second (14,500 checks per second), with 7 ms
  added at the median and 15 ms for the slowest 1%; Postgres used about 2.5 CPU cores. The gateways
  alone handled about 54,000 requests per second.

The slowest answers wait for Postgres to flush its log to disk, so the companion service batches
its database writes (group commit) and needs storage with low, steady flush times. No speed
target was set before the measurement, so these numbers are observations rather than a pass;
#20 records the target the companion service must meet.

## Order of work

1. Set up the repository, and turn the agentgateway behaviours listed above into tests.
2. Prototype the spend ledger and audit log, and measure them under load with two gateway
   instances. If the prototype misses its speed or overspend targets, change the design before
   building further. (Done: the overspend bound and the failure behaviour hold; speed was
   measured without a target, which #20 sets; see [the results](ledger-prototype.md).)
3. Build a first end-to-end slice: a signed-in caller, one chat model, one KServe model, one Cedar
   rule, one dollar budget, and an audit record.
4. Complete OAuth sign-in, token exchange, Cedar model access, dollar budgets, the admin interface,
   and KServe.
5. Add release images, upgrade checks, examples, and documentation.

## Evidence

- Khan, "Token Budgets: An Empirical Catalog of 63 LLM-Agent Budget-Overrun Incidents",
  arXiv:2606.04056, 2026: concurrent requests overshot an unprotected budget in 30 of 30 runs and
  disciplined approaches in 0 of 30. This project accepts a bounded overshoot instead, and measures
  it.
- Shaw, "No Decision Without a Record", arXiv:2611.40782, 2026: writing the audit record before
  answering lost no decisions under injected faults; an asynchronous write lost 7 acknowledged
  decisions in 5 of 5 runs.
- Sasidharan et al., "Governing Enterprise AI Traffic at Scale", arXiv:2610.35509, 2026: a production
  gateway on Envoy with the same split between proxy and policy service.
- Solo.io, "Differences from open source":
  https://docs.solo.io/agentgateway/kubernetes/latest/documentation/about/overview/
- agentgateway budget documentation:
  https://agentgateway.dev/docs/standalone/latest/llm/cost-controls/budget-limits/
- OpenID Foundation, "Authorization API 1.0": https://openid.net/specs/authorization-api-1_0.html
- cedar-go, "Comparison to the Rust implementation":
  https://github.com/cedar-policy/cedar-go#comparison-to-the-rust-implementation
