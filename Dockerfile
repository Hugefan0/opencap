# opentag container image: the Rust engine, one static-ish binary (ADR-0018).
#
#   docker build -t opentag .
#   docker run -d --name opentag --restart unless-stopped \
#     -v "$PWD/config:/opentag/config:ro" -v opentag-data:/opentag/data \
#     --env-file opentag.env -p 127.0.0.1:8080:8080 opentag
#
# The web UI and the API need an account: OPENTAG_ADMIN_PASSWORD=<10 characters or more> in opentag.env makes `admin`, and
# `api: {bind: 0.0.0.0, users_file: /opentag/data/users.json}` in the settings keeps the accounts on the data volume
# (docs/configuration/users.md, "Containers").
#
# The image runs `opentag-engine run` by default; any other subcommand works too:
#   docker run --rm -v "$PWD/config:/opentag/config:ro" opentag check
#
# Drivers are the engine's Cargo features (all by default); a smaller engine:
#   docker build --build-arg FEATURES="--no-default-features --features driver-modbus-tcp" -t opentag .
# See docs/deployment.md (volumes, secrets, logs, API binding).

# The build image's tag is not pinned by digest yet: resolve it with `docker buildx imagetools
# inspect rust:1-slim-bookworm` (the "Digest:" line) in a PR of its own, so that the release
# dry run in that PR rebuilds and smoke-tests both platforms (docs/release.md).
ARG RUST_IMAGE=rust:1-slim-bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim

# --- build ------------------------------------------------------------------------------------
# The build stage always runs on the builder's own architecture and cross-compiles for the target
# platform: a Rust build under QEMU emulation of arm64 takes over an hour, a cross build a few minutes.
FROM --platform=$BUILDPLATFORM ${RUST_IMAGE} AS build
ARG FEATURES=""
# ODBC=1 builds the data logger's ODBC destination (also pass FEATURES="--features logger-odbc") and installs unixODBC in
# the image; ODBC_DRIVERS are the apt packages of the drivers that image should have (odbc-postgresql, tdsodbc, ...).
ARG ODBC=""
ARG BUILDARCH
ARG TARGETARCH
# a C compiler for the bundled SQLite and ring, and the arm64 cross toolchain on an x86_64 builder
# (the other way round, an arm64 builder for an amd64 image, is not supported)
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential \
 && if [ "$TARGETARCH" = arm64 ] && [ "$BUILDARCH" != arm64 ]; then \
      apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross; \
    fi \
 && if [ -n "$ODBC" ]; then apt-get install -y --no-install-recommends unixodbc-dev; fi \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# engine/ holds the sources and the web UI bundle (engine/ui); proto/ the Sparkplug schema
COPY engine ./engine
COPY proto ./proto
COPY schema ./schema
COPY LICENSE NOTICE ./
ENV CARGO_PROFILE_RELEASE_STRIP=true \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
# the binary lands in /out whatever the target is; `strip` is cargo's (CARGO_PROFILE_RELEASE_STRIP)
RUN case "$TARGETARCH" in \
      arm64) triple=aarch64-unknown-linux-gnu ;; \
      amd64) triple=x86_64-unknown-linux-gnu ;; \
      *) echo "unsupported TARGETARCH '$TARGETARCH'" >&2; exit 1 ;; \
    esac \
 && rustup target add "$triple" \
 && cargo build --release --locked --manifest-path engine/Cargo.toml -p opentag-engine ${FEATURES} --target "$triple" \
 && mkdir /out && cp "engine/target/$triple/release/opentag-engine" /out/

# --- runtime ----------------------------------------------------------------------------------
FROM ${RUNTIME_IMAGE}

LABEL org.opencontainers.image.title="opentag" \
      org.opencontainers.image.description="Open-source PLC connectivity server: reads PLCs and serves their values to SCADA, MQTT, databases and the web; read-only by default" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.source="https://github.com/openscada-projects/OpenTag"

ARG ODBC=""
ARG ODBC_DRIVERS="odbc-postgresql"
# CA certificates: TLS to the MQTT broker (rustls reads the system store). With ODBC=1 the driver manager and the
# drivers of the data logger's ODBC destination; the DSNs are the operator's (mount an odbc.ini).
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && if [ -n "$ODBC" ]; then apt-get install -y --no-install-recommends unixodbc $ODBC_DRIVERS; fi \
 && rm -rf /var/lib/apt/lists/*

RUN groupadd --system --gid 10001 opentag \
 && useradd --system --uid 10001 --gid opentag --home-dir /opentag --no-create-home \
            --shell /usr/sbin/nologin opentag

COPY --from=build /out/opentag-engine /usr/local/bin/opentag-engine
COPY LICENSE NOTICE /usr/share/doc/opentag/

# Relative paths in the settings (saf.path: data/saf.sqlite) resolve from here.
WORKDIR /opentag
RUN mkdir -p config data reports && chown -R opentag:opentag /opentag
USER opentag

VOLUME ["/opentag/config", "/opentag/data"]
EXPOSE 8080

# Liveness only: /health/live answers while the process runs. Needs api.bind 0.0.0.0 or 127.0.0.1
# inside the container and api.port 8080 (set OPENTAG_HEALTH_URL otherwise).
ENV OPENTAG_HEALTH_URL=http://127.0.0.1:8080/health/live
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
  CMD ["opentag-engine", "healthcheck"]

STOPSIGNAL SIGTERM
ENTRYPOINT ["opentag-engine"]
CMD ["run", "--config", "/opentag/config"]
