<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/artwork/header-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/artwork/header.png">
    <img src="docs/artwork/header.png" width="960" alt="agentgateway-plus-plugins: sign-in, access policies, and spending budgets for agentgateway">
  </picture>
</h1>

Teams running shared models can use [agentgateway](https://github.com/agentgateway/agentgateway)
with these two Rust services to control who can call each model and how much each user, team
and organization can spend.

[![CI](https://github.com/chrisbennight/agentgateway-plus-plugins/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/chrisbennight/agentgateway-plus-plugins/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/chrisbennight/agentgateway-plus-plugins?include_prereleases)](https://github.com/chrisbennight/agentgateway-plus-plugins/releases)
[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-2B5089)](LICENSE)

## A request, a policy refusal and a budget refusal

Alice can run the fraud model because she is a researcher. Dave cannot. When an administrator
sets Alice's hourly budget to zero, even her usual chat request stops. Here is the output from
the [Python example](examples/clients/python-examples.py), steps 4–6 on a fresh demo stack.

```text
4. alice runs the KServe model fraud-detector
  HTTP 200
  fraud-score between 0 and 1: true
  fraud-score: 0.747
5. dave (team support, not a researcher) is refused the KServe model
  HTTP 403
  error: forbidden
  message: You may not use this model.
6. erin gives alice a budget of $0 an hour; alice's next chat is refused
  HTTP 201
  limit: 0.00
  HTTP 429
  error: budget_exceeded
  budget: user hour $0.00
  message naming the budget: true
  message: The user budget of $0.00 per hour is used up. It resets at 2026-12-16T11:00:00Z.
```

The same three requests appear in the audit log. Only the first has a charge, in billionths
of a dollar. The reset time and budget number vary between runs.

```text
server|fraud-detector|200|allowed|1000
gateway|fraud-detector|403|the policy does not allow the request|
server|general-chat|429|budget 2 is used up|
```

## Status

This project is in early development and has yet to publish its first release.
The [core gateway](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/1) runs
on Docker Compose with Linux containers. CI tests on Ubuntu 24.04 with
[agentgateway v1.8.1](deploy/agentgateway.image). The [release workflow](RELEASING.md)
targets Linux on x86-64. You can build from source with the quick start below.

- Supported requests include chat, messages, embeddings, Responses, image generation and editing,
  speech, transcription and KServe v2 inference. The demo uses local test models.
  [MCP tool access](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/92)
  remains disabled. Kubernetes and Helm deployments are outside this project.
- Budgets are approximate. Requests in progress or awaiting cost reports can take spending over
  the limit. Policy checks and audit writes add [latency](crates/companion/README.md#speed).
  If the companion service or PostgreSQL is unavailable, model calls stop.
- The gateway runs from a signed upstream image. Upstream releases can break configuration.
  The project depends on Solo.io's continued work on agentgateway. The pinned upstream release
  lacks a published [software bill of materials](https://github.com/agentgateway/agentgateway/issues/4287),
  the list of components inside the image.

## Run the stack

For deployed clients, use [authorization code with PKCE for people and client credentials for programs](examples/clients/README.md#registered-mcp-clients). The local scripts use the password grant only as a demo shortcut.

If you already have a Compose `.env` file, rename `KEYCLOAK_GATEWAY_CLIENT_SECRET` to `TOKEN_EXCHANGE_CLIENT_SECRET` and keep its existing value. Before restarting the stack, update any custom mounts and gateway file references from `keycloak-client-secret` to `token-exchange-client-secret`.

Use a fresh checkout, Git, Docker with Compose and Python 3.9 or later. Leave ports 3000,
8080 and 9200 free on the loopback interface. The first build needs internet access and
can take several minutes. No model account or GPU is needed.

**Local demo only.** This stack uses public demo passwords and plain HTTP. Use a separate
Docker environment if you already have a Compose project named `agw-plus`. The example
changes Alice's budget and removes any zero-dollar hourly budget she has.

```sh
git clone https://github.com/chrisbennight/agentgateway-plus-plugins.git
cd agentgateway-plus-plugins
cp .env.example .env
docker compose up --wait
python3 examples/clients/python-examples.py
```

Expect the 403 and 429 above. The script removes the temporary budget, verifies that chat
works again and prints `Every step gave the expected answer.` To check the decisions yourself,
wait a few seconds for cost reports, then run this in the same directory. The columns show
where the check ran, the model, HTTP status, reason and charge.

```sh
docker compose exec -T postgres psql -U companion -d companion -At -c "
  SELECT point, model, status, reason, cost_nanos
  FROM audit_log LEFT JOIN charges USING (request_id)
  WHERE point = 'server' OR NOT allowed ORDER BY id"
```

Stop the demo and delete its containers, networks and data volumes with the command below.
Docker keeps the images. Recreating Keycloak resets its demo realm, including console edits.

```sh
docker compose down -v
```

## How it works

![A caller signs in with Keycloak and calls agentgateway. Before forwarding to a model server, the gateway asks the companion service to check Cedar policy and PostgreSQL budgets.](docs/architecture.png)

[Editable diagram](docs/architecture.svg) · [Request flow](docs/design.md#how-a-request-flows)

1. The caller sends an OAuth access token in `Authorization: Bearer` or a gateway API key in
   `x-api-key`. The unmodified gateway verifies it.
2. The companion asks Cedar whether the caller may use the model before routing and again
   before each server attempt, including retries on a fallback server. It checks budgets at
   the server and records each decision before answering.
3. For server groups with token exchange enabled, the gateway gets a token for that server
   identifying the caller. Other groups use their configured credentials.
4. The OpenTelemetry Collector forwards cost reports to the companion. It records charges in
   PostgreSQL against the applicable user, team and organization budgets.

## Operating it

Only three ports are published, all on `127.0.0.1`. Use 3000 for model requests, 8080 for
Keycloak and [9200 for administration](http://127.0.0.1:9200/). Use a
[separate admin token](examples/keycloak/README.md#separate-api-audiences) for Erin (edit)
or Frank (view). Keep real credentials out of the checkout. Replace demo credentials and
configure encrypted connections before using real accounts.

PostgreSQL keeps budgets, audit records and charges in the `postgres-data` volume. The collector
uses `collector-queue` for pending reports. Use the companion's internal
[`/metrics` endpoint](crates/companion/README.md#metrics) to monitor spending. The
[reconciliation alert](crates/companion/README.md#prices) compares the ledger with
agentgateway's reported costs. It cannot detect missing KServe charges because the
companion prices those requests locally.

The [configuration checker](crates/gateway-config-check/src/lib.rs) checks access settings and
the [price list](examples/companion/prices.toml). The gateway loads only the copy it approves.
When you change providers, update the [trusted token endpoints](examples/agentgateway/README.md#token-exchange-destinations) in the Compose checker command before restarting.
To apply a gateway edit, run both commands together so a failed check prevents the restart.

```sh
docker compose run --rm gateway-config-check &&
  docker compose restart agentgateway
```

A failed check removes the approved copy. A running gateway keeps its previous configuration,
but cannot restart until a check succeeds. Restarting alone skips validation and loads the last
approved copy if present.

To change model access, edit the [Cedar policies or schema](examples/cedar/README.md) and run
`docker compose kill --signal SIGHUP cedar-pdp`. If validation fails,
the service keeps the previous policies.

Follow the [upgrade checks](docs/upgrading-agentgateway.md) before changing the pinned image.
This project supplies its own budgets and admin interface. [Solo Enterprise](https://docs.solo.io/agentgateway/kubernetes/latest/documentation/about/overview/)
separately offers Kubernetes user and group budgets and a cost management interface.

## Documentation by task

- **Connect clients** — [curl and Python](examples/clients/README.md), [sign-in and token exchange](examples/keycloak/README.md).
- **Control access** — [Cedar policies](examples/cedar/README.md), [gateway configuration](examples/agentgateway/README.md).
- **Manage spending** — [budgets](crates/companion/README.md#budgets), [prices](crates/companion/README.md#prices), [admin API](crates/companion/README.md#the-admin-interface).
- **Deploy and verify** — [Compose services](compose.yaml), [design and limits](docs/design.md), [release verification](RELEASING.md).

## Help and contributing

Ask questions or report bugs in [GitHub Issues](https://github.com/chrisbennight/agentgateway-plus-plugins/issues).
Report security problems privately using [SECURITY.md](SECURITY.md).
See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup, tests and pull requests.

## License

[Apache License 2.0](LICENSE).
