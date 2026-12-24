# Container image for the companion service. Build from the repository root:
#   docker build -f crates/companion/Dockerfile -t companion .

ARG BINARY_SOURCE=binary

# The builder uses Debian 13 (trixie) so the binary links against the same C library as the
# runtime image. rust-toolchain.toml is not copied: the image already provides the pinned Rust
# version, and the file would make rustup download development-only components.
FROM docker.io/library/rust:1.99.0-slim-trixie@sha256:2752b332db73fdbb7dc576f06c82ed1f312005784ef913d7e04a28f5f55dc581 AS build
WORKDIR /src
# cargo-auditable records the crates compiled into a binary inside the binary itself, so the
# image's SBOM and the release's vulnerability scan list them; without it they see only the
# Debian packages of the runtime image. Installed before the sources are copied, so the layer
# is reused until this version changes.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    cargo install cargo-auditable --version 0.7.8 --locked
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
    && cargo auditable build --release --locked -p companion \
    && cp target/release/companion /companion

# Local builds compile here. Release builds supply the binaries built on native runners
# as a named build context, with a directory for each architecture.
FROM scratch AS binary
ARG TARGETARCH
COPY --from=build /companion /${TARGETARCH}/companion

FROM ${BINARY_SOURCE} AS executables

# Minimal runtime: C runtime libraries only, no shell, running as an unprivileged user.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
ARG TARGETARCH
COPY --chmod=755 --from=executables /${TARGETARCH}/companion /usr/local/bin/companion
USER nonroot:nonroot
# Give settings as environment variables, in a file mounted at /etc/companion/companion.toml (read
# when it is there), or both; COMPANION_CONFIG names a file elsewhere. Set the listen addresses to
# 0.0.0.0 to be reachable from outside the container, and keep the container itself on a private
# network. The database password, if any, goes in COMPANION_DATABASE_PASSWORD.
# ext_authz checks (gRPC), cost reports (OTLP over gRPC), HTTP (health, readiness, metrics), and
# the admin interface, when the settings turn it on.
EXPOSE 9000 4317 9100 9200
# Healthy once migrations are applied and Postgres answers.
HEALTHCHECK --interval=5s --timeout=3s --start-period=60s CMD ["/usr/local/bin/companion", "--ready"]
ENTRYPOINT ["/usr/local/bin/companion"]
