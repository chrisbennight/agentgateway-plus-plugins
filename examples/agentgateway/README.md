# Example agentgateway configuration

**Not for production as it stands.** Host names are placeholders for the example services, the API
key entry is a placeholder, and all traffic is plain HTTP.

[`config.yaml`](config.yaml) is a configuration for the agentgateway release pinned in
[`deploy/agentgateway.image`](../../deploy/agentgateway.image) (v1.8.1). It follows the design in
[`docs/design.md`](../../docs/design.md) ("How a request flows" and "Sending each model to its own
server group"), and every setting the project relies on is explained by a comment.

## Structure

- **Sign-in at the gateway** (`gateways.default`), before any route is chosen: `jwtAuth` in
  `optional` mode for the example Keycloak issuer, reading `Authorization: Bearer <token>`, then
  `apiKey` in `optional` mode reading only the `x-api-key` header, with keys written as `keyHash`
  and a `team` in their metadata. An invalid token or an unknown key is refused with 401, also
  when sent in the other's header. Callers with an API key send `x-api-key: <key>` (for example,
  as a default header in an OpenAI client; Anthropic clients send it already).
- **The gateway check** (`gateways.default.extAuthz`) to the companion service, with a 600 ms
  timeout. Individual server checks use 300 ms. Multipart transcription and image editing send the full upload up to 16 MiB. Speech sends the input
  text in metadata for counting. Both conditions use the default failure mode (refuse), and no decision cache. Its metadata carries the
  model (`json(request.body).model`, or a mark that the body is over the size limit) and the caller's identity in three entries:
  `agw-plus-token` (verified claims), `agw-plus-token-type` (the token's `typ` header), and
  `agw-plus-key` (API key metadata). The companion service refuses requests without a verified
  access token or a key with a team, and requests with both a token and a key, and answers with `x-agw-plus-model-group`, `x-agw-plus-model` (the model it routed on, which each server check compares with the model agentgateway parsed), and
  `x-agw-plus-request-id`.
- **Exact-path routes** for `/v1/realtime` (authorized WebSocket relay), `/v1/models`, `/models`, `/v2`, `/v2/health/live`, and
  `/v2/health/ready` to the companion service.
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
  the path for KServe), and the same three identity entries. The `premium` group and each KServe
  group exchange the caller's token for one addressed to that group (`jwt.rawToken.unredacted()`,
  one audience per group); the `general` group gets no token. Those two routes also carry a
  `transformations` policy that turns a failed exchange into a JSON error saying whether the
  identity provider refused it or could not be reached. See [Configure token exchange with
  Keycloak](../keycloak/README.md#configure-token-exchange-with-keycloak).
- **Other settings:** `frontendPolicies.http.maxBufferSize` (16 MiB), the general request body size
  limit: the gateway check sees the model in every accepted body, and a larger body is refused
  with 413; access log export over OpenTelemetry, which carries the cost,
  token counts, `jwt.sub`, and the route (which names the model group of an allowed request) by
  default, plus `agw_plus.request_id` and an API key's name and team (`agw_plus.api_key.name`,
  `agw_plus.api_key.team`);
  `config.standardAttributes.user`; our price list's token prices in `config.modelCatalog`, keyed
  by provider and model, exactly as in [`examples/companion/prices.toml`](../companion/prices.toml), each with tiers
  that replace agentgateway's built-in price tiers;
  the admin port bound to the container's loopback address; `config.session.key:
  disabled`. MCP and A2A are not configured. [Paths around the checks](../../docs/design.md#paths-around-the-checks)
  lists every way into the deployment and what stops it.

The model groups match the example Cedar policies in [`examples/cedar`](../cedar/README.md).

## Things to know

- **Dollar signs.** agentgateway replaces environment variable references written with a dollar
  sign anywhere in the file, comments included, and refuses to start if one is not set. The
  commands for making an API key are therefore here rather than in the file.
- **Keycloak must be up first.** agentgateway fetches the signing keys when it starts and exits
  if it cannot.
- **New signing keys take up to 15 minutes.** agentgateway fetches Keycloak's keys again every
  15 minutes, so a key rotated at Keycloak is picked up without a restart but not at once.
  [Signing keys and rotation](../keycloak/README.md#signing-keys-and-rotation) describes how to
  rotate without refusing anyone and how to shorten the wait.
- **API keys and token exchange.** API-key callers have no token to exchange, so they cannot use
  a group with token exchange: the example Cedar rules refuse them the KServe model (403), and an
  API key whose team may use the premium model gets 400 `invalid request` from agentgateway when
  it tries the exchange.

## Making an API key entry

```sh
key="$(openssl rand -hex 32)"
printf '%s' "$key" | sha256sum    # on macOS: shasum -a 256
```

Write the digest as `keyHash: sha256:<digest>` with the key's `team` (and a `name`) in its
metadata. Give the key itself to its owner through a secret store; it is never written in the
configuration.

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

## MCP listener

Use [mcp.yaml](mcp.yaml) to serve tools on a dedicated agentgateway instance alongside the model gateway. The default Compose stack serves models only. Keep both gateways on the private network with the same companion service. Expose the MCP listener through your HTTPS proxy at `https://mcp.example.test/mcp`. Forward `/mcp` and `/.well-known/oauth-protected-resource/mcp` without rewriting either path. Keep the admin interface private.

