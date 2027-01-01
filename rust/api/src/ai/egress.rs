//! Model-provider URL policy and connect-time pinned resolver (FR-RAG-03).
//!
//! Cloud presets are public HTTPS on port 443 only. An own-server preset
//! (Ollama/Custom) may opt in to a private network path limited to the node
//! CIDR (`networkPolicy.nodeCIDR`, passed as `AI_PRIVATE_CIDRS`) or a Service
//! in a Naslos app namespace; plaintext HTTP is allowed only on that private
//! path and returns a warning. Loopback, link-local/metadata, the node IP and
//! other cluster addresses are always refused.
//!
//! The resolver reuses `cloud::net::resolve_pinned`, so DNS is resolved once
//! at connect time and reqwest dials only vetted addresses. Redirects are not
//! followed by reqwest itself; [`validate_redirect`] checks every target
//! against the same policy before the client retries it.

use std::net::IpAddr;

use ipnet::IpNet;

use crate::cloud::net::{canonical, is_ipv4_compatible, parse_cidr_list, resolve_pinned};

pub const PLAINTEXT_WARNING: &str = "Plaintext HTTP is allowed only for a private own server; the API key and prompts cross the network unencrypted.";

const RESOLVER_REJECTION: &str = "the model endpoint resolves to a blocked or non-allowlisted address (loopback, metadata, node IP, cluster or private range)";

/// The network policy inputs for model connections.
#[derive(Debug, Clone, Default)]
pub struct AiNetConfig {
    /// Node CIDR(s) allowed for a private-network opt-in (`AI_PRIVATE_CIDRS`).
    pub private_cidrs: Vec<IpNet>,
    /// Pod and service CIDRs, always refused except for an allowlisted app
    /// Service hostname in private mode (`AI_CLUSTER_CIDRS`).
    pub cluster_cidrs: Vec<IpNet>,
    /// Naslos app namespaces whose Services may be reached on the private path.
    pub app_namespaces: Vec<String>,
    /// Cluster DNS suffix (`AI_CLUSTER_DOMAIN`, default `cluster.local`).
    pub cluster_domain: String,
    /// This node's own address (`NASLOS_NODE_IP`), always refused.
    pub node_ip: Option<IpAddr>,
    /// Test-only escape hatch for a loopback mock provider server. Never set
    /// from the environment; production construction leaves it false.
    pub allow_loopback_for_tests: bool,
}

impl AiNetConfig {
    pub fn from_env() -> Self {
        let private_cidrs = parse_cidr_list(&std::env::var("AI_PRIVATE_CIDRS").unwrap_or_default())
            .unwrap_or_else(|e| {
                tracing::warn!("ignoring AI_PRIVATE_CIDRS: {e}");
                Vec::new()
            });
        let cluster_raw = std::env::var("AI_CLUSTER_CIDRS")
            .unwrap_or_else(|_| "10.244.0.0/16,10.96.0.0/12".to_string());
        let cluster_cidrs = parse_cidr_list(&cluster_raw).unwrap_or_else(|e| {
            tracing::warn!("ignoring AI_CLUSTER_CIDRS: {e}");
            Vec::new()
        });
        let app_namespaces = std::env::var("AI_APP_NAMESPACES")
            .unwrap_or_else(|_| "naslos-apps,naslos-apps-priv".to_string())
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let cluster_domain = std::env::var("AI_CLUSTER_DOMAIN")
            .ok()
            .map(|s| s.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "cluster.local".to_string());
        let node_ip = std::env::var("NASLOS_NODE_IP")
            .ok()
            .and_then(|v| v.trim().parse().ok());
        Self {
            private_cidrs,
            cluster_cidrs,
            app_namespaces,
            cluster_domain,
            node_ip,
            allow_loopback_for_tests: false,
        }
    }

    pub fn is_app_namespace(&self, namespace: &str) -> bool {
        self.app_namespaces
            .iter()
            .any(|ns| ns.eq_ignore_ascii_case(namespace))
    }

    /// Parse a Kubernetes Service hostname in a Naslos app namespace.
    ///
    /// Accepted shapes (case-insensitive, trailing dot allowed):
    /// `svc.ns`, `svc.ns.svc`, `svc.ns.svc.<cluster-domain>`.
    pub fn service_host(&self, host: &str) -> Option<(String, String)> {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let suffix = format!(".{}", self.cluster_domain);
        let short = host.strip_suffix(&suffix).unwrap_or(&host);
        let labels: Vec<&str> = short.split('.').collect();
        let (service, namespace) = match labels.as_slice() {
            [svc, ns] => (*svc, *ns),
            [svc, ns, "svc"] => (*svc, *ns),
            _ => return None,
        };
        if !is_dns_label(service) || !is_dns_label(namespace) {
            return None;
        }
        if !self.is_app_namespace(namespace) {
            return None;
        }
        Some((service.to_string(), namespace.to_string()))
    }

