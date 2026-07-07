# ---- Build stage ----
FROM rust:1.88-slim-bookworm AS builder

# reqwest links native-tls (openssl) through its default features, so the
# build needs the openssl headers and pkg-config.
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY . .
RUN cargo build --release --bin meshgpu

# ---- Runtime stage ----
FROM debian:bookworm-slim AS runtime

# libssl3: the shared openssl the binary links against.
# ca-certificates: verify outbound HTTPS (inference backends, self-update).
RUN apt-get update \
    && apt-get install -y --no-install-recommends libssl3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Run unprivileged; data lives under the user's home.
RUN useradd --create-home --user-group --uid 10001 meshgpu

COPY --from=builder /build/target/release/meshgpu /usr/local/bin/meshgpu
COPY docker/entrypoint.sh /usr/local/bin/meshgpu-entrypoint
RUN chmod +x /usr/local/bin/meshgpu-entrypoint

USER meshgpu
WORKDIR /home/meshgpu

# OpenAI-compatible HTTP API (tcp) and the QUIC mesh listener (udp).
EXPOSE 8080/tcp 9990/udp

# Persist identity/peers/trust across restarts by mounting a volume here.
VOLUME ["/home/meshgpu/.meshgpu"]

ENTRYPOINT ["meshgpu-entrypoint"]
CMD ["start", "--host", "0.0.0.0"]
