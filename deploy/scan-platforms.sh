#!/bin/sh
# Scan each child digest separately so the Docker host cannot silently select
# its own architecture. Return the same statuses as scan-image.sh.
set -eu
image="$1"
output="$2"
root="$(dirname "$0")"
mkdir -p "$output" || exit 2
"$root/image-platforms.sh" "$image" "${3:-}" > "$output/platforms" || exit 2
: > "$output/blocking.md"
result=0
while read -r arch digest; do
  child="${image%@*}@$digest"
  if ! docker pull --quiet --platform "linux/$arch" "$child" ||
     [ "$(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$child")" != "linux/$arch" ]; then
    result=2
    continue
  fi
  status=0
  "$root/scan-image.sh" "$child" "$output/$arch" </dev/null || status=$?
  case "$status" in
    0) ;;
    1)
      if [ "$result" -eq 0 ]; then result=1; fi
      {
        echo "#### linux/$arch"
        echo
        cat "$output/$arch/blocking.md"
      } >> "$output/blocking.md"
      ;;
    *) result=2 ;;
  esac
done < "$output/platforms"
exit "$result"
