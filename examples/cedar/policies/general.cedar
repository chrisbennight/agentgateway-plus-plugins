// Everyone who is signed in may chat with, embed with, and list the general models, such as
// general-chat and general-embed.
@id("general-models")
permit (
  principal,
  action in [Action::"chat", Action::"embeddings", Action::"messages", Action::"list"],
  resource
)
when { resource.group == "general" };
