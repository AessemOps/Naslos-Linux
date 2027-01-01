.PHONY: all agent ui images push-images \
        buddyctl buddy-receiver-image \
        bootstrap bootstrap-vm dev-cluster crds \
        cert-manager cert-manager-crds cert-manager-webhook-ovh \
        local-path naslos-talosconfig install-vm-preflight \
        install install-vm install-pack uninstall clean

DOCKER := docker
TALOSCTL := talosctl
KUBECTL := kubectl
HELM := helm

# The node IP has no default: the VM overlay is for the single node, and a
# stale hard-coded address silently deploys (or waits on) the wrong host.
VM_IP ?=
VM_CONFIG_DIR := bootstrap/vm
REGISTRY ?= ghcr.io/aessemops
# Image tag defaults to the chart appVersion, not a stale literal.
IMAGE_TAG ?= $(shell awk '/^appVersion:/ {gsub(/"/, "", $$2); print $$2; exit}' charts/naslos/Chart.yaml)
# Kubernetes version baked into the generated machine config. Read from the
# pack pin (single source) so `talosctl gen config` on Talos 1.15 does not fall
# back to the 1.38.0 default and drift from the deployed cluster (v1.37.0).
KUBERNETES_VERSION ?= $(shell sed -n 's/^KUBERNETES_VERSION="\([^"]*\)".*/\1/p' scripts/build-install-pack.sh)
# Version of the install pack (defaults to the chart version when empty).
PACK_VERSION ?=
# Optional digest map for the install pack (FR-INSTALL-13): a JSON file
# {"api":"ghcr.io/aessemops/naslos-api@sha256:...", ...} (or `component=ref`
# lines). CI builds it from the images it pushed to GHCR; a local build leaves it
# empty and the pack keeps the tag placeholders. Supplying one is fail-closed.
IMAGE_DIGESTS_FILE ?=

# cert-manager + the OVH DNS-01 webhook (FR-APP-13/FR-DNS-05). OVH is not a
# cert-manager built-in solver, so it needs aureq/cert-manager-webhook-ovh. Both
# install into their own `cert-manager` namespace to stay outside the `naslos`
# default-deny network policies; the naslos chart grants the webhook read access
# to the domain credential Secrets in the apps namespace.
CERT_MANAGER_CHART_VERSION ?= v1.18.2
OVH_WEBHOOK_CHART_VERSION ?= 0.9.17
OVH_WEBHOOK_GROUP ?= ovh.naslos.local
CERT_MANAGER_NAMESPACE ?= cert-manager

API_IMAGE := $(REGISTRY)/naslos-api:$(IMAGE_TAG)
AGENT_IMAGE := $(REGISTRY)/naslos-agent:$(IMAGE_TAG)
UI_IMAGE := $(REGISTRY)/naslos-ui:$(IMAGE_TAG)
OPENLDAP_IMAGE := $(REGISTRY)/naslos-openldap:$(IMAGE_TAG)
SAMBA_IMAGE := $(REGISTRY)/naslos-samba:$(IMAGE_TAG)
NFS_IMAGE := $(REGISTRY)/naslos-nfs:$(IMAGE_TAG)
TERMINAL_IMAGE := $(REGISTRY)/naslos-terminal:$(IMAGE_TAG)
BUDDY_RECEIVER_IMAGE := $(REGISTRY)/naslos-buddy-receiver:$(IMAGE_TAG)
VMD_IMAGE := $(REGISTRY)/naslos-vmd:$(IMAGE_TAG)
FILES_IMAGE := $(REGISTRY)/naslos-files:$(IMAGE_TAG)

# Extra flags passed through to helm upgrade (e.g. image registry overrides).
HELM_FLAGS :=

# File/dir names: accept both the post-rename names (charts/naslos,
# naslos-vm.yaml, naslos.yaml) and the pre-rename ones, so the repo works
# either way (see the rename note in docs/deployment.md).
CHART_DIR := charts/naslos
VM_PATCH := $(if $(wildcard $(VM_CONFIG_DIR)/naslos-vm.yaml),$(VM_CONFIG_DIR)/naslos-vm.yaml)
SCHEMATIC := $(if $(wildcard bootstrap/schematic/naslos.yaml),bootstrap/schematic/naslos.yaml)

