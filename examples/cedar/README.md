# Example Cedar schema and policies

**Not for production.** These are examples to copy from; write the policies for your own models,
teams, and roles.

They are for the Cedar policy service ([`crates/cedar-pdp`](../../crates/cedar-pdp/README.md)),
which loads [`schema.cedarschema`](schema.cedarschema) and every `*.cedar` file in
[`policies/`](policies) and refuses to start if any policy fails validation against the schema.
In the Compose stack, run `docker compose kill --signal SIGHUP cedar-pdp` after changing a file
here to put the change in use without a restart (see [Changing policies while the service
runs](../../crates/cedar-pdp/README.md#changing-policies-while-the-service-runs)).

| File | Policy id | Rule |
|---|---|---|
| [`policies/general.cedar`](policies/general.cedar) | `general-models` | Everyone may chat with (chat completions, the Responses API, or Anthropic messages), embed with, generate and edit images, synthesize speech, transcribe audio, use live voice with, and list the models in the `general` group. |
| [`policies/expensive.cedar`](policies/expensive.cedar) | `expensive-model-ml-platform` | Only the `ml-platform` team may use `frontier-large`. An API key of the team is not shown it in the model list, because its server needs the caller's own token. |
| [`policies/kserve.cedar`](policies/kserve.cedar) | `kserve-fraud-detector-researchers` | Only users with the `researcher` role may run (`infer`) or list the KServe model `fraud-detector`. An API key with the role is not shown it in the model list, because its servers need the caller's own token. |
| [`policies/mcp.cedar`](policies/mcp.cedar) | `mcp-docs-everyone` | Everyone may use every tool of the MCP server `docs`. |
| | `mcp-tickets-support` | Only the `support` team may use the tools of the MCP server `tickets`. |
| | `mcp-tickets-no-delete` | Nobody may delete a ticket, so nobody sees the tool. |
| | `mcp-tickets-read-ticket-digest` | One API key, `ticket-digest` of the team `reports`, may read tickets. |
| | `mcp-tickets-keep-security-open` | Nobody may close a ticket whose id starts with `SEC-`; support still sees the close tool. |
| | `mcp-tickets-close-with-reason` | Closing a ticket needs the argument `reason`. |
| [`policies/mcp-demo.cedar`](policies/mcp-demo.cedar) | `mcp-demo-memory-everyone`, `mcp-demo-terraform-everyone` | In the [MCP demo](../mcp/README.md), everyone may use every tool of the servers `demo-memory` and `demo-terraform`. |
| | `mcp-demo-mongodb-support` | Only the `support` team may use the tools of the server `demo-mongodb`. |

Anything no policy permits is denied.

To add an MCP server, start with one policy that permits it, like `mcp-docs-everyone` or
`mcp-tickets-support`. That covers all its tools, and nothing has to be declared in the schema. Then
add policies for single tools, named `<server>/<tool>`, and for arguments. A policy that reads an
argument does not apply to a call that leaves it out, so add one with `has` where the argument must be
there. See [MCP tools](../../crates/cedar-pdp/README.md#mcp-tools).

The model group is not in the token or the request: the companion service looks it up by model
name, and uses the same group to choose the server group in the example agentgateway
configuration. These examples assume `general-chat` and `general-embed` are in `general`,
`frontier-large` in `premium`, and `fraud-detector` in `kserve-fraud`. Team, organization, and roles come from the
token claims set by the example Keycloak realm ([`examples/keycloak`](../keycloak/README.md)), or
from an [API key](../../crates/companion/README.md#api-keys)'s record. A key is the user
`key:<name>`; `principal has kind && principal.kind == "key"` matches every key.

## Checking them

```sh
cargo run -p cedar-pdp -- --schema examples/cedar/schema.cedarschema \
  --policies examples/cedar/policies --check
```

This validates the schema and policies exactly as the service does at startup, prints the policy
version, and exits 0. CI runs it, and the test `crates/cedar-pdp/tests/examples.rs` also checks
that the rules decide as the table says for the demo users. The end-to-end test
`cedar_policies_decide_who_uses_which_model_and_server` in
[`crates/behaviour-tests`](../../crates/behaviour-tests/README.md) checks each model decision
again through the running Compose stack, with real Keycloak tokens, and CI runs the MCP demo with
its API key.
