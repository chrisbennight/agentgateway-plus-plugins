# Builds the ledger prototype and its measurement tool for the measurement setup in this
# directory. Build from the repository root (compose.yaml does this).

# The same Rust release as rust-toolchain.toml, pinned as in the Cedar policy service's Dockerfile.
FROM docker.io/library/rust:1.99.0-slim-bookworm@sha256:2c3a22f0a5533ea2dd5a16627bc841228151faa2d4de2644ac9987e4a2f1f2fa AS build
WORKDIR /src
COPY . .
# The caches keep downloaded crates and build output between builds; the binaries are copied out
# of the cached target directory because cache contents are not part of the image.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p ledger-prototype --bins \
    && cp target/release/ledger-prototype target/release/ledger-bench /usr/local/bin/

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
COPY --from=build /usr/local/bin/ledger-prototype /usr/local/bin/ledger-bench /usr/local/bin/
USER 65534:65534
