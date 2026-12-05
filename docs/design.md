# Design

This project is an LLM gateway made of two parts:

- **agentgateway**, run unmodified from its signed release image. It handles routing, retries,
  fallbacks, JWT checks, API keys, token exchange, pricing, logs and metrics.
- **The companion service** (called "the service" below), which we write. It handles everything
  agentgateway's open-source build does not: users and teams, policy decisions, the audit log,
  spend limits per user and team, and pricing for KServe calls.

agentgateway calls the service over Envoy's external authorization protocol (gRPC `ext_authz`).
That protocol is widely used and stable, so the service could later sit behind Envoy or another
Envoy-compatible gateway if needed.

Facts marked **tested** were checked on agentgateway v1.8.1
(`ghcr.io/agentgateway/agentgateway@sha256:d6298255637ec9712b02287d7eb097dc419dd2093b0946567714b51838b9b695`)
on 2026-12-04 and 2026-12-05.

## What agentgateway already provides

- **Model routing.** Chat completions, embeddings, Anthropic `/v1/messages`, the Responses API and
  rerank, with translation between those formats. Providers include OpenAI, Anthropic, Bedrock,
  Vertex, Gemini, Azure and any OpenAI-compatible server through the `custom` provider.
  (Tested: chat, streaming, embeddings, `/v1/messages`.)
- **Retries and fallback** between priority groups of model servers. (Tested.)
- **JWT checks**: JWKS keys refreshed every 15 minutes, only asymmetric keys accepted, issuer and
  audience required, and a strict mode that refuses requests without a token. (Tested: strict mode.)
- **API keys** stored in Postgres, with dollar or token budgets per key. (Tested.)
- **External authorization calls** at two points: once per request on the route, and again for
  every server attempt, including retries and fallbacks. A slow (300 ms limit) or unreachable
  authorization service makes the gateway refuse the request. (Tested.)
- **OAuth token exchange** (RFC 8693) per model server, with its own audience. (Tested.)
- **A price list** of about 1,140 models, refreshed daily upstream, plus custom prices. Each
  request's cost is available to logs, OpenTelemetry and Prometheus. (Tested: custom prices.)
- **High availability**: several copies can share one Postgres database, and configuration changes
  reach every copy. Configuration files reload without a restart. (Tested: reload in about 3 s.)
- **Signed releases**: images are signed with cosign by the project's release workflow. (Tested.)

## What the service adds

| Need | How the service provides it |
|---|---|
| `at+jwt` token type check | A rule in agentgateway's own configuration decodes the token header (tested); the service repeats the check. |
| Token introspection (RFC 7662) | The service calls the identity provider until agentgateway supports it (open pull request #3064 upstream). |
| Users, teams and organizations | Created by the service the first time their claims are seen. |
| Policy decisions | The service calls an AuthZEN policy service on every route check and every server attempt. |
| Audit log | The service writes a record of every decision before it answers. |
| Spend limits per user, team and organization | The service reserves an estimated cost before the call and settles the real cost from agentgateway's per-request cost reports. |
| KServe pricing | The service prices each `/infer` call from its own price table. |
| Policy-filtered model list | The service answers `/v1/models` and `/models` through an exact-path route (tested). |

## How a request flows

1. agentgateway checks the access token or API key.
2. The route check calls the service: identity, policy decision, budget reservation, audit record.
3. agentgateway picks a model server. Before each attempt, including retries and fallbacks, the
   backend check calls the service again for a decision about that exact server.
4. If the server needs the caller's identity, agentgateway exchanges the token for one issued to
   that server.
5. After the response, agentgateway reports the request's cost. The service settles the
   reservation from that report and links it to the audit record.

## agentgateway behaviours the design must account for

- **Budgets are per API key only**, and are approximate when several copies run: each copy counts
  in memory and writes to the database every 5 seconds. The service therefore keeps its own ledger.
- **A model with no price skips dollar budgets silently** (upstream issue #4143). The service
  refuses calls to models without a price.
- **Logs and OpenTelemetry exports can drop entries** under load. The audit log is written by the
  service itself, and the ledger is reconciled against agentgateway's cost metric.
- **The decision cache skips both the decision and the audit record**, so it stays off.
- **Anthropic-format requests sent to the `openAI` provider go upstream as `/v1/responses`** (since
  1.7). OpenAI-compatible servers such as vLLM are configured as `custom` providers instead.
- **A plain route with several backends does not fail over** to a second backend (tested). KServe
  server groups are configured as AI providers that forward requests unchanged, which does fail
  over and keeps the path and body byte-for-byte (tested).
- **Unsafe defaults to avoid**: token checks default to optional mode, an authorization check can be
  set to allow on failure, and the admin port has no login. The deployment sets strict mode,
  refusal on failure, and keeps the admin port local.
- **Fast change**: a minor release every 4–6 weeks, several breaking changes since September 2026,
  and no long-term-support releases in the open-source build. Every upgrade runs the behaviour
  tests first.

## Open-source and paid features

Solo.io sells an Enterprise edition. Per its comparison page, budgets by user or group, the cost
management interface, built-in OPA, login control for the admin interface and long-term-support
releases are Enterprise-only. This project assumes they stay that way and builds what it needs in
the service.

## Speed

Measured on a laptop VM with an instant fake model server: agentgateway adds about 0.06 ms per
request and handled about 59,000 requests per second on 2 CPUs. Each authorization call to the
service added about 1.1 ms; route and backend checks together with the full service work added
about 2.5 ms. The service, not the gateway, limits throughput under load, so it is written in a
compiled language and batches its database writes.

## Order of work

1. Behaviour tests for the agentgateway features above.
2. A prototype of the spend ledger and audit log, measured under load with two gateway copies.
3. Identity, policy decisions, audit log and model list.
4. The full spend ledger.
5. KServe v2 and token exchange.

## Evidence

- Khan, "Token Budgets: An Empirical Catalog of 63 LLM-Agent Budget-Overrun Incidents",
  arXiv:2606.04056, 2026: checking a budget and charging afterwards overspends under concurrency;
  reserving first does not.
- Shaw, "No Decision Without a Record", arXiv:2611.40782, 2026: writing the audit record before
  answering lost no decisions under injected faults; writing it afterwards did.
- Sasidharan et al., "Governing Enterprise AI Traffic at Scale", arXiv:2610.35509, 2026: a
  production gateway with the same split between proxy and policy service.
- Solo.io, "Differences from open source":
  https://docs.solo.io/agentgateway/kubernetes/latest/documentation/about/overview/
- agentgateway budget documentation:
  https://agentgateway.dev/docs/standalone/latest/llm/cost-controls/budget-limits/
