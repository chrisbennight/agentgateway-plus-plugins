#!/bin/sh
# Refuses an agentgateway pin whose release is a pre-release or less than seven days old.
#
# Reads the release tag from deploy/agentgateway.image and its publication date from the
# agentgateway release on GitHub, which GitHub records when the release is published. Renovate
# cannot apply its own seven-day wait to agentgateway, because the image registry (GHCR) gives it
# no release dates, so this check is what holds an upgrade until the release is a week old.
#
# Needs curl and jq. With GH_TOKEN set and the GitHub CLI installed it asks GitHub through the
# CLI, which avoids the lower rate limit for anonymous requests; otherwise it uses curl without
# signing in.
#
# Usage: deploy/check-agentgateway-release.sh [minimum age in days, default 7]
set -eu

minimum_days="${1:-7}"
case "$minimum_days" in
  '' | *[!0-9]*) echo "the minimum age must be a whole number of days" >&2; exit 2 ;;
esac

root="$(cd "$(dirname "$0")/.." && pwd)"
image="$(tr -d '[:space:]' < "$root/deploy/agentgateway.image")"
version="${image%@*}"
version="${version##*:}"
case "$version" in
  v[0-9]*) ;;
  *) echo "deploy/agentgateway.image must name a release tag, such as :v1.8.1" >&2; exit 1 ;;
esac

path="repos/agentgateway/agentgateway/releases/tags/${version}"
if [ -n "${GH_TOKEN:-}" ] && command -v gh > /dev/null 2>&1; then
  release="$(gh api "$path")"
else
  release="$(curl --fail --silent --show-error --location \
    --header 'Accept: application/vnd.github+json' "https://api.github.com/${path}")"
fi

# Prints the age in whole days, or a reason the release cannot be used.
verdict="$(printf '%s' "$release" | jq --raw-output --argjson minimum "$minimum_days" '
  if .draft then "a draft"
  elif .prerelease then "a pre-release"
  elif (.published_at | type) != "string" then "not published"
  else ((now - (.published_at | fromdateiso8601)) / 86400 | floor) as $days
    | if $days < $minimum then "only \($days) days old (published \(.published_at))"
      else "ok \($days) \(.published_at)" end
  end')"

case "$verdict" in
  "ok "*)
    set -- $verdict
    echo "agentgateway ${version} was published on $3, $2 days ago (at least ${minimum_days} required)"
    ;;
  *)
    echo "agentgateway ${version} is ${verdict}: wait until its release is at least ${minimum_days} days old (see docs/upgrading-agentgateway.md)" >&2
    exit 1
    ;;
esac
