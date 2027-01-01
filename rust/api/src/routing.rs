//! Traefik exposure layer for installed apps (port of `api/internal/routing`).
//! One IngressRoute per app plus the middlewares it references, rendered in the
//! platform apps namespace (next to the domain TLS Secrets) and targeting the
//! app Service in its own namespace. The per-app Internet-egress NetworkPolicy
//! stays in the app namespace.

use std::sync::Arc;

use crate::apps::{DiscoveredService, Record, Router};

pub const FORWARD_AUTH_NAME: &str = "naslos-app-forwardauth-authelia";
/// forwardAuth middleware for a Private host on the managed domain when it
/// differs from the app base domain (its `authelia_url` points at the managed
/// domain's portal so the cookie is scoped to that host).
pub const FORWARD_AUTH_PRIVATE_NAME: &str = "naslos-app-forwardauth-authelia-managed";
/// Label selecting the owner/role of an app IngressRoute. The `.private`
/// separator cannot appear in a release name, so the extra Private route can
/// never collide with another app's main route.
pub const ROUTE_ROLE_LABEL: &str = "naslos.local/route-role";

/// Name of the separate Private-host IngressRoute. Release names cannot
/// contain `.`, so `{name}.private` cannot collide with an app named
/// `{name}-private`.
pub fn private_route_name(name: &str) -> String {
    format!("{name}.private")
}
pub const SECURITY_HEADERS_NAME: &str = "naslos-app-security-headers";
/// Deletes the parent-domain Authelia session cookie before the app backend
/// sees it (R-003). The plugin is shipped by the chart as a Traefik local
/// plugin; the middleware is rendered next to the route.
pub const STRIP_AUTH_COOKIE_NAME: &str = "naslos-app-strip-authelia-cookie";
/// Key of the chart-shipped Traefik local plugin used by the middleware.
pub const STRIP_AUTH_COOKIE_PLUGIN: &str = "naslos-cookie-strip";
pub const PORTAL_EXTERNAL_SERVICE_NAME: &str = "naslos-authelia-portal";
pub const PORTAL_LABEL_KEY: &str = "naslos.local/sso-portal";

/// Everything needed to render one app's route.
#[derive(Debug, Clone, Default)]
pub struct Spec {
    pub name: String,
    /// Namespace the app's workloads run in (the Service target).
    pub namespace: String,
    /// Namespace the API's IngressRoute and middlewares are written to. It is
    /// the platform apps namespace, where the domain TLS Secrets live, so the
    /// wildcard private key is never copied into an app namespace (R-002).
    /// Empty means "same as `namespace`".
    pub route_namespace: String,
    pub subdomain: String,
    pub base_domain: String,
    /// D9 exposure level (Local/Private/Public).
    pub level: crate::apps::ExposureLevel,
    /// Selected managed DNS domain base for Private's `<app>.<domain>` host.
    pub managed_domain: String,
    pub tls: bool,
    pub auth: bool,
    pub local_only: bool,
    /// Path prefixes that require forwardAuth even when `auth` is false.
    pub protected_paths: Vec<String>,
    /// Whether the app may reach the public Internet. The base namespace
    /// policy grants only DNS + app-to-app; this adds an additive allow.
    pub internet: bool,
    pub service: String,
    pub port: i64,
    pub scheme: String,
    pub tls_secret: String,
    /// Wildcard TLS Secret for the selected managed domain, used by the
    /// Private host's own IngressRoute when it differs from `base_domain`.
    pub private_tls_secret: String,
    pub authelia_service: String,
    pub authelia_port: i64,
    pub authelia_namespace: String,
    pub local_only_cidr: String,
    /// NetBird overlay CIDR list (CSV) for Private routes (FR-NB-15).
    pub netbird_cidr: String,
}

impl Spec {
    /// The fully-qualified host, or `""` when there is no subdomain.
    pub fn host(&self) -> String {
        if self.subdomain.is_empty() || self.base_domain.is_empty() {
            String::new()
        } else {
            format!("{}.{}", self.subdomain, self.base_domain)
        }
    }

    /// The Private remote host `<subdomain>.<managed-domain>`, or `""` when
    /// either part is unavailable.
    pub fn private_host(&self) -> String {
        let subdomain = self.subdomain.trim();
        let domain = self.managed_domain.trim().to_ascii_lowercase();
        if subdomain.is_empty() || domain.is_empty() {
            String::new()
        } else {
            format!("{}.{}", subdomain.to_ascii_lowercase(), domain)
        }
    }

    /// The namespace that holds the route and its middlewares.
    pub fn route_namespace(&self) -> &str {
        if self.route_namespace.is_empty() {
            &self.namespace
        } else {
            &self.route_namespace
        }
    }
}

/// Validate the path prefixes that may be guarded by forwardAuth. They are
/// interpolated into a Traefik rule, so only a conservative path alphabet is
/// allowed.
pub fn validate_protected_paths(paths: &[String]) -> Result<(), String> {
    for path in paths {
        if !path.starts_with('/') || path.len() < 2 {
            return Err(format!(
                "protected path {path:?} must be a path starting with '/'"
            ));
        }
        if !path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.' | '~'))
        {
            return Err(format!(
                "protected path {path:?} contains characters that are not allowed"
            ));
        }
    }
    Ok(())
}

/// Render the IngressRoute and middlewares for a spec.
pub fn render(spec: &Spec) -> Result<Vec<serde_json::Value>, String> {
    let level = if spec.level == crate::apps::ExposureLevel::Public && spec.local_only {
        crate::apps::ExposureLevel::Local
    } else {
        spec.level
    };
    if level == crate::apps::ExposureLevel::Private && !spec.tls {
        return Err(format!("app {:?} is private but TLS is off", spec.name));
    }
    let base_domain = spec.base_domain.trim().to_ascii_lowercase();
    let managed_domain = spec.managed_domain.trim().to_ascii_lowercase();
    let local_host = spec.host();
    let private_host = if level == crate::apps::ExposureLevel::Private {
        spec.private_host()
    } else {
        String::new()
    };
    if local_host.is_empty() && private_host.is_empty() {
        return Ok(Vec::new());
    }
    struct HostTarget {
        host: String,
        domain: String,
        tls_secret: String,
        auth_name: String,
        route_name: String,
    }
    let mut targets: Vec<HostTarget> = Vec::new();
    let distinct_private = level == crate::apps::ExposureLevel::Private
        && !private_host.is_empty()
        && !private_host.eq_ignore_ascii_case(&local_host);
    if distinct_private {
        if !local_host.is_empty() {
            targets.push(HostTarget {
                host: local_host.clone(),
                domain: base_domain.clone(),
                tls_secret: spec.tls_secret.clone(),
                auth_name: FORWARD_AUTH_NAME.to_string(),
                route_name: spec.name.clone(),
            });
        }
        targets.push(HostTarget {
            host: private_host,
            domain: managed_domain.clone(),
            tls_secret: spec.private_tls_secret.clone(),
            auth_name: FORWARD_AUTH_PRIVATE_NAME.to_string(),
            route_name: private_route_name(&spec.name),
        });
    } else if !local_host.is_empty() {
        targets.push(HostTarget {
            host: local_host,
            domain: base_domain.clone(),
            tls_secret: spec.tls_secret.clone(),
            auth_name: FORWARD_AUTH_NAME.to_string(),
            route_name: spec.name.clone(),
        });
    } else if !private_host.is_empty() {
        targets.push(HostTarget {
            host: private_host,
            domain: managed_domain.clone(),
            tls_secret: spec.private_tls_secret.clone(),
            auth_name: FORWARD_AUTH_PRIVATE_NAME.to_string(),
            route_name: spec.name.clone(),
        });
    }
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    if spec.service.is_empty() || spec.port <= 0 {
        return Err(format!(
            "app {:?} has no route target service/port",
            spec.name
        ));
    }
    validate_protected_paths(&spec.protected_paths)?;
    let scheme = if spec.scheme.is_empty() {
        "http"
    } else {
        &spec.scheme
    };

    // A public app can still have specific paths behind Authelia. `auth`
    // protects the whole host; `protected_paths` protects only those prefixes
    // and leaves search/static assets open.
    let forward_auth = spec.auth || !spec.protected_paths.is_empty();
    if forward_auth && spec.authelia_service.is_empty() {
        return Err(format!(
            "app {:?} requests auth but no Authelia service is configured",
            spec.name
        ));
    }
    let lan_cidrs = split_cidrs(&spec.local_only_cidr);
    let mut allow_cidrs: Vec<String> = Vec::new();
    match level {
        crate::apps::ExposureLevel::Local => {
            if lan_cidrs.is_empty() {
                return Err(format!(
                    "app {:?} is local-only but no LAN CIDR is configured",
                    spec.name
                ));
            }
            allow_cidrs = lan_cidrs;
        }
        crate::apps::ExposureLevel::Private => {
            if lan_cidrs.is_empty() {
                return Err(format!(
                    "app {:?} is private but no LAN CIDR is configured",
                    spec.name
                ));
            }
            let netbird = split_cidrs(&spec.netbird_cidr);
            if netbird.is_empty() {
                return Err(format!(
                    "app {:?} is private but no NetBird CIDR is configured",
                    spec.name
                ));
            }
            allow_cidrs = lan_cidrs;
            for cidr in netbird {
                if !allow_cidrs.iter().any(|seen| seen == &cidr) {
                    allow_cidrs.push(cidr);
                }
            }
        }
        crate::apps::ExposureLevel::Public => {}
    }
    let allowlisted = level != crate::apps::ExposureLevel::Public && !allow_cidrs.is_empty();

    let route_ns = spec.route_namespace().to_string();
    let security = serde_json::json!({
        "name": SECURITY_HEADERS_NAME, "namespace": route_ns
    });
    let allowlist = serde_json::json!({
        "name": format!("{}-ipallowlist", spec.name), "namespace": route_ns
    });
    let strip_cookie = serde_json::json!({
        "name": STRIP_AUTH_COOKIE_NAME, "namespace": route_ns
    });

    let entry_point = if spec.tls { "websecure" } else { "web" };
    let mut objects = vec![security_headers_middleware(spec)];
    if forward_auth {
        // Each distinct host domain gets a forwardAuth middleware whose
        // authelia_url points at that domain's portal, so the parent cookie is
        // issued for the domain the browser is actually on.
        let mut emitted: Vec<String> = Vec::new();
        for target in &targets {
            if emitted
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&target.auth_name))
            {
                continue;
            }
            emitted.push(target.auth_name.clone());
            objects.push(forward_auth_middleware_for(
                spec,
                &target.auth_name,
                &target.domain,
            ));
        }
    }
    if allowlisted {
        objects.push(ip_allowlist_middleware(spec, &allow_cidrs));
    }
    objects.push(strip_cookie_middleware(spec));

    let mut service = serde_json::json!({
        "name": spec.service, "port": spec.port, "scheme": scheme
    });
    if spec.namespace != route_ns {
        // The route lives in the platform apps namespace, where the domain TLS
        // Secret was issued; Traefik proxies to the app's Service in its
        // isolated namespace (allowCrossNamespace). The wildcard private key is
        // never written into the app namespace (R-002).
        service["namespace"] = serde_json::json!(spec.namespace);
    }

    for target in &targets {
        let forward_middleware =
            serde_json::json!({ "name": target.auth_name, "namespace": route_ns });
        let mut public_middlewares = vec![security.clone()];
        if spec.auth {
            public_middlewares.push(forward_middleware.clone());
        }
        if allowlisted {
            public_middlewares.push(allowlist.clone());
        }
        // Always last: forwardAuth must still see the session cookie, and the
        // app backend must never see it (R-003).
        public_middlewares.push(strip_cookie.clone());

        let mut routes = Vec::new();
        if !spec.auth && !spec.protected_paths.is_empty() {
            let paths = spec
                .protected_paths
                .iter()
                .map(|path| format!("PathPrefix(`{path}`)"))
                .collect::<Vec<_>>()
                .join(" || ");
            let mut protected_middlewares = vec![security.clone(), forward_middleware];
            if allowlisted {
                protected_middlewares.push(allowlist.clone());
            }
            protected_middlewares.push(strip_cookie.clone());
            routes.push(serde_json::json!({
                "match": format!("Host(`{}`) && ({paths})", target.host),
                "kind": "Rule",
                // Explicit priority: the public catch-all must not shadow the
                // protected prefix route.
                "priority": 100,
                "middlewares": protected_middlewares,
                "services": [service.clone()],
            }));
        }
        routes.push(serde_json::json!({
            "match": format!("Host(`{}`)", target.host),
            "kind": "Rule",
            "priority": 1,
            "middlewares": public_middlewares,
            "services": [service.clone()],
        }));

        let mut route_spec = serde_json::json!({
            "entryPoints": [entry_point],
            "routes": routes,
        });
        if spec.tls {
            // With no domain-specific Secret the route still requests TLS and
            // Traefik serves its default certificate; nothing secret is copied.
            if target.tls_secret.is_empty() {
                route_spec["tls"] = serde_json::json!({});
            } else {
                route_spec["tls"] = serde_json::json!({ "secretName": target.tls_secret });
            }
        }
        let role = if target.route_name == spec.name {
            "main"
        } else {
            "private"
        };
        objects.push(serde_json::json!({
            "apiVersion": "traefik.io/v1alpha1",
            "kind": "IngressRoute",
            "metadata": {
                "name": target.route_name,
                "namespace": route_ns,
                "labels": {
                    APP_LABEL: spec.name,
                    MANAGED_BY_LABEL: MANAGED_BY_VALUE,
                    ROUTE_ROLE_LABEL: role,
                }
            },
            "spec": route_spec,
        }));
    }
    Ok(objects)
}

