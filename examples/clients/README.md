# Client examples: signing in and sending requests

## Registered MCP clients

These examples assume an issuer that supports resource indicators and a gateway at `https://mcp.example.test/mcp`. Register these clients with that issuer first, separately from the demo realm. Use the issuer's discovered authorization and token endpoints, and follow the [identity provider requirements](../../docs/design.md#identity-provider-requirements).

**For a person**, register `agw-plus-mcp-user` as a public client with authorization code, S256 PKCE, and the exact redirect URI `http://127.0.0.1:8765/callback`. Use an OAuth library to generate a fresh verifier, challenge, and state. Send the browser to the authorization endpoint with the query fields below. These examples show decoded values, so let the library URL-encode them.

```text
client_id=agw-plus-mcp-user
response_type=code
redirect_uri=http://127.0.0.1:8765/callback
resource=https://mcp.example.test/mcp
state=<fresh state>
code_challenge=<S256 challenge>
code_challenge_method=S256
```

Check the returned state and issuer, then POST these form fields to the token endpoint.

```text
grant_type=authorization_code
client_id=agw-plus-mcp-user
code=<returned code>
redirect_uri=http://127.0.0.1:8765/callback
resource=https://mcp.example.test/mcp
code_verifier=<original verifier>
```

**For a program**, register `agw-plus-mcp-service` as a confidential client with client credentials and `client_secret_basic`. Grant the service its own permissions. Use the OAuth library to authenticate it with HTTP Basic over HTTPS, using its registered ID and a secret from your secret store. POST these form fields to the token endpoint.

```text
grant_type=client_credentials
resource=https://mcp.example.test/mcp
```

