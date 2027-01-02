#!/usr/bin/env bash
# Naslos audit sweep (see docs/AUDIT-2026-09-19-REPORT.md).
#
# Reproducible checks that are fast enough for a pre-PR run. Missing tools are
# reported as "skipped" rather than failing, so it runs anywhere. CI wires this
# into `.github/workflows/ci.yml`; run it by hand before pushing.
#
# Usage:  bash scripts/audit.sh
set -u

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
# Shared strict YAML loader for rendered charts (scripts/audit_yaml.py).
NASLOS_AUDIT_SCRIPTS="$root/scripts"
export NASLOS_AUDIT_SCRIPTS
# Importing the helper must not leave scripts/__pycache__/ in the tree.
PYTHONDONTWRITEBYTECODE=1
export PYTHONDONTWRITEBYTECODE
fails=0

run() {
  name=$1
  shift
  printf '\n== %s ==\n' "$name"
  if "$@"; then
    : # ok
  else
    fails=$((fails + 1))
    printf 'FAILED: %s\n' "$name"
  fi
}

skip() {
  printf '\n== %s ==\nskipped: %s\n' "$1" "$2"
}

have() { command -v "$1" >/dev/null 2>&1; }

# AUDIT-M4 regression guard: the LDAP bind password must reach Authelia as an
# env-pointed mounted Secret file, never inline in the authelia-config ConfigMap.
# This is the assertion the revision-38 attempt lacked: it would have failed on
# the missing AUTHELIA_AUTHENTICATION_BACKEND_LDAP_PASSWORD_FILE env var and on
# the additionalSecrets mount path not matching the env path.

