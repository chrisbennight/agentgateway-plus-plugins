#!/bin/sh
# Gives images in the registry their tags. A tag never moves to another image.
#
# A registry sets one tag at a time, so every tag is checked before the first is written, and all
# are read back at the end, in case another run wrote one in between. After a failure half way
# through, running it again with the same arguments finishes the work.
#
# Usage: deploy/tag-images.sh IMAGE@sha256:DIGEST TAG [IMAGE@sha256:DIGEST TAG]...
#
# Needs Docker Buildx, logged in to the registry. deploy/release-scripts.test.sh tests it.
set -eu

if [ "$#" -eq 0 ] || [ $(($# % 2)) -ne 0 ]; then
  echo "usage: $0 IMAGE@sha256:DIGEST TAG [IMAGE@sha256:DIGEST TAG]..." >&2
  exit 2
fi
errors="$(mktemp)"
trap 'rm -f "$errors"' EXIT

# Runs a step for each image and tag: check, write, or confirm.
each() {
  step="$1"
  shift
  while [ "$#" -gt 0 ]; do
    "$step" "$1" "${1%@*}:$2"
    shift 2
  done
}

check() {
  if existing="$(docker buildx imagetools inspect "$2" --format '{{.Manifest.Digest}}' 2> "$errors")"; then
    if [ "$existing" != "${1##*@}" ]; then
      echo "$2 already names another image, ${existing}" >&2
      exit 1
    fi
  elif [ "$(cat "$errors")" != "ERROR: $2: not found" ]; then
    cat "$errors" >&2
    exit 1
  fi
}

# Copies the verified index unchanged.
write() {
  docker buildx imagetools create --prefer-index=false --tag "$2" "$1"
}

confirm() {
  tagged="$(docker buildx imagetools inspect "$2" --format '{{.Manifest.Digest}}')"
  if [ "$tagged" != "${1##*@}" ]; then
    echo "$2 names ${tagged}, not ${1##*@}" >&2
    exit 1
  fi
}

each check "$@"
each write "$@"
each confirm "$@"
