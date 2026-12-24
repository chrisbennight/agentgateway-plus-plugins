# Example companion service settings

**Not for production.** Host names are the placeholders of the other examples, every connection
is plain HTTP on the examples' private networks, and the budget is made up for the demo.

These are the settings the Compose stack ([`compose.yaml`](../../compose.yaml)) gives the
companion service ([`crates/companion`](../../crates/companion/README.md)):

- [`companion.toml`](companion.toml): the service's settings. It names the model groups of the
  [example agentgateway configuration](../agentgateway/README.md) (imported at the first start,
  with their models pending until an admin approves them; see
  [Model groups](../../crates/companion/README.md#model-groups)), asks the Cedar policy service
  loaded with [the example policies](../cedar/README.md), turns on the admin interface for the
  demo admins of [the example Keycloak realm](../keycloak/README.md), accepts sign-in and API keys
  for the [MCP demo](../mcp/README.md), and gives the `ml-platform` team its demo budget.

The settings hold no prices: the companion service charges every request from its usage counts
at the prices saved in its own price catalog through the admin interface (see
[Prices](../../crates/companion/README.md#prices)). Until a model's provider route has a price,
its usage is served and recorded as unpriced.

[The example settings](../../crates/companion/README.md#the-example-settings) in the companion
service's README says what the demo users may do with them, and its
[Settings](../../crates/companion/README.md#settings) section describes every setting and the
environment variable that can give it instead.