    fn loopback_allowed(&self, ip: &IpAddr) -> bool {
        self.allow_loopback_for_tests && ip.is_loopback()
    }

    fn in_private_cidr(&self, ip: &IpAddr) -> bool {
        self.private_cidrs.iter().any(|net| net.contains(ip))
    }

    fn in_cluster_cidr(&self, ip: &IpAddr) -> bool {
        self.cluster_cidrs.iter().any(|net| net.contains(ip))
    }

    /// Whether `ip` may be dialed for a request to `host` on `port`.
    pub fn address_allowed(
        &self,
        host: &str,
        ip: &IpAddr,
        port: u16,
        plaintext: bool,
        private_network: bool,
    ) -> bool {
        if port == 0 {
            return false;
        }
        let ip = canonical(*ip);
        if self.loopback_allowed(&ip) {
            return true;
        }
        if self.node_ip.is_some_and(|node| canonical(node) == ip) {
            return false;
        }
        if always_blocked(&ip) {
            return false;
        }
        let service = self.service_host(host).is_some();

        // Private opt-in path: a Service in a Naslos app namespace, or an
        // address inside the node CIDR. Plaintext is allowed only here. A
        // private-network opt-in never falls through to a public address.
        if private_network {
            if self.node_ip.is_none() && !self.allow_loopback_for_tests {
                return false;
            }
            if service && self.in_cluster_cidr(&ip) {
                return true;
            }
            if !self.in_cluster_cidr(&ip) && self.in_private_cidr(&ip) {
                return true;
            }
            return false;
        }

        // Everything else in the cluster stays blocked.
        if self.in_cluster_cidr(&ip) {
            return false;
        }
        // Public path: HTTPS 443 only, and never a private address.
        if plaintext || port != 443 || is_private_like(&ip) {
            return false;
        }
        true
    }
}

fn is_private_like(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

fn is_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

/// Loopback, link-local/metadata, CGNAT, multicast, unspecified, reserved and
/// IPv6 ULA are always refused. RFC1918 addresses are not handled here: they
/// are judgeable only through the node-CIDR private allowlist.
fn always_blocked(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_private() {
                return false;
            }
            crate::ddns::drivers::blocked_ip(ip) || v4.is_loopback()
        }
        IpAddr::V6(v6) => {
            if is_ipv4_compatible(&IpAddr::V6(*v6)) {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return always_blocked(&IpAddr::V4(v4));
            }
            // ULA is private-like: allowed only through the node-CIDR list.
            let is_ula = (v6.segments()[0] & 0xfe00) == 0xfc00;
            if is_ula {
                return false;
            }
            crate::ddns::drivers::blocked_ip(ip) || v6.is_loopback()
        }
    }
}

/// A validated base URL plus the transport details the client needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedEndpoint {
    /// Scheme + host + optional port + path, without a trailing slash.
    pub base_url: String,
    pub host: String,
    pub port: u16,
    pub plaintext: bool,
    pub private_network: bool,
    /// Present when the URL uses HTTP on the private path.
    pub warning: Option<String>,
}

