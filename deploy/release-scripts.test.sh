#!/bin/sh
# Tests deploy/tag-images.sh, and the check in deploy/verify-release-image.sh that an image was
# built from the named commit, with stand-ins for the registry, GitHub, and cosign.
#
# Usage: deploy/release-scripts.test.sh
set -eu

deploy="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin" "$work/tags"
failed=0

expect() {
  expected="$1"
  description="$2"
  shift 2
  if "$@" > "$work/output" 2>&1; then actual=accept; else actual=reject; fi
  if [ "$actual" != "$expected" ]; then
    echo "expected to ${expected}: ${description}" >&2
    cat "$work/output" >&2
    failed=1
  fi
}

# Each file in $WORK/tags holds the digest that tag names.
cat > "$work/bin/docker" <<'SCRIPT'
#!/bin/sh
case "$3" in
  create)
    echo "$6" >> "$WORK/written"
    echo "${7##*@}" > "$WORK/tags/${6##*:}"
    # Another run writes the same tag right after this one.
    if [ -f "$WORK/other-run" ]; then echo sha256:other > "$WORK/tags/${6##*:}"; fi
    ;;
  inspect)
    case "$4" in
      # What image-platforms.sh reads: a single linux/amd64 image.
      --raw) echo '{"config":{"digest":"sha256:config"}}' ;;
      *)
        if [ -f "$WORK/registry-down" ]; then
          printf 'ERROR: %s: not found\nERROR: connection refused\n' "$4" >&2
          exit 1
        fi
        if [ ! -f "$WORK/tags/${4##*:}" ]; then echo "ERROR: $4: not found" >&2; exit 1; fi
        cat "$WORK/tags/${4##*:}"
        ;;
    esac
    ;;
esac
SCRIPT
cat > "$work/bin/gh" <<'SCRIPT'
#!/bin/sh
printf '[{"verificationResult":{"signature":{"certificate":{"sourceRepositoryDigest":"%s"}}}}]\n' "$SIGNED"
SCRIPT
printf '#!/bin/sh\n' > "$work/bin/cosign"
chmod +x "$work/bin/"*
export WORK="$work" PATH="$work/bin:$PATH"

written() {
  if [ -f "$work/written" ]; then wc -l < "$work/written" | tr -d ' '; else echo 0; fi
}
expect_written() {
  if [ "$(written)" != "$1" ]; then
    echo "expected $1 tags to be written after: $2, but $(written) were" >&2
    failed=1
  fi
}
tag_both() {
  "$deploy/tag-images.sh" registry.test/a@sha256:one first registry.test/b@sha256:two second
}
expect accept "tags that do not exist" tag_both
expect_written 2 "tags that do not exist"
expect accept "tags that already name these images" tag_both
rm "$work/written"
echo sha256:other > "$work/tags/second"
expect reject "a tag that names another image" tag_both
expect_written 0 "a tag that names another image"
rm "$work/tags/"*
touch "$work/registry-down"
expect reject "a registry that cannot be read" tag_both
expect_written 0 "a registry that cannot be read"
rm "$work/registry-down"
touch "$work/other-run"
expect reject "a tag another run moved" tag_both

# The verifier clones the repository from GitHub; read this one instead.
git="git -c user.name=synthetic -c user.email=synthetic@example.invalid -c commit.gpgsign=false -c tag.gpgsign=false"
git init --quiet --initial-branch=main "$work/repository"
cd "$work/repository"
$git commit --quiet --allow-empty --message first
first="$(git rev-parse HEAD)"
$git commit --quiet --allow-empty --message second
second="$(git rev-parse HEAD)"
$git tag --annotate v1.0.0 --message v1.0.0
git switch --quiet --orphan elsewhere
$git commit --quiet --allow-empty --message elsewhere
elsewhere="$(git rev-parse HEAD)"
git switch --quiet main
export GIT_CONFIG_COUNT=1 GIT_CONFIG_VALUE_0=https://github.com/test/test.git \
  GIT_CONFIG_KEY_0="url.file://$work/repository.insteadOf" RELEASE_REPOSITORY=test/test
verify() {
  SIGNED="$1" "$deploy/verify-release-image.sh" "registry.test/a@sha256:one" "$2"
}
expect accept "the signed commit" verify "$second" "$second"
expect accept "the tag of the signed commit" verify "$second" v1.0.0
expect reject "another commit" verify "$second" "$first"
expect reject "a tag of another commit" verify "$first" v1.0.0
expect reject "an expression that names the signed commit" verify "$first" v1.0.0~1
expect reject "a tag that does not exist" verify "$second" v2.0.0
expect reject "a commit that is not on main" verify "$elsewhere" "$elsewhere"

if [ "$failed" -ne 0 ]; then
  exit 1
fi
echo "release scripts: all cases pass"
