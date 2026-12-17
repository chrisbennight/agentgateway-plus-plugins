# Container image for the agentgateway configuration check. Build from the repository root:
#   docker build -f crates/gateway-config-check/Dockerfile -t gateway-config-check .

# The builder uses Debian bookworm so the binary links against the same C library as the runtime
# image. rust-toolchain.toml is not copied: the image already provides the pinned Rust version, and
# the file would make rustup download development-only components.
FROM docker.io/library/rust:1.99.0-slim-bookworm@sha256:2c3a22f0a5533ea2dd5a16627bc841228151faa2d4de2644ac9987e4a2f1f2fa AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY examples/agentgateway/mcp-transport.cel ./examples/agentgateway/mcp-transport.cel
# The caches are shared by every Rust image in this repository; `locked` makes builds that
# run at the same time (as `docker compose build` does) take turns instead of unpacking the
# same crate at once. Cargo decides what to rebuild by file times, and the build cache may hold
# a newer build from another checkout, so the sources are touched first: this project's crates
# are always rebuilt from the copied sources, and only third-party crates come from the cache.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    find crates -type f -exec touch {} + \
    && cargo build --release --locked -p gateway-config-check \
    && cp target/release/gateway-config-check /gateway-config-check

# Minimal runtime: C runtime libraries only, no shell, running as an unprivileged user.
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
COPY --from=build /gateway-config-check /usr/local/bin/gateway-config-check
USER nonroot:nonroot
# Mount the configuration to check here, or pass another path. `--output` writes the copy
# agentgateway is to load, once the file passes (see src/main.rs).
ENTRYPOINT ["/usr/local/bin/gateway-config-check"]
CMD ["/etc/agentgateway/config.yaml"]
