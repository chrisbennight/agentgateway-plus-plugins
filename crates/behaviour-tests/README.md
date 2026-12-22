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

The image is pinned in [`deploy/agentgateway.image`](../../deploy/agentgateway.image), the only
place it is written down, as `repository:version@digest`. Docker uses the digest; the version tag
records which release it is. Change it there to test an upgrade.

Before running the tests, CI checks the image's signature with
[cosign](https://github.com/sigstore/cosign): it must be signed by agentgateway's release workflow
for the tag named in the file. Run the same check locally before running the tests whenever the
pin changes:

```sh
image="$(cat deploy/agentgateway.image)"
version="${image%@*}"; version="${version##*:}"
cosign verify "$image" \
  --certificate-identity "https://github.com/agentgateway/agentgateway/.github/workflows/release.yml@refs/tags/${version}" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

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

Item numbers refer to the list of agentgateway behaviours in issue #2; rows without a number were
added later. Tests are in [`tests/behaviour/`](tests/behaviour/).

| Item | Behaviour | Test |
|---|---|---|
| 1 | `jwtAuth` in strict mode rejects a request without a token (401). | `token_checks::strict_jwt_auth_rejects_a_request_without_a_token` |
| 2 | An `authorization` rule reading the token header accepts `typ` `at+jwt` and `application/at+jwt` and rejects `JWT`. | `token_checks::authorization_rule_accepts_only_access_token_types` |
| 3 | A backend-level `extAuthz` check runs once before every server attempt: on each retry of the same server and on failover to the next priority group. Each check carries the server's fixed label, the requested model, and the request id the route check handed out. | `backend_checks::backend_ext_authz_runs_on_every_retry_and_failover_with_the_server_label_and_model` |
| 3 | A backend check that refuses a retry or a failover attempt stops it before it reaches the server: the caller gets the refusal and the refused server receives nothing. | `backend_checks::a_refused_backend_check_stops_a_retry_or_failover_before_it_reaches_the_server` |
| 4 | With a 300 ms timeout and the default failure mode, a slow or unreachable authorization service gets the request refused (403) at the route level. | `ext_authz_failure::route_level_ext_authz_refuses_when_the_service_is_slow_or_unreachable` |
| 4 | The same at the backend level. | `ext_authz_failure::backend_level_ext_authz_refuses_when_the_service_is_slow_or_unreachable` |
| 4 | The example's check relay (its loopback-only gateway, its route, and the companion `service` with `workloads` naming two fake instances by host name): with steady traffic, stopping each instance in turn as a server stops on a stop signal, and starting it again on its port, refuses no request; a restarted instance is used again once its eviction has passed; and each request is checked exactly once, so a check is tried again only after a failed connection. | `check_relay::an_instance_restarting_under_steady_traffic_refuses_no_request` |
| 5 | A route with the exact path `/v1/models` takes priority over agentgateway's own model list. | `routing::exact_v1_models_route_takes_priority_over_the_built_in_model_list` |
| 6 | A custom price set in `config.modelCatalog` is the request cost in the access log and its OTLP export (`agw.ai.usage.cost.total`, as text) and in `agentgateway_gen_ai_client_cost_usd_total`, and the report carries the id the checks saw. | `cost_reports::custom_price_is_the_reported_cost_with_an_id_the_checks_saw` |
| 7 | A custom price for a model name replaces the built-in price for that model. | `cost_reports::custom_price_replaces_the_built_in_price` |
| 7 | A built-in model's price tiers survive an overlay that sets only its rates (a reply served at the `priority` tier is charged at the built-in priority rate), and tiers with empty rates for every service tier in the overlay replace them, so our rates apply. | `cost_reports::built_in_tiers_survive_an_overlay_unless_replaced_with_neutral_ones` |
| 7 | A model with no price is reported with token counts but no cost field and no cost metric; its price lookup counts as `Missing`. | `cost_reports::model_without_a_price_is_reported_without_a_cost` |
| 7 | A price changed in `config.modelCatalog`, and a price given to a model that had none, apply to the next request while the same gateway keeps running, so a change to agentgateway's own price list needs no restart. | `cost_reports::a_catalog_price_change_applies_without_a_restart` |
| 8 | An API key created through the admin API is stored in Postgres, and its metadata, including its team, reaches the `extAuthz` check. | `api_key_metadata::api_key_metadata_from_postgres_reaches_ext_authz` |
| 8 | Keys can only be stored in Postgres for the `apiKey` policy of the `llm` section. | `api_key_metadata::postgres_api_keys_need_the_llm_section_api_key_policy` |
| 8 | A model in the `llm` section cannot use a backend that carries a check, so requests with a Postgres-stored key get no backend-level check. If this test fails after an upgrade, revisit the API key decision in the design. | `api_key_metadata::llm_section_models_cannot_use_a_backend_with_a_check` |
| 8 | Metadata of keys written in the configuration file, as `key` or as `keyHash: sha256:<hex>`, reaches both the route-level and the backend-level check. | `api_key_metadata::static_api_key_metadata_reaches_route_and_backend_checks` |
| 8 | Without `protocol.grpc.metadata`, the checks carry no key metadata. | `api_key_metadata::api_key_metadata_is_not_sent_without_the_metadata_setting` |
| 9 | `/v1/embeddings` requests reach the model server, and a priced model's cost appears in the OpenTelemetry log record and the standard output access log; an unpriced model gets no cost. | `embeddings::embedding_requests_are_routed_and_priced` |
| 10 | KServe server groups configured as `ai` providers with `routes: {"*": "passthrough"}` fail over from a failing group (503) to a working one within the same request when the route retries twice (two attempts at the failing group, then the working one), and every attempt, at the failing group and the working one, receives the path, body, `Content-Type`, and `Inference-Header-Content-Length` byte for byte, for a JSON body and a binary tensor body (each on its own gateway). | `kserve::kserve_groups_fail_over_and_pass_requests_through_unchanged` |
| 10 | Without retries, the first request to a failing group gets that group's error, and later requests go to the next group (see below). | `kserve::without_retries_the_first_request_to_a_failing_kserve_group_gets_its_error` |
| 10 | Each KServe group exchanges the caller's token (RFC 8693, read from `jwt.rawToken`) for one with its own audience; the caller's token never reaches a KServe server. | `kserve::kserve_groups_exchange_the_caller_token_for_their_own_audience` |
| 10 | With the plain, redacted `jwt.rawToken` as the subject token, agentgateway refuses the request with 400 and never calls the token endpoint. | `kserve::token_exchange_from_the_redacted_raw_token_refuses_the_request` |
| 10 | The access log record exported over OTLP for a KServe call passed through carries no cost and no token counts, but carries the request id copied from the header, the path without its query (`url.path`), and the status answered to the caller (`http.response.status_code`), for inference, metadata, and failed calls alike; the companion service charges KServe calls from these records. JSON and binary inference answers reach the caller byte for byte as the server sends them. | `kserve::kserve_access_log_records_carry_the_path_and_status_and_no_cost` |
| | Each chat server group exchanges the caller's token for one with its own audience; the caller's token never reaches a chat server. | `token_exchange::chat_groups_exchange_the_caller_token_for_their_own_audience` |
| | A failed exchange refuses the request, which never reaches the server, and is not retried on a route that retries 502. By itself agentgateway answers the identity provider refusing the exchange (400) with 400 `invalid request`, refusing the gateway's client credentials (401) with 500 `backend authentication failed`, and a server error (503) or an unreachable token endpoint with 502 `backend authentication failed`; with the example's `transformations` policy (read from `examples/agentgateway/config.yaml`, the same on both of its routes with token exchange) the caller gets the same statuses with a JSON error of type `token_exchange_refused` or `token_exchange_unavailable`. A request with no token to exchange (as from an API-key caller) keeps 400 `invalid request` and the token endpoint is not called. At the default log level the request's log entry names the cause of the 5xx failures, and only `invalid request` for a refusal. | `token_exchange::a_failed_token_exchange_refuses_the_request_and_tells_refusal_from_unavailability` |
| | The example's policy for failed exchanges changes nothing else: with and without it, a successful and a streamed chat, a model server's 400 and 503 answers, and a server check's 400 and 403 refusals reach the caller with the same status, content type, and body. | `token_exchange::explaining_failed_exchanges_leaves_every_other_answer_unchanged` |
| 11 | A plain route with several backends does not fail over from a failing backend to a healthy one. | `routing::plain_route_with_several_backends_does_not_fail_over` |
| 12 | `/v1/messages` requests go upstream as `/v1/chat/completions` to a `custom` provider with `formats: [completions, embeddings]`, and as `/v1/responses` to the `openAI` provider. | `routing::messages_requests_go_upstream_as_chat_completions_or_responses_by_provider` |
| 13 | Changes to the configuration file take effect without a restart. | `config_reload::configuration_file_changes_apply_without_a_restart` |
| 14 | Responses API requests, unary and streaming, reach the server's `/v1/responses` unchanged; the server check sees the model; the access log reports the token usage of the reply (of `response.completed` when streaming) and its cost at the token rates. | `request_types::responses_api_requests_pass_through_and_are_priced_by_tokens` |
| 14 | To a provider that accepts only chat completions, Responses API requests, unary and streaming, go upstream as chat completions to `/v1/chat/completions` and the reply comes back in the Responses format (a translated stream names every event `event` in its `event:` lines; the type is in each `data:` line); the chat completion's usage is reported and priced. | `request_types::responses_api_requests_are_translated_for_a_chat_completions_provider` |
| 14 | Image generation (JSON) and edits (multipart, file before model) reach the server unchanged, the upload byte for byte; the server check sees the model from the body or the `model` form field; the reported token usage (text and image input tokens, image output tokens) is priced at the token rates. | `request_types::image_requests_pass_through_unchanged_and_are_priced_by_reported_tokens` |
| 14 | Conditional authorization sends the full binary upload to the gateway check and omits the raw body for JSON. | `request_types::gateway_check_receives_only_multipart_bodies_in_full` |
| 14 | Speech and transcription (multipart) reach the server unchanged and the server check sees each model; the speech reply's audio reaches the caller unchanged and is reported with a cost of zero even for a priced model; a transcription reply reporting `usage.type: duration` is reported with its audio seconds and priced per minute (`perAudioMinute`), and for a model with token rates but no minute rate it is reported with a cost of zero rather than none. | `request_types::speech_is_not_priced_and_transcription_is_priced_by_audio_length` |
| 14 | A realtime WebSocket session is upgraded and reaches the server with the model in the query string, which the log record names; the server check sees no model; of two `response.done` events only the last one's usage is reported and priced, in one record written only when the connection closes. | `request_types::realtime_keeps_only_the_last_responses_usage_and_logs_when_the_session_ends` |
| | Which usage counts and route details each report carries, for OpenAI chat completions (unary and streamed) and Responses, Anthropic messages, embeddings, image generation, speech, and transcription by duration and by tokens, through the `custom`, `openAI`, and `anthropic` providers: input tokens always include cache reads and writes; cache reads and writes, reasoning tokens, and input and output audio tokens are reported on their own; image input splits into text and image tokens and the service tier is known only through fields the access log adds (`llm.inputImageTokens`, `llm.inputTextTokens`, `llm.serviceTier`, the last for hosted providers only); image counts, speech characters, web searches, and the split of cache writes by how long they are kept are never reported. Each request has exactly one report, after a failover too, and a header the server check sets on an attempt reaches the report of the attempt that answered. The exact reports are in `tests/behaviour/usage_kinds.expected.json`. | `usage_kinds::reports_show_which_usage_counts_and_route_reach_the_companion` |
| | A 429 denial with a body and a `retry-after` header reaches the caller unchanged from the route-level and the backend-level check, and the model server is not called. | `budget_refusals::route_level_budget_refusal_reaches_the_caller_unchanged`, `budget_refusals::backend_level_budget_refusal_reaches_the_caller_unchanged` |
| | The request id handed out by the route-level check cannot be chosen by the caller; the trace id can. | `cost_reports::caller_cannot_choose_the_request_id_but_chooses_the_trace_id` |
| | An explicit `config.standardAttributes.user` is the user (`agentgateway.user`) in the access log and its OTLP export; without it, the token's email is used. | `cost_reports::explicit_standard_user_attribute_is_the_recorded_user` |
| | A listener-level `extAuthz` runs before a route is chosen and a header set by its allowing answer chooses the route, so two models sent to one address reach two server groups; a group header sent by the caller is replaced; a model without a group is refused before any server is called, even with a forged valid group header; a caller's request id is replaced, so the server and the OTLP record see only the issued one. | `model_groups::each_model_reaches_its_own_server_group_through_one_entry_point` |
| | The backend-level `extAuthz` on each server of an `ai` backend runs before every attempt, including a retry and a failover to the next priority group within the same request (with `attempts: 2`), with the server's label and the model; the listener-level check runs once per request, and the request id it hands out reaches every attempt's check and the request's one OTLP record. Every attempt's check also sees the caller's token claims, or an API key's team. | `model_groups::server_check_runs_before_every_attempt_including_retries_and_failover` |
| | A request that names no model cannot reach a server group, even with forged group and request id headers: `GET /v1/foo`, `GET /v2/repository/index`, `GET /v2/models/`, and a chat request without a model are refused, and `/v1/models`, `/models`, `/v2`, `/v2/health/live`, and `/v2/health/ready` reach only their exact-path routes, with the caller's headers removed. | `model_groups::requests_without_a_model_cannot_reach_a_server_group` |
| | Sign-in at the listener, before the check: `jwtAuth` (`optional`) on `Authorization: Bearer`, then `apiKey` (`optional`) on `x-api-key` only. An expired, not yet valid, or malformed token, a token signed by an untrusted key, or with HS256 using the issuer's published public key (PEM) as the shared secret (the algorithm-confusion attack), from another issuer, or for another audience, an unknown key, a known key sent as a token, a valid token sent as a key, and an invalid credential sent with a valid one of the other kind are refused with 401 before the check, so unverified claims never reach it; a request with no credential, with a valid token and a known key together, with a verified token whose type is not in the default accepted list (`JWT`, or no type), or with a known key without a team reaches the check, which refuses it with 401; a valid token of either accepted type (`at+jwt`, `application/at+jwt`) or a known key is routed, both the gateway check and the server check see the token's claims and type or the key's team, and the credential does not go upstream. | `model_groups::gateway_check_requires_a_verified_token_or_api_key` |
| | When the identity provider rotates its signing key (publishes a new key, signs with it, and stops publishing the old one), the running gateway picks the change up without a restart: once agentgateway has fetched the key set again, a token signed with the new key is accepted and a token signed with the old key is refused. agentgateway refreshes the key set when its `Cache-Control: max-age` runs out, but at most once a minute, and every 15 minutes without the header; the fake issuer asks for one second, so the test takes about a minute. | `model_groups::signing_key_rotation_is_picked_up_without_a_restart` |
| | KServe requests, with JSON and binary bodies, reach their group by the model in the path (`/v2/models/{name}/...`), with the body and each describing header (`Content-Type`, `Inference-Header-Content-Length`) arriving once and unchanged, and the server check carrying the label and the model; a valid KServe path whose body names another grouped model goes to the path's group, and both checks see the path's model; a KServe model in no group is refused, and under `/v2/` a body naming a grouped model counts for nothing on any other path, even with a forged group header. | `model_groups::kserve_requests_reach_their_group_by_the_model_in_the_path` |
| | When the listener-level check's service is slow or unreachable (300 ms timeout, default failure mode), every request is refused with 403 well before agentgateway's 2 s default timeout (the test allows 1.5 s), with or without a valid token and on the model-list path, and no server check, server, or companion route is reached. | `model_groups::gateway_check_refuses_when_its_service_is_slow_or_unreachable` |
| | When a server check refuses an attempt (here the failover attempt), that server receives nothing and the caller gets the check's answer. | `model_groups::a_refused_server_check_keeps_the_request_from_that_server` |
| | `/v1/embeddings` takes the same path to its group, with the server check, and its OTLP record carries the cost of the priced model and the request id. | `model_groups::embedding_requests_reach_their_group_with_a_server_check_and_a_cost` |
| | The listener-level check sees the model only in request bodies within `frontendPolicies.http.maxBufferSize`; for a larger body `request.body` is left out, the model entry `has(request.body) ? {'model': json(request.body).model} : {'bodyTooLarge': true}` sends the mark, and the check refuses the request with 413, a KServe binary inference body included; a request without a body (the model list) is not marked. | `model_groups::bodies_over_the_buffer_limit_are_refused_with_413` |
| | The example configuration in `examples/agentgateway/config.yaml` loads with no warnings, and refuses requests it cannot check (see [its README](../../examples/agentgateway/README.md)). | `examples::example_configuration_loads_and_refuses_unchecked_requests` |
| | The harness's own guarantee: a gateway under test reaches a fake in the test process, but its connections to another container and to an internet address are refused immediately by its own firewall, whose refusal counter goes up for each and is zero before them. A control gateway whose firewall also allows the other container reaches it. | `egress::gateway_reaches_the_test_process_and_nothing_else` |
| | With `config.adminAddr` left out, the admin interface (which has no sign-in) cannot be reached from outside the container, while one set to every interface can; any configuration that leaves the setting out relies on this default. | `defaults::admin_interface_left_unset_listens_on_loopback_only` |
| | Several MCP servers behind one endpoint: with more than one, each tool name gets the server's name and `_` before it, so two servers can offer the same tool name; a call reaches only the named server, which sees its own name; a name without a known prefix is refused and reaches no server; with one server, names are unchanged. | `mcp_servers::servers_behind_one_endpoint_get_tool_names_prefixed_with_the_server_name` |
| | Without a session key, the MCP session id is the servers' own session ids in readable base64url; a request without it is refused with 400; a made-up id is accepted and passed on to the server; `DELETE` is passed on to each server with its own session id, and afterwards the gateway still accepts the same id and sends it on. | `mcp_servers::session_ids_without_a_session_key_are_readable_and_can_be_made_up` |
| | With `config.session.key`, the session id does not reveal the server sessions (agentgateway encrypts it) and a made-up or altered id is refused with 404 before any server is called. | `mcp_servers::session_ids_with_a_session_key_are_opaque_and_cannot_be_made_up` |
| | An MCP server with `backendAuth.key` receives that key, and one with token exchange a token exchanged for its audience; the caller's token reaches neither. A session is not bound to its caller: another signed-in caller presenting the session id is served within the first caller's server session, with a token exchanged from their own token. | `mcp_servers::each_server_gets_its_own_credential_and_sessions_are_not_bound_to_the_caller` |
| | The OTLP access log record of a tool call carries `mcp.method.name`, `mcp.target`, `gen_ai.tool.name` (without the prefix), `mcp.resource.type`, `mcp.session.id` (the client's id), and `jwt.sub`; the record of a call the gateway refuses carries `error`; the `initialize` record carries a different session id; `agentgateway_mcp_requests_total` counts the call by method, server, and tool. | `mcp_servers::tool_calls_are_recorded_with_the_server_tool_session_and_caller` |
| | MCP sign-in with a standards-only authorization server and no `provider`: 401 with `WWW-Authenticate: Bearer resource_metadata="..."` (adding `error="invalid_token"` for another audience, an expired token, another issuer (signed with the trusted key), or an unknown key); the protected resource metadata names the configured resource and the issuer whatever the `Host` header; the issuer's own metadata names the same issuer; a valid token is accepted and does not reach the server; a valid session id without a valid token is refused with 401. | `mcp_sign_in::sign_in_follows_the_mcp_authorization_specification` |
| | Without a configured `resource`, the protected resource metadata and the 401 challenge are built from the request's `Host` header. | `mcp_sign_in::without_a_configured_resource_the_metadata_follows_the_host_header` |
| | Without a configured provider adapter, setting `clientId` switches the advertised authorization server to the gateway, and `authorizationServers` can override the issuer. | `mcp_sign_in::client_id_and_metadata_can_override_the_advertised_issuer` |
| | When the configured resource points to `/tools` and the request uses `/mcp`, the gateway 401 challenge points to the metadata for `/mcp`, while the document advertises `/tools`. | `mcp_sign_in::challenge_uses_the_request_path_even_if_the_resource_path_differs` |
| | The `mcpGuardrails` request hook sees each `tools/call` with the unprefixed tool name, its one server, the arguments, the caller's headers without the token, and its `metadata` values (such as `jwt.sub`); a refusal reaches the caller as a tool result with `isError: true` and the server is not called; the hook can replace the arguments or set headers on the request to the server. | `mcp_guardrails::the_hook_sees_every_tool_call_and_can_refuse_or_change_it` |
| | The hook takes a call and a tool list of more than 4 MiB, gRPC's usual message limit, when the gateway's body limit allows them. | `mcp_guardrails::the_hook_takes_calls_and_lists_over_4_mib` |
| | The `tools/list` response hook runs once on the combined list (prefixed names, every server) and its replacement is what the client sees; a tool hidden from the list can still be called by name. | `mcp_guardrails::the_hook_can_filter_the_tool_list_but_hidden_tools_stay_callable` |
| | With the default `failClosed`, an unreachable hook service, a gRPC error, or an answer slower than the processor's 300 ms `requestTimeout` refuses the call with JSON-RPC error -32603 `guardrail check failed` within 1.5 s and calls no server (the failing and slow services did receive the check); a failing tool-list hook gives the client the same error instead of the list; a 2-second answer without that setting is waited for; `failOpen` lets the call through when the service is unreachable. | `mcp_guardrails::an_unavailable_hook_refuses_calls_unless_set_to_fail_open` |
| | The official MCP conformance suite, through the gateway to its reference server, passes every check revisions 2025-11-25 and 2026-07-28 require, apart from the checks listed in `mcp-conformance/` (run by CI's `mcp-conformance` job). | `mcp_conformance::the_official_conformance_suite_passes_through_the_gateway` (ignored by default) |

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
match on the model in the body. The tests in `model_groups` join the two with a header:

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
same server, the caller gets its error, and the next request goes to the next group (8 of 8 runs
by hand); with `attempts: 2` the failing server is usually tried twice and the request succeeds at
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

| Behaviour | Test |
|---|---|
| Migrations apply once, even when repeated or run by four instances at the same time on a database whose default isolation level is repeatable read. | `migrations::migrations_apply_once_even_when_repeated_or_run_at_the_same_time` |
| A migration changed after it was applied, a database migrated by a newer version, or a failing migration stops startup, and a failed migration leaves nothing behind. | `migrations::a_changed_migration_a_newer_database_or_a_failing_migration_is_refused` |
| The service migrates at startup and reports ready, twice on the same database. | `migrations::the_service_migrates_at_startup_and_reports_ready_each_time` |
| While an upgrade waits to add a column to the audit log during a long report, running instances go on writing audit records. | `migrations::adding_tool_counts_waits_for_a_report_without_holding_up_requests` |
| Every connection the service opens commits durably (`synchronous_commit = on`), even for a role whose default is `off`, and keeps the other options its URL sets (`search_path`). | `migrations::the_services_connections_always_commit_durably` |
| A stop during startup ends it within 3 seconds, while waiting for Postgres or for another instance's migration lock; the waiting migration is cancelled inside Postgres and leaves nothing behind. | `migrations::a_stop_during_startup_ends_it_promptly` |
| An index step runs once between two instances started together, after startup: both become ready while it waits for a transaction open on `audit_log`, exactly one instance builds it, requests through the pinned agentgateway are checked and audited meanwhile, and once built it is recorded once and an instance started later does not build it again. | `foundations::the_index_step_runs_once_with_two_instances_and_does_not_block_checks` |
| A change at one instance applies at the other within 2 seconds: a model disabled through the first instance's admin API is refused at the second instance's checks, and served again once approved there. | `foundations::a_change_at_one_instance_applies_at_the_other_within_two_seconds` |
| Admin changes with an `Idempotency-Key` apply once: a repeat at the other instance, or six attempts at once across both, get the first answer; the same key with another body or path is refused with 422, while another admin's key of the same text is theirs; a stale version is refused with 409 and stores nothing; a repeat of a change or removal gets its first answer after the version has moved; an invalid key gets 400 and a viewer 403; every change records a person, the API, and its key. | `foundations::admin_changes_are_safe_to_repeat_and_record_who_made_them_and_how` |
| agentgateway calls the service at the gateway check and before the server attempt: a signed-in request reaches its group's server with the group header and a new request id, both checks are recorded under that id, the request's usage report is charged under the same id at the companion's price, a request without sign-in or for a model in no group is refused and recorded, and a used-up budget refuses the attempt with 429. | `gateway::agentgateway_calls_the_companion_at_both_check_points` |
| With the example identity provider's claim names (`team`, `organization`), the caller's organization is recorded with both checks, and a used-up organization budget refuses the server attempt with 429. | `gateway::the_example_realms_claims_name_the_organization_and_its_budgets_apply` |
| A token whose team claim holds several values is charged to the first of them. | `gateway::a_team_claim_with_several_values_is_charged_to_the_first` |
| A cost report export in progress when the service is told to stop is still charged and acknowledged, and the service finishes stopping only afterwards. | `charging::an_export_in_progress_when_the_service_stops_is_still_charged_and_acknowledged` |
| Against the service itself, forged `x-agw-plus-model-group`, `x-agw-plus-model`, and `x-agw-plus-request-id` headers are replaced on a model request (the server receives exactly one of each, the service's) and on `/v1/models` the group and routed model headers are removed and the request id is replaced (its exact-path route receives exactly one request id, the service's, and neither other header, and no group server is reached); an API key with a team reaches its model and is charged to its team's budget, and a valid token sent together with that key is refused with 401. | `gateway::forged_routing_headers_are_replaced_or_removed_and_api_keys_are_charged_to_their_team` |
| The first slice, from the example settings (which give the example team its one-dollar budget) and the example Cedar policies (served by the `cedar-pdp` crate's own loader and router inside the test process): a researcher reaches the chat model and the KServe model, whose call, with no price per call saved, is served and recorded as unpriced; a user the KServe rule does not allow is refused with 403 at the gateway check before any server is reached; once a charge uses up the team's budget, both models refuse with 429; every decision's audit record names the policies' version and the policy service's reason; and once the policy service stops, every request is refused with 503 before reaching a server. | `first_slice::the_first_slice_runs_end_to_end_and_refuses_when_the_policy_service_is_down` |
| The Responses API end to end, from the example settings and Cedar policies: a researcher's streamed Responses request reaches the chat model's group (translated by agentgateway to a chat completion), both checks record the `responses` action, and it is charged from the reported usage; once that charge uses up the team's budget, her next Responses request gets 429 at the server check; a user the KServe rule does not allow gets 403 at the gateway check for a Responses request naming the KServe model. | `first_slice::responses_api_requests_are_checked_charged_and_budgeted` |
| A body over the gateway's body size limit (`frontendPolicies.http.maxBufferSize`) is refused with 413 (`body_too_large`) by the gateway check, which records the refusal, and reaches no server. | `gateway::a_body_over_the_size_limit_is_refused_with_413` |
| A server check whose model differs from the model the gateway check routed on (`x-agw-plus-model`) is refused with 400 (`model_mismatch`), recorded, and reaches no server. | `gateway::a_model_other_than_the_routed_one_is_refused_at_the_server_check` |
| Breaking any pipeline step (identity, policy, budget, audit record) at the gateway check or the server check gets the request refused with 503 before it reaches a server. | `gateway::a_request_is_refused_when_any_pipeline_step_fails` |
| The model list through agentgateway, with the example Cedar policies: a researcher in ml-platform sees all four models (chat and KServe), a support user with no role only the two general ones, on `/v1/models` and `/models`; a request without sign-in gets 401; each list is a gateway record and one list record per model, shown or hidden with the policy service's reason, under one request id, with the caller's roles and the policies' version; asked directly, without a request id the gateway check handed out or with one already used, the service refuses with 403; with the policy service down the list gets 503. | `first_slice::the_model_list_shows_each_caller_only_the_models_they_may_use` |
| A token only for the model or admin API receives a 401 challenge pointing to the canonical MCP metadata, and reaches no server. A token that names MCP works for MCP, whatever else it names. Both hold for current and older clients. | `mcp::mcp_accepts_a_token_that_names_it_and_refuses_one_that_names_only_another_api` |
| One client ID listed for models and for MCP works for both with the same token. An ID token with the same audience and type is refused for MCP when the issuer's settings ask for a claim it lacks. | `mcp::one_client_id_listed_for_models_and_mcp_works_for_both` |
| API keys, turned on in the example with the two documented settings, list and call tools on a server with a stored key. Policies permit a key's team or the key itself. Calls are recorded under the key, and blocking the key or its team stops it. A token sent beside a key goes to no server, and neither credential is forwarded or logged. A tool approved on one route stays approved on the other, where its name has a prefix. Clients without a credential still get the 401 challenge. | `mcp::api_keys_use_tools_under_their_own_identity` |
| When a server speaks only one older version, clients agree on that version and get the tools of all servers. A server that refuses that version is left out. | `mcp::generations::a_client_uses_the_oldest_version_among_the_servers`, `mcp::generations::a_server_that_refuses_the_oldest_version_is_left_out` |
| With an API key, clients of 2026-07-28 and of an older version list and call tools on the main address, and get a tool's progress while it runs. On the README's second path, which serves only 2026-07-28, a key lists and calls tools too. A key takes precedence over a token. A wrong key gets the gateway's own 401. | `mcp::generations::api_keys_work_for_clients_of_both_generations`, `mcp::generations::a_second_path_serves_the_servers_that_speak_only_the_newest_version` |
| As shipped, the example accepts no key, and a key listed only on the gateway is refused until the companion's setting turns keys on. People sign in as before in both cases. | `mcp::api_keys_are_off_until_both_places_turn_them_on` |
| Besides the resource metadata, only the four sign-in addresses answer without a token, each for one method. A registration goes on to the issuer. | `mcp::only_the_sign_in_addresses_answer_without_a_token` |
| With `clientId`, a client that knows only the MCP address finds the provider's token address and gets the registered client ID. With the Entra ID setting, sign-in requests lose the parameter that Entra ID refuses and go to its address. | `mcp::a_client_finds_sign_in_from_the_mcp_address_alone`, `mcp::a_provider_that_needs_the_gateway_for_sign_in_gets_its_requests` |
| Stateless requests sign in independently. Cedar decides every listed tool and every call. The companion records decisions without arguments. Each server receives its own credential. Calls and tool lists fail if the hook is unavailable. | `mcp::cedar_decides_every_mcp_tool_call_through_the_companion` |
| A policy that permits a server is enough to use its tools: tools nobody declared are listed to and called by permitted callers only, with open-ended, nested, mixed, decimal, null and missing arguments, which reach the server unchanged, for clients of 2026-07-28 and of an older version. A policy about one argument of a server refuses the calls it is about; an argument of another type passes and is recorded as such. | `mcp::a_permit_for_a_server_is_enough_to_use_tools_nobody_declared` |
| Each cause of a refusal that reaches the companion has a code of its own and says what to do next, for clients of the current and of an older version. A refused call reaches the client as a tool result, its request ID finds the audit record, and it never repeats an argument's value. | `mcp::refusals::a_refused_caller_is_told_why_and_what_to_do_next` |
| A tool the policy hides and one that does not exist get the same answer, whatever the arguments. A name the policy permits goes to the server, which answers for itself. | `mcp::refusals::a_hidden_tool_and_one_that_does_not_exist_get_the_same_answer` |
| When one of two servers lists its tools in pages, the later pages, which come from that server alone, are filtered, reviewed and named like the first, for clients of 2026-07-28 and of an older version. | `mcp::tool_names::pages_from_one_server_are_decided_like_the_first` |
| A gateway file that tells the companion names are prefixed, but does not prefix them, hides no tool on a route with one server, unless the tool's own name begins with the server's name and `_`. | `mcp::tool_names::a_forgotten_prefix_setting_hides_no_tool` |
| With the example's limits, calls of 15 MiB, or with half a million numbers, reach the server unchanged, and a result of 8 MiB reaches the client. | `mcp::large_calls_pass_with_the_shipped_limits` |
| An odd or very large tool definition costs nobody the other tools. A list that agentgateway cannot read fails for every caller, while calls go on. A server whose own list is over `maxBufferSize` is left out, and the others stay. | `mcp::lists::an_unusual_definition_costs_no_other_tool`, `mcp::lists::a_definition_the_gateway_cannot_read_fails_the_whole_list`, `mcp::lists::a_server_whose_list_is_too_large_is_left_out` |
| An administrator learns why a caller does not see a tool: the caller is blocked, the policy, a rejected tool, one waiting for approval, or a name nobody has listed. Filtering decisions by server finds the lists that came from it. | `mcp::lists::an_admin_finds_out_why_a_caller_does_not_see_a_tool` |
| A tool list refused because every connection of the audit log is busy is logged and counted. | `mcp::lists::a_tool_list_refused_for_a_busy_audit_log_is_logged_and_counted` |
| With the shipped settings, clients of 2026-07-28 and 2025-11-25 can call a tool the policy permits before anyone listed or reviewed it, and it keeps working when the server's next release changes its text and schema. Every definition appears for review. A rejected tool stops, also in later versions, until an admin approves it. | `tool_reviews::a_new_or_changed_tool_works_at_once_by_default_and_a_rejected_one_does_not` |
| Where approval is required, one action approves a server's tools. A later release that edits text, a parameter's description included, stops nobody, and callers see the approved text until the new one is approved. A changed schema waits. | `tool_reviews::required_approval_stops_changed_behaviour_but_not_edited_text` |
| Through the admin API, an admin approves, rejects, reverses and approves together, is refused with 409 when the definitions changed meanwhile, and changes the mode without a restart. Each change is recorded with who made it. An agent does the same through the MCP interface. | `admin::an_admin_reviews_tool_definitions_and_chooses_how_strictly`, `agents::agents_get_only_the_tools_their_permission_sets_allow` |
| When definitions cannot be recorded, callers still get the list, and where approval is required only new and changed tools are missing from it. The next list records them. | `admin::a_failure_to_record_costs_callers_no_other_tool` |
| Many lists at the same time as approvals cost no caller a tool. | `admin::tool_lists_at_the_same_time_do_not_stop_each_other` |
| Upgrading from a release without review modes hides no tool and keeps every rejection. | `migrations::adding_review_modes_hides_no_tool_and_keeps_every_rejection` |
| The MCP example's sign-in metadata names the MCP address and the issuer, whatever `Host` the caller used. One incoming token authorizes calls to both servers, and each server receives separate credentials. Allowed and refused calls appear in the caller's admin history and request lookup without arguments or results. | `mcp::generations::the_sign_in_metadata_names_the_address_and_the_issuer`, `mcp::cedar_decides_every_mcp_tool_call_through_the_companion` |
| Clients of 2026-07-28, 2025-11-25, 2025-06-18 and 2025-03-26 each connect, see exactly the tools their caller may use, call one, and are refused another, with no session ID handed out and each call and refusal recorded. | `mcp::generations::every_client_version_works_when_the_servers_speak_both_generations` |
| A server that speaks only an older version, with sessions, is served beside one that speaks both. Discovery fails with an error that clients fall back from. Where some servers do not speak a client's version, it sees the others. Where none does, it cannot connect, and is not told that its sign-in failed. At an older server, no session or credential is shared between callers. | `mcp::generations::an_older_server_is_served_with_a_newer_one`, `mcp::generations::an_older_client_is_served_by_the_servers_that_speak_its_version`, `mcp::generations::an_older_client_cannot_connect_when_no_server_speaks_its_version`, `mcp::generations::servers_without_a_common_version_are_not_served_together` |
| The route the example's README adds for servers that support only 2026-07-28 serves them on a path below the main address, with the same sign-in, token and checks. | `mcp::generations::a_second_path_serves_the_servers_that_speak_only_the_newest_version` |
| When an MCP server is stopped, refuses its credential, answers with an error, a web page, other JSON or part of an answer, or cannot be given a token, both generations still list and call the other servers' tools. The list does not say that a server is missing. A call to it fails with a result that names it, and its tools are back on the first request after it recovers. | `mcp::failures::a_failed_server_is_named_and_the_others_keep_working_until_it_recovers` |
| A server that never answers delays a list by less than the 30 seconds clients wait, in both generations, also when the healthy server beside it is slow. A tool may run longer than the limit for lists. | `mcp::failures::a_hung_server_delays_a_list_and_does_not_fail_it`, `mcp::failures::a_tool_may_take_longer_than_a_list` |
| A server that starts an answer and then goes silent fails the whole list, but not calls to other servers. The gateway's metrics show its position while the list waits. One that goes silent in its answer to the handshake fails connecting. Both fail after 20 seconds. | `mcp::failures::a_server_that_goes_silent_fails_lists_but_not_calls_to_others`, `mcp::failures::a_server_that_goes_silent_in_the_handshake_fails_connecting_in_the_documented_time` |
| With the README's routes of its own, a server that goes silent or lists a tool that breaks the protocol costs callers only its own tools, for clients of 2026-07-28 and of an older version, and the metrics name it. While it works, tool names stay the same, each list and call is recorded once, the server gets the caller's exchanged token, also when it needs a session, and progress arrives while a tool runs. Answers in plain JSON and in event streams both work. Callers cannot reach the routes themselves. | `mcp::failures::a_troublesome_server_with_routes_of_its_own_costs_only_its_own_tools` |
| When a server closes the connection partway through an answer, a list leaves that server out at once and only that call fails. When it goes silent in one call, lists still have its tools. Calls already running finish, and the server is back on the next request after it recovers. | `mcp::failures::a_server_that_fails_partway_through_an_answer_affects_only_that_answer` |
| A client that connected while an old server was down may have agreed on a version that server does not know. It gets that server's tools back when it reconnects, and the other servers work throughout. | `mcp::failures::a_recovered_server_of_an_older_version_needs_the_client_to_reconnect` |
| On a path where the gateway answers `server/discover` itself, clients of 2026-07-28 connect, list and call while a server answers it with 400, 404 or 405, with a token or a key. Without that, none can connect. The answer needs a sign-in and is the same for a blocked caller, whose lists and calls are refused and recorded. With every server down, the list fails. | `mcp::failures::a_server_that_answers_404_does_not_stop_clients_where_the_gateway_answers_discovery`, `mcp::failures::the_gateways_discovery_answer_needs_a_sign_in_and_tells_everyone_the_same`, `mcp::failures::a_list_fails_when_every_server_is_down`, `mcp::official_libraries::official_clients_connect_while_a_server_answers_404` |
| Callers with an API key get the same errors for a failed server as callers with a token, and the same limits. A wrong key still gets the gateway's own 401. The routes for tokens and keys, on the main address and the README's second path, have the same rules and limits. | `mcp::failures::callers_with_a_key_are_told_about_a_failed_server_too`, `mcp::failures::the_routes_stay_in_step` |
| A server with no credential in the configuration gets neither the caller's token nor their API key. | `mcp::generations::a_server_without_a_credential_does_not_get_the_callers` |
| Only the gateway's own refusal of a caller's token asks the caller to sign in. When every server refuses its credential, the caller gets a 502 without a server's sign-in challenge. | `mcp::failures::only_the_gateway_asks_a_caller_to_sign_in` |
| A 2026-07-28 server's own explanation of what is wrong with a call reaches a client of that version with status 400 or 422. With 404, which may come from a proxy, the error names the server instead. | `mcp::failures::a_server_can_tell_a_newer_client_what_is_wrong_with_a_call` |
| A caller who may not use a failed server does not see its name in a list, and calls to it are refused as before. | `mcp::failures::a_caller_is_not_told_about_a_failed_server_they_may_not_use` |
| The companion's metrics name a missing server and the time it was last there, and agentgateway's log gives the reason. | `mcp::failures::metrics_and_logs_name_the_missing_server_and_since_when` |
| With one server down, lists and calls are refused when the companion, the policy service, the database or the audit log cannot answer. No call reaches a server, and with the companion down no list does. | `mcp::failures::lists_and_calls_are_refused_when_they_cannot_be_checked_or_recorded` |
| A tool's progress messages reach the caller while the tool is still running, in both generations. | `mcp::generations::progress_reaches_the_caller_while_the_tool_runs` |
| Session IDs, event streams, batches, unsupported methods and versions, notifications, oversized bodies and conflicting method headers are answered by the gateway, after sign-in, with the status and error clients expect, and reach no server. | `mcp::generations::the_gateway_answers_what_no_server_should_see` |
| The official TypeScript client, with default and automatic version choice, lists and calls tools of servers built with the current and the older official library, answers a tool that asks for input, and is refused a hidden tool (run by CI's `mcp-conformance` job). | `mcp::official_libraries::official_clients_reach_a_current_server_without_choosing_a_version`, `mcp::official_libraries::official_clients_reach_an_older_server_with_sessions_beside_a_newer_one` (ignored by default) |
| The current and the older official TypeScript client keep their connection after a call to a stopped server. With the README's routes of its own, a silent server built with the older library is left out of their lists (run by CI's `mcp-conformance` job). | `mcp::official_libraries::official_clients_go_on_after_calling_a_stopped_server`, `mcp::official_libraries::a_silent_official_server_with_routes_of_its_own_does_not_stop_the_others` (ignored by default) |
| KServe's metadata, readiness, and health paths through agentgateway, with the example Cedar policies: per model (`/v2/models/{name}`, `.../ready`) a researcher gets the KServe server's answers and a support user with no role 403 at the gateway check, with no server reached; server-level (`/v2`, `/v2/health/live`, `/v2/health/ready`) every signed-in caller gets the companion service's answers; without sign-in, 401 on every one; a request that does not read a server-level path gets 405; the gateway checks are recorded with the actions `list` and `server_status`; nothing is charged; asked directly, without a request id the gateway check handed out or with one already used, the service refuses with 403. | `first_slice::kserve_metadata_readiness_and_health_paths_check_access` |
| Every rate kind is charged from the usage counts: token kinds split so nothing counts twice (input text is input less cache reads, cache writes, audio and image tokens; reasoning apart only with a reasoning rate), images, characters and seconds of audio from the checks and reports, and a price per request for KServe; a service tier rate and a minimum input size rate apply over the plain rate; each charge records its route, price version, served model and split counts, and each part its quantity, rate and amount. Usage with no route, no price or no rate, and counts that contradict each other, is recorded as unpriced and counted, never refuses, and is not charged when a price is added later; a report delivered again charges nothing. | `charging::every_rate_kind_and_tier_is_charged_from_the_counts_and_the_rest_is_unpriced` |
| Through the pinned agentgateway, with two companion instances on one database: a chat at the priority tier, a streamed chat at a minimum-input-size tier, an Anthropic message with cache writes, an embedding with a price per request, an image generation (the number of images from the gateway check), speech (characters from the gateway check) and a transcription (seconds of audio) are each charged from their counts at their route's price; a route without a price and a model without a route are served and their usage recorded as unpriced and counted; the same reports delivered again to either instance, after the unpriced route gets a price, change nothing. | `usage_charges::requests_are_charged_from_their_counts_once_and_unpriced_usage_never_refuses` |
| Through the pinned agentgateway: a request whose answer is held while a new price version takes effect is charged at the version in effect when its gateway check allowed it, and the next request at the new version. | `usage_charges::a_price_change_during_a_request_does_not_change_its_charge` |
| Charges added to the hourly, daily, weekly and monthly totals by several workers at once equal the ledger exactly, in every period and for every combination of user, team, organization, model, route and group, with their quantities by usage kind; a usage report arriving after the others were added counts in the period its request started; the spending report, every page of it, its CSV export and the list of requests behind a month hold exactly the ledger's totals. | `spending::rollups_and_reports_match_the_ledger_exactly_and_late_reports_land_in_their_period` |
| Retention removes request detail older than its window (unless not yet added to the totals) and totals whose period is past its retention, and leaves every other total exactly as it was; a detail window under two days is refused. | `spending::retention_removes_expired_data_and_keeps_every_kept_total` |
| A request reported to a running instance shows in its spending report within 10 seconds. | `spending::a_charge_shows_in_the_spending_report_within_ten_seconds` |
| Roles from claims through role mappings: a team lead (of named teams, or of the teams in its token's claim) reads spending, budgets, requests and refusals of its teams only and is refused with 403 naming another team or anything not limited to teams; a finance viewer reads all spending, its export and prices, and nothing else; a developer reads only their own spending, requests and budgets; a person with two roles holds both; a team lead mapping without its teams is refused, and a new mapping applies at once. | `spending::each_scoped_role_reads_only_its_scope_and_is_refused_outside_it` |
| Ignored, run by its own CI job: on 10 million charges over a week, 10,000 users and full retention of the totals, each spending report a screen or an export needs answers within 2 seconds at the 95th percentile; prints each one's times. `SPENDING_SCALE` (such as `0.05`) shrinks the data set for a quick run. | `spending::spending_reports_answer_within_two_seconds_on_the_generated_data_set` |
| Through the pinned agentgateway: two image generations of different size and quality are each charged at the image rate whose size and quality conditions match what they asked for, not at the price's other image rates. | `usage_charges::images_are_charged_at_the_rate_for_their_size_and_quality` |
| Through the pinned gateway, a signed-in live voice session charges both responses, stops at the team budget, records the refusal and blocks reconnection. | `first_slice::live_voice_charges_each_response_and_stops_at_the_team_budget` |
| Through the pinned agentgateway, reading its request and token counters, dropped chat and speech reports show as a shortfall of two reports and the exact missing token counts. Everything agrees once both reports arrive. | `usage_charges::the_gateway_counters_reveal_a_dropped_report_and_agree_once_it_arrives` |
| Against a fake gateway's request and token counters, with two companion instances: a dropped report raises a shortfall of one report and its tokens and the alert, cleared once the report arrives late; the same reports delivered again change nothing; a gateway restart leaves out the interval it happened in on both sides, so the usage it lost raises nothing; one report's usage recorded under a second request is an excess. The system health view shows both instances, the report delay, each one's reconciliation and its jobs. | `reconciliation::lost_and_twice_recorded_reports_are_found_and_a_gateway_restart_is_left_out` |
| Unpriced usage is listed newest first with its reason, route and model, in pages with a cursor, filtered by reason, model, route or usage kind; an unknown reason, a bad cursor or limit, and an unknown parameter are refused. | `reconciliation::unpriced_usage_is_listed_in_pages_with_its_reason_route_and_model` |
| One bad record in a batch of 2,000 audit records refuses only that record, found by splitting the batch, with at most 23 statements; prints how long good records waited. | `audit::one_bad_record_in_a_large_batch_is_found_by_splitting` |
| A failure of a whole audit batch (no permission, Postgres unreachable) refuses every record with one statement and no splitting. | `audit::a_failure_of_the_whole_batch_refuses_every_record_without_splitting` |
| While checks keep arriving, the database server is killed and started again: some checks are refused with 503 between the kill and the restarted server accepting connections, and every check answered otherwise (gateway allows, server allows, and server refusals, before, during, and after the restart) has a complete audit record, naming the caller, roles, action, group, and decision id. | `audit::no_answered_check_is_missing_from_the_audit_log_across_a_database_restart` |
| A model list request id serves one attempt: after an attempt the policy service failed (503), a second gets 403; an id whose gateway check is more than 10 seconds old gets 403; a fresh id is listed once, with one record per model; a request that does not read the list gets 405 and uses up its id; every refusal is recorded. | `model_list::a_request_id_serves_one_attempt_and_only_shortly_after_its_gateway_check` |
| Eight attempts at once with one unused model list id, for ten ids, on a database whose default isolation level is repeatable read (the service's connections still run at read committed): each id is listed exactly once, and the other seven attempts get 403 with a refusal record each, never 503. | `model_list::attempts_at_the_same_time_with_one_id_get_one_list_and_recorded_refusals` |
| The largest batch request a model list can send (1,000 models with names as long as allowed, and the largest caller, every identity value made of characters JSON escapes) fits the policy service's default request limit. | `model_list::the_largest_listing_request_fits_the_policy_services_limit` |
| While each audit write takes half a second and more model lists are being recorded than the audit writers have connections, the lists and a permitted check are all recorded. | `audit::a_check_is_recorded_while_model_lists_use_every_connection` |
| Audit records written together (a model list's) are all written, or none is when Postgres refuses one of them. | `audit::records_written_together_are_all_or_nothing` |
| The audit log refuses `UPDATE`, `TRUNCATE`, and deleting a record younger than six months, even for its owner, allows deleting older ones, and gives each record its own decision id. | `audit::the_audit_log_refuses_changes_and_early_deletion` |
| A batch of usage reports is charged once, to exactly the budgets the request's last allowed server check recorded (not a budget it did not read, nor one removed since), in the period in which the request started; repeats charge nothing; reports without a gateway allow, or without a server allow, are unmatched; a server check recorded before budget ids were recorded charges no budget; a running total stops at the largest count; overlapping batches in different orders do not deadlock. | `charging::charging_is_idempotent_and_goes_to_the_budgets_the_checks_recorded` |
| With the time zone `Asia/Kolkata`, a charge for a request that started at 19:00 UTC counts in the next local day and in the local hour that started at 18:30 UTC, and the budget read sees it there. | `charging::charges_count_in_the_periods_of_the_time_zone` |
| The settings' budgets, written by four instances starting at once: exactly one writes them, the default budgets replacing the stored ones whole, each initial budget is added exactly once (a custom period's start read in the configured time zone), a later start never overwrites a changed budget, a user first seen afterwards receives the defaults while the owners named in the settings do not, later starts keep the stored defaults whether the settings leave them out or list others, say when the settings differ, and do not add back an initial budget removed. | `budgets::settings_budgets_are_written_once_and_defaults_go_to_new_callers` |
| Only the first start writes the settings' budgets, even when it lists none: a later start neither replaces defaults added since with an empty list nor adds an initial budget, and it reports the settings as differing, except for a custom start moved by whole periods. | `budgets::only_the_first_start_writes_the_settings_budgets` |
| A budget removed while a batch of cost reports is being charged does not fail the batch: the charge waits for the removal, skips the removed budget, and charges the others (without the lock, the batch failed). | `charging::a_budget_removed_during_a_charge_is_skipped_without_failing_the_batch` |
| The running service accepts a gzip-compressed export on its usage report port, charges it at its own prices before answering, and counts it in its metrics, but not the tokens of a request no server check allowed; when charging fails it answers `UNAVAILABLE`. | `charging::the_receiver_accepts_gzip_and_asks_for_a_retry_when_charging_fails` |
| With a lock held on the audit log, a check is refused with 503 within the writers' 3-second statement limit, readiness reports not ready, and both recover once the lock is released. | `audit::a_stuck_audit_log_refuses_checks_within_the_deadline_and_reports_not_ready` |
| The budget read sees every budget of the user and team, only the current period's spending, and ignores a row for a later period written by a clock running ahead. | `ledger::the_budget_read_sees_only_the_current_period_even_with_a_clock_ahead` |
| On a filled ledger (40,000 budgets, 400,000 usage rows), the budget read uses the owner and usage indexes rather than scanning a table. | `ledger::the_budget_read_uses_indexes_on_a_filled_ledger` |
| On a filled ledger (100,000 requests), the charge finds each request's gateway allow and last server allow through the partial indexes on allows rather than scanning the audit log. | `ledger::the_charge_finds_gateway_allows_by_index_on_a_filled_ledger` |
| Two instances of a new deployment start at once behind agentgateway; exactly one imports the settings file's groups and models, every model pending approval and recorded as changed by the settings, and a restart imports nothing again. A model the registry lacks, one pending approval, and a disabled one are each refused with 403 and their reason (`model_not_registered`, `model_pending_approval`, `model_disabled`) and reach no server. A model proposed and approved at the second instance is served through the first within two seconds, with no change to the gateway's configuration, and a disabled one refused as fast; a stale version is refused with 409; every decision is recorded. | `registry::each_refusal_reaches_the_caller_and_approval_makes_a_model_routable` |
| The drift lists: a model callers asked for that the registry lacks is listed with how often and when, until it is registered; a server label that served a model with no provider route is listed until the route is added, and again once it is removed; a second route with the same label is refused. | `registry::the_drift_lists_show_unregistered_models_and_labels_without_a_route` |
| Groups are data: one is added (a second of the same name is refused), its description changed at its version; a group with models cannot be removed; a model moves between groups; an empty group is removed at its version, and a stale version is refused. | `registry::groups_are_added_changed_and_removed_through_the_api` |
| Price versions are immutable: a saved version and its rates cannot be changed, removed or truncated, even with SQL, and its route cannot be removed. A save at a stale version, effective in under two seconds, or with an unknown rate kind is refused. An approved model warns of a route without a price, and once the version applies at both instances, of a usage kind without a rate; the version, its source and its change record are shown. | `prices::versions_are_immutable_and_a_priced_route_keeps_its_history` |
| A price saved at the second instance applies at both, and in the model list callers get through the pinned agentgateway, within four seconds of saving, with no restart. A version scheduled four seconds ahead lists as scheduled at both instances, with the earlier version still in effect, then applies at its time at both instances and in the model list, the earlier one superseded; the price at a past date is still the one that applied then. | `prices::a_scheduled_version_lists_as_scheduled_and_then_applies_on_both_instances` |
| A price proposal is not in effect, at either instance or in the model list, until another admin approves it; its proposer is refused approving or rejecting it (403, `own_proposal`), and the database refuses recording it as decided by its proposer; an unpriced route with a proposal can be removed, and its proposal goes with it. Approved at the second instance, it applies at both within five seconds and in the model list through the gateway, and its route can no longer be removed, the version recording the proposer, the approver and the proposal; a second decision is refused with 409. | `proposals::a_proposal_is_not_in_effect_until_another_admin_approves_it` |
| A bulk approval holding the approver's own proposal approves none; a rejection changes nothing. Two proposals approved together for six seconds ahead list as scheduled at both instances, then apply at their time. Of two proposals for one route, approving one supersedes the other, which can then no longer be approved. | `proposals::a_proposal_approved_for_a_future_time_lists_as_scheduled` |
| An agent with the default permission sets lists the proposal tools, reads a model whose name holds `/` through MCP by giving the name as it is, and proposes a price through MCP; it is not in effect until a person approves it. Granted `approve_prices`, the agent is refused its own proposal and approves a person's, recorded under its identity with the interface `mcp`. | `proposals::an_agent_proposes_through_mcp_and_a_person_approves` |
| agentgateway's built-in price list and the deployment's own `modelCatalog` entries are imported as proposals for the routes without a price, matched by upstream provider and model, the deployment's entries first; a route in neither is listed as skipped, and importing again adds nothing. The importer may approve the built-in list's proposals but not the deployment entries they sent. | `proposals::the_gateway_price_lists_are_imported_as_proposals` |
| 48 first requests at the same time from two new users of one team and organization and that team's API key create each user, the team, and the organization once, each with each default budget of its kind once; seeing them again changes nothing, even after the defaults change. | `callers::simultaneous_first_requests_create_each_record_and_its_default_budgets_once` |
| While one transaction has created a team and organization but not committed, eight first requests naming them wait, then create only their own users. | `callers::first_requests_wait_for_a_record_being_created_and_then_create_nothing_more` |
| The identity stage creates the caller's records at the gateway check (the first of several teams); a blocked user, or a blocked team (for its members and its API keys), is refused with 403 at the next gateway check and let through again once unblocked; server checks do not read the records; a caller refused at sign-in creates nothing. | `callers::a_blocked_user_or_team_is_refused_at_the_next_gateway_check` |
| Behind agentgateway, a first request creates the caller's user, team, and organization records, and once the user is blocked the next request is refused with 403 (`blocked`) at the gateway check, recorded under the user, and reaches no server. | `gateway::a_first_request_creates_the_callers_records_and_a_blocked_user_is_refused` |
| The admin interface, with a fake identity provider: every endpoint the OpenAPI document lists refuses a request without a token with 401 (`WWW-Authenticate: Bearer`), a valid token without a listed claim with 403, and a viewer's token with 403 on every changing endpoint, while the viewer may read and the admin do everything (and none of these requests changes anything). A garbage token, an expired or not yet valid one, one for another audience, from an issuer not accepted, of type `JWT` or with no type, signed by another key or a key the issuer does not publish, signed with HS256 using the published public key as the secret, or without a subject or expiry gets 401; a token whose issuer's keys cannot be fetched gets 503. The page, its script and style, and the OpenAPI document are served without a token, with a content security policy allowing only the same address. | `admin::every_endpoint_needs_a_valid_token_with_the_role_it_names` |
| An admin sets an hourly and a weekly budget for a user who has not made a request yet, and the budget read sees both; a second budget with the same periods, and invalid budgets, are refused (without repeating the value); a change or removal at a stale version gets 409 with the budget as it is; a default budget goes to a user created afterwards; blocking and unblocking a user and a team is what the next gateway check reads, and a team never seen cannot be blocked; every change is recorded, newest first, by the admin, with the values before and after, and the record refuses `UPDATE`, `DELETE`, and `TRUNCATE`; an exported file, imported after a budget was removed and another changed, adds and changes them back, a second import changes nothing, and a file in another format or with two budgets of one owner and period is refused whole. A user first named by an admin's budget is created with the default budgets, recorded as `user.create`, and a default with the same periods takes the new limit instead of being doubled. A custom budget starting in the hour New York's clocks repeat is exported with its offset and imports again without moving its boundaries or adding a second budget. | `admin::admins_change_budgets_and_blocks_and_every_change_is_recorded` |
| Export and import hold to one limit: 10,000 budgets export and import again unchanged; with one more, the export is refused with 422 (`too_large`) and an import of that size with 400. | `admin::export_and_import_hold_to_one_limit` |
| A key set the issuer answers with replaces the cached keys even when it holds none: once every key is withdrawn, a token signed by a key that was accepted before is refused at the next fetch (the test fails if an empty answer keeps the old keys). A key set that cannot be fetched (503) keeps the last keys in use: a token signed by a cached key is still accepted, one naming a key never fetched is refused. Each test waits out the one-minute limit between fetches. | `admin::a_key_set_without_usable_keys_replaces_the_cached_keys`, `admin::a_failing_key_set_keeps_the_last_keys_in_use` |
| An import naming a user whose first request is being recorded at the same time (held open in a transaction) waits for it and gives the default budget that request copied the file's limit: one daily budget, no failure (the test fails if the import looks for the budget before creating the owner). | `admin::an_import_racing_a_first_request_updates_the_copied_default` |
| A caller's recent requests show each request's outcome, last decision after the gateway check, and cost once charged, by user and by team; a refused model list makes its request refused, and a served list with a hidden model leaves it allowed; the audit log is looked up by request id and by caller. | `admin::a_callers_requests_and_decisions_can_be_looked_up` |

## Compose stack tests

[The Compose suite](tests/compose/) runs the stack defined in [compose.yaml](../../compose.yaml) using [the example environment](../../.env.example). Each test runs in its own Compose project with free loopback ports. If a test fails, it prints the end of each service log. When it finishes, it removes the stack with `docker compose down -v`. The table describes the default Keycloak run. CI also runs the same scenarios against an independent OAuth server.

| Behaviour | Test |
|---|---|
| `compose.yaml` runs the agentgateway image pinned in `deploy/agentgateway.image`. | `compose_runs_the_pinned_agentgateway_image` |
| From a clean state, after building and pulling every image: with the example configuration, its placeholder API key replaced by the hash of a key the test makes up, in the team support, which has no budget (the only test-only setting), and the example prices saved in the companion's price catalog with the chat model's raised so that one chat costs more than a dollar, the stack becomes healthy and a model server cannot reach the companion service. Then the first slice's end-to-end scenario: alice (a Keycloak demo user in the ml-platform team, which has the one-dollar budget) gets 200 for an embedding and a KServe request (which reaches the KServe server with an exchanged token); dave gets 403 (`forbidden`) for the KServe model from the Cedar rule; alice gets 200 for a chat; the embedding, the KServe call (at its price per call) and the chat are charged through the collector from their usage, the chat above one dollar; alice's next chat gets 429 (`budget_exceeded`); and the audit log holds, in order, a gateway check record for each of the five requests and a server check record for each one the gateway check allowed, with the caller, team, model, decision, status, and Cedar reason, one request id per request. Then sign-in: a request with no credential, a real Keycloak access token whose header type is `JWT` (from a client the test adds through the admin API without the `at+jwt` setting), which agentgateway verifies and the companion service's per-issuer token type check refuses, a token for another audience (from a Keycloak token exchange), a token signed with HS256 using Keycloak's published public key as the shared secret (the algorithm-confusion attack), a copy of alice's token signed by another key, an expired token, a token that is not yet valid, a token from another issuer (these four signed by the test with its own key, naming Keycloak's key), an unknown API key, the made-up API key sent as a token, alice's token sent as an API key, or alice's token together with the made-up API key gets 401 on the chat path and on the KServe path; only the first two and the last reach the companion service, whose audit log records their refusals; and the made-up API key gets 200 for a chat and 403 (`forbidden`, from the Cedar rule) for the KServe model, both recorded under its team. Then token exchange: with the team budget raised (test only), alice's premium chat reaches the mock chat server with a token whose `iss` is the provider's, `aud` is `premium`, and `sub` is alice's, and whose `client_id` or `act`, when the provider issues them, name the gateway's client (from the server's log), her KServe request reaches the KServe server with the same for `kserve-fraud-primary` (from its reply), and the general group's servers received no token at all, so neither the caller's token nor its audience reached a server. Then the model list: alice sees every model, and dave and the API key (team support) only the general ones, on `/v1/models` and `/models`, each list leaving a gateway record and one list record per model, shown or hidden, with the policy service's reason; and no access token or API key the test used appears, whole or as its signature, in any service's log or the companion service's database. Finally `docker compose down -v` leaves no container, network, or volume. | `the_stack_starts_healthy_serves_the_first_slice_and_is_removed` |
| A rolling restart under steady traffic (four clients sending chats and model lists with an API key): each companion instance is restarted in turn, waiting until it is healthy and 10 seconds more, then each copy of the Cedar policy service is stopped and started in turn, and no request is refused; every request has exactly one gateway audit record, every chat is charged once, the companion service received no cost report without a request id (none from the check relay), agentgateway's cost metric equals the ledger, and both instances answered checks. If the test fails, it prints which audit writes were slow, what long database statements waited for, and when the disk was busy. | `rolling::a_rolling_restart_refuses_no_request` |
| Paths around the checks, in the same stack test ([`tests/compose/skip_paths.rs`](tests/compose/skip_paths.rs)): from a model server, agentgateway's admin port, the companion service, the collector, Postgres, and the Cedar policy service cannot be reached, and only agentgateway's read-only readiness and metrics ports can; none of agentgateway's admin, readiness, or metrics ports is published on the host. MCP and agent-to-agent paths, APIs the deployment does not check and price (image variations, audio translations, files, uploads, batches, fine-tuning, vector stores, moderations, Responses API compaction, legacy completions, a POST to the realtime path, rerank, token counting), near misses of the supported paths, one model by its id, other KServe paths, and admin paths get 401 without a credential and 404 (`unsupported_path`) with dave's token, with bodies naming a grouped model. A WebSocket upgrade on the KServe inference path gets 401 without a credential and 400 (`upgrade_not_supported`) for alice, who may use the model. A chat asking to upgrade to HTTP/2 without TLS (`Upgrade: h2c`) gets 401 without a credential and 200 over HTTP/1.1 with dave's token, and an Anthropic message gets 200 in Anthropic's format and is charged. A chat over HTTP/2 from the first byte gets 401 without a credential; with dave's token it passes the gateway check and a server check before each of its three attempts, and gets 503, because agentgateway speaks HTTP/2 to the model server too and the mock servers do not. The audit log then holds exactly a gateway refusal for each refused request and, for each allowed one, its gateway check and a server check per attempt, so no refused request reached a model server. A CONNECT request is refused with and without a credential, and nothing is allowed. | `the_stack_starts_healthy_serves_the_first_slice_and_is_removed` |
| Cedar decides who may use which model and which server, through the running stack, with agentgateway's example configuration unchanged and agentgateway's container never recreated or restarted (same id, start time, and a restart count of 0). The example policies are copied where the test can change them and mounted as the policy service's policy directory by an extra Compose file. With them, every decision of the example policies is checked: alice gets 200 for a chat and a KServe request; dave (support) 200 for a chat and an embedding and 403 (`forbidden`) for the KServe model at the gateway check, with no server check; bob (ml-platform) 200 for the premium model and carol (support) 403 for it; carol (a researcher) 200 for the KServe model and bob (not a researcher) 403 for it. The model list shows carol `fraud-detector` but not `frontier-large`, and dave neither. While each audit write takes half a second, a chat is still answered and both checks are recorded; while the write of the gateway check or of the server check hangs, the chat gets 403 after the example's 2 seconds. A changed policy file put in use with `docker compose kill --signal SIGHUP cedar-pdp` swaps dave's access: 403 for the chat model at the gateway check, 200 for the KServe model, with a new policy version in the audit log; an invalid policy file is refused (logged, naming the file) and the previous set keeps answering. Policies that name servers: carol (support, not allowed to embed on the primary) gets 403 five times at the primary's server check, no attempt moves on to the fallback, and bob's embedding sent half a second later is still answered by the primary, so the refusals did not take it out of rotation (had they, bob's team, which may not use the fallback, would have been refused). With the primary chat server answering 503 (a file copied into it switches its failure on), carol's chat fails over to the fallback, alice (whose team may not use the fallback) never gets a 200 and every fallback server check refuses her with 403, and bob, not allowed the chat model, gets 403 at the gateway check with no server check. With the policy service paused (slow), stopped, or replaced by one that answers with an unclear decision, chat and KServe requests get 503 (`check_unavailable`) at the gateway check with no server check; the companion service's log for each refused request shows an unclear answer for the stand-in (the test waits until the stand-in answers) and not for the paused or stopped service. Finally nothing is left behind. | `cedar_policies_decide_who_uses_which_model_and_server` |
| Dollar budgets through the running stack, with budget settings of the test's own (time zone `Asia/Kolkata`; default user budgets of $0.00001 an hour and $0.00002 a week; a team with a 30-second custom period; an organization and a second team with daily budgets) and a second agentgateway instance on the same configuration. A user's two chats use up the hourly budget: chat and KServe inference are refused with 429 naming the user's hourly budget, resetting at the next top of the hour in India (`:00:00+05:30`, half past in UTC) with a matching `retry-after`. Ending the hour (moving the hour's ledger row back) leaves the weekly spending unchanged, as Postgres's own time zone rules count it, and allows both again; the inference call is allowed and not charged (agentgateway reports no cost for it), and two more chats use up both budgets, and the refusal names the week, resetting at local midnight; ending another hour still refuses chat and inference for the week. One chat uses up an organization's daily budget, and the refusal names the organization and local midnight. An API key is charged to its team, whose 30-second budget refuses with a body naming the custom period and resets at the period's end, when the key is allowed again. Fifty concurrent requests across both gateways near a team's daily limit overspend by no more than the cost of the requests not yet charged when the budget ran out: those whose last allowed server check was recorded no later than the commit of the charge that reached the limit, and charged in or after it, by Postgres's commit times (the test prints the measured overspend). No server check allow is recorded after that commit, and both gateways refuse afterwards. Every charge links to a gateway allow and a server allow that recorded its budgets, and the companion service's metrics give dollars, charged requests, and input and output tokens by user, team, organization, and model. | `budgets::dollar_budgets_follow_their_owners_periods_and_time_zone` |
| Browser sign-in through the shared admin listener works with the first companion stopped. After it restarts, both instances recognize the session. The gateway log contains neither callback codes nor session cookies. | `sign_in::people_sign_in_to_the_admin_interface_through_keycloak` |
| The two APIs reject each other’s tokens and a token for both with 401. The admin interface through the running stack, with the example settings and Keycloak's demo users: it is published on 127.0.0.1 only and a request through the model listener cannot reach it. Every API endpoint gets 401 without a token, 403 with the token of alice or dave (no admin claim), 403 with frank's (viewer) on every changing endpoint, and is allowed with erin's (admin). erin gives alice an hourly and a weekly budget, and alice's next chat is checked against both (its server check records both); with the weekly limit at zero her next chat gets 429 naming the week, and with the hourly limit at zero 429 naming the hour; a change from a stale read gets 409; once both have money again her chat is allowed. Her budgets show what she spent once her chats are charged, with what is left and when each resets; her recent requests show their outcomes and cost, and the request the hourly budget refused shows its gateway (200) and server (429) decisions. A request to the admin port from the Postgres container without a token gets 401. Blocking dave, then his team, refuses his next chat with 403 (`blocked`), and unblocking allows it again. Every change is listed, newest first, by erin, with the values before and after, and is in the database; exporting the budgets and importing the file again changes nothing. The web page and its script are served. Finally `docker compose down -v` leaves nothing. | `admin::admins_manage_budgets_and_blocks_through_the_admin_interface` |
| A human signs in with S256 PKCE and a service uses client credentials. Each requests the same MCP resource, receives the gateway audience, and calls the same tool. Keycloak uses a browser and a client-specific audience mapper. The Navikt mock scripts the audience from the requested resource. | `mcp::human_and_service_grants_reach_the_same_tool` |
| Two clients list and call an MCP server's tools without a pause, with the companion service asking the two copies of the Cedar policy service from `compose.yaml`. One copy is stopped and the other killed, one after the other, and every list and call succeeds. With both stopped, the list and the call are refused and no call reaches the MCP server. | `mcp::tools_stay_usable_while_either_policy_service_copy_is_stopped` |
| The MCP demo's gateway file equals the example for a real deployment, except for its servers, sign-in addresses and API key. Needs no Docker. | `mcp_demo::the_demo_gateway_works_like_the_example` |
| Through the images of the companion and the policy service, lists of 3,000 tools from two servers, over 6 MB, are complete and leave out the tool nobody may use, in less than 6 seconds, for clients of 2026-07-28 and of an older version, also when every definition is new and recorded for review. Prints how long each list took, and what the first one spent it on. | `mcp::a_list_of_thousands_of_tools_arrives_complete_and_in_time` |
| Dashboard in headless Chromium through the public address and Keycloak. An administrator creates and edits budgets, blocks a user and checks the next real gateway decision. A viewer cannot change anything. A team lead sees member warnings and refusal reasons and is denied another team. A finance viewer exports spending. A developer sees model prices, budget resets and refusals. Keyboard navigation, automated WCAG 2.2 AA checks using axe and screenshots under `target/dashboard/` run against these pages. | `admin::browser::admins_and_viewers_use_the_admin_page_in_a_browser` |
| Image generation and multipart edits are charged from their usage, once: token usage at the model's token rates; the images of every generation and edit, which the example prices give no rate, are recorded as unpriced, charged nothing, and refuse nothing. | `images::images_are_charged_from_their_usage_once` |
| Speech and transcription are charged from their usage: speech's characters, which the example prices give no rate, are recorded as unpriced and cost nothing; a transcription model with a rate per second of audio is charged it, and one without is recorded as unpriced, charged nothing, and stays in service. | `audio::audio_is_charged_from_its_usage` |
| Prices through the running stack, with a collector that delivers every report twice: a chat is charged at the example price saved in the companion's catalog, once; speech, which has no rate per character, is served twice, charged nothing, and its characters recorded as unpriced and counted in the metric. Then, with nothing restarted, an admin saves a new price for the chat model's route through the admin API, with a rate per character: the next chat and speech are charged at it, the earlier speech stays uncharged and its usage unpriced. agentgateway's and the companion's containers keep their start time and restart count throughout, every charge links to its gateway and server allows and its price version, and nothing is charged twice ([`tests/compose/prices.rs`](tests/compose/prices.rs)). | `prices::requests_are_charged_at_the_companions_prices_which_change_without_a_restart` |
| KServe through the running stack, with the example agentgateway configuration, test Cedar policies next to the example ones, and a primary KServe server that answers inference with 503 while a file exists in it (two KServe servers run, one per group). JSON and binary inference by alice (a researcher in ml-platform) reach the primary group and come back byte for byte as the server answers the same request sent to it directly with a token exchanged for it, and the server receives a token exchanged for its own group with alice's subject. dave (no role) gets 403 at the gateway check and neither KServe server logs a request; without sign-in, 401. The metadata and readiness paths of the model answer alice, refuse dave with 403 and a caller without sign-in with 401; `/v2`, `/v2/health/live`, and `/v2/health/ready` answer every signed-in caller and refuse 401 without sign-in. With the primary failing, carol's request (support, researcher) fails over to the fallback group within itself and succeeds: its own records show an attempt allowed on the primary and then one on the fallback, and it is answered with a token for the fallback (a request that did not fail over within itself, possible on a loaded machine, is followed by another once the primary is back in rotation, at most three; the test prints them); alice, whose team the test policies keep off the fallback, never gets a 200, every fallback server check refuses her, and the fallback server logs none of her requests. Once the primary recovers it answers alice again. With a policy file put in use by SIGHUP that keeps the support team's inference off the primary, carol is refused 403 at the primary's server check five times, the fallback receives nothing, and alice's next request is answered by the primary. agentgateway reports the inference calls without usage; the companion charges each successful call, and nothing else, the example price per call, and alice is still answered afterwards. Finally nothing is left behind. | `kserve::kserve_models_are_checked_fail_over_and_are_charged_per_call` |
| Signing-key rotation at Keycloak through the running stack, with the example configuration and realm and the access token lifetime raised to an hour through Keycloak's admin API (test only). alice's token, signed with the realm's key, is accepted. The demo administrator adds a second RSA key provider with a higher priority through the admin API: Keycloak publishes both keys and signs alice's next token with the new one, which the gateway accepts within 16 minutes, while the old key's token is still accepted. The administrator removes the old provider: Keycloak stops publishing its key, and within 16 minutes the gateway refuses the old key's token, not yet expired, with 401, and still accepts the new key's. agentgateway's container is never recreated or restarted. Keycloak's key set answers must keep `Cache-Control: no-cache` and no `Expires`, which the deployment docs rely on. The test prints how long each step took, counted from when the key change was sent to Keycloak. It waits for agentgateway's 15-minute key refresh, so the per-push job skips it and a weekly workflow runs it ([`tests/compose/rotation.rs`](tests/compose/rotation.rs)). | `rotation::keycloak_key_rotation_is_picked_up_without_a_restart` |

The tests that start containers build every image of the stack, so they are ignored in a
normal run and have their own CI job:

```sh
npm ci --prefix crates/behaviour-tests/dashboard --ignore-scripts
cargo test -p behaviour-tests --locked --test compose -- --include-ignored --test-threads=1 \
    --skip rotation::keycloak_key_rotation_is_picked_up_without_a_restart
```

The key rotation test waits up to half an hour for the gateway to fetch Keycloak's keys again, so
that job skips it, and the weekly workflow
[`key-rotation.yml`](../../.github/workflows/key-rotation.yml) runs it on its own (it can also be
started by hand):

```sh
cargo test -p behaviour-tests --locked --test compose -- --ignored --exact \
    rotation::keycloak_key_rotation_is_picked_up_without_a_restart --nocapture
```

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

The library in [`src/`](src/) holds fakes that later tests can reuse:

- `model_server::ModelServer`: an OpenAI-compatible model server (chat completions, embeddings,
  Responses API, Anthropic messages, model list) that reports token usage, records each request,
  and can be told to fail every request, or the next few, with a chosen status, and to hold its
  answers after the first until the test opens a gate (`wait::Gate`). Its replies come from the
  [`mock-model-server`](../mock-model-server) crate, which the examples also run.
- `kserve::KServeServer`: a minimal KServe v2 server (health, metadata, readiness, inference)
  that records each request, and can be told to fail and to hold its answers the same way.
- `issuer::TokenIssuer`: serves a key set (JWKS), asking clients to fetch it again after one
  second, and mints RS256 tokens with chosen claims and `typ`, with key rotation and retirement. Its token endpoint answers OAuth token exchange
  requests (RFC 8693) with a token for the requested audience, or, when told to, refuses every
  exchange with a chosen status and OAuth error, and records each request.
- `ext_authz::ExtAuthzServer`: an Envoy external authorization service over gRPC whose answer
  (allow, possibly adding headers or a new random id to the request, or deny with a chosen status,
  body, and headers), fixed or computed from each check request, and delay each test controls,
  including a queue of answers for the next checks; it records each check request and each id it
  handed out.
- `otlp::OtlpLogsReceiver`: an OpenTelemetry log receiver over gRPC that stores log records.
- `gateway::Gateway`: starts the pinned agentgateway image with a given configuration, behind the
  firewall described above, waits until it is ready, can rewrite its configuration, and removes the
  container when dropped. It also publishes the metrics port and the admin port (the admin API is reachable only when the
  configuration sets `config.adminAddr: 0.0.0.0:15000`), and can tell from the admin API whether
  an `ai` provider is out of rotation.
- `postgres::Postgres`: runs the official Postgres image, pinned by digest, for tests that need
  agentgateway's or the companion service's database, and removes it when dropped. It can also
  publish the database on a loopback port of the test machine, on a port that survives a restart
  if asked, and kill and restart the server.
- `metrics`: fetches the gateway's Prometheus metrics and picks out samples.
- `gateway::Gateway`: starts the pinned agentgateway image with a given configuration (as JSON,
  or as a file's text with extra files such as secrets), waits until it is ready, can rewrite its
  configuration, and removes the container when dropped.
