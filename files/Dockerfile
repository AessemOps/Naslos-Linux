# naslos-files: the Naslos file broker (FR-FILE, A1 skeleton).
#
# Runtime: Debian bookworm-slim matching the vmd runtime (glibc 2.36). The
# broker is root with a minimal capability set and a read-only rootfs; it
# needs no shell, no CLI tools and no packages beyond the Debian base.

FROM rust:1.100-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS builder

WORKDIR /build
COPY rust/Cargo.toml Cargo.toml
COPY rust/Cargo.lock Cargo.lock
COPY rust/files/Cargo.toml files/Cargo.toml
COPY rust/identity/Cargo.toml identity/Cargo.toml
COPY rust/agent/Cargo.toml agent/Cargo.toml
COPY rust/api/Cargo.toml api/Cargo.toml
COPY rust/vmd/Cargo.toml vmd/Cargo.toml
# The workspace needs every member manifest to load, even when only building
# the files crate.
RUN mkdir -p files/src identity/src agent/src api/src vmd/src \
    && echo 'fn main() {}' > files/src/main.rs \
    && echo 'pub fn placeholder() {}' > files/src/lib.rs \
    && echo 'pub fn placeholder() {}' > identity/src/lib.rs \
    && echo 'fn main() {}' > agent/src/main.rs \
    && echo 'pub fn placeholder() {}' > agent/src/lib.rs \
    && echo 'pub fn placeholder() {}' > api/src/lib.rs \
    && echo 'fn main() {}' > api/src/main.rs \
    && echo 'fn main() {}' > vmd/src/main.rs \
    && echo 'pub fn placeholder() {}' > vmd/src/lib.rs \
    && cargo build --release --locked --package naslos-files || true
COPY rust/identity/src identity/src
COPY rust/files/src files/src
RUN touch identity/src/lib.rs files/src/main.rs files/src/lib.rs \
    && cargo build --release --locked --package naslos-files \
    && strip target/release/naslos-files

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c

# Match the other Debian-based images: pull the current security pocket over
# the pinned base so the HIGH/CRITICAL CVE gate does not trip on base libraries.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get dist-upgrade -y \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/naslos-files /app/naslos-files

# Root broker with a minimal capability set (chart securityContext).
USER root:root

EXPOSE 9092

ENTRYPOINT ["/app/naslos-files"]