# Authelia's pod template never references our ConfigMap, so editing
# templates/authelia-config.yaml alone would not roll its StatefulSet (the
# running pod keeps the old portal path and access rules). Pass a checksum as a
# pod annotation so the pod template changes and Helm restarts it. Defined after
# CHART_DIR: with := the $(shell) runs immediately, so an earlier definition
# would hash an empty path and the flag would silently expand to nothing.
AUTHELIA_CONFIG_SHA := $(shell sha256sum $(CHART_DIR)/templates/authelia-config.yaml 2>/dev/null | cut -c1-64)
AUTHELIA_CONFIG_FLAG := $(if $(AUTHELIA_CONFIG_SHA),--set authelia.pod.annotations.checksum-config=$(AUTHELIA_CONFIG_SHA))

all: agent ui

agent:
	cargo build --manifest-path rust/Cargo.toml --release --package naslos-agent

ui:
	cd ui && npm install && npm run build

# Buddy Backup client: the sender an operator runs (docs/buddy-backup.md).
buddyctl:
	mkdir -p bin
	cd rust && cargo build --release -p naslos-api --bin buddyctl
	cp rust/target/release/buddyctl bin/buddyctl

# Build all Naslos container images locally.
images: api-image agent-image ui-image openldap-image samba-image nfs-image terminal-image buddy-receiver-image vmd-image files-image

api-image:
	$(DOCKER) build -t $(API_IMAGE) -f rust/api/Dockerfile .

agent-image:
	$(DOCKER) build -t $(AGENT_IMAGE) -f agent/Dockerfile.rust .

ui-image:
	$(DOCKER) build -t $(UI_IMAGE) -f ui/Dockerfile .

openldap-image:
	$(DOCKER) build -t $(OPENLDAP_IMAGE) -f openldap/image/Dockerfile openldap/image

samba-image:
	$(DOCKER) build -t $(SAMBA_IMAGE) -f samba/image/Dockerfile samba/image

nfs-image:
	$(DOCKER) build -t $(NFS_IMAGE) -f nfs/image/Dockerfile nfs/image

# The web terminal's exec target: a privileged shell container with the host
# mounted, because Talos has no shell of its own (spec FR-LOG-02).
terminal-image:
	$(DOCKER) build -t $(TERMINAL_IMAGE) -f terminal/image/Dockerfile terminal/image

# The standalone Buddy Backup receiver: a two-volume container that stores
# encrypted backups it cannot read (docs/buddy-backup.md).
buddy-receiver-image:
	$(DOCKER) build -t $(BUDDY_RECEIVER_IMAGE) --build-arg VERSION=$(IMAGE_TAG) -f rust/api/Dockerfile.receiver .

# The QEMU/KVM supervisor (spec FR-VMT, docs/virtual-machines.md): the
# privileged hostNetwork pod that runs and reconciles VMs on the node.
vmd-image:
	$(DOCKER) build -t $(VMD_IMAGE) -f vmd/Dockerfile .

files-image:
	$(DOCKER) build -t $(FILES_IMAGE) -f files/Dockerfile .

# Push all Naslos container images to REGISTRY (requires docker login / insecure-registry config for HTTP registries).
push-images: images
	$(DOCKER) push $(API_IMAGE)
	$(DOCKER) push $(AGENT_IMAGE)
	$(DOCKER) push $(UI_IMAGE)
	$(DOCKER) push $(OPENLDAP_IMAGE)
	$(DOCKER) push $(SAMBA_IMAGE)
	$(DOCKER) push $(NFS_IMAGE)
	$(DOCKER) push $(TERMINAL_IMAGE)
	$(DOCKER) push $(BUDDY_RECEIVER_IMAGE)
	$(DOCKER) push $(VMD_IMAGE)
	$(DOCKER) push $(FILES_IMAGE)

