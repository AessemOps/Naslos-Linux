# Naslos terminal image
#
# The exec target for the web terminal. Talos ships no shell of its own, so the
# terminal has to run in a container that brings its own - and that container has
# to be privileged with the host mounted, because the point of a NAS terminal is
# inspecting and repairing the host: pools, datasets, disks.
#
# ZFS tooling comes from the *host* (/host/usr/local/sbin), not from this image:
# zfsutils-linux lives in Debian's contrib component and would only duplicate the
# host's own binaries, while `chroot /host` gives the versions that actually
# match the running kernel module. A login shell gets `zpool`/`zfs` wrappers for
# it (see /etc/profile.d), so `zpool status` works as typed.
#
# Alpine (not Debian): the toolset is the same (bash, e2fsprogs, util-linux,
# iproute2, ping, dig, curl, less, nano, jq) at ~1/4 of the image size, and the
# busybox base already provides `chroot` for the host wrappers.
#
# This is intentionally a powerful container: it is gated by the UI's auth
# (Authelia forwardAuth) and documented as such in docs/terminal.md.

FROM alpine:3.24@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf

LABEL maintainer="Naslos <team@naslos.dev>"
LABEL description="Administrative shell for the Naslos web terminal"

# `procps` and `tini` are deliberately absent: nothing in the image uses them
# (the pod is kept alive by CMD and exec sessions attach to it), and Alpine's
# busybox provides the basic process tools the shell needs.
# The pinned alpine:3.24 digest predates security rebuilds of its base packages
# (busybox, openssl, musl). Upgrade them in the image so the Trivy gate on the
# published image does not fail on fixes that already shipped in the 3.24 repo.
RUN apk upgrade --no-cache \
    && apk add --no-cache \
        bash \
        e2fsprogs \
        util-linux \
        iproute2 \
        iputils \
        bind-tools \
        curl \
        ca-certificates \
        less \
        nano \
        jq

# /host is the Talos host filesystem, /var/mnt the datasets, /dev the devices.
RUN mkdir -p /host /var/mnt

# Make the host's ZFS tooling available under the names people expect. Defined
# in profile.d because the terminal starts a login shell (`bash -l`).
COPY naslos-shell.sh /etc/profile.d/naslos-shell.sh
RUN chmod 0644 /etc/profile.d/naslos-shell.sh

# The pod stays alive so exec sessions can attach to it; the shell is started by
# the terminal (`bash -l` by default), not by the container.
CMD ["sleep", "infinity"]