/// Validate a base URL for a model connection. Hostnames are resolved and
/// checked again at connect time by the pinned resolver.
pub fn validate_url(
    raw: &str,
    private_network: bool,
    config: &AiNetConfig,
) -> Result<ValidatedEndpoint, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("baseUrl is required".to_string());
    }
    if trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err("baseUrl path must not contain . or .. segments".to_string());
    }
    let mut url = reqwest::Url::parse(trimmed).map_err(|e| format!("invalid baseUrl: {e}"))?;
    let scheme = url.scheme().to_string();
    if scheme != "https" && scheme != "http" {
        return Err(
            "baseUrl must start with https:// (or http:// for a private own server)".to_string(),
        );
    }
    let plaintext = scheme == "http";
    if plaintext && !private_network {
        return Err(
            "refusing plaintext http: cloud endpoints must use HTTPS on port 443, and http is allowed only with the private network opt-in for an own server"
                .to_string(),
        );
    }
    if url.username() != "" || url.password().is_some() {
        return Err("baseUrl must not embed credentials".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("baseUrl must not carry a query or fragment".to_string());
    }
    let path = url.path().to_string();
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err("baseUrl path must not contain . or .. segments".to_string());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "baseUrl has no host".to_string())?
        .to_string();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host)
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err("baseUrl has no host".to_string());
    }
    if host == "localhost" || host.ends_with(".localhost") {
        return Err("baseUrl host must not be loopback/localhost".to_string());
    }
    let port = url
        .port_or_known_default()
        .filter(|port| *port != 0)
        .ok_or_else(|| "baseUrl has an invalid port".to_string())?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !config.address_allowed(&host, &ip, port, plaintext, private_network) {
            return Err(
                "baseUrl address is blocked (loopback, metadata, node IP, cluster or non-allowlisted private range)"
                    .to_string(),
            );
        }
    } else {
        crate::alert_transport::normalize_host(&host)
            .map_err(|e| format!("invalid baseUrl host: {e}"))?;
        if !private_network && port != 443 {
            return Err("cloud endpoints must use HTTPS on port 443".to_string());
        }
        if plaintext && config.service_host(&host).is_none() {
            // A private HTTP hostname must still resolve into the private
            // allowlist at connect time; the resolver enforces that.
        }
    }
    // Normalize the trailing slash so endpoint joining is unambiguous.
    url.set_query(None);
    url.set_fragment(None);
    let mut base_url = url.as_str().trim_end_matches('/').to_string();
    if base_url.is_empty() {
        base_url = format!("{scheme}://{host}");
    }
    let warning = if plaintext {
        Some(PLAINTEXT_WARNING.to_string())
    } else {
        None
    };
    Ok(ValidatedEndpoint {
        base_url,
        host,
        port,
        plaintext,
        private_network,
        warning,
    })
}

/// Validate a redirect target against the same policy as the original URL.
/// Redirects never downgrade HTTPS to HTTP, and a private-network opt-in must
/// still be in force for a private target.
pub fn validate_redirect(
    current: &ValidatedEndpoint,
    location: &str,
    config: &AiNetConfig,
) -> Result<ValidatedEndpoint, String> {
    validate_redirect_from_url(current, &current.base_url, location, config)
}

/// Validate a redirect `Location` resolved against the actual request URL.
pub fn validate_redirect_from_url(
    current: &ValidatedEndpoint,
    request_url: &str,
    location: &str,
    config: &AiNetConfig,
) -> Result<ValidatedEndpoint, String> {
    let current_url = reqwest::Url::parse(request_url)
        .map_err(|e| format!("invalid current endpoint for redirect: {e}"))?;
    let target = current_url
        .join(location.trim())
        .map_err(|e| format!("invalid redirect location: {e}"))?;
    if current_url.origin() != target.origin() {
        return Err(
            "refusing a cross-origin redirect: the model endpoint must not redirect to another scheme, host or port"
                .to_string(),
        );
    }
    let target_str = target.to_string();
    let next = validate_url(&target_str, current.private_network, config)?;
    if !current.plaintext && next.plaintext {
        return Err("refusing a redirect that downgrades HTTPS to HTTP".to_string());
    }
    Ok(next)
}

/// The connect-time resolver for one validated endpoint. It delegates to
/// `cloud::net::resolve_pinned` so the DNS pinning and filtering semantics are
/// shared with cloud backup endpoints.
#[derive(Clone)]
pub struct AiDns {
    pub endpoint: ValidatedEndpoint,
    pub config: AiNetConfig,
}

impl reqwest::dns::Resolve for AiDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let endpoint = self.endpoint.clone();
        let config = self.config.clone();
        Box::pin(async move {
            let port = endpoint.port;
            resolve_pinned(
                &host,
                port,
                move |host, ip| {
                    config.address_allowed(
                        host,
                        ip,
                        port,
                        endpoint.plaintext,
                        endpoint.private_network,
                    )
                },
                RESOLVER_REJECTION,
            )
            .await
        })
    }
}

/// Build the HTTP client for one endpoint: rustls with the compiled-in trust
/// anchors, no proxy, no automatic redirects (the client validates each
/// redirect explicitly) and the pinned resolver.
fn total_timeout(streaming: bool) -> Option<std::time::Duration> {
    if streaming {
        // Streaming responses have no total deadline: an SSE answer may take
        // longer than 30s. Connection setup and per-chunk idle time stay
        // bounded by the client/reader.
        None
    } else {
        Some(std::time::Duration::from_secs(30))
    }
}