To check the example, copy [companion.toml](../companion/companion.toml) to `companion-mcp.toml` in the repository root. Uncomment the three lines from `# mcp_resource` through `# issuer` under `[sign_in]`. This enables the MCP URL and its example issuer without changing the model or admin audiences.

```sh
cargo run --locked -p gateway-config-check -- \
  --companion-config companion-mcp.toml --internal-mcp-target docs \
  --token-endpoint https://identity.example.test https://identity.example.test/token \
  --output approved-mcp.yaml examples/agentgateway/mcp.yaml
```

Run the companion with that same TOML file. Pass the same `--companion-config` flag when checking the model gateway so exchanges on either listener exclude all three APIs and their issuer-specific aliases. Start the MCP gateway only with the approved copy after a successful check.

When checking both listeners, list each model audience other than the model resource under the matching issuer in `sign_in.issuers`. Set `policy.kind` to `cedar`. If token exchange uses a client secret, supply it through `clientAuth.clientSecret.file`.

For MCP sign-in, fetch public signing keys over HTTPS without credentials in the URL or mount a trusted key set using `jwks.file`. If a private issuer serves keys only over HTTP, mount the key set and update it when the issuer rotates its keys. Other local users can read the approved configuration. The checker refuses `client_secret`, `client_assertion` and `actor_token` in `additionalParams` before publishing the file. This exchange profile uses no separate actor token. The pinned gateway accepts expressions in `additionalParams` and has no file source for an actor token there.

Before deploying, replace the public MCP URL in the companion and gateway configs, the issuer, its signing key and token endpoints, the two upstream addresses, and the exchange audience. Register the clients with the provider. The example expects the issuer to accept an exchange for `docs-audience`. The default Keycloak demo does not configure this setup. Mount the certificate bundle and stored key for `tickets` as read-only files at the paths in the example. Keep TLS verification enabled.

Targets default to external. Pass `--internal-mcp-target NAME` once for each trusted internal server allowed to use HTTP for exchanged tokens. External servers and any server receiving a stored key require verified HTTPS. Give each target a unique name using lowercase letters, digits, dots, or hyphens. Keep the default tool prefixes. The checker supports one route with the exact paths above, the [stateless transport rule](mcp-transport.cel), and the companion as its only remote processor. Cedar decides which tools callers can see and use. Review new and changed definitions in the admin interface before using them.

Clients must use protocol `2026-07-28` without sessions. The example advertises that version in the protected resource metadata. Omit `config.session.key` or set it to `disabled` on the dedicated listener. The pinned gateway does not initialize older upstream servers that require sessions on this route. Use Streamable HTTP servers that accept stateless discovery and calls. The `cedar_decides_every_mcp_tool_call_through_the_companion` integration test runs the checked example against a local test issuer and two local servers. It verifies exchange and stored-key delivery, approvals, Cedar decisions, refusal when the companion stops, and matching admin history.

## How it is checked

