# Behaviour tests

These tests check that the pinned agentgateway release still behaves the way
[the design](../../docs/design.md) relies on. Each test starts the agentgateway image in Docker
with its own configuration, points it at fake servers running inside the test process, and checks
what the gateway does. Every upstream the gateway is configured to call is one of these fakes, so
the tests need no internet access or accounts.

A firewall stops each gateway from reaching anything except the test process. So if an
agentgateway upgrade starts opening connections of its own, for example to fetch a price list or
report usage, they never reach the internet, and a feature that depends on them fails in the
tests. A refused attempt that the gateway quietly ignores does not fail most tests, but the
firewall counts every refusal (`Gateway::refused_packets`), and the egress test checks that a
freshly started gateway has made no refused attempts. Each gateway
runs in a network owned by a small holder container: the Kubernetes `pause` image, pinned in
[`deploy/test-network-holder.image`](../../deploy/test-network-holder.image). Before the gateway
starts, a one-off container from
[`deploy/test-firewall.image`](../../deploy/test-firewall.image), Kubernetes' minimal `iptables`
image, loads rules into that network. The rules allow connections only to the gateway's own
loopback interface and to the Docker host, where the fakes listen, and refuse everything else
immediately. The Docker host's address is read from the holder's `/etc/hosts`, because it differs
between Linux, Colima, and Docker Desktop. The Docker host itself is allowed, so a service
listening on the test machine is still reachable. A test that gives the gateway a database names
that container's address with `Gateway::start_reaching`, and only that container is added. The
Compose stack tests run the example deployment on its own networks and are not covered by this
firewall.

The image is pinned in [`deploy/agentgateway.image`](../../deploy/agentgateway.image). To test
another release, follow [Upgrading agentgateway](../../docs/upgrading-agentgateway.md), which also
has the command CI uses to check the image's signature.

## Running them

Docker must be running. From the repository root:

```sh
cargo test -p behaviour-tests --locked
```

Some tests also run the official Postgres image, pinned in
[`deploy/postgres-test.image`](../../deploy/postgres-test.image) and used only by the tests. The
first run pulls these images and the two firewall images. Every test uses its own container, fake servers, and ports, so the
tests run in parallel. Containers are removed when each test ends, including when it fails; a
failing test prints the gateway's logs. If a run is interrupted, find leftover containers with
`docker ps -a --filter label=agentgateway-plus-plugins.behaviour-tests=true`.

The workspace's unit tests leave these out: `cargo test --workspace --exclude behaviour-tests`.

Each container's configuration directory is created under `target/behaviour-tests/` in the
checkout, because Docker on macOS (Docker Desktop or Colima) can only mount some host directories
into its virtual machine, and the project checkout is normally one of them.

### The MCP conformance suite

The MCP session and conformance tests describe the pinned gateway in isolation, including sessions. The companion tests cover the MCP example, which serves current and older protocol versions without sessions.