/// Name of the per-app Internet-egress NetworkPolicy.
pub fn internet_policy_name(name: &str) -> String {
    format!("{name}-internet")
}

/// Name of the per-app explicit peer-egress NetworkPolicy.
pub fn peer_egress_policy_name(name: &str) -> String {
    format!("{name}-peers")
}

/// Name of the per-app explicit peer-ingress NetworkPolicy.
pub fn peer_ingress_policy_name(name: &str) -> String {
    format!("{name}-peer-ingress")
}

/// Label marking a policy the API created, so a sweep can find and remove one
/// a failed install left behind.
pub const MANAGED_BY_LABEL: &str = "naslos.local/managed-by";
/// Value of `MANAGED_BY_LABEL` on API-created policies.
pub const MANAGED_BY_VALUE: &str = "naslos-api";
/// App (release) the policy belongs to.
pub const APP_LABEL: &str = "naslos.local/app";

/// The additive Egress policy that grants public Internet access. It never
/// opens the cluster, LAN, NetBird CGNAT or link-local ranges, so an app
/// cannot use it to reach the API, kubelet, the host, NetBird peers or a
/// metadata service. It also repeats the base DNS and same-namespace allows so
/// it stays correct where the chart's base policies are disabled
/// (`networkPolicy.enabled=false`). Cross-app access is never opened here.
pub fn internet_policy(spec: &Spec) -> serde_json::Value {
    internet_policy_for(&spec.name, &spec.namespace)
}

/// The same policy built from the release name and namespace alone, so the API
/// can grant egress before the Helm release (and its Record) exists.
pub fn internet_policy_for(name: &str, namespace: &str) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {
            "name": internet_policy_name(name),
            "namespace": namespace,
            "labels": {
                MANAGED_BY_LABEL: MANAGED_BY_VALUE,
                APP_LABEL: name,
            },
        },
        "spec": {
            "podSelector": {},
            "policyTypes": ["Egress"],
            "egress": [
                {
                    "to": [
                        { "ipBlock": { "cidr": "0.0.0.0/0", "except": [
                            "10.0.0.0/8",
                            "172.16.0.0/12",
                            "192.168.0.0/16",
                            "169.254.0.0/16",
                            "100.64.0.0/10"
                        ]}},
                        { "ipBlock": { "cidr": "::/0", "except": [
                            "fc00::/7",
                            "fe80::/10"
                        ]}}
                    ]
                },
                {
                    "to": [{ "namespaceSelector": { "matchLabels": {
                        "kubernetes.io/metadata.name": "kube-system"
                    }}}],
                    "ports": [
                        { "port": 53, "protocol": "UDP" },
                        { "port": 53, "protocol": "TCP" }
                    ]
                },
                {
                    "to": [{ "podSelector": {} }]
                }
            ]
        }
    })
}

/// Additive Egress policy allowing `name` in `namespace` to reach only the
/// explicitly linked peer app namespaces. Returns `None` when no distinct
/// target namespace remains so we never emit an empty `to: []` (which
/// Kubernetes treats as allow-all).
pub fn peer_egress_policy(
    name: &str,
    namespace: &str,
    target_namespaces: &[String],
) -> Option<serde_json::Value> {
    let mut targets: Vec<&str> = target_namespaces
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != namespace)
        .collect();
    targets.sort_unstable();
    targets.dedup();
    if targets.is_empty() {
        return None;
    }
    let to: Vec<serde_json::Value> = targets
        .into_iter()
        .map(|ns| {
            serde_json::json!({
                "namespaceSelector": {
                    "matchLabels": {
                        "kubernetes.io/metadata.name": ns
                    }
                }
            })
        })
        .collect();
    Some(serde_json::json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {
            "name": peer_egress_policy_name(name),
            "namespace": namespace,
            "labels": {
                MANAGED_BY_LABEL: MANAGED_BY_VALUE,
                APP_LABEL: name,
            },
        },
        "spec": {
            "podSelector": {},
            "policyTypes": ["Egress"],
            "egress": [{ "to": to }],
        }
    }))
}

/// Additive Ingress policy allowing only explicitly linked caller app
/// namespaces to reach `name` in `namespace`. Returns `None` when no distinct
/// source namespace remains so we never emit an empty `from: []` (which
/// Kubernetes treats as allow-all).
pub fn peer_ingress_policy(
    name: &str,
    namespace: &str,
    source_namespaces: &[String],
) -> Option<serde_json::Value> {
    let mut sources: Vec<&str> = source_namespaces
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != namespace)
        .collect();
    sources.sort_unstable();
    sources.dedup();
    if sources.is_empty() {
        return None;
    }
    let from: Vec<serde_json::Value> = sources
        .into_iter()
        .map(|ns| {
            serde_json::json!({
                "namespaceSelector": {
                    "matchLabels": {
                        "kubernetes.io/metadata.name": ns
                    }
                }
            })
        })
        .collect();
    Some(serde_json::json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {
            "name": peer_ingress_policy_name(name),
            "namespace": namespace,
            "labels": {
                MANAGED_BY_LABEL: MANAGED_BY_VALUE,
                APP_LABEL: name,
            },
        },
        "spec": {
            "podSelector": {},
            "policyTypes": ["Ingress"],
            "ingress": [{ "from": from }],
        }
    }))
}

fn security_headers_middleware(spec: &Spec) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": { "name": SECURITY_HEADERS_NAME, "namespace": spec.route_namespace() },
        "spec": { "headers": {
            "browserXssFilter": true,
            "contentTypeNosniff": true,
            "frameDeny": true,
            "customFrameOptionsValue": "DENY",
            "referrerPolicy": "strict-origin-when-cross-origin",
            "stsSeconds": 31536000,
            // This middleware is first on every app route. Removing client
            // supplied identity headers means an app reached with auth=false
            // cannot be told who the browser claims to be; with auth=true,
            // forwardAuth's authResponseHeaders then set the real values.
            "customRequestHeaders": {
                "Remote-User": "",
                "Remote-Groups": "",
                "Remote-Email": "",
                "Remote-Name": "",
            },
        }},
    })
}

fn forward_auth_middleware_for(spec: &Spec, name: &str, domain: &str) -> serde_json::Value {
    let namespace = if spec.authelia_namespace.is_empty() {
        &spec.namespace
    } else {
        &spec.authelia_namespace
    };
    let address = format!(
        "http://{}.{}.svc.cluster.local:{}/api/authz/forward-auth?authelia_url=https://{}/authelia/",
        spec.authelia_service, namespace, spec.authelia_port, domain
    );
    serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": { "name": name, "namespace": spec.route_namespace() },
        "spec": { "forwardAuth": {
            "address": address,
            "authResponseHeaders": ["Remote-User", "Remote-Groups", "Remote-Email", "Remote-Name"],
        }},
    })
}

fn strip_cookie_middleware(spec: &Spec) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": { "name": STRIP_AUTH_COOKIE_NAME, "namespace": spec.route_namespace() },
        "spec": { "plugin": { STRIP_AUTH_COOKIE_PLUGIN: {} } },
    })
}

fn ip_allowlist_middleware(spec: &Spec, cidrs: &[String]) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": { "name": format!("{}-ipallowlist", spec.name), "namespace": spec.route_namespace() },
        "spec": { "ipAllowList": { "sourceRange": cidrs } },
    })
}

/// Split a comma/whitespace-separated CIDR list (the chart's scalar-or-list
/// values are passed to the API as one CSV env var) into unique entries.
pub fn split_cidrs(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw.split([',', ' ', '\t', '\n']) {
        let item = item.trim();
        if !item.is_empty() && !out.iter().any(|seen| seen == item) {
            out.push(item.to_string());
        }
    }
    out
}

/// Label marking the API-owned remote-access dashboard route objects.
pub const REMOTE_DASHBOARD_LABEL_KEY: &str = "naslos.local/remote-dashboard";
pub const REMOTE_DASHBOARD_NAME_PREFIX: &str = "naslos-remote-dashboard";
pub const REMOTE_DASHBOARD_IP_NAME_PREFIX: &str = "naslos-remote-dashboard-ip";
pub const PLATFORM_PROXY_IDENTITY_NAME: &str = "proxy-identity";

/// Everything needed to render the NetBird remote-access dashboard routes
/// (`nas.<domain>` or the raw NetBird IP rescue host).
#[derive(Debug, Clone, Default)]
pub struct RemoteDashboardSpec {
    pub name_prefix: String,
    pub host: String,
    /// The Authelia portal base domain; for the raw-IP rescue host this is the
    /// IP host itself.
    pub base_domain: String,
    pub route_namespace: String,
    pub platform_namespace: String,
    /// Empty requests TLS with Traefik's default certificate (raw-IP rescue).
    pub tls_secret: String,
    pub ui_service: String,
    pub ui_port: i64,
    pub api_service: String,
    pub api_port: i64,
    pub authelia_service: String,
    pub authelia_port: i64,
    pub authelia_namespace: String,
    pub allow_cidrs: Vec<String>,
    pub proxy_identity_middleware: String,
}