# SEC-2026 hardening regression guard: the rendered chart must keep the
# strip-identity middleware on the API route, a narrow TRAEFIK_CIDR fallback,
# and a Secret-sourced buddy KEK (PF-M14).
check_security_rendering() {
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only --set buddy.enabled=true >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  python3 - "$f" <<'PY'
import base64, sys, yaml
import os as _os, sys as _sys; _sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
def find(kind, name):
    for d in docs:
        if d.get("kind") == kind and d["metadata"]["name"] == name:
            return d
    return None
assert find("ServiceAccount", "naslos-helm"), "Helm service account missing"
assert not find("Secret", "naslos-helm-token"), "static Helm token Secret must not be rendered (use TokenRequest)"
tr_role = find("Role", "naslos-api-helm-tokenrequest")
assert tr_role, "Helm TokenRequest Role missing"
assert any(
    "serviceaccounts/token" in r.get("resources", []) and "naslos-helm" in r.get("resourceNames", [])
    for r in tr_role["rules"]
), tr_role["rules"]
helm_role = find("Role", "naslos-helm-apps")
assert helm_role, "Helm apps Role missing"
groups = {g for r in helm_role["rules"] for g in r["apiGroups"]}
assert "traefik.io" not in groups, groups
assert "cert-manager.io" not in groups, groups
assert "rbac.authorization.k8s.io" not in groups, groups
api = find("IngressRoute", "naslos-api")
assert api, "naslos-api IngressRoute missing"
middlewares = [m["name"] for m in api["spec"]["routes"][0].get("middlewares", [])]
assert "strip-client-identity" in middlewares, middlewares
assert middlewares.index("strip-client-identity") < middlewares.index("forwardauth-authelia"), middlewares
assert api["spec"]["tls"]["options"]["name"] == "naslos-tls", api["spec"]["tls"]
tlsopt = find("TLSOption", "naslos-tls")
assert tlsopt, "TLSOption missing"
assert tlsopt["spec"]["minVersion"] == "VersionTLS12", tlsopt["spec"]
assert tlsopt["spec"].get("sniStrict") is True
dp = find("Deployment", "naslos-api")
env = {e["name"]: e for e in dp["spec"]["template"]["spec"]["containers"][0]["env"]}
assert env.get("TRAEFIK_CIDR", {}).get("value") == "10.244.0.0/16", env.get("TRAEFIK_CIDR")
assert env.get("HELM_SA_NAME", {}).get("value") == "naslos-helm", env.get("HELM_SA_NAME")
assert "naslos-app-1" in env.get("APPS_NAMESPACE_POOL", {}).get("value", ""), env.get("APPS_NAMESPACE_POOL")
for ns_name in ("naslos", "naslos-privileged"):
    # find() returns the first match; loop the docs for the namespace variant.
    matches = [d for d in docs if d.get("kind") == "NetworkPolicy" and d["metadata"]["name"] == "naslos-workload-egress" and d["metadata"]["namespace"] == ns_name]
    assert matches, f"workload egress missing in {ns_name}"
    assert any(
        any(t.get("namespaceSelector", {}).get("matchLabels", {}).get("naslos.local/apps") == "true" for t in rule.get("to", []))
        for rule in matches[0]["spec"]["egress"]
    ), f"app-namespace egress missing in {ns_name}"
# R-069: git/DDNS Internet egress is scoped to the API pod, never the
# namespace-wide policy (which also covers the privileged workload namespace).
for ns_name in ("naslos", "naslos-privileged"):
    policies = [d for d in docs if d.get("kind") == "NetworkPolicy"
                and d["metadata"]["name"] == "naslos-workload-egress"
                and d["metadata"]["namespace"] == ns_name]
    for policy in policies:
        ports = {p.get("port") for rule in policy["spec"]["egress"] for p in rule.get("ports", [])}
        assert 22 not in ports and 9418 not in ports and 80 not in ports, (ns_name, ports)
for policy_name, want_ports in {
    "naslos-api-git-egress": {22, 443, 9418},
    "naslos-api-ddns-egress": {53, 80, 443},
}.items():
    policy = find("NetworkPolicy", policy_name)
    assert policy, f"{policy_name} missing"
    assert policy["metadata"]["namespace"] == "naslos", policy["metadata"]
    assert policy["spec"]["podSelector"]["matchLabels"]["app.kubernetes.io/name"] == "naslos-api", policy["spec"]["podSelector"]
    ports = {p.get("port") for rule in policy["spec"]["egress"] for p in rule.get("ports", [])}
    assert want_ports <= ports, (policy_name, ports)
# FR-RAG-03: the AI egress policy is always rendered (no AI Helm toggle), allows
# public TCP 443, the chart nodeCIDR and Naslos app namespaces. The API env
# mirrors those allowlists for the connect-time resolver.
ai_policy = find("NetworkPolicy", "naslos-api-ai-egress")
assert ai_policy, "naslos-api-ai-egress NetworkPolicy missing"
assert ai_policy["metadata"]["namespace"] == "naslos", ai_policy["metadata"]
assert ai_policy["spec"]["podSelector"]["matchLabels"]["app.kubernetes.io/name"] == "naslos-api", ai_policy["spec"]["podSelector"]
ai_ports = {p.get("port") for rule in ai_policy["spec"]["egress"] for p in rule.get("ports", [])}
assert 443 in ai_ports, ai_ports
ai_cidrs = {
    t["ipBlock"]["cidr"]
    for rule in ai_policy["spec"]["egress"]
    for t in rule.get("to", [])
    if "ipBlock" in t
}
assert "0.0.0.0/0" in ai_cidrs, ai_cidrs
ai_private_cidrs = {
    c.strip()
    for c in env.get("AI_PRIVATE_CIDRS", {}).get("value", "").split(",")
    if c.strip()
}
assert ai_private_cidrs, env.get("AI_PRIVATE_CIDRS")
assert ai_private_cidrs <= ai_cidrs, (ai_private_cidrs, ai_cidrs)
ai_ns_peers = {
    t["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"]
    for rule in ai_policy["spec"]["egress"]
    for t in rule.get("to", [])
    if "namespaceSelector" in t
}
assert {"naslos-apps", "naslos-apps-priv"} <= ai_ns_peers, ai_ns_peers
assert "10.244.0.0/16" in env.get("AI_CLUSTER_CIDRS", {}).get("value", ""), env.get("AI_CLUSTER_CIDRS")
assert "10.96.0.0/12" in env.get("AI_CLUSTER_CIDRS", {}).get("value", ""), env.get("AI_CLUSTER_CIDRS")
assert "naslos-apps" in env.get("AI_APP_NAMESPACES", {}).get("value", ""), env.get("AI_APP_NAMESPACES")
assert env.get("AI_CLUSTER_DOMAIN", {}).get("value") == "cluster.local", env.get("AI_CLUSTER_DOMAIN")
ns = find("Namespace", "naslos-app-1")
assert ns, "per-app namespace missing"
assert ns["metadata"]["labels"]["pod-security.kubernetes.io/enforce"] == "baseline"
pns = find("Namespace", "naslos-app-p1")
assert pns, "privileged per-app namespace missing"
assert pns["metadata"]["labels"]["pod-security.kubernetes.io/enforce"] == "privileged"
assert find("ClusterRole", "naslos-helm-workloads"), "Helm workload ClusterRole missing"
assert find("ClusterRoleBinding", "naslos-api-datasets"), "API PV ClusterRoleBinding missing"
commit = env.get("SOURCES_OFFICIAL_COMMIT", {}).get("value", "")
# The official source may follow its channel branch (unpinned, product choice)
# or be pinned to an audited commit; a pin must always be a full hex SHA.
assert commit == "" or (len(commit) == 40 and all(c in "0123456789abcdef" for c in commit)), commit
assert "BUDDY_KEK" not in env, "BUDDY_KEK must be mounted as a file, not injected as an env var"
assert env.get("BUDDY_KEK_FILE", {}).get("value") == "/var/run/secrets/buddy-kek/kek", env.get("BUDDY_KEK_FILE")
assert "LDAP_BIND_PASS_FILE" in env, "the LDAP bind password must come from a file"
assert "LDAP_BIND_PASS" not in env, "the LDAP bind password must not be injected as env"
mounts = {m["name"] for m in dp["spec"]["template"]["spec"]["containers"][0].get("volumeMounts", [])}
assert "ldap-bind" in mounts, mounts
assert "buddy-kek" in mounts, mounts
assert "tmp" in mounts, mounts
volumes_by_name = {v["name"]: v for v in dp["spec"]["template"]["spec"].get("volumes", [])}
kek_vol = volumes_by_name.get("buddy-kek", {}).get("secret", {})
assert kek_vol.get("secretName") == "naslos-buddy-kek", kek_vol
assert kek_vol.get("optional") is True, kek_vol
assert kek_vol.get("defaultMode") == 0o440, kek_vol
assert dp["spec"]["template"]["spec"].get("securityContext", {}).get("fsGroup") == 65532, dp["spec"]["template"]["spec"].get("securityContext")
assert dp["spec"]["template"]["spec"]["containers"][0]["securityContext"]["readOnlyRootFilesystem"] is True
# R-012: the production overlay must not render the shared /var/mnt PV/PVC.
assert find("PersistentVolume", "naslos-datasets") is None, \
    "the production overlay must not expose the shared datasets root"
assert not [d for d in docs if d.get("kind") == "PersistentVolumeClaim" and d["metadata"]["name"] == "naslos-datasets"], \
    "the production overlay must not render the shared datasets claim"
# R-011: Traefik is namespaced, watches the release namespace and the app
# namespaces, and holds no ClusterRole/ClusterRoleBinding.
for ns_name in ("naslos", "naslos-apps", "naslos-apps-priv", "naslos-app-1", "naslos-app-p1"):
    role = [d for d in docs if d.get("kind") == "Role" and d["metadata"]["name"] == "naslos-traefik" and d["metadata"].get("namespace") == ns_name]
    assert role, f"namespaced Traefik Role missing in {ns_name}"
    assert any(
        "secrets" in rule.get("resources", []) for rule in role[0]["rules"]
    ), f"Traefik Role in {ns_name} lacks Secret access"
assert not [d for d in docs if d.get("kind") == "ClusterRole" and d["metadata"]["name"] == "naslos-traefik"], \
    "Traefik must not render a ClusterRole"
assert not [d for d in docs if d.get("kind") == "ClusterRoleBinding" and d["metadata"]["name"] == "naslos-traefik"], \
    "Traefik must not render a ClusterRoleBinding"
traefik = find("Deployment", "naslos-traefik")
assert traefik, "Traefik Deployment missing"
args = " ".join(traefik["spec"]["template"]["spec"]["containers"][0].get("args", []))
assert "--providers.kubernetescrd.namespaces=naslos,naslos-apps,naslos-apps-priv,naslos-app-1" in args.replace(" ", ""), \
    "Traefik must watch the release namespace (platform IngressRoutes) as well as the app namespaces: " + args
assert "--providers.kubernetesingress" not in args or "providers.kubernetesingress.namespaces" in args, args
# R-036: Authelia is hardened and mounts only the CA Secret, never the LDAP
# server key.
authelia = find("StatefulSet", "naslos-authelia")
assert authelia, "Authelia StatefulSet missing"
aut_spec = authelia["spec"]["template"]["spec"]
# The Authelia container stays non-root (asserted below). The pod-level flag is
# off only so the one-shot PVC ownership init container can run as root; that
# container is fixed to chown with CHOWN/DAC_OVERRIDE/FOWNER and a read-only
# root, and the service container keeps its own runAsNonRoot.
aut_pod_sc = aut_spec.get("securityContext", {})
assert aut_pod_sc.get("runAsUser") == 1000, aut_pod_sc
assert aut_pod_sc.get("runAsNonRoot") is False, aut_pod_sc
aut_init = {c["name"]: c for c in aut_spec.get("initContainers", [])}
chown = aut_init.get("fix-config-ownership")
assert chown, "the /config ownership init container is missing"
assert chown["securityContext"].get("runAsUser") == 0, chown["securityContext"]
assert set(chown["securityContext"].get("capabilities", {}).get("add", [])) == {
    "CHOWN", "DAC_OVERRIDE", "FOWNER"
}, chown["securityContext"]
assert chown["securityContext"].get("readOnlyRootFilesystem") is True, chown["securityContext"]
assert any(m["name"] == "authelia" for m in chown.get("volumeMounts", [])), chown
# Gotcha #16: Authelia fatals until slapd answers, so a best-effort wait-for-LDAP
# init container must render with the same non-root/no-capability posture (it
# runs as nobody, no mounts, a read-only root and RuntimeDefault seccomp), and
# the command must be a bounded probe that never blocks the portal when LDAP is
# genuinely down.
wait = aut_init.get("wait-for-ldap")
assert wait, "the Authelia wait-for-LDAP init container is missing"
wait_sc = wait.get("securityContext", {})
for key, value in {
    "allowPrivilegeEscalation": False,
    "readOnlyRootFilesystem": True,
    "runAsNonRoot": True,
}.items():
    assert wait_sc.get(key) is value, (key, wait_sc)
assert wait_sc.get("capabilities", {}).get("drop") == ["ALL"], wait_sc
assert wait_sc.get("seccompProfile", {}).get("type") == "RuntimeDefault", wait_sc
assert wait_sc.get("runAsUser") == 65534, wait_sc
assert not wait.get("volumeMounts"), wait.get("volumeMounts")
wait_cmd = " ".join(wait.get("command", []))
assert "636" in wait_cmd and "exit 0" in wait_cmd, wait_cmd
assert "naslos-openldap" in wait_cmd, wait_cmd
aut_ctr = aut_spec["containers"][0]
aut_sc = aut_ctr.get("securityContext", {})
for key, value in {
    "allowPrivilegeEscalation": False,
    "readOnlyRootFilesystem": True,
    "runAsNonRoot": True,
}.items():
    assert aut_sc.get(key) is value, (key, aut_sc)
assert aut_sc.get("capabilities", {}).get("drop") == ["ALL"], aut_sc
assert aut_sc.get("seccompProfile", {}).get("type") == "RuntimeDefault", aut_sc
aut_cert_volume = next(v for v in aut_spec["volumes"] if v["name"] == "certificates")
assert aut_cert_volume["secret"]["secretName"] == "naslos-openldap-ca", aut_cert_volume
ca_secret = find("Secret", "naslos-openldap-ca")
assert ca_secret and list(ca_secret.get("data", ca_secret.get("stringData", {}))) == ["ca.crt"], ca_secret
# A fresh install (no lookup) must render the server TLS Secret itself, with the
# same CA the CA-only Secret publishes; OpenLDAP, the API and the bootstrap hook
# all mount it, so its absence deadlocks the install.
def secret_values(s):
    if s.get("stringData"):
        return s["stringData"]
    return {k: base64.b64decode(v).decode() for k, v in (s.get("data") or {}).items()}
tls_secret = find("Secret", "naslos-openldap-tls")
assert tls_secret, "naslos-openldap-tls missing from a fresh-install render"
tls_data = secret_values(tls_secret)
assert sorted(tls_data) == ["ca.crt", "ldap.crt", "ldap.key"], sorted(tls_data)
assert tls_data["ca.crt"] == secret_values(ca_secret).get("ca.crt"), "LDAP TLS and CA Secrets disagree on the CA"
# B-1: a freshly generated TLS Secret records the cross-namespace FQDN SAN in
# an annotation, so a later upgrade can detect a pre-0.9.0 certificate that
# lacks the SAN (naslos-files LDAPS verification would fail silently).
fqdn_san = "naslos-openldap.naslos.svc.cluster.local"
tls_annotations = tls_secret.get("metadata", {}).get("annotations", {})
assert tls_annotations.get("naslos.local/fqdn-san") == fqdn_san, tls_annotations
# R-037: OpenLDAP receives its admin password as a file, and the backup Job is
# hardened and never mounts a service-account token.
sts = find("StatefulSet", "naslos-openldap")
sts_ctr = sts["spec"]["template"]["spec"]["containers"][0]
sts_env = {e["name"]: e for e in sts_ctr["env"]}
assert "LDAP_ADMIN_PASSWORD_FILE" in sts_env, sts_env
assert "LDAP_ADMIN_PASSWORD" not in sts_env, sts_env
sts_mounts = {m["name"] for m in sts_ctr.get("volumeMounts", [])}
assert "admin-password" in sts_mounts, sts_mounts
backup = find("CronJob", "naslos-openldap-backup")
backup_pod = backup["spec"]["jobTemplate"]["spec"]["template"]["spec"]
assert backup_pod.get("automountServiceAccountToken") is False, backup_pod
assert backup_pod.get("securityContext", {}).get("runAsNonRoot") is True, backup_pod
backup_ctr = backup_pod["containers"][0]
for key, value in {
    "allowPrivilegeEscalation": False,
    "readOnlyRootFilesystem": True,
    "runAsNonRoot": True,
}.items():
    assert backup_ctr["securityContext"].get(key) is value, (key, backup_ctr["securityContext"])
assert backup_ctr["securityContext"]["capabilities"]["drop"] == ["ALL"], backup_ctr["securityContext"]
assert backup_ctr.get("resources", {}).get("limits"), backup_ctr
# R-070: the state and backup claims survive `helm uninstall`.
for pvc_name in ("naslos-shares-config", "naslos-openldap-backups"):
    pvc = find("PersistentVolumeClaim", pvc_name)
    assert pvc, f"{pvc_name} PVC missing"
    assert pvc["metadata"].get("annotations", {}).get("helm.sh/resource-policy") == "keep", \
        f"{pvc_name} must be kept on uninstall"
# R-030 chart: the upgrader admission policy pins image, entrypoint, args, env,
# volumes and securityContext. The arg allowlist is checked exhaustively in
# check_system_upgrade_render (C-1a); here it only has to be present.
vap = find("ValidatingAdmissionPolicy", "naslos-upgrader-guard")
assert vap, "upgrader ValidatingAdmissionPolicy missing"
expressions = " ".join(v["expression"] for v in vap["spec"]["validations"])
for fragment in (
    "naslos-upgrade",
    "pack-sig-url",
    "pack-pubkey",
    "pack-file",
    "NASLOS_NAMESPACE",
    "hostPath",
    "/var/lib/naslos",
    "runAsUser == 65532",
    "readOnlyRootFilesystem == true",
    "drop.exists(cap, cap == 'ALL')",
):
    assert fragment in expressions, f"upgrader policy is missing {fragment!r}"
# The upgrader path itself grants no exec: the API's operation Role is
# jobs/pods/log/configmap only, and no rule attached to the upgrader identity
# names pods/exec (the web terminal has its own dedicated Role).
api_system = find("Role", "naslos-api-system")
assert api_system, "API system Role missing"
for rule in api_system["rules"]:
    assert "pods/exec" not in rule.get("resources", []), rule
for doc in docs:
    if doc.get("kind") in ("Role", "ClusterRole") and "upgrader" in doc["metadata"]["name"]:
        for rule in doc.get("rules", []):
            assert "pods/exec" not in rule.get("resources", []), doc["metadata"]["name"]
secret = find("Secret", "naslos-buddy-kek")
assert secret, "generated buddy KEK Secret missing"
raw = base64.b64decode(secret["data"]["kek"])
assert len(base64.b64decode(raw)) == 32, "buddy KEK must be 32 bytes"
headers = find("Middleware", "security-headers")
csp = headers["spec"]["headers"].get("contentSecurityPolicy", "")
assert "default-src 'self'" in csp and "frame-ancestors 'none'" in csp, csp
# B-9: FilePreviewModal plays audio/video and previews PDFs from blob: URLs,
# which CSP3 blocks unless media-src/frame-src also allow blob:.
assert "object-src 'none'" in csp and "frame-ancestors 'none'" in csp, csp
assert "media-src 'self' blob:" in csp, csp
assert "frame-src 'self' blob:" in csp, csp
assert "connect-src 'self' wss://" in csp, csp
# WP-2E: API rate-limit middleware is rendered and attached to public/API IngressRoutes.
rl = find("Middleware", "naslos-rate-limit")
assert rl and rl["spec"].get("rateLimit", {}).get("average", 0) > 0, rl
for route_name in ("naslos-api", "naslos-mcp"):
    ir = find("IngressRoute", route_name)
    assert ir, f"IngressRoute/{route_name} missing"
    mws = [m["name"] for r in ir["spec"]["routes"] for m in r.get("middlewares", [])]
    assert "naslos-rate-limit" in mws, (route_name, mws)
# WP-2E: Cilium restart RBAC is a kube-system Role/RoleBinding, never a ClusterRole.
assert not find("ClusterRole", "naslos-api-cilium-restart"), \
    "naslos-api-cilium-restart must not be a ClusterRole"
assert not find("ClusterRoleBinding", "naslos-api-cilium-restart"), \
    "naslos-api-cilium-restart must not be a ClusterRoleBinding"
cilium_role = [
    d for d in docs
    if d.get("kind") == "Role"
    and d["metadata"]["name"] == "naslos-api-cilium-restart"
    and d["metadata"].get("namespace") == "kube-system"
]
assert cilium_role, "namespaced naslos-api-cilium-restart Role missing in kube-system"
# WP-2E: naslos-api-ingress narrows workload-namespace access strictly to naslos-terminal.
api_np = find("NetworkPolicy", "naslos-api-ingress")
assert api_np, "NetworkPolicy/naslos-api-ingress missing"
wns_peers = [
    p for rule in api_np["spec"]["ingress"]
    for p in rule.get("from", [])
    if p.get("namespaceSelector", {}).get("matchLabels", {}).get("kubernetes.io/metadata.name") == "naslos-privileged"
]
assert wns_peers, "naslos-api-ingress missing naslos-privileged rule"
for peer in wns_peers:
    assert peer.get("podSelector", {}).get("matchLabels", {}).get("app.kubernetes.io/name") == "naslos-terminal", peer
priv = find("NetworkPolicy", "naslos-apps-priv-allow")
ipblock = [r for r in priv["spec"]["egress"] if "ipBlock" in r["to"][0]][0]["to"][0]["ipBlock"]
assert "169.254.0.0/16" in ipblock.get("except", []), ipblock
assert "100.64.0.0/10" in ipblock.get("except", []), ipblock
ui_doc = find("Deployment", "naslos-ui")
ui_pod = ui_doc["spec"]["template"]["spec"]
assert ui_pod["securityContext"]["seccompProfile"]["type"] == "RuntimeDefault"
# C-5: both UI containers are hardened; nginx gets a read-only rootfs with a
# writable /tmp emptyDir for its pid/temp files.
ui_ctr = next(c for c in ui_pod["containers"] if c["name"] == "ui")
ui_sc = ui_ctr.get("securityContext", {})
for key, value in {
    "allowPrivilegeEscalation": False,
    "readOnlyRootFilesystem": True,
    "runAsNonRoot": True,
    "runAsUser": 101,
}.items():
    assert ui_sc.get(key) is value, ("ui", key, ui_sc)
assert ui_sc.get("capabilities", {}).get("drop") == ["ALL"], ui_sc
assert ui_sc.get("seccompProfile", {}).get("type") == "RuntimeDefault", ui_sc
assert any(
    m.get("name") == "tmp" and m.get("mountPath") == "/tmp"
    for m in ui_ctr.get("volumeMounts", [])
), ui_ctr.get("volumeMounts")
assert any(
    v.get("name") == "tmp" and "emptyDir" in v
    for v in ui_pod.get("volumes", [])
), ui_pod.get("volumes")
ui_init = next(c for c in ui_pod.get("initContainers", []) if c["name"] == "wait-for-api")
ui_init_sc = ui_init.get("securityContext", {})
for key, value in {
    "allowPrivilegeEscalation": False,
    "readOnlyRootFilesystem": True,
    "runAsNonRoot": True,
    "runAsUser": 101,
}.items():
    assert ui_init_sc.get(key) is value, ("wait-for-api", key, ui_init_sc)
assert ui_init_sc.get("capabilities", {}).get("drop") == ["ALL"], ui_init_sc
assert ui_init_sc.get("seccompProfile", {}).get("type") == "RuntimeDefault", ui_init_sc
for kind, name in [
    ("Deployment", "naslos-ui"),
    ("DaemonSet", "naslos-agent"),
    ("StatefulSet", "naslos-openldap"),
    ("DaemonSet", "naslos-samba"),
    ("DaemonSet", "naslos-nfs"),
    ("Deployment", "naslos-files"),
]:
    doc = find(kind, name)
    assert doc, f"{kind}/{name} missing"
    if doc["spec"]["template"]["spec"].get("automountServiceAccountToken") is not False:
        raise AssertionError(f"{kind}/{name} automounts a service-account token")
# R-038: Samba/NFS keep root only for their datastore work, with no inherited
# capabilities, no privilege escalation, seccomp and a read-only root.
for name in ("naslos-samba", "naslos-nfs"):
    ds = find("DaemonSet", name)
    ctr = ds["spec"]["template"]["spec"]["containers"][0]
    sc = ctr.get("securityContext", {})
    assert sc.get("allowPrivilegeEscalation") is False, (name, sc)
    assert sc.get("readOnlyRootFilesystem") is True, (name, sc)
    assert sc.get("seccompProfile", {}).get("type") == "RuntimeDefault", (name, sc)
    assert sc.get("capabilities", {}).get("drop") == ["ALL"], (name, sc)
    assert "SYS_ADMIN" not in sc.get("capabilities", {}).get("add", []), (name, sc)
    mounts = {m["mountPath"] for m in ctr.get("volumeMounts", [])}
    assert "/tmp" in mounts, (name, mounts)
    if name == "naslos-samba":
        assert "/etc/avahi" in mounts, (name, mounts)
# FR-FILE-01: the file broker is a root pod-network Service in the privileged
# namespace, read-only rootfs, minimal caps (incl. LINUX_IMMUTABLE), /var/mnt
# RW HostToContainer, ingress from the API pod only, egress has no Internet.
files = find("Deployment", "naslos-files")
assert files, "naslos-files Deployment missing"
assert files["metadata"].get("namespace") == "naslos-privileged", files["metadata"]
files_pod = files["spec"]["template"]["spec"]
assert files_pod.get("hostNetwork") is False, files_pod
assert files_pod.get("hostPID") is False and files_pod.get("hostIPC") is False, files_pod
assert files_pod.get("automountServiceAccountToken") is False, files_pod
files_ctr = files_pod["containers"][0]
files_sc = files_ctr.get("securityContext", {})
assert files_sc.get("readOnlyRootFilesystem") is True, files_sc
assert files_sc.get("allowPrivilegeEscalation") is False, files_sc
assert files_sc.get("runAsUser") == 0, files_sc
caps = files_sc.get("capabilities", {})
assert caps.get("drop") == ["ALL"], caps
added = set(caps.get("add", []))
assert "LINUX_IMMUTABLE" in added, caps
assert "SYS_ADMIN" not in added and "NET_ADMIN" not in added, caps
files_mounts = {m["name"]: m for m in files_ctr.get("volumeMounts", [])}
assert "host-var-mnt" in files_mounts, files_mounts
assert files_mounts["host-var-mnt"]["mountPath"] == "/var/mnt", files_mounts
assert files_mounts["host-var-mnt"].get("mountPropagation") == "HostToContainer", files_mounts
files_vols = {v["name"]: v for v in files_pod.get("volumes", [])}
assert files_vols["host-var-mnt"]["hostPath"]["path"] == "/var/mnt", files_vols
files_svc = find("Service", "naslos-files")
assert files_svc and files_svc["spec"]["type"] == "ClusterIP", files_svc
# FR-RAG-08/10/12: unprivileged extractor sidecar from the same image, no data
# mounts, dropped caps, non-root, CPU/memory limits, shared socket only.
extractors = [c for c in files_pod["containers"] if c.get("name") == "extractor"]
assert len(extractors) == 1, [c.get("name") for c in files_pod["containers"]]
extractor = extractors[0]
assert extractor.get("image") == files_ctr.get("image"), extractor.get("image")
assert "--extract-server" in extractor.get("command", []), extractor.get("command")
esc = extractor.get("securityContext", {})
assert esc.get("runAsNonRoot") is True, esc
assert esc.get("runAsUser") not in (None, 0), esc
assert esc.get("allowPrivilegeEscalation") is False, esc
assert esc.get("readOnlyRootFilesystem") is True, esc
assert esc.get("capabilities", {}).get("drop") == ["ALL"], esc
assert esc.get("seccompProfile", {}).get("type") == "RuntimeDefault", esc
assert not esc.get("capabilities", {}).get("add"), esc
emounts = {m["name"]: m for m in extractor.get("volumeMounts", [])}
assert "host-var-mnt" not in emounts, emounts
assert set(emounts) == {"extract-sock", "extract-tmp"}, emounts
assert all(m.get("mountPath", "").startswith(("/run/naslos-extract", "/tmp")) for m in emounts.values()), emounts
assert "extract-sock" in files_mounts, files_mounts
assert files_mounts["extract-sock"]["mountPath"] == "/run/naslos-extract", files_mounts
files_env = {e["name"]: e for e in files_ctr.get("env", [])}
assert files_env.get("EXTRACTOR_SOCKET", {}).get("value") == "/run/naslos-extract/extract.sock", files_env.get("EXTRACTOR_SOCKET")
assert "resources" in extractor and extractor["resources"].get("limits"), extractor.get("resources")
assert extractor["resources"]["limits"].get("cpu") and extractor["resources"]["limits"].get("memory"), extractor["resources"]
assert any(v.get("name") == "extract-sock" for v in files_vols.values()), files_vols
assert any(v.get("name") == "extract-tmp" for v in files_vols.values()), files_vols
assert [p["port"] for p in files_svc["spec"]["ports"]] == [9092], files_svc["spec"]["ports"]
files_np = find("NetworkPolicy", "naslos-files-ingress")
assert files_np, "naslos-files-ingress NetworkPolicy missing"
np_ingress = files_np["spec"]["ingress"]
assert len(np_ingress) == 1, np_ingress
peers = np_ingress[0].get("from", [])
api_peers = [p for p in peers if p.get("podSelector", {}).get("matchLabels", {}).get("app.kubernetes.io/name") == "naslos-api"]
assert len(api_peers) == 1, peers
assert all(p.get("ipBlock", {}).get("cidr") != "0.0.0.0/0" for p in peers), peers
files_eg = find("NetworkPolicy", "naslos-files-egress")
assert files_eg and "Egress" in files_eg["spec"]["policyTypes"], files_eg
for rule in files_eg["spec"].get("egress", []):
    for target in rule.get("to", []):
        cidr = target.get("ipBlock", {}).get("cidr", "")
        assert cidr not in ("0.0.0.0/0", "::/0"), "files must have no Internet egress"
        assert "podSelector" in target and target.get("podSelector", {}).get("matchLabels", {}).get("app.kubernetes.io/name") != "naslos-api" or "ipBlock" in target, rule
# Files broker token/TLS Secrets exist in both namespaces (API and broker).
for secret_name, namespaces in [
    ("naslos-files", {"naslos-privileged", "naslos"}),
    ("naslos-files-tls", {"naslos-privileged"}),
    ("naslos-files-tls-ca", {"naslos"}),
    ("naslos-files-ldap", {"naslos-privileged"}),
]:
    got = {d["metadata"].get("namespace") for d in docs if d.get("kind") == "Secret" and d["metadata"]["name"] == secret_name}
    assert got == namespaces, (secret_name, got)
for env_name in ("FILES_BASE_URL", "FILES_TOKEN", "FILES_CA_FILE"):
    assert env_name in env, f"the API deployment must wire {env_name}"
# The broker's LDAP credential comes from a file, never an env literal; its
# workload-namespace copy of the password+CA must exist and the host must be
# the cross-namespace FQDN whose SAN is in the OpenLDAP certificate.
files_env = {e["name"]: e for e in files_ctr.get("env", [])}
assert "LDAP_BIND_PASS_FILE" in files_env and "LDAP_BIND_PASS" not in files_env, files_env
assert files_env["LDAP_HOST"]["value"].endswith(".svc.cluster.local"), files_env["LDAP_HOST"]
# C-2: the files broker uses the read-only Authelia bind account, never the
# write-capable cn=naslos-service bind.
assert files_env["LDAP_BIND_DN"]["value"] == "cn=authelia-service,ou=services,dc=naslos,dc=local", \
    files_env["LDAP_BIND_DN"]
assert files_env["LDAP_BIND_PASS_FILE"]["value"] == "/var/run/secrets/ldap/authelia-password", \
    files_env["LDAP_BIND_PASS_FILE"]
ldap_secret = [d for d in docs if d.get("kind") == "Secret" and d["metadata"]["name"] == "naslos-files-ldap" and d["metadata"].get("namespace") == "naslos-privileged"]
assert ldap_secret, "naslos-files-ldap Secret missing in naslos-privileged"
ldap_data = ldap_secret[0].get("stringData") or ldap_secret[0].get("data") or {}
assert "authelia-password" in ldap_data and "ca.crt" in ldap_data, ldap_data.keys()
assert "service-password" not in ldap_data, "naslos-files-ldap must not carry the write-capable service-password"
assert any(v.get("name") == "files-ldap" for v in files_vols.values()), files_vols
files_ldap_items = {
    i.get("key"): i.get("path")
    for i in files_vols["files-ldap"].get("secret", {}).get("items", [])
}
assert files_ldap_items.get("authelia-password") == "authelia-password", files_ldap_items
assert "service-password" not in files_ldap_items, files_ldap_items
# The shared privileged-namespace egress policy must exclude naslos-files so
# the broker's dedicated DNS+LDAP-only policy is the effective egress bound.
for ns_name in ("naslos", "naslos-privileged"):
    wingress = [d for d in docs if d.get("kind") == "NetworkPolicy" and d.get("metadata", {}).get("namespace") == ns_name and d.get("metadata", {}).get("name") == "naslos-workload-egress"]
    assert wingress, f"workload egress missing in {ns_name}"
    sel = wingress[0]["spec"]["podSelector"]
    assert any(
        e.get("key") == "app.kubernetes.io/name" and e.get("operator") == "NotIn" and "naslos-files" in e.get("values", [])
        for e in sel.get("matchExpressions", [])
    ), (ns_name, sel)
    cilium_host = [d for d in docs if d.get("kind") == "CiliumNetworkPolicy" and d.get("metadata", {}).get("namespace") == ns_name and d.get("metadata", {}).get("name") == "naslos-allow-host"]
    assert cilium_host, f"Cilium allow-host policy missing in {ns_name}"
    csel = cilium_host[0]["spec"]["endpointSelector"]
    assert any(
        e.get("key") == "app.kubernetes.io/name" and e.get("operator") == "NotIn" and "naslos-files" in e.get("values", [])
        for e in csel.get("matchExpressions", [])
    ), (ns_name, csel)
# The openldap ingress policy admits the files broker for identity resolution.
for d in docs:
    if d.get("kind") == "NetworkPolicy" and d["metadata"]["name"] == "naslos-openldap-ingress":
        raw = yaml.safe_dump(d)
        assert "naslos-files" in raw, "OpenLDAP ingress must allow the files broker"
# R-034 chart side: vmd keeps hostNetwork (NAT forwards) but no host PID/IPC,
# no service-account token and no VNC port in any Service or containerPort.
vmd = find("Deployment", "naslos-vmd")
vmd_pod = vmd["spec"]["template"]["spec"]
assert vmd_pod.get("hostNetwork") is True, vmd_pod
assert vmd_pod.get("hostPID") is False and vmd_pod.get("hostIPC") is False, vmd_pod
assert vmd_pod.get("automountServiceAccountToken") is False, vmd_pod
vmd_ctr = vmd_pod["containers"][0]
assert not [p for p in vmd_ctr.get("ports", []) if 5900 <= int(p.get("containerPort", 0)) <= 5915], vmd_ctr
vmd_svc = find("Service", "naslos-vmd")
assert [p["port"] for p in vmd_svc["spec"]["ports"]] == [9091], vmd_svc["spec"]["ports"]
PY
  py_status=$?
  rm -f "$f"
  return $py_status
}

