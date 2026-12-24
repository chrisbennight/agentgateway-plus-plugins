# Give an agent tools through the gateway

Start a gateway with three real MCP servers behind it, connect your agent, and watch what it may and may not do. Everything runs on your computer, and you need no account anywhere.

**Not for production.** The passwords are published here, and all traffic is plain HTTP. The addresses are reachable only from your own computer.

You need Git, Docker with Docker Compose, and Python 3.10 or later for the first client below.

## 1. Start it

Get the release as in the [README quick start](../../README.md#quick-start): clone it, copy `.env.example` to `.env`, and set the names of the two published images. v1.2.0 is the first release that contains this demo. The commands below that create an API key need a later release or the services built from source; with v1.2.0, follow the copy of this page in that release.

The demo and the model gateway are one stack. If the model gateway already runs on this computer, also from another copy of this repository, starting the demo replaces its Keycloak container, and changes that you made in Keycloak's console are lost. The demo users get new IDs, so budgets and blocks that you set for one of them no longer apply. Starting the demo also upgrades the stack's database, with your budgets and audit log, and an older release, such as v1.1.0, does not start with the upgraded database.

Then start it:

```sh
docker compose --file compose.yaml --file deploy/compose/published-images.yaml --profile mcp up --wait
```

The command returns when everything is ready. To build the project's services from source instead, leave out the image names and run `docker compose --profile mcp up --wait`. The first start then took six and a half minutes on a GitHub test machine with four processor cores, five of them for compiling.

| Server | What it does | Contacts the internet |
|---|---|---|
| `demo-memory` | [Knowledge graph](https://github.com/modelcontextprotocol/servers/tree/main/src/memory) that agents write notes to and read them from | No |
| `demo-mongodb` | [MongoDB's MCP server](https://github.com/mongodb-js/mongodb-mcp-server) with a small database of invented orders, which agents can only read | No. By default it sends usage data to MongoDB. The demo turns that off |
| `demo-terraform` | [HashiCorp's MCP server](https://github.com/hashicorp/terraform-mcp-server), which looks up providers and modules | Yes: each tool asks the public Terraform registry. When it cannot be reached, these tools return an error and the others keep working. The server sends no other usage data unless you turn that on |

All three have one address: `http://127.0.0.1:3100/mcp`. Two people can sign in:

| User | Password | Team | May use |
|---|---|---|---|
| `dave` | `dave-demo-password` | support | All three servers |
| `bob` | `bob-demo-password` | ml-platform | `demo-memory` and `demo-terraform` |

Programs that cannot sign in use an API key. An administrator makes one, here `erin`, who may use the admin API. These two commands sign her in and create a key for the support team that may use tools:

```sh
token="$(curl -s http://127.0.0.1:8080/realms/agw-plus/protocol/openid-connect/token \
  -d grant_type=password -d client_id=agw-plus-admin-cli -d username=erin -d password=erin-demo-password \
  | python3 -c 'import json, sys; print(json.load(sys.stdin)["access_token"])')"
key="$(curl -s http://127.0.0.1:9200/api/v1/keys -H "authorization: Bearer $token" \
  -d '{"name": "demo-agent", "team": "support", "tool_access": true}' \
  | python3 -c 'import json, sys; print(json.load(sys.stdin)["secret"])')"
```

The key is now in `$key`. It is shown only once, so keep it, or [replace its secret](../../crates/companion/README.md#api-keys) later. A name can be used only once, so choose another for a second key.

## 2. Connect a client

A client needs the address, and either the client ID `agw-plus-agents` to sign in with or the API key.

### Python, with the official library

[connect.py](connect.py) signs you in, lists your tools and calls one or more on each server:

```sh
python3 -m venv .venv
.venv/bin/pip install mcp==2.4.0
.venv/bin/python examples/mcp/connect.py
```

Your browser opens Keycloak. Sign in as `dave`. The program then prints, among other results, three open orders found with a nested MongoDB filter. Run it again and sign in as `bob` (choose a private window, or Keycloak remembers `dave`), and the database is not in the list.

With the API key, no browser is needed:

```sh
.venv/bin/python examples/mcp/connect.py --key "$key"
```

### Claude Code

Sign in as a person:

```sh
claude mcp add --transport http --client-id agw-plus-agents --callback-port 8765 demo http://127.0.0.1:3100/mcp
claude mcp login demo
```

Or use the key:

```sh
claude mcp add --transport http demo-key http://127.0.0.1:3100/mcp --header "x-api-key: $key"
```

`claude mcp list` shows the connection. Then ask, for example, "Which open orders from Oslo are in the shop database?"

### Codex

Sign in as a person:

```sh
codex mcp add demo --url http://127.0.0.1:3100/mcp --oauth-client-id agw-plus-agents
```

Or use the key. Put it in the environment variable `DEMO_KEY`, and this in `~/.codex/config.toml`:

```toml
[mcp_servers.demo-key]
url = "http://127.0.0.1:3100/mcp"
env_http_headers = { "x-api-key" = "DEMO_KEY" }
```

### What was tried

- **On every change,** the automated tests start this demo, create an API key and run `connect.py` with it.
- **Once, on 22 December 2026,** as [recorded with this demo](https://github.com/chrisbennight/agentgateway-plus-plugins/pull/235) and with a script in place of the browser:
  - The official Python library, versions 2.4.0 and 1.30.0, called tools on every server, by signing in and with a key.
  - Claude Code 2.1.348 and Codex 0.177.4 connected and listed the tools, by signing in and with a key, and saw a server added as in step 4. Codex also called the database tool, started by a program and not by a model.
- **Not tried:** a model choosing and calling a tool in either of them, because that needs a paid account.

### Other clients

Any client that supports Streamable HTTP works if it can sign in with a client ID you give it, or can send a header of your choice.

## 3. See what happened

Every call that reaches a server is recorded with the person or key that made it, and so is every call that a policy refuses. What was asked and answered is not recorded.

```sh
docker compose exec postgres psql -U companion -d companion -c "
  SELECT recorded_at::time(0), user_id, team_id, server_label, tool, allowed, reason
  FROM audit_log WHERE action = 'tools/call' ORDER BY id DESC LIMIT 10"
```

A refused agent is told why and what to do next. For example, `bob` may not use the database. If his agent calls `demo-mongodb_find` anyway, it reads this, with another ID:

```text
unknown_tool: You have no tool with this name. List the tools again and use a name from that list. Request ID: 0123456789abcdef0123456789abcdef
```

For a tool that this server does not have, `bob` gets the same answer, so it does not tell him which tools the server has. An administrator finds out more with the request ID:

```sh
docker compose exec postgres psql -U companion -d companion -c "
  SELECT user_id, team_id, server_label, tool, allowed, reason
  FROM audit_log WHERE request_id = '0123456789abcdef0123456789abcdef'"
```

The reason recorded there is `the policy does not allow the call; the caller is not shown the tool`. The admin page shows the same record at `http://127.0.0.1:9200/dashboard#/audit/<request ID>` once you are signed in as below. [All codes and what they mean](../../crates/companion/README.md#why-an-mcp-request-was-refused) are in the companion's guide.

The [admin page](http://127.0.0.1:9200/dashboard) shows the tools on its Tool reviews page. Add `127.0.0.1 keycloak` to your computer's hosts file once, as [Operating the stack](../../docs/operating.md#ports-and-access) explains, and sign in as `erin` with `erin-demo-password`. New tools and changed definitions are listed there and stay usable. To make a server's tools wait for approval instead, choose `require` for it, as described in [Review MCP tool definitions](../../crates/companion/README.md#review-mcp-tool-definitions).

## 4. Add a server

One entry in the gateway's file and one policy. This example adds Microsoft's public documentation server, which needs no account. What your agent asks it goes to Microsoft.

1. In [gateway.yaml](gateway.yaml), add the server at the end of `targets`:

   ```yaml
         - name: learn
           mcp: {host: https://learn.microsoft.com/api/mcp}
   ```

2. Create `examples/cedar/policies/my-servers.cedar`, to say who may use it:

   ```cedar
   // Everyone who is signed in may use every tool of this server.
   @id("learn-everyone")
   permit (
     principal,
     action,
     resource == McpServer::"learn"
   );
   ```

3. Load both files:

   ```sh
   docker compose kill --signal SIGHUP cedar-pdp
   docker compose --profile mcp restart agentgateway-mcp
   ```

Connect again, and the tools whose names start with `learn_` are there. You do not list or describe the tools anywhere.

To keep one tool away from people, name it as `<server>/<tool>`. Add this to the same file and repeat the first of the two commands:

   ```cedar
   // Nobody may delete notes, so nobody is shown the tool.
   @id("memory-keep-notes")
   forbid (
     principal,
     action == Action::"demo-memory/delete_entities",
     resource == McpServer::"demo-memory"
   );
   ```

The policy service then logs a warning that the schema does not declare this tool. That helps you find a spelling mistake, and changes nothing else. [mcp-demo.cedar](../cedar/policies/mcp-demo.cedar) shows a policy for one team, and the [Cedar guide](../cedar/README.md) shows rules about the arguments of a call.

If the new tools do not appear, `docker compose logs --tail 20 agentgateway-mcp` says which server was left out and why. A server that supports only protocol versions before 2026-07-28 is left out for newer clients: [upgrade it](../agentgateway/README.md#which-clients-and-servers-work).

A server of your own that runs in Docker needs to be on the network `tools-private`. One that runs directly on your computer is at `http://host.docker.internal:<port>/mcp` with Docker Desktop. A server that needs a key or the caller's identity is shown in the [example for a real deployment](../agentgateway/README.md#mcp-listener).

## Good to know

- **Two sign-in realms.** People sign in for tools at the Keycloak realm `agw-plus-tools`, which programs on your computer can reach, and for models at `agw-plus`. So `dave` has two user IDs here, with the same team in both. A real deployment has one identity provider and one ID for each person.
- **After you recreate Keycloak,** it has new signing keys. Docker Compose restarts both gateways with it, so that they read the new keys.
- **Other ports.** Set `AGW_PLUS_MCP_PORT` and `AGW_PLUS_KEYCLOAK_PORT` in `.env`, and change the same two ports in `mcp_resource` and in the issuer `agw-plus-tools` in [companion.toml](../companion/companion.toml). If the demo is already running, start it again with `--force-recreate` added to the command. Signing in to the admin page works only while `AGW_PLUS_KEYCLOAK_PORT` is 8080.
- **Notes and orders are temporary.** They are gone when their containers are removed.
- **Large numbers of tools.** Many models choose worse from hundreds of tools. Give each team only the servers it needs.

To stop everything and delete its data: `docker compose --profile mcp down --volumes`. This also stops the model gateway and deletes its budgets and audit log, because both are one stack, also when you started it from another copy of this repository. To keep that data, leave out `--volumes`.
