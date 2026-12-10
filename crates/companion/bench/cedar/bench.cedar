// The load measurement's one policy: every signed-in user may chat with the models in the
// measurement's server group. Cedar evaluates it on every gateway and server check.
@id("bench-chat")
permit (principal, action == Action::"chat", resource)
when { resource.group == "bench" };