The configuration check in [`crates/gateway-config-check`](../../crates/gateway-config-check/src/lib.rs)
reads this file without the network or the secret file, and refuses settings that would weaken the
checks: a missing gateway or server check, a check that does not call the companion service's
check address (`companion:9000` unless `--companion-check HOST:PORT` gives another), a failure mode
other than `deny`, a decision cache, no `jwtAuth` or one not in `optional` mode or not reading
`Authorization: Bearer`, an `apiKey` not in `optional` mode or not reading a header of its own, no
written-out `frontendPolicies.http.maxBufferSize` or a gateway check model entry other than the one
that marks a body over it, an admin address
that is not loopback, MCP or A2A settings on model listeners,
agentgateway's own MCP access rules and any logging, tracing, or metrics expression that reads an
MCP tool call's arguments or result (or the request or response body), environment
references such as `${NAME}`, which agentgateway would replace before reading the file, and
forwarding the caller's own token (`backendAuth.passthrough`), or a stored key not read from a
file (or sent to an MCP server without verified HTTPS). Given our price list (`--prices FILE`), it also
refuses a `config.modelCatalog` that does not hold exactly the list's token prices, naming each
entry that differs, so the prices agentgateway charges are the list's. The Compose stack
([`compose.yaml`](../../compose.yaml)) runs it before agentgateway, which does not start if it
fails. Given `--output FILE`, the check writes the bytes it read, unchanged, to `FILE` once every
rule passes (to a temporary file first, then renamed into place, so a reader never sees part of
it), and removes any earlier copy there before it starts checking, so a refused file leaves no
copy at all. Runs that write the same `FILE` take turns (each holds a lock on `.NAME.lock` next to
it for the whole run), so an approval cannot land after a later refusal. Writing a copy is
supported on Unix only. The stack writes that copy into a volume and agentgateway loads it, mounted read-only,
instead of this file: an edit to this file made while the stack runs reaches agentgateway only
once the check has run again and passed it, as described in
[Operating the stack](../../docs/operating.md#applying-gateway-changes). Run it by hand with

```sh
cargo run -p gateway-config-check -- \
  --token-endpoint http://keycloak:8080/realms/agw-plus \
    http://keycloak:8080/realms/agw-plus/protocol/openid-connect/token \
  --prices examples/companion/prices.toml examples/agentgateway/config.yaml
```

The behaviour test `examples::example_configuration_loads_and_refuses_unchecked_requests` in
[`crates/behaviour-tests`](../../crates/behaviour-tests/README.md) starts the pinned image with
this file, changing only the signing key address to the test's fake token issuer, and leaves the
companion service unreachable. It checks that the gateway becomes ready with no warnings or errors
in its log; that a request with no credential is refused with 403 (the gateway check cannot be
made); that an unknown API key in `x-api-key` and an invalid token in `Authorization` are each
refused with 401 by sign-in; and that a chat request with a
valid access token is refused with 403 and reaches no model group route.

It was also run by hand on 2026-12-09 next to the example Keycloak image on one Docker network:
the gateway became ready with no warnings; a real token for alice passed sign-in and was refused
with 403 on the chat and KServe paths because the companion service was not running; an unknown
key got 401.

## Token exchange destinations

For each issuer that uses token exchange, pass `--token-endpoint ISSUER URL` to the checker. Copy the exact issuer and token endpoint from the provider's discovery document. Store this public pair in your deployment settings, separate from the gateway file, because the gateway and companion settings alone do not establish which endpoint an issuer trusts. The checker runs offline, so startup does not depend on discovery. Compose supplies the example pair. If you change providers, update the checker command in Compose and the corresponding gateway settings together. Omit this option when no route exchanges tokens.

Each exchange must match the approved endpoint for every issuer that can serve the route. Shared routes check all gateways, while local routes check their own gateway. Issuer paths may contain percent escapes. Use the approved host, port, and exact path. Set `host` to an HTTPS origin, or use `host:port` with `policies.backendTLS`. Custom certificate roots are allowed, as long as certificate and hostname verification stay enabled. The local example uses HTTP on its private network. The checker only verifies direct destinations and cannot resolve service or backend references.

Use only `backendTLS`, `http`, and `tcp` connection policies on an exchange. The checker cannot verify a direct exchange if a policy rewrites the request, adds another authentication step, or routes through a tunnel. If you set `backendTLS.hostname` or `subjectAltNames`, each name must match the approved endpoint host. The checker does not support `spiffe` because it has no mapping from an approved host to a workload identity.

Set `subjectToken.source.expression` to `jwt.rawToken.unredacted()`, and request a single upstream audience outside the sign-in audiences of every gateway that trusts the same issuer. Because a resource URI alone cannot establish which audience a provider will issue, leave `resources` empty and keep subject and target overrides out of `additionalParams`. Other provider parameters can stay. The checker validates the request, while the provider controls the issued token.

Route-level `jwtAuth` can stay if it preserves the verified identity for exchange. Leave `preserveToken` off, and read individual claims such as `jwt.sub`. The checker inspects known expression fields for the pinned gateway version and reserves full token access for the verified exchange subject and fixed companion identity metadata. This text check does not evaluate expressions or prove what arbitrary code will do.

For optional sign-in, use `jwt != null` or `null != jwt`. For a fixed claim, use a name like `jwt['team-id']` or `jwt['https://example.org/team']`. The checker rejects computed and escaped keys because it cannot verify their names without evaluating them.
