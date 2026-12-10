# Example companion service settings

**Not for production.** Host names are the placeholders of the other examples, every connection
is plain HTTP on the examples' private networks, and the budgets and prices are made up for the
demo.

These are the settings the Compose stack ([`compose.yaml`](../../compose.yaml)) gives the
companion service ([`crates/companion`](../../crates/companion/README.md)):

- [`companion.toml`](companion.toml): the service's settings. It names the model groups of the
  [example agentgateway configuration](../agentgateway/README.md), asks the Cedar policy service
  loaded with [the example policies](../cedar/README.md), turns on the admin interface for the
  demo admins of [the example Keycloak realm](../keycloak/README.md), and gives the `ml-platform`
  team its demo budget.
- [`prices.toml`](prices.toml): our price list for the example models. The configuration check
  refuses to start agentgateway unless the example agentgateway configuration holds exactly its
  token prices, and the companion service charges KServe calls their price per request from it.

[The first slice](../../crates/companion/README.md#the-first-slice) in the companion service's
README explains how the settings fit together, and its [Settings](../../crates/companion/README.md#settings)
section describes every setting.
