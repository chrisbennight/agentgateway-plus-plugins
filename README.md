# agentgateway-plus-plugins

A ready-to-run LLM gateway built on open-source
[agentgateway](https://github.com/agentgateway/agentgateway), with two small services that add
features not included in the open-source build.

- **OAuth sign-in.** Callers authenticate with an OAuth 2.0 / OpenID Connect access token from their
  identity provider, or with a gateway API key. agentgateway validates the tokens itself; this
  project configures and tests those checks.
- **Token exchange.** Each model server gets a token issued only for that server that identifies the
  caller, rather than a shared key. agentgateway's built-in OAuth token exchange handles this.
- **Cedar model access.** Policy owners write [Cedar](https://www.cedarpolicy.com/) policies to
  control which users, teams, and organizations can use which models. The gateway checks policy
  before every model call and again for each server it tries. It denies the request if the answer is
  no, or if the policy service is slow or unreachable. Every decision is recorded in an audit log.
- **Dollar budgets per user, team, and organization.** The companion service reserves the maximum
  cost of a request before the call and settles the actual cost afterward, so concurrent requests
  cannot exceed a limit. Metrics report token and dollar usage by user, team, organization, and
  model.
- **KServe v2 inference.** Clients call `POST /v2/models/{name}/infer` (the KServe Open Inference
  Protocol) through the same gateway, using the same sign-in, Cedar checks, budgets, failover,
  logging, and per-request pricing.

agentgateway runs unmodified from its signed release image. It talks to the companion service over
Envoy's standard external authorization protocol, so no fork of agentgateway is required.

## Status

Design stage; no code has been written yet. The plan is tracked in
[issue #1](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/1), and
[docs/design.md](docs/design.md) covers the design, what agentgateway already provides, what this
project builds, and the agentgateway behaviours the design relies on.

## Planned order of work

1. Choose the language for the two services and turn the agentgateway behaviours the design relies
   on into tests that run on every upgrade.
2. Build a prototype of the spend ledger and measure it under load before building the rest.
3. Build a first working slice: a signed-in caller, one chat model, one KServe model, one Cedar
   rule, one dollar budget, and an audit record, tested end to end.
4. Finish each area: OAuth sign-in, token exchange, Cedar model access, dollar budgets, and KServe.
5. Add release images, upgrade checks, examples, and documentation.

## Not in scope

MCP and agent-to-agent traffic (agentgateway supports them, but this deployment disables them; Code
Mode for MCP tools is in the backlog), Kubernetes and Helm for now (Docker Compose is the reference
deployment), conditions attached to an "allow" decision, model request types that agentgateway does
not route (such as batches and files), and policy engines other than Cedar.