# SEC-2026-G1/G4/G8 guard: no unverified CLI download, no disabled SSH host-key
# check, no npm lockfile deletion, and the history secret scan uses its own
# config (bootstrap/vm must not be allowlisted there).
check_all_off_volumes() {
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" \
    --set api.sharesConfig.enabled=false \
    --set api.talosConfigSecret= \
    --set api.ldapCA.secretName= \
    --set api.datasetsHostPath= \
    --set agent.tls.enabled=false \
    --set buddy.enabled=false \
    --show-only templates/api-deployment.yaml >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  python3 - "$f" <<'PY'
import sys, yaml
import os as _os, sys as _sys; _sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
dp = next((d for d in docs if d.get("kind") == "Deployment"), None)
assert dp, "no API Deployment rendered"
spec = dp["spec"]["template"]["spec"]
volumes = {v["name"] for v in spec.get("volumes", [])}
for container in spec.get("containers", []) + spec.get("initContainers", []):
    for mount in container.get("volumeMounts", []):
        assert mount["name"] in volumes, (
            f'{container["name"]} mounts missing volume {mount["name"]}'
        )
# LDAP_BIND_PASS_FILE and HELM_*_HOME=/tmp are unconditional, so both mounts
# must exist even with every optional feature off.
for required in ("ldap-bind", "tmp"):
    assert required in volumes, f"unconditional volume {required} missing"
# The audit sink must still have a writable path with the state volume off
# (the rootfs is read-only); the chart backs AUDIT_DIR with an emptyDir.
env = {e["name"]: e for e in spec["containers"][0].get("env", [])}
assert "AUDIT_DIR" in env, "AUDIT_DIR env missing"
# PF-M14 must not regress into a Helm gate: the sender KEK feeds the API via
# a mounted Secret file even with buddy.enabled=false, because the installer
# profile ships it false while Buddy send / DR still need the key (only the
# Secret is feature-gated).
assert "BUDDY_KEK" not in env, "BUDDY_KEK must not be injected as an env var"
assert env.get("BUDDY_KEK_FILE", {}).get("value") == "/var/run/secrets/buddy-kek/kek", (
    "BUDDY_KEK_FILE must be wired even with buddy.enabled=false"
)
kek_vol = next(
    (v.get("secret", {}) for v in spec.get("volumes", []) if v.get("name") == "buddy-kek"),
    {},
)
assert kek_vol.get("secretName", "").endswith("naslos-buddy-kek"), (
    "buddy-kek volume must point at the KEK Secret even with buddy.enabled=false"
)
assert kek_vol.get("optional") is True, "buddy-kek Secret volume must be optional"
audit_mounts = [
    m for c in spec.get("containers", [])
    for m in c.get("volumeMounts", []) if m["name"] == "audit"
]
assert any(m["mountPath"] == env["AUDIT_DIR"]["value"] for m in audit_mounts), (
    "AUDIT_DIR is not backed by the audit volume"
)
PY
  rm -f "$f"
}

# C-1/C-2: the installer profile disables Buddy receive and must still get the
# KEK Secret (PF-M14), and disabling files must drop the workload-namespace LDAP
# credential Secret (C-2 gating).
check_installer_profile_secrets() {
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" \
    -f "$root/charts/naslos/values-installer.yaml" >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  if ! python3 - "$f" <<'PY'
import sys
import os as _os, sys as _sys; _sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
secrets = {d["metadata"]["name"] for d in docs if d.get("kind") == "Secret"}
assert "naslos-buddy-kek" in secrets, (
    "C-1: naslos-buddy-kek must render even when buddy.enabled=false (installer profile)"
)
PY
  then
    rm -f "$f"
    return 1
  fi
  rm -f "$f"
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only \
    --set files.enabled=false >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  if ! python3 - "$f" <<'PY'
import sys
import os as _os, sys as _sys; _sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
ldap = [d for d in docs if d.get("kind") == "Secret" and d["metadata"]["name"] == "naslos-files-ldap"]
assert not ldap, "C-2: naslos-files-ldap must not render when files.enabled=false"
PY
  then
    rm -f "$f"
    return 1
  fi
  rm -f "$f"
}

# B-1: the existing TLS Secret validation must inspect the DER SAN, not just the
# annotation, so valid 0.9.0/0.9.1 certs upgrade while pre-0.9.0 certs without
# the files FQDN fail closed (with an explicit legacy opt-out).
check_openldap_tls_san_guard() {
  d=$(mktemp -d) || return 1
  mkdir -p "$d/templates"
  cat >"$d/Chart.yaml" <<'EOF'
apiVersion: v2
name: san-guard-test
version: 0.1.0
EOF
  cp "$root/charts/naslos/templates/_helpers.tpl" "$d/templates/_helpers.tpl"
  cat >"$d/templates/test.yaml" <<'EOF'
{{- $fqdn := "naslos-openldap.naslos.svc.cluster.local" -}}
{{- $cn := "ldap.test" -}}
{{- $ips := list "127.0.0.1" -}}
{{- $dnsNames := list -}}
{{- if eq .Values.certCase "exact" -}}
{{- $dnsNames = list $fqdn -}}
{{- else if eq .Values.certCase "wildcard" -}}
{{- $dnsNames = list "*.naslos.svc.cluster.local" -}}
{{- else if eq .Values.certCase "legacy" -}}
{{- $dnsNames = list "naslos-openldap" -}}
{{- else if eq .Values.certCase "cn-only" -}}
{{- $cn = $fqdn -}}
{{- $ips = list -}}
{{- end -}}
{{- $ca := genCA "test-ca" 1 -}}
{{- $cert := genSignedCert $cn $ips $dnsNames 1 $ca -}}
{{- $b64 := $cert.Cert | b64enc -}}
{{- $has := include "naslos.openldapCertHasDnsName" (dict "certB64" $b64 "dnsName" $fqdn) -}}
{{- if ne $has (printf "%t" .Values.expect) -}}
{{- fail (printf "SAN helper returned %q, expected %t" $has .Values.expect) -}}
{{- end -}}
{{- $_ := include "naslos.openldapTlsSanGuard" (dict "certB64" $b64 "fqdn" $fqdn "filesEnabled" .Values.filesEnabled "allowLegacySan" .Values.allowLegacy "secretName" "test-tls" "namespace" "test-ns") -}}
apiVersion: v1
kind: ConfigMap
metadata:
  name: san-test
data:
  has: {{ $has | quote }}
EOF
  if ! grep -q 'naslos.openldapTlsSanGuard' "$root/charts/naslos/templates/openldap-secrets.yaml"; then
    rm -rf "$d"
    return 1
  fi
  # Valid 0.9.0/0.9.1 cert with the exact FQDN SAN and no annotation: passes.
  if ! helm template t "$d" \
    --set certCase=exact --set expect=true \
    --set filesEnabled=true --set allowLegacy=false >/dev/null 2>"$d/err"; then
    rm -rf "$d"
    return 1
  fi
  # Valid wildcard one label above the service FQDN: passes.
  if ! helm template t "$d" \
    --set certCase=wildcard --set expect=true \
    --set filesEnabled=true --set allowLegacy=false >/dev/null 2>"$d/err"; then
    rm -rf "$d"
    return 1
  fi
  # Legacy cert with only the Service short name: fails closed.
  if helm template t "$d" \
    --set certCase=legacy --set expect=false \
    --set filesEnabled=true --set allowLegacy=false >/dev/null 2>"$d/err"; then
    rm -rf "$d"
    return 1
  fi
  if ! grep -q 'allowLegacySan' "$d/err"; then
    rm -rf "$d"
    return 1
  fi
  # FQDN only in Subject CN (no SAN extension): rejected, never matched.
  if helm template t "$d" \
    --set certCase=cn-only --set expect=false \
    --set filesEnabled=true --set allowLegacy=false >/dev/null 2>"$d/err"; then
    rm -rf "$d"
    return 1
  fi
  if ! grep -q 'allowLegacySan' "$d/err"; then
    rm -rf "$d"
    return 1
  fi
  # Explicit legacy opt-out passes; disabling files skips the fail-closed guard.
  if ! helm template t "$d" \
    --set certCase=legacy --set expect=false \
    --set filesEnabled=true --set allowLegacy=true >/dev/null 2>"$d/err"; then
    rm -rf "$d"
    return 1
  fi
  if ! helm template t "$d" \
    --set certCase=legacy --set expect=false \
    --set filesEnabled=false --set allowLegacy=false >/dev/null 2>"$d/err"; then
    rm -rf "$d"
    return 1
  fi
  rm -rf "$d"
  printf 'openldap TLS SAN DER guard: ok\n'
}

# C-6: every Dockerfile base stage must be digest-pinned (scratch and
# multi-stage alias refs are exempt). A floating tag lets a rebuild pick up
# different base content than the audited image.
check_dockerfile_base_pins() {
  python3 - "$root" <<'PY'
import os, re, subprocess, sys

root = sys.argv[1]
try:
    tracked = subprocess.check_output(
        ["git", "-C", root, "ls-files"], text=True
    ).splitlines()
except Exception:
    tracked = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [
            d for d in dirnames if d not in (".git", "node_modules", "target", "dist")
        ]
        for name in filenames:
            if "Dockerfile" in name:
                tracked.append(os.path.relpath(os.path.join(dirpath, name), root))
dockerfiles = sorted(
    rel for rel in tracked if "Dockerfile" in os.path.basename(rel)
)
assert dockerfiles, "no Dockerfiles found"
bad = []
for rel in dockerfiles:
    aliases = set()
    with open(os.path.join(root, rel), encoding="utf-8") as fh:
        for raw in fh:
            match = re.match(r"^\s*FROM\s+(.*)$", raw, re.IGNORECASE)
            if not match:
                continue
            parts = match.group(1).split()
            while parts and parts[0].startswith("--"):
                parts.pop(0)
            if not parts:
                continue
            ref = parts[0]
            upper = [p.upper() for p in parts]
            alias = None
            if "AS" in upper:
                index = upper.index("AS")
                if index + 1 < len(parts):
                    alias = parts[index + 1]
            is_alias = ref in aliases
            if ref.lower() != "scratch" and not is_alias and "@sha256:" not in ref:
                bad.append(f"{rel}: FROM {ref} is not digest-pinned")
            if alias:
                aliases.add(alias)
if bad:
    for line in bad:
        print(line, file=sys.stderr)
    sys.exit(1)
print(f"all {len(dockerfiles)} Dockerfiles pin their FROM bases by digest")
PY
}

