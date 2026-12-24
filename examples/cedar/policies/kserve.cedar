// Only users with the "researcher" role may run the KServe fraud-detector model, or see it in the
// model list. The role comes from the token's `roles` claim.
//
// Its servers need the caller's own token, which an API key does not have, so a key is not shown
// the model in the model list. Where those servers take no token, remove the `unless` clause and
// keep the semicolon.
@id("kserve-fraud-detector-researchers")
permit (
  principal,
  action in [Action::"infer", Action::"list"],
  resource == Model::"fraud-detector"
)
when { principal.roles.contains("researcher") }
unless { action == Action::"list" && principal has kind && principal.kind == "key" };
