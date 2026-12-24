// Only the ml-platform team may use the expensive model. It is in the "premium" group, so the
// general-models policy does not cover it.
//
// Its server needs the caller's own token, which an API key does not have, so a key is not shown
// the model in the model list. Where that server takes no token, remove the `unless` clause and
// keep the semicolon.
@id("expensive-model-ml-platform")
permit (
  principal in Team::"ml-platform",
  action in [Action::"chat", Action::"responses", Action::"messages", Action::"list"],
  resource == Model::"frontier-large"
)
unless { action == Action::"list" && principal has kind && principal.kind == "key" };
