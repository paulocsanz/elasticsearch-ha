ARG ELASTICSEARCH_VERSION=9.6.0

# ============================================================
# Rust builder stage (statically linked with musl)
# ============================================================
FROM rust:1.90-alpine AS rust-builder

RUN apk add --no-cache musl-dev

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY common ./common
COPY elasticsearch-wrapper ./elasticsearch-wrapper

RUN cargo build --release -p elasticsearch-wrapper

FROM scratch AS rust-binaries
COPY --from=rust-builder /build/target/release/elasticsearch-wrapper /elasticsearch-wrapper

# ============================================================
# Final stage: Elastic's image, unmodified, with the wrapper in front
# ============================================================
FROM docker.elastic.co/elasticsearch/elasticsearch:${ELASTICSEARCH_VERSION}

# The image runs as the `elasticsearch` user. The wrapper starts as root for
# one thing: a platform volume arrives owned by root, and the data directory
# has to be handed to that user. The server itself, and every tool the
# wrapper runs, run as `elasticsearch` (1000:0), as upstream does.
USER root

# The HEALTHCHECK below uses curl and the wrapper is started under tini, as
# upstream starts its own entrypoint. Both ship in the image; fail the build
# the day one of them stops doing so rather than at a customer's first boot.
RUN curl --version >/dev/null && /bin/tini --version

# In a cluster the nodes' certificates are made with openssl (tls.rs), and
# the edge mode (ELASTICSEARCH_MODE=edge) runs HAProxy from this same image,
# so a cluster is one image to version. Neither ships upstream.
RUN microdnf install -y openssl haproxy \
    && microdnf clean all \
    && openssl version \
    && haproxy -v \
    && id haproxy

COPY --from=rust-binaries --chmod=755 /elasticsearch-wrapper /usr/local/bin/elasticsearch-wrapper

VOLUME ["/usr/share/elasticsearch/data"]

# 9200 = HTTP API, 9300 = node-to-node transport
# 8080 = wrapper health server (/health, /role, /tls/sign)
# 8404 = HAProxy stats (edge mode)
EXPOSE 9200 9300 8080 8404

HEALTHCHECK --interval=5s --timeout=3s --start-period=120s --retries=3 \
    CMD curl -fsS -o /dev/null http://127.0.0.1:8080/health || exit 1

# With no arguments, or with server flags (`-E key=value`), the wrapper
# starts the server through the image's entrypoint. Anything else (`bash`,
# `elasticsearch-keystore list`) is handed to that entrypoint unchanged.
#
# `-s`: where the platform runs an init of its own, tini is not PID 1. It
# then has to register as a subreaper to reap what the server leaves behind,
# and without the flag it says so in three lines on stderr at every start.
ENTRYPOINT ["/bin/tini", "-s", "--", "elasticsearch-wrapper"]
CMD []
