# Naslos API server container image (Rust port).
#
# Build context: repo root. The Rust port drives the bundled CLIs rather than
# SDKs, so this image ships pinned `helm`, `kubectl` and `talosctl` plus `git`
# for the chart-repository cache. That adds image size, not idle RSS.

FROM rust:1.100-alpine@sha256:1906bb6dd3d6de828a5b0707f06fb35c1f1de4e79c3bceb0193df54e7caa6d32 AS builder
RUN apk add --no-cache musl-dev

WORKDIR /build
COPY rust/Cargo.toml Cargo.toml
COPY rust/Cargo.lock Cargo.lock
COPY rust/agent/Cargo.toml agent/Cargo.toml
COPY rust/api/Cargo.toml api/Cargo.toml
COPY rust/vmd/Cargo.toml vmd/Cargo.toml
COPY rust/identity/Cargo.toml identity/Cargo.toml
COPY rust/files/Cargo.toml files/Cargo.toml
# Warm the dependency cache before copying sources (placeholder crates, then
# touched after the real COPY so they rebuild). The placeholder set covers
# every workspace member: cargo needs all manifests to load the workspace.
RUN mkdir -p agent/src api/src vmd/src identity/src files/src \
    && echo 'pub fn placeholder(){}' > agent/src/lib.rs && echo 'fn main(){}' > agent/src/main.rs \
    && echo 'pub fn placeholder(){}' > api/src/lib.rs && echo 'fn main(){}' > api/src/main.rs \
    && echo 'pub fn placeholder(){}' > vmd/src/lib.rs && echo 'fn main(){}' > vmd/src/main.rs \
    && echo 'pub fn placeholder(){}' > identity/src/lib.rs \
    && echo 'pub fn placeholder(){}' > files/src/lib.rs && echo 'fn main(){}' > files/src/main.rs \
    && cargo build --release --locked --package naslos-api || true
COPY rust/agent/src agent/src
COPY rust/api/src api/src
COPY rust/vmd/src vmd/src
COPY rust/identity/src identity/src
RUN touch agent/src/lib.rs agent/src/main.rs api/src/lib.rs api/src/main.rs vmd/src/lib.rs vmd/src/main.rs identity/src/lib.rs \
    && cargo build --release --locked --package naslos-api

FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e

# Pinned to the versions the repo runs against (node Talos v1.15.0, K8s v1.37,
# Helm v4.3). `git` powers the chart-repository cache; `openssh-client` is for
# SSH-authenticated sources.
ARG KUBECTL_VERSION=v1.37.4
ARG HELM_VERSION=v4.3.3
ARG TALOSCTL_VERSION=v1.15.0
# SHA-256 of each downloaded artifact for the versions above (SEC-2026-G1).
# Bump the version and the digest together; the build fails on a mismatch.
ARG KUBECTL_SHA256=dbb78632a3ce9f64c5dbe98bf4200d3063ef67f806745cdf95caf0e1497f4ca8
ARG HELM_SHA256=6cdf79e68da335e67f615c89c9ff090ff4733dbfef5ee8fd5f93ffbdd7460656
ARG TALOSCTL_SHA256=609de34d0484df86edd70c75b6718e5de7260f11ca7b55cd68bc629d8fccd8da

# The pinned alpine:3.25 digest is 3.25.1 (2026-12-16); a newer base digest
# invalidates the cached upgrade layer, and `apk upgrade` pulls security rebuilds
# of its base packages (busybox, openssl, musl) from the 3.25 repo so a Trivy
# gate on the published image does not fail on fixes that already shipped.
RUN apk upgrade --no-cache \
    && apk add --no-cache ca-certificates git openssh-client \
    && wget -q -O /usr/local/bin/kubectl "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/amd64/kubectl" \
    && echo "${KUBECTL_SHA256}  /usr/local/bin/kubectl" | sha256sum -c - \
    && chmod +x /usr/local/bin/kubectl \
    && wget -q -O /tmp/helm.tgz "https://get.helm.sh/helm-${HELM_VERSION}-linux-amd64.tar.gz" \
    && echo "${HELM_SHA256}  /tmp/helm.tgz" | sha256sum -c - \
    && tar -xzf /tmp/helm.tgz -C /tmp \
    && mv /tmp/linux-amd64/helm /usr/local/bin/helm \
    && rm -rf /tmp/helm.tgz /tmp/linux-amd64 \
    && wget -q -O /usr/local/bin/talosctl "https://github.com/siderolabs/talos/releases/download/${TALOSCTL_VERSION}/talosctl-linux-amd64" \
    && echo "${TALOSCTL_SHA256}  /usr/local/bin/talosctl" | sha256sum -c - \
    && chmod +x /usr/local/bin/talosctl \
    && addgroup -g 65532 -S naslos \
    && adduser -u 65532 -S -G naslos -h /home/naslos naslos \
    && mkdir -p /home/naslos \
    && chown -R 65532:65532 /home/naslos

WORKDIR /app
COPY --from=builder /build/target/release/naslos-api /app/naslos-api
# The upgrader Job overrides the image command to `naslos-upgrade`; keep it on
# PATH (the admission policy checks that exact command).
COPY --from=builder /build/target/release/naslos-upgrade /usr/local/bin/naslos-upgrade

ENV HOME=/home/naslos
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/app/naslos-api"]
