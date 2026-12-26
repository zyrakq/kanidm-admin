# The image ships one binary; the cargo feature set is selected through the
# CARGO_BUILD_FLAGS build arg so the same Dockerfile produces three variants:
#   ""                                                -> Cargo default features: customization + testcontainer
#   "--no-default-features --features customization"  -> customization only
#   "--no-default-features"                           -> minimal (no features)
# The no-build-arg default matches a plain `cargo build --release` and is
# what `docker compose up -d` (no build args) and its testcontainers override
# need. Published images (release.yml / pipelight.toml) pass the flags
# explicitly: the default/latest tag and its -customization alias are built
# with `--no-default-features --features customization`, so they do not ship
# the dev-only testcontainer feature (and its container-driver crates).
ARG CARGO_BUILD_FLAGS=""

###############################################################################
# Stage 1 — Frontend (Bun)
###############################################################################
FROM oven/bun:1-debian@sha256:5093ee12bc622d7a9bff71ead39a6f248e68d4161646ed6a208daa9464464709 AS frontend-builder

WORKDIR /build

# Install deps in a dedicated layer — invalidated only when lockfile changes
COPY app/ui/package.json app/ui/bun.lock ./
RUN bun install --frozen-lockfile

COPY app/ui/ ./
RUN bun run build

###############################################################################
# Stage 2 — Rust backend
###############################################################################
FROM rust:1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS rust-builder

# No system packages are required: the dependency graph (axum, tokio,
# tower-http, serde, tracing, config, dotenvy, rust-embed) is 100% pure-Rust
# with no OpenSSL/cmake/clang linkage and no git dependencies. The former
# rev-pinned bisync [patch.crates-io] git dependency is gone: the lockfile
# resolves kanidm_proto/kanidm_client to 1.12.4, whose build-time
# kanidm_build_profiles 1.12.4 pulls gix from crates.io and no longer needs
# bisync (the patch was removed from the workspace manifest). Cargo.lock is
# the single source of truth and both cargo invocations below use --locked.

# build.rs is a fast no-op in this stage: bun and ui sources are absent,
# the prebuilt dist from stage 1 is embedded by rust-embed instead.
ENV APP_SKIP_FRONTEND_BUILD=1

# CARGO_BUILD_FLAGS is re-declared inside the stage (ARGs declared before
# the first FROM are not inherited automatically) and pins the feature set
# for both cargo invocations below.
ARG CARGO_BUILD_FLAGS=""

# ── Dependency cache layer ────────────────────────────────────────────────
# Compile all dependencies using a stub binary.
# This layer is invalidated only when Cargo.lock changes, not on src edits.
# build.rs is intentionally NOT copied here yet — the stub build does not
# need it, and its absence keeps this layer independent of build script
# edits.
#
# The stub layer must use the exact same CARGO_BUILD_FLAGS as the real
# build below or its cache is useless (feature flags change the compiled
# dependency set). `|| true` keeps the stub layer valid even before app/
# sources exist.
WORKDIR /workspace

COPY Cargo.toml Cargo.lock ./
COPY app/Cargo.toml ./app/
RUN mkdir -p app/src && printf 'fn main() {}' > app/src/main.rs
RUN cargo build --release --locked ${CARGO_BUILD_FLAGS} || true

# ── Real build ────────────────────────────────────────────────────────────────
COPY app/build.rs                      ./app/
COPY app/src/                          ./app/src/
COPY app/appsettings.toml              ./app/
COPY app/appsettings.production.toml   ./app/

# Prebuilt SPA assets from stage 1 — rust-embed inlines them into the
# release binary at compile time.
COPY --from=frontend-builder /build/dist ./app/ui/dist

RUN touch app/src/main.rs && cargo build --release --locked ${CARGO_BUILD_FLAGS}

###############################################################################
# Stage 3 — Runtime (slim)
###############################################################################
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# CARGO_MANIFEST_DIR = /workspace/app is compiled into the binary at build time.
# Settings::load() reads appsettings from this path.
WORKDIR /workspace/app

# ── Unprivileged runtime user ─────────────────────────────────────────────────
# groupadd/useradd come from the `passwd` package, already present in
# debian:bookworm-slim (no extra apt packages needed). Fixed ids so bind
# mounts and volume ownership stay predictable across rebuilds.
RUN groupadd --gid 10001 app \
    && useradd --uid 10001 --gid 10001 --home-dir /workspace/app \
        --no-create-home --shell /usr/sbin/nologin app

# Writable directories the app actually touches at runtime:
#   customization/  default customization store dir (<manifest_dir>/customization)
#   logs/           testcontainer run-file capture (logs/testcontainers/<container>/)
# Config files stay root-owned and world-readable; only these dirs are
# owned by the runtime user.
RUN mkdir -p /workspace/app/customization /workspace/app/logs \
    && chown 10001:10001 /workspace/app/customization /workspace/app/logs

# ── Binary (frontend assets are embedded — no dist directory needed) ──────
COPY --from=rust-builder /workspace/target/release/kanidm-admin /usr/local/bin/kanidm-admin

# ── Layered config ────────────────────────────────────────────────────────────
# Settings::load() reads appsettings.toml then appsettings.<APP_ENV>.toml
# from CARGO_MANIFEST_DIR = /workspace/app. appsettings.docker.toml backs
# the compose testcontainers override (APP_ENV=docker).
COPY app/appsettings.toml            ./
COPY app/appsettings.production.toml ./
COPY app/appsettings.docker.toml     ./

EXPOSE 4000

ENV APP_ENV=production

# Drop root for the runtime process (fixed uid/gid, matching the chown above).
USER 10001:10001

CMD ["kanidm-admin"]
