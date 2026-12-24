# cedar-pdp: the Cedar policy service

Answers access questions such as "may this user chat with this model?" or "may this user call
this MCP tool with these arguments?" by evaluating [Cedar](https://www.cedarpolicy.com/) policies.
The companion service asks it before every model call and again before each server attempt, and
for every MCP tool call and tool list, using the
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
| `--max-request-bytes` | `CEDAR_PDP_MAX_REQUEST_BYTES` | Largest request body accepted, in bytes. Default 17825792 (17 MiB). A question about a tool call carries the call's arguments, so keep this at or above the largest request the gateway passes on (see [Limits for MCP](../companion/README.md#limits-for-mcp)). |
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
- a policy that fails Cedar's validator in strict mode against the schema. MCP tools and their
  arguments are the exception: they need no declaration (see [MCP tools](#mcp-tools)). A policy for
  every `resource` may read an attribute that only models have; for tools it then does not apply.
  Behind `context.input has x && ...` a misspelled user attribute may not be found at startup. A
  `forbid` with one then refuses the calls that carry `x`, and the audit log names the policy. A
  `permit` with one permits nothing, so tools that only it permits are not listed;
- a schema that does not declare the entity types `User`, `Team`, `Organization`, and `Model`, or
  any of the actions `chat`, `responses`, `speech`, `realtime`, `transcribe`, `generate_image`, `edit_image`, `embeddings`, `messages`, `infer`, `list` applying to
  `User` and `Model` (declare every action, even if no policy permits it);
- a schema that does not accept the entities the service builds from requests, for example one
  that requires a `Model` attribute the mapping never sets (checked for every action, with and
  without the optional kind, team, organization, roles, and server);
- a schema action applying to `User` and `McpServer` (a tool) whose name is not
  `<server>/<tool>`, or a schema that does not accept the `McpServer` entity the service builds
  (it has no attributes);
- policy templates (not supported), or two policies with the same id.

Validator warnings, such as a policy that can never apply, are logged but do not stop startup.
Two more warnings help to find spelling mistakes: one lists the MCP tools that policies name and the
schema does not declare, the other the policies that read an argument the schema does not declare.
A third names each `forbid` on one argument or another that a call can avoid by leaving out the first
(see [Missing arguments and other types](#missing-arguments-and-other-types)).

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
decisions. A restart also loads the current files; with two copies, [restart one at a
time](../../docs/operating.md#restarting-the-policy-service), because every request that needs a
decision is refused while none is running.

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
| `POST /access/v1/evaluations` | Several questions in one call, used to filter the model list and MCP tool lists. |
| `GET /.well-known/authzen-configuration` | AuthZEN metadata: `policy_decision_point`, `access_evaluation_endpoint`, `access_evaluations_endpoint`. |
| `GET /healthz` | `{"status": "ok", "policy_version": "..."}` once the policies are loaded. |

An `X-Request-ID` request header is copied to the response.

### Status codes and deny on error

- A decision, allow or deny, is always `200` with `{"decision": true|false, "context": {...}}`.
- A request that is well formed but cannot be turned into a Cedar request (an unknown action, a
  subject that is not a user, a missing model group, a property of the wrong type) is denied with
  reason `unmappable_request`.
- If a `forbid` fails while being evaluated, the request is denied with reason
  `evaluation_error`, even if another policy permits it. (Cedar on its own skips the failing
  policy, which could let a request through that the `forbid` was meant to stop.) For the arguments
  of a tool call there are exceptions, see [Missing arguments and other
  types](#missing-arguments-and-other-types). A `permit` that fails permits nothing.
- A body that is not JSON or not a JSON object is `400` with a plain-text message. So is a
  `subject`, `action`, `resource`, or `context` that is present but not a JSON object (`null`
  included), and a missing required field (`subject`, `action`, `resource`, `type`, `id`,
  `name`). On the batch endpoint the same rules apply to each `evaluations` entry, and `options`
  and each entry must be objects; an entry that leaves a field out inherits the top-level value.
  The single endpoint ignores fields it does not use. A content type other than
  `application/json` is `415`. A body over `--max-request-bytes` is `413`. None of these is ever an allow.

### Decision context

Every decision's `context` has:

| Key | Meaning |
|---|---|
| `policy_version` | The version of the loaded policies (see above). |
| `reason` | `permitted`, `no_permitting_policy`, `forbidden`, `evaluation_error`, or `unmappable_request`. |
| `policies` | When relevant, the ids of the policies that decided: the permits for `permitted`, the forbids for `forbidden`, the `forbid` policies that failed for `evaluation_error`. At most 32 ids, the first in sorted order, so a decision stays small however many policies matched. |
| `policies_truncated` | `true` when more policies decided than `policies` lists; absent otherwise. |
| `skipped_policies` | For a tool call, the ids of `forbid` policies about a whole server that had no say because an argument has another type than they expect; absent when there are none. At most 32. |
| `message` | A short explanation, for `unmappable_request` and `evaluation_error`. It never repeats values from the request, so a decision stays small whatever the request contains. |
| `tool_visible` | `true` when a tool call is refused although the caller is shown the tool. Absent from any other refusal of a call: the caller must not learn whether such a tool exists. |
| `argument` | For a refused tool call, the one argument that a policy naming the tool could not use, as the policy names it: `{"name": "filter.kind", "expected": "a string"}`, or `{"name": "filter.kind", "missing": true}`. Absent when the call was refused for another reason too, or when several policies want different things. |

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
| `subject.id` | `User::"<id>"`; the companion service sends `issuer#subject` for a token and `key:<name>` for an API key |
| `subject.properties.kind` (string) | attribute `User.kind`; the companion service sends `person` for a token and `key` for an API key |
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

`kind`, `team`, `organization`, and `server` are optional attributes (`team?: String`), so strict
validation makes policies test for them first, for example
`resource has server && resource.server == "kserve-a"`, or, to say something about API keys only,
`principal has kind && principal.kind == "key"`. A schema declares `kind` on `User`, or the service
refuses to start. Team and organization membership is
usually easier to write with `in`:

```cedar
permit (principal in Team::"ml-platform", action == Action::"chat", resource == Model::"frontier-large");
```

### MCP tools

A new MCP server needs one policy, which says who may use it. It covers every tool of the server,
also those it adds later:

```cedar
permit (principal in Team::"support", action, resource == McpServer::"tickets");
```

Rules about one tool name it as `<server>/<tool>`, and rules about a call read its arguments:

```cedar
// Nobody may delete a ticket, so nobody sees the tool.
forbid (principal, action == Action::"tickets/delete", resource);

// Nobody may close a security ticket.
forbid (principal, action == Action::"tickets/close", resource)
when { context.input.id like "SEC-*" };

// No tool of the files server that takes a path may be given a secret one.
forbid (principal, action, resource == McpServer::"files")
when { context.input.path like "*secret*" };
```

A policy only reaches what it is about. The last one never hides or blocks a tool of the files server
that has no `path`. A policy that reads arguments must name a server or say `resource is McpServer`,
because questions about models have none.

Following Cedar's own MCP schema generator
([`cedar-policy/cedar-for-agents`](https://github.com/cedar-policy/cedar-for-agents)) and Amazon
Bedrock AgentCore, each tool is a Cedar action, and the call's arguments are its context's `input`.
The subject is mapped as above.

| AuthZEN | Cedar |
|---|---|
| `resource.type` `"mcp_server"`, `resource.id` | `McpServer::"<server>"`, the target name in the gateway configuration; it must not contain `/` |
| `action.name` | `Action::"<server>/<tool>"`, the tool as its server names it |
| `context.input` (object) | context `{input: ...}`, the arguments as they were sent |

**How values are read.** Objects, arrays, texts, and true or false keep their type, at any depth. An
argument that is `null` counts as not given. Cedar compares only whole numbers, so a number with a
fraction counts as the next whole number up. So `> 100` and `<= 100` are exact, while `>= 100`,
`< 100` and `== 100` take 99.5 for 100. A sum adds the numbers after this rounding, so 50.5 and 49.5
count as 101: a limit on the sum can refuse a little too early, and a `permit` that asks for a minimum
can permit a little too early. A number too large for Cedar counts as its largest,
9223372036854775807. Nothing in the arguments is taken for a Cedar entity or function.

**Which tools are listed.** A question with no `input` (no `context`, or an empty one) asks whether
the tool could be permitted for some arguments, which is what a client needs to show a caller only the
tools they may use. It is decided with the policies changed so that nothing depends on the arguments:
a `permit` loses the parts of its conditions that read `context` (the terms of a `when`'s top-level
`&&`, or of an `unless`'s top-level `||`, that read it), and a `forbid` loses the terms that read it of
a `when`'s top-level `||` or an `unless`'s top-level `&&`, so a forbid on the caller alone still
applies when written as its own term; a forbid with a condition left empty is left out, even if part
of that condition was about the caller. So a tool may be listed although the conditions on its
arguments can never all hold. A call is asked this question first, so a tool that is not listed cannot
be called. A context with anything else than `input` is denied.

#### Missing arguments and other types

A policy that reads an argument does not apply to a call without it. **So a caller can avoid a
`forbid` by leaving the argument out**, and the server then does whatever it does without it. To
require the argument, say so with `has`:

```cedar
// Closing a ticket needs a reason.
forbid (principal, action == Action::"tickets/close", resource)
unless { context.input has reason };
```

An argument can also have another type than the policy expects, for example `"id": 7` where the
policy says `context.input.id like "SEC-*"`:

| Policy | What happens |
|---|---|
| `permit` | It permits nothing. Another `permit` still can. |
| `forbid` that names tools in its action (`action == ...` or `action in ...`) | The call is refused with reason `evaluation_error`, and `message` names the policy. |
| `forbid` with just `action`, about a whole server | It is skipped, because the tools of a server can use one name for different things. The other policies decide, and `skipped_policies` names it, which the companion writes to the audit log. |

A text that is not an address, decimal or time where the policy reads one with `ip`, `decimal`,
`datetime` or `duration` is treated like another type.

So a caller can avoid a `forbid` about a whole server by sending another type. Where that matters,
name the tool in the policy's action; naming it only in the condition is not enough. Two limits of Cedar itself: `==` between two types is false and not an error, so
`context.input.id == "7"` does not match the number 7, and a sum that is too large makes a `forbid`
refuse that call, whether it names the tool or not.

**Write one `forbid` for each argument.** A policy applies as a whole or not at all. If one policy says
`context.input.path like "*secret*" || context.input.file like "*secret*"`, a call with only a secret
`file` passes, because the policy does not apply without `path`:

```cedar
forbid (principal, action, resource == McpServer::"files")
when { context.input.path like "*secret*" };

forbid (principal, action, resource == McpServer::"files")
when { context.input.file like "*secret*" };
```

Testing for each argument in a single policy (`context.input has path && ... || context.input has file
&& ...`) solves this for a missing argument, but not for a `path` of another type.

**Addresses, decimals and times.** An argument that the schema does not declare is a text, so convert it
after testing for it with `has`:

```cedar
// No tool of the net server may be given a private address.
forbid (principal, action, resource == McpServer::"net")
when { context.input has host && ip(context.input.host).isInRange(ip("10.0.0.0/8")) };
```

Without `ip(...)` around the argument, the policy never matches, because a text is not an address. Cedar
allows `ip(...)` on an argument only behind `has`, and only if no tool in the schema declares an argument
of that name; otherwise the service does not start and names the policy. For a declared argument, see the
next section.

#### Declaring tools

Declaring tools in the schema is optional and never makes the service refuse a call. It is useful in
three ways:

- the startup warnings then point to a tool or argument name that is misspelled in a policy;
- tools can be put in a group (`action in Action::"tickets"`). A group holds only the tools declared
  in it, so for all tools of a server use `resource == McpServer::"tickets"` instead;
- an argument declared as `ipaddr`, `decimal`, `datetime` or `duration` is read as that type if its
  value allows, so a policy that names the tool can say
  `context.input.host.isInRange(ip("10.0.0.0/8"))`.

```cedarschema
entity McpServer;
action "tickets";
action "tickets/close" in [Action::"tickets"] appliesTo {
  principal: User,
  resource: McpServer,
  context: { input: { id: String, reason?: String } },
};
```

Cedar's generator can write these from a server's tool list.

Cedar checks a policy about a whole server against every declared tool, also those of other servers.
If one of them declares an argument with another type than the policy expects, for example `id` as a
text where a policy for another server says `context.input.id > 100`, the policy does not load, and the
error names it. Then leave that argument out of the declaration, or name the tools in the policy's
action.

#### Upgrading from 1.1 or earlier

Existing schemas and policies load as before, and calls that were permitted still are. Earlier
versions refused every tool, argument and type that the schema does not declare. That is no longer so:

- A `permit` for a server covers all its tools, not only the declared ones. A tool that was hidden
  because nobody declared it is now listed and can be called by whoever may use the server. To keep
  it hidden, `forbid` it by name.
- A `forbid` on a declared group of tools does not cover the server's undeclared tools.
- Missing, additional and differently typed arguments no longer refuse a call by themselves. If a
  policy relied on that, for example on `id` being required, add a rule with `has`.
- A misspelled tool or argument name no longer stops startup. The service logs a warning, and until it
  is corrected, a `forbid` with a misspelled name blocks nothing.
- A `permit` that fails to evaluate no longer refuses the request; it permits nothing.
- `null` counts as an argument that was not given, and fractions are accepted.
- An argument declared as an entity type is read as the plain object that was sent, so a policy can no
  longer compare it with an entity.
- The [example policies](../../examples/cedar/policies/mcp.cedar) now require a reason for closing a
  ticket. If you use them as they are and do not want that, remove `mcp-tickets-close-with-reason`.

### Example policies

[`examples/cedar`](../../examples/cedar/README.md) has a schema and policies for the example
Keycloak users, with MCP servers; `tests/examples.rs` checks them. The smaller set in
[`tests/fixtures`](tests/fixtures), used in the commands on this page, has rules for models only.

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

Logs go to standard error. At `info` the service logs startup, each reload with its policy version,
warnings about policies, requests over the size limit, and shutdown.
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

`cargo run --release -p cedar-pdp --example latency` times checks against the policies in
`tests/fixtures`.
Measured on an Apple M6 (12 cores, 24 GB, macOS 27.0.1), Rust 1.99.0, release build:

| Case | Median | p99 |
|---|---|---|
| Decision only: mapping and Cedar evaluation (20,000 runs) | 10 µs | 13 µs |
| One evaluation through the HTTP router in-process, including JSON (20,000 runs) | 12 µs | 15 µs |
| Batch of 50 models through the router (2,000 runs) | 0.49 ms | 0.55 ms |

These exclude the network. Evaluation runs on the request's async worker thread; at about 10 µs
per entry, a full 1000-entry batch would hold it for roughly 10 ms.
