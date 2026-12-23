// Everyone who is signed in may use the general models, such as general-chat and general-embed, for
// everything but KServe inference, and see them in the model list.
@id("general-models")
permit (
  principal,
  action in [
    Action::"chat",
    Action::"responses",
    Action::"speech",
    Action::"realtime",
    Action::"generate_image",
    Action::"edit_image",
    Action::"transcribe",
    Action::"embeddings",
    Action::"messages",
    Action::"list"
  ],
  resource
)
when { resource.group == "general" };
