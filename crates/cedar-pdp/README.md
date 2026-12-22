# cedar-pdp: the Cedar policy service

Answers access questions such as "may this user chat with this model?" or "may this user call
this MCP tool with these arguments?" by evaluating [Cedar](https://www.cedarpolicy.com/) policies.
The companion service asks it before every model call and again before each server attempt, using
the
[OpenID AuthZEN Authorization API 1.0](https://openid.net/specs/authorization-api-1_0.html), so the
policy engine can be swapped later without changing the companion service.

## Running

```sh
cargo run --release -p cedar-pdp -- \
  --schema crates/cedar-pdp/tests/fixtures/schema.cedarschema \
  --policies crates/cedar-pdp/tests/fixtures/policies \
  --pdp-url http://127.0.0.1:8180
```

| Flag | Environment variable | Meaning |
|---|---|---|
| `--listen` | `CEDAR_PDP_LISTEN` | Address and port to listen on. Default `127.0.0.1:8180` (this machine only); the container image sets `0.0.0.0:8180`. |
| `--schema` | `CEDAR_PDP_SCHEMA` | Cedar schema file, in Cedar schema syntax. Required. |
| `--policies` | `CEDAR_PDP_POLICIES` | A policy file, or a directory whose entries ending in `.cedar` are all loaded (subdirectories are not searched). Required. |
| `--pdp-url` | `CEDAR_PDP_URL` | The URL callers use to reach this service, published as the PDP identifier in the metadata document. Scheme, host, and port only: no path, and no user name or password. Required, except with `--check`. AuthZEN expects `https`; `http` is accepted with a warning for private networks. |
| `--log-level` | `CEDAR_PDP_LOG_LEVEL` | `error`, `warn`, `info` (default), `debug`, or `trace`. |
| `--check` | | Validate the schema and policies, print the policy version, and exit. Useful in CI for policy repositories. |
| `--health-check` | | Ask the running service at the listen address for `GET /healthz` and exit 0 only on a 200 answer. The container image uses this as its health check. Needs no schema, policies, or URL. |

### Startup checks

The schema and every policy are loaded and checked before the service listens. Any of the
following stops startup with exit code 1 and a message that names the file, line and column, and
policy id:

- a file that cannot be read, or a policy directory with no `*.cedar` files. Every entry ending in
  `.cedar` is read, so a broken link or a subdirectory with that name stops startup instead of
  being skipped;
- a schema or policy that does not parse;
- a policy that fails Cedar's validator in strict mode against the schema;
- a schema that does not declare the entity types `User`, `Team`, `Organization`, and `Model`, or
  any of the actions `chat`, `responses`, `speech`, `realtime`, `transcribe`, `generate_image`, `edit_image`, `embeddings`, `messages`, `infer`, `list` applying to
  `User` and `Model` (a schema written before the audio actions existed must add them, even if no policy
  allows it, or the service does not start);
- a schema that does not accept the entities the service builds from requests, for example one
  that requires a `Model` attribute the mapping never sets (checked for every action, with and
  without the optional team, organization, roles, and server);
- a schema action applying to `User` and `McpServer` (a tool) whose name is not
  `<server>/<tool>`, or a schema that does not accept the `McpServer` entity the service builds
  (it has no attributes);
- policy templates (not supported), or two policies with the same id.

Validator warnings, such as a policy that can never apply, are logged but do not stop startup.

A policy is identified by its `@id("...")` annotation. A policy without one is named
`<file name>#<position>`, for example `general.cedar#2`. An id longer than 256 bytes stops
loading, so a decision that lists ids stays small.

### Policy version

Each loaded policy set has a version, returned with every decision so the audit log can record
which policies made it. It is `sha256:` followed by the SHA-256 digest of the schema text and of
each policy file's name and text, in file name order. Editing, adding, removing, or renaming a
policy file, or editing the schema, changes the version; restarting with the same files does not.
The `/healthz` response also reports it.

### Changing policies while the service runs

Send the process `SIGHUP` (in the Compose stack, `docker compose kill --signal SIGHUP cedar-pdp`)
after changing the policy files or the schema. The service reads and checks them exactly as at
startup and, if every check passes, answers from the new set from then on, with its new policy
version; a request already being answered finishes with the set it started with. If any check
fails, the service keeps answering from the set it had, and logs an error that names the problem
the same way a refused startup does. Nothing else changes: the companion service and agentgateway
need no restart and no new configuration, because they only ask questions and do not keep
decisions. A restart also loads the current files, but the service refuses every check while it is
down.

In a container, mount the directory holding the schema and policies rather than single files,
as the examples below and the Compose stack do: a file mounted on its own stays the old file
inside the container once an editor replaces it on the host, so a reload would not see the change.

Write a new policy file under another name and then rename it into place, so the reload never
reads a half-written file. (A half-written file usually fails its checks and is refused, but one
cut off between two policies would pass with the later policies missing.)

## Endpoints

| Method and path | Purpose |
|---|---|
| `POST /access/v1/evaluation` | One access question. |
| `POST /access/v1/evaluations` | Several questions in one call, used to filter the model list. |
| `GET /.well-known/authzen-configuration` | AuthZEN metadata: `policy_decision_point`, `access_evaluation_endpoint`, `access_evaluations_endpoint`. |
| `GET /healthz` | `{"status": "ok", "policy_version": "..."}` once the policies are loaded. |

An `X-Request-ID` request header is copied to the response.

### Status codes and deny on error

- A decision, allow or deny, is always `200` with `{"decision": true|false, "context": {...}}`.
- A request that is well formed but cannot be turned into a Cedar request (an unknown action, a
  subject that is not a user, a missing model group, a property of the wrong type) is denied with
  reason `unmappable_request`.
- If any policy fails while being evaluated, the request is denied with reason
  `evaluation_error`, even if another policy permits it. (Cedar on its own skips the failing
  policy, which could let a request through that a broken `forbid` was meant to stop.)
- A body that is not JSON or not a JSON object is `400` with a plain-text message. So is a
  `subject`, `action`, `resource`, or `context` that is present but not a JSON object (`null`
  included), and a missing required field (`subject`, `action`, `resource`, `type`, `id`,
  `name`). On the batch endpoint the same rules apply to each `evaluations` entry, and `options`
  and each entry must be objects; an entry that leaves a field out inherits the top-level value.
  The single endpoint ignores fields it does not use. A content type other than
  `application/json` is `415`. A body over 1 MiB is `413`. None of these is ever an allow.

### Decision context

Every decision's `context` has:

| Key | Meaning |
|---|---|
| `policy_version` | The version of the loaded policies (see above). |
| `reason` | `permitted`, `no_permitting_policy`, `forbidden`, `evaluation_error`, or `unmappable_request`. |
| `policies` | When relevant, the ids of the policies that decided: the permits for `permitted`, the forbids for `forbidden`, the failing policies for `evaluation_error`. At most 32 ids, the first in sorted order, so a decision stays small however many policies matched. |
| `policies_truncated` | `true` when more policies decided than `policies` lists; absent otherwise. |
| `message` | A short fixed explanation, for `unmappable_request` and `evaluation_error`. It never repeats values from the request, so a decision stays small whatever the request contains. |

### Batches

The batch endpoint follows AuthZEN: top-level `subject`, `action`, `resource`, and `context` are
defaults for each entry of `evaluations`, an entry's own value replaces the default, and results
come back in request order as `{"evaluations": [...]}`. Without an `evaluations` array, or with an
empty one, it answers like the single endpoint. `options.evaluations_semantic` may be
`execute_all` (the default), `deny_on_first_deny`, or `permit_on_first_permit`; the last two stop
after the first deny or permit and return the results so far. An entry missing a field that no
default supplies, an unknown semantic, or more than 1000 entries is `400`.

## Entity model and AuthZEN mapping

| AuthZEN | Cedar |
|---|---|
| `subject.type` `"user"` | principal type `User`; any other type is denied |
| `subject.id` | `User::"<id>"`; the companion service sends `issuer#subject` for a token, `apikey:<team>` for an API key, and `key:<team>#<name>` for a named API key on an MCP request |
| `subject.properties.team` (string) | attribute `User.team`, and the user is `in Team::"<team>"` |
| `subject.properties.organization` (string) | attribute `User.organization`; the user and their team are `in Organization::"<organization>"` |
| `subject.properties.roles` (array of strings) | attribute `User.roles`, a set; empty when absent |
| `action.name` | `Action::"<name>"`, one of `chat`, `responses`, `speech`, `realtime`, `transcribe`, `generate_image`, `edit_image`, `embeddings`, `messages`, `infer`, `list`; any other name is denied |
| `resource.type` `"model"` | resource type `Model`; any other type is denied |
| `resource.id` | `Model::"<model name>"` |
| `resource.properties.group` (string) | attribute `Model.group`, the model group; required |
| `resource.properties.server` (string) | attribute `Model.server`; absent on the route check, set to the server about to be tried on each server check |

An empty string counts as absent. Other properties, `action.properties`, and the AuthZEN
`context` are ignored; the Cedar context of a model question is empty.

`team`, `organization`, and `server` are optional attributes (`team?: String`), so strict
validation makes policies test for them first, for example
`resource has server && resource.server == "kserve-a"`. Team and organization membership is
usually easier to write with `in`:

```cedar
permit (principal in Team::"ml-platform", action == Action::"chat", resource == Model::"frontier-large");
```

### MCP tools

A question about an MCP tool call names the MCP server as the resource and the tool as the
action, following Cedar's own MCP schema generator
([`cedar-policy/cedar-for-agents`](https://github.com/cedar-policy/cedar-for-agents)) and Amazon
Bedrock AgentCore: each tool is a Cedar action, and the call's arguments are its context's
`input`, with the types the schema declares for that action. The subject is mapped as above.

| AuthZEN | Cedar |
|---|---|
| `resource.type` `"mcp_server"`, `resource.id` | `McpServer::"<server>"`, the target name in the gateway configuration; it must not contain `/` |
| `action.name` | `Action::"<server>/<tool>"`, the tool as its server names it; it must be declared in the schema for `User` and `McpServer` |
| `context.input` (object) | context `{input: ...}`, read with the schema's types for that action |

```cedarschema
entity McpServer;
action "tickets";
action "tickets/close" in [Action::"tickets"] appliesTo {
  principal: User,
  resource: McpServer,
  context: { input: { id: String, reason?: String } },
};
```

A tool not declared in the schema is always denied, and so is a call whose arguments do not
match the declared `input`: an argument not declared, a value of another type, or a number with
a fraction (Cedar has no such numbers). An action with no `appliesTo`, such as `tickets` above,
groups a server's tools so a policy can name them all (`action in Action::"tickets"`). Cedar's
generator can write the `input` types from a server's tool list.

A question with no `input` (no `context`, or an empty one) asks whether the tool could be
permitted for some arguments, which is what a client needs to show a caller only the tools they
may use. It is decided with the policies changed so that nothing depends on the arguments: a
`permit` loses the parts of its conditions that read `context` (the terms of a `when`'s top-level
`&&`, or of an `unless`'s top-level `||`, that read it), and a `forbid` loses the terms that read
it of a `when`'s top-level `||` or an `unless`'s top-level `&&`, so a forbid on the caller
alone still applies when written as its own term; a forbid with a condition left empty is left
out, even if part of that condition was about the caller. A policy whose remaining conditions fail to evaluate (because a
term that was left out decided first) is skipped rather than denying the question. So a tool is
shown if some arguments could be permitted, and also when the conditions on the arguments can
never all hold. A context with anything else is denied.

[`tests/fixtures/schema.cedarschema`](tests/fixtures/schema.cedarschema) is the schema for this
model. The policies in [`tests/fixtures/policies`](tests/fixtures/policies) are test examples:
everyone may use the general models, only the `ml-platform` team may use an expensive model, and
only users with the `researcher` role may run inference on a KServe model.

The examples in [`examples/cedar`](../../examples/cedar/README.md) are a fuller version, written
for the example Keycloak users and with two example MCP servers; `tests/examples.rs` checks them.

### Example

```sh
curl -s 127.0.0.1:8180/access/v1/evaluation -H 'content-type: application/json' -d '{
  "subject": {"type": "user", "id": "https://idp.example|alice",
              "properties": {"team": "ml-platform", "organization": "acme", "roles": []}},
  "action": {"name": "chat"},
  "resource": {"type": "model", "id": "frontier-large", "properties": {"group": "premium"}}
}'
```

```json
{"decision": true, "context": {"policy_version": "sha256:...", "reason": "permitted",
 "policies": ["expensive-model-ml-platform"]}}
```

## Logs

Logs go to standard error. At `info` the service logs startup, the policy version, and shutdown.
At `debug` it logs one line per request (method, route name, status, time taken) and one line per
decision (decision and reason). Methods and routes that are not this service's own are logged as
`other`. Logs never contain request bodies, tokens, request IDs, or any other value from the
request, because a caller can put any text in those.

## Container image

```sh
docker build -f crates/cedar-pdp/Dockerfile -t cedar-pdp .
docker run --rm -p 127.0.0.1:8180:8180 \
  -v "$PWD/crates/cedar-pdp/tests/fixtures:/etc/cedar-pdp/cedar:ro" \
  -e CEDAR_PDP_SCHEMA=/etc/cedar-pdp/cedar/schema.cedarschema \
  -e CEDAR_PDP_POLICIES=/etc/cedar-pdp/cedar/policies \
  -e CEDAR_PDP_URL=http://cedar-pdp:8180 \
  cedar-pdp
```

The build runs from the repository root. The final image is `gcr.io/distroless/cc-debian13`
(pinned by digest), runs as the `nonroot` user, and contains only the binary. It reads the schema
from `/etc/cedar-pdp/schema.cedarschema` and policies from `/etc/cedar-pdp/policies` unless
`CEDAR_PDP_SCHEMA` and `CEDAR_PDP_POLICIES` say otherwise. The image has no shell; its health
check runs `cedar-pdp --health-check`, which asks the running service for `GET /healthz`.

### Exposure

The service has no authentication of its own, and its decisions name the policies that matched.
It must be reachable only by the companion service, on a private network. In the Docker Compose
deployment, put it on an internal network with no published port. The example above publishes it
on the loopback address only, for local testing.

## Latency

`cargo run --release -p cedar-pdp --example latency` times checks against the example policies.
Measured on an Apple M6 (12 cores, 24 GB, macOS 27.0.1), Rust 1.99.0, release build:

| Case | Median | p99 |
|---|---|---|
| Decision only: mapping and Cedar evaluation (20,000 runs) | 10 µs | 13 µs |
| One evaluation through the HTTP router in-process, including JSON (20,000 runs) | 12 µs | 15 µs |
| Batch of 50 models through the router (2,000 runs) | 0.49 ms | 0.55 ms |

These exclude the network. Evaluation runs on the request's async worker thread; at about 10 µs
per entry, a full 1000-entry batch would hold it for roughly 10 ms.
