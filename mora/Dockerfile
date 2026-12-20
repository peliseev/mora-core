# syntax=docker/dockerfile:1
# mora-core image. Build from the repository root:
#   docker build -f mora/Dockerfile -t mora-core .
# The ftl/core-repo and ftl/qt-repo submodules must be checked out.

FROM rust:1-bookworm AS builder
RUN apt-get update \
    && apt-get install -y --no-install-recommends protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
ARG MORA_CORE_VERSION=dev
# .cargo/config.toml points PROTOC at Anki's own download; use the system one.
ENV PROTOC=/usr/bin/protoc \
    MORA_CORE_VERSION=${MORA_CORE_VERSION}
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p mora-core \
    && cp target/release/mora-core /usr/local/bin/mora-core

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --user-group --home-dir /data --no-create-home mora \
    && mkdir /data && chown 10001:10001 /data
COPY --from=builder /usr/local/bin/mora-core /usr/local/bin/mora-core
ENV MORA_PORT=8080 \
    MORA_DATA=/data
USER 10001:10001
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["mora-core", "--healthcheck"]
ENTRYPOINT ["mora-core"]
