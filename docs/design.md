# Design

This project is an LLM gateway made of three parts:

- **agentgateway**, run unmodified from its signed open-source release image, pinned by digest
  with its signature verified before use. It handles routing, retries, fallbacks, OAuth token
  checks, API keys, token exchange, pricing, logs, and metrics.
- **The companion service**, which we write. agentgateway calls it before each request and before
  each server attempt. It manages users and teams, model groups, the audit log, dollar budgets
  (charged from each request's usage counts at the companion's own prices), and spend metrics.
- **The Cedar policy service**, which we write. It evaluates [Cedar](https://www.cedarpolicy.com/)
  policies. The companion service calls it over AuthZEN (the OpenID Authorization API 1.0), so the
  policy engine can be replaced later without changing the companion service.

Both services are written in Rust (see [Language](#language)).

agentgateway calls the companion service using Envoy's external authorization protocol (gRPC
`ext_authz`). Because that protocol is widely used and stable, the companion service can later run
behind Envoy or another gateway that supports it.

Items marked **tested** were verified on agentgateway v1.8.1, the image pinned in
[`deploy/agentgateway.image`](../deploy/agentgateway.image), on 2026-12-04, 2026-12-05, and 2026-12-07. The
behaviour tests in [`crates/behaviour-tests`](../crates/behaviour-tests/README.md) recheck the items
listed in that README against the pinned image.

## Outcomes

| Outcome | agentgateway provides | We build |
|---|---|---|
| OAuth sign-in | Token validation: signature, issuer, audience, expiry, key rotation | Configuration and tests |
| Token exchange | OAuth token exchange (RFC 8693) per server group | Configuration and tests |
| Cedar model access | Calls to an external authorization service on the route and on every server attempt | The Cedar policy service, the policy check, the audit log, and the policy-filtered model list |
| Dollar budgets per user, team, and organization | Cost and token counts per request; custom prices; dollar budgets per API key only | The spend ledger with overlapping budget periods, charged from usage counts at the companion's own prices per provider route, user and team records, and spend metrics |
| Admin interface | An admin port with no sign-in, kept on localhost | An admin API and web interface in the companion service |
| KServe v2 | Routing and failover | Sign-in, policy and budget checks, a charge per inference call, and tests verifying each outcome for KServe |

## What agentgateway already provides

- **Model routing.** Supports chat completions, embeddings, Anthropic `/v1/messages`, the Responses
  API, and rerank, with translation between those formats. Supported providers include OpenAI,
  Anthropic, Bedrock, Vertex, Gemini, Azure, and any OpenAI-compatible server via the `custom`
  provider. (Tested: chat, streaming, embeddings, `/v1/messages`.)
- **Retries and fallback** across priority groups of model servers. (Tested.)
- **Token checks.** Fetches signing keys from the identity provider and refreshes them every 15
  minutes by default (sooner if the key set's `Cache-Control: max-age` says so, but at most once a
  minute), checks the signature, issuer, audience, expiry, and start of validity, and rejects
  requests without a token in strict mode. The default mode is optional, which allows requests
  without a token but refuses an invalid one. Tokens are read from `Authorization: Bearer` by
  default; the `location` setting can name another header. (Tested: strict mode; in optional
  mode, each kind of invalid token, and a signing key rotation picked up without a restart; end to
  end, weekly, a rotation at Keycloak.)
- **API keys** with metadata, written in the configuration file or (standalone mode only) stored in
  Postgres, with per-key dollar or token budgets, read from the header the `location` setting
  names (`Authorization: Bearer` by default). (Tested.)
- **External authorization calls** on the listener, route, and backend. The backend call runs on
  every server attempt, including retries and fallbacks; this is not documented. By default, the
  gateway rejects the request if the authorization service is slow or unreachable. The default
  timeout is 2 seconds; the example sets the same 2 seconds for its gateway and server checks. (Tested.)
- **OAuth token exchange** (RFC 8693) per server group, each with its own audience. (Tested.)
- **Token rate limits per user** through an external rate-limit service. These count tokens, not
  dollars.
- **Prices.** Includes a built-in price list fixed at build time, a downloadable list of about 1,150
  models regenerated from the main branch, and custom prices. Per-request costs are sent to logs,
  OpenTelemetry, and Prometheus. (Tested: custom prices, and a price changed in the configuration
  applying to the next request without a restart.)
- **High availability.** Multiple instances can share one Postgres database. Configuration files
  reload without a restart when written in place, if file-change notifications reach the container
  (see [Operating the stack](operating.md#applying-gateway-changes)). (Tested: reload takes about 3 seconds.)
- **Signed releases.** Release images are signed with cosign by the project's publish workflow.
  (Tested.)

## What we build

| Need | How |
|---|---|
| Token type check | agentgateway reads the verified token's type from its header with a CEL expression and sends it, with the token's claims, to the companion service's route check. The route check keeps a list of accepted token types per issuer and refuses any other type with 401. The default list is `at+jwt` and `application/at+jwt` (access tokens, RFC 9068), so by default a token of another type, or with no type, is refused (tested with both accepted types, `JWT`, and no type). An issuer that sets no type can be configured to accept tokens without one. An `authorization` rule cannot do this at the listener: it runs after `extAuthz` there (checked by hand), and it would also have to let API-key requests through. |
| Users, teams, and organizations | The companion service creates them from token claims when first seen, each once even when first requests arrive together, with the default budgets for new ones. A blocked user or team is refused with 403 from its next request. API keys are users too, each in one team or in none ([Identities and API keys](#identities-and-api-keys)). |
| API keys | The companion service makes, stores and checks every API key, for model and MCP requests alike ([Identities and API keys](#identities-and-api-keys)). agentgateway passes a key to the first check unverified and takes the caller from its answer ([Passing an API key's identity through the gateway](#passing-an-api-keys-identity-through-the-gateway)). agentgateway's own API keys are not used. |
| Sign-in | Access tokens are checked by agentgateway at the listener, before the gateway check: `jwtAuth` in `optional` mode reading `Authorization: Bearer`. API keys, sent in `x-api-key`, are checked by the companion service in the gateway check. agentgateway refuses an invalid token with 401; the gateway check refuses with 401 a request with neither a verified access token nor a key that signs its caller in, or with both, and with 403 a key that is blocked or may not use models (see [How a request flows](#how-a-request-flows)). |
| Cedar model access | The companion service queries the Cedar policy service on every route check and every server attempt. |
| Audit log | The companion service records every decision before responding. |
| Dollar budgets | The companion service checks every budget that applies before each server attempt and charges each request afterward from the usage counts in agentgateway's report (see [Budgets](#budgets)). |
| Prices | The companion service keeps the price catalog requests are charged by: a price per provider route (a model through one server label), with versions, history and scheduled changes, changed through its admin API and applied at every instance without a restart (tested). agentgateway's own model catalog (`config.modelCatalog`) shapes only its own cost metric. |
| Admin interface | The companion service serves a dashboard, an HTTP JSON API (described in OpenAPI) and an MCP interface for agents, on a dedicated listener separate from model requests. People sign in to the dashboard in a browser, with the identity provider or an API key. Programs send separate OAuth access tokens for the admin API, which the companion service verifies itself against each issuer's published keys, with the same rules as sign-in; only claims that a [role mapping](../crates/companion/README.md#role-mappings) names grant a role. They can send an [API key with admin access](#identities-and-api-keys) instead. Every change is recorded with who made it, when, and the values before and after, in the same transaction as the change (tested end to end). See [The admin interface](#paths-around-the-checks). |
| Spend metrics | Tokens and dollars by user, team, organization, and model. |
| Model registry | Models, their groups and their provider routes are data in the companion's database, changed through the admin API. A model is served only once an admin approves it; every instance applies an approval within about a second, without a restart or a change to agentgateway's configuration when the model's group already has its route (tested). A new deployment imports the settings file's groups once, with their models pending approval. Models callers asked for that the registry lacks, and server labels with no provider route, are listed so the registry and agentgateway's configuration cannot drift apart silently. |
| Cedar decisions for MCP tools | The companion service checks each request through `mcpGuardrails`, for clients of current and older protocol versions. Cedar decides every `tools/call` and filters each `tools/list` for the signed-in caller. The companion records each call and each list. See [How Cedar decides MCP requests](#how-cedar-decides-mcp-requests). |
| Policy-filtered model list | The companion service serves `/v1/models` and `/models` through exact-path routes, which take priority over agentgateway's own list (tested), asking the Cedar policy service about every model in one AuthZEN batch request. `/v1/models/{id}` is not served (see [Paths around the checks](#paths-around-the-checks)). |

## Identity provider requirements

Choose an issuer for each API based on the [audience rules](#token-audiences). Check the tokens it actually issues before turning on a route. Sign-in and downstream server access have separate requirements.

### Sign-in and discovery

- Use signed JWT access tokens, preferably following [RFC 9068](https://www.rfc-editor.org/rfc/rfc9068). For each `sign_in.issuers` entry, set `issuer` to the exact `iss` value. By default, `token_types` accepts `at+jwt` and `application/at+jwt`. Set `token_types = ["JWT"]` only when an issuer's access tokens use that type, and use `accept_untyped = true` only when the `typ` header is missing. Neither exception separates an access token from an ID token, so prefer API audiences that differ from the client IDs used for sign-in. When a provider can only issue a client ID as the audience, list that ID in `mcp_audiences` for MCP. If its ID tokens look like its access tokens, also set `mcp_required_claims` to a claim that only the access tokens have.
- For [MCP authorization](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization), the provider must publish [OAuth server metadata](https://www.rfc-editor.org/rfc/rfc8414) or [OpenID Connect discovery](https://openid.net/specs/openid-connect-discovery-1_0.html). Verify that the published issuer matches the one you trust. Configure its `jwks_uri` explicitly for the signing keys in the gateway configuration and in `admin.issuers[].jwks_url` where applicable. MCP clients use [resource indicators](https://www.rfc-editor.org/rfc/rfc8707) to request the public MCP URL in both authorization and token requests, and the issuer should include that URL in `aud` for every tool behind the gateway. An issuer that cannot can use [another listed audience](#token-audiences), and one that lacks the metadata or registration that clients expect can use [sign-in through the gateway](../examples/agentgateway/README.md#credentials-for-mcp).
- For [MCP client registration](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration), use an existing registration when you have one. Otherwise, use a client ID metadata document if the issuer advertises `client_id_metadata_document_supported`, or [dynamic registration](https://www.rfc-editor.org/rfc/rfc7591) if it publishes a `registration_endpoint`. The issuer only needs to support the method you choose.
- For people, use authorization code with [PKCE](https://www.rfc-editor.org/rfc/rfc7636) and S256. For programs that can keep a secret and act on their own behalf, enable [client credentials](https://www.rfc-editor.org/rfc/rfc6749#section-4.4) and issue a stable service subject. See the [worked requests](../examples/clients/README.md#registered-mcp-clients).

### Identity claims

`sign_in.claims` sets top-level claim names shared across issuers. The defaults are `sub` for the user, `team`, `organization`, and `roles`. Provide a stable user identifier along with any team or organization your policies require. Only strings in a flat list, such as `"roles": ["researcher"]`, grant roles. A nested path or an object keyed by role grants no roles. Configure an issuer mapper to output role names as a top-level array in the access token. For example, [ZITADEL shows how to flatten project roles](https://zitadel.com/docs/apis/openidoauth/claims).

### Downstream access

Only servers that use token exchange need [RFC 8693](https://www.rfc-editor.org/rfc/rfc8693). Impersonation keeps the user as the subject, while delegation also identifies an actor in `act`. The gateway requests a token for one downstream audience and sends no separate actor token. Check how the issuer behaves if a server requires delegation.

Check each issuer's exchange parameters first. If the issuer requires `resource` during exchange, this exchange configuration does not work with it. Leave `resources` empty, because a resource does not determine the resulting audience. A provider's support for resource indicators at sign-in does not determine its exchange parameters. A [stored key](#credentials-for-mcp-servers) needs no exchange.

For an issuer that accepts `audience`, set the matching endpoint and one downstream `audiences` value in `backendAuth.oauthTokenExchange`. Use an audience outside the gateway's sign-in audiences. See [Token exchange destinations](../examples/agentgateway/README.md#token-exchange-destinations).

An authorization rule can read the token's `typ` header and return true or false. That decision does not forward the full caller token. Send the full token only to the trusted exchange endpoint as the subject of the exchange. Keep the full token out of upstream request headers, transformations, and logs.

### Provider support

The [MCP sign-in test](../crates/behaviour-tests/tests/compose/mcp.rs) uses separate pre-registered clients for authorization code with S256 PKCE and client credentials. Both request the public MCP URL, receive that audience, and call the same tool. Keycloak uses a browser for the human grant and a fixed audience mapper for both clients. The Navikt mock scripts the audience from the requested resource. This checks gateway token handling. It does not verify native resource indicator support in Keycloak or client authentication in the mock.

The Compose tests run model sign-in, admin sign-in, and downstream exchange using the Keycloak demo. The table summarizes provider documentation and makes no claim that the tests cover every listed capability. Unconfirmed means the sources do not establish support.

| Provider | Downstream exchange | Sign-in or setup constraint |
|---|---|---|
| Keycloak | [Standard exchange](https://www.keycloak.org/securing-apps/token-exchange) filters available audiences. [Delegation](https://www.keycloak.org/server/features) is in preview. | [Resource indicators and client ID metadata documents](https://www.keycloak.org/securing-apps/mcp-authz-server) are experimental. |
| Microsoft Entra ID | [On-behalf-of](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-on-behalf-of-flow) uses the JWT bearer grant. RFC 8693 is unconfirmed. | [Access tokens](https://learn.microsoft.com/en-us/entra/identity-platform/access-token-claims-reference) use `typ: JWT`. The v2 audience is the API's client ID, so list that ID [as an MCP audience](#token-audiences). agentgateway's `entra` provider setting adapts MCP sign-in. |
| Okta | [On-behalf-of exchange](https://developer.okta.com/docs/guides/set-up-token-exchange/main/) identifies the requesting service in `act`. | [Use the authorization server's audience](https://developer.okta.com/docs/guides/set-up-token-exchange/main/) for exchange. MCP resource indicators are unconfirmed. |
| Auth0 | [On-behalf-of exchange](https://auth0.com/docs/secure/call-apis-on-users-behalf/on-behalf-of-token-exchange) identifies the current actor in `act.sub`. | [Exchange requires the downstream API identifier](https://auth0.com/docs/secure/call-apis-on-users-behalf/on-behalf-of-token-exchange) as `audience`. MCP resource indicators are unconfirmed. |
| authentik | [Exchange](https://docs.goauthentik.io/add-secure-apps/providers/oauth2/token_exchange/) accepts `audience` and rejects `resource`. | [Delegation from 2026.8](https://docs.goauthentik.io/add-secure-apps/providers/oauth2/token_exchange/) requires an actor token. Tokens name the client ID, so list it [as an MCP audience](#token-audiences). agentgateway's `authentik` provider setting adapts MCP sign-in. |
| ZITADEL | [Exchange](https://zitadel.com/docs/guides/integrate/token-exchange) rejects `resource` and can only narrow existing audiences. | [Audience restrictions](https://zitadel.com/docs/guides/integrate/token-exchange) prevent a gateway-only subject token from acquiring a new downstream audience by itself. |
| Ory Hydra | RFC 8693 support is unconfirmed in the [token endpoint reference](https://www.ory.com/docs/reference/openapi/oauth-2-token-exchange). | [Authorization requests](https://www.ory.com/docs/hydra/guides/audiences) can specify `audience`. MCP resource indicators are unconfirmed. |

## Token audiences

An audience identifies the API allowed to accept a token. Set `sign_in.model_resource` to the public model URL, `admin.resource` to the admin URL, and `sign_in.mcp_resource` to the public MCP URL in the companion configuration. MCP requires the model URL, and so does `admin.issuers`; an admin interface that takes only API keys does not. When none of these settings are present, the gateway checks only the model audience.

Add issuer-specific identifiers with `sign_in.issuers[].audiences` for models and `admin.issuers[].audiences` for admin. Set `jwtAuth.audiences` on the gateway to the model URL and its aliases for that issuer. For MCP, set `mcpAuthentication.resourceMetadata.resource` and an entry of `mcpAuthentication.audiences` to the MCP URL. That URL is the recommended audience for all tools and servers. For a provider that cannot issue it, add the audience it does issue, such as a client ID, to `mcpAuthentication.audiences` and to `sign_in.issuers[].mcp_audiences`. The same identifier can be listed for models and for MCP.

Tokens with several audiences are normal, so MCP accepts a token if any of its audiences is listed for MCP, and the model API accepts one that also names MCP. This is safe because the caller's token is never forwarded to a server. The admin API stays separate: at startup, the companion rejects an identifier listed for both models and admin, and at request time the admin API refuses a token that also names the model API or the MCP URL. An admin audience counts for MCP only if the operator lists it there. A client ID is less specific than a URL, because it says which application asked for the token and not what the token is for, so register a client for this gateway alone. Model and admin requests with the wrong audience return 401. An admin token lacking the required role returns 403. An API key works for MCP if an administrator allowed it to use tools. An MCP request gets a metadata challenge when its credential is missing or not valid, or its token targets another API.

Before enabling an MCP route, compare the audience requested for each upstream exchange against every incoming MCP and model audience accepted for that issuer, including aliases. The requested audience must be different from all accepted incoming audiences, across every route. Nothing checks this automatically; review each exchange route by hand.

To migrate, configure the issuer to issue separate tokens first. Give the admin client
only the admin audience and keep the existing model audience on the model client. Remove
the shared value from admin settings, apply both URLs and update admin callers to sign in
again. See the [Keycloak setup](../examples/keycloak/README.md#separate-api-audiences).

## How a request flows

1. agentgateway validates an access token, sent as `Authorization: Bearer <token>`, at the
   listener, before choosing a route. `jwtAuth` runs in `optional` mode: a token that is sent must
   be valid, and a valid one is accepted and removed from the request. An invalid token is refused
   with 401 before any check, even beside a valid API key (tested with expired, not yet valid, and
   malformed tokens, tokens signed by an untrusted key or with HS256 using the issuer's public key
   as the shared secret, from another issuer, or for another audience), so unverified claims never
   reach the check. It cannot be `strict`: listener-level sign-in applies to every request and
   cannot be skipped for some, so a strict `jwtAuth` would refuse every API-key request. A request
   with no token passes, so step 2 must check its key or refuse it. API keys are sent as
   `x-api-key: <key>` (the name AWS API Gateway and Anthropic's API use). agentgateway does not
   read them; without token sign-in a key may instead be sent as `Authorization: Bearer <key>`.
2. The gateway check calls the companion service to find the caller, get the Cedar decision, and
   write the audit record. agentgateway sends it the verified token's claims and type through
   `protocol.grpc.metadata`; a key arrives in its header. The companion looks a key up in its
   database (see [Identities and API keys](#identities-and-api-keys)), and refuses with 401 a
   request with neither a verified token nor a key, one with both (a caller signs in one way per
   request, so whose identity and budget count is never ambiguous), a token whose type its issuer
   is not configured to accept, or a key that is unknown, revoked or expired. A key that is blocked
   or may not use models gets 403 (tested). So no request reaches a policy check, a budget, or a
   model without sign-in. A
   credential header that signs nobody in is counted in the metrics but not recorded, so someone
   guessing keys cannot fill the audit log. The companion asks the Cedar policy service one
   AuthZEN question (the user or key; an action read from the path; the model and its group) and
   records the decision with the policies' version; a deny is 403, and no clear answer within the
   configured time limit (150 ms by default) refuses the request with 503 (tested, end to end
   too, with the policy service paused, stopped, and answering unclearly). Policy files take
   effect without touching agentgateway: the policy service reloads them on `SIGHUP`, keeping
   the previous set if the new one fails its checks (tested end to end). The gateway check is
   attached to the gateway's listener, so it runs before a route is chosen, and agentgateway sends
   it the requested model, read from the request body (or, for KServe, from the path). An
   allowing answer removes `x-api-key` and `authorization`, names the caller in the answer's
   metadata, and sets three headers, replacing any value the caller sent: a new request id in
   `x-agw-plus-request-id`, `x-agw-plus-model-group` naming the model's server group, and
   `x-agw-plus-model` naming the model it routed on. It refuses a model that belongs to no group,
   and a body over the deployment's body size limit with 413 (see Limits below). A request that
   names no model is allowed only on the model list paths and KServe's server-level paths, with
   the group and routed model headers removed and a new request id, and refused elsewhere
   (tested; see [Sending each model to its own server group](#sending-each-model-to-its-own-server-group)).
3. The route matching that header sends the request to its server group: an `ai` backend that
   lists the group's servers in priority order. agentgateway selects a server. Before each
   attempt, including retries and fallbacks, the server check calls the companion service again
   with the server's label, the model, the request id, and the caller the gateway check named
   (never a key, and a check without a caller is refused) to get the Cedar decision for that server (the same question, with the server's
   label added), check that every budget that applies has money left, and write the audit record
   (tested). A refusal at the server check is the check's answer, not a failure of the server:
   agentgateway does not retry a 403 and does not take the server out of rotation, so one
   caller's refusal sends no other caller to a fallback server, and a caller refused on one
   server is never sent on to the next (tested end to end). A caller whose policies refuse the
   fallback server gets no answer from it when the primary fails (tested end to end). See
   [Sending each model to its own server group](#sending-each-model-to-its-own-server-group).
4. If the server needs caller identity, agentgateway exchanges the token for one issued to that
   server group, after the server check has allowed the attempt. A failed exchange refuses the
   request with agentgateway's status, and a route-level `transformations` policy turns its terse
   answer into a JSON error saying whether the identity provider refused the exchange (400,
   `token_exchange_refused`) or could not be reached or failed (502 or 500,
   `token_exchange_unavailable`), leaving every other answer unchanged (tested; see
   [Configure token exchange with Keycloak](../examples/keycloak/README.md#configure-token-exchange-with-keycloak)).
   API-key callers have no token to exchange, so their requests to such servers are refused, with
   a JSON error saying why (400, `token_required`; tested).
5. After the response, agentgateway reports the request; the access log copies the request id from
   the header. The companion service computes the request's cost from the usage counts in the
   report and the price of the provider route that answered, in effect when the gateway check
   allowed it, charges it to every budget that applies, and links it to the audit records by that
   id. Counts agentgateway never reports (images, speech characters, and one request per
   successful call, which is how KServe inference is charged) come from the companion's own
   gateway check (tested end to end).

## Identities and API keys

The companion keeps one record for each identity in `users`, for people and API keys alike, so
budgets, blocks, charges, the audit log and the change history name both the same way.

- **Ids** are permanent and never used again: `issuer#subject` for a person and `key:<name>` for
  a key. No id contains a team, so moving a key changes nothing that names it. A record is never
  removed, which is what keeps the name of a revoked key taken.
- **Teams.** An identity is in at most one team and may be in none; no team is stored for
  "Personal". A key's team and organization are on its record. A person's still come from their
  token on each request.
- **A key's record** also holds the role names it carries for access policies, whether it may use
  models (yes unless turned off) and tools (no unless turned on), an optional dashboard role, an
  optional expiry and when it was revoked. Limited admin permissions are a row in `agents` that
  names the key, so permission sets are kept in one place. Blocking is the users' own flag.
- **Budgets.** A key has the budgets given when it was created, or else the default budgets of a
  new user. Every budget that applies is enforced: the identity's own, then its team's, then its
  organization's.
- **Secrets.** A secret is `agwp_` followed by 64 hexadecimal digits: 256 bits from the
  operating system's secure generator. `key_secrets` holds its SHA-256 digest, which is unique,
  and its last four characters, never the secret. A fast hash is enough because there is nothing
  to guess. Replacing a secret adds a row and gives the earlier ones a time at which they stop.
- **The prefix** `agwp_` is the constant `companion::keys::KEY_PREFIX`. It never changes, so a
  gateway condition or a secret scanner can tell these keys from other values.
- **Looking a key up** is one query by digest (`companion::keys::find`), which answers with the
  identity, its settings and whether it is blocked, revoked or expired, by the database's clock.
  Nothing holds keys in memory, so a change applies from the next look-up at both instances. Each
  change also raises the `keys` data revision, for anything that does keep them.
- **Changes** go through the admin API, at the version the admin read and recorded like any other.
  Only a full admin creates or changes a key with a dashboard role or admin permissions.
- **Administration.** A key with a dashboard role or admin permissions administers the
  deployment, so no identity provider is needed; a command makes the first admin key (see
  [signing in with an API key](../crates/companion/README.md#signing-in-with-an-api-key)). A
  dashboard sign-in with a key is a row in `sessions` holding the key's id, the digest of the
  secret used and the dashboard role the key had. Each request looks the key up again by that
  digest, so the session holds what the key holds then and no more, and ends if the key has
  another role. A block and a change of dashboard role also delete the key's sessions, so undoing
  them brings none back.

Model and MCP requests accept these keys, as the next section describes. A key is refused from
the next request at every instance once it is revoked, expired, or blocked, or its team is. An open
live voice session is checked again about once a second and before each response, and ends then
(see [live voice](../crates/companion/README.md#live-voice)).

## Passing an API key's identity through the gateway

The companion service checks API keys on model and MCP routes, in the way this section describes.
It was tested against the pinned agentgateway image with a fake check service, and with the real
one by the model key and MCP tests in [`crates/behaviour-tests`](../crates/behaviour-tests/README.md).

The gateway verifies access tokens as before and passes an API key to the first check unverified.
The first check finds the caller and returns the identity as metadata. agentgateway keeps that
metadata on the request as `extauthz`, and every later check reads the identity from there. No
later check reads a key, and none needs a request id and a stored record to learn who is calling.

**Settings.**

- On the listener, keep `jwtAuth` in `mode: optional` and have no `apiKey` policy.
- On model routes the first check is the listener's `extAuthz` check. On MCP routes it is an
  `extAuthz` check on the route, which runs after `mcpAuthentication`; `mode: optional` there lets
  one route serve tokens and keys.
- The first check still needs the verified token's claims and type, sent with
  `protocol.grpc.metadata` as `examples/agentgateway/config.yaml` does (`agw-plus-token` and
  `agw-plus-token-type`). A new check on an MCP route needs both entries too; without the claims
  it cannot tell who holds a token. The tests send `agw-plus-token: "{'claims': jwt}"`.
- Every answer of the first check that allows a request carries
  `dynamic_metadata: {"identity": {...}}` and `headers_to_remove: ["x-api-key", "authorization"]`.
  `authorization` holds the key where token sign-in is off.
- Each server check receives the identity with:

  ```yaml
  extAuthz:
    host: <companion service>
    protocol:
      grpc:
        metadata:
          agw-plus-identity: "extauthz.identity"
  ```

- Each `mcpGuardrails` processor receives it with:

  ```yaml
  metadata:
    identity: "extauthz.identity"
  ```

- The conditions that decide whether the first check receives upload bodies and speech and image
  details ask for a verified token or a value in either header that starts with `agwp_`.

**What the tests showed.**

- The identity reaches the check before every attempt, on chat and on KServe: each retry on the
  same server and a fallback to another. The first check is asked once for the request, not again
  for an attempt. The identity also reaches the server check of a live voice upgrade. The object
  arrives unchanged, empty values and lists included.
- A server check that returns metadata of its own replaces `extauthz` for the rest of its own
  attempt only. The next attempt starts again from the first check's answer.
- On MCP routes the identity reaches the hook for `initialize` or `server/discover`,
  `tools/list` (request and result) and `tools/call`, with protocol versions 2025-03-26,
  2025-06-18, 2025-11-25 and 2026-07-28. For the versions before 2026-07-28 the hook is also asked
  about the `initialize` the gateway sends to the servers before it lists their tools. The route
  check is asked once for each request of the caller, and not about the route's protected resource
  metadata path, or the four paths under `/.well-known/oauth-authorization-server/mcp`, all of
  which sign-in answers.
- On MCP routes, a 401 from the route check reaches the client with its `WWW-Authenticate` header,
  and the official TypeScript client then signs in from it. This is needed because
  `mode: optional` lets a request without a token pass, and so sends no challenge itself.
- A caller cannot supply or replace the identity through headers, the body or the URL.
- A key is removed only if the first check says so. Otherwise model servers and MCP servers
  receive it.
- A key in `Authorization: Bearer` reaches the check where token sign-in is off. Where it is on,
  even as optional, the gateway refuses it with 401 before any check, so keys go in `x-api-key`.
- The gateway no longer refuses an unknown key sent beside a valid token; both reach the check,
  which must refuse the request. On MCP routes a request with no credential also reaches the
  route check, which must refuse it.
- The gateway cannot tell whether a key is known before it calls the check, so it sends the body
  of a `/v1/audio/transcriptions` or `/v1/images/edits` request with an unknown value starting with
  `agwp_` to the check, up to the example's 16 MiB. The companion looks the key up before it
  parses the upload, and holds at most 64 MiB of upload bodies at once, for every caller together
  (tested). Messages still being received are outside that limit.

**Added time.** On MCP routes, a `tools/call` with the route check took 0.26 to 0.6 ms longer at
the median, and 0.5 to 0.9 ms longer at the 95th percentile, than today's setup for key callers
(the gateway checks the key, then the hook receives the key's metadata), in three runs. Measured
with a release build on a busy laptop (Docker in a virtual machine with 8 CPUs), with fake
services that answer at once, the check going through the check relay, one request at a time and
500 calls on each side. It does not include the companion's key lookup. The test is
`identity_handoff_mcp::the_time_the_route_check_adds_to_an_mcp_call`, run by hand.

**Access log.** The model gateway's log fields `agw_plus.api_key.id` and `agw_plus.api_key.team`
are read from `extauthz.identity` and name the key, never its secret (tested).

## Budgets

- **Periods.** Each budget has a dollar amount, an owner (a user, team, or organization, or the
  default for new ones), and a period: hour, day, week, month, or a custom length. Periods start at
  fixed boundaries, such as the top of the hour or Monday, in a configured time zone (UTC by
  default), and spending resets to zero when a period ends. Spending is kept by the moment a
  period starts, so after a change of time zone a period whose start moves begins again from
  zero, and one that starts at the same moment keeps what it has spent.
- **Overlapping budgets.** One owner can have several budgets, for example $5 per hour and $100 per
  week. Every request counts toward every budget that applies to the caller, including those of
  their team and organization. Each budget resets on its own schedule. A charge counts in the
  period in which the request started, even if the response arrives after that period ends, and
  goes to the budgets the request's last allowed server check read and recorded; a request no
  server check allowed reached no model and is not charged.
- **Budgets come from the settings file at the first start, then from the admin interface.**
  The companion service's settings give the time zone, the default budgets of new users, teams,
  and organizations, and initial budgets of named owners, written to Postgres at the first start
  (tested end to end). After that the database holds the budgets: admins change them in
  [the admin interface](#paths-around-the-checks), and later starts ignore the settings' budgets,
  so they neither overwrite a change nor add back a budget an admin removed. Budgets can be exported to a file and imported
  again. Requests are charged at the prices in the companion's price catalog, managed in the
  admin interface.
- **Check first, charge after.** A request is refused with a 429 when any budget that applies is
  used up. Nothing is reserved in advance, so requests need no output limit, and the budget check
  does not depend on the request's content (the gateway check reads the model and any billing units). Budgets are therefore approximate: a caller can go over by the cost of their requests
  not yet charged when the budget ran out, meaning requests still running or finished requests
  whose usage report is still in the collector's queue. agentgateway sends reports about once a
  second, so this is roughly the cost of the caller's concurrent requests plus about a second of
  their requests (measured in [the ledger prototype](ledger-prototype.md#overspend-at-a-limit):
  50 concurrent one-second requests went over by exactly those 50).
- **Prices.** Every charge is computed by the companion service: the request's usage counts times
  the rates of the price version in effect when the gateway check allowed it, for the provider
  route that answered (the routed model and the last allowed server check's label). Overlapping
  counts are split (input text is input less cache reads, cache writes, audio and image tokens;
  output is output less audio, and less reasoning when the price has a reasoning rate), rates
  may be narrowed to a service tier or a minimum input size, and the total is rounded once to the
  nano-dollar. Each charge records its route, price version and counts, and each priced part its
  quantity, rate and amount (tested end to end through the pinned gateway, with a price change
  landing while a request is answered).
  - **Usage without a price.** Usage with no route, no price in effect or no rate is served,
    never refused: it is recorded in `unpriced_usage` with its reason, logged, and counted in
    `companion_unpriced_usage_total`, and never charged later, even once a price is added.
- **Reconciliation.** The usage counts each charge recorded are compared with agentgateway's
  token usage sums (`agentgateway_gen_ai_client_token_usage`) and successful POST requests on
  model routes named after their group or starting with `group-` (`agentgateway_requests_total`). A shortfall means lost reports, an excess usage
  recorded twice, and an interval in which a gateway restarted is left out. A report delivered
  twice is still charged once (tested end to end, with the collector delivering every report
  twice).
- **Availability.** Because the gateway denies when it cannot confirm a request is allowed, all
  model traffic is refused while Postgres or the companion service is unavailable. This is intended.

## agentgateway behaviours the design must account for

- **Budgets apply to API keys only.** They work in standalone mode only, charge after the response
  (so the request that crosses the limit still completes), and track counts in memory with a
  database write every 5 seconds. Pull request 4314, which proposed sharing one budget across keys,
  was closed without merging. Because of this, the companion service maintains its own ledger.
- **Models without a price are not charged** against a dollar budget (agentgateway issue 4143; the
  documentation now states this). The companion service charges from its own prices instead, as
  described in [Budgets](#budgets).
- **Logs and OpenTelemetry exports can drop entries** under load, and a disk-backed collector queue
  can deliver a report more than once. agentgateway does not resend an OTLP export that failed
  (tested in [the ledger prototype](ledger-prototype.md#postgres-restart-under-load)), so cost
  reports go through an OpenTelemetry Collector with a disk-backed queue. The companion service
  writes the audit log itself; the ledger ignores duplicate reports.
- **Cost reports carry the catalog's prices** (tested). A `config.modelCatalog` entry without
  `metadata` replaces agentgateway's built-in price for that
  provider and model name. The cost appears as `agw.ai.usage.cost.total` in the access log and its
  OpenTelemetry export (written as text, such as `"0.025"`) and in the
  `agentgateway_gen_ai_client_cost_usd_total` metric. A model with no price is reported with its
  token counts and no cost field, adds nothing to the cost metric, and counts as `Missing` in
  `agentgateway_cost_catalog_lookups_total`. The companion service charges from the usage counts
  instead, so these costs do not change what is charged.
- **Cost reports are matched to checks by an id the route check hands out** (tested). agentgateway
  has no request id that both the checks and the report carry and a caller cannot influence: the
  check's `id` field is new for every check, and the trace id is shared only with tracing on and is
  chosen by any caller that sends a `traceparent` header. So the companion service's route check
  allows the request with a header `x-agw-plus-request-id: <new random id>` that replaces any
  caller-sent header of that name. The backend check before each attempt sees that header, and the
  access log copies it into the field `agw_plus.request_id` with the CEL expression
  `request.headers["x-agw-plus-request-id"]`, which the OpenTelemetry export also carries.
  Every backend check of a request carries the same id, on each retry and on failover to another
  priority group (tested).
- **Refusals reach the caller unchanged** (tested). A check denied with 429, a body, and a
  `retry-after` header gives the caller exactly that, from the route check and from the backend
  check, and the model server is not called.
- **The recorded user is set explicitly** (tested). Since 1.8 agentgateway records the token's email
  as the user by default; `config.standardAttributes.user` (for example
  `jwt.iss + '#' + jwt.sub`) makes the access log and its export record the chosen value instead.
- **API key metadata reaches the check only when the policy sends it** (tested). With the
  `extAuthz` policy setting `protocol.grpc.metadata` to `{'apiKey': apiKey}`, the check carries the
  key's metadata, including its team, with the key itself redacted; the key's header is removed
  before the check.
- **Keys in agentgateway's database get no check before each server attempt** (tested). Keys stored
  in Postgres work only with the `apiKey` policy of the `llm` section, which has no backend-level
  check, and its models cannot use a backend that has one. Keys written in the configuration file
  under an `apiKey` policy in the routes form are seen by both checks (tested), but they are not
  used either: the companion service keeps every key, so each has its own id and budget.
  agentgateway also expands `${VAR}` references from its environment in the configuration file
  (documented, not yet tested).
- **Environment references are expanded anywhere in the configuration file, even in comments.**
  On a normal start, an unset `$NAME`, `${NAME}` or `$1` stops the gateway with "environment
  variable not found", while the lowercase `$schema` in the usual `yaml-language-server` comment
  does not. `--validate-only` is stricter and also fails on `$schema` (both checked by hand on
  1.8.1). So do not run `--validate-only` on a file with that comment, and keep comments free
  of other `$` references.
- **The decision cache skips both the decision and the audit record**, so it stays disabled.
- **Anthropic-format requests sent to the `openAI` provider go upstream as `/v1/responses`**
  (since 1.6) when the provider is configured with `baseUrl` (tested); with only `hostOverride`,
  the body was converted but the caller's `/v1/messages` path was kept when checked by hand.
  OpenAI-compatible servers such as vLLM are configured as `custom` providers instead.
- **The token type is not available to CEL directly.** `jwt` holds only the verified claims, so the
  token type rule decodes the header from `jwt.rawToken` (tested; see
  `crates/behaviour-tests/README.md`).
- **A plain route with multiple backends does not fail over** to a second backend (tested). KServe
  server groups are configured as AI providers that pass requests through unchanged, which enables
  failover and preserves the path and body byte for byte (tested). The failover rule for an `ai`
  backend with several priority groups: after an attempt fails, agentgateway takes the server out
  of rotation (for 3 seconds by default), but it does so in background tasks after recording the
  failure, so it is not immediate. Any attempt chosen before then, a retry of the same request or
  another request, still goes to the failed server. The first retry is chosen at once and usually
  still goes to it; later retries and requests usually do not, but on a heavily loaded gateway they
  can (seen in CI and reproduced under CPU load), and agentgateway's own tests allow for it. Once
  the server is out of rotation, the next attempt goes to the next group (tested). A retry backoff
  does not help by itself: with no `health.eviction.duration` set on the provider, the server stays
  out of rotation only as long as the backoff, so it is back just as the retry is chosen. So:
  - With no retry policy, the caller gets the error, and later requests go to the next group
    (tested; the test allows a few requests for this, because a request sent straight after the
    failure can still reach the failed server).
  - With `attempts: 1`, the retry usually goes to the same failing server and the caller gets its
    error; the next request goes to the next group (8 of 8 runs by hand).
  - With `attempts: 2`, the failing server is usually tried twice and the second retry goes to the
    next group, so the request succeeds (tested for KServe and chat, with the failing server's
    second answer held until it is out of rotation, and end to end for KServe and chat). If the
    gateway is so loaded that all three attempts are chosen before the server is out of
    rotation, the caller gets the server's error, which is not charged; a later request fails
    over once the server is out of rotation (one sent straight away can still reach it).

  KServe routes and model group routes therefore retry 5xx answers (500, 502, 503, 504) with
  `attempts: 2`.
- **Every provider in an `ai` backend has the same backend name**, so the backend-level check
  cannot tell servers apart by itself. Each provider gets its own `extAuthz` policy with a fixed
  server label in `protocol.grpc.context` (sent as `context_extensions`), and the requested model is
  sent through `protocol.grpc.metadata` from `llm.requestModel` (tested).
- **Token exchange reads the caller's token with `jwt.rawToken.unredacted()`.** The plain
  `jwt.rawToken` is redacted, and with it agentgateway refuses the request with a 400 (tested).
- **The `llm` section cannot check each server attempt.** It chooses servers by the model in the
  request body, but its models accept no backend-level `extAuthz`. The general `routes` form
  accepts `extAuthz` on each server of an `ai` backend, but routes match only on the path,
  headers, query, and method. The design joins the two with a header set by the route check
  (see [Sending each model to its own server group](#sending-each-model-to-its-own-server-group)).
- **The identity provider must be up when agentgateway starts** (tested on 2026-12-08).
  agentgateway fetches the `jwtAuth` key set at startup and exits if it cannot, so the gateway
  starts after Keycloak is healthy.
- **A signing key rotated at Keycloak reaches the gateway only after up to 15 minutes** (tested
  end to end, weekly). Keycloak sends its key set with `Cache-Control: no-cache` and no lifetime,
  so agentgateway keeps its 15-minute refresh. The Keycloak example's README describes how to
  rotate without refusing anyone, and how to shorten the wait with a proxy that sets `max-age`
  ([Signing keys and rotation](../examples/keycloak/README.md#signing-keys-and-rotation)).
- **Dollar signs are expanded everywhere in the configuration file** (tested on 2026-12-08),
  including in comments; a reference to an unset variable stops startup.
- **Unsafe defaults to avoid.** Token checks default to optional mode, authorization checks can be
  configured to allow requests on failure, and the admin port has no authentication. Because
  callers sign in with either a token or an API key at the same listener, sign-in cannot use
  strict mode: `jwtAuth` runs in `optional` mode, and the companion service's listener-level
  gateway check is what checks keys and refuses requests without a verified identity. So
  that check is mandatory, must reject requests on failure (with the default failure mode, a slow
  or unreachable service gets every request refused with 403, signed in or not; tested), and must
  never be configured with a failure mode that allows them; sign-in must stay in optional mode
  rather than strict mode. The admin port is bound to localhost.
- **Request types beyond chat and embeddings** (tested in `request_types`, behaviour tests, with
  a `custom` provider in the routes form and `policies.ai.routes` naming each path's API type;
  `detect` for images, speech and transcription, which have no API type of their own). Each
  request reaches the server with the same body, uploads byte for byte, and the server check sees
  agentgateway's parsed model (`llm.requestModel`) from the JSON body or, for multipart uploads,
  the `model` form field. Choosing the server group stays with the gateway check (see
  [Sending each model to its own server group](#sending-each-model-to-its-own-server-group)),
  which reads JSON models and multipart transcription and image edit models. What
  agentgateway reports differs by type; the companion service charges every type from the
  counts at its own prices:
  - **Responses API**, unary and streaming: passed through to `/v1/responses`; the token usage is
    read from the reply (from `response.completed` when streaming).
    To a provider that accepts only chat completions (as the example's `custom` providers do)
    agentgateway translates it into a chat completion and the reply back into the Responses
    format, unary and streaming, and reports the chat completion's usage. A translated stream names
    every event `event` in its `event:` lines instead of the event's type; the type is still in
    each `data:` line, which is what the OpenAI SDKs read.
  - **Image generation and edits**: the token usage the reply reports (as `gpt-image-1` reports
    it), with image input tokens apart; the number of images a generation asks for, with their
    size and quality, comes from the gateway check, and is charged at a rate per image.
  - **Speech**: the reply is audio with no usage; the gateway check counts the characters of the
    input text, which are charged at a rate per character.
  - **Transcription**: a reply that reports its length (`usage.type: duration`, as `whisper-1`
    does) is reported in seconds of audio, charged at a rate per second; one that reports
    tokens is charged at the token rates.
  - **Realtime** over WebSocket: the upgrade passes through with the model in the query string,
    which agentgateway reads for its log record, but `llm.requestModel` is not set, so the server
    check sees no model. agentgateway v1.8.1 keeps only the last `response.done` event's usage and
    writes the session's one record when the connection closes, so a session with several
    responses is under-reported, and nothing is reported while it runs. The optional [live voice relay](../crates/companion/README.md#live-voice)
    reads and charges each response itself.
- **Rapid release pace.** Version 1.0 was released in March 2026 and 1.8 on December 1, with
  breaking changes in 1.6, 1.7, and 1.8 and no long-term-support releases in the open-source build.
  Every upgrade runs the behaviour tests first and follows
  [the upgrade procedure](upgrading-agentgateway.md).

## agentgateway's MCP features

The [checked MCP listener](../examples/agentgateway/README.md#mcp-listener) uses agentgateway 1.8.1 for sign-in, runs a Cedar decision through the companion on every call, and sends separate credentials to each upstream. The `mcp_servers`, `mcp_sign_in`, and `mcp_guardrails` tests also cover gateway features outside this supported configuration.

- **Several MCP servers behind one endpoint** (tested). With more than one target, the default
  `prefixMode` puts the target name and `_` before every tool name, so two servers can offer a
  tool with the same name; a call goes only to the named server, which sees its own tool name.
  A name without a known prefix is refused (JSON-RPC error -32603) and reaches no server. With one
  target, names are not prefixed, so the example sets `prefixMode: always`: names stay the same
  when a server is added, and a later page of a list, which can come from one server alone, is
  read like the first. According to its source, agentgateway splits a name at its
  first `_`, so a target name must not contain `_`.
- **Sign-in follows the MCP authorization specification** (tested with a standards-only
  authorization server and no `provider` setting). Without a valid token, `mcpAuthentication`
  answers 401 with `WWW-Authenticate: Bearer resource_metadata="..."`, adding
  `error="invalid_token"` for a token with the wrong audience, an expiry in the past, another
  issuer, or an unknown signing key. The route must also match
  `/.well-known/oauth-protected-resource/<path>`, where the metadata (RFC 9728) names the
  resource and the issuer as its authorization server. Without `resourceMetadata.resource`, the
  resource and the metadata URL are built from the request's `Host` header, so a deployment must
  always set the resource. The metadata also carries an `mcp_protocol_version`, which is not part of
  RFC 9728: `2025-06-18` by default, and 2026-07-28 in the example. The caller's token does not reach the MCP servers.
- **Direct sign-in.** Setting `mcpAuthentication.clientId` causes the pinned image to advertise the gateway as the authorization server, whether or not `provider` is set. Omit both fields and register clients directly with the identity provider. Any metadata overrides must still specify the configured issuer and resource. The tested route uses `/mcp` and serves metadata at `/.well-known/oauth-protected-resource/mcp`. Match the public resource path to this route because the gateway constructs its challenge URL from the configured authority and the request path.
- **The policy hook sees every tool call** (tested). An `mcpGuardrails` processor of kind
  `remote` calls the `ExtMcp` gRPC service (`ext_mcp.proto`) before each `tools/call`, with the
  tool name as the server knows it (without the prefix), the one target in `service_names`, the
  arguments, the caller's request headers (without the token, which sign-in removes), and the
  values of its `metadata` CEL expressions, such as `jwt.sub`. It can pass, replace the
  arguments, set headers on the request to the server, or refuse. A refusal reaches the client as
  a tool result with `isError: true` and the reason as its text, not as a JSON-RPC error.
- **The tool list can be filtered, but filtering does not authorize** (tested). A response
  processor on `tools/list` runs once on the combined list, with prefixed names and every target,
  and its replacement is what the client sees. A hidden tool can still be called by name, so
  Cedar must decide every `tools/call` as well as filter the list.
- **The hook refuses requests when it cannot answer** (tested). With the default `failClosed`, an
  unreachable service, a gRPC error, or an answer slower than the processor's
  `policies.http.requestTimeout` refuses a tool call with JSON-RPC error -32603
  `guardrail check failed` before any server is called; a failing tool-list hook, which runs on
  the servers' answers, gets the client the same error instead of the list. Without
  that setting agentgateway waits up to 10 seconds (its source sets this default). The example sets
  2 seconds for calls and 10 for everything else. On this processor, `failOpen` lets requests through and must
  not be used. The MCP backend has a setting of the same name, which only leaves out servers that
  fail; the example sets that one to `failOpen`.
- **Each server can get its own credential** (tested). A target's `policies.backendAuth.key`
  sends a fixed key as a bearer token on every request to that server, and
  `oauthTokenExchange` with `jwt.rawToken.unredacted()` sends a token exchanged for the server's
  audience (RFC 8693).
- **Tests without our configuration.** The session, telemetry, and conformance tests below describe agentgateway in isolation, including sessions, which our MCP routes do not use.
- **Sessions.** On a session-based route, any caller with a valid session ID can use that session. Without a session key, the gateway can also accept IDs created by the client. Our routes refuse all session IDs and require no session key.
- **Telemetry for MCP calls** (tested). The access log record of a tool call, also exported over
  OTLP, carries `mcp.method.name`, `mcp.target`, `gen_ai.tool.name` (without the prefix),
  `mcp.resource.type`, `mcp.session.id` (the id the client holds), and the caller's `jwt.sub`; a
  call the gateway refuses adds `error`. The record of `initialize` carries a different session id from the
  one the client receives. `agentgateway_mcp_requests_total` counts calls by method, target, and
  tool.
- **The official MCP conformance suite passes through the gateway, with known gaps** (tested in
  CI's `mcp-conformance` job against the suite's reference server). For revision 2025-11-25 every
  required check passes except DNS-rebinding protection: agentgateway sends its own `Host` to the
  server and checks the client's `Host` and `Origin` only with `dnsRebindingProtection`, which
  accepts only localhost names, so a public deployment must not rely on the MCP server for this.
  For 2026-07-28 the stateless protocol mostly passes, but `subscriptions/listen` streams deliver
  nothing, a tool call that streams a request back to the client is refused, invalid request
  metadata gets HTTP 200 and the wrong error code, and the unsupported-version error lists
  revisions the server does not support. agentgateway also adds an empty `_meta` object to every
  request it forwards, which the reference server takes as a 2026-07-28 request, so it refuses
  every 2025-11-25 `initialize` through the gateway; the test's relay removes the empty object,
  and the 2025-11-25 results above hold only with it removed. Servers that treat an empty
  `_meta` as meaningless are not affected. The exact checks are listed in
  `crates/behaviour-tests/mcp-conformance/`.

## How Cedar decides MCP requests

The companion service is the `ExtMcp` service of the `mcpGuardrails` processors that run on
every MCP request that can reach a server, and again on each tool list (tested end to end against the pinned image, the
companion service, and the example Cedar policies: `companion::mcp`).

- **Vocabulary.** Each tool is a Cedar action `<server>/<tool>` on resource
  `McpServer::"<server>"`, and the call's arguments are the context's `input`, as in Cedar's own
  MCP schema generator (`cedar-policy/cedar-for-agents`) and Amazon Bedrock AgentCore. The caller
  is the same `User` as for models, with team, organization, and roles. A policy that permits a
  server is enough to use it: tools and arguments need no declaration, and policies see the
  arguments as they were sent. See the Cedar policy service's
  [MCP tools](../crates/cedar-pdp/README.md#mcp-tools).
- **One rule, one reach.** A policy about one tool or argument never hides or blocks another tool. It
  does not apply to a call without the argument it reads. If the argument has another type, a
  `forbid` that names the tool refuses the call, and one about a whole server is skipped and the
  audit log says so.
- **Definition review.** Ordinary discovery records the full definition of each tool on each server, and new and changed definitions appear for review. By default (`record`) they stay usable, so adding a server or a routine server release stops nobody. The price is that an agent can see a changed description before a person does. A deployment or a single server can instead `require` approval of new tools and changed behaviour, or turn review `off`. A rejected tool stays unusable unless review is off. Review never grants access: each call also needs Cedar permission. See [Review MCP tool definitions](../crates/companion/README.md#review-mcp-tool-definitions).
- **Tool lists.** Cedar checks for each tool whether any set of arguments could be permitted, and review then withholds tools from what is left. For this question, Cedar's rules are shortened: conditions that depend on `context` are removed from `permit` rules. In a `forbid` rule, it keeps only terms that do not depend on `context`, and omits the rule if none remain. Each call is asked the same question first, so a tool that the policy hides cannot be called. The audit log has one record for each list, with the numbers of tools shown and hidden for each server. It does not say which tools one list showed. An administrator can ask why a caller does not see a tool, and gets the present answer to the same questions.
- **Current and older clients, without sessions.** One address serves clients of 2026-07-28, 2025-11-25, 2025-06-18 and 2025-03-26, because most clients and servers in use speak the older versions. Each request carries its own token or API key, `statefulMode: stateless` hands out no session ID, and one sent by a client is refused. Only `initialize`, `tools/list` and `tools/call` reach the hook and the servers. Some other methods bypass the hook or reach it only after the server acts, so the gateway answers them itself with the errors that clients expect. A 401 or 403 would make a client treat its sign-in as failed, instead of falling back to an older version.
- **Tool calls have a route of their own.** Callers with a token and callers with an API key share the routes, but listing and calling need one each. agentgateway sets its time limits for a whole route or backend, without conditions: a server that hangs must cost a list only seconds, while a tool may work for minutes. An answer is also held until it is complete when an expression that runs for it reads its body. Correcting the id of a failed tool list needs such an expression, and tool calls must not have it, so that their progress messages arrive as they are sent. Both routes have one address, and the second takes its sign-in, checks and servers from the first by reference.
- **Which servers work together.** Older clients reach servers that support an older version, and agentgateway makes the handshake with each server for them. To agentgateway, one server that does not support 2026-07-28 means that the whole path does not, and so does a proxy that answers discovery with 404 for a stopped app. That would move every client to an older version. The gateway therefore [answers discovery itself](../examples/agentgateway/README.md#the-gateway-answers-discovery-itself), without the hook, because the answer is the same for everyone. The price is that clients of 2026-07-28 do not see a server that supports only older versions, and are not told. agentgateway does not translate between versions, so that server needs an upgrade. A second address for such servers would keep them available, but people would have to know and configure two. See [which clients and servers work](../examples/agentgateway/README.md#which-clients-and-servers-work).
- **Handshake before the check.** For an older client's `tools/call`, agentgateway sends its handshake to the server before the hook runs. It carries the credential that server always gets, which token exchange issues for the caller, and nothing from the call. The companion has accepted the caller's credential by then, and refused a blocked key, but has not yet checked whether a person or a team is blocked, or whether the caller may call the tool. So a blocked person, or a key of a blocked team, can open a session at a server, if the gateway can get that server's credential for them, but gets no session ID and no call through. A refused call never reaches the server.
- **A failed server.** The backend's `failureMode: failOpen` leaves a failed server out of the list and keeps the others available. The caller is not told that the list is incomplete. Naming the server safely would need a check of whether this caller may know that it exists. The companion's metrics show it to an operator. A call to a failed server becomes a failed tool result that names the server, with the caller's own request id. The server's status and its sign-in challenge are not passed on, because a client would take them for the gateway's own. Once a server has begun an event stream, the gateway can no longer name it, because that needs an expression that would hold back the stream.
- **Time limits for servers.** One slow server must not use up the time that a client allows for the whole list, so each server has a shorter limit of its own to begin its answer. agentgateway has no such limit for one server's silence after that, only for the route's whole answer. A server that starts an answer and stops therefore fails the list for everyone, unless it has [routes of its own](../examples/agentgateway/README.md#a-server-that-goes-silent).
- **Refusals say why.** The caller is usually a model, so a refused call returns a code, what to do next, and a request ID for the audit log, as a tool result that reaches the model. The policy service's one answer about a call also says whether the caller is shown the tool. If not, the caller reads the same as for a tool that does not exist. See [the codes](../crates/companion/README.md#why-an-mcp-request-was-refused).
- **Failures.** If the policy service, the database or the audit log fails, the companion refuses the request and says that a retry may work. If the companion itself does not answer in time, the gateway refuses with status 503, or with JSON-RPC error -32603 if the companion had already named the caller.
- **Cedar is the only place access is decided.** Do not configure agentgateway's own MCP rules
  (`mcpAuthorization` and `expression` processors), and no telemetry expression may read tool
  arguments or results. The companion service records the
  caller, server, tool, and decision, never arguments or results.


## Credentials for MCP servers

Each MCP server receives a credential issued for it, never the caller's own token (tested end to
end in `companion::mcp`, which runs one server of each kind):

- **Token exchange** (RFC 8693) for a server that trusts the same identity provider: the target's
  `backendAuth.oauthTokenExchange` exchanges the caller's token for one issued for the server's
  audience, which names the user. Delegation (`act`) follows #84.
- **Stored key** for an external server that accepts only a bearer token or API key: the
  target's `backendAuth.key` reads it from a file, which the deployment mounts from its secret
  store. It works for callers with a token and with an API key; token exchange needs a user's
  token. agentgateway removes the caller's token or key before forwarding, sends the key only to that
  server, and never logs it. Never write a key into the configuration file (which any local
  user can read) or compute it from the request, and send a stored key only to a target reached
  over HTTPS (`https://` or `backendTLS`) without skipping certificate checks.
- **Never forward the caller's token.** agentgateway removes the token before forwarding. Do not configure `backendAuth.passthrough`, token retention, or expressions that copy the entire `jwt` object or its raw token. The exceptions are the fixed companion identity metadata and the verified exchange subject. Put MCP settings only on a dedicated listener. The [configuration guide](../examples/agentgateway/README.md#token-exchange-destinations) explains the issuer, endpoint, and audience settings.

A server with a stored key cannot tell callers apart, so Cedar decides every call to it as to any
server (refusing any call no policy permits), and the audit log records the caller of each call.

## Sending each model to its own server group

All model requests use one address. agentgateway runs listener-level (gateway-phase) policies
before it chooses a route, in this order: `jwtAuth`, `apiKey`, `extAuthz`, then `authorization`, and route matching sees the
headers an allowing `extAuthz` answer sets. The configuration uses that:

- The listener sends the JSON model and, for speech, input text in metadata. For
  `/v1/audio/transcriptions` and `/v1/images/edits` a conditional check sends the entire multipart body, up to the
  configured limit (at most 16 MiB). The companion extracts one model even when the file comes
  first. The authorization service permits 17 MiB for the body and message metadata.
  Two more metadata entries carry the token: `{'claims': jwt}`, which is null without a verified
  token, and `{'typ': <the token type expression>}`, which agentgateway leaves out when the token
  has no type. A key arrives in its header. Each server's backend-level check sends the caller the
  gateway check named (`extauthz.identity`) in place of these, so Cedar policies and budgets apply
  to the caller on every attempt (tested for a token and an API key, including retries).
- KServe names the model in the path, not the body, and binary tensor bodies have no model
  field. Under `/v2/`, the companion service reads the model only from the check request's path,
  for `/v2/models/{name}` and everything under it (`/ready`, `/infer`, `/versions/{version}/...`),
  never from the body, so it sees the same model as the server check; any other `/v2/` path names
  no model (tested).
  KServe groups are routes matching the group header under `/v2/`, whose servers pass requests
  through unchanged; their server check gets the model from
  `request.path.split('/')[3]` (tested with JSON and binary bodies).
- Each server group is a route matching `x-agw-plus-model-group` with that group's name. Its
  backend is an `ai` backend whose `groups` list the servers in priority order. Each server has a
  backend-level `extAuthz` with `protocol.grpc.context: {server: <label>}` and
  `protocol.grpc.metadata` set to `{'model': llm.requestModel}`.
- The route carries the retry policy, `attempts: 2` for 500, 502, 503, and 504, so a failing
  server is normally tried twice and the request then fails over to the next priority group
  (tested; see the rule, and its limit under heavy load, under [agentgateway behaviours](#agentgateway-behaviours-the-design-must-account-for)).
- The route sets `policies.ai.routes` for each API path it serves, for example
  `/v1/embeddings: embeddings`; without it, an `ai` backend on a route parses every request as a
  chat completion (tested for embeddings).
- The request id from the route check reaches every attempt's server check and the request's
  log record after a failover (tested), so the record that carries the request's usage can be
  linked to the audit records of all its attempts, and charged at the route of the last attempt
  allowed. KServe calls, the end-to-end failover scenario (`compose::kserve`), are charged per
  call.

The companion service owns the mapping from model to server group. The group header must only
ever come from the route check, because the group routes match any path under `/v1/` or `/v2/`:

- A request that names a model in a group is allowed with the group header, replacing any value
  the caller sent.
- A request that names a model in no group is refused, whatever header it carries (tested).
- A request that names no model is allowed only on a fixed list of exact paths: `/v1/models` and
  `/models`, and KServe's server-level `/v2`, `/v2/health/live`, and `/v2/health/ready`. Their
  exact-path routes go to the companion service. The check sets a new request id and removes any
  group and routed-model header the caller sent (`headers_to_remove` in the allowing answer), so only those routes can
  match (tested). Any other request that names no model is refused (tested, with a forged group
  header, for `GET /v1/foo`, `GET /v2/repository/index`, `GET /v2/models/`, and a chat request
  without a model).
- A request to any path other than those and the model APIs the policies have an action for
  (chat completions, the Responses API, embeddings, Anthropic messages, speech, transcription, image generation and editing, and KServe's inference, model metadata,
  and readiness paths) is refused with 404, whatever model it names. The group routes match any
  path under `/v1/` or `/v2/`, and agentgateway reads a path missing from `policies.ai.routes` as
  a chat completion, so without this rule other APIs would reach a server group (tested; see
  [Paths around the checks](#paths-around-the-checks)).
- When a server check refuses an attempt, that server receives nothing and the caller gets the
  check's answer (tested with a refused failover attempt).

**Cost.** The route check was already planned, so the design adds no call. Measured on a laptop
VM over 2,000 sequential requests against instant fakes, with the server check in every case:
the median request took 1.3 to 1.7 ms with no route check, 1.7 to 2.5 ms with a route-level
check, and 1.8 to 2.1 ms with the listener-level check; the slowest 1% took 1.9 to 5.3 ms, 2.7 to
10 ms, and 3.2 to 5.6 ms. Another benchmark was running on the same machine, so the slowest 1% is
noisy. Moving the check to the listener costs nothing measurable.

**Limits.**

- **Request body limits.** With multipart authorization enabled, `maxRequestBytes` must match the single gateway body limit, at most 16 MiB. The gateway holds the body before choosing a route only up to
  `frontendPolicies.http.maxBufferSize` (2 MiB by default; the example sets 16 MiB and writes it
  out). A larger body is left out of
  `request.body` in CEL, which marks the body as too large. The gateway refuses oversized
  uploads without forwarding a partial body. The tests for oversized JSON requests check for 413 before dispatch
  (`model_groups::bodies_over_the_buffer_limit_are_refused_with_413`,
  `gateway::a_body_over_the_size_limit_is_refused_with_413`). Set the limit to the largest request
  body the deployment accepts, for example one with images.
- **The server check sees the model the route check routed on.** The route check reads the model
  with its own expression, and each server check gets agentgateway's parsed model
  (`llm.requestModel`, or the path for KServe). The route check passes the model it routed on in
  `x-agw-plus-model`, replacing any value the caller sent, and the server check refuses with 400
  (`model_mismatch`) a request whose model differs, or that carries no routed model, so a request
  cannot reach a server under a model other than the one Cedar was asked about
  at the gateway (`gateway::a_model_other_than_the_routed_one_is_refused_at_the_server_check`).
- Routes are chosen per request by header, so the model list served by the `llm` section is not
  available; the companion service serves `/v1/models` instead.

**Other mechanisms checked.** Sending each request through the gateway twice, or giving each
server group its own path, was not needed. A top-level `policies` entry targeting the backend
agentgateway generates for an `llm` model (`llm:model:<id>`) does run an `extAuthz` check before
that model's server is called, but it depends on an internal name, and the check is silently
skipped when the model is reached through `llm.virtualModels`, which is how the `llm` section
fails over (both checked by hand). Route matches accept no CEL expression.

## Paths around the checks

No path through the deployment lets a caller reach a model, or change the gateway's
configuration, without sign-in, the Cedar check, and the budget check. Each way in is either
covered by the checks, disabled, or an accepted exception listed below with its reason. Test names
are in [`crates/behaviour-tests`](../crates/behaviour-tests/README.md) unless marked otherwise;
`compose::` tests run the whole Compose stack, and the "paths around the checks" part of
`compose::the_stack_starts_healthy_serves_the_first_slice_and_is_removed` is in
[`tests/compose/skip_paths.rs`](../crates/behaviour-tests/tests/compose/skip_paths.rs).

**Covered by every check:**

- **Chat completions, embeddings, and KServe inference.** Sign-in, then the gateway check
  (Cedar), then the server check before every attempt (Cedar and budgets)
  (`compose::the_stack_starts_healthy_serves_the_first_slice_and_is_removed`,
  `compose::kserve::kserve_models_are_checked_fail_over_and_are_charged_per_call`). Chat and
  embedding calls are charged from their reported usage, and KServe inference calls per call
  (see [Budgets](#budgets)).
- **Images.** JSON generation at /v1/images/generations and multipart editing at
  /v1/images/edits require sign-in, Cedar approval at both checks and remaining budget.
  They are charged from their usage (compose::images).
- **Speech and transcription.** `/v1/audio/speech` and `/v1/audio/transcriptions` require
  sign-in, the `speech` or `transcribe` action at both checks, and remaining budget at the
  server check. They are charged from their usage, nothing for usage without a rate
  (`compose::audio`).
- **Responses (`/v1/responses`).** Both streaming and non-streaming requests require sign-in
  and the Cedar `responses` action at both checks. The server check enforces budgets.
  The companion charges reported usage and records both decisions
  (`first_slice::responses_api_requests_are_checked_charged_and_budgeted`).
- **Anthropic messages (`/v1/messages`).** The same checks; agentgateway translates the request
  to a chat completion for the example servers, and the call is charged
  (`compose::` stack test, through `paths_around_the_checks_are_closed`).
- **KServe model metadata and readiness** (`/v2/models/{name}`, `.../ready`). Sign-in, Cedar's
  `list` action at both checks, and budgets with money left at the server check; they go to the
  model's server group. They are not charged, because they do not run the model (tested end to
  end).
- **The model lists** (`/v1/models`, `/models`). Sign-in at the gateway check, then the companion
  service answers with only the models Cedar allows, recording each decision
  (`compose::` stack test; `first_slice::the_model_list_shows_each_caller_only_the_models_they_may_use`).
  A list runs no model, so there is no budget to check.
- **KServe's server-level paths** (`/v2`, `/v2/health/live`, `/v2/health/ready`). Sign-in at the
  gateway check, which also refuses blocked callers; they name no model, so Cedar is not asked.
  They go to the companion service through exact-path routes, which answers them for the whole
  deployment once it finds the request's gateway check by its request id (claimed once, within
  10 seconds, as for the model list): `/v2` with the deployment's name and version and no
  protocol extensions (each model's servers decide those), `/v2/health/live` with
  `{"live": true}`, and `/v2/health/ready` with `{"ready": true}` while the companion service can
  check requests (503 otherwise). Whether one model's servers are ready is
  `/v2/models/{name}/ready`. They reach no model and are not charged (tested end to end, and in
  `companion::first_slice`).
- **Requests over HTTP/2 without TLS.** A request asking to upgrade to it (`Upgrade: h2c`) is
  answered over HTTP/1.1, because agentgateway ignores HTTP/2 upgrades since 1.8.0 (advisory
  GHSA-865q-jmwq-g7g3; the pinned release is 1.8.1), and a request that speaks HTTP/2 from its
  first byte is accepted by the listener; both are checked like any other request: 401 without a
  credential, and with one, sent on only after both checks (`compose::` stack test). agentgateway
  then speaks HTTP/2 to the model server as well, which the example servers do not, so in the
  example stack such a request fails with 503 after its checks; callers should use HTTP/1.1.

**Disabled:**

- **APIs this deployment does not check and price.** Image variations, audio translations, files, uploads, batches,
  fine-tuning, vector stores, moderations, legacy completions,
  rerank, token counting, and every other path that is not one of the model APIs above. The
  gateway check refuses them with 404 (`unsupported_path`) before a route is chosen, whatever
  model the body names and whichever policy the companion service is configured with (the unit
  tests of `crates/companion/src/check/routing.rs`; `compose::` stack test). Supporting one means
  adding its path to the companion service's actions, to `policies.ai.routes`, and to the
  policies, and making sure its usage is reported.
- **One model by its id** (`/v1/models/{id}`, `/models/{id}`). Refused with 404 at the gateway
  check (same tests). Serving it would take a prefix route to the companion service and a
  single-model variant of the model list; the list already tells a client which models it may
  use, so this is left until a client needs it.
- **MCP and agent-to-agent (A2A).** The model listener refuses both protocols. The dedicated MCP listener accepts only its MCP routes, all with the same sign-in and checks. Cedar controls tool access through the companion service. Do not configure agentgateway's own MCP authorization rules or expression processors. Logging, tracing, and metrics expressions must never read tool arguments, results, or request and response bodies.
- **Backends other than checked model servers.** On the model listener, configure only `ai`
  backends whose every server has a server check, and the `companion` service backend only for
  the companion service's exact-path routes. Do not configure dynamic backends (whose target
  comes from the request; advisory GHSA-8qfj-9cv9-8898 let such a route reach loopback addresses
  in 1.7.0), the `internal` backend that serves agentgateway's admin interface, named backends,
  services other than the companion's, `requestMirror` (a copy of each request to an unchecked
  backend), TCP and TLS gateways, separate `listeners`, and the sections that add any of these,
  such as `tcpRoutes`, `llm`, `backends`, and `ui`. Nothing checks this; it is a rule for
  reviewing configuration changes.
- **The check relay.** The gateway `checks`, listens on `127.0.0.1:9001` inside
  agentgateway's container, so no caller and no other container can reach it, and carries only
  the route that sends checks to the companion service's instances (see
  [the check relay](../examples/agentgateway/README.md#the-check-relay)). It has no sign-in or
  checks because every request on it is a check agentgateway itself sends; every gateway and
  server check goes through it, and no model route leads to it. Its own requests are left out of
  the access log export, so they never reach the companion service as cost reports
  (`compose::rolling`; behaviour test
  `check_relay::an_instance_restarting_under_steady_traffic_refuses_no_request`). The MCP gateway
  files have the same relay for their checks.
- **Optional voice backend.** Only when live voice is enabled, bind a private gateway to the
  companion-only interface. Permit only the realtime route to one configured TLS backend.
  No public route may reach that gateway. See [live voice](../crates/companion/README.md#live-voice).
- **Protocol switches other than HTTP/2.** agentgateway passes other upgrades, such as WebSocket,
  on to the server, which could turn the connection into a tunnel no check sees. The companion
  service refuses upgrades outside the dedicated live voice path with 400
  (`upgrade_not_supported`) (unit tests; `compose::` stack test, on the KServe inference path,
  which needs no body). A CONNECT request is refused and opens no tunnel (`compose::` stack test).
- **Unsafe settings.** Never configure a missing body size limit
  (`frontendPolicies.http.maxBufferSize`) or a gateway check model entry other than the one that
  marks a body over it, a server check whose model entry is not agentgateway's own reading of
  the model (`llm.requestModel`, or the KServe path), a failure mode that allows requests, a
  decision cache, a gateway's `jwtAuth` in any mode but `optional` (including the default, left
  out) or reading anything but `Authorization: Bearer`, a missing gateway or server check, a check
  sent anywhere but the companion service, token metadata that does not come from agentgateway's
  own verification, and a server check whose identity entry is not `extauthz.identity`. Nothing checks these
  settings; review every configuration change against them. A left-out `failureMode` refuses
  requests (`ext_authz_failure::` behaviour tests).
- **agentgateway's admin interface** (port 15000), which has no sign-in and can change keys,
  budgets, and models. It listens on the container's loopback address only, the port is not
  published, and a model server on the gateway's
  network cannot reach it (`compose::` stack test). If it is ever exposed, put sign-in in front of
  it.

**Accepted exceptions:**

- **agentgateway's readiness and metrics ports** (15021 and 15020) have no sign-in and listen on
  every interface of the container, because Docker's health check and metric scraping need
  them. They are read-only, are not published on the host, and
  are reachable only from the containers on the gateway's private networks, which include the
  model servers (`compose::` stack test). The metrics are counts, durations, token counts, and
  costs; they carry no credential.
- **The companion service's ports** (checks on 9000, cost reports on 4317, HTTP on 9100) have no
  sign-in of their own: a check request carries the identity agentgateway verified, and a cost
  report charges budgets. In the Compose stack they listen on every interface of the companion's
  container, and the containers sharing a network with it are agentgateway, the collector,
  Keycloak and, with the `mcp` profile, the tools gateway `agentgateway-mcp`
  (`gateway-private`), and Postgres and the Cedar policy service (`companion-private`).
  The ordinary model servers cannot reach them (`compose::` stack test). Anything that can reach them
  must be trusted like the gateway itself.
- **The admin interface from the containers beside the companion service.** In the Compose
  stack the admin port (9200) listens on every interface of the companion's container, so
  agentgateway, the collector, Keycloak, Postgres and the Cedar policy service can open
  connections to it directly, not only through the port published on 127.0.0.1. Restricting
  the listener to one network would need a fixed address on that network, which Compose can
  only give with a fixed subnet that may collide with the host's own networks, so it is not
  done. Every API request still needs a sign-in, with a verified token, an API key with admin
  access or a browser session: a request without one from another container gets 401
  (`compose::admin` stack test). Keep the admin port off networks shared with anything not
  trusted to try tokens or keys against it.
- **Changing the configuration agentgateway loads.** agentgateway loads its configuration file
  directly, mounted read-only, and reloads it when it is written in place (if file-change
  notifications reach the container), so an edit takes effect within seconds. Anyone who can
  write that file on the host can change what
  agentgateway enforces, so keep it under version control and review every change.
- **The demo identity provider** (Keycloak, published on 127.0.0.1 for the demo sign-in) is not a
  path to a model, but its admin console can change which roles and teams a user's token claims.
  Its demo administrator password must be replaced outside local testing.

**Covered by its own sign-in: the companion service's admin interface.** It changes budgets,
blocks users and teams and issues API keys, so it is closed to everyone but admins:

- **Its own port.** The example publishes an admin listener on 127.0.0.1:9200. It sends requests
  to both companion instances with the same connection failover as the check relay. The model
  listener has no route to it (`compose::admin` stack test). Requests to the admin listener
  stay out of access logs and usage reports because sign-in callbacks include temporary codes.
- **Its own sign-in.** Each request carries a browser session, an [API key with admin
  access](#identities-and-api-keys) or an access token, and no identity provider is needed for
  keys. The companion service verifies each access token itself: a signature by a key the issuer
  publishes over https (plain http only with a per-issuer opt-in meant for the demo stack, warned
  about at startup), used only with the algorithms that key is for; the issuer, audience, expiry, and start of validity; and
  the accepted token types per issuer, as for callers. Keys are cached and fetched again after 15
  minutes or for an unknown key (at most once a minute); when they cannot be had, it refuses with
  503 rather than guess. Only a claim value that a [role
  mapping](../crates/companion/README.md#role-mappings) names grants a role; the mappings are in the
  database, filled from `sign_in.admin_claims` at the first start. Every API operation
  names the permission it needs. Every API endpoint refuses with 401 a request that signs nobody
  in, with 403 a token or key that holds no admin role or permission, and with 403 a viewer on
  every changing endpoint (tested for every endpoint the OpenAPI document lists, against Postgres
  with a fake identity provider, `companion::admin`, and end to end with Keycloak,
  `compose::admin`).
- **Every change is recorded** in a table next to the audit log, under the same rule (no change,
  no removal of a record younger than six months), in the same transaction as the change, with
  the admin, the kind of actor, the interface, the time, and the target before and after. A
  change requested with an `Idempotency-Key` applies once however often it is sent within 24 hours. A change is made only at
  the version of
  the target the admin read, so the record says exactly what it replaced.
- **Changes apply at once, or within about a second.** Blocked flags are read at every gateway
  check and budgets at every server check, so those changes apply at every instance from the
  first check that starts after the API answers. The model registry, prices and role mappings are
  held in memory by each
  instance and read again when their data revision moves (each instance reads the revisions twice
  a second), so they apply at every instance within about a second; a request checked in that
  second may still see the previous state.

## Open-source and paid features

Solo.io sells an Enterprise edition. Its comparison page lists these features as Enterprise-only:
budgets on Kubernetes by user or group, the cost management interface, a built-in authorization
service with OPA, access control for the management interface, and long-term-support releases. MCP
tool modes, including Code Mode, are also Enterprise-only. This project assumes those features will
remain Enterprise-only and builds what it needs in its own services.

## Language

Both services are written in Rust.

- Cedar's main implementation is the Rust `cedar-policy` crate, including its policy validator. The
  Cedar policy service validates policies against a schema at startup. In Go's `cedar-go`, schema
  validation is still experimental (`x/exp/schema/validate`, with no API stability promise), and
  policy templates are not supported.
- agentgateway itself is written in Rust.
- The companion service limits throughput under load (see [Speed](#speed)), which favours a
  compiled language without a garbage collector.

## Speed

Measured on a laptop VM against an instant fake model server: agentgateway adds about 0.06 ms per
request and handled about 59,000 requests per second on 2 CPUs. Each authorization call to the
companion service added about 1.1 ms; the route and server checks together, including all companion
work, added about 2.5 ms. Running the route check before route selection, to choose each model's
server group, costs nothing measurable over a route-level check (see
[Sending each model to its own server group](#sending-each-model-to-its-own-server-group)), which
also gives the slowest 1% of requests in that measurement. Under load, the
companion service rather than the gateway limits throughput.

Measured on a shared laptop against an instant fake model server, with two gateways and the
[ledger prototype](ledger-prototype.md) doing both checks (6 budgets read from Postgres and an
audit record written and committed before each answer) and charging every request:

- One request at a time: 0.75 ms added at the median and 5.6 ms for the slowest 1%.
- 64 concurrent requests: about 7,200 requests per second (14,500 checks per second), with 7 ms
  added at the median and 15 ms for the slowest 1%; Postgres used about 2.5 CPU cores. The gateways
  alone handled about 54,000 requests per second.

The slowest answers wait for Postgres to flush its log to disk, so the companion service batches
its database writes (group commit) and needs storage with low, steady flush times.

**With Cedar.** Measured the same way on the same shared laptop, with both checks asking the
Cedar policy service, the two checks added 1.3 to 1.6 ms at the median and 2.7 to 13.8 ms for
the slowest 1% with one request at a time, and 7.2 to 7.3 ms and 15 to 29 ms at 64 concurrent
requests (7,015 and 7,340 requests per second), in two runs ten minutes apart. One of the two
runs had 143 refusals, in bursts, by the benchmark's 300 ms check timeout.

**Target.** The gateway check and the server check together add at most 10 ms at the median and
50 ms for the slowest 1% of requests at 64 concurrent requests, with at least 5,000 requests per
second across two gateway instances and no refusals caused by the companion service in steady
state.

**Measured on 2026-12-16.** On a quieter 12-core Apple M6 host with eight CPUs assigned to
Docker, the companion handled 7,557 requests per second at 64 concurrent requests. The two
checks added 6.45 ms at the median and 24.76 ms at the 99th percentile. With Cedar, the figures
were 6,524 requests per second and 7.65 / 31.29 ms added. All measured requests succeeded in
that first run. There were 96 refusals while warming up the fresh Cedar stack. A busier repeat
missed the throughput and latency targets and had refusals during measurement. Measure
cold starts and sustained traffic separately on the intended storage.

The direct ledger prototype handled 11,146 requests per second in the first comparison.
Matching the size of the companion's audit rows reduced prototype throughput by about 2%.
Adding the five corresponding indexes cost a further 16–19%. Keep the indexes for decision
IDs, charging and administrator lookups. Reading the model from the request and passing
identity information did not explain the whole gap. See the
[benchmark conditions and results](../crates/companion/README.md#speed).

## Order of work

1. Set up the repository, and turn the agentgateway behaviours listed above into tests.
2. Prototype the spend ledger and audit log, and measure them under load with two gateway
   instances. If the prototype misses its speed or overspend targets, change the design before
   building further. (Done: the overspend bound and the failure behaviour hold; speed was
   measured without a target, which #20 sets; see [the results](ledger-prototype.md).)
3. Build a first end-to-end slice: a signed-in caller, one chat model, one KServe model, one Cedar
   rule, one dollar budget, and an audit record.
4. Complete OAuth sign-in, token exchange, Cedar model access, dollar budgets, the admin interface,
   and KServe.
5. Add release images, upgrade checks, examples, and documentation.

## Evidence

- Khan, "Token Budgets: An Empirical Catalog of 63 LLM-Agent Budget-Overrun Incidents",
  arXiv:2606.04056, 2026: concurrent requests overshot an unprotected budget in 30 of 30 runs and
  disciplined approaches in 0 of 30. This project accepts a bounded overshoot instead, and measures
  it.
- Shaw, "No Decision Without a Record", arXiv:2611.40782, 2026: writing the audit record before
  answering lost no decisions under injected faults; an asynchronous write lost 7 acknowledged
  decisions in 5 of 5 runs.
- Sasidharan et al., "Governing Enterprise AI Traffic at Scale", arXiv:2610.35509, 2026: a production
  gateway on Envoy with the same split between proxy and policy service.
- Solo.io, "Differences from open source":
  https://docs.solo.io/agentgateway/kubernetes/latest/documentation/about/overview/
- agentgateway budget documentation:
  https://agentgateway.dev/docs/standalone/latest/llm/cost-controls/budget-limits/
- OpenID Foundation, "Authorization API 1.0": https://openid.net/specs/authorization-api-1_0.html
- cedar-go, "Comparison to the Rust implementation":
  https://github.com/cedar-policy/cedar-go#comparison-to-the-rust-implementation
