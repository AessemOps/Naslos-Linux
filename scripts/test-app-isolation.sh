#!/usr/bin/env bash
# Chart assertions for the app-isolation boundary (R-001/R-002/R-003).
#
# Renders the chart with the hardened app-isolation overlay and checks the
# security invariants that a values/template edit could silently undo:
#   - the Helm identity can never write Ingress/NetworkPolicy, traefik.io,
#     cert-manager.io, non-ClusterIP Services or platform Secrets (C-4);
#   - native Kubernetes Ingress is disabled;
#   - the admission policy and its binding exist;
#   - the Authelia session-cookie strip plugin is wired into Traefik.
#
# Usage: bash scripts/test-app-isolation.sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
chart="$root/charts/naslos"
# Strict render loader shared with scripts/audit.sh (rejects duplicate keys).
NASLOS_AUDIT_SCRIPTS="$root/scripts"
PYTHONDONTWRITEBYTECODE=1
export NASLOS_AUDIT_SCRIPTS PYTHONDONTWRITEBYTECODE

if ! command -v helm >/dev/null 2>&1; then
  echo "helm not found; skipping app-isolation chart assertions" >&2
  exit 0
fi

out=$(mktemp)
trap 'rm -f "$out"' EXIT

helm template naslos "$chart" -n naslos \
  -f "$chart/values.yaml" \
  -f "$chart/values-vm.yaml" \
  --set openldap.bindPassword=lint-only >"$out"

python3 - "$out" <<'PY'
import sys
import yaml

import os as _os; sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])

def fail(msg):
    print(f"FAIL: {msg}")
    raise SystemExit(1)

def by_kind(kind):
    return [d for d in docs if d.get("kind") == kind]

# R-001: the reduced Helm identity has no networking writes.
for kind in ("Role", "ClusterRole"):
    for role in by_kind(kind):
        if role.get("metadata", {}).get("name", "") not in (
            "naslos-helm-apps",
            "naslos-helm-workloads",
        ):
            continue
        for rule in role.get("rules", []):
            groups = rule.get("apiGroups", [])
            resources = rule.get("resources", [])
            if "networking.k8s.io" in groups and (
                "ingresses" in resources or "networkpolicies" in resources
            ):
                fail(f"{kind}/{role['metadata']['name']} still grants {resources}")
            for forbidden in ("traefik.io", "cert-manager.io", "acme.cert-manager.io"):
                if forbidden in groups:
                    fail(f"{kind}/{role['metadata']['name']} grants {forbidden}")

# R-001/C-4: the admission policy denies the whole Helm exposure surface and is
# enforced (Deny), not audit-only.
policies = {d["metadata"]["name"]: d for d in by_kind("ValidatingAdmissionPolicy")}
binding = {
    d["metadata"]["name"]: d
    for d in by_kind("ValidatingAdmissionPolicyBinding")
}
pol = policies.get("naslos-helm-app-isolation")
if not pol:
    fail("ValidatingAdmissionPolicy/naslos-helm-app-isolation is missing")
ex = [v.get("expression", "") for v in pol.get("spec", {}).get("validations", [])]
ops = pol.get("spec", {}).get("matchConstraints", {}).get("resourceRules", [])
if not any("DELETE" in rule.get("operations", []) for rule in ops):
    fail("admission policy does not match DELETE (a Helm uninstall could remove reserved Secrets)")
if not any("networking.k8s.io" in e and "ingresses" in e for e in ex):
    fail("admission policy does not deny Helm Ingress/NetworkPolicy writes")
if not any("request.namespace" in e for e in ex):
    fail("admission policy does not reject cross-namespace metadata")
# On DELETE object is null and oldObject holds the resource being removed.
if not any("object == null" in e for e in ex):
    fail("admission policy does not guard object == null on DELETE")
if not any("oldObject.metadata.name" in e for e in ex):
    fail("admission policy does not read the secret name from oldObject on DELETE")
for needle, what in (
    ("traefik.io", "traefik.io IngressRoute/Middleware writes"),
    ("cert-manager.io", "cert-manager.io writes"),
    ("acme.cert-manager.io", "acme.cert-manager.io writes"),
    ("ClusterIP", "non-ClusterIP Services"),
    ("externalIPs", "Services with externalIPs"),
):
    if not any(needle in e for e in ex):
        fail(f"admission policy does not deny {what}")