# Print the digests of the images built for IMAGE_TAG, for pinning them in
# values (NAS-022: a tag is mutable, a digest is not). This reads the local
# daemon, so it only works for the private VM registry; the GHCR release digests
# come from the push step (`docker buildx imagetools inspect`).
image-digests:
	@for image in $(API_IMAGE) $(AGENT_IMAGE) $(UI_IMAGE) $(OPENLDAP_IMAGE) \
	              $(SAMBA_IMAGE) $(NFS_IMAGE) $(TERMINAL_IMAGE) $(BUDDY_RECEIVER_IMAGE) \
	              $(VMD_IMAGE) $(FILES_IMAGE); do \
		digest=$$($(DOCKER) inspect --format '{{index .RepoDigests 0}}' $$image 2>/dev/null); \
		if [ -n "$$digest" ]; then echo "$$image -> $$digest"; \
		else echo "$$image -> (not pushed yet: push first, a digest only exists remotely)"; fi; \
	done

bootstrap:
	$(TALOSCTL) image factory schematic bundle \
		--schematic $(SCHEMATIC) \
		--output bootstrap/naslos-installer.tar

# Generate a single-node Talos control-plane config for the VM and merge the Naslos patch.
# Outputs: bootstrap/vm/controlplane.yaml, bootstrap/vm/talosconfig
# NOTE: `talosctl gen config --force` regenerates ALL PKI. Only run this on a
# fresh node. Re-running it against an already-installed node orphans the
# existing talosconfig (bootstrap then fails with "certificate signed by
# unknown authority"). If the node is already installed, keep the existing
# talosconfig and just re-apply (see scripts/deploy-vm.sh fallback).
# NOTE 1b: requires talosctl v1.15.0 (the config/install pin). `gen config`
# defaults its --kubernetes-version to 1.38.0 and its --install-image to the
# stock metal-installer, so --kubernetes-version is pinned explicitly below.
# NOTE 2: v1.15 `gen config` emits a stock UnattendedInstallConfig doc that
# is mutually exclusive with our machine.install block — it is stripped
# below so machine.install stays authoritative.
bootstrap-vm:
	@if [ -f $(VM_CONFIG_DIR)/talosconfig ] && [ -z "$(REGEN)" ]; then \
		echo "ERROR: $(VM_CONFIG_DIR)/talosconfig already exists."; \
		echo "Refusing to regenerate PKI (would orphan the installed node)."; \
		echo "To force regeneration on a FRESH node only: make bootstrap-vm REGEN=1"; \
		exit 1; \
	fi
	@mkdir -p $(VM_CONFIG_DIR)
	@# AUDIT-M4: splice the pinned Cilium manifest into the machine-config patch
	@# as a KubeInlineManifestConfig before generating, so a fresh install ships
	@# Cilium (flannel disabled, kube-proxy replaced) with no manual steps.
	@scripts/render-cilium.sh
	$(TALOSCTL) gen config naslos-vm \
		https://$(VM_IP):6443 \
		--output-types controlplane,talosconfig \
		--output $(VM_CONFIG_DIR) \
		--force \
		--with-docs=false \
		--with-examples=false \
		--kubernetes-version $(KUBERNETES_VERSION) \
		--config-patch @$(VM_PATCH)
	@echo "VM bootstrap config written to $(VM_CONFIG_DIR)/controlplane.yaml (UnattendedInstallConfig stripped, machine.install wins)"
	@python3 -c "import re,sys; p=sys.argv[1]; t=open(p).read(); d=re.split(r'(?m)^---\s*$$', t); open(p,'w').write('---'.join(x for x in d if 'kind: UnattendedInstallConfig' not in x))" $(VM_CONFIG_DIR)/controlplane.yaml
	@if grep -q "^kind: UnattendedInstallConfig" $(VM_CONFIG_DIR)/controlplane.yaml; then echo "ERROR: strip failed"; exit 1; fi
	@echo "talosconfig written to $(VM_CONFIG_DIR)/talosconfig"
	@echo "Next: boot the VM from the Talos ISO (Naslos schematic) and run:"
	@echo "  export TALOSCONFIG=$(VM_CONFIG_DIR)/talosconfig"
	@echo "  talosctl apply-config --insecure --nodes $(VM_IP) --file $(VM_CONFIG_DIR)/controlplane.yaml"
	@echo "  talosctl bootstrap --nodes $(VM_IP) --endpoints $(VM_IP)"

