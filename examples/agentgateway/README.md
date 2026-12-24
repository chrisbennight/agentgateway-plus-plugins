# Example agentgateway configuration

**Not for production as it stands.** Host names are placeholders for the example services, and all
traffic is plain HTTP.

[`config.yaml`](config.yaml) is a configuration for the agentgateway release pinned in
[`deploy/agentgateway.image`](../../deploy/agentgateway.image) (v1.8.1). It follows the design in
[`docs/design.md`](../../docs/design.md) ("How a request flows" and "Sending each model to its own
server group"), and every setting the project relies on is explained by a comment.

## Structure

- **Sign-in at the gateway** (`gateways.default`), before any route is chosen: `jwtAuth` in
  `optional` mode for the example Keycloak issuer, reading `Authorization: Bearer <token>`. An
  invalid token is refused with 401. Callers with an [API key](../../crates/companion/README.md#api-keys)
  send `x-api-key: <key>` (for example, as a default header in an OpenAI client; Anthropic clients
  send it already), which agentgateway passes to the gateway check unread. The file holds no keys.
- **The gateway check** (`gateways.default.extAuthz`) to the companion service, through the
  [check relay](#the-check-relay), with a 2 second timeout. Individual server checks have the same. Multipart transcription and image editing send the full upload up to 16 MiB. Speech sends the input
  text in metadata for counting. Both conditions use the default failure mode (refuse), and no decision cache. Its metadata carries the
  model (`json(request.body).model`, or a mark that the body is over the size limit) and the token in two entries:
  `agw-plus-token` (verified claims) and `agw-plus-token-type` (the token's `typ` header); a key
  arrives in its header. The companion service refuses requests without a verified access token or
  a key that may use models, and requests with both a token and a key. An allowing answer removes
  `x-api-key` and `authorization`, names the caller in its metadata, and answers with `x-agw-plus-model-group`, `x-agw-plus-model` (the model it routed on, which each server check compares with the model agentgateway parsed), and
  `x-agw-plus-request-id`.
- **Exact-path routes** for `/v1/models`, `/models`, `/v2`, `/v2/health/live`, and
  `/v2/health/ready` to the companion service, sent to an instance that answers as checks are
  (see [the check relay](#the-check-relay)), and tried on another instance when one answers that it is still starting.
- **One route per model group**, matching the group header:

  | Group | Models | Servers |
  |---|---|---|
  | `general` | `general-chat`, `general-embed` | `general-primary`, with `general-fallback` as the fallback priority group |
  | `premium` | `frontier-large` | `premium` |
  | `kserve-fraud` | `fraud-detector` (KServe v2) | `kserve-fraud-primary`, with `kserve-fraud-fallback` as the fallback |

  Each route retries 500, 502, 503, and 504 with `attempts: 2`. Where a route has a fallback
  priority group (`general`, `kserve-fraud`), a failing server fails over within the request; the
  single-server `premium` route only retries the same server. The OpenAI-style routes map each API path to its type in `policies.ai.routes`
  (chat completions, the Responses API, speech, transcription, image generation and editing, embeddings, and Anthropic messages; agentgateway
  translates the Responses API and Anthropic messages to chat completions for these servers; the
  gateway check refuses every other path before a route is chosen); the KServe servers pass requests through unchanged. Each server has its own `extAuthz` (the
  server check) with a `context.server` label, the model (`llm.requestModel`, or the fourth part of
  the path for KServe), and the caller the gateway check named
  (`agw-plus-identity: "extauthz.identity"`). The `premium` group and each KServe
  group exchange the caller's token for one addressed to that group (`jwt.rawToken.unredacted()`,
  one audience per group); the `general` group gets no token. Those two routes also carry a
  `transformations` policy that turns a failed exchange into a JSON error saying whether the
  identity provider refused it or could not be reached, or that a caller with an API key cannot use
  the server. See [Configure token exchange with
  Keycloak](../keycloak/README.md#configure-token-exchange-with-keycloak).
- **Other settings:** `frontendPolicies.http.maxBufferSize` (16 MiB), the general request body size
  limit: the gateway check sees the model in every accepted body, and a larger body is refused
  with 413; access log export over OpenTelemetry, which carries the usage
  counts, `jwt.sub`, and the route (which names the model group of an allowed request) by
  default, plus `agw_plus.request_id`, the text and image input tokens and the service tier the
  companion service charges from (`agw_plus.llm.*`), and an API key's id and team
  (`agw_plus.api_key.id`, `agw_plus.api_key.team`);
  `config.standardAttributes.user`; `config.modelCatalog`, agentgateway's own prices for its
  cost metric, which the companion service does not read;
  the admin port bound to the container's loopback address; `config.session.key:
  disabled`. This file configures no MCP or A2A (agent-to-agent) route; tools have [a file of their
  own](#mcp-listener). [Paths around the checks](../../docs/design.md#paths-around-the-checks)
  lists every way into the deployment and what stops it.

The model groups match the example Cedar policies in [`examples/cedar`](../cedar/README.md).

## The check relay

The companion service runs as more than one instance, so that one can restart or be upgraded
while another answers: agentgateway refuses every request whose check cannot be made. But
agentgateway's `extAuthz` sends a check to one address and never tries another, and refuses the
request when that check fails. So every check, the gateway check and each server check, goes to
`127.0.0.1:9001`, the check relay:

- **`gateways.checks`** listens on the container's loopback address only, so nothing outside
  agentgateway's container can reach it. It has no sign-in and no checks of its own: every request
  on it is a check agentgateway itself sends.
- **`routes` `check-relay`**, the only route attached to it, sends each check over HTTP/2 to the
  `companion` service. It tries another instance, after a 25 millisecond pause, when the connection
  to one fails (refused, not made within 50 milliseconds, or broken before an answer), with `codes:
  []` so it never tries again after an instance has answered, and so no check is answered twice. An
  instance that crashes while it holds a check may already have recorded it, so the audit log can
  then hold two records for one request. An instance whose connection failed is left out for 2
  seconds (`health.eviction`), so the next checks go straight to the other. Each check's own
  `requestTimeout` still bounds the whole attempt. To try again, agentgateway keeps a copy of the
  check, up to `frontendPolicies.http.maxBufferSize`; an upload check whose body comes close to
  that size is sent once, without a second try.
- **`services` and `workloads`** name the instances by host name (`companion-1` and
  `companion-2`, the Compose services in [`compose.yaml`](../../compose.yaml)). A deployment that
  runs another number of instances lists each one here.
- **The access log export** leaves out the relay's own requests (the `otlp.filter`): they are
  checks, not model requests, and carry no usage, so the companion service never receives them as
  usage reports.

The MCP gateway files ([mcp.yaml](mcp.yaml) and [the demo's](../mcp/gateway.yaml)) have the same
relay for their checks.

An instance accepts connections on its check port only once it is ready, so a starting instance
refuses connections and checks go to the other; a stopping instance stops accepting connections
at once and finishes the checks it has. agentgateway documents `services` and `workloads` as an
advanced feature, so the behaviour test `check_relay::an_instance_restarting_under_steady_traffic_refuses_no_request`
pins what the deployment relies on, and an agentgateway upgrade checks it again (see
[Upgrading agentgateway](../../docs/upgrading-agentgateway.md)).

## Things to know

- **Dollar signs.** agentgateway replaces environment variable references written with a dollar
  sign anywhere in the file, comments included, and refuses to start if one is not set.
- **Keycloak must be up first.** agentgateway fetches the signing keys when it starts and exits
  if it cannot.
- **New signing keys take up to 15 minutes.** agentgateway fetches Keycloak's keys again every
  15 minutes, so a key rotated at Keycloak is picked up without a restart but not at once.
  [Signing keys and rotation](../keycloak/README.md#signing-keys-and-rotation) describes how to
  rotate without refusing anyone and how to shorten the wait.
- **API keys and token exchange.** API-key callers have no token to exchange, so they cannot use
  a group with token exchange. A key that the access rules permit a model there gets 400
  `token_required` when agentgateway tries the exchange; with the example Cedar rules, that is a key
  of the team `ml-platform` for the premium model and a key with the role `researcher` for the KServe
  model. The example rules leave both models out of such a key's model list, with an `unless` clause to
  remove where a server takes no token.
- **API keys and uploads.** agentgateway cannot tell whether a key is known before it calls the
  gateway check, so it sends the check the body of a transcription or image edit whose key starts
  like a real one, up to 16 MiB. The companion looks the key up before it parses the body and
  limits the bodies it holds at once.
- **Without an identity provider**, remove `jwtAuth` and the two `agw-plus-token` entries of the
  gateway check. A key then also works as `Authorization: Bearer <key>`. Keys are still created
  through the companion's admin API, which has a sign-in of its own.

## Running it

The file expects the services under the placeholder names, and reads the token exchange client
secret from `/etc/agentgateway/secrets/token-exchange-client-secret` (for the example realm, the demo
value `demo-gateway-secret-change-me`):

Run it on the same Docker network as the Keycloak example (see that README), so the name
`keycloak` in the signing-key address resolves:

```sh
docker network create agw-plus-example   # once
docker run --rm --network agw-plus-example -p 127.0.0.1:3000:3000 -p 127.0.0.1:15021:15021 \
  -v "$PWD/examples/agentgateway/config.yaml:/etc/agentgateway/config.yaml:ro" \
  -v "<directory holding token-exchange-client-secret>:/etc/agentgateway/secrets:ro" \
  "$(cat deploy/agentgateway.image)" --file /etc/agentgateway/config.yaml
```

`agentgateway --validate-only` also checks this file, but it reads the client secret file and
fetches Keycloak's signing keys, so run it where both are available.

Readiness is `GET /healthz/ready` on port 15021. While the companion service is down, every
request that passes sign-in is refused with 403, because the gateway check fails closed.

## Upgrading the model gateway from 1.x

In 1.x a model request's API key was an entry in this gateway's file, and stood for its team. Now keys are made in the companion (see [API keys](../../crates/companion/README.md#api-keys)), each with its own id `key:<name>`. The entries in the gateway's file stop working, and both the companion and the gateway file change.

**While the companion and the gateway file are of different versions, requests to model servers are refused**, also those of people who sign in. An older companion refuses every server check from the new file, and this companion refuses every server check from an older file. Live voice has no server check in the gateway file, so a person who signs in may still open a session. Plan an interruption, and make the [MCP changes](#mcp-listener) in it too:

1. In your Cedar schema, add `kind?: String,` to `entity User`, and upgrade the policy service to this release. The new one does not start without the line, and an older one does not tell the rules whether a caller is a key. Change policies that name `apikey:<team>`, which stood for a team's keys: name the key, `key:<name>`, or write `principal in Team::"<team>"` with `when { principal has kind && principal.kind == "key" }`. Without that condition the rule also covers the people in the team. Where your rules let keys list a model whose server needs the caller's token, take `list` away from keys with the `unless` clause of [expensive.cedar](../cedar/policies/expensive.cedar).
2. Upgrade both companion instances.
3. Replace the gateway file, or make the changes below to your own.
4. Create a key for each program that used one, with the team, organization and roles its entry in the gateway file had, and give it to the program. Programs keep sending it in `x-api-key`. A key's budgets and blocks are those of the user `key:<name>`.

The changes to a gateway file with token sign-in, a gateway check and one server check per provider:

**On the listener, delete the `apiKey` policy**, the whole block.

**In every entry of the gateway check** (the listener's `extAuthz`, including the conditional entry for multipart bodies), replace each `apiKey != null`, in the `condition` and in the `agw-plus` expression, with `default(request.headers['x-api-key'], '').startsWith('agwp_')`, and delete the `agw-plus-key` entry. Keep `agw-plus`, `agw-plus-token` and `agw-plus-token-type`. The multipart entry's condition becomes:

```yaml
- condition: "(jwt != null || default(request.headers['x-api-key'], '').startsWith('agwp_')) && request.path in ['/v1/audio/transcriptions', '/v1/images/edits'] && 'content-type' in request.headers && request.headers['content-type'].matches('(?i)^multipart/form-data[[:space:]]*;')"
```

**In every server check** (the `extAuthz` of each provider), delete `agw-plus-token`, `agw-plus-token-type` and `agw-plus-key`, and add the caller that the gateway check named. Keep `context` and the `agw-plus` entry:

```yaml
metadata:
  agw-plus: # unchanged
  agw-plus-identity: "extauthz.identity"
```

If your file repeats entries with YAML anchors and aliases, delete the aliases of a deleted anchor, such as `*key-entry`: agentgateway cannot read a file with an alias that has no anchor.

**In the access log fields**, replace `agw_plus.api_key.name` and `agw_plus.api_key.team`, which read the deleted policy:

```yaml
agw_plus.api_key.id: "extauthz.identity.kind == 'api_key' ? extauthz.identity.user : null"
agw_plus.api_key.team: "extauthz.identity.kind == 'api_key' ? extauthz.identity.team : null"
```

**For a server group with token exchange**, also copy the `transformations` of the premium route in [config.yaml](config.yaml) again. A request made with a key is then refused with `token_required` and a reason, not with agentgateway's `invalid request`.

## MCP listener

To try tools on your own computer first, start the [MCP demo](../mcp/README.md). For your own deployment, use [mcp.yaml](mcp.yaml) to serve tools on a dedicated agentgateway instance alongside the model gateway. Keep both gateways on the private network with the same companion service. Its checks go through a [check relay](#the-check-relay) of its own, which finds the companion instances by host name: under `workloads`, list your own instances, one entry each with its own name, in place of `companion-1` and `companion-2`. If none of the names can be resolved, every MCP request is refused. With a single instance, list only that one; requests are then refused while it restarts. Expose the MCP listener through your HTTPS proxy at `https://mcp.example.test/mcp`. Forward `/mcp`, `/.well-known/oauth-protected-resource/mcp` and everything under `/.well-known/oauth-authorization-server/mcp` without rewriting the path, and pass the original `Host` and `X-Forwarded-Proto`, which sign-in through the gateway uses to build its addresses. Keep the admin interface private.

Each request needs one credential, a token or an API key, and both use the same route. `mcpAuthentication` verifies a token and refuses one that is not valid. The companion (`extAuthz`) looks up a key, and refuses a request that has no credential or two. Its 401 answer tells the client where to sign in. Run the companion with a copy of [companion.toml](../companion/companion.toml). Under `[sign_in]`, set `mcp_resource` to your public MCP URL, and replace the issuer that ends in `agw-plus-tools` with yours. List each model audience other than the model resource under the matching issuer in `sign_in.issuers`, and set `policy.kind` to `cedar`. If token exchange uses a client secret, supply it through `clientAuth.clientSecret.file`. [Credentials for MCP](#credentials-for-mcp) covers providers that cannot put the MCP URL in their tokens, sign-in through the gateway, and API keys.

For MCP sign-in, fetch public signing keys over HTTPS without credentials in the URL or mount a trusted key set using `jwks.file`. If a private issuer serves keys only over HTTP, mount the key set and update it when the issuer rotates its keys. Keep `client_secret`, `client_assertion` and `actor_token` out of `additionalParams`: other local users can read the configuration file. This exchange profile uses no separate actor token.

Use this file only with a companion of the same version. Earlier releases do not answer the check that finds out who is calling, so every request would be refused. The reverse is also true: this companion refuses every MCP request from an older gateway file, because that file does not say who the check found. It also does not start while `mcp_api_keys` is in `companion.toml`. **While only one of the two is changed, the companion or the gateway file, MCP requests are refused, also those of people who sign in.** Clients work again after step 2, and programs with a key after step 3. Model requests are refused for their own reason, under [Upgrading the model gateway from 1.x](#upgrading-the-model-gateway-from-1x): make both changes in one interruption. Upgrade in this order:

1. Remove `mcp_api_keys` from `companion.toml` and upgrade the companion.
2. Replace the gateway file. The routes `tools-api-key` and `tool-calls-api-key` and their `keys` are gone. Servers under `key-servers` need no entry of their own any more.
3. Create a new key for each program that used one, as in [Credentials for MCP](#credentials-for-mcp). The old keys no longer work for tools. Change policies and blocks that name `key:<team>#<name>` to the new `key:<name>`. For tools, also change policies that name `apikey:<team>`, the caller that a key without a name used to be: permit the new `key:<name>`, or the team's keys, as in step 1 of [Upgrading the model gateway from 1.x](#upgrading-the-model-gateway-from-1x).

Before deploying, replace the public MCP URL in the companion and gateway configs, the issuer, its signing key and token endpoints, the two upstream addresses, and the exchange audience. Register the clients with the provider. The example expects the issuer to accept an exchange for `docs-audience`. The default Keycloak demo does not configure this setup. Mount the certificate bundle and stored key for `tickets` as read-only files at the paths in the example. Keep TLS verification enabled.

Use HTTP for exchanged tokens only to trusted internal servers. External servers and any server receiving a stored key need verified HTTPS. Give each target a unique name of at most 253 bytes using lowercase letters, digits, dots, or hyphens, where each dot-separated part is non-empty and neither starts nor ends with a hyphen. Keep the routes with their exact paths, the transport rule (`authorization` on the `tools` route), and the check relay (`127.0.0.1:9001`) as the only host of remote processors. Cedar decides which tools callers can see and use. New and changed definitions appear for [review](../../crates/companion/README.md#review-mcp-tool-definitions) and stay usable unless an admin rejects them. A deployment or a single server can require approval first.

Both MCP routes that callers use keep these settings, which the companion's checks depend on. (The internal routes [for a server that causes trouble](#routes-of-its-own-for-a-server-that-causes-trouble) do not: they have no checks.) `tools` holds them and `tool-calls` takes them from it by reference, so change them there:

- No `mcpAuthorization`, and no `apiKey`: the companion looks up keys.
- `extAuthz` goes to the check relay with the context `{check: mcp}` and the two metadata entries of the example, which hold only what agentgateway verified. Its `failureMode` is `denyWithStatus: 503`, and it sets a `requestTimeout`. Both routes have it. A route without it serves nobody, because the companion refuses every list and call that comes without a caller.
- The `directResponse` entries stay complete and in order: they answer every method the companion does not check, so that it never reaches a server.
- The check relay keeps `bindAddress: 127.0.0.1`, carries only the `check-relay` route, which sends to the companion service and nothing else, has no sign-in, checks, or other policies, and retries only failed connections (`codes: []`). The companion `service` lists only companion instances.
- Each guardrail processor leaves `failureMode` out or sets `failClosed`, sends the metadata `identity: extauthz.identity`, which is the caller that the companion found, and sets a `requestTimeout`. Together they send `initialize: request`, `tools/list: full` (without `full`, Cedar does not filter the returned list) and `tools/call: request`.
- Every MCP backend has `prefixMode: always`, and the processors send `namesPrefixed: 'true'`. See [Tool names](#tool-names).
- `maxBufferSize` is at least 1 MiB below the companion's `mcp.max_message_bytes`. See [Limits for MCP](../../crates/companion/README.md#limits-for-mcp).
- `mcpAuthentication.audiences` holds the public MCP URL, which equals the companion's `sign_in.mcp_resource` and ends in `/mcp`, and any other audience you list in `mcp_audiences` for the issuer. If you set `resourceMetadata.authorizationServers`, name only the issuer.
- The backend uses `statefulMode: stateless`. Its `failureMode: failOpen` keeps the other servers available when one fails, and is separate from the processor's `failureMode`, which must refuse. Each target has at most one `backendAuth`: a token exchange or a stored key read from a file. Leave it out for a server that needs no credential. That server gets neither the caller's token nor their API key.
- No expression on `tool-calls` reads `response.body`. agentgateway would hold each answer until the tool finished, and callers would lose its progress messages.

Omit `config.session.key` or set it to `disabled` on the dedicated listener.

### Which clients and servers work

Point clients at the one address, `/mcp`. A client chooses the protocol version by itself, so nobody needs to set one. What it sees depends on each server:

| The server supports | Client that uses 2026-07-28 | Client that uses 2025-11-25, 2025-06-18 or 2025-03-26 |
| --- | --- | --- |
| 2026-07-28 and older versions | Sees its tools | Sees its tools |
| Only 2026-07-28 | Sees its tools | Does not see its tools |
| Only older versions | **Does not see its tools** | Sees its tools |

**Upgrade servers that support only older versions.** Clients of 2026-07-28 do not see their tools, and nothing tells the person using them. This is also true for clients that could fall back to an older version, because the gateway tells every client that 2026-07-28 works. The other servers are not affected. When no server supports a client's version, a client of 2026-07-28 connects and its tool list fails, and an older client cannot connect. agentgateway does not translate between versions.

**Check your servers before you upgrade an existing deployment to this file.** With the file of v1.2.0, one server that supported only older versions made clients of 2026-07-28 fall back for every server, or fail to connect if they could not. Now these clients stay on 2026-07-28 and lose that server's tools. Ask each server which versions it supports, at its own address and with its credential if it needs one:

```sh
curl -si https://tickets.example.test/mcp \
  -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' \
  -H 'mcp-protocol-version: 2026-07-28' -H 'mcp-method: server/discover' \
  -d '{"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "check", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {}}}}'
```

A server that supports 2026-07-28 names it under `supportedVersions`. For any other answer, first make sure that the server is running and accepts the credential: 401 and 403 mean that it refused it, and a proxy may answer 404 for a stopped app. If it runs and accepts the credential, upgrade it. If you added the path `/mcp/current` that v1.2.0 described, move its servers to `targets` of `/mcp`, remove its routes and point its clients at `/mcp`.

Older clients use the oldest version that any of the servers answers with. A server that knows only 2025-06-18, for example, sets that version for all of them. A server that refuses requests of that version, because it knows only a newer one, is then left out for older clients until you upgrade the other server.

A server that treats an empty `_meta` object as a sign of 2026-07-28, as the protocol's own reference server does, refuses older clients, because agentgateway adds one to every request. Servers built with the official Python and TypeScript libraries do not.

Servers built with the current official Python and TypeScript libraries support both. Servers that hand out session IDs work: agentgateway opens a session with the server for each request and never passes the ID to the client. A server that keeps something in a session between requests, such as a login or an open document, does not keep it here. The older HTTP+SSE transport is not supported.

What else to expect:

- **One request at a time.** A JSON array of requests, which 2025-03-26 allowed and later versions removed, is refused with 400.
- **No sessions.** The gateway hands out no session ID. A request that carries one gets 404, which tells the client to start again. `GET` and `DELETE` on `/mcp` get 405.
- **Tools only.** Lists of prompts and resources are empty. Any other method gets the JSON-RPC error -32601, "Method not found", and reaches no server.
- **Notifications are accepted and not passed on,** so cancelling a call stops the client from waiting but does not stop the tool.
- **Questions from a tool.** A tool can ask the person for more input during a call on 2026-07-28 only. On older versions the server is told that the client cannot answer, and the call ends with the server's error.
- **A handshake may come before the check.** When an older client calls a tool, agentgateway sends `initialize` to that tool's server, with the credential that server always gets, before it asks the companion. With token exchange, that credential is issued for the caller. The call itself, with its arguments, is sent only if it is allowed. When an older client lists tools, the audit log has an extra `initialize` record.
- **A call to a failed server may be missing from the audit log.** This happens to clients of older versions when a server is stopped or answers its `initialize` with an error. The companion is then not asked, so there is no decision to record. No tool ran, and the caller gets an error that names the server. agentgateway's own log has the attempt on a `tool-calls` route as a failed `initialize`, with the time, the error and, for a caller with a token, the user (`jwt.sub`). It does not name the server or the tool. Clients of 2026-07-28 are recorded as usual.
- **A failed server is left out.** The others keep working. See [when a server fails](#when-a-server-fails).

### Tool names

Callers see each tool under its server's name, an underscore and the tool's own name, as in `tickets_read`. This is also true on a route with one server, so names stay the same when you add a second one. Two settings belong together: `prefixMode: always` on each MCP backend makes agentgateway add the prefix, and `namesPrefixed: 'true'` in the processors' `metadata` tells the companion about it.

Without these settings, agentgateway adds the prefix only when a route has two or more servers. The companion then cannot always tell which tool a name means: when one of several servers sends its list in pages, a later page can come from that server alone, and the companion takes `tickets_read` as the server's own name. It then asks about the wrong tool, and callers miss tools that they may use.

**If you already have a route with one server:** its tools are now called `tickets_read` instead of `read`. Policies do not change, because they name the server and the tool's own name. Clients read the new names with their next list, but settings and prompts that contain a tool name need the new one. To keep the old names, leave `prefixMode` out on that route. `namesPrefixed` can stay, because the companion takes a name without the prefix as the server's own. The one exception is a server whose own tool names begin with its name and an underscore, such as a server `tickets` with a tool `tickets_read`. Its route also needs its own copy of `mcpGuardrails`, without `namesPrefixed`.

### When a server fails

The other servers keep working, and the failed one is back on the first request after it recovers. Nothing needs a restart.

| The server | Tool list | A call to its tools |
| --- | --- | --- |
| Is stopped, refuses the gateway's credential, or answers with an error, a web page or anything that is not MCP | Lists the other servers' tools at once | Fails at once with an error that names the server |
| Cannot be given a token by the identity provider | The same | The same |
| Closes the connection partway through an answer | The same | Fails at once. If the server had begun an event stream, the error is "upstream stream failed", without the server's name. The [gateway's log](../../docs/operating.md#mcp-servers-that-fail) has it |
| Accepts requests and never answers | Lists the other servers' tools after about 8 seconds. For clients of older versions, connecting and listing take about 32 | Waits until the client gives up, or 10 minutes |
| Lists more than 16 MiB of tools (`maxBufferSize`) | Lists the other servers' tools at once. The gateway's log names the server and says `body exceeded buffer limit` | Works |
| Lists a tool that breaks the protocol, for example without an `inputSchema` | **Fails for everyone on a route with that server,** with the error "upstream stream failed" ([known problem](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/232)), unless it has [routes of its own](#routes-of-its-own-for-a-server-that-causes-trouble) | Works |
| Starts an answer and then sends nothing | **Fails for everyone on a route with that server,** after 20 seconds, unless it has [routes of its own](#routes-of-its-own-for-a-server-that-causes-trouble) | Waits until the client gives up |

- **An old server can need a new connection to come back.** If it knows only an older version than a client from 2025 agreed on while the server was down, that client sees its tools again after it reconnects.
- **To find a server with a tool that breaks the protocol,** ask each server for its tool list directly, or take servers out of `targets` one at a time. agentgateway 1.8.1 does not name the server: its log says only that an upstream returned a result incompatible with `tools/list`. Everyone else's lists work again as soon as that server is out, or has [routes of its own](#routes-of-its-own-for-a-server-that-causes-trouble). Unusual definitions that keep to the protocol cost nobody the other tools.
- **Only the answer in progress is lost.** When a server fails partway through one call, or goes silent in it, tool lists and all other calls go on.
- **A server whose machine or network disappears** closes no connection. While it does not answer at all, it is like one that never answers. If it happens partway through its answer to a list, expect that list to fail after 20 seconds, like the silent one. This case was not tested.
- **A shorter list looks like a complete one.** Callers are not told that a server is missing. Administrators see it in the [metrics and alerts](../../docs/operating.md#mcp-servers-that-fail).
- **An error names the server** as a failed tool result, so an assistant can say what is wrong and go on with other tools. It says that an administrator needs to check the credential when the server answered 401 or 403. A server that reports a wrong argument with status 400 or 422 gets its own message through to clients of 2026-07-28. Clients of older versions see the server name and the status instead, with a hint that the arguments may be wrong. So does every client when the status is 404, which often comes from a proxy or web framework in place of the server.
- **When no server answers, the tool list fails** with an error, not with a request to sign in. Clients of older versions get the error when they connect.
- **A caller who may not use a failed server** is refused as usual when calling its tools. The exception is a client of an older version that calls a tool there by name: it learns that the server is failing, because agentgateway greets the server before the check. It already sent the server's name, as part of the tool's name.
- **Nothing gets past the checks.** While the companion, the policy service or the database with the audit log cannot answer, every list and call is refused, whatever the servers do. While the companion cannot answer, every request is, with status 503. The setting that leaves out a server is the backend's `failureMode`. The ones that refuse are those of `extAuthz` and the processors.

Three limits in `mcp.yaml` decide the waiting times. Each has a comment on what a higher or lower value costs:

- `requestTimeout: 8s` on `tools` is how long each server has to begin its answer. When a server never answers, a list takes that long. For clients of older versions, connecting takes that long and a list three times as long (24 seconds). The companion's check of the list comes on top. It is short unless the database is slow: a list of 3,000 tools in 6 MB took about a second or less on a CI machine, with that check and with every definition new. The gateway stops the check after 10 seconds. Common clients give up after 30 seconds, so with an older client and a server that hangs, 6 seconds are left for the checks. Some have shorter limits of their own: `claude mcp list` allows 5 seconds for tools, so it reports a failed fetch while a server hangs, although a session gets the tools. Set 4 seconds if all your servers answer quickly.
- `responseIdleTimeout: 20s` on `tools` is how long a server that began its answer may be silent.
- `requestTimeout: 600s` on `tool-calls` is how long a tool may run before it begins its answer. After that, only the client's own limit applies. The gateway cannot tell a tool that is still working from one that hangs.

A `requestTimeout` under one target's `policies.http` replaces the first and the third for that server, because the routes share their targets.

### The gateway answers discovery itself

The first request of a 2026-07-28 client is `server/discover`. If the servers answered it, one that supports only older versions would make agentgateway tell the client that none knows 2026-07-28. So would a reverse proxy that answers 404 for a stopped app. The gateway therefore answers it, in a `directResponse` entry of `mcp.yaml`, and such a server costs these clients only its own tools.

- **A valid token or key is needed.** The answer is the same for every caller. It names version 2026-07-28 and says that there are tools.
- **The audit log has no record of a `server/discover` that is answered.** A blocked key is refused here too, and recorded. A blocked person, or a key of a blocked team, can connect, but learns nothing about servers or tools. Each of their lists and calls is refused and recorded.
- **Connecting works while every server is down,** and does not wait for a server that hangs. The tool list then fails or waits as described above. While the companion is down, connecting fails with status 503.
- **Clients do not get the `instructions` that servers send** with their own answers.

### A server that goes silent

agentgateway has no limit for one server's silence, only for the whole list. A server that starts an answer and then sends nothing therefore takes everyone's tool list with it until it recovers or is removed. If it does this in its answer to the handshake (`initialize`), clients of older versions cannot connect: each attempt fails after 20 seconds, like the list. This is less likely, because the official libraries answer the handshake without waiting for the server's own code. Servers built with version 1 of the official Python and TypeScript libraries start every answer before the work is done, so they fail this way when a list hangs. Servers built with version 2 do so at most for clients of older versions.

[Operating the MCP gateway](../../docs/operating.md#mcp-servers-that-fail) describes how to find the server. If it keeps happening, give the server routes of its own, as below.

### Routes of its own for a server that causes trouble

A server that often goes silent, or lists tools that break the protocol, need not cost everyone their tools. Send its requests through routes of its own, on a listener that only agentgateway itself can reach. When it fails in either way, only its own tools are missing. A silent server then delays the list like one that never answers. Administrators see the failed server by its name in the [metrics and alerts](../../docs/operating.md#mcp-servers-that-fail). You need this only for such a server.

For the `docs` server of the example, add this at the end of `gateways`:

```yaml
  servers:
    port: 3001
    bindAddress: 127.0.0.1
    transformations: *name-method
```

and this at the end of `routes`:

```yaml
- name: docs-calls
  gateways: [servers]
  matches:
  - path: {exact: /docs}
    headers:
    - name: x-agw-plus-mcp-method
      value: {exact: tools/call}
  backends:
  - policies: *call-limit
    mcp: &docs-server
      statefulMode: stateless
      targets:
      - name: docs
        mcp: {host: http://docs:8080/mcp}
- name: docs-lists
  gateways: [servers]
  matches:
  - path: {exact: /docs}
  policies:
    timeout: {responseIdleTimeout: 8s}
  backends:
  - policies: *list-limit
    mcp: *docs-server
```

Then change the address of the `docs` target to `http://127.0.0.1:3001/docs`. The target keeps its name and its `backendAuth`. For a server with HTTPS, move `backendTLS` from the `docs` target under `servers` to the one under `docs-server`, as `policies: {backendTLS: ...}`, so that the credential leaves agentgateway only over TLS. Keep `bindAddress`: this listener has no sign-in and no checks. Every request still passes both on its way there, once, on the routes that callers use. Leave `prefixMode` out of `docs-server`, so that tools keep their names, and with them your policies and reviews. Do not share the network of agentgateway's container with other programs.

`companion::mcp` in the [behaviour tests](../../crates/behaviour-tests/README.md) runs this file against a local test issuer and two local servers. It covers each version and combination above, the official TypeScript client and server libraries, the exchange and stored key, API keys, Cedar decisions, each way a server can fail in the table above, a stopped companion, policy service, database and audit log, and the admin history.

### Credentials for MCP

People and programs can use what they already have: an access token from your identity provider, or an API key.

**Tokens for the MCP URL (recommended).** The provider puts the public MCP URL in the token's audience. A token with only that audience works only for these tools. The example is set up this way.

**Tokens for a client ID or another audience.** Some providers cannot do that and name a client ID instead. List that value twice, in `audiences` of `mcpAuthentication` here and in `mcp_audiences` of the issuer in `companion.toml`. The same value can also be in the issuer's `audiences` for models, so one client works for both. A token with several audiences works for MCP if any one of them is the MCP URL or listed for MCP, whatever else it names, so naming the MCP URL does not limit a token that also names other APIs. A token that names only the model or admin API is refused for MCP unless you list that audience there. Listing an audience for MCP never opens the admin interface.

- Register a client used only for this gateway. A client ID says which application asked for the token, not what the token is for. If you list the ID of a client that other applications share, a token given to any of them also works here.
- If the provider's ID tokens have the same audience and type as its access tokens, set `mcp_required_claims` to a claim that only the access tokens have, such as `{ scope = "tools" }`. This is recommended for those providers and off by default. Without it, an ID token is accepted where an access token is expected.

**Sign-in through the gateway.** A client that starts with only the MCP address gets a 401 answer, reads the resource metadata, and signs in with the provider. With a provider that supports [what MCP clients expect](../../docs/design.md#sign-in-and-discovery), such as Keycloak, leave out `provider` and `clientId`. Clients then sign in with the provider directly. Give each client the ID of a client you registered with the provider, or let clients register themselves if the provider allows it.

Clients ask for the scopes in `resourceMetadata.scopes_supported`. Many also ask for `offline_access` when the provider advertises it, so that people do not have to sign in again often. Allow the scopes you list, and `offline_access`, for the registered client and its users, or the provider refuses the sign-in.

For a provider that lacks what clients expect, set one or both of these under `mcpAuthentication`, and the gateway itself becomes the address where clients start sign-in:

- `provider` for a provider that agentgateway adapts to: `auth0`, `authentik`, `descope`, `entra`, `keycloak` or `okta`, written as `provider: {entra: {}}`. With Auth0 and Okta, agentgateway asks for the first entry of `audiences`, so put the audience your provider knows first.
- `clientId` for a client you registered with the provider. The gateway gives this ID to every MCP client that asks to register, so the provider needs no registration for each one. Register the redirect addresses of your MCP clients with it.

Do not set either for a provider that names itself in its sign-in answers with the `iss` parameter, as Keycloak does. The gateway gives clients its own address as the issuer, and a client that checks the parameter, such as the official Python library, stops with an "iss mismatch" error when the provider's answer names another. The provider's metadata shows this as `authorization_response_iss_parameter_supported: true`.

The route's matches open four addresses for this, each with one method, that answer without a token: the provider's sign-in metadata, `/authorize` and `/token` (used for Entra ID), and `/client-registration`. Without `clientId`, the last one passes each registration to the issuer's own registration address, `<issuer>/clients-registrations/openid-connect` unless `provider` names another, so the issuer's policy decides who may register. An issuer that trusts registrations by network address sees the gateway's address, not the client's. If you do not want that, remove the match that ends in `/client-registration`.

**API keys.** For programs and clients that cannot sign in. An administrator creates the key in the companion with [the admin API](../../crates/companion/README.md#api-keys), and allows it to use tools (`tool_access`). The gateway files hold no keys. The client sends `x-api-key: <key>` to the same MCP address. A key lasts until it expires or is revoked, unlike an access token, so prefer sign-in for people.

- **Permissions.** The key is a caller of its own, `key:<name>`. Policies can permit it by that ID or by its team, an administrator can block it, and the audit log records it. [mcp.cedar](../cedar/policies/mcp.cedar) shows both kinds of policy.
- **Refusals.** A key that is unknown, revoked or expired gets 401. A key that is blocked or has no tool access gets 403 and an error that says so. Revoking or blocking a key, or taking away its tool access, works at every companion instance within about a second.
- **Servers.** Keys and people use the same list of servers. A server with token exchange needs a person's token to exchange, so its entry has `condition: jwt != null` and callers with a key do not see it.
- **One credential.** A request with both a token and a key is refused with 401. Neither ever reaches a server.
- **Without an identity provider,** keys alone work. A comment on `mcpAuthentication` in [mcp.yaml](mcp.yaml) says what to remove. Clients can then also send the key as `Authorization: Bearer <key>`. A [command makes the first admin key](../../crates/companion/README.md#signing-in-with-an-api-key), and that key can create the others.

## Rules for editing this file

Nothing checks this file before agentgateway loads it, so review every edit against these rules.
Each keeps a request from getting around the companion service's checks:

- Every gateway and model server keeps its check, sent to the [check relay](#the-check-relay)
  (`127.0.0.1:9001`) and never straight to an instance, with no decision cache, `failureMode` left out or set to `deny`, and an
  explicit `requestTimeout`, so that a companion that does not answer gets the request refused. The
  example allows each check 2 seconds. A check waits until its audit record is saved, so a much
  shorter limit refuses permitted requests with 403 whenever the database is slow for a moment. A
  longer one makes people wait longer for the refusal when the companion hangs: here 2 seconds at the
  gateway check. If only a server check hangs, its 2 seconds come after the time already spent on the
  gateway check and on model servers that failed before it. For live voice, the companion does both
  checks in one call, so they share 2 seconds.
- `jwtAuth` stays in `optional` mode and reads `Authorization: Bearer`, and no listener has an
  `apiKey` policy: the companion service checks keys.
- `frontendPolicies.http.maxBufferSize` stays written out, so the gateway check sees each body it
  needs.
- The admin address stays on loopback.
- Model listeners carry no MCP or A2A settings, and no logging, tracing, or metrics expression
  reads a tool call's arguments or result, or a request or response body.
- The caller's own token is never forwarded (`backendAuth.passthrough`), and a stored key is read
  from a file and sent to an MCP server only over verified HTTPS.
- Each check's `context` is exactly `{check: gateway}` on a gateway check or `{server: <label>}`
  on a server check; otherwise a server check can be taken for a gateway check, which skips
  budgets.
- Check metadata holds only the model entry and, on a gateway check, `agw-plus-token` and
  `agw-plus-token-type`, taken from agentgateway's own verification, or, on a server check,
  `agw-plus-identity: "extauthz.identity"`. The gateway check's model entry is
  the `bodyTooLarge` expression; a server check's is `llm.requestModel` (or the KServe path), never
  the routed group header.
- The gateway check's model entry also passes the image options (`size`, `quality`, `n`) for
  image generation and the `input` for speech, as the example does; without them those requests
  are refused with 400.
- The conditional upload check applies only to callers with a verified token, or a value in
  `x-api-key` or `Authorization: Bearer` that starts with `agwp_`,
  sending a `multipart/form-data` body to `/v1/audio/transcriptions` or `/v1/images/edits`, as the
  example's condition does; anonymous uploads must not reach the companion with their raw body.
  It sets `includeRequestBody.maxRequestBytes` equal to `maxBufferSize`
  (at most 16 MiB), `packAsBytes: true` and `allowPartialMessage: false`, uses the same protocol and policies (such as `requestTimeout`) as the fallback, and is
  followed by an unconditional fallback check that sends no body.
- Model listeners use only `ai` backends and the companion's `service` backend (for the
  exact-path routes): no `dynamic` or `internal` backends, named backends, other services,
  `requestMirror`, gateway `listeners`, TCP or TLS protocols, or top-level sections other than
  `config`, `frontendPolicies`, `gateways`, `routes`, and the `services` and `workloads` that
  describe the companion instances.
- If [live voice](../../crates/companion/README.md#live-voice) is enabled, the private voice
  gateway binds only to the companion network and serves only the fixed TLS backend on the
  realtime path. No caller can connect to it directly.
- The check relay keeps `bindAddress: 127.0.0.1`, carries only the
  `check-relay` route, which sends to the companion service and nothing else, has no sign-in,
  checks, or other policies, and retries only failed connections (`codes: []`). No route of the
  model gateway leads to it, and the companion `service` lists only companion instances.
- The access log export keeps the filter that leaves out the check relay's requests.
- `preserveToken` stays off on every `jwtAuth` and on `mcpAuthentication`.
- The model gateway's `jwtAuth.audiences` is written out, non-empty, and limited to the companion's
  `model_resource` and its issuer aliases, so the gateway refuses exchanged tokens.
- No environment references such as `${NAME}`: agentgateway replaces them before reading the file.
- The access log keeps the fields the companion service charges from: `agw_plus.request_id` and
  the added `agw_plus.llm.*` usage fields. The gateway check's model entry keeps the input of a
  speech request, the size, quality and number of images of a generation, and the service tier
  the body asks for: the companion service charges them, as agentgateway never reports them.

## How it is tested

The behaviour test `examples::example_configuration_loads_and_refuses_unchecked_requests` in
[`crates/behaviour-tests`](../../crates/behaviour-tests/README.md) starts the pinned image with
this file, changing only the signing key address to the test's fake token issuer, and leaves the
companion service unreachable. It checks that the gateway becomes ready with no warnings or errors
in its log; that a request with no credential is refused with 403 (the gateway check cannot be
made); that a request with an API key is refused the same way; that an invalid token in
`Authorization` is refused with 401 by sign-in; and that a chat request with a
valid access token is refused with 403 and reaches no model group route.

The behaviour test `check_relay::an_instance_restarting_under_steady_traffic_refuses_no_request`
takes the check relay's gateway, route, and companion service from this file, with two fake
companion instances, and checks that stopping and restarting each instance in turn under steady
traffic refuses no request and checks each request once. The Compose stack test
`rolling::a_rolling_restart_refuses_no_request` does the same with the whole stack.


## Token exchange destinations

Send each exchange to the issuer's exact token endpoint, copied from the provider's discovery document. The endpoint must be the right one for every issuer whose tokens can reach the route: for a top-level route shared by several gateways, every issuer of every gateway; for a route local to one gateway, that gateway's issuers. Set `host` to an HTTPS origin, or use `host:port` with `policies.backendTLS`. Custom certificate roots are allowed, as long as certificate and hostname verification stay enabled. The local example uses HTTP on its private network.

Use only `backendTLS`, `http`, and `tcp` connection policies on an exchange: a policy that rewrites the request, adds another authentication step, or routes through a tunnel changes where the caller's token goes. If you set `backendTLS.hostname` or `subjectAltNames`, each name must match the endpoint host.

Set `subjectToken.source.expression` to `jwt.rawToken.unredacted()`, and request a single upstream audience outside the sign-in audiences of every gateway that trusts the same issuer, and outside the companion's admin URL and its issuer-specific admin audiences (`admin.resource` and `audiences` under `admin.issuers`): a token issued for one of those would satisfy the admin interface's audience check. Because a resource URI alone cannot establish which audience a provider will issue, leave `resources` empty and keep subject and target overrides and `grant_type` out of `additionalParams`. Other provider parameters can stay.

Route-level `jwtAuth` can stay if it preserves the verified identity for exchange: each of its providers uses an issuer the gateway's sign-in also accepts, sets a non-empty `audiences` list that excludes the exchange target, is not in `permissive` mode, and does not override where the token is read from. Leave `preserveToken` off, and read individual claims such as `jwt.sub`. Use full token access only for the exchange subject and the companion's identity metadata.

For optional sign-in, use `jwt != null` or `null != jwt`. For a fixed claim, use a name like `jwt['team-id']` or `jwt['https://example.org/team']`.
