# syntax=docker/dockerfile:1
#
# RushDB server image.
#
#   docker build -t rushdb .                      # build the binaries from source
#   docker buildx build --build-arg BINARIES=prebuilt ...  # release: package verified
#                                                  # binaries from bin/<arch>/ in the context
#
# Run (a token is required: the server refuses the default token off loopback):
#
#   docker run -d -p 127.0.0.1:3000:3000 -v rushdb-data:/data \
#     -e RUSHDB_TOKEN=change-me rushdb/rushdb

ARG BINARIES=source

# The data directory, owned by the runtime's non-root user (uid 65532).
FROM --platform=$BUILDPLATFORM busybox:1.37 AS data
RUN mkdir -p /data && chown 65532:65532 /data

FROM rust:1.100.0-bookworm AS source
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p rushdb-server --bin rushdb \
    && mkdir /out \
    && cp target/release/rushdb /out/

FROM scratch AS prebuilt
ARG TARGETARCH
COPY bin/${TARGETARCH}/rushdb /out/

FROM ${BINARIES} AS binaries

# The C++ runtime the binary links (libstdc++ and libgcc_s), from the Debian
# release the runtime image is built from. Each package's dpkg status entry
# goes to /var/lib/dpkg/status.d as distroless records its own packages, so
# scanners and SBOM tools see them.
FROM debian:13-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS cxx-runtime
RUN set -eu; \
    mkdir -p /out/var/lib/dpkg/status.d; \
    arch="$(dpkg --print-architecture)"; \
    for pkg in libgcc-s1 libstdc++6; do \
      dpkg-query -L "$pkg" | while read -r path; do \
        if [ -f "$path" ] || [ -L "$path" ]; then cp -a --parents "$path" /out; fi; \
      done; \
      dpkg-query -s "$pkg" > "/out/var/lib/dpkg/status.d/$pkg"; \
      cp "/var/lib/dpkg/info/$pkg:$arch.md5sums" "/out/var/lib/dpkg/status.d/$pkg.md5sums"; \
    done

# glibc only, without OpenSSL: the server's TLS is rustls.
FROM gcr.io/distroless/base-nossl-debian13:nonroot@sha256:a6d287ece9070d33e24682f426e24c95f3ee30ca5a5ffc0826d6be87aba0441b
COPY --from=cxx-runtime /out/ /
COPY --from=binaries --chmod=0755 /out/rushdb /usr/local/bin/
COPY --from=data --chown=65532:65532 /data /data
# Bind every interface inside the container; which host interfaces reach it is
# decided by `docker run -p`. The cleartext transports need the explicit
# opt-in off loopback: terminate TLS in front of the container, or mount a
# certificate and set RUSHDB_TLS_CERT / RUSHDB_TLS_KEY.
ENV RUSHDB_LISTEN=0.0.0.0 \
    RUSHDB_DATA_DIR=/data \
    RUSHDB_ALLOW_INSECURE_LISTEN=true
VOLUME ["/data"]
# The distroless :nonroot user, named so it is visible without reading the base.
USER 65532:65532
# HTTP and PostgreSQL wire.
EXPOSE 3000 5432
HEALTHCHECK --interval=10s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/rushdb", "health"]
ENTRYPOINT ["/usr/local/bin/rushdb", "serve"]
