#!/bin/sh
# Refuses the Trivy scanner image pinned in deploy/trivy.image unless Trivy's own release
# workflow signed it for that exact version. The release and weekly scan workflows run this
# before deploy/scan-image.sh runs the scanner.
#
# The signature covers the digest, which is what Docker runs, so the copy on Docker Hub is checked
# against the signature Trivy's release workflow made for that digest.
#
# Needs cosign 3 or later. Usage: deploy/verify-trivy-image.sh
set -eu

root="$(cd "$(dirname "$0")/.." && pwd)"
image="$(tr -d '[:space:]' < "$root/deploy/trivy.image")"
case "$image" in
  *@sha256:*) ;;
  *) echo "deploy/trivy.image must pin a digest, such as ...:0.77.0@sha256:..." >&2; exit 1 ;;
esac
version="${image%@*}"
version="${version##*:}"
case "$version" in
  [0-9]*.[0-9]*.[0-9]*) ;;
  *) echo "deploy/trivy.image must name a release tag, such as :0.77.0" >&2; exit 1 ;;
esac

cosign verify "$image" \
  --certificate-identity "https://github.com/aquasecurity/trivy/.github/workflows/reusable-release.yaml@refs/tags/v${version}" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com > /dev/null
echo "verified ${image}"
