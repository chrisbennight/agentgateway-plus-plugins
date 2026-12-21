#!/bin/sh
# Verifies one published image of a release. It passes only when all of these hold:
#
#   1. The image has a signed SLSA build provenance attestation from this repository's release
#      workflow, run for the given tag. The commit the image was built from is read from it.
#   2. That commit is on main. A tag can point to any commit, and the release workflow runs as it
#      is written in the tagged commit, so this check does not trust the workflow's own check.
#   3. The image carries a keyless cosign signature from the same workflow, tag, and commit.
#   4. The image has a signed SBOM attestation from the same workflow, tag, and commit.
#
# Usage: deploy/verify-release-image.sh IMAGE@sha256:DIGEST TAG
#   for example ghcr.io/chrisbennight/agentgateway-plus-plugins/companion@sha256:... v0.2.0
#
# Needs cosign 3 or later, the GitHub CLI (signed in, or GH_TOKEN set), git, Docker Buildx, and jq. Exits 0 only
# when every check passes. RELEASE_REPOSITORY overrides the repository, owner/name.
set -eu

if [ "$#" -ne 2 ]; then
  echo "usage: $0 IMAGE@sha256:DIGEST TAG" >&2
  exit 2
fi
image="$1"
tag="$2"
case "$image" in
  *@sha256:*) ;;
  *) echo "give the image by digest, such as ...companion@sha256:..." >&2; exit 2 ;;
esac
case "$tag" in
  v[0-9]*) ;;
  *) echo "give the release tag, such as v0.2.0" >&2; exit 2 ;;
esac

repository="${RELEASE_REPOSITORY:-chrisbennight/agentgateway-plus-plugins}"
workflow="${repository}/.github/workflows/release.yml"
issuer=https://token.actions.githubusercontent.com

# 1. Provenance, and the commit the image was built from. Every attestation found must name the
#    same commit.
commit="$(gh attestation verify "oci://${image}" \
  --repo "$repository" \
  --signer-workflow "$workflow" \
  --source-ref "refs/tags/${tag}" \
  --predicate-type https://slsa.dev/provenance/v1 \
  --format json \
  | jq --raw-output '
      [.[].verificationResult.signature.certificate.sourceRepositoryDigest] | unique
      | if length == 1 then .[0] else error("the attestations name different commits") end')"
# deploy/is-commit-id.sh accepts SHA-1 and SHA-256 commit IDs; this repository uses SHA-256.
if ! "$(dirname "$0")/is-commit-id.sh" "$commit"; then
  echo "the provenance of ${image} names no valid source commit (found: ${commit:-nothing})" >&2
  exit 1
fi

# 2. The commit is on main, checked in a throwaway copy of the repository's history.
history="$(mktemp -d)"
trap 'rm -rf "$history"' EXIT
git clone --quiet --bare --filter=blob:none "https://github.com/${repository}.git" "$history"
if ! git -C "$history" merge-base --is-ancestor "$commit" refs/heads/main; then
  echo "${image} was built from ${commit}, which is not on main" >&2
  exit 1
fi

# 3. The signature, from the same workflow, tag, and commit.
cosign verify "$image" \
  --certificate-identity "https://github.com/${workflow}@refs/tags/${tag}" \
  --certificate-oidc-issuer "$issuer" \
  --certificate-github-workflow-sha "$commit" > /dev/null

# 4. Verify a separate SBOM for each platform covered by the signed index.
"$(dirname "$0")/image-platforms.sh" "$image" allow-single > "$history/platforms"
while read -r arch digest; do
  echo "Verifying linux/$arch SBOM"
  gh attestation verify "oci://${image%@*}@$digest" \
    --repo "$repository" \
    --signer-workflow "$workflow" \
    --source-ref "refs/tags/${tag}" \
    --source-digest "$commit" \
    --predicate-type https://cyclonedx.org/bom </dev/null > /dev/null
done < "$history/platforms"

echo "verified ${image}: signed, with provenance and platform SBOMs, built from ${commit} on main"
