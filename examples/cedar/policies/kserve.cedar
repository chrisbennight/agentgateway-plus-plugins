// Only users with the "researcher" role may run the KServe fraud-detector model, or see it in the
// model list. The role comes from the token's `roles` claim.
@id("kserve-fraud-detector-researchers")
permit (
  principal,
  action in [Action::"infer", Action::"list"],
  resource == Model::"fraud-detector"
)
when { principal.roles.contains("researcher") };
