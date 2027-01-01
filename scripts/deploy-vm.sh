#!/usr/bin/env bash
#
# deploy-vm.sh — deploy Naslos to the single-node Talos node.
#
# This script is meant to be run from the repo root on a machine that has
# talosctl, kubectl, helm and (optionally) docker installed.
#
# Environment variables:
#   VM_IP          Target Talos node IP (required; no default)
#   REGISTRY       Container registry for Naslos images (default: ghcr.io/aessemops)
#   REGISTRY_HTTP_SECRET  HTTP basic-auth password for a non-GHCR registry (optional)
#   IMAGE_TAG      Image tag (default: charts/naslos/Chart.yaml appVersion)
#   SKIP_BOOTSTRAP Set to "1" to skip talosctl bootstrap (default: 0)
#   SKIP_IMAGES    Set to "1" to skip docker build/push (images already in registry)
#   WIPE_STATE     Set to "1" to delete generated Talos PKI/config for a clean
#                  reinstall (only with a freshly wiped VM; otherwise orphans node)
#   HELM_FLAGS     Extra helm flags.

set -euo pipefail

VM_IP="${VM_IP:-}"
REGISTRY="${REGISTRY:-ghcr.io/aessemops}"
# No default (NAS-010): the previous fallback was the literal "secret".
REGISTRY_HTTP_SECRET="${REGISTRY_HTTP_SECRET:-}"
SKIP_BOOTSTRAP="${SKIP_BOOTSTRAP:-0}"
SKIP_IMAGES="${SKIP_IMAGES:-0}"
HELM_FLAGS="${HELM_FLAGS:-}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
if [ -z "$VM_IP" ]; then
    echo "ERROR: VM_IP is required (set VM_IP=<node-ip>; there is no default)" >&2
    exit 1
fi
IMAGE_TAG="${IMAGE_TAG:-$(awk '/^appVersion:/ {gsub(/"/, "", $2); print $2; exit}' charts/naslos/Chart.yaml)}"

TALOSCONFIG="$REPO_ROOT/bootstrap/vm/talosconfig"
CONTROLPLANE="$REPO_ROOT/bootstrap/vm/controlplane.yaml"

echo "=== Naslos VM deployment ==="
echo "VM IP:        $VM_IP"
echo "Registry:     $REGISTRY"
echo "Image tag:    $IMAGE_TAG"
echo "Repo root:    $REPO_ROOT"

# --- sanity checks ---
for tool in talosctl kubectl helm; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "ERROR: required tool '$tool' is not installed" >&2
        exit 1
    fi
done

