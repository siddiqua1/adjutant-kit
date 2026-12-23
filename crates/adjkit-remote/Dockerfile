# Build this in the root of the repository:
#
#   docker build -f crates/adjkit-remote/Dockerfile -t adjkit-remote .
#
# The guide in docs/remote-server.md explains how to run it.

FROM rust:1.100-bookworm AS builder
WORKDIR /build
COPY . .
RUN cargo build --locked --release -p adjkit-remote

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --no-create-home --shell /usr/sbin/nologin adjkit \
    && install -d -o adjkit -g adjkit /data
COPY --from=builder /build/target/release/adjkit-remote /usr/local/bin/
USER 10001
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s \
    CMD curl -fsS http://127.0.0.1:8080/health || exit 1
ENTRYPOINT ["adjkit-remote"]
CMD ["serve", "/etc/adjkit-remote/config.json"]