if not any("secrets" in e for e in ex):
    fail("admission policy does not deny platform Secrets")
# The reserved list is enumerated (a blanket naslos-* prefix would also block
# app releases whose own names start with naslos-): every platform Secret
# name and the two API-managed prefixes must appear in the expression.
secret_expr = next((e for e in ex if "secrets" in e), "")
for reserved in (
    "naslos-proxy",
    "naslos-tls",
    "naslos-agent",
    "naslos-agent-tls",
    "naslos-agent-tls-ca",
    "naslos-vmd",
    "naslos-vmd-tls",
    "naslos-vmd-tls-ca",
    "naslos-files",
    "naslos-files-tls",
    "naslos-files-tls-ca",
    "naslos-files-ldap",
    "naslos-buddy",
    "naslos-buddy-kek",
    "naslos-authelia",
    "naslos-authelia-jwt",
    "naslos-authelia-notifier",
    "naslos-openldap",
    "naslos-openldap-tls",
    "naslos-openldap-ca",
    "naslos-talosconfig",
    "naslos-netbird-setup",
    "naslos-ups-credentials",
    "naslos-charts-deploy-key",
    "naslos-ddns-",
    "naslos-env-",
    "naslos-ai-",
    "naslos-dataset-key-",
):
    if f"'{reserved}'" not in secret_expr:
        fail(f"admission policy does not reserve the Secret {reserved}")
if "startsWith('naslos-')" in secret_expr:
    fail("admission policy uses the blanket naslos-* prefix, which blocks naslos-* release names")
b = binding.get("naslos-helm-app-isolation")
if not b:
    fail("ValidatingAdmissionPolicyBinding/naslos-helm-app-isolation is missing")
if "Deny" not in b.get("spec", {}).get("validationActions", []):
    fail("admission policy binding is not Deny-enforced")

# R-011: Traefik stays namespaced; every watched namespace gets a Role/RoleBinding
# (the Secret access in them is a documented residual, see values.yaml).
traefik_roles = {
    d["metadata"].get("namespace")
    for d in by_kind("Role")
    if d["metadata"]["name"] == "naslos-traefik"
}
traefik_bindings = {
    d["metadata"].get("namespace")
    for d in by_kind("RoleBinding")
    if d["metadata"]["name"] == "naslos-traefik"
}
for ns in ("naslos", "naslos-apps", "naslos-apps-priv", "naslos-app-1", "naslos-app-p1"):
    if ns not in traefik_roles or ns not in traefik_bindings:
        fail(f"Traefik Role/RoleBinding missing in {ns}")
if any(d["metadata"]["name"] == "naslos-traefik" for d in by_kind("ClusterRole")):
    fail("Traefik must not render a ClusterRole")
if any(d["metadata"]["name"] == "naslos-traefik" for d in by_kind("ClusterRoleBinding")):
    fail("Traefik must not render a ClusterRoleBinding")

# R-001: native Ingress provider/class is off; the CRD provider still serves
# the API's IngressRoutes and allows cross-namespace Service targets.
args = []
for dep in by_kind("Deployment"):
    spec = dep.get("spec", {}).get("template", {}).get("spec", {})
    for c in spec.get("containers", []):
        if "traefik" in c.get("image", ""):
            args.extend(c.get("args", []))
if not args:
    fail("traefik deployment not found")
if any(a.startswith("--providers.kubernetesingress") for a in args):
    fail("traefik still enables the native Ingress provider")
if "--providers.kubernetescrd.allowCrossNamespace=true" not in args:
    fail("traefik CRD provider does not allow cross-namespace Services")
if not any(a.startswith("--providers.kubernetescrd") for a in args):
    fail("traefik CRD provider is not enabled")

# FR-MCP/SEC: the MCP route matches exactly /mcp and /mcp/... so nothing
# else (e.g. /mcpfoo) is proxied without forwardAuth, and the Authelia
# bypass regex covers the same paths and nothing more.
mcp_routes = [
    r
    for d in by_kind("IngressRoute")
    if d["metadata"]["name"] == "naslos-mcp"
    for r in d.get("spec", {}).get("routes", [])
]
if not mcp_routes:
    fail("IngressRoute/naslos-mcp is missing (mcp.available should default on)")