# --- configure docker for the private HTTP registry (best-effort, never fatal) ---
# Tracks whether we modified the daemon config so we can restart the daemon.
DOCKER_DAEMON_CHANGED=0
if command -v docker >/dev/null 2>&1; then
    if [[ "$REGISTRY" == *":"* && ! "$REGISTRY" =~ ^.*\.docker\.io.* ]]; then
        echo "=== Ensuring Docker trusts insecure registry $REGISTRY ==="
        DOCKER_DAEMON_FILE="/etc/docker/daemon.json"
        # Already configured? Then nothing to do.
        if [ -f "$DOCKER_DAEMON_FILE" ] && grep -q "$REGISTRY" "$DOCKER_DAEMON_FILE" 2>/dev/null; then
            echo "Docker already lists $REGISTRY as insecure-registry."
        elif ! command -v jq >/dev/null 2>&1; then
            echo "WARNING: jq not found; cannot merge $DOCKER_DAEMON_FILE automatically." >&2
            echo "         Add manually: {\"insecure-registries\": [\"$REGISTRY\"]} then restart docker." >&2
        else
            # Need root to write /etc/docker/daemon.json — use sudo when available,
            # otherwise just print instructions and continue (do NOT abort the deploy).
            SUDO=""
            if [ "$(id -u)" -ne 0 ]; then
                if command -v sudo >/dev/null 2>&1; then
                    SUDO="sudo"
                else
                    echo "WARNING: cannot write $DOCKER_DAEMON_FILE (not root, no sudo)." >&2
                    echo "         Ask an admin to add: {\"insecure-registries\": [\"$REGISTRY\"]}" >&2
                    echo "         then 'systemctl restart docker'. Continuing anyway..." >&2
                fi
            fi
            if [ -n "$SUDO" ] || [ "$(id -u)" -eq 0 ]; then
                $SUDO mkdir -p "$(dirname "$DOCKER_DAEMON_FILE")" || echo "WARNING: mkdir $(dirname "$DOCKER_DAEMON_FILE") failed; continuing." >&2
                if [ -f "$DOCKER_DAEMON_FILE" ]; then
                    if jq --arg reg "$REGISTRY" '. + {"insecure-registries": ((.["insecure-registries"] // []) + [$reg] | unique)}' \
                            "$DOCKER_DAEMON_FILE" 2>/dev/null | $SUDO tee "$DOCKER_DAEMON_FILE.tmp" >/dev/null; then
                        $SUDO mv "$DOCKER_DAEMON_FILE.tmp" "$DOCKER_DAEMON_FILE" \
                            || echo "WARNING: could not update $DOCKER_DAEMON_FILE; continuing." >&2
                        echo "Docker daemon.json updated. Restarting docker daemon to apply..."
                        DOCKER_DAEMON_CHANGED=1
                    else
                        echo "WARNING: $DOCKER_DAEMON_FILE is not valid JSON; left untouched." >&2
                        echo "         Add \"$REGISTRY\" to insecure-registries manually, then restart docker." >&2
                    fi
                else
                    if jq -n --arg reg "$REGISTRY" '{"insecure-registries": [$reg]}' 2>/dev/null | $SUDO tee "$DOCKER_DAEMON_FILE" >/dev/null; then
                        echo "Docker daemon.json created. Restarting docker daemon to apply..."
                        DOCKER_DAEMON_CHANGED=1
                    else
                        echo "WARNING: could not create $DOCKER_DAEMON_FILE; continuing." >&2
                    fi
                fi
            fi
        fi
        # A daemon.json change only takes effect after the daemon restarts.
        # Without the restart, `docker push` fails with:
        #   "http: server gave HTTP response to HTTPS client".
        if [ "$DOCKER_DAEMON_CHANGED" = "1" ]; then
            if [ -n "${SUDO:-}" ] || [ "$(id -u)" -eq 0 ]; then
                ${SUDO:-} systemctl restart docker 2>/dev/null \
                    || ${SUDO:-} service docker restart 2>/dev/null \
                    || echo "WARNING: could not restart docker automatically; run 'sudo systemctl restart docker' manually, then re-run this script." >&2
                # Give the daemon a moment to come back before pushing.
                for _ in $(seq 1 15); do
                    docker info >/dev/null 2>&1 && break
                    sleep 2
                done
            else
                echo "WARNING: docker config changed but daemon not restarted (no sudo)." >&2
                echo "         Run 'sudo systemctl restart docker' manually, then re-run this script." >&2
            fi
        fi
        # Final sanity check: the running daemon must report the registry as insecure.
        if docker info >/dev/null 2>&1; then
            if ! docker info 2>/dev/null | grep -q "$REGISTRY"; then
                echo "WARNING: running docker daemon does not list $REGISTRY as insecure." >&2
                echo "         Push will fail with 'server gave HTTP response to HTTPS client'." >&2
                echo "         Fix: ensure $DOCKER_DAEMON_FILE contains {\"insecure-registries\": [\"$REGISTRY\"]}," >&2
                echo "         then 'sudo systemctl restart docker' and re-run this script." >&2
            fi
        fi
    fi
fi

# --- build & push images (optional) ---
if [[ "$SKIP_IMAGES" == "1" ]]; then
    echo "=== Skipping image build/push (SKIP_IMAGES=1; assuming $REGISTRY already has :$IMAGE_TAG) ==="
