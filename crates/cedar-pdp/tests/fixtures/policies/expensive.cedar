// Only the ML platform team may use the expensive model.
@id("expensive-model-ml-platform")
permit (
  principal in Team::"ml-platform",
  action in [Action::"chat", Action::"messages", Action::"list"],
  resource == Model::"frontier-large"
);
