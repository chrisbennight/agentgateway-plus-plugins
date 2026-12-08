// Only users with the "researcher" role may run inference on the self-hosted KServe model.
@id("kserve-researchers")
permit (
  principal,
  action in [Action::"infer", Action::"list"],
  resource == Model::"llama-kserve"
)
when { principal.roles.contains("researcher") };

// The KServe model may be listed but never served from the old server.
@id("kserve-no-legacy-server")
forbid (principal, action, resource == Model::"llama-kserve")
when { resource has server && resource.server == "kserve-legacy" };
