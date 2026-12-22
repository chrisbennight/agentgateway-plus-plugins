# Example Cedar schema and policies

**Not for production.** These are examples to copy from; write the policies for your own models,
teams, and roles.

They are for the Cedar policy service ([`crates/cedar-pdp`](../../crates/cedar-pdp/README.md)),
which loads [`schema.cedarschema`](schema.cedarschema) and every `*.cedar` file in
[`policies/`](policies) and refuses to start if any policy fails validation against the schema.
In the Compose stack, run `docker compose kill --signal SIGHUP cedar-pdp` after changing a file
here (the schema or a policy) to put the change in use without a restart; the stack mounts this
whole directory, so a file an editor replaces is seen too; a set that fails validation is refused and the
previous one kept.

| File | Policy id | Rule |
|---|---|---|
| [`policies/general.cedar`](policies/general.cedar) | `general-models` | Everyone may chat with (chat completions, the Responses API, or Anthropic messages), embed with, generate and edit images, synthesize speech, transcribe audio, and list the models in the `general` group. |
| [`policies/expensive.cedar`](policies/expensive.cedar) | `expensive-model-ml-platform` | Only the `ml-platform` team may use `frontier-large`. |
| [`policies/kserve.cedar`](policies/kserve.cedar) | `kserve-fraud-detector-researchers` | Only users with the `researcher` role may run (`infer`) or list the KServe model `fraud-detector`. |
| [`policies/mcp.cedar`](policies/mcp.cedar) | `mcp-docs-everyone` | Everyone may use every tool of the MCP server `docs`. |
| | `mcp-tickets-support` | Only the `support` team may use the tools of the MCP server `tickets`. |
| | `mcp-tickets-no-delete` | Nobody may use, or is shown, the tool `delete` of `tickets`. |
| | `mcp-tickets-read-ticket-digest` | One API key, `ticket-digest` of the team `reports`, may read tickets. |
| | `mcp-tickets-keep-security-open` | Nobody may close a ticket whose id starts with `SEC-`; support still sees the close tool. |

Anything no policy permits is denied.

## Adding an MCP server

Add the server to the gateway configuration and one policy that permits it, under the same name:

```cedar
permit (principal, action, resource in McpServer::"calendar");
```

That covers every tool the server offers, now and later, with whatever arguments they take. The
schema does not change. Narrow it as for a model, for example to `principal in Team::"support"`, or
name one tool with `resource == McpTool::"calendar/search"`.

**Advanced: a rule on an argument.** Only a policy that reads an argument needs it declared. The
schema declares `id` of the tool `tickets/close` for the last policy above. A call may still carry
any other argument, but one whose `id` is missing or is not text is denied. See
[Rules on arguments](../../crates/cedar-pdp/README.md#rules-on-arguments), and
[Upgrading](../../crates/cedar-pdp/README.md#upgrading-from-a-schema-that-declares-every-tool) if
your schema declares every tool.

## Model groups

The model group is not in the token or the request: the companion service looks it up by model
name, and uses the same group to choose the server group in the example agentgateway
configuration. These examples assume `general-chat` and `general-embed` are in `general`,
`frontier-large` in `premium`, and `fraud-detector` in `kserve-fraud`. Team, organization, and roles come from the
token claims set by the example Keycloak realm ([`examples/keycloak`](../keycloak/README.md)).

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
again through the running Compose stack, with real Keycloak tokens. The end-to-end tests in
`companion::mcp` check the MCP rules through the gateway and the companion service.
