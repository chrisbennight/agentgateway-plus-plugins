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
| `--max-request-bytes` | `CEDAR_PDP_MAX_REQUEST_BYTES` | The largest request body accepted, in bytes. Default 17825792 (17 MiB). A tool call's question carries the call's arguments, so keep it above the gateway's own limit (`frontendPolicies.http.maxBufferSize`, at most 16 MiB in the examples); otherwise a permitted call is refused for its size. |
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
- a schema action other than `call_tool` applying to `User` and `McpServer` or `McpTool` whose name
  is not `<server>/<tool>`, or whose server is missing from the schema's own list of servers, if it
  has one (`entity McpServer enum [...]`);
- a schema that declares `call_tool` or a tool's own action but does not accept the `McpServer` and
  `McpTool` entities the service builds (they have no attributes). In a schema without either this
  is only a warning, and every question about a tool is denied;
- a schema whose `call_tool` declares arguments: declare them on the action of each tool that has
  them;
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
  `application/json` is `415`. A body over the limit (`--max-request-bytes`) is `413`. None of these is ever an allow.

### Decision context

Every decision's `context` has:

| Key | Meaning |
|---|---|
| `policy_version` | The version of the loaded policies (see above). |
| `reason` | `permitted`, `no_permitting_policy`, `forbidden`, `invalid_argument` (a tool call; see [Rules on arguments](#rules-on-arguments)), `evaluation_error`, or `unmappable_request`. |
| `policies` | When relevant, the ids of the policies that decided: the permits for `permitted`, the forbids for `forbidden`, the failing policies for `evaluation_error`. At most 32 ids, the first in sorted order, so a decision stays small however many policies matched. |
| `policies_truncated` | `true` when more policies decided than `policies` lists; absent otherwise. |
| `message` | A short explanation, for `invalid_argument`, `unmappable_request` and `evaluation_error`. It never repeats values from the request, so a decision stays small whatever the request contains; an argument is named as the schema names it. |
| `unexamined_arguments` | `true` when a tool call has arguments the schema does not declare, which no policy saw; absent otherwise. |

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
| `resource.type` `"model"` | resource type `Model`; for `"mcp_server"` see [MCP tools](#mcp-tools), and any other type is denied |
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

A policy that permits a server, or one of its tools, is all it takes to use it. Nobody lists the
tools or their arguments:

```cedar
// Every tool of the docs server, for everyone.
permit (principal, action, resource in McpServer::"docs");
// One tool, for one team.
permit (principal in Team::"support", action, resource == McpTool::"tickets/read");
// One tool, for nobody.
forbid (principal, action, resource == McpTool::"docs/delete");
```

| AuthZEN | Cedar |
|---|---|
| `resource.type` `"mcp_server"`, `resource.id` | `McpServer::"<server>"`, the target name in the gateway configuration; it must not contain `/` |
| `action.name`, the tool as its server names it | resource `McpTool::"<server>/<tool>"`, which is `in` its server |
| `context.input` (object) | context `{input: ...}`, holding only the arguments the schema declares for the tool |

The action is `Action::"call_tool"`. The subject is mapped as above. The schema declares this
vocabulary once for all servers and tools, as below; the service adds what a schema leaves out, so
a schema written before it existed needs no change. If a schema already uses the name `call_tool`
for something that does not apply to `McpServer` or `McpTool`, such as a group of its own, that
action keeps its meaning. The general action is then `any_call_tool`, and the service logs a
warning saying so. In the same way, tools have the type `AnyMcpTool` if the schema has an entity type
`McpTool` for something else: one with a fixed list of names, or one that is not `in [McpServer]`,
has no action `call_tool` or `<server>/<tool>`, and has other actions or a required attribute. An
`McpTool` for MCP tools must not require an attribute, because the service does not know one.

```cedarschema
entity McpServer;
entity McpTool in [McpServer];
action "call_tool" appliesTo { principal: User, resource: McpTool };
```

`resource == McpServer::"docs"` covers the server's tools too, like `in`. Because no tool is
listed, the validator cannot tell a mistyped server or tool name from a real one; check a new
policy by listing the tools as a caller it is for.

#### Rules on arguments

A policy can also read a call's arguments. Declare an action for that one tool, named
`<server>/<tool>`, with the arguments the policy reads and no others:

```cedarschema
action "tickets/close" in [Action::"call_tool"] appliesTo {
  principal: User,
  resource: McpTool,
  context: { input: { id: String, reason?: String } },
};
```

```cedar
forbid (principal, action == Action::"tickets/close", resource)
when { context.input.id like "SEC-*" };
```

- **Undeclared arguments are not looked at**, at any depth, and never refuse a call. The decision
  then has `unexamined_arguments: true`, which the companion service notes in the audit log
  without naming them. The operator who permits a tool permits what the tool accepts, and the
  server still checks its own input. A policy cannot react to an argument nobody declared.
- **A declared argument must have its declared type**, so that a value a rule cannot read does not
  get around the rule. Otherwise the call is denied with reason `invalid_argument` and a message
  that names the argument and what it must be, such as `argument "id" must be a string`. `null`
  for an argument declared optional counts as absent.
- **Declare an argument optional (`reason?: String`) unless the tool itself requires it.** A call
  without an argument declared as required is denied, with `argument "id" is missing; it must be a
  string`. Cedar makes a policy test an optional argument first:
  `context.input has reason && context.input.reason == "..."`.
- **Everything else about the tool stays the same.** Policies about `call_tool`, the tool, or its
  server go on covering it, whether the action is declared for `McpTool` or `McpServer` and
  whether or not it names the group `call_tool`.
- A whole number may be sent as `5` or `5.0`. For a number with a fraction declare `decimal`,
  which holds four decimal places; IP addresses, dates, and durations are sent as text.

#### A rule on a whole server that reads an argument

An argument that a tool does not declare counts as absent, for lists and calls alike, whether or not
the tool itself is declared. So a rule on a whole server is applied as written to every tool of it.
Write such a rule with `resource == McpServer::"files"`, and declare the tools for `McpTool`. With
`resource in McpServer::"files"`, or tools declared for `McpServer`, Cedar's own check refuses the
rule at startup if a tool it covers does not declare the argument.

| Rule on the server `files` (`resource == McpServer::"files"`) | A tool that does not declare the argument |
|---|---|
| `forbid ... when { context.input.path like "*secret*" }` | not refused by this rule |
| `forbid ... when { context.input.path like "*secret*" \|\| principal in Team::"suspended" }` | refused for the suspended team only |
| `forbid ... when { if context.input.path like "*secret*" then true else principal in Team::"suspended" }` | refused for the suspended team only: whatever the path, the rule would stop them |
| `forbid ... unless { context.input has approved && context.input.approved }` | **always refused, and not listed**: it is never approved |
| `forbid ... when { (if context.input has size then context.input.size else 0) < 10 }` | always refused, and not listed: its size counts as 0 |
| `permit ... when { context.input has size }` | not permitted by this rule |
| `permit ... unless { context.input.path like "*secret*" }` | not permitted by this rule: a permit never applies because of an argument that is not there |

A rule that requires an argument, like the third, is best limited to the tools that have it. Name
them, or put their actions in a group:

```cedar
forbid (principal, action in [Action::"files/write", Action::"files/delete"], resource)
unless { context.input has approved && context.input.approved };
```

The service adds the missing `has` tests when it loads the policies, for the tools that lack what
the policy reads. For every tool whose declaration has it, the policy is used as written. The service
finds what to test through `&&`, `||`, `!`, `if`, and a comparison with `true` or `false`. These
forms are not followed, and a warning that names the policy is logged when it loads:

- **An `if`, `&&` or `||` inside a comparison**, such as `(a || b) == (c || d)`, **or an `if` whose
  test has an `if` with yet another in its test**, where one of the parts reads an argument. The
  whole of it counts only for tools that declare the argument, so a `forbid` like that may not stop a
  caller from using the others. Join the parts with `&&` and `||` instead, or write two rules.
- **A comparison of `action` with `Action::"call_tool"`, or of `resource` with a server in a policy
  that also names `McpTool`, that is the wrong way round or goes through an `if`**, such as
  `Action::"call_tool" in action` or `(if ... then Action::"call_tool" else ...) == action`. It does
  not cover a tool with an action of its own, or a server's tools. `==`, `!=`, `action in ...`, and
  lists with `contains` and `containsAny` are followed.

A warning also names each `forbid` that reads an argument some tool may lack.

**A policy cannot read an argument that two of its tools declare with different types**, such as
`path` as a `String` in one and a `Long` in the other. The service then refuses to start, or keeps
the policies it had if it is reloading, and names the policy, the argument, and both tools. Limit the
rule to the tools it is meant for, or declare the argument with one type:

```cedar
forbid (principal, action == Action::"files/read", resource)
when { context.input.path like "*secret*" };
```

A policy with hundreds of nested conditions, such as a long chain of `if` and `else`, takes seconds
to load; write separate policies instead.

Actions can still be grouped (`action "tickets/close" in [Action::"writes"]`) and a group named in
a policy (`action in Action::"writes"`). A group covers only the tools declared in it.

#### Which tools a caller is shown

A question with no `input` (no `context`, or an empty one) asks whether the tool could be
permitted for some arguments, which is what a client needs to show a caller only the tools they
may use. For a tool without declared arguments the answer is that of a call. For one with them it is
decided with the policies changed so that no part depends on the value of an argument the tool
declares: a `permit` applies whenever it could for some arguments, and a `forbid` only when it would
for all of them. An argument the tool does not declare is absent here too, and the parts about the
caller go on counting. A changed policy that then fails to evaluate (because a part that was
replaced decided first) is skipped rather than denying the question. So a tool is shown if some
arguments could be permitted, and also when the conditions on their values can never all hold. A
context with anything else is denied.

#### Upgrading from a schema that declares every tool

Earlier versions refused a tool the schema did not declare, and a call with an argument it did not
list. Existing schemas and policies still load and permit what they did, and those refusals are
gone. Check three things:

- **A schema that already has the names `McpTool` or `call_tool` can stop startup**, because they now
  have a meaning. If `McpTool` is the type of your tools, remove its required attributes or mark them
  optional (`owner?: String`), and name each action on it `<server>/<tool>`. If `call_tool` declares
  arguments, declare them on the action of each tool that has them.
- **A policy that names a group of tools does not cover new ones.** The earlier examples permitted
  a server through such a group. Change one line per server, and the tool declarations can go,
  except those with an argument a policy reads:

  ```cedar
  // Before: only the tools the schema puts in the group "docs".
  permit (principal, action in Action::"docs", resource == McpServer::"docs");
  // After: every tool of the server.
  permit (principal, action, resource in McpServer::"docs");
  ```

  The same holds for a `forbid`. Beside a policy that permits the whole server, a `forbid` on a
  group used to be enough, because a tool nobody had declared was refused anyway. Now the permit
  covers that tool and the group `forbid` does not. To keep callers away from the whole server,
  name the server:

  ```cedar
  // Before: only the tools the schema puts in the group "tickets".
  forbid (principal, action in Action::"tickets", resource);
  // After: every tool of the server.
  forbid (principal, action, resource in McpServer::"tickets");
  ```

- **A policy that already permitted a whole server, or everything, now permits every tool it
  offers**, including any that were hidden only because nobody had declared them. To keep one
  back, forbid it by name with `resource == McpTool::"<server>/<tool>"`, or keep permitting a group.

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
