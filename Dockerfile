# syntax=docker/dockerfile:1

# Build: a release binary with the page and SQLite compiled in.
FROM rust:1-slim-trixie AS build
WORKDIR /src

# The dependencies first, in their own layer, so a change to rsmail's code does not rebuild
# them: an empty main is built against the real Cargo.toml and Cargo.lock.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src src
COPY static static
# COPY keeps the files' own times, which can be older than the empty main's build: touching
# main.rs makes cargo build rsmail itself again.
RUN touch src/main.rs \
    && cargo build --release --locked \
    && mkdir /data

# Run: Debian 13 slim, the same release as the build stage (so the same glibc), with a
# shell for troubleshooting (`docker compose exec rsmail bash`). TLS uses bundled root
# certificates, so the image needs no CA bundle.
FROM debian:trixie-slim
COPY --from=build /src/target/release/rsmail /usr/local/bin/rsmail
# The data folder's mount point, owned by the default user below. deploy/compose.yaml
# mounts a folder of the host here and runs rsmail as that folder's owner.
COPY --from=build --chown=65532:65532 /data /data
# rsmail looks for a .env where it starts; / holds none and any user may open it.
WORKDIR /
# Unprivileged by default; compose's `user:` replaces it.
USER 65532:65532
# Every setting is a variable: see `rsmail --help` or DESIGN.md. Required:
# RSMAIL_PUBLIC_URL, RSMAIL_TRUSTED_PROXIES, and RSMAIL_SECRET_KEY_FILE (or
# RSMAIL_SECRET_KEY).
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/rsmail"]
