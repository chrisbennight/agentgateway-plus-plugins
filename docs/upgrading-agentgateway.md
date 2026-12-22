# Upgrading agentgateway

agentgateway releases often and has made breaking changes in minor releases (see
[the design](design.md#agentgateway-behaviours-the-design-must-account-for)). This project runs
it unmodified, so every upgrade is a deliberate pull request that passes the steps below. Nothing
upgrades it automatically.

## How the version is pinned

- [`deploy/agentgateway.image`](../deploy/agentgateway.image) is the one place the image is
  written down, as an exact release tag and image digest, for example
  `ghcr.io/agentgateway/agentgateway:v1.8.1@sha256:...`. The tag records the version; the digest is
  what Docker runs, so a tag moved on the registry changes nothing here.
- [`compose.yaml`](../compose.yaml) repeats the same reference, because Compose cannot read it from
  a file. The test `compose::compose_runs_the_pinned_agentgateway_image` fails if the two differ.
- The behaviour tests, the ledger benchmark, and the CI signature check all read
  `deploy/agentgateway.image`.
- The companion keeps the release's built-in price list, which a new deployment can import as
  price proposals (see [Price proposals](../crates/companion/README.md#price-proposals)), in
  [`crates/companion/catalog/agentgateway-model-catalog.json.gz`](../crates/companion/catalog/agentgateway-model-catalog.json.gz)
  (compressed with gzip), with the published file's SHA-256 checksum and release tag in
  [`deploy/agentgateway-model-catalog.sha256`](../deploy/agentgateway-model-catalog.sha256). A unit
  test fails if the file does not match the checksum or the tag differs from the pinned image's.

## How upgrades arrive

To enable automatic upgrade proposals, a maintainer must configure
[self-hosted Renovate](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/3)
to run against `chrisbennight/agentgateway-plus-plugins`. After the first run, check that
Renovate created the **Dependency Dashboard** issue in this repository. Until then, follow
the procedure below and update both files by hand in step 4.

[`renovate.json`](../renovate.json) tells Renovate to propose a new release in one pull request
on the branch `renovate/agentgateway` that changes both files. Renovate never merges it.

Renovate cannot apply its seven-day wait to this image itself: the image registry (GHCR) gives
Renovate no release dates, so without help it would either hold the upgrade forever or propose it
at once. The configuration lets it propose at once, and the CI job "The pinned agentgateway release
is at least seven days old" (
[`deploy/check-agentgateway-release.sh`](../deploy/check-agentgateway-release.sh)) fails until the
GitHub release is seven days old, and for any pre-release. The job reads the date when it runs, so
re-run it on the pull request once the week has passed.

## Upgrade procedure

Run each command from the repository root. `NEW` is the release tag being considered, such as
`v1.9.0`.

1. **Check the release is old enough.** On the upgrade pull request's branch (when upgrading by
   hand, after step 4), which pins `NEW`:

   ```sh
   deploy/check-agentgateway-release.sh
   ```

   It exits 0 only if the pinned release is a published, non-pre-release GitHub release at least
   seven days old. Wait for a later release, or for the week to pass, if it fails.

2. **Read the release notes** of every release between the current pin and `NEW`:

   ```sh
   curl -fsSL "https://api.github.com/repos/agentgateway/agentgateway/releases/tags/$NEW" | jq -r .body
   ```

   Look for:
   - "Breaking changes" and "Other behavior changes": compare each with the behaviours the design
     relies on ([design](design.md#agentgateway-behaviours-the-design-must-account-for) and
     [what the behaviour tests cover](../crates/behaviour-tests/README.md#what-is-tested)).
   - Settings that restore the old behaviour (for example, 1.8.0 added
     `AGENTGATEWAY_BEDROCK_RUNTIME_CONVERSE=true` and documented the old
     `config.standardAttributes.user` expression). Where the project depends on the old
     behaviour, set the setting explicitly in the same pull request rather than relying on the
     default.
   - Changed defaults of settings the example configuration leaves out.
   - The "Security" section, and anything on the [watch list](#watch-list).
   - That the image is still published at `ghcr.io/agentgateway/agentgateway` (the release notes
     now name `cr.agentgateway.dev` first): `docker buildx imagetools inspect
     "ghcr.io/agentgateway/agentgateway:$NEW"`.

3. **Verify the signature** of the new image. agentgateway's release workflow signs each image
   with cosign, keyed to the release tag:

   ```sh
   # The new reference, tag and digest. On a Renovate pull request it is already in the pin:
   # image="$(cat deploy/agentgateway.image)". By hand, before changing the pin in step 4:
   image="ghcr.io/agentgateway/agentgateway:$NEW@$(docker buildx imagetools inspect \
     "ghcr.io/agentgateway/agentgateway:$NEW" --format '{{json .Manifest.Digest}}' | tr -d '"')"
   version="${image%@*}"; version="${version##*:}"
   cosign verify "$image" \
     --certificate-identity "https://github.com/agentgateway/agentgateway/.github/workflows/release.yml@refs/tags/${version}" \
     --certificate-oidc-issuer https://token.actions.githubusercontent.com > /dev/null
   ```

   Without cosign installed, run the same check from the cosign image, pinned by digest, by
   replacing `cosign` above with:

   ```sh
   docker run --rm ghcr.io/sigstore/cosign/cosign:v3.1.6@sha256:7d08ec40d6f6fd9ced81a498c367ee6d4dd90d73218f58a791f78661bdbef769
   ```

   It must exit 0 and print "The code-signing certificate was verified". CI runs the same check
   before the behaviour tests and the end-to-end tests, on the image in
   `deploy/agentgateway.image`, so an upgrade pull request verifies the new image.

4. **Change the pin** (Renovate does this; by hand otherwise). Find the digest of the tag, then
   write the same reference into both files in one commit:

   ```sh
   docker buildx imagetools inspect "ghcr.io/agentgateway/agentgateway:$NEW" | sed -n 's/^Digest: *//p'
   ```

   Write `ghcr.io/agentgateway/agentgateway:$NEW@<digest>` into `deploy/agentgateway.image` and
   the services `agentgateway` and `agentgateway-mcp` in `compose.yaml`, then verify the signature
   again (step 3).

   In the same commit, replace the built-in price list with the new release's and pin its
   checksum, and set `BUILT_IN_RELEASE` in `crates/companion/src/admin/proposals.rs` to `$NEW`:

   ```sh
   list="$(mktemp -d)/model-catalog.json"
   curl -fsSL -o "$list" \
     "https://raw.githubusercontent.com/agentgateway/agentgateway/$NEW/catalog/model-catalog.json"
   printf '%s  %s\n' "$(shasum -a 256 "$list" | cut -d' ' -f1)" "$NEW" \
     > deploy/agentgateway-model-catalog.sha256
   gzip -9 -n -c "$list" > crates/companion/catalog/agentgateway-model-catalog.json.gz
   ```

5. **Run the behaviour tests**, which start the pinned image against fake servers:

   ```sh
   cargo test -p behaviour-tests --locked
   ```

   A failure here means a behaviour the design relies on has changed. Fix the configuration or
   the design before going on; never change a test to accept the new behaviour without updating
   the design.

6. **Run the end-to-end tests**, which build and start the whole Compose stack. The first command
   installs the MCP client libraries that they use:

   ```sh
   crates/behaviour-tests/mcp-demo/install.sh
   cargo test -p behaviour-tests --locked --test compose -- --include-ignored --test-threads=1 \
       --skip rotation::keycloak_key_rotation_is_picked_up_without_a_restart
   ```

   Then start the workflow `key-rotation.yml` by hand on the upgrade branch (Actions, "Weekly
   Keycloak key rotation test", Run workflow). It checks, in about half an hour, that the new
   release still picks up a signing key rotated at Keycloak without a restart.

7. **Confirm the configuration loads without warnings.** The behaviour test
   `examples::example_configuration_loads_and_refuses_unchecked_requests` (run in step 5) starts
   the image with `examples/agentgateway/config.yaml` and fails on any warning or error it logs
   while loading, so a renamed, deprecated, or ignored setting is caught. Run it on its own with:

   ```sh
   cargo test -p behaviour-tests --locked --test behaviour examples::
   ```

8. **Merge** only when every CI job passes on the pull request, including the release age, the
   signature check, the behaviour tests, and the end-to-end tests. Add a dated entry to
   [Upgrade record](#upgrade-record) and update the [watch list](#watch-list).

## What protects against a changed default

- Where a configuration leaves a setting out, it relies on agentgateway's default, and a
  behaviour test pins that default: a left-out `failureMode` refuses requests
  (`ext_authz_failure::`), and a left-out `config.adminAddr` keeps the admin interface on the
  loopback address (`defaults::admin_interface_left_unset_listens_on_loopback_only`).
- The example configuration loading with no warnings (step 7).

## Watch list

Upstream changes that would change this design. Check each on every upgrade.

| What | Where | State on 2026-12-10 | What to do when it changes |
|---|---|---|---|
| Token introspection (RFC 7662), for opaque access tokens | [agentgateway pull request 3064](https://github.com/agentgateway/agentgateway/pull/3064) | Open | Sign-in only accepts JWT access tokens today. Once released, decide whether to support opaque tokens; the companion service's token type check would need to know the new setting. |
| Budget storage keyed by the key id instead of its hash | [agentgateway pull request 4284](https://github.com/agentgateway/agentgateway/pull/4284) | Merged on 2026-12-04, after 1.8.1, so expected in the next release | The project does not use agentgateway's budgets (the companion service keeps its own ledger), so no change is expected; confirm the release notes agree. |
| One budget shared across several keys | [agentgateway pull request 4314](https://github.com/agentgateway/agentgateway/pull/4314) | Closed without merging | Its absence is one reason the companion service keeps its own ledger (see the design). If a successor lands, revisit that decision. |
| `services` and `workloads` in the configuration file, which the [check relay](../examples/agentgateway/README.md#the-check-relay) uses to send each check to a companion instance that answers | agentgateway's configuration reference (`schema/config.md`), which calls them "an advanced feature that is mostly for testing" | Documented as advanced in 1.8.1; workloads may name a host name, and a route to such a service retries failed connections on another instance and leaves out an instance whose connection failed (behaviour test `check_relay::an_instance_restarting_under_steady_traffic_refuses_no_request`) | Run that test and `compose::rolling` on the new release. If the fields change or the failover stops working, rolling restarts of the companion service refuse requests; find the release's replacement (for example a backend that lists several hosts, or retries in `extAuthz` itself) before upgrading. |
| A software bill of materials for the images, so vulnerability scanners can see their dependencies | [agentgateway issue 4287](https://github.com/agentgateway/agentgateway/issues/4287) | Open | Once images carry one, add an image scan to CI. |

## Upgrade record

### 2026-12-10: dry run on v1.8.1 (no upgrade)

No release newer than the pinned v1.8.1 (published 2026-12-01) existed, so the procedure was
followed as a dry run on the current pin, without changing it.

- Release age: `deploy/check-agentgateway-release.sh` passed (8 days old).
- Release notes for v1.8.0 and v1.8.1, compared with the design: the new default user (the JWT
  email) does not apply, because the example sets `config.standardAttributes.user` explicitly;
  Bedrock and `passthrough` on a model are not used (KServe groups use `routes: {"*":
  passthrough}`, which the behaviour tests cover); larger request bodies are now retried up to
  `frontendPolicies.http.maxBufferSize`, which the example sets to 16 MiB, so a retried request
  can hold that much memory. v1.8.1 only fixes the Helm chart and three small bugs.
- Signature: verified with cosign v3.1.6 from its image pinned by digest; exit 0.
- Behaviour tests (`cargo test -p behaviour-tests --locked`): all passed, exit 0.
- End-to-end tests: all five passed, exit 0, and left no container, network, or volume behind.
- Warnings: none while loading the example configuration; the configuration check accepts it and
  refuses it with `failureMode: allow`, naming each setting.
- Renovate, run locally against this repository's files (`--platform=local`, lookup only): finds
  the image in both `deploy/agentgateway.image` and `compose.yaml` and, with the pin moved back to
  v1.8.0 as a test, proposes v1.8.1 for both on the one branch `renovate/agentgateway`. With the
  previous configuration it found only `compose.yaml` and held the update indefinitely for want
  of a release date.
