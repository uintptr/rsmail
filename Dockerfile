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
# The icon Dozzle shows next to the container (v11.1.1 or later): a rust-colored
# envelope, base64 of this SVG, written on one line with no newline at the end:
# <svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'><rect width='22' height='17'
#   x='1' y='3.5' rx='2.5' fill='#b7410e'/><path d='m2.5 6.5 8.4 5.6a2 2 0 0 0 2.2 0l8.4-5.6'
#   fill='none' stroke='#fbe3d4' stroke-width='1.8' stroke-linecap='round'
#   stroke-linejoin='round'/></svg>
LABEL dev.dozzle.icon="data:image/svg+xml;base64,PHN2ZyB4bWxucz0naHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmcnIHZpZXdCb3g9JzAgMCAyNCAyNCc+PHJlY3Qgd2lkdGg9JzIyJyBoZWlnaHQ9JzE3JyB4PScxJyB5PSczLjUnIHJ4PScyLjUnIGZpbGw9JyNiNzQxMGUnLz48cGF0aCBkPSdtMi41IDYuNSA4LjQgNS42YTIgMiAwIDAgMCAyLjIgMGw4LjQtNS42JyBmaWxsPSdub25lJyBzdHJva2U9JyNmYmUzZDQnIHN0cm9rZS13aWR0aD0nMS44JyBzdHJva2UtbGluZWNhcD0ncm91bmQnIHN0cm9rZS1saW5lam9pbj0ncm91bmQnLz48L3N2Zz4="
ENTRYPOINT ["/usr/local/bin/rsmail"]
