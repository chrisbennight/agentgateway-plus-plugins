<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/artwork/header-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/artwork/header.png">
    <img src="docs/artwork/header.png" width="960" alt="agentgateway-plus-plugins: sign-in, access policies, and spending budgets for agentgateway">
  </picture>
</h1>

For teams that share language models, KServe models and MCP tools: run open-source
[agentgateway](https://github.com/agentgateway/agentgateway) with sign-in, Cedar access rules,
an audit log of every decision, and dollar budgets for each user, team and organization.

[![CI](https://github.com/chrisbennight/agentgateway-plus-plugins/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/chrisbennight/agentgateway-plus-plugins/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/chrisbennight/agentgateway-plus-plugins)](https://github.com/chrisbennight/agentgateway-plus-plugins/releases/latest)
[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-2B5089)](LICENSE)

[Quick start](#quick-start) · [What you get](#what-you-get) · [Why this project](#why-this-project) · [How it works](#how-it-works) · [Documentation](#documentation-by-task)

## One request allowed, one refused by policy, one refused by budget

<img src="docs/images/three-outcomes.png" width="480" alt="Three callers pass through the same checkpoint: the first reaches a model server, the second is stopped by a policy, the third is stopped because its budget is used up.">

Alice can run the fraud model because she is a researcher. Dave cannot. When an administrator
sets Alice's hourly budget to zero, even her usual chat request stops. This is real output from
the [Python example](examples/clients/python-examples.py) on the quick start below.

```text
4. alice runs the KServe model fraud-detector
  HTTP 200
  fraud-score: 0.747
5. dave (team support, not a researcher) is refused the KServe model
  HTTP 403
  message: You may not use this model.
6. erin gives alice a budget of $0 an hour; alice's next chat is refused
  HTTP 429
  message: The user budget of $0.00 per hour is used up. It resets at 2026-12-18T16:00:00Z.
```

Each decision is in the audit log before the caller gets an answer. The demo has no prices
configured, so the allowed call records unpriced usage at zero cost. Refusals have no charge row.

```text
server|fraud-detector|200|allowed|0
gateway|fraud-detector|403|the policy does not allow the request|
server|general-chat|429|budget 2 is used up|
```

## What you get

<img src="docs/images/checkpoint.png" width="640" alt="People, programs and AI agents send requests through one checkpoint that checks sign-in and policy, checks budgets for model requests, and records an audit entry, before reaching language models, KServe models and MCP tools.">

- **Sign-in.** Callers use an OAuth 2.0 or OpenID Connect access token from your identity
  provider, or a gateway API key. Requests without either are refused.
- **Cedar access rules.** [Cedar policies](examples/cedar/README.md) decide which users, teams
  and organizations may use which models, checked before routing and again before each server
  attempt, including fallbacks.
- **MCP tool governance.** Tool calls get Cedar decisions and the audit log like model calls,
  with sign-in by an access token or, when turned on, an API key. New and changed
  tool definitions are recorded for review and stay usable; a deployment or a single server can
  [require approval first](crates/companion/README.md#review-mcp-tool-definitions). Budgets apply to model requests, not tool calls. See [tools for agents](#tools-for-agents).
- **Dollar budgets.** Budgets for each user, team and organization, several periods at once,
  such as $5 an hour and $100 a week. A used-up budget refuses the next request with 429. The
  companion charges every request itself, from its usage counts and its own price catalog per
  provider route, with history, scheduled changes, and price proposals that someone other than
  the proposer approves; usage without a price is served and recorded, never refused.
- **An audit log you can query.** Every policy decision and refusal the companion service
  makes is written to PostgreSQL before the response, and records cannot be edited or deleted for six months. Sign-ins that
  agentgateway refuses itself, such as expired tokens, are in its own logs instead.
- **Admin API and web page.** Manage budgets, users, teams and organizations, and block callers;
  the API also manages the model registry and the price catalog, applied within a second, without
  a restart. Every change is recorded with who made it.
- **KServe v2 inference.** `POST /v2/models/{name}/infer` gets sign-in, Cedar checks, budget
  checks and failover. Each call is charged at its route's per-request price.
- **A token for each server.** Where it is configured, agentgateway's own token exchange
  (RFC 8693) gives a model server a token issued for it that names the caller, instead of a
  shared key. This project configures and tests it; in the demo, other servers get none.

<img src="docs/images/admin-budgets.png" width="760" alt="The admin web page listing three budgets: a daily and a weekly budget for the team ml-platform and a daily budget for one user, each with its limit, amount spent, amount remaining and reset time.">

## Why this project

agentgateway's open-source release checks tokens, can ask an outside service before each
request, and exchanges tokens for backends. This project uses those features unchanged, decides
MCP tool calls with Cedar instead of agentgateway's own tool rules, and adds what the
open-source release leaves out or sells separately.
Checked in December 2026:

| | agentgateway open source | [Solo Enterprise](https://docs.solo.io/agentgateway/kubernetes/latest/documentation/about/overview/) | [LiteLLM](https://docs.litellm.ai/docs/enterprise) open source | This project |
|---|---|---|---|---|
| Dollar budgets per user, team and organization | [Per API key only](https://agentgateway.dev/docs/standalone/latest/documentation/llm/cost-controls/budget-limits/) | Yes, paid | Users and teams | Yes |
| Sign-in with your identity provider's tokens | Yes | Yes | [Needs Enterprise](https://docs.litellm.ai/docs/proxy/jwt_auth_reference) | Yes |
| Policy decisions recorded in an audit log | Outside service; access logs only | Built-in OPA, paid | [Needs Enterprise](https://docs.litellm.ai/docs/proxy/audit_logs) | Cedar, every decision |
| KServe v2 `/infer` with sign-in, policy and budget checks | — | — | — | Yes, charged per call |
| MCP tool control | [Rules per tool](https://agentgateway.dev/docs/standalone/latest/documentation/configuration/security/authorization/mcp-authz/) | Yes | Per key, team and organization | Cedar per call, logged; tool changes recorded for review, or held until approved |
| Runs on | Kubernetes or standalone | Kubernetes or standalone | Anywhere | Docker Compose |

A dash means we found nothing documented.

**Choose something else** if you need Kubernetes or Helm, vendor support or long-term-support
releases, many providers out of the box, or polished cost dashboards. If agentgateway's
per-key budgets and rules are enough, run agentgateway alone. This project is new and has one
maintainer.

## Status

- **v1.1.0**, released December 2026. The two service images are signed, with build provenance
  and a software bill of materials, and tested against [agentgateway v1.8.1](deploy/agentgateway.image).
- **Docker Compose on Linux.** The images are built for x86-64 and ARM64. Kubernetes and Helm are out of scope.
- **Approximate budgets.** Requests still running or waiting for their cost report can take
  spending over a limit.
- **Refuses when unsure.** If the companion service or PostgreSQL is down, every model call is
  refused. Checks add [some latency](crates/companion/README.md#speed).
- **Upstream pace.** agentgateway ships a minor release every few weeks, sometimes with breaking
  changes. Follow the [upgrade checks](docs/upgrading-agentgateway.md) before moving the pin.

## Quick start

You need Git, Docker with Compose, Python 3.9 or later and internet access. Ports 3000, 8080
and 9200 on `127.0.0.1` must be free. No model account or GPU is needed: the demo uses local
test models.

**Local demo only.** It uses public demo passwords and plain HTTP, and the Compose project name
`agw-plus`; use a separate Docker environment if you already have a project with that name. The
example approves pending models imported from settings. It removes any zero-dollar hourly
budget Alice has, including one you set yourself.

```sh
git clone --branch v1.1.0 --depth 1 https://github.com/chrisbennight/agentgateway-plus-plugins.git
cd agentgateway-plus-plugins
cp .env.example .env
export AGW_PLUS_COMPANION_IMAGE=ghcr.io/chrisbennight/agentgateway-plus-plugins/companion@sha256:fc541edb67782284845f36f6d0303a5125139ff8eed3038c11db2c710e09969a
export AGW_PLUS_CEDAR_PDP_IMAGE=ghcr.io/chrisbennight/agentgateway-plus-plugins/cedar-pdp@sha256:6251c72662e259b3ed9a8cabeb68026b4615412ade2c41dd728a5146ed3f1d85
docker compose --file compose.yaml --file deploy/compose/published-images.yaml up --wait
python3 examples/clients/python-examples.py
```

The image digests come from the [v1.1.0 release](https://github.com/chrisbennight/agentgateway-plus-plugins/releases/tag/v1.1.0);
[verify their signatures](RELEASING.md#verify-a-release) first if you like. The first start
builds the small test images and takes a few minutes.

Expect the 403 and 429 above and, at the end, `Every step gave the expected answer.` To see
the decisions yourself, wait a few seconds for usage reports, then run:

```sh
docker compose exec -T postgres psql -U companion -d companion -At -c "
  SELECT a.point, a.model, a.status, a.reason, c.cost_nanos
  FROM audit_log a LEFT JOIN charges c USING (request_id)
  WHERE a.point = 'server' OR NOT a.allowed ORDER BY a.id"
```

To sign in to the dashboard, add `127.0.0.1 keycloak` to your hosts file and open
<http://127.0.0.1:9200/dashboard> (see [ports and access](docs/operating.md#ports-and-access)).

Stop the demo and delete its data with `docker compose down -v`. To build the images from
source instead, leave out the two `export` lines and run `docker compose up --wait`.

## How it works

![A caller signs in with Keycloak and calls agentgateway. Before forwarding to a model, KServe or MCP server, the gateway asks the companion service to check Cedar policy and, for model requests, PostgreSQL budgets.](docs/architecture.png)

1. agentgateway, unmodified, verifies the caller's access token or API key.
2. The companion service asks the Cedar policy service whether the caller may use the model
   or tool, checks budgets for model requests, and records the decision before answering.
3. If allowed, the gateway forwards the request, with a token for that server where token
   exchange is set up.
4. Cost reports reach the companion through the OpenTelemetry Collector and are charged to
   every budget that applies.

More in the [design](docs/design.md#how-a-request-flows) and the [editable diagram](docs/architecture.svg).

<img src="docs/images/admin-audit.png" width="760" alt="The admin web page's audit log for the team support, with the request id and policy version columns hidden: a gateway check refused Dave's KServe request with status 403 because the policy does not allow it.">

## Tools for agents

Put the gateway in front of your MCP servers, and point the agents and clients you already use at
its one address.

- **Use any tool you are permitted to.** Nobody transcribes tools or their arguments, and
  open-ended, nested and mixed arguments work.
- **Keep your client and your servers.** Clients and servers on MCP 2026-07-28 and on the versions
  from 2025 share the address. People sign in with your identity provider, and programs can use an
  API key.
- **See only your own tools.** A list holds what the caller may use. Every call that reaches a
  server, and every call that a policy refuses, is recorded with the person or key that made it,
  without arguments or results.
- **Learn why a call was refused.** The agent is told
  [the reason and what to do next](crates/companion/README.md#why-an-mcp-request-was-refused), and
  gets a request ID by which an administrator finds the refusal in the audit log. If the log cannot
  be written, there is no ID. If the companion service does not answer, the agent gets only a
  general error.
- **Keep working when a server fails.** It is left out, the others stay, and it is back when it
  recovers. An error names the server.
- **Add a server** with one gateway entry and one policy. When a server's release changes a tool,
  the tool stays usable and an administrator can see what changed. Approval first is a setting.

**Try it:** the [MCP demo](examples/mcp/README.md) starts a gateway with three public MCP servers,
and shows how to connect the official Python library, Claude Code and Codex. It needs no account.

**Known limits:**

- Tools only. Prompts and resources are not served.
- No sessions. A server that must remember something between two calls does not work, and neither
  does the retired HTTP+SSE transport.
- Servers that have no MCP version in common, such as one that supports only 2026-07-28 and one that
  supports only older versions,
  [cannot all be fully served on one address](examples/agentgateway/README.md#which-clients-and-servers-work).
  Give one of them a path of its own.
- A server that starts its answer to a tool list and then goes silent
  [makes that list fail for everyone](examples/agentgateway/README.md#a-server-that-goes-silent)
  until it recovers. So does a server that lists a tool whose definition breaks the protocol, for
  example one without an `inputSchema`
  ([known problem](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/232)). If you
  give such a server
  [routes of its own](examples/agentgateway/README.md#routes-of-its-own-for-a-server-that-causes-trouble),
  only its own tools are missing.
- While a server answers 404, as a proxy does for a stopped app, clients that speak only MCP
  2026-07-28 [cannot connect](examples/agentgateway/README.md#a-server-that-answers-404). Where
  every server supports that version, a setting prevents this.
- A client that connects while a server is down may agree on a newer version than that server knows.
  It then sees the recovered server's tools [only after it reconnects](examples/agentgateway/README.md#when-a-server-fails).
- When a server cannot be reached, a call to it by a client on a version from 2025
  [is not in the audit log](examples/agentgateway/README.md#which-clients-and-servers-work). No tool
  ran, and the caller gets an error. agentgateway's own log has the attempt.
- An error does not name the server when the server breaks off an answer that it sends as a stream.
- Callers are not told when a failed server is missing from their list. Administrators see it in
  [metrics and alerts](docs/operating.md#mcp-servers-that-fail).
- Cancelling a call does not stop the tool, because notifications are not passed on.
- One call, one result or one server's list can be up to 16 MiB. The lists of all servers together
  can be up to 17 MiB and have 10,000 tools. You can
  [change these limits](crates/companion/README.md#limits-for-mcp).
- Sign-in with Microsoft Entra ID is configured as its documentation describes, but was not tested
  with a real tenant.

## Operating it

| Topic | Where to look |
|---|---|
| Ports, data, secrets, applying changes | [Operating the stack](docs/operating.md) |
| Budgets and prices | [Budgets](crates/companion/README.md#budgets), [prices](crates/companion/README.md#prices), [usage without a price](crates/companion/README.md#usage-without-a-price) |
| Metrics and spending alerts | [Metrics](crates/companion/README.md#metrics) |
| Upgrading agentgateway | [Upgrade checks](docs/upgrading-agentgateway.md) |
| Releases and image verification | [RELEASING.md](RELEASING.md) |

## Documentation by task

- **Connect clients:** [curl and Python](examples/clients/README.md), [sign-in and token exchange](examples/keycloak/README.md).
- **Control access:** [Cedar policies](examples/cedar/README.md), [gateway configuration](examples/agentgateway/README.md), [model groups](crates/companion/README.md#model-groups).
- **Govern MCP tools:** [demo with three public servers](examples/mcp/README.md), [MCP listener](examples/agentgateway/README.md#mcp-listener), [tool review](crates/companion/README.md#review-mcp-tool-definitions).
- **Manage spending:** [budgets](crates/companion/README.md#budgets), [prices](crates/companion/README.md#prices), [admin API](crates/companion/README.md#the-admin-interface).
- **Deploy and verify:** [Compose services](compose.yaml), [design and limits](docs/design.md), [release verification](RELEASING.md).

## Help and contributing

Ask questions or report bugs in [GitHub Issues](https://github.com/chrisbennight/agentgateway-plus-plugins/issues).
Report security problems privately using [SECURITY.md](SECURITY.md).
See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup, tests and pull requests.

## License

[Apache License 2.0](LICENSE).