# Install Traefik and cert-manager CRDs (required before first Helm install).
# cert-manager itself is optional (apps.certManager.enabled): the SSL page gates
# on the CRDs being present, and an unset cert-manager leaves the rest working.
crds:
	$(HELM) repo add traefik https://traefik.github.io/charts --force-update
	$(HELM) repo update traefik
	$(HELM) show crds traefik/traefik | $(KUBECTL) apply --server-side --force-conflicts -f -
	$(HELM) repo add jetstack https://charts.jetstack.io --force-update
	$(HELM) repo update jetstack
	# cert-manager keeps its CRDs in templates/crds.yaml (not crds/), so
	# `helm show crds` is empty; render just that template with the CRDs enabled.
	$(HELM) template cert-manager jetstack/cert-manager --version v1.18.2 \
		--show-only templates/crds.yaml --set crds.enabled=true \
		| $(KUBECTL) apply --server-side --force-conflicts -f -

# Regenerate the cert-manager CRDs the install pack ships
# (bootstrap/cert-manager/crds.yaml -> manifests/cert-manager-crds.yaml), from
# the cert-manager chart vendored as a Naslos subchart. Offline, and the same
# render `make crds` applies. scripts/audit.sh fails when the committed file
# drifts from the pinned chart, so run this after bumping the subchart.
cert-manager-crds:
	{ printf '%s\n' \
		'# cert-manager CRDs, vendored into the install pack for the desktop installer.' \
		'#' \
		'# Provenance: rendered from the cert-manager chart vendored as a Naslos subchart' \
		'# (charts/naslos/charts/cert-manager-v1.18.2.tgz, upstream' \
		'# https://github.com/cert-manager/cert-manager, Apache-2.0; see CREDITS.md):' \
		'#' \
		'#   helm template cert-manager charts/naslos/charts/cert-manager-v1.18.2.tgz \' \
		'#     --namespace cert-manager --set crds.enabled=true \' \
		'#     --show-only templates/crds.yaml > bootstrap/cert-manager/crds.yaml' \
		'#' \
		'# Regenerate with `make cert-manager-crds`; scripts/audit.sh fails when this' \
		'# file drifts from the pinned chart. Hand edits are lost.' ; \
	  $(HELM) template cert-manager charts/naslos/charts/cert-manager-v1.18.2.tgz \
		--namespace cert-manager --set crds.enabled=true \
		--show-only templates/crds.yaml ; } > bootstrap/cert-manager/crds.yaml

# Install cert-manager and the OVH DNS-01 webhook, each as its own release in
# the `cert-manager` namespace. CRDs come from `make crds` (crds.enabled=false
# avoids a second, conflicting CRD install). The webhook's group name must match
# the `webhook.groupName` in rust/api/src/providers/builtin/ovh.yaml.
cert-manager:
	$(HELM) repo add jetstack https://charts.jetstack.io --force-update
	$(HELM) repo update jetstack
	$(HELM) upgrade --install cert-manager jetstack/cert-manager \
		-n $(CERT_MANAGER_NAMESPACE) --create-namespace \
		--version $(CERT_MANAGER_CHART_VERSION) \
		--set crds.enabled=false \
		--server-side=true \
		--force-conflicts

cert-manager-webhook-ovh:
	$(HELM) repo add cert-manager-webhook-ovh https://aureq.github.io/cert-manager-webhook-ovh --force-update
	$(HELM) repo update cert-manager-webhook-ovh
	$(HELM) upgrade --install cert-manager-webhook-ovh \
		cert-manager-webhook-ovh/cert-manager-webhook-ovh \
		-n $(CERT_MANAGER_NAMESPACE) \
		--version $(OVH_WEBHOOK_CHART_VERSION) \
		--set groupName=$(OVH_WEBHOOK_GROUP) \
		--set certManager.namespace=$(CERT_MANAGER_NAMESPACE) \
		--set certManager.serviceAccountName=cert-manager \
		--server-side=true \
		--force-conflicts

