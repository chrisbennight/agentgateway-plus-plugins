#!/bin/sh
# Tests deploy/is-commit-id.sh. The release workflow is the only other caller of the check, and it
# runs only for a pushed tag, so CI runs this test to catch a wrong check before a release does.
#
# Usage: deploy/is-commit-id.test.sh
set -eu

check="$(dirname "$0")/is-commit-id.sh"
failed=0

expect() {
  expected="$1"
  value="$2"
  if "$check" "$value"; then actual=accept; else actual=reject; fi
  if [ "$actual" != "$expected" ]; then
    echo "expected to ${expected} '${value}', but it would ${actual} it" >&2
    failed=1
  fi
}

# A SHA-256 commit of this repository, and a SHA-1 commit of another.
expect accept 2d50d935a8675a3c663a9f1ac7b5f1df0095ee606503d04776bc4a4c6010aa30
expect accept 3d3c42e5aac5ba805825da76410c181273ba90b1
# What jq prints for a missing field, nothing at all, IDs a character short or long, uppercase,
# and an ID with a second line after it.
expect reject null
expect reject ''
expect reject 2d50d935a8675a3c663a9f1ac7b5f1df0095ee606503d04776bc4a4c6010aa3
expect reject 2d50d935a8675a3c663a9f1ac7b5f1df0095ee606503d04776bc4a4c6010aa300
expect reject 3d3c42e5aac5ba805825da76410c181273ba90b
expect reject 2D50D935A8675A3C663A9F1AC7B5F1DF0095EE606503D04776BC4A4C6010AA30
expect reject "$(printf '3d3c42e5aac5ba805825da76410c181273ba90b1\nextra')"

if [ "$failed" -ne 0 ]; then
  exit 1
fi
echo "is-commit-id.sh: all cases pass"