elif command -v docker >/dev/null 2>&1; then
    echo "=== Building Naslos container images ==="
    make images REGISTRY="$REGISTRY" IMAGE_TAG="$IMAGE_TAG"

    echo "=== Pushing images to $REGISTRY ==="
    echo "(If this fails, ensure docker is configured for the registry and you are logged in.)"
    # Login to the HTTP registry (empty username, password from REGISTRY_HTTP_SECRET)
    if [ -n "$REGISTRY_HTTP_SECRET" ]; then
        echo "$REGISTRY_HTTP_SECRET" | docker login "$REGISTRY" --username "" --password-stdin 2>/dev/null || {
            echo "Retrying docker login with placeholder username '_' ..."
            echo "$REGISTRY_HTTP_SECRET" | docker login "$REGISTRY" --username "_" --password-stdin || true
        }
    fi
    make push-images REGISTRY="$REGISTRY" IMAGE_TAG="$IMAGE_TAG" || {
        echo "WARNING: image push failed; the VM may not be able to pull images." >&2
        echo "         If the images are already present in the registry, you can ignore this." >&2
    }
else
    echo "WARNING: docker not found; skipping image build/push." >&2
fi

# --- wipe local state for a clean reinstall (opt-in) ---
# WIPE_STATE=1 deletes the generated Talos PKI/machine config so the next
# section generates ONE fresh set. Use this only when you are about to wipe
# and reinstall the VM itself (fresh /dev/vda from ISO); otherwise the new
# PKI will orphan the already-installed node ("unknown authority" at
# bootstrap). Safe to combine with SKIP_* flags below.
if [[ "${WIPE_STATE:-0}" == "1" ]]; then
    echo "=== WIPE_STATE=1: removing generated Talos state ==="
    rm -f "$REPO_ROOT/bootstrap/vm/talosconfig" "$REPO_ROOT/bootstrap/vm/controlplane.yaml"
fi

# --- generate VM bootstrap config (only on fresh nodes) ---
# `make bootstrap-vm` regenerates all PKI; re-running it against an installed
# node orphans talosconfig (bootstrap then fails with "unknown authority").
# The deploy script therefore skips regeneration when talosconfig already
# exists — delete bootstrap/vm/talosconfig + controlplane.yaml explicitly if
# you really want to start over on a FRESH (wiped) node.
echo "=== Talos bootstrap config ==="
if [ -f "$REPO_ROOT/bootstrap/vm/talosconfig" ]; then
    echo "Reusing existing bootstrap/vm/talosconfig (node already installed)."
    echo "To regenerate PKI for a FRESH node, delete bootstrap/vm/talosconfig and re-run."
else
    echo "=== Generating Talos bootstrap config ==="
    make bootstrap-vm VM_IP="$VM_IP"
fi

# --- apply machine config to the running Talos node ---
echo "=== Applying machine configuration to $VM_IP ==="
export TALOSCONFIG="$TALOSCONFIG"
# Freshly-booted installer images accept --insecure; once installed, Talos
# requires authenticated apply-config. Try insecure first (installer mode),
# fall back to authenticated (installed mode). Either way, capture output so
# we can decide whether a reboot/install was triggered.
APPLY_OUT=""
if APPLY_OUT="$(talosctl apply-config --insecure --nodes "$VM_IP" --file "$CONTROLPLANE" 2>&1)"; then
    echo "$APPLY_OUT"
else
    echo "$APPLY_OUT" >&2
    # `certificate required` is the installed-node case: the insecure (no client
    # cert) apply is refused, so fall back to the authenticated one. `unknown
    # authority` appears when the node still carries a different PKI than the
    # talosconfig, which is what the fallback is for as well.
    if echo "$APPLY_OUT" | grep -qiE "connection refused|Unavailable|transport|certificate required|unknown authority"; then
        echo "Insecure apply failed (node likely already installed); retrying with authenticated apply-config..."
        if ! APPLY_OUT="$(talosctl apply-config --nodes "$VM_IP" --endpoints "$VM_IP" --file "$CONTROLPLANE" 2>&1)"; then
            echo "$APPLY_OUT" >&2
            echo "ERROR: talosctl apply-config failed; not attempting bootstrap." >&2
            exit 1
        fi
        echo "$APPLY_OUT"
    else
        echo "ERROR: talosctl apply-config failed; not attempting bootstrap." >&2
        exit 1
    fi
fi

