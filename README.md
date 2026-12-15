<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/artwork/header-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/artwork/header.png">
    <img src="docs/artwork/header.png" width="960" alt="agentgateway-plus-plugins: sign-in, access policies, and spending budgets for agentgateway">
  </picture>
</h1>

A ready-to-run LLM gateway built on open-source
[agentgateway](https://github.com/agentgateway/agentgateway), with two small Rust services that add
features not included in the open-source build.

- **OAuth sign-in.** Callers authenticate with an OAuth 2.0 / OpenID Connect access token from their
  identity provider (`Authorization: Bearer`), or with a gateway API key (`x-api-key`).
  agentgateway validates the tokens and keys itself; this project configures and tests those
  checks.
- **Token exchange.** Model servers in groups with token exchange enabled get a token issued only
  for that server that identifies the caller, rather than a shared key. Other groups keep their own
  credentials. agentgateway's built-in OAuth token exchange handles this.
- **Cedar model access.** Policy owners write [Cedar](https://www.cedarpolicy.com/) policies to
  control which users, teams, and organizations can use which models. The gateway checks policy
  before every model call and again for each server it tries. It denies the request if the answer is
  no, or if the policy service is slow or unreachable. Every decision is recorded in an audit log.
- **Dollar budgets per user, team, and organization.** Each budget has its own period, such as
  hourly or weekly, and several can apply at once: every request counts toward all of them, and
  each resets on its own schedule. A request is refused when any budget that applies is used up.
  Budgets are approximate: a caller can go over by the cost of their requests not yet charged,
  meaning requests still running or finished requests whose cost report has not arrived. Our own
  price list overrides agentgateway's prices by model name. Metrics report token and dollar usage
  by user, team, organization, and model.
- **Admin interface.** Admins manage budgets, users, teams, and organizations through an API and a
  web interface, and every change is recorded in the audit log.
- **KServe v2 inference.** Clients call `POST /v2/models/{name}/infer` (the KServe Open Inference
  Protocol) through the same gateway, using the same sign-in, Cedar checks, budgets, failover,
  logging, and per-request pricing.

agentgateway runs unmodified from its signed release image. It talks to the companion service over
Envoy's standard external authorization protocol, so no fork of agentgateway is required.

## Status

Early development: the first working slice runs with Docker Compose (see below). The plan is tracked in
[issue #1](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/1), and
[docs/design.md](docs/design.md) covers the design, what agentgateway already provides, what this
project builds, and the agentgateway behaviours the design relies on.
[docs/upgrading-agentgateway.md](docs/upgrading-agentgateway.md) is the procedure for upgrading
agentgateway, and the upstream changes to watch.

## Run the stack

**Not for production.** [`compose.yaml`](compose.yaml) runs the first working slice on one machine
with Docker Compose: agentgateway, the companion service, the Cedar policy service, Postgres, an
OpenTelemetry Collector, the example Keycloak, mock chat and embedding model servers (a primary
and a fallback), and two KServe model servers (a primary and a fallback). It uses published demo
passwords and plain HTTP.

```sh
cp .env.example .env            # placeholder passwords that work for a local demo
docker compose up --wait        # builds the images on the first run; takes a few minutes
```

Only the gateway (`127.0.0.1:3000`), Keycloak (`127.0.0.1:8080`), and the companion service's
admin interface (`127.0.0.1:9200`) are published. Sign in as a demo user (see
[`examples/keycloak`](examples/keycloak/README.md)) and send a request:

```sh
token="$(curl -s http://127.0.0.1:8080/realms/agw-plus/protocol/openid-connect/token \
  -d grant_type=password -d client_id=agw-plus-demo-cli \
  -d username=alice -d password=alice-demo-password | jq -r .access_token)"
curl -s http://127.0.0.1:3000/v1/chat/completions -H "authorization: Bearer $token" \
  -H 'content-type: application/json' \
  -d '{"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}'
```

[`examples/clients`](examples/clients/README.md) has curl and Python scripts that sign in and
call a chat model, an embedding model, and the KServe model, and show a refused request and an
over-budget request.

To manage budgets and block users or teams, open the admin interface at
`http://127.0.0.1:9200/` and paste an access token of erin (who may make changes) or frank (who
may only read). The same token works with the JSON API the page uses, described in
[the companion service's README](crates/companion/README.md#the-admin-interface):

```sh
admin_token="$(curl -s http://127.0.0.1:8080/realms/agw-plus/protocol/openid-connect/token \
  -d grant_type=password -d client_id=agw-plus-admin-cli \
  -d username=erin -d password=erin-demo-password | jq -r .access_token)"
curl -s http://127.0.0.1:9200/api/v1/budgets -H "authorization: Bearer $admin_token"
```

Before agentgateway starts, a configuration check
([`crates/gateway-config-check`](crates/gateway-config-check/src/lib.rs)) refuses a configuration
that would weaken the checks, or whose prices differ from our price list
([`examples/companion/prices.toml`](examples/companion/prices.toml)), naming the setting, and
agentgateway then does not start. agentgateway runs only a configuration the check approved: the
check writes an exact copy of the file it passed into a volume, and agentgateway loads that copy,
never the file on the host. So editing the file while the stack runs changes nothing until the
check runs again, at the next `docker compose up`; to put an edit in use, run
`docker compose run --rm gateway-config-check && docker compose restart agentgateway`, or stop
the stack and start it again. If the check refuses the edit, it also removes the previous copy, and
agentgateway is not started, nor can it be restarted, until a file passes. A running agentgateway
keeps the configuration it last loaded. `docker compose restart agentgateway` alone does not run
the check: it loads the last copy the check approved. Cedar policies, by contrast, change
who may use which model without touching agentgateway: edit the policy files or
the schema in [`examples/cedar`](examples/cedar/README.md) (the stack mounts the whole
directory, so a file an editor replaces is seen too) and run
`docker compose kill --signal SIGHUP cedar-pdp`; a policy set that fails its checks is refused
and the previous one kept. Stop the stack and remove all its containers, networks, and data
with `docker compose down -v`; the images it built or pulled stay for the next start, and
`docker compose down -v --rmi all` removes those too. Changes made in the Keycloak admin console are lost whenever the
Keycloak container is recreated (for example by `docker compose down` and `up`), because Keycloak
keeps its data inside the container and a new container imports the demo realm fresh.

## Planned order of work

1. Set up the repository and turn the agentgateway behaviours the design relies on into tests that
   run on every upgrade.
2. Build a prototype of the spend ledger and measure it under load. If it misses its speed or
   overspend targets, change the design before building the rest.
3. Build a first working slice: a signed-in caller, one chat model, one KServe model, one Cedar
   rule, one dollar budget, and an audit record, tested end to end.
4. Finish each area: OAuth sign-in, token exchange, Cedar model access, dollar budgets, the admin
   interface, and KServe.
5. Add release images, upgrade checks, examples, and documentation.

## Not in scope

MCP and agent-to-agent traffic (agentgateway supports them, but this deployment disables them; Code
Mode for MCP tools is in the backlog), Kubernetes and Helm for now (Docker Compose is the reference
deployment), conditions attached to an "allow" decision, model request types that agentgateway does
not route (such as batches and files), and policy engines other than Cedar.

## Contributing and security

See [CONTRIBUTING.md](CONTRIBUTING.md) to set up a development environment, run the checks, and
submit a change. Report security problems privately as described in [SECURITY.md](SECURITY.md).
[RELEASING.md](RELEASING.md) describes how releases publish the signed container images, and how
to verify them.

## License

Apache License 2.0. See [LICENSE](LICENSE).