check_build_integrity() {
  ok=1
  # The vendored Authelia schema must resolve offline: `helm dependency update`
  # re-downloads the upstream archive, so the Makefile re-inlines the committed
  # definitions snapshot. Guard the artifact here so a refresh cannot silently
  # reintroduce the external $ref that made lint/install flaky.
  if ! python3 - "$root/charts/naslos/charts/authelia-0.11.22.tgz" <<'PY'
import json, sys, tarfile
with tarfile.open(sys.argv[1], "r:gz") as t:
    name = next(m.name for m in t.getmembers() if m.name.endswith("values.schema.json"))
    schema = json.load(t.extractfile(name))
text = json.dumps(schema)
if "charts.authelia.com" in text:
    sys.exit(1)
if not schema.get("definitions"):
    sys.exit(1)
PY
  then ok=0; fi
  grep -q 'KUBECTL_SHA256' "$root/rust/api/Dockerfile" || ok=0
  grep -q 'HELM_SHA256' "$root/rust/api/Dockerfile" || ok=0
  grep -q 'TALOSCTL_SHA256' "$root/rust/api/Dockerfile" || ok=0
  grep -q 'sha256sum -c -' "$root/rust/api/Dockerfile" || ok=0
  if grep -q 'StrictHostKeyChecking=no' "$root/rust/api/src/chartsrepo.rs"; then ok=0; fi
  if grep -q 'rm -f package-lock.json' "$root/ui/Dockerfile"; then ok=0; fi
  grep -q 'npm ci' "$root/ui/Dockerfile" || ok=0
  [ -f "$root/.gitleaks-history.toml" ] || ok=0
  grep -q -- '--config .gitleaks-history.toml' "$root/.github/workflows/ci.yml" || ok=0
  grep -q 'privilegedConfirmed' "$root/rust/api/src/server/apps.rs" || ok=0
  grep -q 'build_buddy_receiver(&node_settings)' "$root/rust/api/src/state.rs" || ok=0
  grep -q 'node_settings::Store::from_env' "$root/rust/api/src/state.rs" || ok=0
  grep -q 'health_watch::run' "$root/rust/api/src/main.rs" || ok=0
  grep -q 'refresh_all().await' "$root/rust/api/src/main.rs" || ok=0
  grep -q 'overlaps_buddy' "$root/rust/api/src/server/dataset_registry.rs" || ok=0
  grep -q 'LDAP_BIND_PASS_FILE' "$root/rust/identity/src/lib.rs" || ok=0
  grep -q 'rev-parse' "$root/rust/api/src/chartsrepo.rs" || ok=0
  grep -q 'storage_schedules::run_scheduler' "$root/rust/api/src/main.rs" || ok=0
  grep -q 'SNAPSHOT_NAME_PREFIX' "$root/rust/api/src/server/storage_schedules.rs" || ok=0
  grep -q 'STORAGE_SCHEDULES' "$root/charts/naslos/templates/api-deployment.yaml" || ok=0
  if grep -q "^  '''\\^bootstrap/vm/" "$root/.gitleaks-history.toml"; then ok=0; fi
  [ "$ok" -eq 1 ]
}

# The per-disk health page depends on a pinned smartctl inside the agent image
# and a read-only /sys mount; a floating download or a missing mount would make
# a fresh install silently lose SMART.
# FR-RAG-07/10/11/12/16: the files image pins stable sqlite-vec 0.1.9 and the
# extractor tooling (Tesseract + 9 language packs, Poppler) at audited versions.
check_files_extractor_tooling() {
  local ok=1 df="$root/files/Dockerfile"
  grep -q 'sqlite-vec = "=0.1.9"' "$root/rust/files/Cargo.toml" || ok=0
  for pkg in tesseract-ocr tesseract-ocr-eng tesseract-ocr-ukr tesseract-ocr-fra \
    tesseract-ocr-deu tesseract-ocr-spa tesseract-ocr-ita tesseract-ocr-por \
    tesseract-ocr-pol tesseract-ocr-nld poppler-utils; do
    grep -q "$pkg=" "$df" || ok=0
  done
  grep -q 'tesseract-ocr=5.3.0-2' "$df" || ok=0
  grep -q 'tesseract-ocr-eng=1:4.1.0-2' "$df" || ok=0
  grep -q 'poppler-utils=22.12.0-2+deb12u3' "$df" || ok=0
  grep -q 'tesseract --list-langs' "$df" || ok=0
  grep -q 'pdfinfo -v 2>&1 | grep -qi poppler' "$df" || ok=0
  grep -q 'rusqlite' "$root/rust/files/Cargo.toml" || ok=0
  grep -q 'quick-xml' "$root/rust/files/Cargo.toml" || ok=0
  grep -q 'zip = {' "$root/rust/files/Cargo.toml" || ok=0
  grep -q 'tesseract-ocr' "$root/CREDITS.md" || ok=0
  grep -q 'sqlite-vec' "$root/CREDITS.md" || ok=0
  return $((1 - ok))
}

check_agent_smartctl() {
  ok=1
  grep -q 'SMARTMONTOOLS_VERSION=7.5' "$root/agent/Dockerfile.rust" || ok=0
  grep -q 'SMARTMONTOOLS_RELEASE=RELEASE_7_5' "$root/agent/Dockerfile.rust" || ok=0
  grep -q 'SMARTMONTOOLS_SHA256=690b83ca331378da9ea0d9d61008c4b22dde391387b9bbad7f29387f2595f76e' "$root/agent/Dockerfile.rust" || ok=0
  grep -q 'LDFLAGS=-static' "$root/agent/Dockerfile.rust" || ok=0
  grep -q 'cp /tmp/smartmontools/smartctl /rootfs/app/smartctl' "$root/agent/Dockerfile.rust" || ok=0
  grep -q 'smartmontools' "$root/CREDITS.md" || ok=0
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only \
    --show-only templates/agent-daemonset.yaml >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  grep -q 'name: SMARTCTL_BIN' "$f" || ok=0
  grep -q 'mountPath: /sys' "$f" || ok=0
  grep -q 'readOnly: true' "$f" || ok=0
  rm -f "$f"
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only \
    --show-only templates/api-deployment.yaml >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  grep -q 'name: DISK_HEALTH_ENABLED' "$f" || ok=0
  grep -q 'name: DISK_HEALTH_TEMPERATURE_C' "$f" || ok=0
  grep -q 'name: DISK_HEALTH_WEAR_PERCENT' "$f" || ok=0
  rm -f "$f"
  [ "$ok" -eq 1 ]
}

check_authelia_ldap_secret() {
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  ok=1
  grep -q 'name: AUTHELIA_AUTHENTICATION_BACKEND_LDAP_PASSWORD_FILE' "$f" || ok=0
  grep -q "value: '/secrets/naslos-openldap/authelia-password'" "$f" || ok=0
  grep -q 'mountPath: /secrets/naslos-openldap' "$f" || ok=0
  grep -q 'name: AUTHELIA_IDENTITY_VALIDATION_RESET_PASSWORD_JWT_SECRET_FILE' "$f" || ok=0
  grep -q "value: '/secrets/naslos-authelia-jwt/jwt-secret'" "$f" || ok=0
  grep -q 'mountPath: /secrets/naslos-authelia-jwt' "$f" || ok=0
  # No inline bind password or jwt_secret in the authelia-config ConfigMap.
  # Anchor on the ConfigMap's metadata name (two-space indent): the DaemonSet
  # also has a `name: authelia-config` volume reference at a deeper indent.
  if sed -n '/^  name: authelia-config$/,/^---$/p' "$f" | grep -qE '^[[:space:]]+(password|jwt_secret):'; then
    ok=0
  fi
  rm -f "$f"
  [ "$ok" -eq 1 ] || return 1
  # The Authelia wait-for-LDAP init container is rendered from the subchart's own
  # values context, so it can only read the host through `global`. The chart
  # render must refuse a drift between that value and openldap.serviceName,
  # otherwise Authelia would wait on the wrong Service (gotcha #16 returns).
  if helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.serviceName=drifted-ldap >/dev/null 2>&1; then
    return 1
  fi
  return 0
}

# FR-APP-15 regression guard: the SSO domain list is runtime state. The chart
# must inject it via Authelia's fileContent hooks from a kept seed ConfigMap
# (never static $ssoDomains loops), and the API's live-promotion RBAC must be
# scoped by resourceName so it cannot read authelia-config (which holds the jwt
# secret). Authelia must be a StatefulSet so the API has a deterministic restart
# target.
check_authelia_sso_fragments() {
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  python3 - "$f" <<'PY'
import re, sys, yaml
import os as _os, sys as _sys; _sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
def find(kind, name):
    for d in docs:
        if d.get("kind") == kind and d["metadata"]["name"] == name:
            return d
    return None

seed = find("ConfigMap", "naslos-authelia-sso")
assert seed is not None, "missing the naslos-authelia-sso seed ConfigMap"
assert seed["metadata"].get("annotations", {}).get("helm.sh/resource-policy") == "keep", \
    "the SSO seed ConfigMap must be kept across upgrades"
assert "cookies.yml" in seed["data"] and "rules.yml" in seed["data"], \
    "the seed ConfigMap must carry cookies.yml and rules.yml"
# Seed/Fragments parity tripwire: the chart seed is only adopted because the API
# renders the same structure, so any drift must fail here. Values are the VM
# profile's sso.domains (naslos.local).
assert yaml.safe_load(seed["data"]["cookies.yml"]) == [
    {
        "domain": "naslos.local",
        "authelia_url": "https://naslos.local/authelia/",
        "default_redirection_url": "https://naslos.local/",
    },
], f"seed cookies drifted from the API Fragments output: {seed['data']['cookies.yml']!r}"
assert yaml.safe_load(seed["data"]["rules.yml"]) == [
    {"domain": "*.naslos.local", "policy": "one_factor"},
], f"seed rules drifted from the API Fragments output: {seed['data']['rules.yml']!r}"

cfg = find("ConfigMap", "authelia-config")
assert cfg is not None, "missing authelia-config"
configuration = cfg["data"]["configuration.yml"]
assert 'fileContent "/config-sso/cookies.yml"' in configuration, \
    "authelia-config must inject cookies.yml via fileContent"
assert 'fileContent "/config-sso/rules.yml"' in configuration, \
    "authelia-config must inject rules.yml via fileContent"
assert "$ssoDomains" not in configuration, \
    "authelia-config must not render static SSO domain loops"
# With a cookies list Authelia rejects the legacy global default_redirection_url;
# the per-cookie value comes from the fragment (checked above).
body = "\n".join(l for l in configuration.splitlines() if not l.strip().startswith("#"))
assert not re.search(r"^\s*default_redirection_url\s*:", body, re.M), \
    "authelia-config must not set the legacy global default_redirection_url"
assert "shadowExpire=1" in cfg["data"]["configuration.yml"], \
    "users_filter must exclude disabled accounts (shadowExpire=1)"

sts = find("StatefulSet", "naslos-authelia")
assert sts is not None, "Authelia must be a StatefulSet (a deterministic restart target)"
mounts = [m["mountPath"] for m in sts["spec"]["template"]["spec"]["containers"][0].get("volumeMounts", [])]
assert "/config-sso" in mounts, f"Authelia must mount /config-sso, got {mounts}"

# A promoted domain needs its own portal, served by an API-rendered ExternalName
# route in the apps namespace; Traefik refuses ExternalName services otherwise.
traefik = find("Deployment", "naslos-traefik")
assert traefik is not None, "missing the Traefik Deployment"
args = traefik["spec"]["template"]["spec"]["containers"][0].get("args", [])
assert "--providers.kubernetescrd.allowExternalNameServices=true" in args, \
    "Traefik must allow ExternalName services for the per-domain Authelia portal"

role = find("Role", "naslos-api-authelia-sso")
assert role is not None, "missing the scoped naslos-api-authelia-sso Role"
scoped = {r["resources"][0]: set(r.get("resourceNames", [])) for r in role["rules"]}
assert scoped.get("configmaps") == {"naslos-authelia-sso"}, \
    f"configmaps must be scoped to the fragment ConfigMap: {scoped}"
# The restart is a pod delete, not a workload patch, so the API cannot change
# the Authelia pod spec (which mounts the jwt/LDAP secrets).
assert scoped.get("pods") == {"naslos-authelia-0"}, \
    f"pods must be scoped to the deterministic Authelia pod: {scoped}"
assert not any(r["resources"] == ["statefulsets"] for r in role["rules"]), \
    "the API must not have workload write (a pod-template patch exposes the mounted secrets)"

read = find("Role", "naslos-api-platform-read")
resources = {res for r in read["rules"] for res in r["resources"]}
assert "configmaps" not in resources and "secrets" not in resources, \
    f"platform-read must stay configmap/secret-free: {resources}"
print("authelia SSO fragments + scoped RBAC ok")
PY
  rc=$?
  rm -f "$f"
  [ "$rc" -eq 0 ]
}

# AUDIT-M4 (fresh install) guard: the shipped Talos patch must carry Cilium and
# the flannel/kube-proxy/DNS changes, and match bootstrap/cilium/cilium.yaml.
# A fresh `make bootstrap-vm` renders this file, so a regression here silently
# produces a stock flannel cluster with inert policies.
check_talos_patch() {
  p="$root/bootstrap/vm/naslos-vm.yaml"
  [ -f "$p" ] || return 1
  grep -q 'kind: KubeFlannelCNIConfig' "$p" || return 1
  grep -q '\$patch: delete' "$p" || return 1
  grep -q 'kind: KubeProxyConfig' "$p" || return 1
  grep -q 'forwardKubeDNSToHost: false' "$p" || return 1
  grep -q 'kind: KubeInlineManifestConfig' "$p" || return 1
  grep -q 'name: cilium' "$p" || return 1
  # FR-NB-12: etcd must not advertise/listen on the NetBird wt0 overlay.
  # Talos v1.15 rejects a legacy `cluster.etcd` block alongside the generated
  # EtcdCAConfig/EtcdMemberConfig documents, so the subnets live on an
  # EtcdMemberConfig document in both patches and `cluster:` must stay gone.
  grep -q 'kind: EtcdMemberConfig' "$p" || return 1
  grep -q 'advertisedSubnets:' "$p" || return 1
  grep -q 'listenSubnets:' "$p" || return 1
  ! grep -q '^cluster:' "$p" || return 1
  tmpl="$root/bootstrap/installer/naslos-installer.yaml.tmpl"
  grep -q 'kind: EtcdMemberConfig' "$tmpl" || return 1
  grep -q 'advertisedSubnets:' "$tmpl" || return 1
  grep -q 'listenSubnets:' "$tmpl" || return 1
  ! grep -q '^cluster:' "$tmpl" || return 1
  # The installer image path is the platform-specific metal-installer (1.15).
  grep -q 'factory.talos.dev/metal-installer/' "$p" || return 1
  grep -q 'factory.talos.dev/metal-installer/' "$tmpl" || return 1
  # Fresh installs encrypt Talos STATE and EPHEMERAL partitions at rest (LUKS2).
  grep -q 'systemDiskEncryption:' "$tmpl" || return 1
  grep -q 'provider: luks2' "$tmpl" || return 1
  # The spliced block must be exactly current with the checked-in manifest.
  "$root/scripts/render-cilium.sh" --check >/dev/null 2>&1 || return 1
  return 0
}