/// Render the UI/API/Authelia routes, the allowlist/forwardAuth/security
/// middlewares and the HTTP redirect for a remote-access dashboard host.
/// Metrics, the Traefik dashboard and MCP are deliberately not rendered.
pub fn render_remote_dashboard(
    spec: &RemoteDashboardSpec,
) -> Result<Vec<serde_json::Value>, String> {
    let host = spec.host.trim();
    if host.is_empty() {
        return Err("remote dashboard host is empty".to_string());
    }
    let base = spec.base_domain.trim();
    if base.is_empty() {
        return Err("remote dashboard base domain is empty".to_string());
    }
    if spec.ui_service.is_empty() || spec.ui_port <= 0 {
        return Err("remote dashboard has no UI service target".to_string());
    }
    if spec.api_service.is_empty() || spec.api_port <= 0 {
        return Err("remote dashboard has no API service target".to_string());
    }
    if spec.authelia_service.is_empty() || spec.authelia_port <= 0 {
        return Err("remote dashboard has no Authelia service target".to_string());
    }
    if spec.route_namespace.is_empty() || spec.platform_namespace.is_empty() {
        return Err("remote dashboard route/platform namespace is empty".to_string());
    }
    let mut allow: Vec<String> = Vec::new();
    for cidr in &spec.allow_cidrs {
        let cidr = cidr.trim();
        if !cidr.is_empty() && !allow.iter().any(|seen| seen == cidr) {
            allow.push(cidr.to_string());
        }
    }
    if allow.is_empty() {
        return Err("remote dashboard allowlist has no CIDRs".to_string());
    }
    let prefix = if spec.name_prefix.trim().is_empty() {
        REMOTE_DASHBOARD_NAME_PREFIX.to_string()
    } else {
        spec.name_prefix.trim().to_string()
    };
    let route_ns = spec.route_namespace.clone();
    let platform_ns = spec.platform_namespace.clone();
    let proxy_name = if spec.proxy_identity_middleware.trim().is_empty() {
        PLATFORM_PROXY_IDENTITY_NAME.to_string()
    } else {
        spec.proxy_identity_middleware.trim().to_string()
    };
    let authelia_ns = if spec.authelia_namespace.trim().is_empty() {
        platform_ns.clone()
    } else {
        spec.authelia_namespace.trim().to_string()
    };
    let allowlist_name = format!("{prefix}-ipallowlist");
    let forward_name = format!("{prefix}-forwardauth");
    let security_name = format!("{prefix}-security-headers");
    let strip_name = format!("{prefix}-strip-identity");
    let redirect_name = format!("{prefix}-redirect");
    let labels = serde_json::json!({
        MANAGED_BY_LABEL: MANAGED_BY_VALUE,
        REMOTE_DASHBOARD_LABEL_KEY: "true",
    });
    let meta = |name: &str, namespace: &str| serde_json::json!({ "name": name, "namespace": namespace, "labels": labels });

    let allowlist = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": meta(&allowlist_name, &route_ns),
        "spec": { "ipAllowList": { "sourceRange": allow } },
    });
    let address = format!(
        "http://{}.{}.svc.cluster.local:{}/api/authz/forward-auth?authelia_url=https://{}/authelia/",
        spec.authelia_service, authelia_ns, spec.authelia_port, base
    );
    let forward = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": meta(&forward_name, &route_ns),
        "spec": { "forwardAuth": {
            "address": address,
            "maxResponseBodySize": 8192,
            "authResponseHeaders": ["Remote-User", "Remote-Groups", "Remote-Email", "Remote-Name"],
        }},
    });
    let security = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": meta(&security_name, &route_ns),
        "spec": { "headers": {
            "browserXssFilter": true,
            "contentTypeNosniff": true,
            "frameDeny": true,
            "customFrameOptionsValue": "DENY",
            "referrerPolicy": "strict-origin-when-cross-origin",
            "stsSeconds": 31536000,
        }},
    });
    let strip = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": meta(&strip_name, &route_ns),
        "spec": { "headers": { "customRequestHeaders": {
            "Remote-User": "",
            "Remote-Groups": "",
            "Remote-Email": "",
            "Remote-Name": "",
            "X-Naslos-Proxy-Secret": "",
        }}},
    });
    let redirect = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": meta(&redirect_name, &route_ns),
        "spec": { "redirectScheme": { "scheme": "https", "permanent": true } },
    });

    let own = |name: &str| serde_json::json!({ "name": name });
    let proxy = if platform_ns == route_ns {
        serde_json::json!({ "name": proxy_name })
    } else {
        serde_json::json!({ "name": proxy_name, "namespace": platform_ns })
    };
    let service = |name: &str, port: i64, namespace: &str| {
        let mut value = serde_json::json!({ "name": name, "port": port });
        if namespace != route_ns {
            value["namespace"] = serde_json::json!(namespace);
        }
        value
    };
    let protected = vec![
        own(&allowlist_name),
        own(&strip_name),
        own(&forward_name),
        proxy.clone(),
        own(&security_name),
    ];
    let portal_middlewares = vec![own(&allowlist_name), own(&security_name)];
    let ui_service = service(&spec.ui_service, spec.ui_port, &platform_ns);
    let api_service = service(&spec.api_service, spec.api_port, &platform_ns);
    let authelia_service = service(&spec.authelia_service, spec.authelia_port, &authelia_ns);

    let mut tls = serde_json::json!({});
    if !spec.tls_secret.trim().is_empty() {
        tls["secretName"] = serde_json::json!(spec.tls_secret.trim());
    }
    let ingress = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "IngressRoute",
        "metadata": meta(&prefix, &route_ns),
        "spec": {
            "entryPoints": ["websecure"],
            "routes": [
                {
                    "match": format!("Host(`{host}`) && PathPrefix(`/api`) && !PathPrefix(`/api/metrics`)"),
                    "kind": "Rule",
                    "priority": 20,
                    "middlewares": protected.clone(),
                    "services": [api_service],
                },
                {
                    "match": format!("Host(`{host}`) && PathPrefix(`/authelia`)"),
                    "kind": "Rule",
                    "priority": 19,
                    "middlewares": portal_middlewares,
                    "services": [authelia_service],
                },
                {
                    "match": format!("Host(`{host}`) && !PathPrefix(`/api`) && !PathPrefix(`/authelia`) && !PathPrefix(`/traefik`) && !PathPrefix(`/mcp`)"),
                    "kind": "Rule",
                    "priority": 10,
                    "middlewares": protected,
                    "services": [ui_service.clone()],
                },
            ],
            "tls": tls,
        },
    });
    let redirect_route = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "IngressRoute",
        "metadata": meta(&format!("{prefix}-redirect"), &route_ns),
        "spec": {
            "entryPoints": ["web"],
            "routes": [{
                "match": format!("Host(`{host}`)"),
                "kind": "Rule",
                "middlewares": [own(&allowlist_name), own(&redirect_name)],
                "services": [ui_service],
            }],
        },
    });
    Ok(vec![
        allowlist,
        forward,
        security,
        strip,
        redirect,
        ingress,
        redirect_route,
    ])
}

/// Middleware names created by `render_remote_dashboard` for a name prefix.
pub fn remote_dashboard_middleware_names(prefix: &str) -> Vec<String> {
    vec![
        format!("{prefix}-ipallowlist"),
        format!("{prefix}-forwardauth"),
        format!("{prefix}-security-headers"),
        format!("{prefix}-strip-identity"),
        format!("{prefix}-redirect"),
    ]
}

/// IngressRoute names created by `render_remote_dashboard` for a name prefix.
pub fn remote_dashboard_route_names(prefix: &str) -> Vec<String> {
    vec![prefix.to_string(), format!("{prefix}-redirect")]
}

/// Label/name prefix for the API-owned public share-link route (FR-LINK-02).
pub const SHARE_PUBLIC_NAME_PREFIX: &str = "naslos-share-public";
pub const SHARE_PUBLIC_LABEL_KEY: &str = "naslos.local/share-public";

/// Everything needed to render the public `share.<domain>` route.
#[derive(Debug, Clone, Default)]
pub struct SharePublicSpec {
    pub host: String,
    pub route_namespace: String,
    pub platform_namespace: String,
    pub tls_secret: String,
    pub api_service: String,
    pub api_port: i64,
}

/// Render the public share-link route: `<host>/s/*` -> the isolated API
/// listener on `:8081`. It never adds Authelia forwardAuth, proxy identity or
/// an IP allowlist; it strips client identity headers and adds security
/// headers, and uses the domain's wildcard TLS Secret from the apps namespace.
pub fn render_share_public(spec: &SharePublicSpec) -> Result<Vec<serde_json::Value>, String> {
    let host = spec.host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return Err("public share host is empty".to_string());
    }
    if spec.route_namespace.trim().is_empty() || spec.platform_namespace.trim().is_empty() {
        return Err("public share route/platform namespace is empty".to_string());
    }
    if spec.api_service.trim().is_empty() || spec.api_port <= 0 {
        return Err("public share route has no API service target".to_string());
    }
    let route_ns = spec.route_namespace.trim().to_string();
    let platform_ns = spec.platform_namespace.trim().to_string();
    let secret = spec.tls_secret.trim();
    if secret.is_empty() {
        return Err("public share route requires the domain wildcard TLS Secret".to_string());
    }
    let prefix = SHARE_PUBLIC_NAME_PREFIX;
    let strip_name = format!("{prefix}-strip-identity");
    let security_name = format!("{prefix}-security-headers");
    let redirect_name = format!("{prefix}-redirect");
    let labels = serde_json::json!({
        MANAGED_BY_LABEL: MANAGED_BY_VALUE,
        SHARE_PUBLIC_LABEL_KEY: "true",
    });
    let meta = |name: &str, namespace: &str| serde_json::json!({ "name": name, "namespace": namespace, "labels": labels });
    let strip = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": meta(&strip_name, &route_ns),
        "spec": { "headers": { "customRequestHeaders": {
            "Remote-User": "",
            "Remote-Groups": "",
            "Remote-Email": "",
            "Remote-Name": "",
            "X-Remote-User": "",
            "X-Forwarded-User": "",
            "X-Forwarded-Email": "",
            "X-Forwarded-Groups": "",
            "X-Naslos-Proxy-Secret": "",
        }}},
    });
    let security = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": meta(&security_name, &route_ns),
        "spec": { "headers": {
            "browserXssFilter": true,
            "contentTypeNosniff": true,
            "frameDeny": true,
            "customFrameOptionsValue": "DENY",
            "referrerPolicy": "no-referrer",
            "stsSeconds": 31536000,
            "customResponseHeaders": { "X-Robots-Tag": "noindex, nofollow" },
        }},
    });
    let redirect = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": meta(&redirect_name, &route_ns),
        "spec": { "redirectScheme": { "scheme": "https", "permanent": true } },
    });
    let own = |name: &str| serde_json::json!({ "name": name });
    let mut service = serde_json::json!({
        "name": spec.api_service.trim(),
        "port": spec.api_port,
    });
    if platform_ns != route_ns {
        service["namespace"] = serde_json::json!(platform_ns);
    }
    let ingress = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "IngressRoute",
        "metadata": meta(prefix, &route_ns),
        "spec": {
            "entryPoints": ["websecure"],
            "routes": [{
                "match": format!("Host(`{host}`) && PathPrefix(`/s`)"),
                "kind": "Rule",
                "priority": 30,
                "middlewares": [own(&strip_name), own(&security_name)],
                "services": [service],
            }],
            "tls": { "secretName": secret },
        },
    });
    let redirect_route = serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "IngressRoute",
        "metadata": meta(&format!("{prefix}-redirect"), &route_ns),
        "spec": {
            "entryPoints": ["web"],
            "routes": [{
                "match": format!("Host(`{host}`)"),
                "kind": "Rule",
                "middlewares": [own(&redirect_name)],
                "services": [service],
            }],
        },
    });
    Ok(vec![strip, security, redirect, ingress, redirect_route])
}

