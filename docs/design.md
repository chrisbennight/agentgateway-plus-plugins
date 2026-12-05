# Design

This project is an LLM gateway made of three parts:

- **agentgateway**, run unmodified from its signed open-source release image. It handles routing,
  retries, fallbacks, OAuth token checks, API keys, token exchange, pricing, logs, and metrics.
- **The companion service**, which we write. agentgateway calls it before each request and before
  each server attempt. It manages users and teams, the audit log, dollar budgets, spend metrics, and
  pricing for KServe calls.
- **The Cedar policy service**, which we write. It evaluates [Cedar](https://www.cedarpolicy.com/)
  policies. The companion service calls it over AuthZEN (the OpenID Authorization API 1.0), so the
  policy engine can be replaced later without changing the companion service.

agentgateway calls the companion service using Envoy's external authorization protocol (gRPC
`ext_authz`). Because that protocol is widely used and stable, the companion service can later run
behind Envoy or another gateway that supports it.

Items marked **tested** were verified on agentgateway v1.8.1
(`ghcr.io/agentgateway/agentgateway@sha256:d6298255637ec9712b02287d7eb097dc419dd2093b0946567714b51838b9b695`)
on 2026-12-04 and 2026-12-05.

## Outcomes

| Outcome | agentgateway provides | We build |
|---|---|---|
| OAuth sign-in | Token validation: signature, issuer, audience, expiry, key rotation | Configuration and tests |
| Token exchange | OAuth token exchange (RFC 8693) per server group | Configuration and tests |
| Cedar model access | Calls to an external authorization service on the route and on every server attempt | The Cedar policy service, the policy check, the audit log, and the policy-filtered model list |
| Dollar budgets per user, team, and organization | Cost and token counts per request; dollar budgets per API key only | The spend ledger, user and team records, and spend metrics |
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
- **API keys** stored in Postgres, with per-key dollar or token budgets, in standalone mode only.
  (Tested.)
- **External authorization calls** on the listener, route, and backend. The backend call runs on
  every server attempt, including retries and fallbacks; this is not documented. By default, the
  gateway rejects the request if the authorization service is slow or unreachable. The default
  timeout is 2 seconds; this deployment uses 300 ms. (Tested.)
- **OAuth token exchange** (RFC 8693) per model server, each with its own audience. (Tested.)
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
| Token type check | A rule in agentgateway's configuration reads the token header and accepts `at+jwt` and `application/at+jwt` (tested with `at+jwt`). |
| Users, teams, and organizations | The companion service creates them from token claims when first seen. |
| Cedar model access | The companion service queries the Cedar policy service on every route check and every server attempt. |
| Audit log | The companion service records every decision before responding. |
| Dollar budgets | The companion service reserves the maximum possible cost on each server attempt and settles the actual cost from agentgateway's cost reports. |
| Spend metrics | Tokens and dollars by user, team, organization, and model. |
| KServe pricing | The companion service prices each `/infer` call using its own price table. |
| Policy-filtered model list | The companion service serves `/v1/models` and `/models` through exact-path routes (tested). |

## How a request flows

1. agentgateway validates the access token or API key.
2. The route check calls the companion service to resolve identity, get the Cedar decision, and
   write the audit record.
3. agentgateway selects a model server. Before each attempt, including retries and fallbacks, the
   server check calls the companion service again to get the Cedar decision for that server,
   reserve budget at that server's price, and write the audit record.
4. If the server needs caller identity, agentgateway exchanges the token for one issued to that
   server.
5. After the response, agentgateway reports the request's cost. The companion service settles the
   reservation from that report, links it to the audit records, and releases reservations for any
   failed attempts.

## agentgateway behaviours the design must account for

- **Budgets apply to API keys only.** They work in standalone mode only, charge after the response
  (so the request that crosses the limit still completes), and track counts in memory with a
  database write every 5 seconds. Pull request 4314, which proposed sharing one budget across keys,
  was closed without merging. Because of this, the companion service maintains its own ledger.
- **Models without a price are not charged** against a dollar budget (agentgateway issue 4143; the
  documentation now states this). The companion service rejects calls to unpriced models.
- **Logs and OpenTelemetry exports can drop entries** under load, and a disk-backed collector queue
  can deliver a report more than once. The companion service writes the audit log itself; the
  ledger ignores duplicate reports and reconciles against agentgateway's cost metric.
- **The decision cache skips both the decision and the audit record**, so it stays disabled.
- **Anthropic-format requests sent to the `openAI` provider go upstream as `/v1/responses`**
  (since 1.6). OpenAI-compatible servers such as vLLM are configured as `custom` providers instead.
- **A plain route with multiple backends does not fail over** to a second backend (tested). KServe
  server groups are configured as AI providers that pass requests through unchanged, which enables
  failover and preserves the path and body byte for byte (tested). The first request to a failing
  server still returns its error; failover applies starting with the next request.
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

## Speed

Measured on a laptop VM against an instant fake model server: agentgateway adds about 0.06 ms per
request and handled about 59,000 requests per second on 2 CPUs. Each authorization call to the
companion service added about 1.1 ms; the route and server checks together, including all companion
work, added about 2.5 ms. The slowest 1% of requests has not been measured yet. Under load, the
companion service rather than the gateway limits throughput, so it is written in a compiled
language and batches its database writes.

## Order of work

1. Choose Go or Rust for both services, and turn the agentgateway behaviours listed above into
   tests.
2. Prototype the spend ledger and audit log, and measure them under load with two gateway
   instances.
3. Build a first end-to-end slice: a signed-in caller, one chat model, one KServe model, one Cedar
   rule, one dollar budget, and an audit record.
4. Complete OAuth sign-in, token exchange, Cedar model access, dollar budgets, and KServe.
5. Add release images, upgrade checks, examples, and documentation.

## Evidence

- Khan, "Token Budgets: An Empirical Catalog of 63 LLM-Agent Budget-Overrun Incidents",
  arXiv:2606.04056, 2026: concurrent requests overshot an unprotected budget in 30 of 30 runs and
  disciplined approaches in 0 of 30.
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