`mcp_conformance` runs the official [MCP conformance suite](https://github.com/modelcontextprotocol/conformance)
through the gateway against the suite's own reference server, for each protocol revision the
suite has requirements for (2025-11-25 and 2026-07-28). Both are Node.js programs, so the test is
ignored by default and CI's `mcp-conformance` job runs it. To run it locally, with Node.js 24:

```sh
read -r repository _ commit < deploy/mcp-conformance.ref
checkout="$(mktemp -d)"
git init --quiet "$checkout"
git -C "$checkout" fetch --quiet --depth 1 "$repository" "$commit"
git -C "$checkout" checkout --quiet FETCH_HEAD
(cd "$checkout" && npm ci --ignore-scripts && npm run build)
(cd "$checkout/examples/servers/typescript" && npm ci --ignore-scripts)
MCP_CONFORMANCE_DIR="$checkout" cargo test -p behaviour-tests --locked --test behaviour \
  mcp_conformance -- --ignored --nocapture
```

The reference server runs on the test machine and the gateway reaches it through a relay in the
test process, which changes only two things: it sets `Host: localhost`, because the reference
server refuses other host names and agentgateway does not let an MCP target's `Host` be changed,
and it removes the empty `_meta` object agentgateway adds to every request, which the reference
server would otherwise take as a 2026-07-28 request (see the comments in the test). The checks
agentgateway is known to fail are listed, each with its reason, in
[`mcp-conformance/`](mcp-conformance/), one file per revision. The suite fails the test for any
other failure and for a listed check that passes, so the lists stay current; scenarios the suite
only reports (extensions such as tasks, and pending ones) never fail it.

### The official MCP libraries

`official_libraries` runs the official TypeScript client and server libraries, at the versions
pinned in [`mcp-clients/`](mcp-clients/), through the MCP example. CI's `mcp-conformance` job runs
it. To run it locally, with Node.js 24:

```sh
npm ci --prefix crates/behaviour-tests/mcp-clients --ignore-scripts
cargo test -p behaviour-tests --locked --test companion official_libraries -- --ignored
```

## What is tested

Tests are in [`tests/behaviour/`](tests/behaviour/).

| Behaviour | Test |
|---|---|
| `jwtAuth` in strict mode rejects a request without a token (401). | `token_checks::strict_jwt_auth_rejects_a_request_without_a_token` |
| An `authorization` rule reading the token header accepts `typ` `at+jwt` and `application/at+jwt` and rejects `JWT`. | `token_checks::authorization_rule_accepts_only_access_token_types` |
| A backend-level `extAuthz` check runs once before every server attempt: on each retry of the same server and on failover to the next priority group. Each check carries the server's fixed label, the requested model, and the request id the route check handed out. | `backend_checks::backend_ext_authz_runs_on_every_retry_and_failover_with_the_server_label_and_model` |
| A backend check that refuses a retry or a failover attempt stops it before it reaches the server: the caller gets the refusal and the refused server receives nothing. | `backend_checks::a_refused_backend_check_stops_a_retry_or_failover_before_it_reaches_the_server` |
| With a 300 ms timeout and the default failure mode, a slow or unreachable authorization service gets the request refused (403) at the route level. | `ext_authz_failure::route_level_ext_authz_refuses_when_the_service_is_slow_or_unreachable` |
| The same at the backend level. | `ext_authz_failure::backend_level_ext_authz_refuses_when_the_service_is_slow_or_unreachable` |
| The example's check relay (its loopback-only gateway, its route, and the companion `service` with `workloads` naming two fake instances by host name): with steady traffic, stopping each instance in turn as a server stops on a stop signal, and starting it again on its port, refuses no request; a restarted instance is used again once its eviction has passed; and each request is checked exactly once, so a check is tried again only after a failed connection. | `check_relay::an_instance_restarting_under_steady_traffic_refuses_no_request` |
| A route with the exact path `/v1/models` takes priority over agentgateway's own model list. | `routing::exact_v1_models_route_takes_priority_over_the_built_in_model_list` |
| A custom price set in `config.modelCatalog` is the request cost in the access log and its OTLP export (`agw.ai.usage.cost.total`, as text) and in `agentgateway_gen_ai_client_cost_usd_total`, and the report carries the id the checks saw. | `cost_reports::custom_price_is_the_reported_cost_with_an_id_the_checks_saw` |
| A custom price for a model name replaces the built-in price for that model. | `cost_reports::custom_price_replaces_the_built_in_price` |
| A built-in model's price tiers survive an overlay that sets only its rates (a reply served at the `priority` tier is charged at the built-in priority rate), and tiers with empty rates for every service tier in the overlay replace them, so our rates apply. | `cost_reports::built_in_tiers_survive_an_overlay_unless_replaced_with_neutral_ones` |
| A model with no price is reported with token counts but no cost field and no cost metric; its price lookup counts as `Missing`. | `cost_reports::model_without_a_price_is_reported_without_a_cost` |
| A price changed in `config.modelCatalog`, and a price given to a model that had none, apply to the next request while the same gateway keeps running, so a change to agentgateway's own price list needs no restart. | `cost_reports::a_catalog_price_change_applies_without_a_restart` |
| An API key created through the admin API is stored in Postgres, and its metadata, including its team, reaches the `extAuthz` check. | `api_key_metadata::api_key_metadata_from_postgres_reaches_ext_authz` |
| Keys can only be stored in Postgres for the `apiKey` policy of the `llm` section. | `api_key_metadata::postgres_api_keys_need_the_llm_section_api_key_policy` |
| A model in the `llm` section cannot use a backend that carries a check, so requests with a Postgres-stored key get no backend-level check. If this test fails after an upgrade, revisit the API key decision in the design. | `api_key_metadata::llm_section_models_cannot_use_a_backend_with_a_check` |
| Metadata of keys written in the configuration file, as `key` or as `keyHash: sha256:<hex>`, reaches both the route-level and the backend-level check. | `api_key_metadata::static_api_key_metadata_reaches_route_and_backend_checks` |
| Without `protocol.grpc.metadata`, the checks carry no key metadata. | `api_key_metadata::api_key_metadata_is_not_sent_without_the_metadata_setting` |
| With optional token sign-in and no `apiKey` policy, a key the gateway does not know reaches the first check, also beside a verified token; the server receives it unless the check removes it. A key or other non-token in `Authorization` is refused before any check. | `identity_handoff::an_unverified_key_reaches_the_first_check_beside_optional_oauth` |
| Without token sign-in, a key in `Authorization: Bearer` reaches the first check, which can remove it. | `identity_handoff::a_bearer_key_reaches_the_first_check_when_oauth_is_off` |
| The identity the first check returns as metadata reaches the server check before every retry and fallback, on chat and on KServe, even when server checks return metadata of their own, and the first check is not asked again. | `identity_handoff::identity_reaches_every_attempt_on_chat_and_kserve` |
| Headers, body fields and query parameters that look like an identity change nothing about what later checks receive. | `identity_handoff::a_caller_cannot_supply_or_replace_the_identity` |
| A live voice upgrade with a key: the server check receives the identity and the server no key. | `identity_handoff::a_live_voice_upgrade_carries_the_identity_and_not_the_key` |
| A condition on `apiKey` sends no upload body to the check, and reads no speech details, for a key the gateway does not verify. A condition on the key header sends the upload body, also for an unknown key. | `identity_handoff::upload_bodies_reach_the_check_only_when_the_condition_counts_an_unverified_key` |
| On MCP routes, the identity from a route check reaches the MCP policy hook for every method it is asked about, on current and older protocol versions, and no server receives the key or token. | `identity_handoff_mcp::identity_reaches_the_mcp_hook_on_every_protocol_version` |
| On MCP routes too, a caller cannot supply the identity, and sign-in answers the protected resource metadata path without asking the route check. | `identity_handoff_mcp::an_mcp_caller_cannot_supply_or_replace_the_identity` |
| A 401 from the route check, and its `WWW-Authenticate` header, reach the caller. Every sign-in address of the example is answered without asking the route check. | `identity_handoff_mcp::the_route_check_can_start_a_sign_in` |
| `/v1/embeddings` requests reach the model server, and a priced model's cost appears in the OpenTelemetry log record and the standard output access log; an unpriced model gets no cost. | `embeddings::embedding_requests_are_routed_and_priced` |
| KServe server groups configured as `ai` providers with `routes: {"*": "passthrough"}` fail over from a failing group (503) to a working one within the same request when the route retries twice (two attempts at the failing group, then the working one), and every attempt, at the failing group and the working one, receives the path, body, `Content-Type`, and `Inference-Header-Content-Length` byte for byte, for a JSON body and a binary tensor body (each on its own gateway). | `kserve::kserve_groups_fail_over_and_pass_requests_through_unchanged` |
| Without retries, the first request to a failing group gets that group's error, and later requests go to the next group (see below). | `kserve::without_retries_the_first_request_to_a_failing_kserve_group_gets_its_error` |
| Each KServe group exchanges the caller's token (RFC 8693, read from `jwt.rawToken`) for one with its own audience; the caller's token never reaches a KServe server. | `kserve::kserve_groups_exchange_the_caller_token_for_their_own_audience` |
| With the plain, redacted `jwt.rawToken` as the subject token, agentgateway refuses the request with 400 and never calls the token endpoint. | `kserve::token_exchange_from_the_redacted_raw_token_refuses_the_request` |
| The access log record exported over OTLP for a KServe call passed through carries no cost and no token counts, but carries the request id copied from the header, the path without its query (`url.path`), and the status answered to the caller (`http.response.status_code`), for inference, metadata, and failed calls alike; the companion service charges KServe calls from these records. JSON and binary inference answers reach the caller byte for byte as the server sends them. | `kserve::kserve_access_log_records_carry_the_path_and_status_and_no_cost` |
| Each chat server group exchanges the caller's token for one with its own audience; the caller's token never reaches a chat server. | `token_exchange::chat_groups_exchange_the_caller_token_for_their_own_audience` |
| A failed exchange refuses the request, which never reaches the server, and is not retried on a route that retries 502. By itself agentgateway answers the identity provider refusing the exchange (400) with 400 `invalid request`, refusing the gateway's client credentials (401) with 500 `backend authentication failed`, and a server error (503) or an unreachable token endpoint with 502 `backend authentication failed`; with the example's `transformations` policy (read from `examples/agentgateway/config.yaml`, the same on both of its routes with token exchange) the caller gets the same statuses with a JSON error of type `token_exchange_refused` or `token_exchange_unavailable`. A request with no token to exchange (as from an API-key caller) does not call the token endpoint; with the policy the caller gets 400 with a JSON error of type `token_required`. At the default log level the request's log entry names the cause of the 5xx failures, and only `invalid request` for a refusal. | `token_exchange::a_failed_token_exchange_refuses_the_request_and_tells_refusal_from_unavailability` |
| The example's policy for failed exchanges changes nothing else: with and without it, a successful and a streamed chat, a model server's 400 and 503 answers, and a server check's 400 and 403 refusals reach the caller with the same status, content type, and body. | `token_exchange::explaining_failed_exchanges_leaves_every_other_answer_unchanged` |
| A plain route with several backends does not fail over from a failing backend to a healthy one. | `routing::plain_route_with_several_backends_does_not_fail_over` |
| `/v1/messages` requests go upstream as `/v1/chat/completions` to a `custom` provider with `formats: [completions, embeddings]`, and as `/v1/responses` to the `openAI` provider. | `routing::messages_requests_go_upstream_as_chat_completions_or_responses_by_provider` |
| Changes to the configuration file take effect without a restart. | `config_reload::configuration_file_changes_apply_without_a_restart` |
| Responses API requests, unary and streaming, reach the server's `/v1/responses` unchanged; the server check sees the model; the access log reports the token usage of the reply (of `response.completed` when streaming) and its cost at the token rates. | `request_types::responses_api_requests_pass_through_and_are_priced_by_tokens` |
| To a provider that accepts only chat completions, Responses API requests, unary and streaming, go upstream as chat completions to `/v1/chat/completions` and the reply comes back in the Responses format (a translated stream names every event `event` in its `event:` lines; the type is in each `data:` line); the chat completion's usage is reported and priced. | `request_types::responses_api_requests_are_translated_for_a_chat_completions_provider` |
| Image generation (JSON) and edits (multipart, file before model) reach the server unchanged, the upload byte for byte; the server check sees the model from the body or the `model` form field; the reported token usage (text and image input tokens, image output tokens) is priced at the token rates. | `request_types::image_requests_pass_through_unchanged_and_are_priced_by_reported_tokens` |
| Conditional authorization sends the full binary upload to the gateway check and omits the raw body for JSON. | `request_types::gateway_check_receives_only_multipart_bodies_in_full` |
| Speech and transcription (multipart) reach the server unchanged and the server check sees each model; the speech reply's audio reaches the caller unchanged and is reported with a cost of zero even for a priced model; a transcription reply reporting `usage.type: duration` is reported with its audio seconds and priced per minute (`perAudioMinute`), and for a model with token rates but no minute rate it is reported with a cost of zero rather than none. | `request_types::speech_is_not_priced_and_transcription_is_priced_by_audio_length` |
| A realtime WebSocket session is upgraded and reaches the server with the model in the query string, which the log record names; the server check sees no model; of two `response.done` events only the last one's usage is reported and priced, in one record written only when the connection closes. | `request_types::realtime_keeps_only_the_last_responses_usage_and_logs_when_the_session_ends` |
| Which usage counts and route details each report carries, for OpenAI chat completions (unary and streamed) and Responses, Anthropic messages, embeddings, image generation, speech, and transcription by duration and by tokens, through the `custom`, `openAI`, and `anthropic` providers: input tokens always include cache reads and writes; cache reads and writes, reasoning tokens, and input and output audio tokens are reported on their own; image input splits into text and image tokens and the service tier is known only through fields the access log adds (`llm.inputImageTokens`, `llm.inputTextTokens`, `llm.serviceTier`, the last for hosted providers only); image counts, speech characters, web searches, and the split of cache writes by how long they are kept are never reported. Each request has exactly one report, after a failover too, and a header the server check sets on an attempt reaches the report of the attempt that answered. The exact reports are in `tests/behaviour/usage_kinds.expected.json`. | `usage_kinds::reports_show_which_usage_counts_and_route_reach_the_companion` |
| A 429 denial with a body and a `retry-after` header reaches the caller unchanged from the route-level and the backend-level check, and the model server is not called. | `budget_refusals::route_level_budget_refusal_reaches_the_caller_unchanged`, `budget_refusals::backend_level_budget_refusal_reaches_the_caller_unchanged` |
| The request id handed out by the route-level check cannot be chosen by the caller; the trace id can. | `cost_reports::caller_cannot_choose_the_request_id_but_chooses_the_trace_id` |
| An explicit `config.standardAttributes.user` is the user (`agentgateway.user`) in the access log and its OTLP export; without it, the token's email is used. | `cost_reports::explicit_standard_user_attribute_is_the_recorded_user` |
| A listener-level `extAuthz` runs before a route is chosen and a header set by its allowing answer chooses the route, so two models sent to one address reach two server groups; a group header sent by the caller is replaced; a model without a group is refused before any server is called, even with a forged valid group header; a caller's request id is replaced, so the server and the OTLP record see only the issued one. | `model_groups::each_model_reaches_its_own_server_group_through_one_entry_point` |
| The backend-level `extAuthz` on each server of an `ai` backend runs before every attempt, including a retry and a failover to the next priority group within the same request (with `attempts: 2`), with the server's label and the model; the listener-level check runs once per request, and the request id it hands out reaches every attempt's check and the request's one OTLP record. Every attempt's check also sees the caller's token claims, or an API key's team. | `model_groups::server_check_runs_before_every_attempt_including_retries_and_failover` |
| A request that names no model cannot reach a server group, even with forged group and request id headers: `GET /v1/foo`, `GET /v2/repository/index`, `GET /v2/models/`, and a chat request without a model are refused, and `/v1/models`, `/models`, `/v2`, `/v2/health/live`, and `/v2/health/ready` reach only their exact-path routes, with the caller's headers removed. | `model_groups::requests_without_a_model_cannot_reach_a_server_group` |
| Sign-in at the listener, before the check: `jwtAuth` (`optional`) on `Authorization: Bearer`, then `apiKey` (`optional`) on `x-api-key` only. An expired, not yet valid, or malformed token, a token signed by an untrusted key, or with HS256 using the issuer's published public key (PEM) as the shared secret (the algorithm-confusion attack), from another issuer, or for another audience, an unknown key, a known key sent as a token, a valid token sent as a key, and an invalid credential sent with a valid one of the other kind are refused with 401 before the check, so unverified claims never reach it; a request with no credential, with a valid token and a known key together, with a verified token whose type is not in the default accepted list (`JWT`, or no type), or with a known key without a team reaches the check, which refuses it with 401; a valid token of either accepted type (`at+jwt`, `application/at+jwt`) or a known key is routed, both the gateway check and the server check see the token's claims and type or the key's team, and the credential does not go upstream. | `model_groups::gateway_check_requires_a_verified_token_or_api_key` |
| When the identity provider rotates its signing key (publishes a new key, signs with it, and stops publishing the old one), the running gateway picks the change up without a restart: once agentgateway has fetched the key set again, a token signed with the new key is accepted and a token signed with the old key is refused. agentgateway refreshes the key set when its `Cache-Control: max-age` runs out, but at most once a minute, and every 15 minutes without the header; the fake issuer asks for one second, so the test takes about a minute. | `model_groups::signing_key_rotation_is_picked_up_without_a_restart` |
| KServe requests, with JSON and binary bodies, reach their group by the model in the path (`/v2/models/{name}/...`), with the body and each describing header (`Content-Type`, `Inference-Header-Content-Length`) arriving once and unchanged, and the server check carrying the label and the model; a valid KServe path whose body names another grouped model goes to the path's group, and both checks see the path's model; a KServe model in no group is refused, and under `/v2/` a body naming a grouped model counts for nothing on any other path, even with a forged group header. | `model_groups::kserve_requests_reach_their_group_by_the_model_in_the_path` |
| When the listener-level check's service is slow or unreachable (300 ms timeout, default failure mode), every request is refused with 403 well before agentgateway's 2 s default timeout (the test allows 1.5 s), with or without a valid token and on the model-list path, and no server check, server, or companion route is reached. | `model_groups::gateway_check_refuses_when_its_service_is_slow_or_unreachable` |
| When a server check refuses an attempt (here the failover attempt), that server receives nothing and the caller gets the check's answer. | `model_groups::a_refused_server_check_keeps_the_request_from_that_server` |
| `/v1/embeddings` takes the same path to its group, with the server check, and its OTLP record carries the cost of the priced model and the request id. | `model_groups::embedding_requests_reach_their_group_with_a_server_check_and_a_cost` |
| The listener-level check sees the model only in request bodies within `frontendPolicies.http.maxBufferSize`; for a larger body `request.body` is left out, the model entry `has(request.body) ? {'model': json(request.body).model} : {'bodyTooLarge': true}` sends the mark, and the check refuses the request with 413, a KServe binary inference body included; a request without a body (the model list) is not marked. | `model_groups::bodies_over_the_buffer_limit_are_refused_with_413` |
| The example configuration in `examples/agentgateway/config.yaml` loads with no warnings, and refuses requests it cannot check (see [its README](../../examples/agentgateway/README.md)). | `examples::example_configuration_loads_and_refuses_unchecked_requests` |
| The harness's own guarantee: a gateway under test reaches a fake in the test process, but its connections to another container and to an internet address are refused immediately by its own firewall, whose refusal counter goes up for each and is zero before them. A control gateway whose firewall also allows the other container reaches it. | `egress::gateway_reaches_the_test_process_and_nothing_else` |
| With `config.adminAddr` left out, the admin interface (which has no sign-in) cannot be reached from outside the container, while one set to every interface can; any configuration that leaves the setting out relies on this default. | `defaults::admin_interface_left_unset_listens_on_loopback_only` |
| Several MCP servers behind one endpoint: with more than one, each tool name gets the server's name and `_` before it, so two servers can offer the same tool name; a call reaches only the named server, which sees its own name; a name without a known prefix is refused and reaches no server; with one server, names are unchanged. | `mcp_servers::servers_behind_one_endpoint_get_tool_names_prefixed_with_the_server_name` |
| Without a session key, the MCP session id is the servers' own session ids in readable base64url; a request without it is refused with 400; a made-up id is accepted and passed on to the server; `DELETE` is passed on to each server with its own session id, and afterwards the gateway still accepts the same id and sends it on. | `mcp_servers::session_ids_without_a_session_key_are_readable_and_can_be_made_up` |
| With `config.session.key`, the session id does not reveal the server sessions (agentgateway encrypts it) and a made-up or altered id is refused with 404 before any server is called. | `mcp_servers::session_ids_with_a_session_key_are_opaque_and_cannot_be_made_up` |
| An MCP server with `backendAuth.key` receives that key, and one with token exchange a token exchanged for its audience; the caller's token reaches neither. A session is not bound to its caller: another signed-in caller presenting the session id is served within the first caller's server session, with a token exchanged from their own token. | `mcp_servers::each_server_gets_its_own_credential_and_sessions_are_not_bound_to_the_caller` |
| The OTLP access log record of a tool call carries `mcp.method.name`, `mcp.target`, `gen_ai.tool.name` (without the prefix), `mcp.resource.type`, `mcp.session.id` (the client's id), and `jwt.sub`; the record of a call the gateway refuses carries `error`; the `initialize` record carries a different session id; `agentgateway_mcp_requests_total` counts the call by method, server, and tool. | `mcp_servers::tool_calls_are_recorded_with_the_server_tool_session_and_caller` |
| MCP sign-in with a standards-only authorization server and no `provider`: 401 with `WWW-Authenticate: Bearer resource_metadata="..."` (adding `error="invalid_token"` for another audience, an expired token, another issuer (signed with the trusted key), or an unknown key); the protected resource metadata names the configured resource and the issuer whatever the `Host` header; the issuer's own metadata names the same issuer; a valid token is accepted and does not reach the server; a valid session id without a valid token is refused with 401. | `mcp_sign_in::sign_in_follows_the_mcp_authorization_specification` |
| Without a configured `resource`, the protected resource metadata and the 401 challenge are built from the request's `Host` header. | `mcp_sign_in::without_a_configured_resource_the_metadata_follows_the_host_header` |
| Without a configured provider adapter, setting `clientId` switches the advertised authorization server to the gateway, and `authorizationServers` can override the issuer. | `mcp_sign_in::client_id_and_metadata_can_override_the_advertised_issuer` |
| When the configured resource points to `/tools` and the request uses `/mcp`, the gateway 401 challenge points to the metadata for `/mcp`, while the document advertises `/tools`. | `mcp_sign_in::challenge_uses_the_request_path_even_if_the_resource_path_differs` |
| The `mcpGuardrails` request hook sees each `tools/call` with the unprefixed tool name, its one server, the arguments, the caller's headers without the token, and its `metadata` values (such as `jwt.sub`); a refusal reaches the caller as a tool result with `isError: true` and the server is not called; the hook can replace the arguments or set headers on the request to the server. | `mcp_guardrails::the_hook_sees_every_tool_call_and_can_refuse_or_change_it` |
| The hook takes a call and a tool list of more than 4 MiB, gRPC's usual message limit, when the gateway's body limit allows them. | `mcp_guardrails::the_hook_takes_calls_and_lists_over_4_mib` |
| The `tools/list` response hook runs once on the combined list (prefixed names, every server) and its replacement is what the client sees; a tool hidden from the list can still be called by name. | `mcp_guardrails::the_hook_can_filter_the_tool_list_but_hidden_tools_stay_callable` |
| With the default `failClosed`, an unreachable hook service, a gRPC error, or an answer slower than the processor's 300 ms `requestTimeout` refuses the call with JSON-RPC error -32603 `guardrail check failed` within 1.5 s and calls no server (the failing and slow services did receive the check); a failing tool-list hook gives the client the same error instead of the list; a 2-second answer without that setting is waited for; `failOpen` lets the call through when the service is unreachable. | `mcp_guardrails::an_unavailable_hook_refuses_calls_unless_set_to_fail_open` |
| The official MCP conformance suite, through the gateway to its reference server, passes every check revisions 2025-11-25 and 2026-07-28 require, apart from the checks listed in `mcp-conformance/` (run by CI's `mcp-conformance` job). | `mcp_conformance::the_official_conformance_suite_passes_through_the_gateway` (ignored by default) |

### Matching a cost report to its checks

agentgateway does not give the checks and the cost report a shared id of its own that a caller
cannot influence. The `id` field of the check request (`attributes.request.http.id`) is a new
random value for every check, even for two checks of the same request. With tracing turned on, the
checks see a `traceparent` header and the OTLP record carries the same trace id, but a caller that
sends its own `traceparent` header chooses that trace id, so two requests can share it.

So the route-level check hands out the id. It allows the request with an `OkHttpResponse` header
that replaces any header of the same name the caller sent:

```text
x-agw-plus-request-id: <new random id from the authorization service>
```

agentgateway adds the header to the request before the backend runs, so the backend-level check
before each attempt sees it, and the model server receives it. The access log copies it into a
field, which the OTLP export also carries because `otlp.fields` is not set:

```yaml
frontendPolicies:
  accessLog:
    add:
      agw_plus.request_id: 'request.headers["x-agw-plus-request-id"]'
    otlp:
      host: <collector>:4317
```

### Cost reports

- The access log and its OTLP export write `agw.ai.usage.cost.total` as text (for example
  `"0.025"`), not as a number. Token counts are numbers (`gen_ai.usage.input_tokens`,
  `gen_ai.usage.output_tokens`).
- A custom price is a `config.modelCatalog` entry without `metadata`, which agentgateway applies on
  top of its built-in catalog. Prices are looked up by provider id and model name: the `openAI`
  provider is `openai`, and a `custom` provider is `custom` unless `providerOverride` is set.
- The OTLP record has no trace id unless tracing is turned on.

### API keys and their metadata

Keys live in Postgres when the gateway has `config.database.url` set to a Postgres URL and
`config.storage.mode: hybrid`, and the `llm` section has an `apiKey` policy (it may list no keys).
A key is created with `PUT /api/config/resources/llm.apiKey` on the admin API, with a body such as
`{"resources": [{"value": {"key": "...", "metadata": {"name": "...", "team": "blue"}}}]}`. It is
stored as a row of kind `llm.apiKey` in the `agw_config_resources` table and reaches the traffic
path a moment later. The tests run the official `postgres` image, pinned by digest in
[`deploy/postgres-test.image`](../../deploy/postgres-test.image), without publishing a port.

The check request carries no key metadata by default: without `protocol.grpc.metadata`, the checks
of an API-key request have an empty `metadata_context.filter_metadata` (tested). According to
agentgateway's source, it holds only `envoy.filters.http.jwt_authn` with the token's claims when a
token was verified. The policy adds the key's metadata with a CEL expression:

```yaml
extAuthz:
  host: <companion service>
  protocol:
    grpc:
      metadata:
        agw_plus: "{'apiKey': apiKey}"
```

The check then has `metadata_context.filter_metadata["agw_plus"].apiKey` with each metadata field
of the key (`name`, `team`, `user`; keys created through the admin API also have agentgateway's own
`agentgateway.dev/id` and `agentgateway.dev/createdAt`) and `key: "<redacted>"`. The `authorization` header holding the key is
removed before the check, so the authorization service never sees the key itself.

agentgateway 1.8.1 stores keys in Postgres only for the `llm` section's `apiKey` policy; with only a
route-level `apiKey` policy the admin API answers `409 DB-backed API keys require
llm.policies.apiKey`. The `llm` section has a request-level `extAuthz` policy but no backend-level
one, so requests with a Postgres-stored key get the request-level check but no check before each
server attempt. Keys written in the configuration file under a route's `apiKey` policy do get both,
so the deployment uses those (see the design).

### Reading the token type from CEL

agentgateway 1.8.1 does not give CEL access to the token header: `jwt` holds only the verified
claims and `jwt.rawToken`, the token as the caller sent it. The token type rule therefore decodes
the header from the raw token:

```cel
unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ in ["at+jwt", "application/at+jwt"]
```

`unvalidatedJwtPayload` decodes the middle part of a `header.payload.signature` string, so placing
the real header as the middle part of a dummy token decodes the header. `jwtAuth` has already
verified the token's signature by the time `authorization` runs. A token with no `typ` is refused.

### Telling servers apart in the backend check

agentgateway gives every provider in an `ai` backend the same backend name, so a backend-level
check cannot tell which server is about to be tried. Each provider therefore carries its own
`extAuthz` policy with a fixed label in `protocol.grpc.context`, which arrives as the check
request's `context_extensions`. The requested model is sent with
`protocol.grpc.metadata: {companion: "{'model': llm.requestModel}"}`, which arrives in
`metadata_context.filter_metadata`.

### The first request to a failing KServe group

agentgateway's documentation says the first request to a failing server returns its error, and
failover applies from the next request. On 1.8.1, with no `retry` policy on the route, that is
what happens: on every run, the first request went only to the failing group and the caller got
its 503. The failure takes that server out of rotation, and the next request normally goes to the
next group. agentgateway takes the server out of rotation in background tasks, though, so a
request sent straight after the failure can still reach it (this happened once in a run of the
whole suite), and the test allows a few more requests before failover. With a `retry` policy that
retries 5xx answers, the first request is retried, once or twice more on the failing group and then
on the next group, and succeeds once the failing server is out of rotation. On a heavily loaded
gateway every attempt can be chosen before that, and the caller then gets the error (see
`docs/design.md`). KServe routes should therefore retry 5xx answers.

### Token exchange from the caller's token

`backendAuth.oauthTokenExchange` reads the caller's token with
`subjectToken.source.expression: "jwt.rawToken.unredacted()"`. The plain `jwt.rawToken` is
redacted by default; with it, agentgateway refused the request with 400 `invalid request` without
calling the token endpoint.
By default agentgateway caches exchanged tokens, so a server is not sent a fresh exchange for every
request. What callers get when an exchange fails is listed in
[Configure token exchange with Keycloak](../../examples/keycloak/README.md#configure-token-exchange-with-keycloak).

### Sending each model to its own server group

The `llm` section chooses servers by model but cannot check each server attempt, and routes cannot
match on the model in the body. The tests in `model_groups` join the two with a header. They use
agentgateway's `apiKey` policy to show what reaches each check; the example configuration has none,
because the companion service checks keys.

```yaml
gateways:
  default:
    port: 3000
    # Sign-in before the check; tokens in Authorization, keys in their own header.
    jwtAuth: {mode: optional, issuer: ..., audiences: [...], jwks: {url: ...}}
    apiKey:
      mode: optional
      location: {header: {name: x-api-key}}
      keys: [{keyHash: "sha256:<hex>", metadata: {team: blue}}]
    # Runs before a route is chosen. The companion service refuses a request without a verified
    # access token or API key, or with both (401), maps the model (from the body, or the path for KServe) to
    # its server group, and answers with `x-agw-plus-model-group` and a new
    # `x-agw-plus-request-id`, replacing any value the caller sent. It refuses a model in no
    # group, and a request without a model unless its exact path is a model list or KServe
    # server path; for those it removes the group header and sets a new request id.
    extAuthz:
      host: 127.0.0.1:9001   # the check relay (examples/agentgateway/README.md)
      protocol:
        grpc:
          metadata:
            agw-plus: "has(request.body) ? {'model': json(request.body).model} : {'bodyTooLarge': true}"
            agw-plus-token: "{'claims': jwt}"
            agw-plus-token-type: >-
              {'typ': unvalidatedJwtPayload("x." +
              jwt.rawToken.unredacted().split(".")[0] + ".x").typ}
            agw-plus-key: "{'apiKey': apiKey}"
            # Each server's backend-level extAuthz sends the same three identity entries.
routes:
- name: group-a
  matches:
  - path: {pathPrefix: /v1/}
    headers: [{name: x-agw-plus-model-group, value: {exact: group-a}}]
  policies:
    retry: {attempts: 2, codes: [500, 502, 503, 504]}
    # Without these, an `ai` backend on a route parses every request as a chat completion.
    ai: {routes: {/v1/chat/completions: completions, /v1/embeddings: embeddings}}
  backends:
  - ai:
      groups:   # in priority order
      - providers:
        - name: a-primary
          provider: {custom: {formats: [{type: completions}, {type: embeddings}]}}
          hostOverride: a-primary:8000
          policies:
            extAuthz:
              host: 127.0.0.1:9001
              protocol:
                grpc:
                  context: {server: a-primary}
                  metadata:
                    agw-plus: "{'model': llm.requestModel}"
                    # The same three identity entries as the gateway check, so every attempt's
                    # check can apply Cedar and budgets to the caller and their team.
                    agw-plus-token: "{'claims': jwt}"
                    agw-plus-token-type: ...   # same expression as at the gateway
                    agw-plus-key: "{'apiKey': apiKey}"
      - providers:
        - name: a-fallback   # same shape, with its own label
```

Each `extAuthz` also sets the test's 300 ms timeout (`policies: {http: {requestTimeout: 300ms}}`).
After an attempt fails, agentgateway takes the server out of rotation in background tasks, so an
attempt chosen before they have run still goes to it. The first retry of the same request usually
does; on a heavily loaded machine later retries can too. So with no retry policy the caller gets
the error and later requests go to the next group; with `attempts: 1` the retry usually goes to the
same server, the caller gets its error, and the next request goes to the next group; with `attempts: 2` the failing server is usually tried twice and the request succeeds at
the next group (tested for KServe and chat). The failover tests hold the failing server's answers
after its first until the gateway's admin API (`/config_dump`) lists it as `rejected`, so the
request's last attempt is always chosen after it is out of rotation, however loaded the machine
is. They also keep that server out of rotation for a minute (`health.eviction.duration`) instead
of the default 3 seconds, so a slow test cannot miss the window. Other mechanisms checked by hand are described in [the design](../../docs/design.md#sending-each-model-to-its-own-server-group).

### Configuration reload on macOS

agentgateway notices configuration changes through file-change notifications. Colima's default
setting (`mountInotify: false`) does not pass notifications for host-side writes into its virtual
machine, so the harness writes the new file through Docker (`docker cp` into a helper container
that mounts the same directory). The file in the mounted directory changes exactly as it would if
edited on the host.

## Companion service tests

[`tests/companion/`](tests/companion/) tests the companion service (`crates/companion`) against a
real Postgres, started from the same pinned image, and runs the service inside the test process.
They live here because they need Docker. Run them alone with
`cargo test -p behaviour-tests --locked --test companion`.

Each test's name says what it checks, and the comment at the top of most files says more.

| File | What it covers | Also runs agentgateway |
|---|---|---|
| `admin` | The admin API: sign-in, the permission each operation needs, changes made only at the version read, blocking, change records, export and import | |
| `agents` | The MCP interface for agents: permission sets, refusals and the record of every tool call | |
| `audit` | The audit writer when a record, a batch or the database fails, and that records cannot be changed or deleted early | |
| `budgets` | The settings file's budgets are written once, at the first start | |
| `callers` | Users, teams and organizations are created once when first seen, with default budgets, and can be blocked | |
| `charging` | Usage reports are charged once, and one bad record does not fail the others | |
| `first_slice` | The example settings and policies from sign-in to a used-up budget, refusal when the policy service stops, and live voice | yes |
| `foundations` | A change at one instance applies at the other, a repeated change is made once, and indexes are built while checks go on | yes |
| `gateway` | Checks at both check points, forged headers, API keys, the size limit, and refusal whenever a step fails | yes |
| `ledger` | The budget read uses the current period and its indexes | |
| `mcp` | Tool lists and calls through the MCP example: sign-in, policies, protocol versions, refusal texts, failing servers, very large lists and tool names | yes |
| `mcp/official_libraries` | The official TypeScript client and server libraries. Needs Node.js (see [above](#the-official-mcp-libraries)) | yes |
| `migrations` | Migrations run once and refuse a database they do not match | |
| `model_keys` | API keys on every model API through the example gateway: removed after the first check, held to their own and their team's budgets, refused at once when stopped, and unknown keys and forged identities get nothing | yes |
| `model_list` | A request id serves one model list, shortly after its gateway check | |
| `price_sources` | OpenRouter's listing, from a fake: automatic prices, failures and dropped routes | |
| `prices`, `proposals` | Price versions, scheduled prices, proposals and their approval, and importing price lists | yes |
| `reconciliation` | Lost and repeated usage reports are found, and the system health view shows them | |
| `registry` | Models are imported pending, refused until approved, and served by both instances after that | yes |
| `role_mappings` | Role mappings are written once from the settings, and a change applies at both instances | |
| `spending` | Totals equal the ledger, retention, reports and CSV, and what each role may read | |
| `tool_reviews` | Tool definition review in every mode, as callers meet it | yes |
| `upgrade` | Settings sections of the previous release are ignored with a warning | |
| `usage_charges` | Charges for every kind of usage, from the gateway's own reports | yes |

## Compose stack tests

[The Compose suite](tests/compose/) runs the stack defined in [compose.yaml](../../compose.yaml) using [the example environment](../../.env.example). Each test runs in its own Compose project with free loopback ports. If a test fails, it prints the end of each service log. When it finishes, it removes the stack with `docker compose down -v`. The table describes the default Keycloak run. CI also runs the same scenarios against an independent OAuth server.

| What it covers | Test |
|---|---|
| `compose.yaml` runs the agentgateway image pinned in `deploy/agentgateway.image`. | `compose_runs_the_pinned_agentgateway_image` |
| The stack from a clean start: chat, embeddings and KServe, a policy refusal, charges and a used-up budget, wrong and mixed credentials, token exchange, the model list, no credential in any log or table, and nothing left behind by `docker compose down -v`. | `the_stack_starts_healthy_serves_the_first_slice_and_is_removed` |
| No [path around the checks](../../docs/design.md#paths-around-the-checks) reaches a model, a private service or an admin port. | `skip_paths`, called by the test above |
| Who may use which model and server under the example policies, and a policy change by SIGHUP. | `cedar_policies_decide_who_uses_which_model_and_server` |
| Restarting each companion instance and each copy of the policy service in turn refuses no request under steady traffic, and with Keycloak no MCP tool list or tool call either. | `rolling::` |
| Budgets of users, teams and organizations, overlapping periods, time zones, two gateways, and the spending metrics. | `budgets::` |
| The admin API and the dashboard in a real browser, signed in through Keycloak. | `admin::`, with `sign_in` and `operations_ui` |
| An agent that administers the gateway with its own client credentials. | `agents::` |
| Charges for images, speech and transcription. | `images::`, `audio::` |
| A price change while the stack runs, and usage reports delivered twice. | `prices::` |
| KServe: checks, failover, token exchange and a charge per call. | `kserve::` |
| MCP: people and programs sign in, thousands of tools arrive in one list, and tools keep working while a copy of the policy service is stopped. | `mcp::` |
| The MCP demo's gateway file agrees with the example's, and both have the model gateway's check relay. | `mcp_demo::` |
| A signing key rotated at Keycloak is picked up without a restart. Takes up to half an hour. | `rotation::` |

[CONTRIBUTING.md](../../CONTRIBUTING.md#end-to-end-tests) has the commands. The tests that start
containers are ignored in a normal run and have their own CI job.

### Testing another identity provider

Run the shared tests with [Navikt’s mock OAuth server](https://github.com/navikt/mock-oauth2-server) using this command.

```sh
AGW_PLUS_TEST_PROVIDER=navikt cargo test -p behaviour-tests --locked --test compose -- --include-ignored --test-threads=1 \
    --skip rotation::keycloak_key_rotation_is_picked_up_without_a_restart
```

The [test override](tests/compose/navikt/compose.yaml) replaces Keycloak with the image pinned in [deploy/navikt.image](../../deploy/navikt.image). [The token source](tests/compose/provider.rs) builds the gateway and companion settings from the example files and updates the issuer, signing keys, and exchange destination for this test. The example deployment stays unchanged.

Only Keycloak verifies that the gateway client cannot exchange a user's token for an audience outside its allowed scopes. Because Navikt uses the requested audience directly, the test skips that check for Navikt.

The tests read the mounted gateway issuer and use OpenID Connect discovery. The mock server issues real signed test tokens through the authorization code flow with S256 PKCE, which binds each code to the client’s one-time verifier. The [test clients](tests/compose/navikt/claims.json) choose scripted identities, roles, and audiences without a login screen. The exchange mapping uses the requested audience and client identifier. This verifies how the stack handles discovery, keys, and claims from an independent implementation. It does not prove that a production provider will issue those same claims.

The example Keycloak clients disable the authorization code flow and have no redirect address. Their password grant is a test-only shortcut. Creating test clients and rotating signing keys both require the Keycloak admin API. The mock uses fixed mappings for those token shapes and skips the rotation test. It also does not validate client secrets or exchange subject tokens. Keep refusal tests for those provider decisions separate from the shared gateway behavior tests. The [token exchange tests](tests/behaviour/token_exchange.rs) use a controlled issuer to simulate refusals.

For MCP, configure a public client for authorization code with S256 PKCE and a service client for client credentials. Both need the gateway resource in the token audience and a subject and team that can use the approved tickets tool. The Keycloak test creates these clients in its isolated realm. The mock uses the two MCP mappings in [claims.json](tests/compose/navikt/claims.json).

The [MCP sign-in test](tests/compose/mcp.rs) runs the companion and Cedar from the test build. Compose starts the provider and, for Keycloak, a browser. When adding a provider, update the service startup in this test and adapt `grants` to its registered callback and login flow. Keycloak requires browser sign-in. The Navikt mock redirects immediately.

To add a provider, pin its image in a file under `deploy/` such as [navikt.image](../../deploy/navikt.image). In [provider.rs](tests/compose/provider.rs), update the `AGW_PLUS_TEST_PROVIDER` selector in `use_navikt` to recognize the new provider, add its gateway and companion settings, and implement a `TokenSource` variant for its Compose service. In [main.rs](tests/compose/main.rs), update `Stack::new` to prepare those settings and `Stack::command` to pass the image and settings to the provider's Compose override. Provide identities for the model, admin, dual-audience, and token-type tests, run the shared suite in CI, and explain any provider-specific exclusions.

## The fakes

The library in [`src/`](src/) holds the fake servers and the helpers that start containers. The
comment at the top of [`src/lib.rs`](src/lib.rs) lists them.
