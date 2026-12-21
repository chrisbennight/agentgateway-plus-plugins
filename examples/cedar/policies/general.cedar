// Everyone who is signed in may chat with (through chat completions, the Responses API, or
// Anthropic messages), embed with, and list the general models, such as general-chat and
// general-embed.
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