# PF-M3 guard (also AUDIT-H4): Grafana must stay out of the chart. It shipped a
# committed static admin password; a single `--set grafana.enabled=true` would
# deploy it with `admin` / that password. Removing the dependency, the vendored
# tarball and the values blocks is what makes that impossible.
check_no_grafana() {
  grep -q 'name: grafana' "$root/charts/naslos/Chart.yaml" && return 1
  grep -q 'grafana' "$root/charts/naslos/Chart.lock" && return 1
  if ls "$root"/charts/naslos/charts/grafana-*.tgz >/dev/null 2>&1; then return 1; fi
  grep -q 'grafana' "$root/charts/naslos/values.yaml" && return 1
  grep -q 'grafana' "$root/charts/naslos/values-vm.yaml" && return 1
  return 0
}


# AUDIT-M4 guard: the namespace must render the default-deny and the per-workload
# allow policies, and the agent port must be open to the API as its ONLY pod
# peer. Inert under flannel, but the intent must not silently disappear or be
# widened before a policy CNI lands. Parses the rendered manifests with python
# (a plain grep passes if the policy is inverted or a permissive peer is added).
check_network_policies() {
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  python3 - "$f" <<'PY'
import sys, yaml
import os as _os, sys as _sys; _sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
nps = {d["metadata"]["name"]: d for d in docs if d.get("kind") == "NetworkPolicy"}
required = ["naslos-default-deny", "naslos-agent-ingress", "naslos-workload-egress"]
for name in required:
    assert name in nps, f"missing policy {name}"

agent = nps["naslos-agent-ingress"]
assert agent["spec"]["podSelector"]["matchLabels"] == {
    "app.kubernetes.io/name": "naslos-agent"
}, "agent policy selects the wrong pods"

ingress = agent["spec"]["ingress"]
assert len(ingress) == 1, "agent policy must have exactly one ingress rule"
rule = ingress[0]
peers = rule.get("from", [])
assert len(peers) == 1, f"agent policy must have exactly one peer, got {peers!r}"
assert peers[0].get("podSelector", {}).get("matchLabels") == {
    "app.kubernetes.io/name": "naslos-api"
}, f"agent policy peer is not the API alone: {peers!r}"
assert {p.get("port") for p in rule.get("ports", [])} == {9090}, "agent policy must allow only :9090"

# No ingress ipBlock on the agent: any CIDR there would reopen it broadly.
assert all("ipBlock" not in p for p in peers), "agent policy must not allow a CIDR peer"

# The pod CIDR must never appear as an ingress source (it would admit every pod).
for name, d in nps.items():
    for r in d["spec"].get("ingress", []):
        for p in r.get("from", []):
            cidr = p.get("ipBlock", {}).get("cidr", "")
            assert cidr != "10.244.0.0/16", f"{name} admits the whole pod CIDR"

# AUDIT-M4 (enforcement): the CiliumNetworkPolicy must exist and allow pods to
# reach the node/API server, or turning enforcement on blocks every pod from
# https://<node>:6443 (verified live). Upstream NetworkPolicy cannot express
# this - Cilium classifies it with the reserved `host` identity.
cnps = {d["metadata"]["name"]: d for d in docs if d.get("kind") == "CiliumNetworkPolicy"}
assert "naslos-allow-host" in cnps, "missing CiliumNetworkPolicy naslos-allow-host"
entities = set()
for r in cnps["naslos-allow-host"]["spec"].get("egress", []):
    entities.update(r.get("toEntities", []))
assert "host" in entities, "allow-host must permit the host entity (API server/kubelet)"
assert "kube-apiserver" in entities, "allow-host must permit the kube-apiserver entity"
# C-4: the Talos API (:50000) is no longer granted namespace-wide; only the API
# pod and the upgrader Job may reach it in the release namespace.
for d in docs:
    if d.get("kind") != "CiliumNetworkPolicy" or d["metadata"]["name"] != "naslos-allow-host":
        continue
    for rule in d["spec"].get("egress", []):
        ports = {
            str(p.get("port"))
            for tp in rule.get("toPorts", [])
            for p in tp.get("ports", [])
        }
        assert "50000" not in ports, (
            f"naslos-allow-host in {d['metadata'].get('namespace')} must not grant Talos API :50000"
        )
talos_api = [
    d for d in docs
    if d.get("kind") == "CiliumNetworkPolicy"
    and d["metadata"]["name"] == "naslos-talos-api-egress"
]
assert len(talos_api) == 1, "missing CiliumNetworkPolicy naslos-talos-api-egress"
talos_api = talos_api[0]
assert talos_api["metadata"].get("namespace") == "naslos", talos_api["metadata"]
talos_sel = talos_api["spec"]["endpointSelector"]
assert not talos_sel.get("matchLabels"), talos_sel
talos_exprs = {
    e.get("key"): e for e in talos_sel.get("matchExpressions", [])
}
assert talos_exprs.get("app.kubernetes.io/name", {}).get("operator") == "In", talos_exprs
assert set(talos_exprs["app.kubernetes.io/name"].get("values", [])) == {
    "naslos-api", "naslos-system-op"
}, talos_exprs
talos_rules = talos_api["spec"].get("egress", [])
assert talos_rules, "naslos-talos-api-egress has no egress rules"
for rule in talos_rules:
    assert set(rule.get("toEntities", [])) == {"host", "remote-node"}, rule
    ports = {
        (str(p.get("port")), p.get("protocol"))
        for tp in rule.get("toPorts", [])
        for p in tp.get("ports", [])
    }
    assert ports == {("50000", "TCP")}, ports

# AUDIT-M6: the privileged workloads must be in their own namespace, the API
# must point at the agent in the new namespace, and the API's exec RBAC must
# live where the terminal does. A regression here silently re-merges the split.
# NOTE: the release namespace stays PSA `privileged` on purpose - the API mounts
# hostPath volumes (shares view + buddy receive) and `baseline` forbids them, so
# `naslos` would not schedule its own API pod (verified live).
nss = {d["metadata"]["name"]: d for d in docs if d.get("kind") == "Namespace"}
priv = nss.get("naslos-privileged")
assert priv is not None, "missing naslos-privileged namespace"
assert priv["metadata"]["labels"]["pod-security.kubernetes.io/enforce"] == "privileged", \
    "naslos-privileged must enforce privileged"

def ns_of(d):
    return (d.get("metadata") or {}).get("namespace")

priv_workloads = {
    (d["kind"], d["metadata"]["name"])
    for d in docs
    if d.get("kind") in ("DaemonSet", "Deployment") and ns_of(d) == "naslos-privileged"
}
for kind, name in [
    ("DaemonSet", "naslos-agent"), ("DaemonSet", "naslos-samba"),
    ("DaemonSet", "naslos-nfs"), ("Deployment", "naslos-terminal"),
    ("Deployment", "naslos-files"),
]:
    assert (kind, name) in priv_workloads, f"{name} is not in naslos-privileged"

# The release namespace must NOT still run OUR hostNetwork/privileged workloads.
# Scoped to this chart's own names (naslos-*): anything else (a user-added
# subchart, say) is not one of the workloads the split moves.
split_names = {"naslos-agent", "naslos-samba", "naslos-nfs", "naslos-terminal", "naslos-files"}
for d in docs:
    name = d["metadata"]["name"]
    if (
        d.get("kind") in ("DaemonSet", "Deployment")
        and ns_of(d) == "naslos"
        and name in split_names
    ):
        raise AssertionError(f"{name} must not remain in the release namespace")

# The API must reach the agent in the privileged namespace.
api_env = {}
for d in docs:
    if d.get("kind") == "Deployment" and d["metadata"]["name"] == "naslos-api":
        for e in d["spec"]["template"]["spec"]["containers"][0].get("env", []):
            api_env[e["name"]] = e.get("value")
assert "naslos-privileged.svc" in api_env.get("AGENT_BASE_URL", ""), \
    f"AGENT_BASE_URL does not target the privileged namespace: {api_env.get('AGENT_BASE_URL')!r}"

# PF-H4: the API must receive the LAN CIDR it uses as the default share client
# restriction, so shares are never exported to the world by omission.
assert "NASLOS_LAN_CIDR" in api_env, "the API deployment must set NASLOS_LAN_CIDR (PF-H4)"
# FR-NB-10: the API renders the nas.<domain>/raw-IP routes from these env vars.
assert api_env.get("REMOTE_ACCESS_NETBIRD_CIDRS") == "100.64.0.0/10", \
    f"REMOTE_ACCESS_NETBIRD_CIDRS is wrong: {api_env.get('REMOTE_ACCESS_NETBIRD_CIDRS')!r}"
assert api_env.get("REMOTE_ACCESS_LAN_CIDRS") == "192.168.1.0/24", \
    f"REMOTE_ACCESS_LAN_CIDRS is wrong: {api_env.get('REMOTE_ACCESS_LAN_CIDRS')!r}"
assert api_env.get("REMOTE_ACCESS_API_PORT") == "8080", "missing REMOTE_ACCESS_API_PORT"
assert api_env.get("REMOTE_ACCESS_UI_PORT") == "80", "missing REMOTE_ACCESS_UI_PORT"

# FR-LINK-01/02/SEC-21: the isolated share listener is a second API port, the
# LAN route targets :8081 behind an ipAllowList with no forwardAuth, the UI
# route excludes /s (without swallowing /settings), and the API policy covers
# the share port.
assert api_env.get("SHARE_LINKS_LISTEN") == ":8081", api_env.get("SHARE_LINKS_LISTEN")
assert api_env.get("SHARE_LINKS_PORT") == "8081", api_env.get("SHARE_LINKS_PORT")
api_svc = next((d for d in docs if d.get("kind") == "Service" and d["metadata"]["name"] == "naslos-api" and ns_of(d) == "naslos"), None)
assert api_svc is not None, "missing naslos-api Service"
assert {p.get("port") for p in api_svc["spec"]["ports"]} >= {8080, 8081}, api_svc["spec"]["ports"]
share_route = next((d for d in docs if d.get("kind") == "IngressRoute" and d["metadata"]["name"] == "naslos-share-lan" and ns_of(d) == "naslos"), None)
assert share_route is not None, "missing naslos-share-lan IngressRoute"
srule = share_route["spec"]["routes"][0]
assert "PathPrefix(`/s/`)" in srule["match"], srule["match"]
smw = [m["name"] for m in srule.get("middlewares", [])]
assert any("ipallowlist" in m for m in smw), smw
assert not any("forwardauth" in m for m in smw), smw
assert any("strip-client-identity" == m for m in smw), smw
assert srule["services"][0]["name"] == "naslos-api" and srule["services"][0]["port"] == 8081, srule["services"]
ipallow = next((d for d in docs if d.get("kind") == "Middleware" and d["metadata"]["name"] == "naslos-share-lan-ipallowlist"), None)
assert ipallow is not None, "missing share LAN ipAllowList middleware"
ranges = set(ipallow["spec"]["ipAllowList"]["sourceRange"])
assert ranges == {"192.168.1.0/24", "100.64.0.0/10"}, ranges
ui_route = next((d for d in docs if d.get("kind") == "IngressRoute" and d["metadata"]["name"] == "naslos-ui"), None)
assert ui_route is not None, "missing naslos-ui route"
ui_match = ui_route["spec"]["routes"][0]["match"]
assert "!PathPrefix(`/s/`)" in ui_match and "!Path(`/s`)" in ui_match, ui_match
assert "PathPrefix(`/s`)" not in ui_match, ui_match
api_policy = nps.get("naslos-api-ingress")
assert api_policy is not None, "missing naslos-api-ingress policy"
api_ports = {p.get("port") for r in api_policy["spec"].get("ingress", []) for p in r.get("ports", [])}
assert {8080, 8081} <= api_ports, api_ports
share_rules = [r for r in api_policy["spec"].get("ingress", []) if any(p.get("port") == 8081 for p in r.get("ports", []))]
assert len(share_rules) == 1, api_policy["spec"]["ingress"]
share_peers = share_rules[0].get("from", [])
assert len(share_peers) == 1 and share_peers[0].get("podSelector", {}).get("matchLabels", {}).get("app.kubernetes.io/name") == "traefik", share_peers

# FR-NB-10: Traefik's NetworkPolicy admits the NetBird overlay range even on
# a LAN-only profile; the route allowlist and Authelia still apply.
traefik = nps.get("naslos-traefik-ingress")
assert traefik is not None, "missing naslos-traefik-ingress"
traefik_cidrs = {
    p.get("ipBlock", {}).get("cidr")
    for r in traefik["spec"].get("ingress", [])
    for p in r.get("from", [])
}
assert "192.168.1.0/24" in traefik_cidrs, f"LAN CIDR missing from Traefik policy: {traefik_cidrs}"
assert "100.64.0.0/10" in traefik_cidrs, f"NetBird CIDR missing from Traefik policy: {traefik_cidrs}"

# The exec Role/RoleBinding must sit where the terminal pod does, with the API
# (in the release namespace) as the subject.
roles = {(d["kind"], d["metadata"]["name"], ns_of(d)) for d in docs}
assert ("Role", "naslos-api-terminal", "naslos-privileged") in roles, \
    "exec Role must be in naslos-privileged (where the terminal runs)"
assert ("RoleBinding", "naslos-api-terminal", "naslos-privileged") in roles, \
    "exec RoleBinding must be in naslos-privileged"
for d in docs:
    if d.get("kind") == "RoleBinding" and d["metadata"]["name"] == "naslos-api-terminal":
        subjects = d.get("subjects", [])
        assert any(s.get("namespace") == "naslos" for s in subjects), \
            "the RoleBinding subject must be the API in the release namespace"

# Both agent-token Secret copies must exist (secretKeyRef cannot cross namespaces).
secret_ns = {
    ns_of(d) for d in docs
    if d.get("kind") == "Secret" and d["metadata"]["name"] == "naslos-agent"
}
assert secret_ns == {"naslos", "naslos-privileged"}, \
    f"the naslos-agent Secret must exist in both namespaces, got {secret_ns}"

# App-install subsystem: apps get their own namespace (PSA baseline) and the API
# gets a namespaced Role there; the env must be wired for it to work at all.
apps_ns = nss.get("naslos-apps")
assert apps_ns is not None, "missing naslos-apps namespace"
assert apps_ns["metadata"]["labels"]["pod-security.kubernetes.io/enforce"] == "baseline", \
    "naslos-apps must enforce baseline"
assert ("Role", "naslos-api-apps", "naslos-apps") in roles, \
    "the API must have a namespaced Role in naslos-apps"
assert ("RoleBinding", "naslos-api-apps", "naslos-apps") in roles, \
    "the API RoleBinding must be in naslos-apps"
for d in docs:
    if d.get("kind") == "RoleBinding" and d["metadata"]["name"] == "naslos-api-apps":
        assert any(s.get("namespace") == "naslos" for s in d.get("subjects", [])), \
            "the naslos-api-apps binding must target the API in the release namespace"
assert api_env.get("APPS_NAMESPACE") == "naslos-apps", "the API must know the apps namespace"
assert api_env.get("SOURCES_CONFIG"), "the API must get a sources state path"
assert api_env.get("DOMAINS_CONFIG"), "the API must get a domains state path"
# FR-APP-15: live SSO promotion needs the API pointed at the fragment ConfigMap
# and the Authelia workload it restarts.
assert api_env.get("AUTHELIA_SSO_CONFIGMAP") == "naslos-authelia-sso", \
    "the API must target the SSO fragment ConfigMap"
assert api_env.get("AUTHELIA_POD") == "naslos-authelia-0", \
    "the API must target the deterministic Authelia pod to restart"

# Dynamic DNS (FR-DNS): the provider override dir and state path must be wired,
# and the egress rule must stay port-scoped to HTTP/HTTPS (80/443).
assert api_env.get("DDNS_CONFIG"), "the API must get a DDNS state path"
assert api_env.get("DDNS_PROVIDERS_DIR"), "the API must get a DDNS provider override directory"
assert api_env.get("DDNS_IP_SOURCES") and api_env.get("DDNS_IPV6_SOURCES"), \
    "the API must get the public-IP detection source lists"
assert api_env.get("DDNS_UPDATE_COOLDOWN_SECONDS"), "the API must get the DDNS update cooldown"
# FR-DNS-04: DDNS credential Secrets live in the key-custody namespace, never
# the apps namespace that untrusted charts can read.
keys_ns = api_env.get("DATASET_KEYS_NAMESPACE")
assert keys_ns, "the API must get DATASET_KEYS_NAMESPACE for DDNS/cloud key custody"
assert keys_ns != api_env.get("APPS_NAMESPACE"), \
    f"DDNS credential secrets must not live in the apps namespace: {keys_ns!r}"
# FR-DNS-04: that namespace is the only place DDNS/cloud creds can be read, so
# its Role must stay by-name (no list/watch, which would enumerate them) and the
# Helm identity must have no rights there at all.
assert ("Role", "naslos-dataset-keys", keys_ns) in roles, \
    "the key-custody namespace must keep its naslos-dataset-keys Role"
for d in docs:
    if d.get("kind") == "Role" and d["metadata"]["name"] == "naslos-dataset-keys":
        verbs = {v for rule in d.get("rules", []) for v in rule.get("verbs", [])}
        assert {"get", "create", "update", "patch", "delete"} <= verbs, verbs
        assert not (verbs & {"list", "watch"}), \
            f"key-custody Secrets must not be listable/enumerable: {verbs}"
    # The Helm app-installer identity must have no rights in the key-custody
    # namespace: a RoleBinding there is what actually grants it.
    if d.get("kind") == "RoleBinding" and ns_of(d) == keys_ns:
        subjects = [s.get("name", "") for s in d.get("subjects", [])]
        assert not any("helm" in s for s in subjects), \
            f"the Helm identity must have no rights in the key-custody namespace: {subjects}"

# Privileged apps namespace: PSA privileged, with its own API Role, for charts
# that need NET_ADMIN (VPN sidecars) and cannot run under baseline.
priv_ns = nss.get("naslos-apps-priv")
assert priv_ns is not None, "missing naslos-apps-priv namespace"
assert priv_ns["metadata"]["labels"]["pod-security.kubernetes.io/enforce"] == "privileged", \
    "naslos-apps-priv must enforce privileged"
assert ("Role", "naslos-api-apps", "naslos-apps-priv") in roles, \
    "the API must have a namespaced Role in naslos-apps-priv"
assert api_env.get("APPS_PRIVILEGED_NAMESPACE") == "naslos-apps-priv", \
    "the API must know the privileged apps namespace"

# Live app usage lists pods per recorded app namespace (never cluster-wide); the
# isolation ClusterRole is bound by RoleBinding in each pool namespace, so it
# must grant read-only pods there.
isolation_role = next(
    (d for d in docs if d.get("kind") == "ClusterRole" and d["metadata"]["name"] == "naslos-api-app-isolation"),
    None,
)
assert isolation_role, "the API app-isolation ClusterRole is missing"
pod_rules = [r for r in isolation_role.get("rules", []) if "pods" in r.get("resources", [])]
assert pod_rules, "the API app-isolation ClusterRole must grant pods for live usage"
pod_verbs = {v for rule in pod_rules for v in rule.get("verbs", [])}
assert {"get", "list"} <= pod_verbs and not (pod_verbs & {"create", "update", "patch", "delete"}), \
    f"the app-isolation pod grant must be read-only, got {pod_verbs}"
# The Installed drawer streams app logs through the API's kubectl, so the same
# ClusterRole needs the pods/log subresource (read-only).
log_rules = [r for r in isolation_role.get("rules", []) if "pods/log" in r.get("resources", [])]
assert log_rules, "the API app-isolation ClusterRole must grant pods/log for live app logs"
log_verbs = {v for rule in log_rules for v in rule.get("verbs", [])}
assert log_verbs == {"get"}, f"the app-isolation log grant must be read-only, got {log_verbs}"

# Backfill reads Helm labels from workloads rather than listing Secrets; the
# platform read Role must exist and must NOT grant secret access.
assert ("Role", "naslos-api-platform-read", "naslos") in roles, \
    "the API needs read-only workload access in the release namespace for backfill"
for d in docs:
    if d.get("kind") == "Role" and d["metadata"]["name"] == "naslos-api-platform-read":
        resources = [res for rule in d.get("rules", []) for res in rule.get("resources", [])]
        assert "secrets" not in resources, \
            "the platform read Role must not grant secrets (it would expose proxy/LDAP/Authelia secrets)"

# The security-headers middleware must NOT pin HSTS for subdomains: an app
# subdomain can serve a TLS-off route that HSTS would make unreachable.
for d in docs:
    if d.get("kind") == "Middleware" and d["metadata"]["name"] == "security-headers":
        assert "stsIncludeSubdomains" not in d["spec"]["headers"], \
            "security-headers must not set stsIncludeSubdomains"

# FR-DNS-03/R-069: Internet egress is scoped to the API pod, never the
# namespace-wide policy. DDNS is port-scoped to HTTP/HTTPS and DNS (80/443/53)
# and CIDR-scoped; git is port-scoped to 22/443/9418.
def egress_ports(d):
    return {p.get("port") for rule in d["spec"].get("egress", []) for p in rule.get("ports", [])}
workload_policies = [
    d for d in docs
    if d.get("kind") == "NetworkPolicy" and d["metadata"]["name"] == "naslos-workload-egress"
]
for policy in workload_policies:
    ports = egress_ports(policy)
    assert not ({"80", "443", 80, 443} & ports), \
        f"the namespace-wide egress policy must not grant public HTTP(S): {policy['metadata']}"
    assert 22 not in ports and 9418 not in ports, \
        f"the namespace-wide egress policy must not grant git: {policy['metadata']}"
for name, expected in {
    "naslos-api-ddns-egress": {80, 443, 53},
    "naslos-api-git-egress": {22, 443, 9418},
}.items():
    policy = next((d for d in docs if d.get("kind") == "NetworkPolicy" and d["metadata"]["name"] == name), None)
    assert policy, f"missing the {name} policy"
    assert policy["metadata"]["namespace"] == "naslos", policy["metadata"]
    assert policy["spec"]["podSelector"]["matchLabels"]["app.kubernetes.io/name"] == "naslos-api", \
        f"{name} must select the API pod"
    assert expected <= egress_ports(policy), (name, egress_ports(policy))
    for rule in policy["spec"].get("egress", []):
        assert all("ipBlock" in target for target in rule.get("to", [])), \
            f"{name} egress must be CIDR-scoped, never a pod selector"
print("network policy intent ok")
PY
  rc=$?
  rm -f "$f"
  [ "$rc" -eq 0 ]
}

