// Only the ml-platform team may use the expensive model. It is in the "premium" group, so the
// general-models policy does not cover it.
@id("expensive-model-ml-platform")
permit (
  principal in Team::"ml-platform",
  action in [Action::"chat", Action::"responses", Action::"messages", Action::"list"],
  resource == Model::"frontier-large"
);
