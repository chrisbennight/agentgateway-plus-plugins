#!/bin/sh
# Exits 0 when the one argument is a full git commit ID: 40 lowercase hex characters in a
# repository using SHA-1, or 64 in one using SHA-256, as this repository does. Exits 1 otherwise.
# deploy/verify-release-image.sh uses it on the commit read from an image's provenance;
# deploy/is-commit-id.test.sh tests it.
#
# Usage: deploy/is-commit-id.sh VALUE
set -eu

if [ "$#" -ne 1 ]; then
  echo "usage: $0 VALUE" >&2
  exit 2
fi
# The whole value is checked, not line by line: anything but lowercase hex, a newline included,
# refuses it.
case "$1" in
  '' | *[!0-9a-f]*) exit 1 ;;
esac
[ "${#1}" -eq 40 ] || [ "${#1}" -eq 64 ]
