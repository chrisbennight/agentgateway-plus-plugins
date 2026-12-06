# agentgateway-plus-plugins

A ready-to-run LLM gateway built on [agentgateway](https://github.com/agentgateway/agentgateway),
with one companion service that adds the features its open-source build does not provide:

- **OAuth identity with users and teams.** agentgateway checks OAuth 2.0 / OpenID Connect access
  tokens itself. The companion service turns each token's claims into a user, team and
  organization, creating them the first time they are seen, so spending can be tracked per person
  and per team.
- **External policy decisions.** Before each model call, and again for every server the gateway
  tries, the companion service asks an outside policy service (AuthZEN, with OPA or Cerbos behind
  it) whether this caller may use this model. It refuses the call when the answer is no, and also
  when the policy service is slow or unreachable. Every decision is written to an audit log.
- **Spend limits per user, team and organization.** agentgateway reports the cost of each request.
  The companion service reserves an estimated cost before the call and settles the real cost
  afterwards, so concurrent requests cannot overspend a budget.
- **KServe v2 inference.** Clients call `POST /v2/models/{name}/infer` (the KServe Open Inference
  Protocol) through the same gateway, with the same keys, policy checks, retries, logging and
  per-request pricing as chat models. Each model server can receive a token issued for it alone,
  through OAuth token exchange.

agentgateway runs unmodified from its signed release image. The companion service talks to it over
Envoy's standard external authorization protocol, so no fork of agentgateway is needed.

## Status

Design stage; there is no code yet. [docs/design.md](docs/design.md) describes what agentgateway
already provides, what the companion service adds, the agentgateway behaviours the design depends
on, and the order of work.

## Planned order of work

1. Turn the agentgateway behaviours the design depends on into tests that run on every upgrade.
2. A prototype of the spend ledger and audit log, measured under load, before the rest is built.
3. OAuth identity, then external policy decisions with the audit log and model list.
4. The spend ledger and budgets.
5. KServe v2 inference, then passing the caller's identity on to model servers.

## Not in scope

MCP and agent-to-agent traffic (agentgateway supports them, but this deployment turns them off),
Kubernetes and Helm for now (Docker Compose is the reference deployment), conditions attached to an
"allow" decision, and request types agentgateway does not route for models, such as batches and
files.

## License

Apache License 2.0. See [LICENSE](LICENSE).
