# Releasing

Every merge to `main` that changes an image publishes two container images to GitHub Container
Registry (GHCR):

| Service | Image |
| --- | --- |
| Companion service ([`crates/companion`](crates/companion)) | `ghcr.io/chrisbennight/agentgateway-plus-plugins/companion` |
| Cedar policy service ([`crates/cedar-pdp`](crates/cedar-pdp)) | `ghcr.io/chrisbennight/agentgateway-plus-plugins/cedar-pdp` |

Each image is tagged `sha-<commit>`, with the full commit ID. A release adds the release version,
such as `0.2.0`, and the release version with the agentgateway version it was tested against, such
as `0.2.0-agentgateway-v1.8.1`, to the images of its commit. Images are
built for `linux/amd64` and `linux/arm64`. agentgateway itself is not rebuilt: the stack runs agentgateway's own
signed release image, pinned in [`deploy/agentgateway.image`](deploy/agentgateway.image).

The publish workflow, [`.github/workflows/publish.yml`](.github/workflows/publish.yml), builds and
checks the images. The release workflow, [`.github/workflows/release.yml`](.github/workflows/release.yml),
does not build: pushing a tag that starts with `v` starts it.

## Protect release tags

A pushed tag runs the release workflow as it is written in the tagged commit. Anyone who can push
a `v*` tag could therefore tag a commit that is not on `main`, with a workflow edited to skip the
workflow's own checks, and give a version to other images. The workflow's check
only guards against mistakes. Two things close the gap, and both are required:

- **Only release maintainers can create `v*` tags, and nobody can move or delete one.** Two
  repository rulesets enforce this (below). Before each release, confirm that all changes to
  `main` included in the release went through reviewed pull requests. Passing CI checks alone
  does not establish that review took place.
- **Verification does not trust the workflow.** [`deploy/verify-release-image.sh`](deploy/verify-release-image.sh)
  (see [Verify a release](#verify-a-release)) accepts only images the publish workflow signed on
  `main`. It reads the commit each image was built from out of its signed provenance, and fails
  unless that commit is on `main` and is the tagged one.

The two tag rulesets, both active and both targeting `refs/tags/v*`, are under Settings, Rules,
Rulesets:

| Ruleset | Rules | Who can bypass |
|---|---|---|
| "Release tags are permanent" | Restrict updates, Restrict deletions, Block force pushes | Nobody, not even admins |
| "Only the owner and the project app create release tags" | Restrict creations | The Repository admin role and the project's GitHub App (app ID 4398273) |

Check them before each release, and recreate them with the same settings if they are ever
removed: a person without bypass must be refused when pushing a `v*` tag, and nobody can move or
delete one.

## Make a release

1. **Start from a green main.** Every check of the CI workflow and the publish workflow must pass
   on the commit you will release. Only commits on `main` can be released, and only by someone the tag rulesets allow
   to create `v*` tags (see above; do not release unless both are active).
2. **Set the version.** In a pull request, change `version` under `[workspace.package]` in
   [`Cargo.toml`](Cargo.toml) to the new version, such as `0.2.0` (or `0.2.0-rc.1` for a
   pre-release), run `cargo check --workspace` so `Cargo.lock` records it, and merge. The release
   refuses a tag that does not match this version. Wait until the "Publish" run of that merge
   succeeds, and note its commit.
3. **Tag that commit and push the tag.** `main` may have moved on since, so name the commit:

   ```sh
   git fetch origin
   git tag --annotate v0.2.0 --message "Release v0.2.0" <commit>
   git push origin v0.2.0
   ```

4. **Watch the workflow** under Actions, "Release". When it succeeds, the GitHub release exists
   with the image digests and the agentgateway image in its notes, and `images.json`, which
   records the released digests, attached.
5. **Add what an operator has to do.** When the release has breaking changes, edit the release on
   GitHub and add them, with the upgrade steps, above the notes the workflow wrote.
6. **Check that anyone can pull the images.** Packages the publish workflow creates take this
   public repository's visibility, so they are public. If a package shows as private (your profile,
   Packages), change its visibility to public in its settings.
7. **Update the README quick start** after a full release. In a pull request, change the tag in
   its `git clone` line, the release link below the commands, the release named under Status, and
   the two image digests to the values in the release's `images.json`, and run the quick start once to check them.

A tag with a hyphen, such as `v0.2.0-rc.1`, makes a GitHub pre-release. The weekly scan only
looks at full releases.

## What the publish workflow checks, in order

No image gets a tag until every check has passed:

1. **agentgateway's signature.** The image in `deploy/agentgateway.image` must carry a cosign
   signature from agentgateway's own release workflow for that exact version (identity
   `https://github.com/agentgateway/agentgateway/.github/workflows/release.yml@refs/tags/<version>`,
   issuer `https://token.actions.githubusercontent.com`).