# If the node did NOT reboot, it only reloaded config (already installed) and
# is ready for bootstrap right away. If it is (re)installing, apid goes away
# during install + reboot — wait for it to come back before bootstrapping.
if echo "$APPLY_OUT" | grep -qi "without a reboot"; then
    echo "Config applied without reboot; proceeding to bootstrap."
else
    echo "Install/reboot triggered; waiting for Talos API ($VM_IP:50000) to return..."
    echo "(A fresh install can take 10-20 min: installer image pull + install + reboot.)"
    API_BACK=0
    for i in $(seq 1 240); do
        if (echo > "/dev/tcp/$VM_IP/50000") >/dev/null 2>&1; then
            echo "Talos API is back (after ~$((i * 5))s)."
            API_BACK=1
            break
        fi
        if (( i % 12 == 0 )); then
            echo "  still waiting... ~$((i / 12)) min elapsed"
        fi
        sleep 5
    done
    if [ "$API_BACK" -ne 1 ]; then
        echo "WARNING: Talos API did not come back within 20 minutes." >&2
        echo "       The node is probably still installing — check the VM console." >&2
        echo "       Once the console shows the INSTALLED system (a talos-xxxx hostname and" >&2
        echo "       'etcd is waiting to join the cluster'), re-run this script WITHOUT" >&2
        echo "       WIPE_STATE (and with SKIP_IMAGES=1 to skip the rebuild):" >&2
        echo "         SKIP_IMAGES=1 ./scripts/deploy-vm.sh" >&2
        exit 1
    fi
    # Extra grace period: apid can accept TCP before it serves bootstrap RPCs.
    sleep 15
fi

# --- bootstrap etcd / Kubernetes (idempotent) ---
# bootstrap can only succeed once per cluster; if a previous run already
# bootstrapped etcd, the server returns AlreadyExists/already bootstrapped —
# treat that as success and continue to health/kubeconfig.
if [[ "$SKIP_BOOTSTRAP" == "1" ]]; then
    echo "=== Skipping bootstrap (SKIP_BOOTSTRAP=1) ==="
else
echo "=== Bootstrapping Kubernetes control plane ==="
BOOTSTRAP_OUT="$(talosctl bootstrap --nodes "$VM_IP" --endpoints "$VM_IP" 2>&1)" && BOOTSTRAP_RC=0 || BOOTSTRAP_RC=$?
echo "$BOOTSTRAP_OUT"
if [ "$BOOTSTRAP_RC" -ne 0 ]; then
    if echo "$BOOTSTRAP_OUT" | grep -qiE "already (exists|bootstrapped)|AlreadyExists"; then
        echo "Cluster already bootstrapped; continuing."
    elif echo "$BOOTSTRAP_OUT" | grep -qiE "connection refused|Unavailable|transport"; then
        echo "ERROR: Talos API not reachable for bootstrap." >&2
        echo "       The node is likely still installing/rebooting, or the install failed." >&2
        echo "       Check the VM console. Once it shows the installed system" >&2
        echo "       (talos-xxxx hostname + 'etcd is waiting to join the cluster'), re-run:" >&2
        echo "         SKIP_IMAGES=1 ./scripts/deploy-vm.sh" >&2
        echo "       (Do NOT use SKIP_BOOTSTRAP=1 here — bootstrap has not happened yet.)" >&2
        exit 1
    else
        echo "$BOOTSTRAP_OUT" >&2
        exit 1
    fi
fi
fi

# --- wait for Talos to become healthy ---
# NOTE: always pass --nodes/--endpoints explicitly. The generated talosconfig
# has no global endpoint set, so bare `talosctl health` fails with
# "failed to determine endpoints" — that error is about CLI flags, not the VM.
echo "=== Waiting for Talos node health ==="
talosctl --nodes "$VM_IP" --endpoints "$VM_IP" health || true

