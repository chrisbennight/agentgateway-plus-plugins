# Example agentgateway configuration

**Not for production as it stands.** Host names are placeholders for the example services, the API
key entry is a placeholder, and all traffic is plain HTTP.

[`config.yaml`](config.yaml) is a configuration for the agentgateway release pinned in
[`deploy/agentgateway.image`](../../deploy/agentgateway.image) (v1.8.1) with every setting this
project relies on, each explained by a comment:

- strict `jwtAuth` for the example Keycloak issuer, and the token type rule (`at+jwt`);
- route-level and backend-level `extAuthz` to the companion service, with `failureMode: deny`,
  `requestTimeout: 300ms`, and no decision cache;
- a fixed server label on each server's check, and the requested model or API key metadata sent
  with the checks;
- `config.standardAttributes.user`, custom prices in `config.modelCatalog`, and access log export
  over OpenTelemetry with the field `agw_plus.request_id`;
- exact-path routes for `/v1/models` and `/models` to the companion service;
- a chat server group with a fallback group, an embeddings server, and a pair of KServe server
  groups configured as `ai` providers that pass requests through, each exchanging the caller's
  token for its own audience;
- static API keys written as `keyHash`, on their own routes;
- the admin port bound to the container's loopback address. MCP and A2A are not configured.

## What the configuration cannot express

- **Choosing servers by model name.** Route matches see only the path, method, headers, and query
  parameters, not the model named in the request body, and the `llm.models` section cannot carry
  the check before each server attempt. So all chat models share one route and one server group
  pair, and the companion service decides per model from the model name its check receives.
- **One route for both access tokens and API keys.** A route with strict `jwtAuth` refuses API
  keys, and the other way round. API keys therefore start with `agwp_`, and routes that match
  `Authorization: Bearer agwp_...` check API keys while all other requests get the access token
  routes. API-key routes do not include KServe, because API-key callers have no token to exchange.
- **Dollar signs in comments.** agentgateway replaces environment variable references written with
  a dollar sign anywhere in the file, comments included, and refuses to start if one is not set.
  The commands for making an API key are therefore here rather than in the file.

## Making an API key entry

```sh
key="agwp_$(openssl rand -hex 32)"
printf '%s' "$key" | sha256sum    # on macOS: shasum -a 256
```

Write the digest as `keyHash: sha256:<digest>` with the key's `team` (and a `name`) in its
metadata, in both API key routes. Give the key itself to its owner through a secret store; it is
never written in the configuration.

## Running it

The file expects the services under the placeholder names, and reads the token exchange client
secret from `/etc/agentgateway/secrets/keycloak-client-secret` (for the example realm, the demo
value `demo-gateway-secret-change-me`):

```sh
docker run --rm -p 127.0.0.1:3000:3000 -p 127.0.0.1:15021:15021 \
  -v "$PWD/examples/agentgateway/config.yaml:/etc/agentgateway/config.yaml:ro" \
  -v "<directory holding keycloak-client-secret>:/etc/agentgateway/secrets:ro" \
  "$(cat deploy/agentgateway.image)" --file /etc/agentgateway/config.yaml
```

Readiness is `GET /healthz/ready` on port 15021. agentgateway fetches Keycloak's signing keys when
it starts and exits if it cannot, so Keycloak must be healthy first. Other upstreams may be down:
requests whose check cannot reach the companion service are refused with 403.

## How it is checked

The behaviour test `examples::example_configuration_loads_and_refuses_unchecked_requests` in
[`crates/behaviour-tests`](../../crates/behaviour-tests/README.md) starts the pinned image with
this file, changing only the signing key address to the test's fake token issuer. It checks that
the gateway becomes ready with no warnings or errors in its log, that a request without a token
gets 401, that a valid access token is refused with 403 because the companion service cannot be
reached, and that an unknown `agwp_` key is refused (401) by the API key route.

It was also run by hand on 2026-12-08 next to the example Keycloak image on one Docker network:
the gateway became ready with no warnings, and a real token for alice passed the token checks on
the chat, model list, and KServe routes and was then refused (403) because the companion service
was not running.