# FR-VMT-04: the LAN bridge contract is declarative and opt-in. The default
# overlays keep virt.lanBridges empty and render no bridge ConfigMap, env var or
# file mount; enabling it renders the deny-by-default qemu-bridge-helper ACL and
# VMD_LAN_BRIDGES with no new hostPath, port or privilege; invalid names fail
# the render. The base provisioning/template build no bridge and the optional
# pack member carries both option blocks (no addresses) with its placeholders.
check_vmd_lan_bridge() {
  empty_vm=$(mktemp) || return 1
  full_vm=$(mktemp) || { rm -f "$empty_vm"; return 1; }
  empty_inst=$(mktemp) || { rm -f "$empty_vm" "$full_vm"; return 1; }
  bad_render=$(mktemp) || { rm -f "$empty_vm" "$full_vm" "$empty_inst"; return 1; }
  ok=1
  helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only >"$empty_vm" 2>/dev/null || ok=0
  helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only \
    --set 'virt.lanBridges[0]=br0' --set 'virt.lanBridges[1]=br-vlan.20' >"$full_vm" 2>/dev/null || ok=0
  helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-installer.yaml" \
    --set openldap.bindPassword=lint-only >"$empty_inst" 2>/dev/null || ok=0
  if helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-vm.yaml" \
    --set openldap.bindPassword=lint-only \
    --set 'virt.lanBridges[0]=../bad' >"$bad_render" 2>/dev/null; then
    ok=0
  fi
  if [ "$ok" -eq 1 ]; then
    python3 - "$empty_vm" "$full_vm" "$empty_inst" "$root" <<'PYCODE' || ok=0
import os, sys
sys.path.insert(0, os.environ.get("NASLOS_AUDIT_SCRIPTS", os.path.join(sys.argv[4], "scripts")))
from audit_yaml import load_render

empty = load_render(sys.argv[1])
full = load_render(sys.argv[2])
inst = load_render(sys.argv[3])
root = sys.argv[4]


def find(docs, kind, name):
    found = [d for d in docs if d.get("kind") == kind and d["metadata"]["name"] == name]
    assert len(found) == 1, f"expected one {kind}/{name}, got {len(found)}"
    return found[0]


def vmd_deployment(docs, label):
    d = find(docs, "Deployment", "naslos-vmd")
    pod = d["spec"]["template"]["spec"]
    assert pod.get("hostNetwork") is True, label
    assert pod.get("hostPID") is False and pod.get("hostIPC") is False, label
    assert pod.get("automountServiceAccountToken") is False, label
    return d, pod, pod["containers"][0]


def env_map(container):
    return {e["name"]: e.get("value") for e in container.get("env", [])}


# Empty defaults (node and installer profiles): no bridge material at all.
for docs, label in ((empty, "values-vm"), (inst, "values-installer")):
    assert not [
        d for d in docs
        if d.get("kind") == "ConfigMap" and d["metadata"]["name"] == "naslos-vmd-bridge-conf"
    ], f"{label} must not render naslos-vmd-bridge-conf"
    _, pod, ctr = vmd_deployment(docs, label)
    assert "VMD_LAN_BRIDGES" not in env_map(ctr), f"{label} must not set VMD_LAN_BRIDGES"
    assert not any(v.get("name") == "vmd-bridge-conf" for v in pod.get("volumes", [])), label
    assert not any(m.get("name") == "vmd-bridge-conf" for m in ctr.get("volumeMounts", [])), label
    assert not any(v.get("name") == "vmd-dev-net" for v in pod.get("volumes", [])), label
    assert not any(m.get("name") == "vmd-dev-net" for m in ctr.get("volumeMounts", [])), label
    assert "bridge.conf" not in str(docs), f"{label} must not mention bridge.conf"

# Enabling lanBridges adds exactly the ConfigMap and nothing else in kind/count.
assert len(full) == len(empty) + 1, "enabling virt.lanBridges must add only the ConfigMap"
cm = find(full, "ConfigMap", "naslos-vmd-bridge-conf")
assert cm["metadata"]["namespace"] == "naslos-privileged", cm["metadata"]
conf = cm["data"]["bridge.conf"]
assert "allow br0" in conf and "allow br-vlan.20" in conf, conf
assert "deny" not in conf and "allow *" not in conf, conf

e_dep, e_pod, e_ctr = vmd_deployment(empty, "empty")
f_dep, f_pod, f_ctr = vmd_deployment(full, "with-bridge")
assert f_ctr["securityContext"].get("privileged") is True
assert e_ctr["securityContext"] == f_ctr["securityContext"], "LAN must not change pod privileges"
assert e_pod.get("automountServiceAccountToken") == f_pod.get("automountServiceAccountToken")
assert e_ctr.get("ports") == f_ctr.get("ports"), "LAN must not add a container port"
assert env_map(e_ctr).get("VMD_LAN_BRIDGES") is None
assert env_map(f_ctr).get("VMD_LAN_BRIDGES") == "br0,br-vlan.20", env_map(f_ctr)


def hostpaths(pod):
    return sorted(v["hostPath"]["path"] for v in pod.get("volumes", []) if "hostPath" in v)


assert hostpaths(e_pod) == hostpaths(f_pod), "LAN must not add hostPath mounts"
vols = [v for v in f_pod["volumes"] if v["name"] == "vmd-bridge-conf"]
assert len(vols) == 1 and vols[0]["configMap"]["name"] == "naslos-vmd-bridge-conf", vols
mounts = [m for m in f_ctr["volumeMounts"] if m["name"] == "vmd-bridge-conf"]
assert len(mounts) == 1, mounts
mnt = mounts[0]
assert mnt["mountPath"] == "/etc/qemu/bridge.conf", mnt
assert mnt.get("subPath") == "bridge.conf" and mnt.get("readOnly") is True, mnt
assert not any(m["name"] == "vmd-bridge-conf" for m in e_ctr["volumeMounts"])
# /dev/net must be a pod-local emptyDir (never write the host /dev bind).
dev_vols = [v for v in f_pod["volumes"] if v["name"] == "vmd-dev-net"]
assert len(dev_vols) == 1 and "emptyDir" in dev_vols[0] and "hostPath" not in dev_vols[0], dev_vols
dev_mounts = [m for m in f_ctr["volumeMounts"] if m["name"] == "vmd-dev-net"]
assert len(dev_mounts) == 1 and dev_mounts[0]["mountPath"] == "/dev/net", dev_mounts
assert not any("hostPath" in v for v in dev_vols)

# No Service exposes anything new for LAN.
e_svc = sorted((d["metadata"]["name"], d["spec"].get("ports")) for d in empty if d.get("kind") == "Service")
f_svc = sorted((d["metadata"]["name"], d["spec"].get("ports")) for d in full if d.get("kind") == "Service")
assert e_svc == f_svc, "LAN must not add a Service or port"

# Base install paths create no bridge; the optional member is opt-in only.
for rel in ("bootstrap/vm/naslos-vm.yaml", "bootstrap/installer/naslos-installer.yaml.tmpl"):
    text = open(os.path.join(root, rel), encoding="utf-8").read()
    assert "BridgeConfig" not in text and "VLANConfig" not in text, f"{rel} must not create a bridge"
tpl = open(os.path.join(root, "bootstrap/installer/naslos-installer.yaml.tmpl"), encoding="utf-8").read()
for ph in ("{{NODE_SUBNET}}", "{{INSTALL_DISK}}", "{{INTERFACE}}"):
    assert ph in tpl, f"base template lost placeholder {ph}"
assert "{{BRIDGE" not in tpl and "{{VLAN" not in tpl, "bridge placeholders leaked into base template"
member = open(os.path.join(root, "bootstrap/installer/vm-lan-bridge.yaml"), encoding="utf-8").read()
for needle in (
    "# BEGIN OPTION A", "# END OPTION A", "# BEGIN OPTION B", "# END OPTION B",
    "{{BRIDGE_NAME}}", "{{BRIDGE_MEMBER}}", "{{VLAN_ID}}",
    "kind: BridgeConfig", "kind: VLANConfig", "stp:", "enabled: false",
):
    assert needle in member, f"optional pack member missing {needle!r}"
assert "addresses:" not in member, "optional bridge member must carry no addresses"
assert "kind: BridgeConfig" in member and "links:" in member
dockerfile = open(os.path.join(root, "vmd/Dockerfile"), encoding="utf-8").read()
assert "test -x /usr/lib/qemu/qemu-bridge-helper" in dockerfile, "vmd image must assert qemu-bridge-helper"
print("vmd lan bridge render ok")
PYCODE
  fi
  rm -f "$empty_vm" "$full_vm" "$empty_inst" "$bad_render"
  [ "$ok" -eq 1 ]
}