# Install Naslos Helm chart.
# --force-conflicts: Helm 4 applies server-side, and the namespaces are
# pre-created and PSA-labelled by deploy-vm.sh with kubectl; without this the
# install aborts with "conflict with kubectl-label ... pod-security.../enforce".
# --take-ownership: the OpenLDAP Secrets were previously created by
# openldap/generate-secrets.sh and the namespaces by deploy-vm.sh; adopt those
# existing resources into the release instead of failing on their missing Helm
# ownership metadata (their values are preserved by the chart's lookup guards).
install: crds
	$(HELM) dependency update $(CHART_DIR)
	# Offline schema: `helm dependency update` re-downloads the upstream Authelia
	# chart, whose values.schema.json references an external definitions URL that
	# Helm fetches at render time (a flaky, rate-limited endpoint). Re-inline the
	# committed definitions snapshot so lint/install/upgrade stay deterministic.
	python3 scripts/inline-authelia-schema.py \
		--chart $(CHART_DIR)/charts/authelia-0.11.22.tgz \
		--definitions-file scripts/data/authelia-0.11.22-definitions.json
	$(HELM) upgrade --install naslos $(CHART_DIR) -n naslos --create-namespace \
		--skip-crds \
		--server-side=true \
		--force-conflicts \
		--take-ownership \
		$(AUTHELIA_CONFIG_FLAG)

# Pinned local-path provisioner (R-068). OpenLDAP's default storageClassName is
# local-path and fresh nodes have no provisioner, so `make install-vm` installs
# the in-repo manifest and makes the class default. Idempotent.
local-path:
	$(KUBECTL) apply -f bootstrap/local-path/local-path-storage.yaml
	$(KUBECTL) wait --for=condition=ready pod -l app=local-path-provisioner -n local-path-storage --timeout=120s || true
	$(KUBECTL) label ns local-path-storage pod-security.kubernetes.io/enforce=privileged --overwrite || true
	$(KUBECTL) patch storageclass local-path -p '{"metadata":{"annotations":{"storageclass.kubernetes.io/is-default-class":"true"}}}' || true

# The API pod reads /var/run/secrets/talos.dev/config from this Secret; without
# it the API never becomes Ready (R-068). Built from bootstrap/vm/talosconfig
# with the node endpoint filled in, because the CLI config has no endpoints.
naslos-talosconfig:
	@test -n "$(VM_IP)" || { echo "ERROR: VM_IP is required (set VM_IP=<node-ip>)"; exit 1; }
	@test -f $(VM_CONFIG_DIR)/talosconfig || { echo "ERROR: $(VM_CONFIG_DIR)/talosconfig is missing; run 'make bootstrap-vm' first"; exit 1; }
	$(KUBECTL) create namespace naslos --dry-run=client -o yaml | $(KUBECTL) apply -f -
	@python3 -c 'import os,sys,yaml; src,dst,ip=sys.argv[1:4]; cfg=yaml.safe_load(open(src)); ctx=cfg["contexts"][cfg["context"]]; ctx["endpoints"]=[ip]; fd=os.open(dst,os.O_WRONLY|os.O_CREAT|os.O_TRUNC,0o600); os.fchmod(fd,0o600); f=os.fdopen(fd,"w"); f.write(yaml.safe_dump(cfg)); f.close()' $(VM_CONFIG_DIR)/talosconfig $(VM_CONFIG_DIR)/talosconfig-pod $(VM_IP)
	$(KUBECTL) create secret generic naslos-talosconfig -n naslos --from-file=talosconfig=$(VM_CONFIG_DIR)/talosconfig-pod --dry-run=client -o yaml | $(KUBECTL) apply -f -

# Fail clearly before the Helm upgrade if the prerequisites above did not land.
install-vm-preflight:
	@test -n "$(VM_IP)" || { echo "ERROR: VM_IP is required (set VM_IP=<node-ip>; there is no default)"; exit 1; }
	@$(KUBECTL) get storageclass local-path >/dev/null 2>&1 || { echo "ERROR: local-path StorageClass is missing (run 'make local-path')"; exit 1; }
	@$(KUBECTL) -n naslos get secret naslos-talosconfig >/dev/null 2>&1 || { echo "ERROR: naslos-talosconfig Secret is missing (run 'make naslos-talosconfig VM_IP=<node-ip>')"; exit 1; }

