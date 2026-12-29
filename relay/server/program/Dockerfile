# The relay program, `cairndb-relay`, in a small image.
#
# Build from the repository's root:
#
#     docker build -f relay/server/program/Dockerfile -t cairndb-relay .
#
# The image runs as a user other than root, listens on port 8080 and keeps its store in the
# volume /data. Set CAIRNDB_RELAY_ORIGIN and CAIRNDB_RELAY_ADMISSION when you run it; the
# other settings are in relay/server/program/README.md and the operator guide on the site.

# Base images are pinned by digest, so that a build uses the same bytes until the pin is
# changed; the tag is in the comment above each. To update one, read its new digest with
# `docker buildx imagetools inspect <tag>`.

# rust:1.99.1-slim-trixie. The Rust version is the one in rust-toolchain.toml.
FROM rust@sha256:f6c4a35d21dbb3c89d7a8d056c193e94fc09037f2b58dd858b09c39a47dd02d7 AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p cairndb-relay-server --bin cairndb-relay \
    && mkdir /data

# gcr.io/distroless/cc-debian13:nonroot. glibc, libgcc, CA certificates and time zones: no
# shell and no package manager.
FROM gcr.io/distroless/cc-debian13@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
COPY --from=build /src/target/release/cairndb-relay /usr/local/bin/cairndb-relay
COPY LICENSE-APACHE LICENSE-MIT relay/server/program/THIRD-PARTY-NOTICES.txt /usr/share/doc/cairndb-relay/
# An empty folder owned by the image's user, so that a new volume mounted here is writable.
COPY --from=build --chown=nonroot:nonroot /data /data
ENV CAIRNDB_RELAY_LISTEN=0.0.0.0:8080 \
    CAIRNDB_RELAY_STORE=/data/cairndb-relay.sqlite3
VOLUME ["/data"]
EXPOSE 8080
USER nonroot
HEALTHCHECK --interval=30s --timeout=10s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/cairndb-relay", "health"]
ENTRYPOINT ["/usr/local/bin/cairndb-relay"]
