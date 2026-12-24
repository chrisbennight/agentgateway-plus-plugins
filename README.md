<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/artwork/header-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/artwork/header.png">
    <img src="docs/artwork/header.png" width="960" alt="agentgateway-plus-plugins: sign-in, access policies, and spending budgets for agentgateway">
  </picture>
</h1>

Put one checkpoint in front of the language models, KServe models and MCP tools that your team
shares. MCP (Model Context Protocol) is the usual way to give AI agents tools. This project runs
open-source [agentgateway](https://github.com/agentgateway/agentgateway), unmodified, and adds two
services beside it. They decide who may use what, record every decision, and stop spending at a
budget.

[![CI](https://github.com/chrisbennight/agentgateway-plus-plugins/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/chrisbennight/agentgateway-plus-plugins/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/chrisbennight/agentgateway-plus-plugins)](https://github.com/chrisbennight/agentgateway-plus-plugins/releases/latest)
[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-2B5089)](LICENSE)

[What it does](#what-it-does) · [Ways to sign in](#ways-to-sign-in) · [Quick start](#quick-start) · [How it works](#how-it-works) · [Known limits](#known-limits) · [Why this project](#why-this-project) · [Documentation](#documentation)

<img src="docs/images/checkpoint.png" width="640" alt="People, programs and AI agents send requests through one checkpoint that checks sign-in and policy, checks budgets for model requests, and records an audit entry, before reaching language models, KServe models and MCP tools.">

## What it does

**For models and tools**

- **Sign-in.** Callers use an access token from your identity provider (OAuth 2.0 or OpenID
  Connect) or an API key that an administrator creates. A key may use models unless that is
  turned off, and tools only once that is turned on.
- **Access rules.** Policies in [Cedar](examples/cedar/README.md), an open-source policy language,
  say which users, teams and organizations may use which models and tools. What no policy permits is
  refused.
- **An audit log you can query.** The decision is in PostgreSQL before the caller gets an answer, and
  a record can never be changed, nor deleted in its first six months. Prompts, tool arguments and
  results are not recorded. Sign-ins that agentgateway refuses itself, such as expired tokens, are in
  its own log.
- **A token for each server.** Where you configure it, agentgateway exchanges the caller's token for
  one that names the caller and works only at that server. The caller's own token is never passed on.
- **A web page and an API for administrators.** Manage budgets, prices, models, tool reviews and
  access, search the audit log, and block callers. Every change is recorded with who made it. AI agents
  can [administer the gateway](crates/companion/README.md#agents-and-the-mcp-interface) too, with
  the permissions you grant them.

**For models**

- **The usual APIs.** Chat completions, Responses, Anthropic messages, embeddings, images, speech and
  transcription, [live voice](crates/companion/README.md#live-voice) as an option, and inference on
  KServe model servers (`POST /v2/models/{name}/infer`).
- **Dollar budgets** for each user, team and organization, several periods at once, such as $5 an
  hour and $100 a week. A used-up budget refuses the next request with 429. Requests are charged
  from their usage counts at the prices in your own catalog. Usage without a price is served and
  recorded, not refused.
- **Failover** to another server, with a new check before each attempt.

**For MCP tools**

- **One address for all your servers.** Point the agents and clients you already use at it. Clients
  and servers on MCP 2026-07-28 and on the versions from 2025 share it.
- **Add a server** with one gateway entry and one policy. You do not list its tools or their
  arguments.
- **See only your own tools.** A list holds what the caller may use.
- **Learn why a call was refused.** The agent is told
  [the reason and what to do next](crates/companion/README.md#why-an-mcp-request-was-refused), and
  usually gets a request ID by which an administrator finds the refusal. Only when the companion
  service does not answer at all is the error a general one.
- **Keep working when a server fails.** It is left out, the others stay, and it is back when it
  recovers.
- **See what changed.** New and changed tools are recorded for review and stay usable. You can
  [require approval first](crates/companion/README.md#review-mcp-tool-definitions), for all servers or
  for one.

## Ways to sign in

**With your identity provider (OAuth 2.0 or OpenID Connect): the main setup for production.** People
sign in with their own accounts, the provider says which roles and teams they have, and an MCP server
can get a token for each caller. API keys work beside it, for programs. The example stack runs this
with Keycloak.

**With API keys only: fully supported for small deployments.** You need no identity provider:
people and programs both sign in with keys. Budgets, access rules, the audit log and the dashboard
work as they do with OAuth, and you can add an identity provider later without losing anything. The
[small deployment](deploy/small/README.md) is a guide for one computer. Without an identity
provider you do not get:

- **Accounts for people.** There are no passwords, no second factor and no single sign-on. A person
  pastes a key, and whoever else has that key can do the same.
- **Access that follows the person.** An administrator revokes the keys of someone who leaves; only
  a key given an expiry stops by itself. Teams and roles are also set on each key.
- **One identity per person.** Each key has its own budget and spending, so two keys of one person
  are counted apart. A team budget covers both only if both are in the team.
- **A token for each server.** A server that needs the caller's own token cannot be used with a key.
  A server that takes a stored key cannot tell callers apart.
- **OAuth sign-in for MCP clients.** A client must be able to send the key in a header.

## Quick start

The demo below shows the full stack, with sign-in at an identity provider. For a deployment of your
own on one computer with API keys only, follow the [small deployment](deploy/small/README.md).

You need Git, Docker with Compose and internet access. Ports 3000, 8080 and 9200 on `127.0.0.1` must
be free, and 3100 for the tools. No model account or GPU is needed.

**Local demo only.** It uses published passwords and plain HTTP, and the Compose project name
`agw-plus`. Use a separate Docker environment if you already have a project with that name.

### 1. Get the release

```sh
git clone --branch v2.0.0 --depth 1 https://github.com/chrisbennight/agentgateway-plus-plugins.git
cd agentgateway-plus-plugins
cp .env.example .env
export AGW_PLUS_COMPANION_IMAGE=ghcr.io/chrisbennight/agentgateway-plus-plugins/companion@sha256:adda236948141cc045f99c164c790ca4343e59c8ed8c0121e00ca5198c6288f6
export AGW_PLUS_CEDAR_PDP_IMAGE=ghcr.io/chrisbennight/agentgateway-plus-plugins/cedar-pdp@sha256:b1032033c24c04d6e3e3bc1b7980e3d2b521be6d5086338958c5f123a3159f19
```

The image digests come from the [v2.0.0 release](https://github.com/chrisbennight/agentgateway-plus-plugins/releases/tag/v2.0.0);
[verify their signatures](RELEASING.md#verify-a-release) first if you like. To build the two services
from source instead, leave out the two `export` lines here, and
`--file compose.yaml --file deploy/compose/published-images.yaml` below.

### 2. Try models

This needs Python 3.9 or later. The first start builds small test servers and takes a few minutes.
Each run of the example removes any zero-dollar hourly budget Alice has, including one you set
yourself.

```sh
docker compose --file compose.yaml --file deploy/compose/published-images.yaml up --wait
python3 examples/clients/python-examples.py
```

The [example](examples/clients/README.md) approves the demo's models and sends requests as three
people. Alice can run the fraud model because she is a researcher. Dave cannot. When an administrator
sets Alice's hourly budget to zero, even her usual chat request stops. Part of the output:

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

At the end it says `Every step gave the expected answer.` To see the decisions in the audit log:

```sh
docker compose exec -T postgres psql -U companion -d companion -At -c "
  SELECT point, model, status, reason FROM audit_log
  WHERE point = 'server' OR NOT allowed ORDER BY id"
```

```text
server|fraud-detector|200|allowed
gateway|fraud-detector|403|the policy does not allow the request
server|general-chat|429|budget 2 is used up
```

These are three of the lines you get.

### 3. Try MCP tools

This starts a second gateway with three public MCP servers: notes, a MongoDB database with invented
orders, and the Terraform registry.

```sh
docker compose --file compose.yaml --file deploy/compose/published-images.yaml --profile mcp up --wait
```

With Python 3.10 or later, this program lists the tools and calls one or more on each server. It
opens Keycloak in your browser: sign in as `dave` with the password `dave-demo-password`.

```sh
python3 -m venv .venv
.venv/bin/pip install mcp==2.4.0
.venv/bin/python examples/mcp/connect.py
```

The [MCP demo guide](examples/mcp/README.md) shows how to connect Claude Code, Codex and other
clients to `http://127.0.0.1:3100/mcp`, use an API key and add a server of your own, and what a
refused agent reads.

### Look around and stop

To open the administrators' page, add `127.0.0.1 keycloak` to your hosts file and go to
<http://127.0.0.1:9200/dashboard> (see [ports and access](docs/operating.md#ports-and-access)).

To stop everything and delete its data, run `docker compose --profile mcp down --volumes`.

## How it works

![A caller signs in with an identity provider and calls agentgateway. Before forwarding to a model, KServe or MCP server, the gateway asks the companion service, which asks the Cedar policy service and reads and writes budgets, audit records and charges in PostgreSQL.](docs/architecture.png)

1. agentgateway verifies the caller's access token. An API key goes to the companion service,
   which looks it up.
2. The companion service asks the Cedar policy service whether the caller may use the model or tool,
   checks budgets for model requests, and records the decision before it answers.
3. If the request is allowed, agentgateway sends it to the server.
4. For model requests, agentgateway then reports the usage, and the companion charges it to every
   budget that applies.

Models and tools have a gateway each, with the same companion service. More in the
[design](docs/design.md#how-a-request-flows).

## Known limits

**For models and tools**

- **It refuses when unsure.** While the companion service, the policy service or PostgreSQL does not
  answer, every model request, tool list and tool call is refused. The example runs two copies of the
  first two.
- **A refusal can be missing from the audit log** when a check took too long, for example because the
  database hung ([known problem](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/221)).
  agentgateway's own log has it.
- **Docker Compose only.** The images run on Linux, on x86-64 and ARM64. There is no Kubernetes or
  Helm setup.

**Models**

- Budgets are approximate. Requests that are still running, or whose usage is not reported yet, can
  take spending over a limit.
- Checks add [some latency](crates/companion/README.md#speed).

**MCP tools**

- Tools only. Prompts and resources are not served. Budgets do not apply to tool calls.
- No sessions. A server that must remember something between two calls does not work, and neither
  does the retired HTTP+SSE transport.
- Cancelling a call does not stop the tool.
- Clients of MCP 2026-07-28 do not see the tools of a server that supports only older versions, and
  are not told. [Upgrade that server](examples/agentgateway/README.md#which-clients-and-servers-work).
- Two kinds of failure make the tool list fail for everyone: a server that
  [starts its answer and then goes silent](examples/agentgateway/README.md#a-server-that-goes-silent),
  and one that lists a tool whose definition breaks the protocol
  ([known problem](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/232)). Give such a
  server [routes of its own](examples/agentgateway/README.md#routes-of-its-own-for-a-server-that-causes-trouble),
  and only its own tools are missing.
- Callers are not told that a failed server is missing from their list. Administrators see it in
  [metrics and alerts](docs/operating.md#mcp-servers-that-fail). In
  [some cases](examples/agentgateway/README.md#when-a-server-fails) a client must reconnect to see the
  server again, or an error does not name it.
- A call by a client on a version from 2025 to a server that cannot be reached
  [is not in the audit log](examples/agentgateway/README.md#which-clients-and-servers-work). No tool ran.
- One call, one result or one server's list can be up to 16 MiB. All lists together can be up to 17 MiB
  and 10,000 tools. You can [change these limits](crates/companion/README.md#limits-for-mcp).
- Not tested: sign-in with a real Microsoft Entra ID tenant, and a model that chooses and calls a tool
  of the demo by itself. [What was tried](examples/mcp/README.md#what-was-tried) lists the clients.

## Status

- **v2.0.0**, released December 2026. The two service images are signed, with build provenance and a
  software bill of materials, and tested against [agentgateway v1.8.1](deploy/agentgateway.image).
- **New, with one maintainer.** agentgateway ships a minor release every few weeks, sometimes with
  breaking changes. Follow the [upgrade checks](docs/upgrading-agentgateway.md) before you change its
  version.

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
per-key budgets and rules are enough, run agentgateway alone.

## Documentation

| Task | Where to look |
|---|---|
| Run it without an identity provider | [A small deployment](deploy/small/README.md), from checkout to a working key |
| Connect clients | [curl, Python and MCP clients](examples/clients/README.md), [sign-in and token exchange with Keycloak](examples/keycloak/README.md) |
| Write access rules | [Examples](examples/cedar/README.md), [how the policy service decides](crates/cedar-pdp/README.md) |
| Serve models | [Gateway configuration](examples/agentgateway/README.md), [model groups](crates/companion/README.md#model-groups) |
| Serve MCP tools | [Demo](examples/mcp/README.md), [your own deployment](examples/agentgateway/README.md#mcp-listener), [tool review](crates/companion/README.md#review-mcp-tool-definitions) |
| Manage spending | [Budgets](crates/companion/README.md#budgets), [prices](crates/companion/README.md#prices), [admin interface](crates/companion/README.md#the-admin-interface) |
| Operate it | [Ports, data, monitoring and changes](docs/operating.md), [all companion settings](crates/companion/README.md#settings), [metrics](crates/companion/README.md#metrics) |
| Upgrade and verify | [agentgateway upgrades](docs/upgrading-agentgateway.md), [releases and image signatures](RELEASING.md) |
| Understand the design | [Design](docs/design.md) |

## Help and contributing

Ask questions or report bugs in [GitHub Issues](https://github.com/chrisbennight/agentgateway-plus-plugins/issues).
Report security problems privately using [SECURITY.md](SECURITY.md).
See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup, tests and pull requests.

## License

[Apache License 2.0](LICENSE).
