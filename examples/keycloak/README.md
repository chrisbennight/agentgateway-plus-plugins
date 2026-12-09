# Example identity provider: Keycloak

**Not for production.** This runs Keycloak 26.8.2 in development mode with its built-in file
database, and imports a realm whose user passwords and client secret are published in this
repository. Change every password and secret before using any part of it elsewhere.

It gives the examples an OAuth identity provider that needs no external account: demo users sign
in with a password and get access tokens that agentgateway checks, and the gateway exchanges those
tokens for tokens addressed to each KServe server group.

## Files

- [`agw-plus-realm.json`](agw-plus-realm.json): the realm `agw-plus`, imported at startup.
- [`Dockerfile`](Dockerfile): Keycloak pinned by digest, with the realm and a health check.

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

Team and organization are user attributes that only administrators can see or change, so users
cannot move themselves to another team. The `researcher` role is a client role of
`agw-plus-gateway`. With the example Cedar policies, everyone may use the general models, only
alice and bob (team ml-platform) may use the expensive model, and only alice and carol
(researchers) may run the KServe model.

### Access tokens

Tokens are signed JWTs with the header `typ: at+jwt` (RFC 9068). Keycloak sets this type when a
client enables the setting "Use "at+jwt" as access token header type" (client attribute
`access.token.header.type.rfc9068`); both clients below enable it. The companion service accepts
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

### Clients

| Client | Kind | Purpose |
|---|---|---|
| `agw-plus-demo-cli` | public | **Demo only.** Lets the demo users get tokens with a user name and password (the password grant, which is deprecated and must not be enabled in production). Its tokens include `agw-plus-gateway` in `aud` through the client scope `agw-plus-gateway-audience`. |
| `agw-plus-gateway` | confidential | agentgateway itself. Standard Token Exchange (RFC 8693) is enabled. Demo secret: `demo-gateway-secret-change-me`. |
| `kserve-fraud-primary`, `kserve-fraud-fallback` | confidential, no flows | Exist only to be token audiences, one per KServe server group. |

### Token exchange

agentgateway exchanges the caller's token at the token endpoint, authenticating as
`agw-plus-gateway`, with `audience=kserve-fraud-primary` (or `-fallback`). Keycloak's standard
token exchange works like this:

- The caller's token must already name the gateway client in `aud`. Here the demo client adds it
  through a client scope; in production, every client whose tokens the gateway accepts needs the
  same audience.
- The audiences the new token can have come from the gateway client's own client scopes:
  `kserve-fraud-primary-audience` and `kserve-fraud-fallback-audience`, one per model server group.
  The `audience` parameter only narrows the token to one of them; asking for any other audience
  fails with `Requested audience not available`.

Checked on 2026-12-08: exchanging alice's token with `audience=kserve-fraud-primary` gave a token
with `aud: kserve-fraud-primary`, `azp: agw-plus-gateway`, alice's `sub`, and `typ: at+jwt`;
asking for `agw-plus-demo-cli` was refused.

### Signing keys and rotation

The realm has one RSA signing key provider, `rsa-signing-1`. agentgateway reads the key set from
`http://keycloak:8080/realms/agw-plus/protocol/openid-connect/certs` and refreshes it every 15
minutes: Keycloak answers with `Cache-Control: no-cache` and no `Expires` header, so agentgateway
keeps its default (checked on 2026-12-09). To rotate, add a second `rsa-generated` key provider with a higher priority
(in the admin console: Realm settings, Keys, Providers): new tokens are signed with the new key
while the old key stays published, so tokens already issued keep working. Once they have expired
(5 minutes here) and the gateway has refreshed its key set, disable or delete the old provider.
