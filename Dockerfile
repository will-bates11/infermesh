# ---- Build stage ----
FROM rust:1.88-slim-bookworm AS builder

# reqwest links native-tls (openssl) through its default features, so the
# build needs the openssl headers and pkg-config.
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY . .
RUN cargo build --release --bin infermesh

# ---- Runtime stage ----
FROM debian:bookworm-slim AS runtime

# libssl3: the shared openssl the binary links against.
# ca-certificates: required. The daemon's HTTP client loads the system's root
# certificates when it is built and the daemon will not start without them,
# whether or not the backend it talks to is https. Also what verifies outbound
# HTTPS (https inference backends, self-update).
RUN apt-get update \
    && apt-get install -y --no-install-recommends libssl3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Run unprivileged; data lives under the user's home.
RUN useradd --create-home --user-group --uid 10001 infermesh

COPY --from=builder /build/target/release/infermesh /usr/local/bin/infermesh
COPY docker/entrypoint.sh /usr/local/bin/infermesh-entrypoint
RUN chmod +x /usr/local/bin/infermesh-entrypoint

USER infermesh
WORKDIR /home/infermesh

# OpenAI-compatible HTTP API (tcp) and the QUIC mesh listener (udp).
EXPOSE 8080/tcp 9990/udp

# Persist identity/peers/trust across restarts by mounting a volume here.
VOLUME ["/home/infermesh/.infermesh"]

# Liveness: the daemon is answering HTTP. Uses the binary's own probe, so the
# image needs no curl or wget. It finds the listener through the record the
# daemon writes in the data directory, so it follows --port and --host, and
# it needs no API key because /health is outside the auth layer.
#
# The start period only needs to cover process start: the daemon serves HTTP
# before it has finished connecting to its peers.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["infermesh", "health"]

ENTRYPOINT ["infermesh-entrypoint"]
CMD ["start", "--host", "0.0.0.0"]