fn build_http_client(
    endpoint: &ValidatedEndpoint,
    config: &AiNetConfig,
    streaming: bool,
) -> Result<reqwest::Client, String> {
    let dns = AiDns {
        endpoint: endpoint.clone(),
        config: config.clone(),
    };
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .https_only(!endpoint.plaintext)
        .connect_timeout(std::time::Duration::from_secs(10))
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .dns_resolver(std::sync::Arc::new(dns));
    if let Some(timeout) = total_timeout(streaming) {
        builder = builder.timeout(timeout);
    }
    builder
        .build()
        .map_err(|e| format!("building the model HTTP client: {e}"))
}

pub fn http_client(
    endpoint: &ValidatedEndpoint,
    config: &AiNetConfig,
) -> Result<reqwest::Client, String> {
    build_http_client(endpoint, config, false)
}

/// Client for SSE `/chat/completions` requests: no total request timeout (so a
/// long answer is not aborted at 30 seconds); `chat_stream` enforces a
/// per-chunk idle timeout while reading.
pub fn http_client_streaming(
    endpoint: &ValidatedEndpoint,
    config: &AiNetConfig,
) -> Result<reqwest::Client, String> {
    build_http_client(endpoint, config, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> AiNetConfig {
        AiNetConfig {
            private_cidrs: parse_cidr_list("10.20.30.0/24").unwrap(),
            cluster_cidrs: parse_cidr_list("10.244.0.0/16,10.96.0.0/12").unwrap(),
            app_namespaces: vec!["naslos-apps".into(), "naslos-apps-priv".into()],
            cluster_domain: "cluster.local".into(),
            node_ip: Some("10.20.30.38".parse().unwrap()),
            allow_loopback_for_tests: false,
        }
    }

    fn allowed(
        cfg: &AiNetConfig,
        host: &str,
        ip: &str,
        port: u16,
        plain: bool,
        private: bool,
    ) -> bool {
        cfg.address_allowed(host, &ip.parse().unwrap(), port, plain, private)
    }

    #[test]
    fn streaming_client_builds_without_a_total_timeout() {
        let cfg = cfg();
        let endpoint = validate_url("https://api.openai.com/v1", false, &cfg).unwrap();
        assert_eq!(total_timeout(true), None);
        assert_eq!(
            total_timeout(false),
            Some(std::time::Duration::from_secs(30))
        );
        assert!(http_client_streaming(&endpoint, &cfg).is_ok());
        assert!(http_client(&endpoint, &cfg).is_ok());
    }

    #[test]
    fn cloud_requires_https_443_and_public_addresses() {
        let cfg = cfg();
        let ok = validate_url("https://api.openai.com/v1", false, &cfg).unwrap();
        assert_eq!(ok.base_url, "https://api.openai.com/v1");
        assert_eq!(ok.port, 443);
        assert!(!ok.plaintext);
        assert!(ok.warning.is_none());

        assert!(validate_url("http://api.openai.com/v1", false, &cfg).is_err());
        assert!(validate_url("https://api.openai.com:8443/v1", false, &cfg).is_err());
        // Public hostnames parse but the connect-time resolver refuses them in
        // private-network mode.
        assert!(validate_url("https://api.openai.com:8443/v1", true, &cfg).is_ok());
        assert!(!allowed(
            &cfg,
            "api.openai.com",
            "8.8.8.8",
            8443,
            false,
            true
        ));
        assert!(validate_url("https://user:pw@api.openai.com/v1", false, &cfg).is_err());
        assert!(validate_url("https://api.openai.com/v1?x=1", false, &cfg).is_err());
        assert!(validate_url("https://api.openai.com/v1#frag", false, &cfg).is_err());
        assert!(validate_url("https://api.openai.com/v1/../x", false, &cfg).is_err());
        assert!(validate_url("ftp://api.openai.com/v1", false, &cfg).is_err());
    }

    #[test]
    fn loopback_metadata_node_ip_and_cluster_are_blocked_even_with_opt_in() {
        let cfg = cfg();
        for ip in [
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "100.64.0.1",
            "fd00::1",
            "fe80::1",
            "10.20.30.38",
            "10.244.0.5",
            "10.96.0.1",
        ] {
            assert!(
                !allowed(&cfg, "ollama.example.test", ip, 11434, true, true),
                "{ip} must be blocked"
            );
            assert!(
                !allowed(&cfg, "ollama.example.test", ip, 443, false, false),
                "{ip} must be blocked"
            );
            assert!(
                validate_url(&format!("http://{ip}:11434/v1"), true, &cfg).is_err(),
                "{ip} literal must be rejected"
            );
        }
        assert!(validate_url("https://169.254.169.254/v1", false, &cfg).is_err());
        assert!(validate_url("https://127.0.0.1/v1", false, &cfg).is_err());
        assert!(validate_url("https://localhost/v1", false, &cfg).is_err());
    }

    #[test]
    fn private_opt_in_is_limited_to_node_cidr_or_app_service() {
        let cfg = cfg();
        assert!(allowed(
            &cfg,
            "ollama.lan",
            "10.20.30.50",
            11434,
            true,
            true
        ));
        assert!(!allowed(
            &cfg,
            "ollama.lan",
            "10.20.30.50",
            11434,
            true,
            false
        ));
        assert!(!allowed(
            &cfg,
            "ollama.lan",
            "10.20.31.50",
            11434,
            true,
            true
        ));
        assert!(!allowed(
            &cfg,
            "ollama.lan",
            "10.20.30.50",
            443,
            false,
            false
        ));
        // An app Service may resolve to a cluster address only with opt-in.
        assert!(allowed(
            &cfg,
            "ollama.naslos-apps.svc.cluster.local",
            "10.96.0.42",
            11434,
            true,
            true
        ));
        assert!(!allowed(
            &cfg,
            "ollama.naslos-apps.svc.cluster.local",
            "10.96.0.42",
            11434,
            true,
            false
        ));
        // A non-app namespace or literal ClusterIP is not a Service exemption.
        assert!(!allowed(
            &cfg,
            "ollama.default.svc.cluster.local",
            "10.96.0.42",
            11434,
            true,
            true
        ));
        assert!(!allowed(
            &cfg,
            "10.96.0.42",
            "10.96.0.42",
            11434,
            true,
            true
        ));
        // A private-network opt-in never falls through to a public address.
        assert!(!allowed(
            &cfg,
            "api.example.com",
            "8.8.8.8",
            443,
            false,
            true
        ));
        assert!(!allowed(
            &cfg,
            "api.example.com",
            "8.8.8.8",
            8443,
            false,
            true
        ));
        assert!(!allowed(&cfg, "api.example.com", "8.8.8.8", 80, true, true));
        // The public path (private opt-in off) is HTTPS 443 only.
        assert!(allowed(
            &cfg,
            "api.example.com",
            "8.8.8.8",
            443,
            false,
            false
        ));
        assert!(!allowed(
            &cfg,
            "api.example.com",
            "8.8.8.8",
            8443,
            false,
            false
        ));
    }

    #[test]
    fn private_network_with_a_public_url_is_refused() {
        let cfg = cfg();
        // Literal public IPs are rejected at validation time.
        assert!(validate_url("https://8.8.8.8/v1", true, &cfg).is_err());
        assert!(validate_url("https://api.openai.com/v1", false, &cfg).is_ok());
        // A public hostname still cannot be dialed with the private opt-in.
        assert!(!allowed(
            &cfg,
            "api.openai.com",
            "8.8.8.8",
            443,
            false,
            true
        ));
        assert!(validate_url("https://api.openai.com/v1", true, &cfg)
            .map(|endpoint| {
                endpoint.private_network
                    && !cfg.address_allowed(
                        &endpoint.host,
                        &"8.8.8.8".parse().unwrap(),
                        endpoint.port,
                        endpoint.plaintext,
                        endpoint.private_network,
                    )
            })
            .unwrap_or(true));
    }

    #[test]
    fn private_network_egress_requires_a_configured_node_ip() {
        let mut unset = cfg();
        unset.node_ip = None;
        assert!(!allowed(
            &unset,
            "ollama.lan",
            "10.20.30.50",
            11434,
            true,
            true
        ));
        assert!(!allowed(
            &unset,
            "ollama.naslos-apps.svc.cluster.local",
            "10.96.0.42",
            11434,
            true,
            true
        ));
        assert!(validate_url("http://10.20.30.50:11434/v1", true, &unset).is_err());
        // Test-only loopback configuration keeps its escape hatch.
        unset.allow_loopback_for_tests = true;
        assert!(allowed(
            &unset,
            "ollama.lan",
            "10.20.30.50",
            11434,
            true,
            true
        ));
    }

    #[test]
    fn ipv4_compatible_ipv6_is_blocked_everywhere() {
        let cfg = cfg();
        for ip in ["::8.8.8.8", "::127.0.0.1", "::169.254.169.254"] {
            assert!(
                !allowed(&cfg, "api.example.com", ip, 443, false, false),
                "{ip} must be blocked"
            );
            assert!(
                !allowed(&cfg, "ollama.lan", ip, 11434, true, true),
                "{ip} must be blocked"
            );
            assert!(
                validate_url(&format!("https://[{ip}]/v1"), false, &cfg).is_err(),
                "{ip} must be rejected"
            );
        }
    }

    #[test]
    fn private_http_is_accepted_with_a_warning_and_service_shapes_parse() {
        let cfg = cfg();
        let endpoint = validate_url(
            "http://ollama.naslos-apps.svc.cluster.local:11434/v1",
            true,
            &cfg,
        )
        .unwrap();
        assert!(endpoint.plaintext);
        assert!(endpoint.warning.is_some());
        assert_eq!(
            endpoint.base_url,
            "http://ollama.naslos-apps.svc.cluster.local:11434/v1"
        );
        assert!(cfg
            .service_host("ollama.naslos-apps.svc.cluster.local")
            .is_some());
        assert!(cfg.service_host("ollama.naslos-apps.svc").is_some());
        assert!(cfg.service_host("ollama.naslos-apps").is_some());
        assert!(cfg
            .service_host("ollama.naslos-apps.svc.cluster.local.")
            .is_some());
        assert!(cfg.service_host("ollama.other.svc.cluster.local").is_none());
        // HTTP to a public hostname parses but the resolver refuses it.
        assert!(validate_url("http://api.openai.com/v1", true, &cfg).is_ok());
        assert!(!allowed(&cfg, "api.openai.com", "8.8.8.8", 80, true, true));
        // HTTP to a private literal in the node CIDR is accepted with warning.
        let private = validate_url("http://10.20.30.50:11434/v1", true, &cfg).unwrap();
        assert!(private.warning.is_some());
        assert!(validate_url("http://10.20.30.50:11434/v1", false, &cfg).is_err());
    }

    #[test]
    fn redirects_are_revalidated_and_cannot_downgrade_or_reach_blocked_targets() {
        let cfg = cfg();
        let original = validate_url("https://api.openai.com/v1", false, &cfg).unwrap();
        let next =
            validate_redirect(&original, "https://api.openai.com/v2/embeddings", &cfg).unwrap();
        assert_eq!(next.base_url, "https://api.openai.com/v2/embeddings");
        assert!(validate_redirect(&original, "http://api.openai.com/v1", &cfg).is_err());
        assert!(validate_redirect(&original, "https://169.254.169.254/latest", &cfg).is_err());
        assert!(validate_redirect(&original, "http://127.0.0.1/x", &cfg).is_err());
        assert!(validate_redirect(&original, "https://10.20.30.50/v1", &cfg).is_err());

        // A private-endpoint connection that was HTTPS still cannot downgrade.
        let private = validate_url("https://10.20.30.50:11434/v1", true, &cfg).unwrap();
        assert!(validate_redirect(&private, "http://10.20.30.50:11434/v1", &cfg).is_err());
        let same = validate_redirect(&private, "https://10.20.30.50:11434/v2", &cfg).unwrap();
        assert_eq!(same.port, 11434);

        // Cross-origin redirects are refused even when both hosts are allowed
        // by the address policy (Authorization and body would be re-sent).
        let err = validate_redirect(&original, "https://api.mistral.ai/v1", &cfg).unwrap_err();
        assert!(err.contains("cross-origin"), "{err}");
        let err = validate_redirect(&original, "https://api.openai.com:8443/v1", &cfg).unwrap_err();
        assert!(err.contains("cross-origin"), "{err}");
        let err = validate_redirect(&original, "http://api.openai.com/v1", &cfg).unwrap_err();
        assert!(err.contains("cross-origin"), "{err}");
    }

    #[test]
    fn test_allow_loopback_is_opt_in_and_never_from_env() {
        let cfg = cfg();
        assert!(!allowed(&cfg, "127.0.0.1", "127.0.0.1", 1234, true, true));
        let mut mock = cfg.clone();
        mock.allow_loopback_for_tests = true;
        assert!(allowed(&mock, "127.0.0.1", "127.0.0.1", 1234, true, true));
        assert!(validate_url("http://127.0.0.1:1234/v1", true, &mock).is_ok());
    }
}