# Install Naslos on the single-node VM: Traefik on the node's 80/443 with
# Authelia forwardAuth (https://naslos.local), and every route authenticated.
# values-vm.yaml is the only profile; there is no unauthenticated posture to
# switch to or roll back into. cert-manager and the OVH webhook install first so
# a Domain's Issuer can be reconciled immediately.
install-vm: crds cert-manager cert-manager-webhook-ovh local-path naslos-talosconfig install-vm-preflight
	$(HELM) dependency update $(CHART_DIR)
	# Offline schema: `helm dependency update` re-downloads the upstream Authelia
	# chart, whose values.schema.json references an external definitions URL that
	# Helm fetches at render time (a flaky, rate-limited endpoint). Re-inline the
	# committed definitions snapshot so lint/install/upgrade stay deterministic.
	python3 scripts/inline-authelia-schema.py \
		--chart $(CHART_DIR)/charts/authelia-0.11.22.tgz \
		--definitions-file scripts/data/authelia-0.11.22-definitions.json
	# One-time migration: Authelia moved from a DaemonSet to a StatefulSet (the
	# API restarts it by deleting the deterministic pod naslos-authelia-0 for the
	# runtime SSO promotion). Remove the old DaemonSet before the upgrade so the
	# two never both mount the session PVC. No-op on a fresh install and after
	# the migration.
	-$(KUBECTL) -n naslos delete daemonset naslos-authelia --ignore-not-found
	# One-time migration: OpenLDAP moved from kubectl-applied manifests into the
	# chart, and its bootstrap Job is now a Helm hook. Delete any legacy
	# (non-Helm-owned) Job so the hook can create it; a finished Job is
	# harmless to remove (it has a 1h TTL anyway). No-op after the migration.
	-$(KUBECTL) -n naslos delete job naslos-openldap-bootstrap --ignore-not-found
	# One-time migration: the Prometheus/Alertmanager subchart was dropped
	# (2026-10-04). Helm deletes the subchart objects it owns, but the
	# alertmanager StatefulSet's volumeClaimTemplate PVC is not in the rendered
	# manifest and is left orphaned (a bound 2Gi local-path volume). Delete it;
	# no-op on a fresh install. See docs/monitoring.md.
	-$(KUBECTL) -n naslos delete pvc storage-naslos-alertmanager-0 --ignore-not-found
	# One-time migration: pre-0.6.0 API Deployments carry a rollingUpdate
	# block. The 0.6.0 chart uses strategy Recreate, and Kubernetes rejects an
	# object that specifies both; remove the stale block before the upgrade.
	# No-op when absent.
	-$(KUBECTL) -n naslos patch deployment naslos-api --type=json -p='[{"op":"remove","path":"/spec/strategy/rollingUpdate"}]'
	$(HELM) upgrade --install naslos $(CHART_DIR) -n naslos --create-namespace \
		-f $(CHART_DIR)/values.yaml \
		-f $(CHART_DIR)/values-vm.yaml \
		--skip-crds \
		--server-side=true \
		--force-conflicts \
		--take-ownership \
		$(AUTHELIA_CONFIG_FLAG) \
		$(HELM_FLAGS)

# Build the versioned install pack the desktop installer pins, downloads and
# embeds (FR-INSTALL; docs/installer-contract.md). Output:
# dist/naslos-install-pack-<PACK_VERSION>.tar.gz (+ .sha256).
#
# IMAGE_DIGESTS_FILE pins every chart image by digest (FR-INSTALL-13); it is the
# shape the release workflow builds from the pushed GHCR images. Local builds
# leave it empty. For GHCR the digests come from
# `docker buildx imagetools inspect ghcr.io/aessemops/naslos-<comp>:<version>`
# (the `image-digests` target above is `docker inspect`, private-registry
# oriented).
install-pack:
	scripts/render-installer-template.sh --check
	PACK_VERSION="$(PACK_VERSION)" IMAGE_DIGESTS_FILE="$(IMAGE_DIGESTS_FILE)" scripts/build-install-pack.sh

# Uninstall Naslos
uninstall:
	$(HELM) uninstall naslos -n naslos

dev-cluster:
	$(TALOSCTL) cluster create --name naslos-dev \
		--image factory.talos.dev/$(shell $(TALOSCTL) image factory schematic render \
			--schematic $(SCHEMATIC) | tail -1) \
		--workers 0

clean:
	rm -rf bin/ ui/dist ui/node_modules bootstrap/*.tar *.iso dist/
