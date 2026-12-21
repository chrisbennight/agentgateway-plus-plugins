#!/bin/sh
# Read a digest-pinned index and print one architecture and digest per line.
# Only rescans and verification of earlier releases accept a single manifest.
set -eu
image="${1:?usage: image-platforms.sh IMAGE@DIGEST [allow-single]}"
case "$image" in
  *@sha256:*) ;;
  *) exit 1 ;;
esac
manifest="$(docker buildx imagetools inspect --raw "$image")"
printf '%s\n' "$manifest" | jq -er --arg mode "${2:-}" --arg digest "${image##*@}" '
  if .manifests then
    .manifests | sort_by(.platform.architecture)
    | if map(.platform.os + "/" + .platform.architecture) == ["linux/amd64","linux/arm64"]
         and all(.[]; .digest | test("^sha256:[0-9a-f]{64}$"))
         and (.[0].digest != .[1].digest)
      then .[] | [.platform.architecture, .digest] | @tsv
      else error("expected exactly one Linux manifest for each of amd64 and arm64") end
  elif $mode == "allow-single" and .config.digest then ["amd64",$digest] | @tsv
  else error("expected a multi-platform image index") end'