pub fn share_public_route_names() -> Vec<String> {
    vec![
        SHARE_PUBLIC_NAME_PREFIX.to_string(),
        format!("{SHARE_PUBLIC_NAME_PREFIX}-redirect"),
    ]
}

pub fn share_public_middleware_names() -> Vec<String> {
    vec![
        format!("{SHARE_PUBLIC_NAME_PREFIX}-strip-identity"),
        format!("{SHARE_PUBLIC_NAME_PREFIX}-security-headers"),
        format!("{SHARE_PUBLIC_NAME_PREFIX}-redirect"),
    ]
}

/// Resolves the TLS Secret name for a base domain.
pub type TlsSecretResolver = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Options for the routing reconciler.
#[derive(Clone, Default)]
pub struct Options {
    pub namespace: String,
    pub tls_secret: String,
    pub authelia_service: String,
    pub authelia_port: i64,
    pub authelia_namespace: String,
    pub local_only_cidr: String,
    pub netbird_cidr: String,
    /// Shared live remote-access state (managed domain for Private hosts).
    pub remote_exposure: Option<Arc<std::sync::RwLock<crate::apps::RemoteExposure>>>,
    /// Resolves the TLS Secret for a base domain (the wildcard Certificate's
    /// secretName). When absent, `tls_secret` is used.
    pub tls_secret_for: Option<TlsSecretResolver>,
}

/// Require every authenticated host domain to be in the Authelia SSO list so
/// Authelia cookies/rules cover it. For a Private app whose managed host is
/// distinct from the app base domain, the managed domain must also be SSO when
/// auth (or protected paths) is on.
fn validate_route_auth_domains(spec: &Spec, sso_domains: &[String]) -> Result<(), String> {
    let base = spec.base_domain.trim();
    if spec.auth && !sso_domains.iter().any(|d| d.eq_ignore_ascii_case(base)) {
        return Err(format!(
            "base domain {base:?} is not in the SSO domain list; auth is unavailable"
        ));
    }
    let private_host = if spec.level == crate::apps::ExposureLevel::Private {
        spec.private_host()
    } else {
        String::new()
    };
    let distinct = !private_host.is_empty() && !private_host.eq_ignore_ascii_case(&spec.host());
    let needs_auth = spec.auth || !spec.protected_paths.is_empty();
    let managed = spec.managed_domain.trim();
    if distinct && needs_auth && !sso_domains.iter().any(|d| d.eq_ignore_ascii_case(managed)) {
        return Err(format!(
            "managed domain {managed:?} is not in the SSO domain list; Private auth is unavailable"
        ));
    }
    Ok(())
}

/// A routing reconciler over the kube adapter.
pub struct KubeRouter {
    kube: Arc<crate::kube::Client>,
    opts: Options,
}

impl KubeRouter {
    pub fn new(kube: Arc<crate::kube::Client>, opts: Options) -> Self {
        Self { kube, opts }
    }

    fn spec_for(&self, rec: &Record, namespace: &str, base_domain: &str) -> Spec {
        let namespace = if namespace.is_empty() {
            self.opts.namespace.clone()
        } else {
            namespace.to_string()
        };
        // The domain record is authoritative: its wildcard Secret is in the
        // platform apps namespace, beside the route. With no record the route
        // asks for TLS and Traefik serves its default certificate; nothing is
        // copied from another namespace (R-002).
        let tls_secret = match &self.opts.tls_secret_for {
            Some(resolver) => resolver(base_domain),
            None => self.opts.tls_secret.clone(),
        };
        let managed_domain = self
            .opts
            .remote_exposure
            .as_ref()
            .and_then(|shared| shared.read().ok().map(|state| state.managed_domain.clone()))
            .flatten()
            .unwrap_or_default();
        let private_tls_secret = if managed_domain.trim().is_empty()
            || managed_domain.eq_ignore_ascii_case(base_domain)
        {
            tls_secret.clone()
        } else {
            match &self.opts.tls_secret_for {
                Some(resolver) => resolver(managed_domain.trim()),
                None => self.opts.tls_secret.clone(),
            }
        };
        Spec {
            name: rec.name.clone(),
            namespace,
            route_namespace: self.opts.namespace.clone(),
            subdomain: rec.exposure.subdomain.clone(),
            base_domain: base_domain.to_string(),
            level: rec.exposure.effective_level(),
            managed_domain,
            tls: rec.exposure.tls,
            auth: rec.exposure.auth,
            local_only: rec.exposure.local_only,
            protected_paths: rec.exposure.protected_paths.clone(),
            internet: rec.exposure.internet,
            service: rec.exposure.service.clone(),
            port: rec.exposure.port,
            scheme: rec.exposure.scheme.clone(),
            tls_secret,
            private_tls_secret,
            authelia_service: self.opts.authelia_service.clone(),
            authelia_port: self.opts.authelia_port,
            authelia_namespace: self.opts.authelia_namespace.clone(),
            local_only_cidr: self.opts.local_only_cidr.clone(),
            netbird_cidr: self.opts.netbird_cidr.clone(),
        }
    }

    async fn apply_object(&self, obj: &serde_json::Value) -> Result<(), String> {
        let kind = obj.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let name = obj
            .get("metadata")
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        self.kube
            .apply(obj)
            .await
            .map_err(|e| format!("applying {kind}/{name}: {e}"))
    }

    /// Reconcile the Authelia portal routes for non-primary SSO domains.
    pub async fn sync_portals(&self, domains: &[String], primary: &str) -> Result<(), String> {
        if self.opts.authelia_service.is_empty() {
            return Ok(());
        }
        let mut want = std::collections::HashSet::new();
        let mut errs = Vec::new();
        for domain in domains {
            if domain.is_empty() || domain == primary {
                continue;
            }
            let secret = self
                .opts
                .tls_secret_for
                .as_ref()
                .map(|f| f(domain))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.opts.tls_secret.clone());
            for obj in self.portal_objects(domain, &secret) {
                if let Err(e) = self.apply_object(&obj).await {
                    errs.push(e);
                }
            }
            want.insert(portal_name(domain));
        }
        if want.is_empty() {
            let _ = self
                .kube
                .delete(
                    "service",
                    PORTAL_EXTERNAL_SERVICE_NAME,
                    &self.opts.namespace,
                )
                .await;
        }
        // Prune portal routes that are no longer wanted.
        match self
            .kube
            .list_json(
                "ingressroutes",
                &self.opts.namespace,
                Some(&format!("{PORTAL_LABEL_KEY}=true")),
            )
            .await
        {
            Ok(list) => {
                if let Some(items) = list.get("items").and_then(|v| v.as_array()) {
                    for item in items {
                        if let Some(name) = item
                            .get("metadata")
                            .and_then(|m| m.get("name"))
                            .and_then(|v| v.as_str())
                        {
                            if !want.contains(name) {
                                if let Err(e) = self
                                    .kube
                                    .delete("ingressroute", name, &self.opts.namespace)
                                    .await
                                {
                                    errs.push(e);
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => errs.push(format!("listing portal routes: {e}")),
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("; "))
        }
    }

    fn portal_objects(&self, domain: &str, tls_secret: &str) -> Vec<serde_json::Value> {
        let external_name = format!(
            "{}.{}.svc.cluster.local",
            self.opts.authelia_service, self.opts.authelia_namespace
        );
        let labels = serde_json::json!({ PORTAL_LABEL_KEY: "true" });
        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {
                "name": PORTAL_EXTERNAL_SERVICE_NAME,
                "namespace": self.opts.namespace,
                "labels": labels,
            },
            "spec": {
                "type": "ExternalName",
                "externalName": external_name,
                "ports": [{ "name": "http", "port": self.opts.authelia_port, "targetPort": self.opts.authelia_port, "protocol": "TCP" }],
            },
        });
        let mut spec = serde_json::json!({
            "entryPoints": ["websecure"],
            "routes": [{
                "match": format!("Host(`{domain}`) && PathPrefix(`/authelia`)"),
                "kind": "Rule",
                "services": [{ "name": PORTAL_EXTERNAL_SERVICE_NAME, "port": self.opts.authelia_port }],
            }],
        });
        if !tls_secret.is_empty() {
            spec["tls"] = serde_json::json!({ "secretName": tls_secret });
        }
        let route = serde_json::json!({
            "apiVersion": "traefik.io/v1alpha1",
            "kind": "IngressRoute",
            "metadata": { "name": portal_name(domain), "namespace": self.opts.namespace, "labels": labels },
            "spec": spec,
        });
        vec![svc, route]
    }
}

#[async_trait::async_trait]
impl Router for KubeRouter {
    async fn reconcile_portals(&self, domains: &[String], primary: &str) -> Result<(), String> {
        self.sync_portals(domains, primary).await
    }

    async fn apply(
        &self,
        rec: &Record,
        namespace: &str,
        base_domain: &str,
        sso_domains: &[String],
    ) -> Result<(), String> {
        let spec = self.spec_for(rec, namespace, base_domain);
        let mut errs = Vec::new();
        // Internet access is independent of routing: an app can be
        // cluster-internal and still need outbound access. A policy failure
        // must not stop the route from converging (and vice versa).
        if spec.internet {
            if let Err(e) = self.apply_object(&internet_policy(&spec)).await {
                errs.push(e);
            }
        } else if let Err(e) = self
            .kube
            .delete(
                "networkpolicy",
                &internet_policy_name(&rec.name),
                &spec.namespace,
            )
            .await
        {
            errs.push(e);
        }
        if let Err(e) = validate_route_auth_domains(&spec, sso_domains) {
            errs.push(e);
            // Fail closed: never leave a stale route (especially the managed
            // Private host) serving after a validation failure.
            if let Err(de) = self.delete_route(&spec, &rec.name).await {
                errs.push(de);
            }
        } else {
            match render(&spec) {
                Ok(objects) if objects.is_empty() => {
                    if let Err(e) = self.delete_route(&spec, &rec.name).await {
                        errs.push(e);
                    }
                }
                Ok(objects) => {
                    // No TLS Secret is copied: the route lives in the platform
                    // apps namespace, next to the Secret cert-manager issued
                    // for the base domain (R-002).
                    for obj in &objects {
                        if let Err(e) = self.apply_object(obj).await {
                            errs.push(e);
                        }
                    }
                    // Clean up the separate Private host route when the hosts
                    // collapsed, the app left Private, or the managed domain
                    // went away.
                    let extra = private_route_name(&rec.name);
                    let has_extra = objects.iter().any(|obj| {
                        obj["kind"] == "IngressRoute"
                            && obj["metadata"]["name"].as_str() == Some(extra.as_str())
                    });
                    if !has_extra {
                        if let Err(e) = self
                            .kube
                            .delete("ingressroute", &extra, spec.route_namespace())
                            .await
                        {
                            errs.push(e);
                        }
                    }
                }
                Err(e) => {
                    errs.push(e);
                    if let Err(de) = self.delete_route(&spec, &rec.name).await {
                        errs.push(de);
                    }
                }
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("; "))
        }
    }

    async fn ensure_internet(&self, name: &str, namespace: &str) -> Result<(), String> {
        self.apply_object(&internet_policy_for(name, namespace))
            .await
    }

    async fn delete_internet(&self, name: &str, namespace: &str) -> Result<(), String> {
        self.kube
            .delete("networkpolicy", &internet_policy_name(name), namespace)
            .await
    }

    async fn reconcile_peers(
        &self,
        name: &str,
        namespace: &str,
        egress_namespaces: &[String],
        ingress_namespaces: &[String],
    ) -> Result<(), String> {
        let mut errs = Vec::new();
        match peer_egress_policy(name, namespace, egress_namespaces) {
            None => {
                if let Err(e) = self
                    .kube
                    .delete("networkpolicy", &peer_egress_policy_name(name), namespace)
                    .await
                {
                    errs.push(e);
                }
            }
            Some(policy) => {
                if let Err(e) = self.apply_object(&policy).await {
                    errs.push(e);
                }
            }
        }

        match peer_ingress_policy(name, namespace, ingress_namespaces) {
            None => {
                if let Err(e) = self
                    .kube
                    .delete("networkpolicy", &peer_ingress_policy_name(name), namespace)
                    .await
                {
                    errs.push(e);
                }
            }
            Some(policy) => {
                if let Err(e) = self.apply_object(&policy).await {
                    errs.push(e);
                }
            }
        }

        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("; "))
        }
    }

