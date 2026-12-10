# Releasing

Each release publishes two container images to GitHub Container Registry (GHCR):

| Service | Image |
| --- | --- |
| Companion service ([`crates/companion`](crates/companion)) | `ghcr.io/chrisbennight/agentgateway-plus-plugins/companion` |
| Cedar policy service ([`crates/cedar-pdp`](crates/cedar-pdp)) | `ghcr.io/chrisbennight/agentgateway-plus-plugins/cedar-pdp` |

Each image is tagged with the release version, such as `0.2.0`, and with the release version and
the agentgateway version it was tested against, such as `0.2.0-agentgateway-v1.8.1`. Images are
built for `linux/amd64`. agentgateway itself is not rebuilt: the stack runs agentgateway's own
signed release image, pinned in [`deploy/agentgateway.image`](deploy/agentgateway.image).

The release workflow is [`.github/workflows/release.yml`](.github/workflows/release.yml). Pushing
a tag that starts with `v` starts it.

## Make a release

1. **Start from a green main.** Every check of the CI workflow must pass on the commit you will
   release. Only commits on `main` can be released.
2. **Set the version.** In a pull request, change `version` under `[workspace.package]` in
   [`Cargo.toml`](Cargo.toml) to the new version, such as `0.2.0` (or `0.2.0-rc.1` for a
   pre-release), run `cargo check --workspace` so `Cargo.lock` records it, and merge. The release
   refuses a tag that does not match this version.
3. **Tag the merged commit and push the tag:**

   ```sh
   git fetch origin
   git tag --annotate v0.2.0 --message "Release v0.2.0" origin/main
   git push origin v0.2.0
   ```

4. **Watch the workflow** under Actions, "Release". When it succeeds, the GitHub release exists
   with the image digests and the agentgateway image in its notes.
5. **First release only:** GHCR makes new packages private. In each package's settings
   (your profile, Packages), change its visibility to public, so anyone can pull it.

A tag with a hyphen, such as `v0.2.0-rc.1`, makes a GitHub pre-release. The weekly scan only
looks at full releases.

## What the release workflow checks, in order

Nothing becomes the release until every check has passed:

1. **The tag.** It must be a version (`v0.2.0` or `v0.2.0-rc.1`), match `Cargo.toml`, and point
   to a commit on `main`.
2. **agentgateway's signature.** The image in `deploy/agentgateway.image` must carry a cosign
   signature from agentgateway's own release workflow for that exact version (identity
   `https://github.com/agentgateway/agentgateway/.github/workflows/release.yml@refs/tags/<version>`,
   issuer `https://token.actions.githubusercontent.com`).
3. **Build once.** Both images are built and pushed to GHCR by digest only, without a tag, so
   nobody can find them by version yet. Every later step uses these exact digests.
4. **Vulnerability scan** ([`deploy/scan-image.sh`](deploy/scan-image.sh)). It writes each image's
   SBOM (a list of everything inside the image, in CycloneDX format) and scans it with Trivy. Any
   critical finding, or any high finding that has a fix, fails the release unless
   [`.github/vulnerability-exceptions.trivyignore`](.github/vulnerability-exceptions.trivyignore)
   accepts it. The images are built with cargo-auditable, which records the Rust crates in each
   binary, so the SBOM and the scan cover the crates as well as the Debian packages.
