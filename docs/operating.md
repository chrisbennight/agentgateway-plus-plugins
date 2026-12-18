# Operating the stack

How to run the Docker Compose stack day to day: ports, data, secrets, and applying changes. The
[README](../README.md#quick-start) covers starting it.

## Ports and access

Only three ports are published, all on `127.0.0.1`. Use 3000 for model requests, 8080 for
Keycloak and [9200 for administration](http://127.0.0.1:9200/). To use other ports, set
`AGW_PLUS_GATEWAY_PORT`, `AGW_PLUS_KEYCLOAK_PORT` and `AGW_PLUS_ADMIN_PORT` in `.env`, and export
the same variables before running the client examples, which read them from the environment.

Use a [separate admin token](../examples/keycloak/README.md#separate-api-audiences) for Erin (edit)
or Frank (view). For deployed clients, use
[authorization code with PKCE for people and client credentials for programs](../examples/clients/README.md#registered-mcp-clients).
The local scripts use the password grant only as a demo shortcut.

## Data and secrets

PostgreSQL keeps budgets, audit records and charges in the `postgres-data` volume. The collector
uses `collector-queue` for pending reports. `docker compose down -v` deletes both. Keycloak keeps
no volume: recreating its container, for example after changing its port, resets the demo realm
and loses any edits made in its console.

Keep real credentials out of the checkout. Replace demo credentials and configure encrypted
connections before using real accounts.

If you have a Compose `.env` file from an earlier checkout, rename
`KEYCLOAK_GATEWAY_CLIENT_SECRET` to `TOKEN_EXCHANGE_CLIENT_SECRET` and keep its existing value.
Before restarting the stack, update any custom mounts and gateway file references from
`keycloak-client-secret` to `token-exchange-client-secret`.

## Monitoring spending

Use the companion's internal [`/metrics` endpoint](../crates/companion/README.md#metrics) to
monitor spending. The [reconciliation alert](../crates/companion/README.md#prices) compares the
ledger with agentgateway's reported costs. It cannot detect missing KServe charges because the
companion prices those requests locally.

## Applying gateway changes

The [configuration checker](../crates/gateway-config-check/src/lib.rs) checks access settings and
the [price list](../examples/companion/prices.toml). The gateway loads only the copy it approves.
When you change providers, update the
[trusted token endpoints](../examples/agentgateway/README.md#token-exchange-destinations) in the
Compose checker command before restarting. To apply a gateway edit, run both commands together so
a failed check prevents the restart.

```sh
docker compose run --rm gateway-config-check &&
  docker compose restart agentgateway
```

A failed check removes the approved copy. A running gateway keeps its previous configuration, but
cannot restart until a check succeeds. Restarting alone skips validation and loads the last
approved copy if present.

## Changing access rules

To change model access, edit the [Cedar policies or schema](../examples/cedar/README.md) and run
`docker compose kill --signal SIGHUP cedar-pdp`. If validation fails, the service keeps the
previous policies.

## Upgrades and the open-source boundary

Follow the [upgrade checks](upgrading-agentgateway.md) before changing the pinned agentgateway
image. This project supplies its own budgets and admin interface.
[Solo Enterprise](https://docs.solo.io/agentgateway/kubernetes/latest/documentation/about/overview/)
separately offers Kubernetes user and group budgets and a cost management interface.