    async fn delete(&self, namespace: &str, name: &str) -> Result<(), String> {
        let namespace = if namespace.is_empty() {
            self.opts.namespace.clone()
        } else {
            namespace.to_string()
        };
        self.kube
            .delete("networkpolicy", &internet_policy_name(name), &namespace)
            .await?;
        self.kube
            .delete("networkpolicy", &peer_egress_policy_name(name), &namespace)
            .await?;
        self.kube
            .delete("networkpolicy", &peer_ingress_policy_name(name), &namespace)
            .await?;
        self.delete_route_in(&namespace, name).await?;
        // The route now lives in the platform apps namespace; remove any route
        // an older release rendered into the app namespace as well.
        if namespace != self.opts.namespace {
            self.delete_route_in(&self.opts.namespace, name).await?;
        }
        Ok(())
    }
}

impl KubeRouter {
    async fn delete_route(&self, spec: &Spec, name: &str) -> Result<(), String> {
        self.delete_route_in(spec.route_namespace(), name).await?;
        if spec.route_namespace() != spec.namespace {
            self.delete_route_in(&spec.namespace, name).await?;
        }
        Ok(())
    }

    async fn delete_route_in(&self, namespace: &str, name: &str) -> Result<(), String> {
        self.kube.delete("ingressroute", name, namespace).await?;
        self.kube
            .delete("ingressroute", &private_route_name(name), namespace)
            .await?;
        self.kube
            .delete("middleware", &format!("{name}-ipallowlist"), namespace)
            .await
    }
}

/// A deterministic, DNS-label-safe IngressRoute name for a domain.
pub fn portal_name(domain: &str) -> String {
    let label: String = domain
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut label = label.trim_matches('-').to_string();
    if label.is_empty() {
        label = "domain".to_string();
    }
    let sum = sha256_hex(domain);
    let suffix = &sum[..8];
    let mut name = format!("naslos-sso-portal-{label}");
    if name.len() + suffix.len() + 1 > 63 {
        name.truncate(63 - suffix.len() - 1);
    }
    format!("{name}-{suffix}")
}

fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A Service discoverer over the kube adapter (port of `server/discovery.go`).
pub struct KubeDiscoverer {
    kube: Arc<crate::kube::Client>,
}

impl KubeDiscoverer {
    pub fn new(kube: Arc<crate::kube::Client>) -> Self {
        Self { kube }
    }
}

