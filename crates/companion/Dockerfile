# Container image for the companion service. Build from the repository root:
#   docker build -f crates/companion/Dockerfile -t companion .

# The builder uses Debian bookworm so the binary links against the same C library as the runtime
# image. rust-toolchain.toml is not copied: the image already provides the pinned Rust version, and
# the file would make rustup download development-only components.
FROM docker.io/library/rust:1.99.0-slim-bookworm@sha256:2c3a22f0a5533ea2dd5a16627bc841228151faa2d4de2644ac9987e4a2f1f2fa AS build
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

# Minimal runtime: C runtime libraries only, no shell, running as an unprivileged user.
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
COPY --from=build /companion /usr/local/bin/companion
USER nonroot:nonroot
# Mount the settings file here, or point COMPANION_CONFIG elsewhere. The file must set the listen
# addresses to 0.0.0.0 to be reachable from outside the container; keep the container itself on a
# private network. The database password, if any, goes in COMPANION_DATABASE_PASSWORD.
ENV COMPANION_CONFIG=/etc/companion/companion.toml
# ext_authz checks (gRPC), cost reports (OTLP over gRPC), HTTP (health, readiness, metrics), and
# the admin interface, when the settings turn it on.
EXPOSE 9000 4317 9100 9200
# Healthy once migrations are applied and Postgres answers.
HEALTHCHECK --interval=5s --timeout=3s --start-period=60s CMD ["/usr/local/bin/companion", "--ready"]
ENTRYPOINT ["/usr/local/bin/companion"]