# --- wait for the CNI (AUDIT-M4: Cilium, applied as a Talos inline manifest) ---
# Flannel is disabled and Cilium now ships in the machine config, so the node
# has NO pod networking until Cilium's DaemonSet is running. Talos applies the
# inline manifest during bootstrap, but the workloads and the Helm install below
# will fail (DNS, Services) if we race it. Wait for the cilium DaemonSet to be
# ready before touching kubectl/helm.
echo "=== Waiting for Cilium (CNI) to become ready ==="
for i in $(seq 1 60); do
    ready="$(kubectl -n kube-system get ds cilium -o jsonpath='{.status.numberReady}' 2>/dev/null || true)"
    if [ "$ready" = "1" ]; then
        echo "Cilium is ready."
        break
    fi
    if [ "$i" -eq 60 ]; then
        echo "WARN: cilium not ready after ~5 min; continuing anyway." >&2
        echo "      Check: kubectl -n kube-system get pods -l k8s-app=cilium" >&2
    fi
    sleep 5
done

# --- retrieve Kubernetes credentials ---
echo "=== Fetching Kubernetes kubeconfig ==="
talosctl kubeconfig --nodes "$VM_IP" --endpoints "$VM_IP" -f "$HOME/.kube/config" || true

# --- deploy local-path-provisioner (works on single-node VM without a ZFS pool) ---
echo "=== Deploying local-path-provisioner ==="
# Pinned locally (bootstrap/local-path/local-path-storage.yaml, v0.0.26) instead
# of the mutable raw GitHub URL, so a fresh install needs no egress and the
# installer pack ships the same bytes.
kubectl apply -f "$REPO_ROOT/bootstrap/local-path/local-path-storage.yaml"

# Wait for the provisioner to become ready
kubectl wait --for=condition=ready pod -l app=local-path-provisioner -n local-path-storage --timeout=120s || true

# PodSecurity: the local-path helper pod uses hostPath volumes, which the
# default "baseline" PodSecurity admission forbids — PVC provisioning fails
# with `violates PodSecurity "baseline:latest": hostPath volumes` unless the
# provisioner's namespace is privileged.
kubectl label ns local-path-storage \
    pod-security.kubernetes.io/enforce=privileged \
    pod-security.kubernetes.io/enforce-version=latest --overwrite || true

# Make local-path the cluster default StorageClass so chart PVCs
# (openldap, authelia, ...) bind without an explicit storageClassName.
kubectl patch storageclass local-path \
    -p '{"metadata":{"annotations":{"storageclass.kubernetes.io/is-default-class":"true"}}}' \
    || echo "WARN: could not patch local-path as default StorageClass" >&2

# --- create and label the platform namespaces ---
# The chart's namespace.yaml also creates these (with the same PSA labels), but
# `naslos` must exist before the talosconfig Secret below, and pre-labelling
# keeps the PSA profile correct on the very first install. `--take-ownership` on
# the Helm targets adopts them into the release.
echo "=== Creating platform namespaces ==="
kubectl create namespace naslos --dry-run=client -o yaml | kubectl apply -f -
# PodSecurity (AUDIT-M6): `naslos` holds the authenticated services, but the API
# pod mounts hostPath volumes for the shares view and the Buddy receive store,
# which `baseline` forbids. It therefore enforces `privileged`, matching
# charts/naslos/templates/namespace.yaml; the separate naslos-privileged
# namespace holds the hostNetwork workloads.
kubectl label namespace naslos \
    pod-security.kubernetes.io/enforce=privileged \
    pod-security.kubernetes.io/enforce-version=latest --overwrite || true
# AUDIT-M6: the privileged namespace. agent mounts host devices and samba/nfs
# are hostNetwork, so this one needs `privileged`.
kubectl create namespace naslos-privileged --dry-run=client -o yaml | kubectl apply -f -
kubectl label namespace naslos-privileged \
    pod-security.kubernetes.io/enforce=privileged \
    pod-security.kubernetes.io/enforce-version=latest --overwrite || true
# Adopt the namespaces for Helm so `helm upgrade --install ... --create-namespace`
# doesn't fail with "invalid ownership metadata" on an already-existing ns.
for ns in naslos naslos-privileged; do
    kubectl label namespace "$ns" "app.kubernetes.io/managed-by=Helm" --overwrite 2>/dev/null \
        || kubectl label --overwrite namespace "$ns" "app.kubernetes.io/managed-by=Helm"
    kubectl annotate namespace "$ns" "meta.helm.sh/release-name=naslos" --overwrite 2>/dev/null || true
    kubectl annotate namespace "$ns" "meta.helm.sh/release-namespace=naslos" --overwrite 2>/dev/null || true
