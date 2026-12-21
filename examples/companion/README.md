# Example companion service settings

**Not for production.** Host names are the placeholders of the other examples, every connection
is plain HTTP on the examples' private networks, and the budgets and prices are made up for the
demo.

These are the settings the Compose stack ([`compose.yaml`](../../compose.yaml)) gives the
companion service ([`crates/companion`](../../crates/companion/README.md)):

- [`companion.toml`](companion.toml): the service's settings. It names the model groups of the
  [example agentgateway configuration](../agentgateway/README.md) (imported at the first start,
  with their models pending until an admin approves them; see
  [Model groups](../../crates/companion/README.md#model-groups)), asks the Cedar policy service
  loaded with [the example policies](../cedar/README.md), turns on the admin interface for the
  demo admins of [the example Keycloak realm](../keycloak/README.md), and gives the `ml-platform`
  team its demo budget.

The settings hold no prices: the companion service charges every request from its usage counts
at the prices saved in its own price catalog through the admin interface (see
[Prices](../../crates/companion/README.md#prices)). Until a model's provider route has a price,
its usage is served and recorded as unpriced.

[The first slice](../../crates/companion/README.md#the-first-slice) in the companion service's
README explains how the settings fit together, and its [Settings](../../crates/companion/README.md#settings)
section describes every setting.
