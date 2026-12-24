# Operating the stack

How to run the Docker Compose stack day to day: ports, data, secrets, and applying changes. The
[README](../README.md#quick-start) covers starting it. The deployment with one companion and no
identity provider has [a guide of its own](../deploy/small/README.md), which covers its ports,
HTTPS, backups and upgrades.

## Ports and access

The stack publishes three ports on `127.0.0.1`. Use 3000 for model requests, 8080 for
Keycloak and [9200 for administration](http://127.0.0.1:9200/dashboard). The admin listener
forwards requests to both companion instances. If one stops, sign-in and existing sessions
continue at the same address. To use other ports, set `AGW_PLUS_GATEWAY_PORT`,
`AGW_PLUS_KEYCLOAK_PORT` and `AGW_PLUS_ADMIN_PORT` in `.env`, and export them before
running the client examples. Signing in to the admin page through Keycloak works only while
Keycloak's port is 8080.

With `--profile mcp`, the stack also runs [three MCP servers for agents](../examples/mcp/README.md)
at `http://127.0.0.1:3100/mcp`. Set `AGW_PLUS_MCP_PORT` for another port. Its guide names the
settings to change with it.

Sign in to the admin interface in a browser at
[http://127.0.0.1:9200/dashboard](http://127.0.0.1:9200/dashboard): it sends you to Keycloak and
back, as Erin (edit) or Frank (view). The example Keycloak's address is `http://keycloak:8080`,
the name the containers use, so add `127.0.0.1 keycloak` to your machine's hosts file once for
your browser to reach it. If you change the admin port, update the public URL in the
companion settings and the dashboard client's redirect addresses in Keycloak. See
[Browser sign-in](../crates/companion/README.md#browser-sign-in) for the settings. Programs call
the admin API with a [separate admin token](../examples/keycloak/README.md#separate-api-audiences)
for Erin or Frank, or with an API key that has admin access. For deployed clients that sign in at
the identity provider, use
[authorization code with PKCE for people and client credentials for programs](../examples/clients/README.md#registered-mcp-clients).
The local scripts use the password grant only as a demo shortcut.

An [API key with a dashboard role](../crates/companion/README.md#signing-in-with-an-api-key) also
signs in, without Keycloak: open `http://127.0.0.1:9200/auth/sign-in` and paste it. This makes a
first admin key, also when Keycloak is down:

```sh
docker compose exec companion-1 /usr/local/bin/companion --create-admin-key
```

AI agents administer the gateway through the MCP interface at `http://127.0.0.1:9200/mcp`, signed
in with their own client credentials or an API key, with the permission sets an admin grants them.
The stack's Keycloak has a [demo agent](../examples/keycloak/README.md#demo-agent); to register
another and grant it permissions, see
[Agents and the MCP interface](../crates/companion/README.md#agents-and-the-mcp-interface).

## Data and secrets

PostgreSQL keeps budgets, audit records and charges in the `postgres-data` volume. The collector
uses `collector-queue` for pending reports. `docker compose down -v` deletes both; add
`--profile mcp` before `down` if the MCP servers run too. Keycloak keeps
no volume: recreating its container, for example after changing its port, resets the demo realm
and loses any edits made in its console.

Signed-in browser sessions are kept in PostgreSQL too, so they survive restarts of either
companion instance; `docker compose down -v` ends them.

Keep real credentials out of the checkout. Replace demo credentials and configure encrypted
connections before using real accounts.

If your `.env` file is from v0.2.1 or earlier, copy the `DASHBOARD_CLIENT_SECRET` line from
`.env.example`.

## Monitoring spending

Use the companion's internal [`/metrics` endpoint](../crates/companion/README.md#metrics) to
monitor spending. The companion charges every request from its usage counts at the prices in its
own [price catalog](../crates/companion/README.md#the-price-catalog), KServe inference calls
included, at their price per call. Watch `companion_unpriced_usage_total`: it counts usage that
had no route, price or rate, or whose counts contradict each other, which is served but not charged (see
[Usage without a price](../crates/companion/README.md#usage-without-a-price)). Its `reason` label
says which. Give the route a price to charge its later requests; a price does not help with
`inconsistent_counts`. To find usage reports that were lost or recorded twice, set
the companion's `[reconciliation]`, listing every agentgateway instance's metrics address: it
compares the usage counts the companion recorded with agentgateway's request and token counters
and raises `companion_reconciliation_alert` when they disagree (see
[Reconciliation](../crates/companion/README.md#reconciliation)). The admin API's
[system health](../crates/companion/README.md#system-health) view (`GET /api/v1/health`) shows
every companion instance, how late usage reports arrive, and each instance's reconciliation.

## MCP servers that fail

This applies if you serve tools with the [MCP example](../examples/agentgateway/README.md#when-a-server-fails), which describes what callers see, or with the [MCP demo](../examples/mcp/README.md).

A failed server is left out of tool lists, and people see only that its tools are gone. These show you which server it is and since when:

- **Since when:** `companion_mcp_server_last_listed_timestamp` is the last time that a list had the server's tools. It changes only when someone lists tools.
- **How often:** `companion_mcp_server_lists_total` with `outcome="missing"` counts the lists without the server.
- **Why:** agentgateway logs a warning for each list, such as `upstream 'docs' failed during fanout, skipping: http upstream error: http request failed with code: 401 Unauthorized`. The companion logs a warning when a server goes missing and a message when it is back.
- **Which server broke off a call:** a caller who sees "upstream stream failed" is not told the server. agentgateway's log line for that request names it as `mcp.target`, with the reason in `mcp.error.message`.

The first of these Prometheus rules alerts when a list in the last ten minutes lacked a server and none had its tools. The second alerts when whole lists fail, and the third when nobody got a list although the servers answered. The fourth alerts when the companion could not check tool calls or lists:

```yaml
groups:
- name: mcp-servers
  rules:
  - alert: McpServerMissing
    expr: |-
      time() - max by (server) (companion_mcp_server_last_missing_timestamp) < 600
      and on (server)
      time() - max by (server) (companion_mcp_server_last_listed_timestamp) > 600
    annotations:
      summary: "The tools of the MCP server {{ $labels.server }} are missing from tool lists"
  - alert: McpToolListsFail
    expr: |-
      sum by (route) (increase(agentgateway_mcp_requests_total{method="tools/list",outcome="gateway_error"}[10m])) > 0
      or
      sum by (route) (
        agentgateway_mcp_requests_total{method="tools/list",outcome="gateway_error"}
        unless
        agentgateway_mcp_requests_total{method="tools/list",outcome="gateway_error"} offset 10m
      ) > 0
    annotations:
      summary: "MCP tool lists fail on the route {{ $labels.route }}"
  - alert: McpToolListsUnreadable
    expr: |-
      sum by (route) (increase(agentgateway_mcp_requests_total{method="tools/list",outcome="protocol_error"}[10m])) > 0
      unless
      sum by (route) (increase(agentgateway_mcp_requests_total{method="tools/list",outcome="success"}[10m])) > 0
    annotations:
      summary: "Nobody got a tool list from the route {{ $labels.route }} in the last ten minutes"
  - alert: McpChecksFail
    expr: |-
      sum(increase(companion_checks_total{point="mcp",outcome="failed"}[10m])) > 0
      or
      sum(increase(agentgateway_requests_total{status="503",reason="ExtAuth",route=~"default/tool.*"}[10m])) > 0
      or
      sum(
        agentgateway_requests_total{status="503",reason="ExtAuth",route=~"default/tool.*"}
        unless
        agentgateway_requests_total{status="503",reason="ExtAuth",route=~"default/tool.*"} offset 10m
      ) > 0
    annotations:
      summary: "The companion could not check MCP requests, so it refused them"
```

Keep the two times in `McpServerMissing` equal, or it can alert for a server that is already back. The alert ends ten minutes after the last list that lacked the server, also when nobody lists tools any more. It also names a server that has no tools at all, and one that [supports only older protocol versions](../examples/agentgateway/README.md#which-clients-and-servers-work) while only clients of 2026-07-28 list tools.

The last part of `McpToolListsFail` and of `McpChecksFail` is for the first failure after agentgateway starts. The counter appears only then, already at 1, and `increase` does not see that. If requests failed at some time and Prometheus later missed ten minutes of samples, this part can fire for up to ten minutes after the gap although everything works.

`McpToolListsFail` has three causes:

- **The companion refused the list before the servers were asked.** If the database or the audit log fails, `McpChecksFail` fires too, and `McpToolListsFail` names every route on which somebody listed tools. If only `McpToolListsFail` does, look in the audit log: the caller may be blocked, which concerns only them.
- **No server of the route answered.**
- **One server started its answer and then went silent,** which [takes the whole list with it](../examples/agentgateway/README.md#a-server-that-goes-silent).

A server that goes silent in the handshake keeps clients of older versions from connecting in the same way, and the rule does not see that, because it counts only lists. The steps below find it too, while a client tries to connect. When no server answered, agentgateway's log names each one. When one went silent, the log says `body inspection failed or was cancelled` and nothing records which server it was. Find it while a list waits for it:

1. List the tools with any client. The list waits 20 seconds before it fails.
2. After about 10 seconds, read agentgateway's metrics (port 15020 in the example). The MCP demo does not publish this port. There, replace `curl -s` with `docker compose --profile mcp exec agentgateway-mcp /probe/busybox wget -q -O -`:

   ```sh
   curl -s http://127.0.0.1:15020/metrics | grep -E 'requests_active.*tools/backend0/.* [1-9][0-9]*$'
   ```

   ```text
   agentgateway_requests_active{backend="/mcp//gateway/default/default/tools/backend0/0"} 1
   ```

3. The last number is the server's position under `targets`, counted from 0: here the first one. `tools` before it is the name of the route. A value of 1 or more means that a request is waiting. Other people's lists show here too, so repeat the command: the silent server is the one that stays.

Restart that server, or remove it from `targets`, to give everyone their tools back. If it keeps happening, give the server [routes of its own](../examples/agentgateway/README.md#routes-of-its-own-for-a-server-that-causes-trouble). It is then left out like any other failed server, and the first alert names it. `McpToolListsFail` and `McpToolListsUnreadable` can then name its own route, such as `default/docs-lists`: only that server fails, and everyone else has their tools.

`McpToolListsUnreadable` usually means that one server lists a [tool that breaks the protocol](../examples/agentgateway/README.md#when-a-server-fails), which fails the list for everyone. agentgateway's log then says ``upstream returned a result incompatible with `tools/list` ``, without the server's name. Without that line, the companion refused every list after the servers had answered, and `McpChecksFail` fires too. `McpToolListsFail` does not see any of this, because agentgateway counts it as a protocol error. The alert starts about ten minutes after the last list that worked. Until the server is fixed, [routes of its own](../examples/agentgateway/README.md#routes-of-its-own-for-a-server-that-causes-trouble) give everyone else their tools back, and `McpServerMissing` then names it.

`McpChecksFail` usually means that the policy service, the database, the audit log or every companion instance did not answer, or that a list is over [`mcp.max_tools_per_list`](../crates/companion/README.md#limits-for-mcp). The companion's log gives the reason in a line with `an MCP check step failed`, `could not write the audit record of an MCP check` or `an MCP tool list could not be filtered`. It is the only rule that also sees this for clients of 2025-11-25 and older when the database or the audit log fails: agentgateway then fails in its own `initialize`, before it counts a list.

## Applying gateway changes

agentgateway loads its configuration file directly. Nothing checks an edit before it is used, so
review every change against the
[rules for editing it](../examples/agentgateway/README.md#rules-for-editing-this-file): every route
keeps the companion's checks, and a failed check refuses the request. Its `modelCatalog` does not
change what is charged: the companion charges from its own
[price catalog](../crates/companion/README.md#the-price-catalog), which is changed through its
admin API and applies at every instance without a restart.

agentgateway watches the file and reloads it within seconds when it is written in place, with no
restart. Because a half-finished edit
saved to the mounted file takes effect at once, prepare the change in another file and copy it
over in one step:

```sh
cp prepared-config.yaml examples/agentgateway/config.yaml
```

Copying over the file writes it in place. An editor that saves by replacing the file with a new
one is not seen through the single-file mount in `compose.yaml`: the container keeps the old file.
The reload also needs file-change notifications to reach the container. Where Docker runs
containers in a virtual machine (Colima or Docker Desktop on a Mac, for example), a copy made on
the host may not deliver them; make the copy from a container instead, so the write happens where
agentgateway watches (run it from the checkout's root):

```sh
docker run --rm --network none \
  -v "$PWD/examples/agentgateway/config.yaml:/config.yaml" \
  -v "$PWD/prepared-config.yaml:/prepared.yaml:ro" \
  busybox sh -c 'cat /prepared.yaml > /config.yaml'
```

To confirm an edit is in use, send a request and check agentgateway's access log.

The companion's own price catalog starts empty. On a new deployment, once the provider routes
are added, import agentgateway's built-in price list (and the deployment's own `modelCatalog`
entries) as proposals for review with `POST /api/v1/price-proposal-imports`, and approve them
(see [Price proposals](../crates/companion/README.md#price-proposals)).
Routes served through OpenRouter can instead take their prices from OpenRouter's model listing
automatically, by naming it in the companion's settings (`[price_sources.openrouter]`, see
[Trusted price sources](../crates/companion/README.md#trusted-price-sources)); watch
`GET /api/v1/price-sources` or `companion_price_source_last_success_timestamp` for a listing that
cannot be read or no longer lists a served route.

Models and model groups live in the companion's database and are changed through its
[admin API](../crates/companion/README.md#model-groups): a model approved there is routed by
every companion instance within about a second, without a restart, and needs no change to
agentgateway's file when its group already has a route there. A new group also needs its route in
agentgateway's file. Prices are saved through the same
[admin interface](../crates/companion/README.md#the-admin-interface), also without a restart.

## Restarting or upgrading the companion service

The stack runs two companion instances, `companion-1` and `companion-2`, and agentgateway sends
each check to one that answers. Restart or upgrade them one at a time, waiting until each is
healthy and then about 10 seconds more before the next. This is meant to refuse no model request,
except an upload larger than the check relay's retry buffer that lands on the instance being
stopped. In one automated test run, 3 requests of about 9,800 were refused all the same, for a
reason not found. Restarting an instance is meant to refuse no MCP tool call or tool list either:
an MCP gateway sends its checks through the same relay. A check that an instance holds when it
crashes is tried again on the other, so the audit log can then hold two records for one request.

The loop below keeps released images. Set `AGW_PLUS_COMPANION_IMAGE` and `AGW_PLUS_CEDAR_PDP_IMAGE`
first, as when you started the stack, or to the new release's images for an upgrade. If you build
the services from source, leave out both `--file` arguments and the two variables:

```sh
for instance in companion-1 companion-2; do
  # Stop at once if this instance does not become healthy: the other must keep answering.
  docker compose --file compose.yaml --file deploy/compose/published-images.yaml \
    up --detach --wait --no-deps --force-recreate "$instance" \
    || { echo "$instance is not healthy; not touching the others" >&2; break; }
  sleep 10
done
```

Never restart both at once: while neither answers, every model request is refused. For an upgrade
with new migrations or settings, follow
[Restarting and upgrading](../crates/companion/README.md#restarting-and-upgrading) first.

## Changing access rules

To change model access, edit the [Cedar policies or schema](../examples/cedar/README.md) and run
`docker compose kill --signal SIGHUP cedar-pdp`, which reaches both copies of the policy service.
If validation fails, the service keeps the previous policies. Each copy logs whether it took the
new ones: `docker compose logs --tail 2 cedar-pdp` shows both, and after a successful change both
name the same `policy_version`. The copies reload separately, so for a moment one can still decide
with the old rules while the other uses the new ones.

## Restarting the policy service

The stack runs two copies of the Cedar policy service. Either can stop without a refused request;
while both are down, every request that needs a decision is refused. `docker compose restart cedar-pdp` restarts both
together. So first make sure that both are healthy, then restart one container at a time:

```sh
both_healthy() { docker compose up --detach --wait --no-deps --no-recreate cedar-pdp; }
both_healthy && for copy in $(docker compose ps --quiet cedar-pdp); do
  docker restart "$copy" && both_healthy || break
done
```

Two copies do not protect against a mistake in a policy, because both read the same files, or
against the loss of the machine. See
[The policy check](../crates/companion/README.md#the-policy-check) for the other limits.

## Upgrades and the open-source boundary

Follow the [upgrade checks](upgrading-agentgateway.md) before changing the pinned agentgateway
image. This project supplies its own budgets and admin interface.
[Solo Enterprise](https://docs.solo.io/agentgateway/kubernetes/latest/documentation/about/overview/)
separately offers Kubernetes user and group budgets and a cost management interface.