done

# --- create the talosconfig secret the API pod needs to manage the node ---
# The talos machinery client resolves its config via the TALOSCONFIG env var
# pointing at a mounted file; the CLI talosconfig ($TALOSCONFIG) has an empty
# `endpoints:` list (endpoints are normally passed via --endpoints on the
# CLI), so a pod-ready copy with endpoints filled in is generated here.
# NOTE: OpenLDAP (StatefulSet, Secrets, bootstrap Job, backup CronJob) is now
# owned by the Helm chart (charts/naslos/templates/openldap-*.yaml), so there is
# no generate-secrets.sh / standalone manifest step here. The chart's
# lookup-guarded Secrets preserve an existing install's credentials.
echo "=== Creating naslos-talosconfig secret for the API pod ==="
TALOSCONFIG_POD="$REPO_ROOT/bootstrap/vm/talosconfig-pod"
python3 - "$TALOSCONFIG" "$TALOSCONFIG_POD" "$VM_IP" <<'PYEOF'
import os
import sys
import yaml

src, dst, vm_ip = sys.argv[1:4]
with open(src) as f:
    cfg = yaml.safe_load(f)
ctx = cfg["contexts"][cfg["context"]]
ctx["endpoints"] = [vm_ip]
fd = os.open(dst, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
os.fchmod(fd, 0o600)
with os.fdopen(fd, "w") as f:
    yaml.safe_dump(cfg, f)
PYEOF
kubectl create secret generic naslos-talosconfig -n naslos \
    --from-file=talosconfig="$TALOSCONFIG_POD" \
    --dry-run=client -o yaml | kubectl apply -f -

# --- install Naslos Helm chart ---
# Every image the chart references needs the tag override, not just api/agent/ui:
# samba, nfs and terminal come from values-vm.yaml and the API's LDAP wait init
# container uses openldap.image, so a fresh tag suffix otherwise leaves them
# pulling a tag that no longer exists (ErrImagePull on a fresh install).
# A digest pin wins over a tag in the chart's image helper, so every
# `*.image.digest` in values-vm.yaml must be cleared here as well; clearing only
# virt.image.digest silently kept the other images on their pinned digests.
echo "=== Installing Naslos on the VM ==="
make install-vm VM_IP="$VM_IP" HELM_FLAGS="$HELM_FLAGS \
  --set api.image.repository=$REGISTRY/naslos-api \
  --set api.image.tag=$IMAGE_TAG \
  --set api.image.digest= \
  --set agent.image.repository=$REGISTRY/naslos-agent \
  --set agent.image.tag=$IMAGE_TAG \
  --set agent.image.digest= \
  --set ui.image.repository=$REGISTRY/naslos-ui \
  --set ui.image.tag=$IMAGE_TAG \
  --set ui.image.digest= \
  --set shares.smb.image.repository=$REGISTRY/naslos-samba \
  --set shares.smb.image.tag=$IMAGE_TAG \
  --set shares.smb.image.digest= \
  --set shares.nfs.image.repository=$REGISTRY/naslos-nfs \
  --set shares.nfs.image.tag=$IMAGE_TAG \
  --set shares.nfs.image.digest= \
  --set terminal.image.repository=$REGISTRY/naslos-terminal \
  --set terminal.image.tag=$IMAGE_TAG \
  --set terminal.image.digest= \
  --set virt.image.repository=$REGISTRY/naslos-vmd \
  --set virt.image.tag=$IMAGE_TAG \
  --set virt.image.digest= \
  --set files.image.repository=$REGISTRY/naslos-files \
  --set files.image.tag=$IMAGE_TAG \
  --set files.image.digest= \
  --set openldap.image=$REGISTRY/naslos-openldap:$IMAGE_TAG"

echo ""
echo "=== Deployment complete ==="
echo "UI: https://naslos.local (Traefik hostPort 80/443; no NodePort)."
echo "Watch progress with: kubectl get pods -n naslos -w"
echo "cert-manager + the OVH webhook were installed into the cert-manager namespace by make install-vm."