# FR-INSTALL: the install pack must build and its metadata.json checksums must
# match every packaged member. Built into a temp dir so the working tree stays
# clean, and the Cilium block must be current with bootstrap/cilium/cilium.yaml.
check_install_pack() {
  scripts/render-installer-template.sh --check >/dev/null 2>&1 || return 1
  d=$(mktemp -d) || return 1
  if ! scripts/build-install-pack.sh "$d" >/dev/null 2>&1; then
    rm -rf "$d"
    return 1
  fi
  python3 - "$d" <<'PY'
import glob, hashlib, json, os, sys, tarfile
d = sys.argv[1]
tars = glob.glob(os.path.join(d, "naslos-install-pack-*.tar.gz"))
assert len(tars) == 1, f"expected exactly one tarball, got {tars}"
with tarfile.open(tars[0]) as tf:
    tf.extractall(os.path.join(d, "x"))
root = glob.glob(os.path.join(d, "x", "naslos-install-pack-*"))[0]
m = json.load(open(os.path.join(root, "metadata.json")))
assert m["talosVersion"] and m["schematicId"], "metadata must pin talosVersion + schematicId"
assert m.get("kubernetesVersion"), "metadata must pin kubernetesVersion"
assert "metal-amd64" in m["isoUrls"], "metadata must carry the metal-amd64 ISO URL"
for rel in ["charts/naslos/values-installer.yaml",
            "machine-config/naslos-installer.yaml.tmpl",
            "machine-config/vm-lan-bridge.yaml",
            "manifests/local-path-v0.0.26.yaml",
            "manifests/cert-manager-crds.yaml",
            "charts/cert-manager-webhook-ovh-0.9.17.tgz",
            "cilium/cilium.yaml",
            "schematic/naslos.yaml"]:
    assert os.path.exists(os.path.join(root, rel)), f"missing pack member {rel}"
for rel, sha in m["checksums"].items():
    p = os.path.join(root, rel)
    assert os.path.exists(p), f"checksum lists a missing member: {rel}"
    assert hashlib.sha256(open(p, "rb").read()).hexdigest() == sha, f"checksum mismatch: {rel}"

# FR-UPD: the packed installer profile must carry the release facts the web
# upgrader reads, and they must match metadata.json.
vi = open(os.path.join(root, "charts/naslos/values-installer.yaml"), encoding="utf-8").read()
fields, in_release = {}, False
for line in vi.splitlines():
    if line == "release:":
        in_release = True
        continue
    if in_release:
        if not line.startswith("  "):
            break
        key, _, value = line.strip().partition(":")
        fields[key] = value.strip().strip('"')
want = {
    "profile": "installer",
    "naslosVersion": m["naslosVersion"],
    "chartVersion": m["chartVersion"],
    "talosVersion": m["talosVersion"],
    "schematicId": m["schematicId"],
    "kubernetesVersion": m["kubernetesVersion"],
}
for key, value in want.items():
    assert fields.get(key) == value, (
        f"pack release.{key}={fields.get(key)!r}, want {value!r}"
    )
print("install pack ok")
PY
  rc=$?
  rm -rf "$d"
  return "$rc"
}

# The pack's cert-manager material must match the pinned upstream charts: the
# CRD manifest is a render of the vendored cert-manager subchart, and the OVH
# webhook chart is carried at the version the Makefile installs. A stale copy
# here means the installer ships CRDs (or a solver) the VM path does not use.
check_cert_manager_vendor() {
  f=$(mktemp) || return 1
  if ! helm template cert-manager "$root/charts/naslos/charts/cert-manager-v1.18.2.tgz" \
    --namespace cert-manager --set crds.enabled=true \
    --show-only templates/crds.yaml >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  if ! sed -n '/^---$/,$p' "$root/bootstrap/cert-manager/crds.yaml" | diff -q - "$f" >/dev/null; then
    rm -f "$f"
    echo "cert-manager CRDs drift from the vendored chart; run 'make cert-manager-crds'" >&2
    return 1
  fi
  rm -f "$f"
  d=$(mktemp -d) || return 1
  if ! tar -xzf "$root/bootstrap/cert-manager/cert-manager-webhook-ovh-0.9.17.tgz" \
    -C "$d" cert-manager-webhook-ovh/Chart.yaml 2>/dev/null; then
    rm -rf "$d"
    return 1
  fi
  if ! grep -q '^version: 0.9.17$' "$d/cert-manager-webhook-ovh/Chart.yaml"; then
    rm -rf "$d"
    return 1
  fi
  rm -rf "$d"
}

# FR-UPD: an installer-profile release must render the upgrader ServiceAccount,
# the cluster-admin binding, the admission policy and the release env. The
# in-tree values-installer has no `release` block (a local install is not
# upgradable), so inject the facts the pack build writes.
check_system_upgrade_render() {
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" \
    -f "$root/charts/naslos/values-installer.yaml" \
    --set release.profile=installer \
    --set release.naslosVersion=0.3.0 \
    --set release.chartVersion=0.3.0 \
    --set release.talosVersion=v1.15.0 \
    --set release.schematicId=abc \
    --set release.kubernetesVersion=v1.37.0 >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  rc=0
  for needle in \
    "name: naslos-upgrader" \
    "kind: ValidatingAdmissionPolicy" \
    "kind: ValidatingAdmissionPolicyBinding" \
    "name: NASLOS_RELEASE_PROFILE" \
    "name: NASLOS_API_IMAGE" \
    "name: SYSTEM_UPGRADER_STATE_PVC"; do
    if ! grep -qF "$needle" "$f"; then
      echo "missing from the rendered installer profile: $needle" >&2
      rc=1
    fi
  done
  python3 - "$f" "$root/charts/naslos/values.yaml" <<'PY' || rc=1
import re, sys, yaml
import os as _os, sys as _sys; _sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
values = yaml.safe_load(open(sys.argv[2]))

def find(kind, name):
    for d in docs:
        if d.get("kind") == kind and d.get("metadata", {}).get("name") == name:
            return d
    return None

# The same derivation the template performs: the configured release channel
# decides which pack URLs the Job may be handed.
source = ((values.get("system") or {}).get("updates") or {}).get("source") \
    or "https://api.github.com/repos/AessemOps/Naslos-Linux/releases"
github = re.match(r"^https://api\.github\.com/repos/([^/]+/[^/]+)", source)
if github:
    pack_prefix = f"https://github.com/{github.group(1)}/releases/download/"
else:
    host = re.match(r"^https://[^/]+", source)
    pack_prefix = f"{host.group(0)}/" if host else source

# C-1a: the arg allowlist must admit exactly the flags job_spec emits. The
# check used to grep a truncated regex, so the policy could deny every upgrade
# while CI stayed green.
vap = find("ValidatingAdmissionPolicy", "naslos-upgrader-guard")
assert vap, "upgrader ValidatingAdmissionPolicy missing"
expr = "\n".join(v.get("expression", "") for v in vap["spec"]["validations"])
match = re.search(r"a\.matches\('([^']+)'\)", expr)
assert match, "the upgrader policy has no arg allowlist"
allow = re.compile(match.group(1))
flags = [
    "--op", "--operation-id", "--from", "--version", "--pack-url",
    "--sha256", "--pack-sig-url", "--pack-pubkey", "--pack-file",
    "--pack-sig-file", "--namespace", "--release",
]
for flag in flags:
    assert allow.search(flag), f"the upgrader arg allowlist denies {flag} (C-1a)"
# Negative control: it is a flag set, not a prefix match.
for bad in ("--privileged", "--pack-url-evil", "--command", "--mount"):
    assert not allow.search(bad), f"the upgrader arg allowlist admits {bad}"

# C-1a follow-up: the policy pins the values, not just the flag names. An
# attacker with the upgrader ServiceAccount must not be able to point the
# operation at an arbitrary pack. With no pack key configured, the Job must use
# the URL-only layout (20 args) with empty signature values: the cached file is
# writable by the API pod and is not a trust anchor without a signature.
for fragment in (
    "c.args.size() == 20",
    "c.args[8] == '--pack-url'",
    f"c.args[9].startsWith('{pack_prefix}')",
    "c.args[11].matches('^[0-9a-f]{64}$')",
    "c.args[13] == ''",
    "c.args[14] == '--pack-pubkey'",
    "c.args[15] == ''",
    "c.args[17] == 'naslos'",
    "c.args[19] == 'naslos'",
):
    assert fragment in expr, f"upgrader policy is missing value pin {fragment!r}"
# The rendered policy takes exactly one layout branch, and the cached pack is
# not admitted without a signature key.
assert expr.count("c.args.size() ==") == 1, expr
assert "c.args.size() == 24" not in expr, "cached pack admitted without a key"
assert "c.args[20]" not in expr, "cached pack path admitted without a key"
assert "c.args[13] != ''" not in expr, "strict signature mode must be opt-in"

# The API builds the Job from SYSTEM_UPDATES_PACK_PUBKEY; it must be wired even
# when signature mode is off (empty value), or enabling it denies every Job.
api = find("Deployment", "naslos-api")
assert api, "API Deployment missing"
api_env = {
    e["name"]: e.get("value")
    for e in api["spec"]["template"]["spec"]["containers"][0].get("env", [])
}
assert api_env.get("SYSTEM_UPDATES_PACK_PUBKEY") == "", \
    api_env.get("SYSTEM_UPDATES_PACK_PUBKEY")

# C-1b: containment. Each of these closes a way to run arbitrary code with the
# cluster-admin ServiceAccount: a shell probe, a lifecycle hook, envFrom, a
# privileged container, an added capability, a container-level identity
# override, or a Secret/claim that is not the chart-configured one.
for fragment in (
    "command == ['naslos-upgrade']",
    "!has(c.lifecycle)",
    "!has(c.livenessProbe)",
    "!has(c.readinessProbe)",
    "!has(c.startupProbe)",
    "!has(c.envFrom)",
    "!has(e.valueFrom)",
    "!has(c.securityContext.privileged)",
    "c.securityContext.capabilities.add.size() == 0",
    "!has(c.securityContext.runAsUser)",
    "!has(c.securityContext.runAsGroup)",
    "!has(c.securityContext.runAsNonRoot)",
    "!has(c.securityContext.seccompProfile)",
    "v.secret.secretName == 'naslos-talosconfig'",
    "v.secret.items[0].key == 'talosconfig'",
    "v.persistentVolumeClaim.claimName == 'naslos-shares-config'",
    "!has(m.subPath)",
    "m.mountPath == '/var/run/secrets/talos.dev'",
    "object.spec.restartPolicy == 'Never'",
    "object.spec.securityContext.runAsGroup == 65532",
    "object.spec.securityContext.fsGroup == 65532",
    "'SYSTEM_UPDATES_SOURCE'",
):
    assert fragment in expr, f"upgrader policy is missing {fragment!r}"

# C-1c follow-up: the API server injects the ServiceAccount token projection
# before admission, so the exact injected shape must be admitted. The negative
# case is structural: the only prefix-based admission is `kube-api-access-`
# with the pinned three-source projection, and every other volume name is an
# exact literal, so a differently-named injected volume matches nothing.
for fragment in (
    "v.name.startsWith('kube-api-access-')",
    "has(v.projected)",
    "v.projected.sources.size() == 3",
    "v.projected.sources[0].serviceAccountToken.path == 'token'",
    "v.projected.sources[1].configMap.name == 'kube-root-ca.crt'",
    "v.projected.sources[1].configMap.items[0].key == 'ca.crt'",
    "v.projected.sources[2].downwardAPI.items[0].path == 'namespace'",
    "v.projected.sources[2].downwardAPI.items[0].fieldRef.fieldPath == 'metadata.namespace'",
    "m.name.startsWith('kube-api-access-')",
    "m.mountPath == '/var/run/secrets/kubernetes.io/serviceaccount'",
):
    assert fragment in expr, f"upgrader policy does not admit the injected token: {fragment!r}"
assert re.findall(r"v\.name\.startsWith\('([^']+)'\)", expr) == ["kube-api-access-"], expr
assert re.findall(r"m\.name\.startsWith\('([^']+)'\)", expr) == ["kube-api-access-"], expr
assert re.findall(r"v\.name == '([^']+)'", expr) == ["tmp", "talosconfig", "state"], expr
assert re.findall(r"m\.name == '([^']+)'", expr) == ["tmp", "talosconfig", "state"], expr

# The API creates the upgrader Job with kubectl apply, so its namespaced
# Role must include patch (the 0.3.3 live upgrade failed without it).
role = find("Role", "naslos-api-system")
assert role, "API system Role missing"
assert any(
    "batch" in rule.get("apiGroups", [])
    and "jobs" in rule.get("resources", [])
    and "patch" in rule.get("verbs", [])
    for rule in role.get("rules", [])
), "naslos-api-system Role cannot patch jobs"

# C-1c: the Job is handed the cached pack on the state volume, and a fallback
# egress policy selects its pod so a missing cache can still download over 443.
sysop = find("NetworkPolicy", "naslos-system-op-egress")
assert sysop, "the upgrader Job has no egress policy (C-1c)"
assert sysop["spec"]["podSelector"]["matchLabels"].get("app.kubernetes.io/name") == "naslos-system-op", \
    sysop["spec"]["podSelector"]
ports = {p.get("port") for rule in sysop["spec"]["egress"] for p in rule.get("ports", [])}
assert 443 in ports, ports
print("system upgrade render ok")
PY
  rm -f "$f"
  # Signature mode: a padded key (e.g. a --set-file trailing newline) must be
  # trimmed once and used everywhere, and the policy must require the pinned
  # key plus the cached layout.
  key="AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
  kv=$(mktemp) || return 1
  printf 'system:\n  updates:\n    packPubkey: "  %s  "\n' "$key" >"$kv"
  f2=$(mktemp) || { rm -f "$kv"; return 1; }
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" \
    -f "$root/charts/naslos/values-installer.yaml" \
    -f "$kv" \
    --set release.profile=installer \
    --set release.naslosVersion=0.3.0 \
    --set release.chartVersion=0.3.0 \
    --set release.talosVersion=v1.15.0 \
    --set release.schematicId=abc \
    --set release.kubernetesVersion=v1.37.0 >"$f2" 2>/dev/null; then
    rm -f "$f2" "$kv"
    return 1
  fi
  python3 - "$f2" "$key" <<'PY' || rc=1
import sys, yaml
import os as _os, sys as _sys; _sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
key = sys.argv[2]

def find(kind, name):
    for d in docs:
        if d.get("kind") == kind and d.get("metadata", {}).get("name") == name:
            return d
    return None

vap = find("ValidatingAdmissionPolicy", "naslos-upgrader-guard")
assert vap, "upgrader ValidatingAdmissionPolicy missing"
expr = "\n".join(v.get("expression", "") for v in vap["spec"]["validations"])
for fragment in (
    "c.args.size() == 24",
    "c.args[20] == '--pack-file'",
    "c.args[21] == '/var/lib/naslos/updates/pack-' + c.args[7] + '.tar.gz'",
    "c.args[22] == '--pack-sig-file'",
    "c.args[23] == c.args[21] + '.sig'",
    "c.args[13] != ''",
    "c.args[13].startsWith(",
    "c.args[14] == '--pack-pubkey'",
    f"c.args[15] == '{key}'",
):
    assert fragment in expr, f"strict signature mode is missing {fragment!r}"
assert "c.args.size() == 20" not in expr, expr
assert f"'{key}  '" not in expr, "the pinned key must be trimmed"

api = find("Deployment", "naslos-api")
assert api, "API Deployment missing"
api_env = {
    e["name"]: e.get("value")
    for e in api["spec"]["template"]["spec"]["containers"][0].get("env", [])
}
assert api_env.get("SYSTEM_UPDATES_PACK_PUBKEY") == key, \
    api_env.get("SYSTEM_UPDATES_PACK_PUBKEY")
print("strict signature render ok")
PY
  rm -f "$f2" "$kv"
  # Mirror channel: the policy prefix follows the configured host (host root,
  # matching the Job's pack_url_allowed host check) and the API env carries the
  # same source the Job receives at runtime.
  src="https://mirror.example/naslos/releases.json"
  f3=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" \
    -f "$root/charts/naslos/values-installer.yaml" \
    --set release.profile=installer \
    --set release.naslosVersion=0.3.0 \
    --set release.chartVersion=0.3.0 \
    --set release.talosVersion=v1.15.0 \
    --set release.schematicId=abc \
    --set release.kubernetesVersion=v1.37.0 \
    --set system.updates.source="$src" >"$f3" 2>/dev/null; then
    rm -f "$f3"
    return 1
  fi
  python3 - "$f3" "$src" <<'PY' || rc=1
import sys, yaml
import os as _os, sys as _sys; _sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
src = sys.argv[2]

def find(kind, name):
    for d in docs:
        if d.get("kind") == kind and d.get("metadata", {}).get("name") == name:
            return d
    return None

vap = find("ValidatingAdmissionPolicy", "naslos-upgrader-guard")
assert vap, "upgrader ValidatingAdmissionPolicy missing"
expr = "\n".join(v.get("expression", "") for v in vap["spec"]["validations"])
for fragment in (
    "c.args[9].startsWith('https://mirror.example/')",
    "c.args[13] == ''",
    "c.args[15] == ''",
    "'SYSTEM_UPDATES_SOURCE'",
):
    assert fragment in expr, f"mirror channel is missing {fragment!r}"

api = find("Deployment", "naslos-api")
assert api, "API Deployment missing"
api_env = {
    e["name"]: e.get("value")
    for e in api["spec"]["template"]["spec"]["containers"][0].get("env", [])
}
assert api_env.get("SYSTEM_UPDATES_SOURCE") == src, api_env.get("SYSTEM_UPDATES_SOURCE")
print("mirror channel render ok")
PY
  rm -f "$f3"
  return "$rc"
}