2. **Build once.** Both services are compiled and run on native x86-64 and ARM64 runners.
   Buildx assembles the binaries into two multi-platform indexes. Both indexes are pushed to GHCR by digest only, without a tag. Every later step uses these exact digests.
3. **Vulnerability scan** ([`deploy/scan-platforms.sh`](deploy/scan-platforms.sh), which runs
   [`deploy/scan-image.sh`](deploy/scan-image.sh) for each platform), after
   [`deploy/verify-trivy-image.sh`](deploy/verify-trivy-image.sh) has checked that the pinned
   Trivy image carries the signature of Trivy's own release workflow. It checks that each index names exactly one Linux image for each architecture, then writes each platform image's
   SBOM (a list of everything inside the image, in CycloneDX format) and scans it with Trivy. Any
   critical finding, or any high finding that has a fix, fails the run unless
   [`.github/vulnerability-exceptions.trivyignore`](.github/vulnerability-exceptions.trivyignore)
   accepts it. The images are built with cargo-auditable, which records the Rust crates in each
   binary, so the SBOM and the scan cover the crates as well as the Debian packages.
4. **End-to-end tests** against the exact images: the companion image's container test, then the
   whole end-to-end suite (see [CONTRIBUTING.md](CONTRIBUTING.md#end-to-end-tests)) with
   [`deploy/compose/published-images.yaml`](deploy/compose/published-images.yaml) read after
   `compose.yaml`, so the stack pulls the images being published instead of building its own.
   The workflow first checks that the stack resolves to those digests and to the verified
   agentgateway image. It repeats the authenticated request scenario with the same images
   and the local Navikt provider in place of Keycloak.
   One of the [MCP tests](crates/behaviour-tests/tests/compose/mcp.rs),
   `human_and_service_grants_reach_the_same_tool`, runs the companion service and the Cedar policy
   service from the test build, so it does not test the published images. The other container tests in
   that file do.
5. **Sign and attest.** Only after steps 3 and 4 pass: each image is signed with keyless cosign,
   and gets a signed SLSA build provenance attestation and a signed SBOM attestation per platform (GitHub
   artifact attestations, also stored next to the image in GHCR). The workflow then runs
   `deploy/verify-release-image.sh` on each image, as described below, and stops if it fails.
6. **Tag.** Each image gets its `sha-<commit>` tag; the workflow checks that it points to the tested
   digest.

If a run fails for a reason outside the code, such as a registry outage, use "Re-run failed jobs",
which keeps the digests the build job recorded. Starting the workflow by hand on `main` publishes
the newest commit in the same way; a commit whose images already have their tags keeps them. Otherwise
fix the cause on `main`; that merge publishes its own images.

## What the release workflow does, in order

1. **Checks the tag.** It must be a version (`v0.2.0` or `v0.2.0-rc.1`), match `Cargo.toml`, and point
   to a commit on `main`. (A guard against mistakes only; see
   [Protect release tags](#protect-release-tags).)
2. **Finds and verifies the images** `main` published for that commit, with
   `deploy/verify-release-image.sh`, as described below. It stops if there are none or a check fails. It then scans both images again, because
   a vulnerability can become known after they were published. This scan uses the exceptions `main`
   has at that moment.
3. **Tags** those images with the version, without rebuilding them. It refuses to move a version to
   another image, and reads every tag back afterwards.
4. **Creates the GitHub release**, with `images.json` attached (the tag, the commit, and the
   references of both images and of agentgateway's by digest), and notes listing the image digests,
   the agentgateway image and its digest, and the fact that agentgateway publishes no SBOM
   ([agentgateway issue 4287](https://github.com/agentgateway/agentgateway/issues/4287)).

## When a release fails

Do not move or reuse a tag. What to do depends on the job that failed, shown on the run's page
under Actions, "Release". Nothing in the run builds an image, so re-running it is safe.

- **"Check the tag".** Nothing changed. Fix the cause on `main` and release a new version (or a new
  pre-release, such as `v0.2.0-rc.2`).
- **"Give the published images the version", before its "Tag the images" step.** Nothing changed.
  If the commit has no published images because its "Publish" run failed for a reason outside the
  code, re-run that first. If the commit changed no image, start the publish workflow by hand
  while it is still the newest commit on `main`. Then re-run this job.
- **"Give the published images the version", in its "Tag the images" step.** Both images were
  verified, but a registry sets one tag at a time, so some of the four version tags may be missing.
  Re-run failed jobs: setting a tag again to the same digest changes nothing.
- **"Create the GitHub release".** Both images are tagged; only the GitHub release with its notes and
  `images.json` is missing. Re-run failed jobs to create it.

### A vulnerability blocks publishing or a release

Prefer a fix: update the base image digest in the Dockerfiles (Renovate proposes these), or update
the crate. If the finding cannot affect the service and no fix can ship yet, add an exception in a
reviewed pull request.

If Debian has fixed a base image finding but Renovate proposes no new digest, check whether
distroless still updates that Debian version. Its
[security policy](https://github.com/GoogleContainerTools/distroless/blob/main/SECURITY.md) names
the version it supports. Renovate only proposes new builds of the same image, such as
`cc-debian13`, never the image for the next Debian version, so moving to it is a change by hand:
the runtime image and the `rust:*-slim-*` builder image in every Dockerfile, together, so the
binaries are built against the same C library they run with. An exception cannot cover this case,
because no fix will ever arrive for the old version.

Each exception is one line with the finding's ID and an expiry date, directly below a comment
giving the reason:

```text
# Reason: the service never sends DTLS; waiting for the base image to include the fix.
CVE-2026-12345 exp:2027-01-31
```

Keep the expiry close (weeks, not months). After it, the finding blocks publishing again. The scan
refuses an entry without a reason, or without an expiry date that exists on the calendar.

To run the scan on your machine, build or pull the image, then:

```sh
docker build --file crates/companion/Dockerfile --tag companion:scan .
deploy/scan-image.sh companion:scan target/scan/companion
```

It exits 0 when nothing blocks the image, 1 when something does, and 2 when the scan could not
run, and writes the SBOM, the findings, and a table of the blocking ones to the directory given.

## Weekly scan

[`.github/workflows/rescan.yml`](.github/workflows/rescan.yml) scans the images of the latest full
release every Monday with the same rules and the current exceptions on `main`. It scans the
digests recorded in the release's `images.json`, not whatever the version tags point to now, and
checks Trivy's signature first. When something blocks, it opens an issue titled "Vulnerabilities found in the images of the latest release", or,
if that issue is open, updates its description and comments when the findings change. Fix the
findings with a new release, or add an exception, and close the issue. If the scan cannot run at
all, the job fails instead of opening an issue. Run it at any time from Actions, "Weekly scan of
the latest release", "Run workflow".

## Verify a release

[`deploy/verify-release-image.sh`](deploy/verify-release-image.sh) checks one image. Run it from a
checkout of this repository, which also holds the [`deploy/is-commit-id.sh`](deploy/is-commit-id.sh)
helper it calls. It needs [cosign](https://docs.sigstore.dev/cosign/system_config/installation/) 3
or later, the [GitHub CLI](https://cli.github.com/) (signed in), git, Docker Buildx, and jq. Take the image
references from the release's `images.json` (or its notes), which name each image by digest, and
pass the release tag:

```sh
tag=v0.2.0
gh release download "$tag" --repo chrisbennight/agentgateway-plus-plugins --pattern images.json
deploy/verify-release-image.sh "$(jq --raw-output '.images.companion' images.json)" "$tag"
deploy/verify-release-image.sh "$(jq --raw-output '.images["cedar-pdp"]' images.json)" "$tag"
```

Each run exits 0 only when every check passes:

1. **Provenance.** `gh attestation verify` with `--signer-workflow` set to this repository's
   `.github/workflows/publish.yml`, `--source-ref refs/heads/main`, and `--predicate-type
   https://slsa.dev/provenance/v1`. The commit the image was built from is read from the verified
   attestation's certificate (`sourceRepositoryDigest`).
2. **Built from `main`.** `git merge-base --is-ancestor <commit> main`, in a throwaway copy of the
   repository's history. The commit must also be the one the release tag names.
3. **Signature.** `cosign verify` with `--certificate-identity
   https://github.com/chrisbennight/agentgateway-plus-plugins/.github/workflows/publish.yml@refs/heads/main`,
   `--certificate-oidc-issuer https://token.actions.githubusercontent.com`, and
   `--certificate-github-workflow-sha <commit>`.
4. **SBOM.** For each platform digest in the signed index, `gh attestation verify` as in step 1, with `--source-digest <commit>` and
   `--predicate-type https://cyclonedx.org/bom`. To save the SBOM itself, run that command with
   `--format json --jq '.[0].verificationResult.statement.predicate' > sbom.cdx.json`.

To verify an image that has no release, pass the full commit ID from its `sha-` tag instead of a
release tag. Releases up to `v1.2.0` were signed by the release workflow: verify them with the script
as it is in their own tag.

Always pull and run an image by its verified digest, not by tag.

**agentgateway.** The release notes name the agentgateway image, with its digest, that the
release was tested with. Verify it the same way the publish workflow did, with `<version>` its tag, such as
`v1.8.1`:

```sh
cosign verify "ghcr.io/agentgateway/agentgateway@<digest>" \
  --certificate-identity "https://github.com/agentgateway/agentgateway/.github/workflows/release.yml@refs/tags/<version>" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

## Run the stack with released images

To run the Compose stack with the published images instead of building them, pin both by digest
and read [`deploy/compose/published-images.yaml`](deploy/compose/published-images.yaml) after
`compose.yaml`:

```sh
export AGW_PLUS_COMPANION_IMAGE="ghcr.io/chrisbennight/agentgateway-plus-plugins/companion@sha256:..."
export AGW_PLUS_CEDAR_PDP_IMAGE="ghcr.io/chrisbennight/agentgateway-plus-plugins/cedar-pdp@sha256:..."
docker compose --file compose.yaml --file deploy/compose/published-images.yaml up --wait
```

The end-to-end tests read the same file when `AGW_PLUS_TEST_COMPOSE_FILE` names it, which is how
the publish workflow tests the images it publishes.

## Keeping the release tools current

- The Trivy scanner image is pinned by digest in [`deploy/trivy.image`](deploy/trivy.image), which
  Renovate updates like the other images under `deploy/`.
- The GitHub Actions are pinned by commit, and Renovate proposes their updates.
- The cargo-auditable version is written in each service's Dockerfile; update both together.