for r in mcp_routes:
    match = r.get("match", "")
    if "Path(`/mcp`)" not in match or "PathPrefix(`/mcp/`)" not in match:
        fail(f"naslos-mcp matcher is not the exact /mcp pair: {match}")
    if "PathPrefix(`/mcp`)" in match:
        fail(f"naslos-mcp matcher still contains the bare PathPrefix(`/mcp`): {match}")
# The Authelia configuration is the `authelia-config` ConfigMap's
# configuration.yml. Parse it and compare the MCP bypass rule's resource list
# to the exact expected string: a widened regex (for example ^/mcp.* or
# ^/mcp([/?].*)?$) must fail, not merely lack the expected substring.
authelia_cms = [
    d for d in by_kind("ConfigMap") if d["metadata"]["name"] == "authelia-config"
]
if not authelia_cms:
    fail("ConfigMap/authelia-config is missing")
raw_cfg = authelia_cms[0].get("data", {}).get("configuration.yml", "")
# Authelia's own `{{ fileContent ".../rules.yml" | nindent 4 }}` directives
# inject the runtime SSO fragments; they are not YAML, so drop those
# placeholder lines before parsing the static rules.
static_cfg = "\n".join(
    line for line in raw_cfg.splitlines() if not line.strip().startswith("{{")
)
authelia_cfg = yaml.safe_load(static_cfg)
if not isinstance(authelia_cfg, dict):
    fail("authelia-config configuration.yml did not parse to a mapping")
mcp_bypass = [
    rule
    for rule in authelia_cfg.get("access_control", {}).get("rules", [])
    if any(str(res).startswith("^/mcp") for res in rule.get("resources", []))
]
if len(mcp_bypass) != 1:
    fail(f"expected exactly one Authelia MCP bypass rule, found {len(mcp_bypass)}")
mcp_rule = mcp_bypass[0]
if mcp_rule.get("policy") != "bypass":
    fail(f"the Authelia MCP rule is not a bypass: {mcp_rule.get('policy')!r}")
if mcp_rule.get("resources") != ["^/mcp(/.*)?$"]:
    fail(
        "the Authelia MCP bypass is not exactly ^/mcp(/.*)?$: "
        f"{mcp_rule.get('resources')!r}"
    )
if by_kind("IngressClass"):
    fail("an IngressClass is still created")

# R-003: the local plugin that strips the Authelia session cookie is declared
# and its source is shipped by the chart for Traefik to load.
if not any(
    a.startswith("--experimental.localPlugins.naslos-cookie-strip.moduleName=")
    and a.endswith("naslos/cookiestrip")
    for a in args
):
    fail("traefik does not load the naslos-cookie-strip local plugin")
plugin_cms = [
    c
    for c in by_kind("ConfigMap")
    if "local-plugin-naslos-cookie-strip" in c.get("metadata", {}).get("name", "")
]
if not plugin_cms:
    fail("the local plugin ConfigMap is missing")
if ".traefik.yml" not in plugin_cms[0].get("data", {}):
    fail("the local plugin manifest (.traefik.yml) is missing")
if "plugin.go" not in plugin_cms[0].get("data", {}):
    fail("the local plugin source (plugin.go) is missing")

# App-to-app default deny & NetBird CGNAT exclusion:
# Every per-app isolation NetworkPolicy and legacy shared-app allow policy must
# forbid wildcard cross-namespace `naslos.local/apps: "true"` traffic, allow
# same-namespace pods (`podSelector: {}`), and exclude 100.64.0.0/10 on
# privileged outbound Internet rules.
app_isolation_nps = [
    d for d in by_kind("NetworkPolicy")
    if d.get("metadata", {}).get("name") in (
        "naslos-app-isolation",
        "naslos-apps-allow",
        "naslos-apps-priv-allow",
    )
]
if not app_isolation_nps:
    fail("no app isolation NetworkPolicies rendered")
per_app_nps = [
    d for d in app_isolation_nps
    if d.get("metadata", {}).get("name") == "naslos-app-isolation"
]
if not per_app_nps:
    fail("no per-app naslos-app-isolation NetworkPolicies rendered")
per_app_priv_nps = [
    d for d in per_app_nps
    if d.get("metadata", {}).get("namespace", "").startswith("naslos-app-p")
]
if not per_app_priv_nps:
    fail("no privileged per-app naslos-app-isolation NetworkPolicies rendered")