# FR-INSTALL-13 (part 1): the chart's digest mechanism must render. With a
# `sha256:` digest set for every chart image, `helm template` of the installer
# profile must emit `repository@sha256:...` and no longer the tag - this is what
# the digest-pinned pack relies on (VER-2).
check_image_digest_render() {
  hex=$(printf 'a%.0s' $(seq 64))
  f=$(mktemp) || return 1
  if ! helm template naslos "$root/charts/naslos" -n naslos \
    -f "$root/charts/naslos/values.yaml" -f "$root/charts/naslos/values-installer.yaml" \
    --set api.image.digest="sha256:$hex" \
    --set agent.image.digest="sha256:$hex" \
    --set ui.image.digest="sha256:$hex" \
    --set shares.smb.image.digest="sha256:$hex" \
    --set shares.nfs.image.digest="sha256:$hex" \
    --set terminal.image.digest="sha256:$hex" \
    --set virt.image.digest="sha256:$hex" \
    --set files.image.digest="sha256:$hex" \
    --set openldap.image="ghcr.io/aessemops/naslos-openldap@sha256:$hex" \
    >"$f" 2>/dev/null; then
    rm -f "$f"
    return 1
  fi
  ok=1
  for repo in naslos-api naslos-agent naslos-ui naslos-samba naslos-nfs naslos-terminal naslos-vmd naslos-files naslos-openldap; do
    grep -qF "ghcr.io/aessemops/${repo}@sha256:${hex}" "$f" || ok=0
  done
  # The digest must win over the tag: no chart image may keep a `:tag` form,
  # independent of the current release version.
  if grep -qE 'ghcr\.io/aessemops/naslos-(api|agent|ui|samba|nfs|terminal|vmd|files|openldap):[^ @"]' "$f"; then
    ok=0
  fi
  rm -f "$f"
  [ "$ok" -eq 1 ]
}

# FR-INSTALL-13 (part 2): the pack build must pin every chart image by digest
# when a map is supplied, record the same map in metadata.json.images, render,
# and fail closed when a component is missing. This is the test paired with the
# spec MUST.
check_pack_digest_pinning() {
  hex=$(printf 'a%.0s' $(seq 64))
  d=$(mktemp -d) || return 1
  cat >"$d/digests.json" <<EOF
{
  "api": "ghcr.io/aessemops/naslos-api@sha256:${hex}",
  "agent": "ghcr.io/aessemops/naslos-agent@sha256:${hex}",
  "ui": "ghcr.io/aessemops/naslos-ui@sha256:${hex}",
  "samba": "ghcr.io/aessemops/naslos-samba@sha256:${hex}",
  "nfs": "ghcr.io/aessemops/naslos-nfs@sha256:${hex}",
  "terminal": "ghcr.io/aessemops/naslos-terminal@sha256:${hex}",
  "vmd": "ghcr.io/aessemops/naslos-vmd@sha256:${hex}",
  "files": "ghcr.io/aessemops/naslos-files@sha256:${hex}",
  "openldap": "ghcr.io/aessemops/naslos-openldap@sha256:${hex}"
}
EOF
  if ! IMAGE_DIGESTS_FILE="$d/digests.json" "$root/scripts/build-install-pack.sh" "$d/ok" >/dev/null 2>&1; then
    rm -rf "$d"
    return 1
  fi
  python3 - "$d/ok" "$hex" <<'PY'
import glob, json, os, sys, tarfile, yaml

d, hex = sys.argv[1], sys.argv[2]
tars = glob.glob(os.path.join(d, "naslos-install-pack-*.tar.gz"))
assert len(tars) == 1, f"expected exactly one tarball, got {tars}"
with tarfile.open(tars[0]) as tf:
    tf.extractall(os.path.join(d, "x"))
root = glob.glob(os.path.join(d, "x", "naslos-install-pack-*"))[0]
m = json.load(open(os.path.join(root, "metadata.json")))
assert m["formatVersion"] == 1, "the images map must be additive (formatVersion stays 1)"
images = m.get("images")
assert isinstance(images, dict) and len(images) == 9, f"metadata.images must pin 9 images: {images!r}"
for comp, ref in images.items():
    assert ref == f"ghcr.io/aessemops/naslos-{comp}@sha256:{hex}", f"bad metadata image {comp}: {ref}"

v = yaml.safe_load(open(os.path.join(root, "charts/naslos/values-installer.yaml")))
for comp, path in [("api", ("api", "image")), ("agent", ("agent", "image")),
                   ("ui", ("ui", "image")), ("samba", ("shares", "smb", "image")),
                   ("nfs", ("shares", "nfs", "image")), ("terminal", ("terminal", "image")),
                   ("vmd", ("virt", "image")), ("files", ("files", "image"))]:
    node = v
    for key in path:
        node = node[key]
    assert node.get("digest") == f"sha256:{hex}", f"{'.'.join(path)}.digest not pinned: {node!r}"
    assert node.get("repository") == f"ghcr.io/aessemops/naslos-{comp}", \
        f"{'.'.join(path)}.repository wrong: {node.get('repository')!r}"
assert v["openldap"]["image"] == f"ghcr.io/aessemops/naslos-openldap@sha256:{hex}", \
    f"openldap.image not pinned: {v['openldap']['image']!r}"
print("pack digest pinning ok")
PY
  rc=$?
  if [ "$rc" -ne 0 ]; then
    rm -rf "$d"
    return "$rc"
  fi
  # A missing component must fail the build (fail closed).
  python3 - "$d/digests.json" "$d/partial.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
d.pop("agent", None)
json.dump(d, open(sys.argv[2], "w"))
PY
  if IMAGE_DIGESTS_FILE="$d/partial.json" "$root/scripts/build-install-pack.sh" "$d/bad" >/dev/null 2>&1; then
    printf 'pack build accepted a partial digest map (must fail closed)\n'
    rm -rf "$d"
    return 1
  fi
  rm -rf "$d"
  return 0
}

# N4 leak guard (FR-NB-14/15): a Private app must never get a public DNS
# record and must never render a route without an allowlist. The Rust matrix
# tests assert the behaviour; this grep-style guard fails if a future edit
# introduces a CNAME call into the Private reconcile path or drops the
# Private allowlist in routing.
check_private_exposure_no_public_record() {
  python3 - "$root" <<'PY'
import pathlib, re, sys
root = pathlib.Path(sys.argv[1])
dns = (root / "rust/api/src/dnsrecords.rs").read_text()
routing = (root / "rust/api/src/routing.rs").read_text()
apps = (root / "rust/api/src/apps.rs").read_text()

assert "enum ExposureLevel" in apps and "SUPPORTED_EXPOSURE_LEVELS" in apps, \
    "exposure level model is missing"
match = re.search(r"async fn reconcile_private\(([\s\S]*?)\n    async fn reconcile_public\(", dns)
assert match, "reconcile_private path not found"
private_body = match.group(1)
assert "reconcile_host_with_api" in private_body, \
    "Private must reconcile its A record through reconcile_host_with_api"
for forbidden in ("create_cname", "update_cname", "reconcile_public", "app_records_ddns_entry"):
    assert forbidden not in private_body, \
        f"Private exposure path references {forbidden} (leak risk)"
assert "ExposureLevel::Private =>" in dns and "reconcile_private" in dns, \
    "exposure level dispatch does not route Private to reconcile_private"
assert "ExposureLevel::Private =>" in routing, \
    "routing has no Private allowlist branch"
assert "private but no NetBird CIDR is configured" in routing and \
    "ip_allowlist_middleware(spec, &allow_cidrs)" in routing, \
    "Private routing must always install the LAN+NetBird allowlist"
assert "app_records_ddns_entry" in dns.split("async fn reconcile_public(", 1)[1], \
    "Public must keep the existing DDNS CNAME path"
print("private exposure leak guard ok")
PY
}

# The agent and API are Rust (`rust/` is a cargo workspace with the
# `naslos-agent` and `naslos-api` crates).
if [ -d "$root/rust" ]; then
  run "private exposure never publishes a public record (N4 leak guard)" check_private_exposure_no_public_record
  cd "$root/rust" || exit 1
  if have cargo; then
    # rustfmt/clippy live in toolchain components, installed in CI; skip (not
    # fail) where they are absent, like every other optional tool here.
    if cargo fmt --version >/dev/null 2>&1; then
      run "cargo fmt --check (rust workspace)" cargo fmt --all -- --check
    else
      skip "cargo fmt --check (rust workspace)" "rustfmt not installed (rustup component add rustfmt)"
    fi
    if cargo clippy --version >/dev/null 2>&1; then
      run "cargo clippy (rust workspace)" cargo clippy --all-targets -- -D warnings
    else
      skip "cargo clippy (rust workspace)" "clippy not installed (rustup component add clippy)"
    fi
    run "cargo test (rust workspace)" cargo test --release --locked
    if have cargo-audit; then
      run "cargo audit (rust workspace)" cargo audit --ignore RUSTSEC-2023-0071 --ignore RUSTSEC-2026-0387
    else
      skip "cargo audit" "cargo-audit not installed (cargo install cargo-audit)"
    fi
    if have cargo-deny; then
      run "cargo deny (advisories, bans, licenses, sources)" cargo deny check advisories bans licenses sources
    else
      skip "cargo deny" "cargo-deny not installed (cargo install cargo-deny)"
    fi
  else
    skip "cargo (rust workspace)" "cargo is not installed"
  fi
fi

# --- UI ---------------------------------------------------------------------
cd "$root/ui" || exit 1
if have npm; then
  if [ -f package-lock.json ]; then
    run "npm audit (prod)" npm audit --omit=dev
  else
    skip "npm audit" "no package-lock.json"
  fi
  if [ -d node_modules ]; then
    run "svelte-check" npm run check --silent
    if [ -x node_modules/.bin/playwright ] && [ -f scripts/run-mocked-tests.mjs ] && node -e "const fs=require('fs'),{chromium}=require('@playwright/test');process.exit(fs.existsSync(chromium.executablePath())?0:1)" >/dev/null 2>&1; then
      run "ui mocked tests" npm run test:mocked
    else
      skip "ui mocked tests" "playwright chromium browser not installed (run npx playwright install chromium; CI runs ui-mocked job)"
    fi
  else
    skip "svelte-check" "run npm ci first"
  fi
else
  skip "npm" "npm is not installed"
fi

# --- Chart and secrets ------------------------------------------------------
cd "$root" || exit 1
if have helm; then
  # --set openldap.bindPassword: the chart intentionally fails closed when the
  # naslos-openldap Secret cannot be looked up (helm template/lint have no
  # cluster), so a throwaway value lets the render proceed (AUDIT-H1).
  run "helm lint" helm lint charts/naslos \
    -f charts/naslos/values.yaml -f charts/naslos/values-vm.yaml \
    --set openldap.bindPassword=lint-only
  # FR-INSTALL: the installer profile must render (no install-time `fail`) and
  # must not reference the private VM registry.
  run "helm lint (installer profile, FR-INSTALL)" helm lint charts/naslos \
    -f charts/naslos/values.yaml -f charts/naslos/values-installer.yaml
  run "vmd LAN bridge chart contract (FR-VMT-04)" check_vmd_lan_bridge
  run "install pack builds + checksums (FR-INSTALL)" check_install_pack
  run "talos/kubectl pins match the pack (FR-UPD)" scripts/check-system-pins.sh
  run "pack cert-manager material matches the pinned charts" check_cert_manager_vendor
  run "chart images render by digest (FR-INSTALL-13)" check_image_digest_render
  run "system upgrade plumbing renders (FR-UPD)" check_system_upgrade_render
  run "install pack pins image digests (FR-INSTALL-13)" check_pack_digest_pinning
  # C-4/R13: the app-isolation boundary (Helm Role, admission policy, Traefik
  # plugin) has its own render assertions; they were not wired into either
  # audit.sh or CI, so a values/template edit could undo them silently.
  # The isolation script is not committed with the executable bit, so it
  # runs through `sh` regardless of file mode.
  run "app isolation chart assertions (C-4)" sh scripts/test-app-isolation.sh
  run "authelia ldap password is a Secret file (AUDIT-M3)" check_authelia_ldap_secret
  run "authelia SSO fragments + scoped RBAC (FR-APP-15)" check_authelia_sso_fragments
  run "network policy intent (AUDIT-M4)" check_network_policies
  # AUDIT-M4 (fresh install): bootstrap/vm/naslos-vm.yaml must carry the Cilium
  # inline manifest, flannel deletion, kube-proxy disable and DNS fix, and must
  # be current with bootstrap/cilium/cilium.yaml. Without this a fresh install
  # silently generates stock Talos + flannel (the patch file is what ships).
  run "talos patch ships cilium (AUDIT-M4)" check_talos_patch
  run "grafana stays removed (AUDIT-H4/PF-M3)" check_no_grafana
  run "strict chart-render YAML loader self-test" python3 "$root/scripts/audit_yaml.py"
  run "security hardening renders (auth/KEK)" check_security_rendering
  run "api deployment renders with every optional feature off" check_all_off_volumes
  run "installer profile owns KEK and gates files LDAP secret" check_installer_profile_secrets
  run "OpenLDAP TLS SAN validation inspects DER + legacy opt-out" check_openldap_tls_san_guard
  run "build integrity (checksums, host keys, lockfile)" check_build_integrity
  run "all Dockerfile FROM bases are digest-pinned (C-6)" check_dockerfile_base_pins
  run "agent smartctl is pinned and /sys is mounted" check_agent_smartctl
  run "files extractor tooling + sqlite-vec pins (FR-RAG)" check_files_extractor_tooling
else
  skip "helm lint" "helm is not installed"
fi
if have gitleaks; then
  # `gitleaks detect` is history-only and was mislabeled "tree + history" here,
  # which let a committed-but-never-committed-later secret slip. Scan both: the
  # working tree (catches new leaks pre-commit) and git history (PF-H1).
  run "gitleaks (working tree)" gitleaks dir . --no-banner --redact
  run "gitleaks (git history)" gitleaks git . --config .gitleaks-history.toml --no-banner --redact
else
  skip "gitleaks" "not installed (download the gitleaks CLI release)"
fi

printf '\n== summary ==\n'
if [ "$fails" -eq 0 ]; then
  echo "all checks passed"
else
  echo "$fails check(s) failed"
fi
exit "$fails"
