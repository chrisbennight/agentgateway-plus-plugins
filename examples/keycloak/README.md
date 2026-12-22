# Example identity provider: Keycloak

**Not for production.** This runs Keycloak 26.8.2 in development mode with its built-in file
database, and imports a realm whose user passwords and client secret are published in this
repository. Change every password and secret before using any part of it elsewhere.

It gives the examples an OAuth identity provider that needs no external account: demo users sign
in with a password and get access tokens that agentgateway checks, and the gateway exchanges those
tokens for tokens addressed to each server group that needs the caller's identity (the premium chat
group and the KServe groups). [Configure token exchange with
Keycloak](#configure-token-exchange-with-keycloak) explains how to set this up for your own groups.

For other providers, see [Identity provider requirements](../../docs/design.md#identity-provider-requirements). The [registered MCP clients](../clients/README.md#registered-mcp-clients) require separate registrations. The password grant used here is only a local demo shortcut.

## Files

- [`agw-plus-realm.json`](agw-plus-realm.json): the realm `agw-plus`, imported at startup.
- [`agw-plus-tools-realm.json`](agw-plus-tools-realm.json): the realm `agw-plus-tools`, for signing
  in to the [MCP demo](../mcp/README.md). Its address is `http://127.0.0.1:8080`, so that programs
  on your computer can sign in without a change to the hosts file. The rest of this page is about
  the realm `agw-plus`.
- [`Dockerfile`](Dockerfile): Keycloak pinned by digest, with both realms and a health check.

## Run it

```sh
docker build -f examples/keycloak/Dockerfile -t agw-plus-keycloak .
docker network create agw-plus-example   # once; the gateway example joins the same network
docker run --rm --name keycloak --network agw-plus-example -p 127.0.0.1:8080:8080 agw-plus-keycloak
```

The container reports healthy once `/health/ready` on the management port (9000) answers 200;
`docker inspect --format '{{.State.Health.Status}}' <container>` shows it. Startup takes about 30
seconds. No administrator account is created. To use the admin console for a demo, add
`-e KC_BOOTSTRAP_ADMIN_USERNAME=admin -e KC_BOOTSTRAP_ADMIN_PASSWORD=<a password you choose>`.

The image sets `KC_HOSTNAME=http://keycloak:8080`, so every token's issuer is
`http://keycloak:8080/realms/agw-plus` however it was requested; that is the address the gateway
uses inside Docker. Set `KC_HOSTNAME` to change it.

Get an access token for a demo user:

```sh
curl -s http://127.0.0.1:8080/realms/agw-plus/protocol/openid-connect/token \
  -d grant_type=password -d client_id=agw-plus-demo-cli \
  -d username=alice -d password=alice-demo-password
```

## What the realm contains

### Demo users

| User | Password | `team` | `organization` | `roles` |
|---|---|---|---|---|
| alice | `alice-demo-password` | ml-platform | acme | researcher |
| bob | `bob-demo-password` | ml-platform | acme | (none) |
| carol | `carol-demo-password` | support | globex | researcher |
| dave | `dave-demo-password` | support | globex | (none) |
| erin | `erin-demo-password` | (none) | (none) | gateway-admin |
| frank | `frank-demo-password` | (none) | (none) | gateway-viewer |

Team and organization are user attributes that only administrators can see or change, so users
cannot move themselves to another team. The `researcher`, `gateway-admin`, and `gateway-viewer`
roles are client roles of `agw-plus-gateway`, as is `gateway-agent`, held by the [demo agent](#demo-agent). In the companion service's example settings,
`gateway-admin` grants the admin role in its admin interface and `gateway-viewer` the viewer role
(read only); erin and frank are admins only, with no team. With the example Cedar policies, everyone may use the general models, only
alice and bob (team ml-platform) may use the expensive model, and only alice and carol
(researchers) may run the KServe model.

### Access tokens

Tokens are signed JWTs with the header `typ: at+jwt` (RFC 9068). Keycloak sets this type when a
client enables the setting "Use "at+jwt" as access token header type" (client attribute
`access.token.header.type.rfc9068`); both demo sign-in clients and the gateway enable it. The companion service accepts
only access tokens, recognized by that header: by default the types `at+jwt` and
`application/at+jwt`, and a token of any other type (Keycloak's default is `JWT`) is refused with
401. The accepted types are set per identity provider (`sign_in.issuers` in the companion
service's settings), so a provider that never sets the type can be configured to accept tokens
without one.

Claims, from the client scope `agw-plus-identity`: `iss`, `sub`, `aud`, `azp`, `exp`, `iat`,
`preferred_username`, `team`, `organization`, and `roles` (a list, left out when the user has no
role). The realm defines only its own client scopes, so tokens carry nothing else, such as email
addresses.

Checked on 2026-12-08 against this image: alice's token had header
`{"alg": "RS256", "typ": "at+jwt", "kid": ...}` and the claims above, with
`aud: agw-plus-gateway`.

### Separate API audiences

Use `agw-plus-demo-cli` for model calls. For the admin page or API, change the sign-in
command above to use `client_id=agw-plus-admin-cli`. A role alone cannot make a model
token valid for admin. The example admin client uses the same demo-only password grant.

To upgrade an existing realm, add the `agw-plus-admin-audience` client scope with an
Audience mapper whose **Included Custom Audience** is the public admin URL
(`http://127.0.0.1:9200` locally). Give the new admin client that default scope and
`agw-plus-identity`. Enable the `at+jwt` header. Keep the gateway audience scope only
on the model client. Remove the old shared audience from the companion's admin issuer
and configure the [resource URLs and aliases](../../docs/design.md#token-audiences).
Request fresh tokens. Existing model tokens will no longer work for admin.

Keycloak requires the requesting client ID for exchange, so the model API also accepts
`agw-plus-gateway`. Keep using `audience` for the downstream client IDs. Both `audience`
and `resource` are defined by [RFC 8693](https://www.rfc-editor.org/rfc/rfc8693#section-2.1).

### Clients

| Client | Kind | Purpose |
|---|---|---|
| `agw-plus-admin-cli` | public | **Demo only.** Issues admin tokens through the `agw-plus-admin-audience` scope. |
| `agw-plus-dashboard` | confidential | The companion service's browser sign-in to its admin interface: the authorization code flow with PKCE (S256), returning to `http://127.0.0.1:9200/auth/callback`, and after signing out to `http://127.0.0.1:9200/auth/signed-out`. Its ID tokens carry `sub`, `roles`, `team` and `organization` through the client scope `agw-plus-dashboard-identity`. Demo secret: `demo-dashboard-secret-change-me`. |
| `agw-plus-demo-agent` | confidential, client credentials | The demo agent (see [Demo agent](#demo-agent)). Demo secret: `demo-agent-secret-change-me`. |
| `agw-plus-demo-cli` | public | **Demo only.** Lets the demo users get tokens with a user name and password (the password grant, which is deprecated and must not be enabled in production). Its tokens include `agw-plus-gateway` in `aud` through the client scope `agw-plus-gateway-audience`. |
| `agw-plus-gateway` | confidential | agentgateway itself. Standard Token Exchange (RFC 8693) is enabled. Demo secret: `demo-gateway-secret-change-me`. |
| `premium`, `kserve-fraud-primary`, `kserve-fraud-fallback` | confidential, no flows | Exist only to be token audiences, one per server group with token exchange. |

### Demo agent

`agw-plus-demo-agent` is a program that administers the gateway through the companion service's
MCP interface as itself. It gets access tokens with the client credentials grant and its client
secret; no person signs in. Its service account (`service-account-agw-plus-demo-agent`) holds the
client role `gateway-agent` of `agw-plus-gateway`, which the companion service's example settings
map to the role `agent`, and its tokens carry the admin audience through the client scope
`agw-plus-admin-audience`. On its first request the companion records it with the default
permission sets (read, propose prices); an admin grants it more (see [Agents and the MCP
interface](../../crates/companion/README.md#agents-and-the-mcp-interface)).

```sh
curl -s http://127.0.0.1:8080/realms/agw-plus/protocol/openid-connect/token \
  -d grant_type=client_credentials -d client_id=agw-plus-demo-agent \
  -d client_secret=demo-agent-secret-change-me
```

To register another agent, add a confidential client like it with only "Service accounts roles"
enabled, give its service account the `gateway-agent` role, and keep its secret with the agent.

### Token exchange

agentgateway exchanges the caller's token at the token endpoint, authenticating as
`agw-plus-gateway`, with `audience=premium`, `audience=kserve-fraud-primary`, or
`audience=kserve-fraud-fallback`. The audiences come from the gateway client's client scopes
`premium-audience`, `kserve-fraud-primary-audience`, and `kserve-fraud-fallback-audience`, one per
server group. The next section explains each part.

Checked on 2026-12-08: exchanging alice's token with `audience=kserve-fraud-primary` gave a token
with `aud: kserve-fraud-primary`, `azp: agw-plus-gateway`, alice's `sub`, and `typ: at+jwt`;
asking for `agw-plus-demo-cli` was refused. Checked on 2026-12-09: `audience=premium` gave a token
with `aud: premium` and `azp: agw-plus-gateway`; asking for an audience the gateway client has no
scope for was answered with 400 `invalid_request` ("Requested audience not available"), and a wrong
client secret with 401 `unauthorized_client`. The end-to-end test in
[`crates/behaviour-tests/tests/compose`](../../crates/behaviour-tests/README.md#compose-stack-tests)
checks the audience and subject of the tokens the premium chat server and the KServe server receive
through the gateway. It does not check `azp`, which is an OpenID Connect ID-token claim; it checks
`client_id` (RFC 9068) or `act` (RFC 8693) when a provider issues them, and Keycloak issues neither.

### Signing keys and rotation

The realm has one RSA signing key provider, `rsa-signing-1`. agentgateway reads the key set from
`http://keycloak:8080/realms/agw-plus/protocol/openid-connect/certs` when it starts and fetches it
again every 15 minutes, without a restart. Keycloak answers the key set with
`Cache-Control: no-cache` and no `Expires` header, so agentgateway keeps its default of 15 minutes
(checked on 2026-12-09). The key rotation test below fails if Keycloak's answer changes either
header.

**How long a rotation takes to reach the gateway.** Up to 15 minutes, both for a new key and for
a removed one. Until the gateway's next fetch, it refuses tokens signed with a key it has not
seen yet, with 401, and keeps accepting tokens signed with a key Keycloak no longer publishes.
Measured on 2026-12-10 with the Compose stack (Keycloak 26.8.2, agentgateway 1.8.1): a new key
was accepted 15 minutes 1 second after it was added, and a removed key was refused 14 minutes 57
seconds after it was removed.

**Rotate without refusing anyone.** Publish the new key before Keycloak signs with it:

1. Add a second `rsa-generated` key provider with a *lower* priority than the current one (in the
   admin console: Realm settings, Keys, Providers; or `POST /admin/realms/<realm>/components`).
   Keycloak publishes its key at once but keeps signing with the current one.
2. Wait with a margin, for example 20 minutes, so that every gateway instance has fetched the
   new key. Each instance fetches the key set 15 minutes after its own last fetch, and if a fetch
   fails it keeps its old keys until a later fetch succeeds, so a Keycloak outage in this window
   makes it longer. This deployment has no way to confirm that each instance holds the new key
   (Keycloak issues no token signed with it before step 3), so the margin is the check: if
   Keycloak was unreachable from a gateway during the wait, wait again.
3. Raise the new provider's priority above the old one. New tokens are signed with the new key,
   which the gateway already holds; tokens signed with the old key keep working, because Keycloak
   still publishes it.
4. Once every token signed with the old key has expired (5 minutes in this realm), disable or
   delete the old provider. The gateway stops accepting the old key at its next fetch, up to 15
   minutes later. If the old key leaked, delete it at once and accept that window.

Adding the new provider with a higher priority straight away (as the test does) also works, but
tokens Keycloak signs with the new key are refused until the gateway's next fetch, up to 15
minutes later. Steps 1 and 3 were checked by hand on 2026-12-10: a lower-priority key was
published and not used for signing, and raising its priority made Keycloak sign with it.

**Shorten the wait.** agentgateway fetches the key set again when the answer's
`Cache-Control: max-age` runs out, but at most once a minute (tested in the behaviour tests).
Keycloak 26.8.2 sends `no-cache` instead, and the example sets nothing that changes it, so to
shorten the wait for Keycloak, put a reverse proxy in front of the key set address that replaces the answer's `Cache-Control` with,
for example, `max-age=60`, and point `jwtAuth.jwks.url` at the proxy. An identity provider that
sends `max-age` itself is followed without a proxy, down to the one-minute limit. Each fetch is
one request from each gateway instance, so a short lifetime costs the identity provider little.

The end-to-end test
[`rotation::keycloak_key_rotation_is_picked_up_without_a_restart`](../../crates/behaviour-tests/README.md#compose-stack-tests)
rotates the key in the Compose stack through the admin API and checks both steps within 16
minutes each. It runs every week in the workflow
[`key-rotation.yml`](../../.github/workflows/key-rotation.yml), which can also be started by hand.

## Configure token exchange with Keycloak

A model server group that needs to know who is calling should not receive the caller's own token:
that token is addressed to the gateway and would let the server act as the caller anywhere the
gateway accepts it. With token exchange (OAuth 2.0 Token Exchange, RFC 8693), the gateway sends
the caller's token to Keycloak and gets back a new token for that one server group: its audience
(`aud`) is the group, its subject (`sub`) is still the caller, and its authorized party (`azp`) is
the gateway. The server receives only the new token. Token exchange is set per server group, so
groups that need no identity get no token at all (sign-in at the gateway removes the caller's).

This uses Keycloak's standard token exchange (Keycloak 26.2 and later), not the older preview
feature. The realm in this directory is a working example of every step below.

### 1. The gateway's client

Create a confidential OpenID Connect client for the gateway (here `agw-plus-gateway`), with
client authentication on and every sign-in flow off. Under its Capability config, turn on
**Standard Token Exchange** (client attribute `standard.token.exchange.enabled: "true"`). Keep its
secret in a secret store and give it to agentgateway as a file (here
`/etc/agentgateway/secrets/token-exchange-client-secret`).

### 2. The caller's token must name the gateway

Keycloak exchanges only a token whose `aud` already includes the client asking for the exchange.
Give clients that need exchange a scope with an Audience mapper for the gateway client
(here `agw-plus-gateway-audience`, a default scope of `agw-plus-demo-cli`). A token naming only
the model URL passes `jwtAuth`, but Keycloak refuses exchange for premium or KServe
requests because the token lacks the gateway client ID.

### 3. One audience per server group, from a client scope

Keycloak gives an exchanged token only audiences that the gateway's client could already put in
its own tokens. The `audience` parameter of the exchange request only narrows the new token to
one of them; it cannot add a new one, and asking for any other audience fails with
`Requested audience not available`. So, for each server group:

1. Create a client that exists only to be the audience, with no flows enabled (here `premium`,
   `kserve-fraud-primary`, and `kserve-fraud-fallback`). Its client ID is the audience.
2. Create a client scope with an Audience mapper for that client, added to the access token only
   (here `premium-audience`, and so on), with "Include in token scope" off.
3. Add the scope to the gateway's client as a **default** client scope.

Without the narrowing, a token exchanged with no `audience` would be addressed to every group; the
agentgateway configuration below always asks for exactly one.

### 4. agentgateway, per server group

Each server in a group that needs the caller's identity gets a `backendAuth.oauthTokenExchange`
policy naming its group's audience (see [`examples/agentgateway/config.yaml`](../agentgateway/config.yaml),
the `premium` and `kserve-fraud-*` providers):

```yaml
policies:
  backendAuth:
    oauthTokenExchange:
      host: keycloak:8080
      path: /realms/agw-plus/protocol/openid-connect/token
      subjectToken:
        source: {expression: jwt.rawToken.unredacted()}
      audiences: [premium]
      clientAuth:
        clientId: agw-plus-gateway
        clientSecret:
          file: /etc/agentgateway/secrets/token-exchange-client-secret
        method: clientSecretBasic
```

- `subjectToken` must read `jwt.rawToken.unredacted()`: the plain `jwt.rawToken` is redacted, and
  with it agentgateway refuses every request with 400 without calling Keycloak.
- `audiences` sends the `audience` parameter, from which Keycloak chooses the new token's
  audience. Use it rather than `resources` (the `resource` parameter of RFC 8693).
- agentgateway caches each exchanged token by default, per caller token and audience, until 15
  seconds before it expires, so a server group does not cost a Keycloak call on every request.
- The server check (`extAuthz`) on the same server runs first; the exchange happens only for an
  attempt the check allowed.

### What happens when an exchange fails

A failed exchange refuses the request; agentgateway never sends the caller's token, or any other
credential, in its place, and the server receives nothing. The failed exchange is not retried,
even on a route that retries 502 answers.

By itself agentgateway answers with a terse plain-text body. The example routes with token
exchange (`group-premium` and `group-kserve-fraud` in
[`examples/agentgateway/config.yaml`](../agentgateway/config.yaml)) therefore add a
`transformations` policy that replaces only these answers with a JSON error saying what happened,
keeping agentgateway's status:

```json
{"error": {"type": "token_exchange_refused", "message": "The identity provider refused to exchange the caller's token for one addressed to this model server."}}
```

Copy that policy to every route with token exchange. What callers and operators see, tested with
agentgateway 1.8.1 in [`token_exchange`](../../crates/behaviour-tests/README.md#what-is-tested):

| What happened | Caller gets, with the example's policy | Without the policy | What the operator sees at agentgateway's default log level |
|---|---|---|---|
| Keycloak refused the exchange (a 400 answer, such as `Requested audience not available`) | 400, JSON error type `token_exchange_refused` | 400, `invalid request` | The request's log entry, with `error` `invalid request` only. Keycloak's reason is logged only at debug level, or in Keycloak's own event log. |
| Keycloak refused the gateway's own client credentials (401 or 403, such as a wrong client secret) | 500, JSON error type `token_exchange_unavailable` | 500, `backend authentication failed` | The request's log entry, with `error` naming the status Keycloak returned (`token exchange returned status 401 Unauthorized`). |
| Keycloak could not be reached, or answered with a server error | 502, JSON error type `token_exchange_unavailable` | 502, `backend authentication failed` | The request's log entry, with `error` naming the cause (`token exchange request failed: ...` for a connection failure, `token exchange returned status 503 ...` for a server error). |
| The caller has no token to exchange (an API-key caller) | 400, `invalid request` (left unchanged) | the same | The request's log entry, with `error` `invalid request`. |

How the policy tells these apart, and its limits:

- It reads the error agentgateway made for the request (`proxy.error.message`, in CEL). A failed
  exchange that Keycloak could not serve is `backend authentication failed: token exchange ...`,
  which nothing else produces. A refused exchange is only `invalid request`; the policy counts it
  as a refusal when the caller signed in with a token (`jwt.sub` is set). In agentgateway
  1.8.1's source, every other gateway-made `invalid request` for such a caller (a malformed host
  or path) is answered before a route is chosen, so it never reaches the route's policy; the only
  other cause on these routes is a configuration mistake, reading the redacted `jwt.rawToken`.
- Everything else passes unchanged: answers from model servers (including their errors and
  streamed replies), refusals from the server check, and the no-token answer. The behaviour test
  compares them with and without the policy.
- agentgateway documents its error messages as subject to change. The behaviour tests check them
  for the pinned release, so an upgrade that changes them fails the tests instead of silently
  leaving callers with the terse answers.
- It cannot go on the server (`backendAuth`) itself: agentgateway applies a server-level
  transformation only after the exchange has succeeded. The companion service cannot add detail
  either: its server check runs, and writes its audit record, before the exchange.

### Delegation (`act`)

Keycloak can add an `act` (actor) claim naming the gateway to exchanged tokens only with a preview
feature, which is off by default. The example does not use it. Keycloak's `azp` claim names the
gateway's client, but nothing in this project relies on it (see above).
