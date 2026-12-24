# A small deployment without an identity provider

One computer runs one companion service, PostgreSQL, the access rule service, the usage collector
and one agentgateway for both models and tools. People and programs sign in with API keys. There
is no Keycloak and no other identity provider.

It runs the same images, code and access rules as the stack with OAuth sign-in; only the settings
differ. You edit one file to start it, `.env`. You edit `gateway.yaml` to add a model provider or
an MCP server (a server that offers tools to AI agents). Everything else is done in the dashboard.

| Address on this computer | What is there |
| --- | --- |
| `http://127.0.0.1:9200/dashboard` | The dashboard |
| `http://127.0.0.1:3000` | Models |
| `http://127.0.0.1:3100/mcp` | Tools |

All three listen on this computer only until you [use HTTPS](#use-https).

## What a single instance gives up

The full stack runs two companion instances, and that stays the recommendation for production.
Here there is one:

- While it restarts or is down, every model request, tool call and dashboard page is refused, and
  open live voice sessions end. Nothing is let through unchecked.
- An upgrade interrupts service for as long as the new version takes to start.
- There is also one gateway, one database and one computer. Losing its disk loses everything you
  have not [backed up](#back-up-and-restore).

You can [add a second companion](#add-a-second-companion) later. It covers one companion failing or
being restarted by itself. An [upgrade](#upgrade) still interrupts service, because it makes every
container again.

## Start it

You need Docker with Compose, and a checkout of this repository at the release you want to run
(see the [quick start](../../README.md#quick-start)). The commands below are for bash or zsh. Run
the first one from the top of the checkout; it moves into this folder, where you run all the
others.

<!-- test: copy-settings -->
```sh
cd deploy/small &&
  (umask 077 && { [ -e .env ] || cp .env.example .env; }) &&
  chmod 600 .env
```

`.env` holds passwords and provider keys, so only your account may read it. An `.env` you already
have is kept.

Open `.env` and fill it in:

- `POSTGRES_PASSWORD`: the database password. Nothing starts without it, and there is no default.
  This command makes a good one:

  <!-- test: password -->
  ```sh
  openssl rand -hex 32
  ```

- `AGW_PLUS_COMPANION_IMAGE` and `AGW_PLUS_CEDAR_PDP_IMAGE`: the two images of the release, each
  pinned by digest. The release notes list them, and
  [releases](../../RELEASING.md#verify-a-release) shows how to check their signatures.
- `OPENAI_API_KEY` and `ANTHROPIC_API_KEY`: your model provider keys. Leave empty what you do
  not use.

Budgets' days and months start at midnight UTC. Set `AGW_PLUS_TIME_ZONE`, such as
`America/Chicago`, to use yours.

<!-- test: start -->
```sh
docker compose up --wait
```

The live voice network uses the addresses `10.213.77.0/28`. If Docker says they overlap another
network of yours, set `AGW_PLUS_VOICE_PREFIX` in `.env` to another start, such as `10.213.78`.

## Sign in with the first admin key

This command makes a new admin key and prints it once. Keep it in a password manager.

<!-- test: admin-key -->
```sh
docker compose exec -T companion-1 /usr/local/bin/companion --create-admin-key
```

Open `http://127.0.0.1:9200/dashboard` on this computer and paste the key. The sign-in page shows
the key field only over HTTPS or when you open it as `127.0.0.1` or `localhost`. From another
computer by plain HTTP there is no field; [use HTTPS](#use-https) for that.

The overview page lists what is left to do: approve a model, add prices, create a key. The list
goes away when all three are done.

## Set up your models

A model belongs to a **model group**, and each group has one route in `gateway.yaml` under the
same name. The file has routes for the groups `openai` and `anthropic` from the start. On the
**Models** page:

1. **Add group**, named `openai` (or `anthropic`).
2. **Add model** in that group, named exactly as the provider names it. The gateway sends the name
   a caller uses to the provider unchanged.
3. **Add route** to the model. The server label must be the group's name, such as `openai`; the
   provider is `openai` or `anthropic`; the upstream model is the same name as the model's.
4. Give the route a price: on **Price proposals**, choose **Import built-in prices** and approve
   the proposal, or open the route from the **Models** page and add rates yourself.
5. **Approve** the model.

**A route without a price is served, but its use never counts against a budget.** The dashboard
warns about approved models that lack a price.

## Make a key and use it

On **People and teams**, choose **New API key**. Give it a name and, if you want one, a budget.
No team is needed. A new key may use models; tick **MCP tools** for it to use tools too. The
secret is shown once.

Give the secret to your program as `Authorization: Bearer <secret>` or as `x-api-key`. To try it
from a terminal, read it into a variable, so that it does not land in your shell history:

<!-- test: read-key -->
```sh
printf 'Paste the key, then press Enter: '; read -rs KEY; echo
```

Ask a model you approved (replace `general-chat` with its name, the provider's own name for it):

<!-- test: chat -->
```sh
printf 'Authorization: Bearer %s\n' "$KEY" |
  curl -sS --fail-with-body http://127.0.0.1:3000/v1/chat/completions -H @- \
    -H 'content-type: application/json' \
    -d '{"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}'
```

The dashboard's **Spending** page shows what it cost. To stop a key, open it on **People and
teams** and choose **Revoke**. You can move it into a team there at any time; it keeps its
budget and history.

## Add a model provider or an MCP server

Both are edits to `gateway.yaml`, followed by
[`docker compose up --wait --force-recreate agentgateway`](#apply-the-changes).

### An OpenAI-compatible model server

For a server of your own, such as vLLM or Ollama, add this at the end of `gateway.yaml` and
replace the address:

<!-- test: local-provider -->
```yaml
# The group `local`.
- name: group-local
  matches:
  - path: {pathPrefix: /v1/}
    headers:
    - name: x-agw-plus-model-group
      value: {exact: local}
  policies:
    ai:
      routes:
        /v1/chat/completions: completions
        /v1/embeddings: embeddings
  backends:
  - ai:
      groups:
      - providers:
        - name: local
          provider:
            custom:
              formats: [{type: completions}, {type: embeddings}]
          hostOverride: my-model-server.example:8000
          policies:
            extAuthz:
              host: 127.0.0.1:9001
              failureMode: deny
              policies:
                http: {requestTimeout: 2s}
              protocol:
                grpc:
                  context: {server: local}
                  metadata:
                    agw-plus: "{'model': llm.requestModel}"
                    agw-plus-identity: "extauthz.identity"
```

Then add the group `local` in the dashboard, its models, and for each a route with the server
label `local`.

### A KServe server

[KServe](https://kserve.github.io/website/) serves predictive models. Callers use
`/v2/models/<name>/infer` on the models address.

<!-- test: kserve-provider -->
```yaml
# The group `kserve`.
- name: group-kserve
  matches:
  - path: {pathPrefix: /v2/}
    headers:
    - name: x-agw-plus-model-group
      value: {exact: kserve}
  backends:
  - ai:
      groups:
      - providers:
        - name: kserve
          provider:
            custom: {}
          hostOverride: my-kserve-server.example:8080
          policies:
            ai:
              routes: {"*": passthrough}
            extAuthz:
              host: 127.0.0.1:9001
              failureMode: deny
              policies:
                http: {requestTimeout: 2s}
              protocol:
                grpc:
                  context: {server: kserve}
                  metadata:
                    agw-plus: "{'model': request.path.split('/')[3]}"
                    agw-plus-identity: "extauthz.identity"
```

The model's name in the dashboard must be the one in the path, its group `kserve`, and its
route's server label `kserve`. Price it by request.

With a key, a KServe request looks like this (replace `fraud-detector` and the input):

<!-- test: infer -->
```sh
printf 'Authorization: Bearer %s\n' "$KEY" |
  curl -sS --fail-with-body http://127.0.0.1:3000/v2/models/fraud-detector/infer -H @- \
    -H 'content-type: application/json' \
    -d '{"inputs": [{"name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25]}]}'
```

### An MCP server

Find `targets: []` in `gateway.yaml` and replace that line with your servers, indented the same
way:

<!-- test: mcp-server -->
```yaml
      targets:
      - name: notes
        mcp: {host: http://my-mcp-server.example:3001/mcp}
```

A server that needs a credential takes `policies: {backendAuth: {key: "$MY_SERVER_KEY"}}` beside
`mcp`, with `MY_SERVER_KEY=` in `.env`. A server that takes a stored key must be reached over
`https`, and its certificate checked: write `https://` in its `host` and add `backendTLS: {}` to
those `policies`. Callers see each tool as `<server>_<tool>`.

#### Apply the changes

This applies every change to `gateway.yaml` and to `.env`. A restart of the container would keep
the old settings.

<!-- test: apply-gateway -->
```sh
docker compose up --wait --force-recreate agentgateway
```

A key with **MCP tools** access lists the tools like this:

<!-- test: list-tools -->
```sh
printf 'Authorization: Bearer %s\n' "$KEY" |
  curl -sS --fail-with-body http://127.0.0.1:3100/mcp -H @- \
    -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' \
    -d '{"jsonrpc": "2.0", "id": 1, "method": "tools/list"}'
```

## Live voice

Live voice is off until `.env` names its model, such as:

<!-- test: live-voice-setting -->
```ini
AGW_PLUS_LIVE_VOICE_MODEL=gpt-realtime
```

<!-- test: apply-live-voice -->
```sh
docker compose up --wait
```

Approve a model with that name, and price the route with the server label `realtime`. Callers
open a WebSocket to `/v1/realtime?model=<name>` on the models address with their key. The
provider is OpenAI, with `OPENAI_API_KEY`; for another one, edit the route `live-voice` in
`gateway.yaml`. See [live voice](../../crates/companion/README.md#live-voice) for how sessions
are charged and ended.

## Access rules

The rule shipped in `cedar/policies/keys.cedar` lets a key use whatever it was given: approved
models if it may use models, and tools if it may use tools. You need no rule to begin.

To narrow it, add a `forbid` rule to a file of your own in that folder, such as
`cedar/policies/mine.cedar`. This one stops every key from deleting anything on the server
`notes`:

<!-- test: forbid-rule -->
```cedar
@id("nobody-deletes-notes")
forbid (
  principal,
  action == Action::"notes/delete_entities",
  resource == McpServer::"notes"
);
```

Then tell the service to read its rules again. It logs a warning if a rule has a mistake, and
keeps the rules it had.

<!-- test: reload-rules -->
```sh
docker compose kill --signal SIGHUP cedar-pdp
```

[The examples](../../examples/cedar/README.md) show more rules.

## Use HTTPS

Do this before other computers connect: keys travel in every request.

1. Put your certificate chain in `certs/cert.pem` and its private key in `certs/key.pem`. Git
   ignores the folder. For a trial on this computer you can make a certificate that signs itself:

   <!-- test: make-certificate -->
   ```sh
   [ ! -e certs/cert.pem ] && [ ! -e certs/key.pem ] &&
     openssl req -x509 -newkey rsa:2048 -nodes -days 30 \
       -keyout certs/key.pem -out certs/cert.pem \
       -subj '/CN=gateway.example.com' \
       -addext 'subjectAltName=DNS:gateway.example.com' &&
     chmod 600 certs/key.pem
   ```

   It does nothing when `certs/` already holds either file.

2. In `gateway.yaml`, add this line under each of the gateways `admin`, `tools` and `default`,
   indented like their `port` lines:

   <!-- test: tls-line -->
   ```yaml
       tls: {cert: /etc/agentgateway/certs/cert.pem, key: /etc/agentgateway/certs/key.pem}
   ```

3. In `.env`, open the ports to other computers and give the dashboard its address, with your
   own host name:

   <!-- test: https-settings -->
   ```ini
   AGW_PLUS_BIND_ADDRESS=0.0.0.0
   AGW_PLUS_ADMIN_URL=https://gateway.example.com:9200
   ```

4. Apply it. Run this again after you renew the certificate.

   <!-- test: apply-https -->
   ```sh
   docker compose up --wait --force-recreate
   ```

Every address is now `https`. To check a self-signed one from this computer:

<!-- test: check-https -->
```sh
printf 'Authorization: Bearer %s\n' "$KEY" |
  curl -sS --fail-with-body --cacert certs/cert.pem \
    --resolve gateway.example.com:3000:127.0.0.1 \
    https://gateway.example.com:3000/v1/models -H @-
```

## Back up and restore

Everything you set in the dashboard, and the spending and audit records, are in PostgreSQL. This
writes them to one file, and replaces an earlier one only when all of it was written:

<!-- test: backup -->
```sh
(
  umask 077
  docker compose exec -T postgres \
    pg_dump --username companion --dbname companion --format custom > backup.dump.new &&
    mv backup.dump.new backup.dump
)
```

Keep it somewhere else, with your `.env`, `gateway.yaml`, `cedar/` and `certs/`. No key's secret
is in the database file, only what is needed to recognise one, but your audit records are, so
keep it private.

To restore it, load the backup into a second database, and swap the two only when all of it
loaded. Paste the whole block, with its parentheses: it stops at the first command that fails.
Until the backup has loaded, the database in use and the services are not touched. If a later
command fails, start the services again with `docker compose up --wait`.

<!-- test: restore -->
```sh
(
  set -e
  docker compose exec -T postgres createdb --username companion companion_before_restore
  docker compose exec -T postgres dropdb --username companion companion_before_restore
  docker compose exec -T postgres dropdb --if-exists --username companion companion_restore
  docker compose exec -T postgres createdb --username companion companion_restore
  docker compose exec -T postgres \
    pg_restore --username companion --dbname companion_restore --exit-on-error < backup.dump
  docker compose stop agentgateway otel-collector companion-1 companion-2
  docker compose exec -T postgres psql --username companion --dbname postgres \
    --set ON_ERROR_STOP=1 --single-transaction \
    --command 'ALTER DATABASE companion RENAME TO companion_before_restore' \
    --command 'ALTER DATABASE companion_restore RENAME TO companion'
  docker compose up --wait
)
```

The database you replaced is kept as `companion_before_restore`. When you have checked the
restored one, drop the old one. This cannot be undone, and another restore stops at its first
command until you have done it.

<!-- test: drop-old-database -->
```sh
docker compose exec -T postgres dropdb --username companion companion_before_restore
```

A restore brings back the state of that moment: **a key revoked or blocked since the backup works
again.** Check your keys afterwards.

## Upgrade

1. Read the release notes, and [back up](#back-up-and-restore). If the new version changes the
   database, the old one no longer starts on it, and going back means restoring the backup.
2. Check out the new release. Carry your own additions to `gateway.yaml` over to the new file,
   and keep `.env`, `certs/` and your rules. The data stays in Docker volumes of the project
   `agw-plus-small`, wherever the folder is.
3. Set the two new images in `.env`, and start. Every container is made again, so that each reads
   the new files:

   <!-- test: upgrade -->
   ```sh
   docker compose up --wait --force-recreate
   ```

Requests are refused while the companion restarts.

## Add a second companion

Add this line to `.env`:

<!-- test: second-companion-setting -->
```ini
COMPOSE_PROFILES=second-companion
```

<!-- test: add-second-companion -->
```sh
docker compose up --wait
```

The gateway finds it by itself and uses whichever answers. Both instances run on the same
computer with the same database, so this covers one instance restarting or failing, not the loss
of the computer.

## Move to OAuth later

Nothing you have stored changes: keys, teams, budgets, models, prices and records stay, and keys
keep working beside sign-in by an identity provider. You change settings only:

1. Give the companion a settings file that names your identity provider, as
   [`examples/companion/companion.toml`](../../examples/companion/companion.toml) does, mounted
   at `/etc/companion/companion.toml` by a `compose.override.yaml` beside `compose.yaml`. See
   [sign-in](../../crates/companion/README.md#browser-sign-in) for the settings.
   Once `admin.browser_sign_in` names your provider, the companion does not start without the
   client's secret. Put it in `.env` as `DASHBOARD_CLIENT_SECRET=`, and in the same
   `compose.override.yaml` give both `companion-1` and `companion-2`
   `environment: {COMPANION_SIGN_IN_CLIENT_SECRET: "${DASHBOARD_CLIENT_SECRET:?set it in .env}"}`.
   Never write the secret into the settings file.
2. In `gateway.yaml`, add the sign-in of tokens (`jwtAuth` for models, `mcpAuthentication` for
   tools) and the token details of the checks, as
   [`examples/agentgateway`](../../examples/agentgateway/README.md) has them.
3. Add access rules for people, who have none yet: the shipped rule covers keys only.
4. Run `docker compose up --wait --force-recreate`.
5. Sign in with your admin key and add the role mappings for people on the **Access** page. The
   `admin_claims` of a settings file are read only at a deployment's first start.

## Stop or remove it

<!-- test: stop -->
```sh
docker compose down
```

Your data stays, and `docker compose up --wait` starts it again. To delete the data too, which
cannot be undone:

<!-- test: remove -->
```sh
docker compose down --volumes
```