5. **End-to-end tests** against the exact images: the companion image's container test, then the
   whole end-to-end suite (see [CONTRIBUTING.md](CONTRIBUTING.md#end-to-end-tests)) with
   [`deploy/compose/published-images.yaml`](deploy/compose/published-images.yaml) read after
   `compose.yaml`, so the stack pulls the images being released instead of building its own.
   The workflow first checks that the stack resolves to those digests and to the verified
   agentgateway image.
6. **Sign and attest.** Only after steps 4 and 5 pass: each image is signed with keyless cosign,
   and gets a signed SLSA build provenance attestation and a signed SBOM attestation (GitHub
   artifact attestations, also stored next to the image in GHCR). The workflow then runs the
   verification commands below and stops if any fails.
7. **Tag.** The images get their version tags; the workflow checks that each tag points to the
   tested digest.
8. **GitHub release**, with notes listing the image digests, the agentgateway image and its
   digest, and the fact that agentgateway publishes no SBOM
   ([agentgateway issue 4287](https://github.com/agentgateway/agentgateway/issues/4287)).

## When a release fails

Do not move or reuse a tag. Fix the problem on `main` and release a new version (or a new
pre-release, such as `v0.2.0-rc.2`). A failed run can leave untagged images in GHCR; they are
neither signed nor tagged, and can be deleted from the package's settings.

If only the last job, "Create the GitHub release", failed, re-run that job: everything before it
has already succeeded.

### A vulnerability blocks the release

Prefer a fix: update the base image digest in the Dockerfiles (Renovate proposes these), or update
the crate. If the finding cannot affect the service and no fix can ship yet, add an exception in a
reviewed pull request. Each exception is one line with the finding's ID and an expiry date, directly
below a comment giving the reason:

```text
# Reason: the service never sends DTLS; waiting for the base image to include the fix.
CVE-2026-12345 exp:2027-01-31
```

Keep the expiry close (weeks, not months). After it, the finding blocks releases again. The scan
refuses an entry without a reason or an expiry date.

To run the scan on your machine, build or pull the image, then:

```sh
docker build --file crates/companion/Dockerfile --tag companion:scan .
deploy/scan-image.sh companion:scan target/scan/companion
```

It exits 0 when nothing blocks the image and 1 when something does, and writes the SBOM, the
findings, and a table of the blocking ones to the directory given.

## Weekly scan

[`.github/workflows/rescan.yml`](.github/workflows/rescan.yml) scans the images of the latest full
release every Monday with the same rules and the current exceptions on `main`. When something
blocks, it opens an issue titled "Vulnerabilities found in the images of the latest release", or,
if that issue is open, updates its description and comments when the findings change. Fix the
findings with a new release, or add an exception, and close the issue. Run it at any time from
Actions, "Weekly scan of the latest release", "Run workflow".

## Verify a release

These commands need [cosign](https://docs.sigstore.dev/cosign/system_config/installation/) 3 or
later, the [GitHub CLI](https://cli.github.com/), Docker, and jq. Set the version and the image,
and look up the digest the version tag points to (or copy it from the release notes):

```sh
version=0.2.0
image=ghcr.io/chrisbennight/agentgateway-plus-plugins/companion   # or .../cedar-pdp
digest="$(docker buildx imagetools inspect "${image}:${version}" --format '{{json .Manifest}}' | jq --raw-output .digest)"
```

**Signature.** The image was signed by this repository's release workflow for this tag:

```sh
cosign verify "${image}@${digest}" \
  --certificate-identity "https://github.com/chrisbennight/agentgateway-plus-plugins/.github/workflows/release.yml@refs/tags/v${version}" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

**Provenance.** The image was built by that workflow from that tag:

```sh
gh attestation verify "oci://${image}@${digest}" \
  --repo chrisbennight/agentgateway-plus-plugins \
  --signer-workflow chrisbennight/agentgateway-plus-plugins/.github/workflows/release.yml \
  --source-ref "refs/tags/v${version}" \
  --predicate-type https://slsa.dev/provenance/v1
```

**SBOM.** The SBOM was attested by the same workflow; this also saves it to `sbom.cdx.json`:

```sh
gh attestation verify "oci://${image}@${digest}" \
  --repo chrisbennight/agentgateway-plus-plugins \
  --signer-workflow chrisbennight/agentgateway-plus-plugins/.github/workflows/release.yml \
  --source-ref "refs/tags/v${version}" \
  --predicate-type https://cyclonedx.org/bom \
  --format json --jq '.[0].verificationResult.statement.predicate' > sbom.cdx.json
```

Each command exits 0 only when the check passes. Always pull and run the image by the verified
digest (`${image}@${digest}`), not by tag.

**agentgateway.** The release notes name the agentgateway image, with its digest, that the
release was tested with. Verify it the same way the release did, with `<version>` its tag, such as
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
the release workflow tests the images it publishes.

## Keeping the release tools current

- The Trivy scanner image is pinned by digest in [`deploy/trivy.image`](deploy/trivy.image), which
  Renovate updates like the other images under `deploy/`.
- The GitHub Actions are pinned by commit, and Renovate proposes their updates.
- The cargo-auditable version is written in each service's Dockerfile; update both together.
