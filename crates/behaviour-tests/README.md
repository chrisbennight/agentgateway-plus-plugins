# Behaviour tests

These tests check that the pinned agentgateway release still behaves the way
[the design](../../docs/design.md) relies on. Each test starts the agentgateway image in Docker
with its own configuration, points it at fake servers running inside the test process, and checks
what the gateway does. Every upstream the gateway is configured to call is one of these fakes, so
the tests need no internet access or accounts.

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

The first run pulls the image. Every test uses its own container, fake servers, and ports, so the
tests run in parallel. Containers are removed when each test ends, including when it fails; a
failing test prints the gateway's logs. If a run is interrupted, find leftover containers with
`docker ps -a --filter label=agentgateway-plus-plugins.behaviour-tests=true`.

The workspace's unit tests leave these out: `cargo test --workspace --exclude behaviour-tests`.

Each container's configuration directory is created under `target/behaviour-tests/` in the
checkout, because Docker on macOS (Docker Desktop or Colima) can only mount some host directories
into its virtual machine, and the project checkout is normally one of them.

## What is tested

Item numbers refer to the list of agentgateway behaviours in issue #2. Tests are in
[`tests/behaviour/`](tests/behaviour/).

| Item | Behaviour | Test |
|---|---|---|
| 1 | `jwtAuth` in strict mode rejects a request without a token (401). | `token_checks::strict_jwt_auth_rejects_a_request_without_a_token` |
| 2 | An `authorization` rule reading the token header accepts `typ` `at+jwt` and `application/at+jwt` and rejects `JWT`. | `token_checks::authorization_rule_accepts_only_access_token_types` |
| 4 | With a 300 ms timeout and the default failure mode, a slow or unreachable authorization service gets the request refused (403) at the route level. | `ext_authz_failure::route_level_ext_authz_refuses_when_the_service_is_slow_or_unreachable` |
| 4 | The same at the backend level. | `ext_authz_failure::backend_level_ext_authz_refuses_when_the_service_is_slow_or_unreachable` |
| 5 | A route with the exact path `/v1/models` takes priority over agentgateway's own model list. | `routing::exact_v1_models_route_takes_priority_over_the_built_in_model_list` |
| 11 | A plain route with several backends does not fail over from a failing backend to a healthy one. | `routing::plain_route_with_several_backends_does_not_fail_over` |
| 12 | `/v1/messages` requests go upstream as `/v1/chat/completions` to a `custom` provider with `formats: [completions, embeddings]`, and as `/v1/responses` to the `openAI` provider. | `routing::messages_requests_go_upstream_as_chat_completions_or_responses_by_provider` |
| 13 | Changes to the configuration file take effect without a restart. | `config_reload::configuration_file_changes_apply_without_a_restart` |
| | The example configuration in `examples/agentgateway/config.yaml` loads with no warnings, and refuses requests it cannot check (see [its README](../../examples/agentgateway/README.md)). | `examples::example_configuration_loads_and_refuses_unchecked_requests` |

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

### Configuration reload on macOS

agentgateway notices configuration changes through file-change notifications. Colima's default
setting (`mountInotify: false`) does not pass notifications for host-side writes into its virtual
machine, so the harness writes the new file through Docker (`docker cp` into a helper container
that mounts the same directory). The file in the mounted directory changes exactly as it would if
edited on the host.

## The fakes

The library in [`src/`](src/) holds fakes that later tests can reuse:

- `model_server::ModelServer`: an OpenAI-compatible model server (chat completions, embeddings,
  Responses API, Anthropic messages, model list) that reports token usage, records each request,
  and can be told to fail with a chosen status. Its replies come from the
  [`mock-model-server`](../mock-model-server) crate, which the examples also run.
- `kserve::KServeServer`: a minimal KServe v2 server (health, metadata, readiness, inference)
  that records each request.
- `issuer::TokenIssuer`: serves a key set (JWKS) and mints RS256 tokens with chosen claims and
  `typ`, with key rotation and retirement.
- `ext_authz::ExtAuthzServer`: an Envoy external authorization service over gRPC whose answer
  (allow, or deny with a chosen status and body) and delay each test controls; it records each
  check request.
- `otlp::OtlpLogsReceiver`: an OpenTelemetry log receiver over gRPC that stores log records.
- `gateway::Gateway`: starts the pinned agentgateway image with a given configuration (as JSON,
  or as a file's text with extra files such as secrets), waits until it is ready, can rewrite its
  configuration, and removes the container when dropped.
