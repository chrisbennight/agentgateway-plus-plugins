# Mock OpenAI-compatible model server for the examples. NOT FOR PRODUCTION: it answers every
# request with a fixed reply. Build from the repository root:
#   docker build -f examples/mock-model-server/Dockerfile -t agw-plus-mock-model-server .

# The builder uses Debian 13 (trixie) so the binary links against the same C library as the
# runtime image. rust-toolchain.toml is not copied: the image already provides the pinned Rust
# version, and the file would make rustup download development-only components.
FROM docker.io/library/rust:1.99.0-slim-trixie@sha256:2752b332db73fdbb7dc576f06c82ed1f312005784ef913d7e04a28f5f55dc581 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
# The caches are shared by every Rust image in this repository; `locked` makes builds that
# run at the same time (as `docker compose build` does) take turns instead of unpacking the
# same crate at once. Cargo decides what to rebuild by file times, and the build cache may hold
# a newer build from another checkout, so the sources are touched first: this project's crates
# are always rebuilt from the copied sources, and only third-party crates come from the cache.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    find crates -type f -exec touch {} + \
    && cargo build --release --locked -p mock-model-server \
    && cp target/release/mock-model-server /mock-model-server

# Minimal runtime: C runtime libraries only, no shell, running as an unprivileged user.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
COPY --from=build /mock-model-server /usr/local/bin/mock-model-server
USER nonroot:nonroot
# Inside a container the server must listen on all of the container's interfaces to be reachable.
# The listed models match examples/agentgateway/config.yaml; any model name is answered.
ENV MOCK_MODEL_SERVER_LISTEN=0.0.0.0:8000 \
    MOCK_MODEL_SERVER_MODELS=general-chat,frontier-large,general-embed
EXPOSE 8000
# The image has no shell or HTTP client, so the binary checks its own /healthz.
HEALTHCHECK --interval=5s --timeout=3s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/mock-model-server", "--health-check"]
ENTRYPOINT ["/usr/local/bin/mock-model-server"]
