#!/bin/sh
# Compile on the target architecture. The release builder can then assemble the
# runtime images for both architectures without running any emulated programs.
set -eu

arch="${1:?usage: build-binaries.sh amd64|arm64}"
case "$arch" in
  amd64|arm64) ;;
  *) exit 2 ;;
esac
for service in companion cedar-pdp; do
  file="crates/$service/Dockerfile"
  docker buildx build --platform "linux/$arch" --file "$file" --target binary \
    --output type=local,dest=binaries .
  # Exercise the same packaging path used with the downloaded release artifacts.
  image="$service:ci"
  docker buildx build --platform "linux/$arch" --file "$file" --load --tag "$image" \
    --build-arg BINARY_SOURCE=prebuilt --build-context prebuilt=./binaries .
  test "$(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$image")" = "linux/$arch"
  docker run --rm --network none "$image" --version
done
