// Every API key may use the approved models and the tools it was given, so nobody has to write a
// rule to begin. What a key may reach at all is set on the key: models, tools, or both. The
// companion service enforces that, and serves only models an admin has approved.
//
// To narrow this, add a `forbid` rule in a file of its own beside this one, then run
// `docker compose kill --signal SIGHUP cedar-pdp`.
@id("keys-use-what-they-were-given")
permit (
  principal,
  action,
  resource
)
when { principal has kind && principal.kind == "key" };