Include any scopes your issuer requires, and send the resulting access token as a bearer token to the MCP URL. Both clients need the same gateway audience. If your issuer cannot issue the MCP URL as an audience, or a program has only an API key, see [Credentials for MCP](../agentgateway/README.md#credentials-for-mcp).

### When a tool call is refused

A refused call is an ordinary tool result marked `isError`. The official libraries return it to your program instead of raising an exception, so pass its text to the model: it says what to do next. A program can act on the code at the start and give the request ID at the end to an administrator.

```python
result = await session.call_tool("tickets_close", {"id": 7, "reason": "done"})
if result.is_error:  # isError before version 2 of the library
    text = result.content[0].text
    # invalid_argument: Argument "id" must be a string. Correct it and call the tool again. Request ID: ...
    if text.startswith("temporarily_unavailable:"):
        ...  # wait a few seconds and try again
```

A tool's own errors arrive the same way, after the tool has run, and nothing stops a tool from using the same words. So repeat a call by program only if doing it twice is harmless. See [all codes](../../crates/companion/README.md#why-an-mcp-request-was-refused).

## Compose demo shortcut

**Not for production.** These scripts sign in with the published demo passwords of
[`examples/keycloak`](../keycloak/README.md) and talk to the stack over plain HTTP.

Two scripts send the same requests to the Compose stack, so you can copy whichever fits your
client:

- [`curl-examples.sh`](curl-examples.sh): bash, curl, and [jq](https://jqlang.org/).
- [`python-examples.py`](python-examples.py): Python 3.9 or later, standard library only.

## Run them

Start the stack as in the [README quick start](../../README.md#quick-start), then, from
the repository root:

```sh
examples/clients/curl-examples.sh
python3 examples/clients/python-examples.py
```

They use the stack's ports on 127.0.0.1: `AGW_PLUS_GATEWAY_PORT` (3000), `AGW_PLUS_KEYCLOAK_PORT`
(8080), and `AGW_PLUS_ADMIN_PORT` (9200), the same settings as in the environment file. If you
changed them in `.env`, run `set -a; . ./.env; set +a` first.

Each step prints the HTTP status and the important part of the answer. A script stops with exit
status 1 at the first answer that differs from the table below, and leaves the stack as it found
it, so it can run again. Neither script prints an access token: the curl script hands the token
to curl through a file descriptor, so it does not appear in the process list either.

## What each step does and should answer

| Step | Request | Expected answer |
|---|---|---|
| 1 | alice and erin, an admin, sign in at Keycloak (`POST /realms/agw-plus/protocol/openid-connect/token`, `agw-plus-demo-cli` for alice and `agw-plus-admin-cli` for erin); erin removes any budget of $0 an hour that alice still has from an earlier run (see below), and approves the models the settings file imported that are still pending (`GET /api/v1/models?status=pending`, then `POST /api/v1/models/{name}/approve` for each whose `proposed_by` is `settings`): a new stack imports the example models pending, and serves none until an admin approves them | 200 and an access token for each; the number of leftover budgets removed, normally 0; the number of models approved, 4 on a new stack and 0 after that |
| 2 | alice chats: `POST /v1/chat/completions` with model `general-chat` | 200, the mock model's reply `Reply from the fake model server.` |
| 3 | alice embeds text: `POST /v1/embeddings` with model `general-embed` | 200, the mock embedding `[0.25, 0.5, 0.75]` |
| 4 | alice runs the KServe model: `POST /v2/models/fraud-detector/infer` | 200, a `fraud-score` between 0 and 1: 0.747 for these inputs, to three decimal places |
| 5 | dave signs in and runs the same KServe model | 403, error type `forbidden`, message `You may not use this model.`: the example Cedar rules allow it to researchers only, and dave is not one |
| 6 | erin adds a budget of $0 an hour for alice through the admin API (`POST /api/v1/budgets` on port 9200); alice chats again | 201 and the limit `0.00`; then 429, error type `budget_exceeded`, `error.budget` naming owner `user`, period `hour`, and limit `$0.00`, and a message starting `The user budget of $0.00 per hour is used up.` and naming when it resets |
| 7 | erin removes that budget (`DELETE /api/v1/budgets/{id}?version=...`); alice chats again | 204 for the one budget; then 200 and the same reply as in step 2 |

All requests to the gateway carry the caller's access token as `authorization: Bearer ...`. The
gateway answers requests it refuses with a JSON body like
`{"error": {"type": "...", "message": "..."}}`; a budget refusal also has a `retry-after` header
and an `error.budget` object with the owner, period, limit, and reset time.

## The over-budget request

The example settings give alice's team, ml-platform, $1.00 a day, and one chat with the mock
model costs well under a cent, so running out for real would take many thousands of requests.
Step 6 shows the same refusal at once: an admin gives alice a budget of her own with nothing to
spend. A budget refuses requests once its spending reaches its limit, so with a limit of $0 the
next request is refused, exactly as when a real budget runs out. Step 7 removes the budget again.

The scripts find the budget to remove by listing alice's budgets (`GET /api/v1/budgets` with
`owner=user` and her id) and removing every one of $0 an hour, the kind step 6 adds; the API has
no way to label a budget. They do this before the first chat, after step 6, and when they stop
early, so a budget left behind by an interrupted run, even one whose answer to step 6 never
arrived, is removed by the next run. Do not give alice a $0 hourly budget of your own on a stack
you run the scripts against. If she has an hourly budget with another limit, step 6 is refused
with 409, because a user has at most one budget per period.

The budget's owner is alice's user id in the companion service: her token's issuer and subject,
joined by `#` (for example `http://keycloak:8080/realms/agw-plus#<subject>`). The scripts read
both from the token they received, without checking its signature, only to name her. The admin
interface and its API are described in
[the companion service's README](../../crates/companion/README.md#the-admin-interface).

## In CI

[`run-against-compose.sh`](run-against-compose.sh) starts a fresh stack from `.env.example` as a
Compose project of its own (`agw-plus-client-examples-` and a random suffix) on free ports, runs
both scripts and, with the API key, the client of the [MCP demo](../mcp/README.md), prints every service's log if anything fails, and always removes that project with
its volumes. It never touches another project, such as a stack you started with
`docker compose up` (the project `agw-plus`), so it can run beside one. The `client-examples` job in
[CI](../../.github/workflows/ci.yml) runs it, after checking the agentgateway image's signature and that every agentgateway service
in `compose.yaml` runs that image.