#[async_trait::async_trait]
impl crate::apps::ServiceDiscoverer for KubeDiscoverer {
    async fn services_for_release(
        &self,
        namespace: &str,
        release: &str,
    ) -> Result<Vec<DiscoveredService>, String> {
        let list = self.kube.list_json("services", namespace, None).await?;
        let mut out = Vec::new();
        if let Some(items) = list.get("items").and_then(|v| v.as_array()) {
            for svc in items {
                let name = svc
                    .get("metadata")
                    .and_then(|m| m.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let ann = svc
                    .get("metadata")
                    .and_then(|m| m.get("annotations"))
                    .and_then(|a| a.get("meta.helm.sh/release-name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let label = svc
                    .get("metadata")
                    .and_then(|m| m.get("labels"))
                    .and_then(|a| a.get("app.kubernetes.io/instance"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if ann != release && label != release {
                    continue;
                }
                if let Some(ports) = svc
                    .get("spec")
                    .and_then(|s| s.get("ports"))
                    .and_then(|p| p.as_array())
                {
                    for port in ports {
                        let pnum = port.get("port").and_then(|v| v.as_i64()).unwrap_or(0);
                        let pname = port
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        out.push(DiscoveredService {
                            name: name.clone(),
                            port: pnum,
                            scheme: port_scheme(&pname, pnum).to_string(),
                            port_name: pname,
                        });
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.port.cmp(&b.port)));
        Ok(out)
    }
}

fn port_scheme(name: &str, port: i64) -> &'static str {
    let name = name.to_lowercase();
    if name.contains("https") || name.contains("tls") || port == 443 {
        "https"
    } else {
        "http"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec {
            name: "nginx".into(),
            namespace: "naslos-apps".into(),
            subdomain: "nginx".into(),
            base_domain: "naslos.local".into(),
            tls: true,
            service: "nginx".into(),
            port: 80,
            tls_secret: "naslos-naslos-local-tls".into(),
            ..Default::default()
        }
    }

    fn middleware_names(route: &serde_json::Value, index: usize) -> Vec<String> {
        route["spec"]["routes"][index]["middlewares"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn render_basic_route() {
        let objects = render(&spec()).unwrap();
        // security headers + cookie strip + route
        assert_eq!(objects.len(), 3);
        let route = objects.last().unwrap();
        assert_eq!(route["kind"], "IngressRoute");
        assert_eq!(
            route["spec"]["routes"][0]["match"],
            "Host(`nginx.naslos.local`)"
        );
        assert_eq!(route["spec"]["routes"][0]["services"][0]["port"], 80);
        assert_eq!(route["spec"]["entryPoints"][0], "websecure");
        assert_eq!(
            route["spec"]["tls"]["secretName"],
            "naslos-naslos-local-tls"
        );
    }

    #[test]
    fn app_routes_strip_client_identity() {
        let objects = render(&spec()).unwrap();
        let headers = objects
            .iter()
            .find(|o| o["metadata"]["name"] == SECURITY_HEADERS_NAME)
            .expect("security headers middleware");
        let stripped = &headers["spec"]["headers"]["customRequestHeaders"];
        for header in [
            "Remote-User",
            "Remote-Groups",
            "Remote-Email",
            "Remote-Name",
        ] {
            assert_eq!(stripped[header], "", "{header} must be removed");
        }
        // The middleware is first on the route, so forwardAuth cannot run
        // before the client value is removed.
        let route = objects.last().unwrap();
        assert_eq!(
            route["spec"]["routes"][0]["middlewares"][0]["name"],
            SECURITY_HEADERS_NAME
        );
    }

    #[test]
    fn render_auth_adds_forwardauth() {
        let mut s = spec();
        s.auth = true;
        s.authelia_service = "naslos-authelia".into();
        s.authelia_port = 80;
        s.authelia_namespace = "naslos".into();
        let objects = render(&s).unwrap();
        assert_eq!(objects.len(), 4);
        let fwd = objects
            .iter()
            .find(|o| o["metadata"]["name"] == FORWARD_AUTH_NAME);
        assert!(fwd.is_some());
        assert!(fwd.unwrap()["spec"]["forwardAuth"]["address"]
            .as_str()
            .unwrap()
            .contains("naslos-authelia.naslos.svc.cluster.local:80"));
    }

    #[test]
    fn render_public_app_with_protected_paths() {
        let mut s = spec();
        s.authelia_service = "naslos-authelia".into();
        s.authelia_port = 80;
        s.authelia_namespace = "naslos".into();
        s.protected_paths = vec!["/preferences".into(), "/stats".into()];
        let objects = render(&s).unwrap();
        // security headers + forwardAuth + cookie strip + route
        assert_eq!(objects.len(), 4);
        let route = objects.last().unwrap();
        let routes = route["spec"]["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0]["priority"], 100);
        assert_eq!(
            routes[0]["match"],
            "Host(`nginx.naslos.local`) && (PathPrefix(`/preferences`) || PathPrefix(`/stats`))"
        );
        let protected = middleware_names(route, 0);
        assert_eq!(protected[0], SECURITY_HEADERS_NAME);
        assert_eq!(protected[1], FORWARD_AUTH_NAME);
        assert_eq!(protected.last().unwrap(), STRIP_AUTH_COOKIE_NAME);
        // The catch-all stays public: search and static assets need no login.
        assert_eq!(routes[1]["match"], "Host(`nginx.naslos.local`)");
        let public = middleware_names(route, 1);
        assert_eq!(public, vec![SECURITY_HEADERS_NAME, STRIP_AUTH_COOKIE_NAME]);
    }

    #[test]
    fn exposure_never_renders_a_tls_secret_or_key() {
        let mut s = spec();
        s.namespace = "naslos-app-4".into();
        s.route_namespace = "naslos-apps".into();
        let objects = render(&s).unwrap();
        for obj in &objects {
            assert_ne!(obj["kind"], "Secret", "render must not create Secrets");
        }
        let rendered = serde_json::to_string(&objects).unwrap();
        assert!(!rendered.contains("tls.key"));
        assert!(!rendered.contains("kubernetes.io/tls"));
    }

    #[test]
    fn app_route_lives_in_the_platform_namespace() {
        let mut s = spec();
        s.namespace = "naslos-app-4".into();
        s.route_namespace = "naslos-apps".into();
        let objects = render(&s).unwrap();
        for obj in &objects {
            assert_eq!(
                obj["metadata"]["namespace"], "naslos-apps",
                "{} must live beside the domain TLS Secret",
                obj["metadata"]["name"]
            );
        }
        let route = objects.last().unwrap();
        assert_eq!(
            route["spec"]["routes"][0]["services"][0]["namespace"],
            "naslos-app-4"
        );
        assert_eq!(
            route["spec"]["tls"]["secretName"], "naslos-naslos-local-tls",
            "the platform-issued Secret is referenced, not copied"
        );
    }

    #[test]
    fn tls_without_a_platform_secret_uses_the_default_certificate() {
        let mut s = spec();
        s.tls_secret = String::new();
        let objects = render(&s).unwrap();
        let route = objects.last().unwrap();
        assert_eq!(route["spec"]["tls"], serde_json::json!({}));
        assert!(objects.iter().all(|o| o["kind"] != "Secret"));
    }

    #[test]
    fn cookie_strip_runs_after_forwardauth_on_every_app_route() {
        let mut s = spec();
        s.auth = true;
        s.authelia_service = "naslos-authelia".into();
        s.authelia_port = 80;
        s.protected_paths = vec!["/preferences".into()];
        s.protected_paths.clear();
        let objects = render(&s).unwrap();
        let route = objects.last().unwrap();
        let names = middleware_names(route, 0);
        let auth = names.iter().position(|n| n == FORWARD_AUTH_NAME);
        let strip = names.iter().position(|n| n == STRIP_AUTH_COOKIE_NAME);
        assert!(strip.is_some(), "the route must strip the cookie");
        assert!(
            auth.is_none() || strip > auth,
            "forwardAuth must still receive the cookie before it is stripped"
        );
        assert_eq!(names.last().unwrap(), STRIP_AUTH_COOKIE_NAME);

        // The protected-prefix route (auth off) strips after forwardAuth too.
        s.auth = false;
        s.protected_paths = vec!["/preferences".into()];
        let objects = render(&s).unwrap();
        let route = objects.last().unwrap();
        let names = middleware_names(route, 0);
        let auth = names.iter().position(|n| n == FORWARD_AUTH_NAME);
        let strip = names.iter().position(|n| n == STRIP_AUTH_COOKIE_NAME);
        assert!(strip.is_some() && auth.is_some());
        assert!(strip > auth);
        assert_eq!(names.last().unwrap(), STRIP_AUTH_COOKIE_NAME);
        let strip = objects
            .iter()
            .find(|o| o["metadata"]["name"] == STRIP_AUTH_COOKIE_NAME)
            .expect("strip middleware");
        assert_eq!(
            strip["spec"]["plugin"][STRIP_AUTH_COOKIE_PLUGIN],
            serde_json::json!({})
        );
    }

    #[test]
    fn render_rejects_protected_path_rule_injection() {
        let mut s = spec();
        s.authelia_service = "naslos-authelia".into();
        s.authelia_port = 80;
        s.protected_paths = vec!["/preferences`) || Host(`evil".into()];
        assert!(render(&s).is_err());
        s.protected_paths = vec!["preferences".into()];
        assert!(render(&s).is_err());
    }

    #[test]
    fn internet_policy_allows_public_but_not_private_ranges() {
        let p = internet_policy(&spec());
        assert_eq!(p["kind"], "NetworkPolicy");
        assert_eq!(p["metadata"]["name"], "nginx-internet");
        assert_eq!(p["metadata"]["namespace"], "naslos-apps");
        assert_eq!(p["spec"]["policyTypes"][0], "Egress");
        let egress = &p["spec"]["egress"];
        let to = &egress[0]["to"];
        assert_eq!(to[0]["ipBlock"]["cidr"], "0.0.0.0/0");
        let except: Vec<&str> = to[0]["ipBlock"]["except"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for cidr in [
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.0.0/16",
            "169.254.0.0/16",
            "100.64.0.0/10",
        ] {
            assert!(except.contains(&cidr), "must exclude {cidr}");
        }
        let v6: Vec<&str> = to[1]["ipBlock"]["except"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(v6.contains(&"fc00::/7"));
        assert!(v6.contains(&"fe80::/10"));
        // The policy repeats the base DNS and same-namespace allows so it stays
        // correct when `networkPolicy.enabled=false`, without opening
        // cross-app access across `naslos.local/apps=true`.
        assert_eq!(
            egress[1]["to"][0]["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
            "kube-system"
        );
        assert_eq!(egress[2]["to"][0]["podSelector"], serde_json::json!({}));
        assert!(
            !p.to_string().contains("naslos.local/apps"),
            "internet policy must not open wildcard cross-app egress: {p}"
        );
    }

    #[test]
    fn peer_policies_scope_egress_and_ingress_to_explicit_namespaces() {
        assert!(peer_egress_policy("radarr", "naslos-app-5", &[]).is_none());
        assert!(peer_egress_policy(
            "radarr",
            "naslos-app-5",
            &["naslos-app-5".into(), "".into()]
        )
        .is_none());
        assert!(peer_ingress_policy("prowlarr", "naslos-app-p2", &[]).is_none());
        assert!(
            peer_ingress_policy("prowlarr", "naslos-app-p2", &["naslos-app-p2".into()]).is_none()
        );

        let eg = peer_egress_policy(
            "radarr",
            "naslos-app-5",
            &[
                "naslos-app-p2".into(),
                "naslos-app-5".into(),
                "naslos-app-p1".into(),
                "naslos-app-p2".into(),
            ],
        )
        .expect("non-empty egress policy");
        assert_eq!(eg["metadata"]["name"], "radarr-peers");
        assert_eq!(eg["metadata"]["namespace"], "naslos-app-5");
        assert_eq!(eg["metadata"]["labels"][MANAGED_BY_LABEL], MANAGED_BY_VALUE);
        assert_eq!(eg["metadata"]["labels"][APP_LABEL], "radarr");
        assert_eq!(eg["spec"]["policyTypes"], serde_json::json!(["Egress"]));
        let to = eg["spec"]["egress"][0]["to"].as_array().unwrap();
        assert_eq!(to.len(), 2);
        assert_eq!(
            to[0]["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
            "naslos-app-p1"
        );
        assert_eq!(
            to[1]["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
            "naslos-app-p2"
        );

        let ig = peer_ingress_policy(
            "prowlarr",
            "naslos-app-p2",
            &["naslos-app-6".into(), "naslos-app-5".into()],
        )
        .expect("non-empty ingress policy");
        assert_eq!(ig["metadata"]["name"], "prowlarr-peer-ingress");
        assert_eq!(ig["metadata"]["namespace"], "naslos-app-p2");
        assert_eq!(ig["spec"]["policyTypes"], serde_json::json!(["Ingress"]));
        let from = ig["spec"]["ingress"][0]["from"].as_array().unwrap();
        assert_eq!(from.len(), 2);
        assert_eq!(
            from[0]["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
            "naslos-app-5"
        );
        assert_eq!(
            from[1]["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
            "naslos-app-6"
        );
    }

    #[test]
    fn internet_policy_for_builds_the_same_egress_before_a_release_exists() {
        let p = internet_policy_for("bazarr", "naslos-app-8");
        assert_eq!(p["kind"], "NetworkPolicy");
        assert_eq!(p["metadata"]["name"], "bazarr-internet");
        assert_eq!(p["metadata"]["namespace"], "naslos-app-8");
        assert_eq!(p["metadata"]["labels"][MANAGED_BY_LABEL], MANAGED_BY_VALUE);
        assert_eq!(p["metadata"]["labels"][APP_LABEL], "bazarr");
        assert_eq!(p["spec"], internet_policy(&spec())["spec"]);
    }

    #[test]
    fn render_no_subdomain_is_empty() {
        let mut s = spec();
        s.subdomain = String::new();
        assert!(render(&s).unwrap().is_empty());
    }

    /// Tiny evaluator for the Host/PathPrefix/negation rule grammar used by
    /// render_remote_dashboard so the tests can check a concrete path against
    /// every rendered rule.
    fn rendered_rule_matches(rule: &str, host: &str, path: &str) -> bool {
        rule.split(" && ").all(|clause| {
            let clause = clause.trim();
            let (negated, clause) = match clause.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, clause),
            };
            let value = clause
                .split_once('(')
                .and_then(|(_, rest)| rest.strip_suffix(')'))
                .map(|v| v.trim_matches('`'))
                .unwrap_or("");
            let matched = if clause.starts_with("Host(") {
                host.eq_ignore_ascii_case(value)
            } else if clause.starts_with("PathPrefix(") {
                path.starts_with(value)
            } else {
                false
            };
            matched != negated
        })
    }

    fn any_rendered_route_matches(objects: &[serde_json::Value], host: &str, path: &str) -> bool {
        objects
            .iter()
            .filter(|o| {
                o["kind"] == "IngressRoute"
                    && o["spec"]["entryPoints"] != serde_json::json!(["web"])
            })
            .flat_map(|o| o["spec"]["routes"].as_array().cloned().unwrap_or_default())
            .any(|r| rendered_rule_matches(r["match"].as_str().unwrap(), host, path))
    }

    fn remote_spec() -> RemoteDashboardSpec {
        RemoteDashboardSpec {
            name_prefix: REMOTE_DASHBOARD_NAME_PREFIX.into(),
            host: "nas.example.test".into(),
            base_domain: "example.test".into(),
            route_namespace: "naslos-apps".into(),
            platform_namespace: "naslos".into(),
            tls_secret: "naslos-example-test-tls".into(),
            ui_service: "naslos-ui".into(),
            ui_port: 80,
            api_service: "naslos-api".into(),
            api_port: 8080,
            authelia_service: "naslos-authelia".into(),
            authelia_port: 80,
            authelia_namespace: "naslos".into(),
            allow_cidrs: vec!["192.168.1.0/24".into(), "100.64.0.0/10".into()],
            proxy_identity_middleware: "proxy-identity".into(),
        }
    }

    #[test]
    fn remote_dashboard_route_renders_ui_api_portal_and_allowlist() {
        let objects = render_remote_dashboard(&remote_spec()).unwrap();
        let route = objects
            .iter()
            .find(|o| {
                o["kind"] == "IngressRoute" && o["metadata"]["name"] == REMOTE_DASHBOARD_NAME_PREFIX
            })
            .expect("dashboard IngressRoute");
        assert_eq!(route["metadata"]["namespace"], "naslos-apps");
        assert_eq!(
            route["metadata"]["labels"][REMOTE_DASHBOARD_LABEL_KEY],
            "true"
        );
        assert_eq!(
            route["spec"]["tls"]["secretName"],
            "naslos-example-test-tls"
        );
        let routes = route["spec"]["routes"].as_array().unwrap();
        let matches: Vec<&str> = routes
            .iter()
            .map(|r| r["match"].as_str().unwrap())
            .collect();
        assert!(matches.contains(
            &"Host(`nas.example.test`) && PathPrefix(`/api`) && !PathPrefix(`/api/metrics`)"
        ));
        assert!(matches.contains(&"Host(`nas.example.test`) && PathPrefix(`/authelia`)"));
        assert!(matches
            .iter()
            .any(|m| m.contains("Host(`nas.example.test`)")
                && m.contains("!PathPrefix(`/api`)")
                && m.contains("!PathPrefix(`/authelia`)")
                && m.contains("!PathPrefix(`/traefik`)")
                && m.contains("!PathPrefix(`/mcp`)")));
        // UI and API target services in the release namespace from the apps
        // namespace; the portal reaches Authelia too.
        let ui = routes
            .iter()
            .find(|r| r["match"].as_str().unwrap().contains("!PathPrefix(`/mcp`)"))
            .unwrap();
        assert_eq!(ui["services"][0]["name"], "naslos-ui");
        assert_eq!(ui["services"][0]["namespace"], "naslos");
        assert_eq!(ui["services"][0]["port"], 80);
        let api = routes
            .iter()
            .find(|r| {
                r["match"].as_str().unwrap().contains("PathPrefix(`/api`)")
                    && !r["match"].as_str().unwrap().contains("!PathPrefix(`/api`)")
            })
            .unwrap();
        assert_eq!(api["services"][0]["name"], "naslos-api");
        assert_eq!(api["services"][0]["namespace"], "naslos");
        assert_eq!(api["services"][0]["port"], 8080);
        // Allowlist contains ONLY LAN + NetBird CIDRs and is first on protected
        // routes (portal included); proxy-identity comes cross-namespace.
        let allow = objects
            .iter()
            .find(|o| o["metadata"]["name"] == "naslos-remote-dashboard-ipallowlist")
            .unwrap();
        assert_eq!(
            allow["spec"]["ipAllowList"]["sourceRange"],
            serde_json::json!(["192.168.1.0/24", "100.64.0.0/10"])
        );
        assert_eq!(
            api["middlewares"][0]["name"],
            "naslos-remote-dashboard-ipallowlist"
        );
        assert!(api["middlewares"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "proxy-identity" && m["namespace"] == "naslos"));
        let portal = routes
            .iter()
            .find(|r| {
                r["match"]
                    .as_str()
                    .unwrap()
                    .ends_with("PathPrefix(`/authelia`)")
            })
            .unwrap();
        assert_eq!(
            portal["middlewares"][0]["name"],
            "naslos-remote-dashboard-ipallowlist"
        );
        // ForwardAuth returns to the managed base-domain portal (cookie domain
        // covers nas.<domain>); it does not point at the raw host.
        let forward = objects
            .iter()
            .find(|o| o["metadata"]["name"] == "naslos-remote-dashboard-forwardauth")
            .unwrap();
        let address = forward["spec"]["forwardAuth"]["address"].as_str().unwrap();
        assert!(address.contains("authelia_url=https://example.test/authelia/"));
        // Concrete path evaluation: /api/metrics matches NO rendered rule,
        // while the dashboard API and UI paths do.
        assert!(!any_rendered_route_matches(
            &objects,
            "nas.example.test",
            "/api/metrics"
        ));
        assert!(!any_rendered_route_matches(
            &objects,
            "nas.example.test",
            "/api/metrics/"
        ));
        assert!(any_rendered_route_matches(
            &objects,
            "nas.example.test",
            "/api/dashboard"
        ));
        assert!(any_rendered_route_matches(
            &objects,
            "nas.example.test",
            "/"
        ));
        // No Traefik dashboard/MCP/metrics route is added.
        let rendered = serde_json::to_string(&objects).unwrap();
        assert!(!rendered.contains("api@internal"));
        assert!(!rendered.contains("PathPrefix(`/metrics`)"));
        // Names used for cleanup match the rendered objects.
        let mws = remote_dashboard_middleware_names(REMOTE_DASHBOARD_NAME_PREFIX);
        for name in &mws {
            assert!(
                objects
                    .iter()
                    .any(|o| o["kind"] == "Middleware" && o["metadata"]["name"] == *name),
                "missing middleware {name}"
            );
        }
        let routes = remote_dashboard_route_names(REMOTE_DASHBOARD_NAME_PREFIX);
        for name in &routes {
            assert!(objects
                .iter()
                .any(|o| o["kind"] == "IngressRoute" && o["metadata"]["name"] == *name));
        }
    }

    #[test]
    fn portal_service_uses_the_distinct_authelia_namespace() {
        let mut s = remote_spec();
        s.authelia_namespace = "identity".into();
        let objects = render_remote_dashboard(&s).unwrap();
        let route = objects
            .iter()
            .find(|o| {
                o["kind"] == "IngressRoute" && o["metadata"]["name"] == REMOTE_DASHBOARD_NAME_PREFIX
            })
            .unwrap();
        let portal = route["spec"]["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| {
                r["match"]
                    .as_str()
                    .unwrap()
                    .ends_with("PathPrefix(`/authelia`)")
            })
            .unwrap();
        assert_eq!(portal["services"][0]["name"], "naslos-authelia");
        assert_eq!(portal["services"][0]["namespace"], "identity");
        // UI and API stay in the platform namespace.
        let api = route["spec"]["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| {
                r["match"].as_str().unwrap().contains("PathPrefix(`/api`)")
                    && !r["match"].as_str().unwrap().contains("!PathPrefix(`/api`)")
            })
            .unwrap();
        assert_eq!(api["services"][0]["namespace"], "naslos");
    }

    #[test]
    fn raw_ip_rescue_route_uses_default_tls_and_netbird_allowlist() {
        let mut s = remote_spec();
        s.name_prefix = REMOTE_DASHBOARD_IP_NAME_PREFIX.into();
        s.host = "100.64.7.9".into();
        s.base_domain = "100.64.7.9".into();
        s.tls_secret = String::new();
        s.allow_cidrs = vec!["100.64.0.0/10".into()];
        let objects = render_remote_dashboard(&s).unwrap();
        let route = objects
            .iter()
            .find(|o| {
                o["kind"] == "IngressRoute"
                    && o["metadata"]["name"] == REMOTE_DASHBOARD_IP_NAME_PREFIX
            })
            .unwrap();
        assert!(route["spec"]["routes"][0]["match"]
            .as_str()
            .unwrap()
            .contains("Host(`100.64.7.9`)"));
        assert_eq!(route["spec"]["tls"], serde_json::json!({}));
        let forward = objects
            .iter()
            .find(|o| o["metadata"]["name"] == "naslos-remote-dashboard-ip-forwardauth")
            .unwrap();
        assert!(forward["spec"]["forwardAuth"]["address"]
            .as_str()
            .unwrap()
            .contains("authelia_url=https://100.64.7.9/authelia/"));
        let allow = objects
            .iter()
            .find(|o| o["metadata"]["name"] == "naslos-remote-dashboard-ip-ipallowlist")
            .unwrap();
        assert_eq!(
            allow["spec"]["ipAllowList"]["sourceRange"],
            serde_json::json!(["100.64.0.0/10"])
        );
    }

    #[test]
    fn local_only_accepts_a_cidr_list_for_source_range() {
        let mut s = spec();
        s.local_only = true;
        s.local_only_cidr = "192.168.1.0/24, 100.64.0.0/10".into();
        let objects = render(&s).unwrap();
        let allow = objects
            .iter()
            .find(|o| o["metadata"]["name"] == "nginx-ipallowlist")
            .unwrap();
        assert_eq!(
            allow["spec"]["ipAllowList"]["sourceRange"],
            serde_json::json!(["192.168.1.0/24", "100.64.0.0/10"])
        );
        assert_eq!(
            split_cidrs(" a , b\nc,,a "),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn portal_name_is_stable_and_safe() {
        let n = portal_name("Media.Example.com");
        assert!(n.starts_with("naslos-sso-portal-media-example-com-"));
        assert!(n.len() <= 63);
        assert_eq!(n, portal_name("Media.Example.com"));
    }
}

#[cfg(test)]
mod private_exposure_routing_tests {
    use super::*;
    use crate::apps::ExposureLevel;

    fn spec(level: ExposureLevel) -> Spec {
        Spec {
            name: "jellyfin".into(),
            namespace: "naslos-app-1".into(),
            route_namespace: "naslos-apps".into(),
            subdomain: "jellyfin".into(),
            base_domain: "lan.example.test".into(),
            level,
            managed_domain: "example.test".into(),
            tls: true,
            auth: true,
            local_only: level == ExposureLevel::Local,
            service: "jellyfin".into(),
            port: 8096,
            scheme: "http".into(),
            tls_secret: "naslos-lan-example-test-tls".into(),
            private_tls_secret: "naslos-example-test-tls".into(),
            authelia_service: "naslos-authelia".into(),
            authelia_port: 80,
            authelia_namespace: "naslos".into(),
            local_only_cidr: "192.0.2.0/24".into(),
            netbird_cidr: "100.64.0.0/10".into(),
            ..Default::default()
        }
    }

    fn route_matches(objects: &[serde_json::Value]) -> Vec<String> {
        let mut matches = Vec::new();
        for route in objects.iter().filter(|o| o["kind"] == "IngressRoute") {
            for entry in route["spec"]["routes"].as_array().unwrap() {
                matches.push(entry["match"].as_str().unwrap().to_string());
            }
        }
        matches
    }

    fn ingress_routes(objects: &[serde_json::Value]) -> Vec<&serde_json::Value> {
        objects
            .iter()
            .filter(|o| o["kind"] == "IngressRoute")
            .collect()
    }

    fn forward_auth_address<'a>(objects: &'a [serde_json::Value], name: &str) -> &'a str {
        objects
            .iter()
            .find(|o| o["kind"] == "Middleware" && o["metadata"]["name"] == name)
            .unwrap_or_else(|| panic!("middleware {name}"))["spec"]["forwardAuth"]["address"]
            .as_str()
            .unwrap()
    }

    fn allowlist(objects: &[serde_json::Value]) -> Vec<String> {
        let middleware = objects
            .iter()
            .find(|o| o["kind"] == "Middleware" && o["metadata"]["name"] == "jellyfin-ipallowlist")
            .expect("ipAllowList middleware");
        middleware["spec"]["ipAllowList"]["sourceRange"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn private_route_allows_lan_and_netbird_cidrs_and_keeps_the_local_host() {
        let objects = render(&spec(ExposureLevel::Private)).unwrap();
        let matches = route_matches(&objects);
        assert!(
            matches
                .iter()
                .any(|m| m == "Host(`jellyfin.lan.example.test`)"),
            "{matches:?}"
        );
        assert!(
            matches.iter().any(|m| m == "Host(`jellyfin.example.test`)"),
            "{matches:?}"
        );
        assert_eq!(
            allowlist(&objects),
            vec!["192.0.2.0/24".to_string(), "100.64.0.0/10".to_string()]
        );
        let routes = ingress_routes(&objects);
        assert_eq!(routes.len(), 2, "distinct hosts get per-host IngressRoutes");
        let local = routes
            .iter()
            .find(|r| r["metadata"]["name"] == "jellyfin")
            .unwrap();
        let remote = routes
            .iter()
            .find(|r| r["metadata"]["name"] == "jellyfin.private")
            .unwrap();
        assert_eq!(
            local["spec"]["tls"]["secretName"],
            "naslos-lan-example-test-tls"
        );
        assert_eq!(
            remote["spec"]["tls"]["secretName"],
            "naslos-example-test-tls"
        );
        assert!(local["spec"]["routes"][0]["match"]
            .as_str()
            .unwrap()
            .contains("jellyfin.lan.example.test"));
        assert!(remote["spec"]["routes"][0]["match"]
            .as_str()
            .unwrap()
            .contains("jellyfin.example.test"));
        assert!(forward_auth_address(&objects, FORWARD_AUTH_NAME)
            .contains("authelia_url=https://lan.example.test/authelia/"));
        assert!(forward_auth_address(&objects, FORWARD_AUTH_PRIVATE_NAME)
            .contains("authelia_url=https://example.test/authelia/"));
        for route in routes {
            assert_eq!(
                route["spec"]["entryPoints"],
                serde_json::json!(["websecure"])
            );
            for entry in route["spec"]["routes"].as_array().unwrap() {
                let names: Vec<&str> = entry["middlewares"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| m["name"].as_str().unwrap())
                    .collect();
                assert!(
                    names.contains(&"jellyfin-ipallowlist"),
                    "every Private route must carry the allowlist: {names:?}"
                );
            }
        }
    }

    #[test]
    fn private_route_never_renders_a_public_allowlist_or_collapses_hosts_it_shares() {
        let objects = render(&spec(ExposureLevel::Private)).unwrap();
        let cidrs = allowlist(&objects);
        assert!(!cidrs.iter().any(|c| c == "0.0.0.0/0" || c == "::/0"));
        assert!(cidrs.contains(&"100.64.0.0/10".to_string()));

        // When the app base domain is already the managed domain the local and
        // remote host collapse into one route, still allowlisted.
        let mut same = spec(ExposureLevel::Private);
        same.base_domain = "example.test".into();
        let objects = render(&same).unwrap();
        let matches = route_matches(&objects);
        assert_eq!(matches, vec!["Host(`jellyfin.example.test`)".to_string()]);
        assert_eq!(
            allowlist(&objects),
            vec!["192.0.2.0/24".to_string(), "100.64.0.0/10".to_string()]
        );
    }

    #[test]
    fn private_route_requires_lan_and_netbird_cidrs() {
        let mut missing_lan = spec(ExposureLevel::Private);
        missing_lan.local_only_cidr.clear();
        assert!(render(&missing_lan).is_err());
        let mut missing_netbird = spec(ExposureLevel::Private);
        missing_netbird.netbird_cidr.clear();
        assert!(render(&missing_netbird).is_err());
        let mut tls_off = spec(ExposureLevel::Private);
        tls_off.tls = false;
        assert!(render(&tls_off).is_err(), "Private requires TLS");
    }

    #[test]
    fn local_route_uses_only_the_lan_allowlist_and_public_has_none() {
        let objects = render(&spec(ExposureLevel::Local)).unwrap();
        assert_eq!(
            route_matches(&objects),
            vec!["Host(`jellyfin.lan.example.test`)".to_string()]
        );
        assert_eq!(allowlist(&objects), vec!["192.0.2.0/24".to_string()]);

        let objects = render(&spec(ExposureLevel::Public)).unwrap();
        assert!(
            !objects.iter().any(|o| {
                o["kind"] == "Middleware" && o["metadata"]["name"] == "jellyfin-ipallowlist"
            }),
            "Public keeps the existing un-allowlisted route"
        );
        assert_eq!(
            route_matches(&objects),
            vec!["Host(`jellyfin.lan.example.test`)".to_string()]
        );
    }

    #[test]
    fn spec_for_resolves_per_domain_tls_secrets_and_auth_domains() {
        let shared = Arc::new(std::sync::RwLock::new(crate::apps::RemoteExposure {
            known: true,
            connected: true,
            netbird_ip: Some("100.64.7.9".into()),
            managed_domain: Some("example.test".into()),
        }));
        let kube = Arc::new(crate::kube::Client::with_binary("true", "naslos-apps"));
        let router = KubeRouter::new(
            kube,
            Options {
                namespace: "naslos-apps".into(),
                tls_secret: "fallback-tls".into(),
                authelia_service: "naslos-authelia".into(),
                authelia_port: 80,
                authelia_namespace: "naslos".into(),
                local_only_cidr: "192.0.2.0/24".into(),
                netbird_cidr: "100.64.0.0/10".into(),
                remote_exposure: Some(shared),
                tls_secret_for: Some(Arc::new(|domain: &str| {
                    format!("naslos-{}-tls", domain.replace('.', "-"))
                })),
            },
        );
        let rec = Record {
            name: "jellyfin".into(),
            base_domain: "lan.example.test".into(),
            exposure: crate::apps::Exposure {
                subdomain: "jellyfin".into(),
                tls: true,
                auth: true,
                level: ExposureLevel::Private,
                service: "jellyfin".into(),
                port: 8096,
                scheme: "http".into(),
                ..crate::apps::Exposure::default()
            },
            ..Record::default()
        };
        let spec = router.spec_for(&rec, "naslos-app-1", "lan.example.test");
        assert_eq!(spec.tls_secret, "naslos-lan-example-test-tls");
        assert_eq!(spec.private_tls_secret, "naslos-example-test-tls");
        let objects = render(&spec).unwrap();
        let routes = ingress_routes(&objects);
        assert_eq!(routes.len(), 2);
        assert_eq!(
            routes
                .iter()
                .find(|r| r["metadata"]["name"] == "jellyfin")
                .unwrap()["spec"]["tls"]["secretName"],
            "naslos-lan-example-test-tls"
        );
        assert_eq!(
            routes
                .iter()
                .find(|r| r["metadata"]["name"] == "jellyfin.private")
                .unwrap()["spec"]["tls"]["secretName"],
            "naslos-example-test-tls"
        );

        // Both SSO domains are accepted and Authelia covers both cookies.
        let ssos = vec!["lan.example.test".to_string(), "example.test".to_string()];
        validate_route_auth_domains(&spec, &ssos).unwrap();
        let (cookies, rules) = crate::authelia::fragments(&ssos).unwrap();
        for domain in &ssos {
            assert!(cookies.contains(&format!("domain: {domain}")), "{cookies}");
            assert!(
                rules.contains(&format!("domain: '*.{domain}'")),
                "rules missing wildcard for {domain}: {rules}"
            );
        }
        // A managed domain outside the SSO list is refused for authenticated
        // Private routes instead of issuing an unusable login.
        let err =
            validate_route_auth_domains(&spec, &["lan.example.test".to_string()]).unwrap_err();
        assert!(err.contains("managed domain"), "{err}");
        // Same-host collapse keeps one route with the base-domain secret.
        let mut collapsed = rec.clone();
        collapsed.base_domain = "example.test".into();
        let spec = router.spec_for(&collapsed, "naslos-app-1", "example.test");
        let objects = render(&spec).unwrap();
        assert_eq!(ingress_routes(&objects).len(), 1);
        assert_eq!(
            ingress_routes(&objects)[0]["spec"]["tls"]["secretName"],
            "naslos-example-test-tls"
        );
    }

    #[test]
    fn legacy_local_only_spec_still_renders_the_lan_allowlist() {
        let mut legacy = spec(ExposureLevel::Public);
        legacy.local_only = true;
        let objects = render(&legacy).unwrap();
        assert_eq!(allowlist(&objects), vec!["192.0.2.0/24".to_string()]);
    }

    fn fake_kube(dir: &std::path::Path) -> (Arc<crate::kube::Client>, std::path::PathBuf) {
        let script = dir.join("kubectl");
        let log = dir.join("kubectl.log");
        let content = format!(
            r#"#!/bin/sh
echo "$@" >> '{}'
if [ "$1" = apply ]; then cat >/dev/null; fi
echo '{{}}'
exit 0
"#,
            log.display()
        );
        std::fs::write(&script, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (
            Arc::new(crate::kube::Client::with_binary(
                script.to_string_lossy().to_string(),
                "naslos-apps",
            )),
            log,
        )
    }

    fn fake_router(dir: &std::path::Path) -> (KubeRouter, std::path::PathBuf) {
        let (kube, log) = fake_kube(dir);
        let shared = Arc::new(std::sync::RwLock::new(crate::apps::RemoteExposure {
            known: true,
            connected: true,
            netbird_ip: Some("100.64.7.9".into()),
            managed_domain: Some("example.test".into()),
        }));
        let router = KubeRouter::new(
            kube,
            Options {
                namespace: "naslos-apps".into(),
                tls_secret: "fallback-tls".into(),
                authelia_service: "naslos-authelia".into(),
                authelia_port: 80,
                authelia_namespace: "naslos".into(),
                local_only_cidr: "192.0.2.0/24".into(),
                netbird_cidr: "100.64.0.0/10".into(),
                remote_exposure: Some(shared),
                tls_secret_for: Some(Arc::new(|domain: &str| {
                    format!("naslos-{}-tls", domain.replace('.', "-"))
                })),
            },
        );
        (router, log)
    }

    fn private_record(name: &str) -> Record {
        Record {
            name: name.into(),
            base_domain: "lan.example.test".into(),
            exposure: crate::apps::Exposure {
                subdomain: name.into(),
                tls: true,
                auth: true,
                level: ExposureLevel::Private,
                service: "app".into(),
                port: 8080,
                scheme: "http".into(),
                ..crate::apps::Exposure::default()
            },
            ..Record::default()
        }
    }

    #[tokio::test]
    async fn private_route_name_never_collides_with_an_app_named_foo_private() {
        let dir = tempfile::tempdir().unwrap();
        let (router, log) = fake_router(dir.path());
        let _ = ingress_routes(&render(&spec(ExposureLevel::Private)).unwrap());
        assert_ne!(private_route_name("foo"), "foo-private");
        assert!(
            crate::apps::validate_release_name("foo.private").is_err(),
            "a release cannot be named foo.private"
        );

        // Removing app `foo` must not delete an app literally named
        // `foo-private` (whose main IngressRoute has that name).
        router.delete("naslos-app-1", "foo").await.unwrap();
        let log_text = std::fs::read_to_string(&log).unwrap();
        assert!(
            log_text
                .lines()
                .any(|line| line.contains("delete ingressroute foo.private")),
            "{log_text}"
        );
        assert!(
            !log_text
                .lines()
                .any(|line| line.contains("delete ingressroute foo-private ")),
            "another app's main route must not be deleted: {log_text}"
        );

        // Applying a Private app `foo` (legacy-route cleanup runs) must also
        // not delete `foo-private`.
        let before = std::fs::read_to_string(&log).unwrap().lines().count();
        router
            .apply(
                &private_record("foo"),
                "naslos-app-1",
                "lan.example.test",
                &["lan.example.test".into(), "example.test".into()],
            )
            .await
            .unwrap();
        let log_text = std::fs::read_to_string(&log).unwrap();
        let new_lines: Vec<&str> = log_text.lines().skip(before).collect();
        assert!(
            !new_lines
                .iter()
                .any(|line| line.contains("delete ingressroute foo-private ")),
            "{log_text}"
        );
    }

    #[tokio::test]
    async fn validation_failure_withdraws_existing_routes() {
        let dir = tempfile::tempdir().unwrap();
        let (router, log) = fake_router(dir.path());
        let rec = private_record("jellyfin");
        let err = router
            .apply(
                &rec,
                "naslos-app-1",
                "lan.example.test",
                &["lan.example.test".to_string()],
            )
            .await
            .unwrap_err();
        assert!(err.contains("managed domain"), "{err}");
        let log_text = std::fs::read_to_string(&log).unwrap();
        assert!(
            log_text
                .lines()
                .any(|line| line.contains("delete ingressroute jellyfin.private")),
            "{log_text}"
        );
        assert!(
            log_text
                .lines()
                .any(|line| line.contains("delete ingressroute jellyfin ")),
            "{log_text}"
        );
    }
    #[test]
    fn public_share_route_is_isolated_with_security_headers_and_no_auth() {
        let spec = SharePublicSpec {
            host: "share.example.test".into(),
            route_namespace: "naslos-apps".into(),
            platform_namespace: "naslos".into(),
            tls_secret: "naslos-example-test-tls".into(),
            api_service: "naslos-api".into(),
            api_port: 8081,
        };
        let objects = render_share_public(&spec).unwrap();
        let strip = objects
            .iter()
            .find(|o| {
                o["kind"] == "Middleware"
                    && o["metadata"]["name"] == "naslos-share-public-strip-identity"
            })
            .unwrap();
        let request_headers = &strip["spec"]["headers"]["customRequestHeaders"];
        assert_eq!(request_headers["Remote-User"], "");
        assert_eq!(request_headers["Remote-Groups"], "");
        assert_eq!(request_headers["X-Naslos-Proxy-Secret"], "");
        let security = objects
            .iter()
            .find(|o| {
                o["kind"] == "Middleware"
                    && o["metadata"]["name"] == "naslos-share-public-security-headers"
            })
            .unwrap();
        assert_eq!(security["spec"]["headers"]["referrerPolicy"], "no-referrer");
        assert_eq!(
            security["spec"]["headers"]["customResponseHeaders"]["X-Robots-Tag"],
            "noindex, nofollow"
        );
        let route = objects
            .iter()
            .find(|o| o["kind"] == "IngressRoute" && o["metadata"]["name"] == "naslos-share-public")
            .unwrap();
        assert_eq!(route["metadata"]["namespace"], "naslos-apps");
        assert_eq!(
            route["spec"]["tls"]["secretName"],
            "naslos-example-test-tls"
        );
        let rule = &route["spec"]["routes"][0];
        assert_eq!(
            rule["match"],
            "Host(`share.example.test`) && PathPrefix(`/s`)"
        );
        let middleware_names: Vec<&str> = rule["middlewares"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            middleware_names,
            vec![
                "naslos-share-public-strip-identity",
                "naslos-share-public-security-headers"
            ]
        );
        assert!(!middleware_names.iter().any(|n| n.contains("forwardauth")));
        assert!(!middleware_names.iter().any(|n| n.contains("ipallowlist")));
        let service = &rule["services"][0];
        assert_eq!(service["name"], "naslos-api");
        assert_eq!(service["namespace"], "naslos");
        assert_eq!(service["port"], 8081);
        // Redirect route preserves the host but never carries auth.
        let redirect = objects
            .iter()
            .find(|o| {
                o["kind"] == "IngressRoute"
                    && o["metadata"]["name"] == "naslos-share-public-redirect"
            })
            .unwrap();
        assert_eq!(redirect["spec"]["entryPoints"][0], "web");
        assert_eq!(
            redirect["spec"]["routes"][0]["middlewares"][0]["name"],
            "naslos-share-public-redirect"
        );
    }
}
