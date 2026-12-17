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

# Run: glibc and libgcc only, no shell, as an unprivileged user (65532). TLS uses bundled
# root certificates, so the image needs no CA bundle.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /src/target/release/rsmail /usr/local/bin/rsmail
# The volume's mount point, owned by the user rsmail runs as: a new named volume takes
# this owner, so rsmail can create its database there.
COPY --from=build --chown=65532:65532 /data /data
# The base image starts in /home/nonroot, which only user 65532 may open. rsmail looks for
# a .env where it starts, and compose may run it as another user: / is open to all.
WORKDIR /
# Every setting is a variable: see `rsmail --help` or DESIGN.md. Required:
# RSMAIL_PUBLIC_URL, RSMAIL_TRUSTED_PROXIES, and RSMAIL_SECRET_KEY_FILE (or
# RSMAIL_SECRET_KEY).
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/rsmail"]