for np in app_isolation_nps:
    ns = np["metadata"].get("namespace", "")
    name = np["metadata"].get("name", "")
    spec = np.get("spec", {})
    for direction, key in (("ingress", "from"), ("egress", "to")):
        for rule in spec.get(direction, []):
            for peer in rule.get(key, []):
                labels = peer.get("namespaceSelector", {}).get("matchLabels", {})
                if labels.get("naslos.local/apps") == "true":
                    fail(f"NetworkPolicy/{ns}/{name} still allows wildcard cross-app {direction} via naslos.local/apps=true")
    if name == "naslos-app-isolation":
        has_same_ns_in = any(
            peer == {"podSelector": {}}
            for rule in spec.get("ingress", [])
            for peer in rule.get("from", [])
        )
        has_same_ns_out = any(
            peer == {"podSelector": {}}
            for rule in spec.get("egress", [])
            for peer in rule.get("to", [])
        )
        if not (has_same_ns_in and has_same_ns_out):
            fail(f"NetworkPolicy/{ns}/{name} must keep same-namespace podSelector allow")
    for rule in spec.get("egress", []):
        for peer in rule.get("to", []):
            ipb = peer.get("ipBlock")
            if ipb and ipb.get("cidr") == "0.0.0.0/0":
                exc = ipb.get("except", [])
                for cidr in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "100.64.0.0/10"):
                    if cidr not in exc:
                        fail(f"NetworkPolicy/{ns}/{name} egress 0.0.0.0/0 missing except {cidr}: {exc}")

print("app-isolation chart assertions: ok")
PY

# R-003: execute the shipped plugin source when a Go toolchain is available.
# The plugin is interpreted by Traefik at runtime, so a compile-only check is
# not enough: drive it with a request and assert the cookie handling.
plugin_dir=$(mktemp -d)
trap 'rm -rf "$plugin_dir"; rm -f "$out"' EXIT
python3 - "$out" "$plugin_dir" <<'PY'
import sys
import yaml

import os as _os; sys.path.insert(0, _os.environ["NASLOS_AUDIT_SCRIPTS"]); from audit_yaml import load_render
docs = load_render(sys.argv[1])
for d in docs:
    name = d.get("metadata", {}).get("name", "")
    if d.get("kind") == "ConfigMap" and "local-plugin-naslos-cookie-strip" in name:
        for key, value in d.get("data", {}).items():
            with open(f"{sys.argv[2]}/{key}", "w") as fh:
                fh.write(value)
        break
PY
cat >"$plugin_dir/plugin_test.go" <<'GO'
package cookiestrip

import (
	"context"
	"net/http"
	"net/http/httptest"
	"testing"
)

func run(t *testing.T, cookie string) string {
	t.Helper()
	var got string
	next := http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
		got = r.Header.Get("Cookie")
	})
	h, err := New(context.Background(), next, CreateConfig(), "test")
	if err != nil {
		t.Fatal(err)
	}
	req := httptest.NewRequest(http.MethodGet, "http://app.example/", nil)
	if cookie != "" {
		req.Header.Set("Cookie", cookie)
	}
	h.ServeHTTP(httptest.NewRecorder(), req)
	return got
}

func TestStripsOnlyTheAutheliaSessionCookie(t *testing.T) {
	if got := run(t, "authelia_session=abc; theme=dark"); got != "theme=dark" {
		t.Fatalf("cookie = %q, want %q", got, "theme=dark")
	}
}

func TestRemovesTheHeaderWhenOnlyTheSessionCookieIsPresent(t *testing.T) {
	if got := run(t, "authelia_session=abc"); got != "" {
		t.Fatalf("cookie = %q, want empty", got)
	}
}

func TestLeavesOtherCookiesAlone(t *testing.T) {
	if got := run(t, "theme=dark"); got != "theme=dark" {
		t.Fatalf("cookie = %q, want %q", got, "theme=dark")
	}
}
GO
if command -v go >/dev/null 2>&1; then
  (cd "$plugin_dir" && GO111MODULE=on GOFLAGS=-mod=mod go test ./... >/dev/null)
  echo "cookie-strip plugin tests: ok"
else
  echo "go not found; skipped cookie-strip plugin execution test" >&2
fi
