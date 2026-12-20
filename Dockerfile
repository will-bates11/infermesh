# ---- Build stage ----
FROM rust:1.88-slim-bookworm AS builder

# No system packages are needed to build. TLS is rustls with the ring and
# aws-lc providers, which compile their own C sources with the toolchain the
# base image already carries; nothing links the system openssl.
WORKDIR /build
COPY . .
RUN cargo build --release --bin infermesh

# ---- Runtime stage ----
FROM debian:bookworm-slim AS runtime

# ca-certificates is the one runtime package, and it is required. The daemon's
# HTTP client loads the system's root certificates when it is built and the
# daemon will not start without them, whether or not the backend it talks to
# is https. It is also what verifies outbound HTTPS (https inference backends,
# self-update). Nothing is installed for TLS itself: TLS is rustls, and the
# binary links only libc, libm and libgcc. (libssl3 is still present in the
# image, but only as a dependency of the ca-certificates tooling.)
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Run unprivileged; data lives under the user's home.
RUN useradd --create-home --user-group --uid 10001 infermesh

COPY --from=builder /build/target/release/infermesh /usr/local/bin/infermesh
COPY docker/entrypoint.sh /usr/local/bin/infermesh-entrypoint
RUN chmod +x /usr/local/bin/infermesh-entrypoint

# The data directory has to exist in the image, owned by the service user,
# before it is declared a volume below. Docker gives a new volume the
# ownership of the path it is mounted over, and a path that is not in the
# image is created as root. The daemon runs unprivileged, so it could not
# write its identity there and the container exited on first start with
# "failed to save identity: Permission denied". 0700 because the directory
# holds the node's private key.
RUN install -d -o infermesh -g infermesh -m 0700 /home/infermesh/.infermesh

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
