//! naslos-agent entry point (port of `agent/cmd/main.go`).

use clap::Parser;
use naslos_agent::server::{Options, Server};
use naslos_agent::shares::{self, SharesClient};
use naslos_agent::zfs::{RealRunner, SmartClient, ZfsClient};
use std::path::Path;
use std::sync::Arc;

const HOST_ROOT: &str = "/host";

#[derive(Parser, Debug)]
#[command(name = "naslos-agent", version, about = "Naslos privileged ZFS agent")]
struct Cli {
    /// Node name this agent runs on.
    #[arg(long, env = "NODE_NAME", default_value = "")]
    node: String,

    /// HTTP listen address for the agent API.
    #[arg(long, default_value = ":9090")]
    listen: String,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse_from(normalize_args(std::env::args().collect()));

    tracing::info!("naslos-agent starting on node {}", cli.node);

    let runner = Arc::new(RealRunner::new(HOST_ROOT));
    let client = Arc::new(ZfsClient::new(runner, HOST_ROOT));

    // ZFS is optional: on nodes without the extension the agent starts in
    // degraded mode and its ZFS endpoints return 503 instead of crash-looping.
    let zfs: Option<Arc<ZfsClient>> = if !client.is_zfs_available() {
        tracing::warn!(
            "ZFS not available on host — starting in degraded mode (ZFS endpoints return 503)"
        );
        None
    } else {
        // Import any existing pools (idempotent).
        if let Err(e) = client.import_pool("", false).await {
            tracing::info!("Note: zpool import returned: {e}");
        }
        Some(client)
    };

    // Share configuration needs the host root mounted at /host.
    let shares_client: Option<Arc<SharesClient>> = if !shares::is_available(Path::new(HOST_ROOT)) {
        tracing::warn!(
            "host root not available at /host — share configuration endpoints return 503"
        );
        None
    } else {
        // Share config and folder validation read /var (a hostPath with
        // HostToContainer propagation). The /host root bind does not receive
        // newly mounted ZFS datasets, so /host/var/mnt/Data was stale and the
        // New Share dialog saw every dataset as missing.
        //
        // `zfs` lives in the Talos host root (chroot runner); the bundled
        // getfacl/setfacl act on the host `/var` the pod already bind-mounts,
        // so they run directly from the agent image.
        let shares_runner = Arc::new(RealRunner::new(HOST_ROOT));
        Some(Arc::new(
            SharesClient::new("/")
                .with_runner(shares_runner)
                .with_acl_runner(Arc::new(naslos_agent::zfs::DirectRunner::default()))
                .with_recursive_acl_runner(Arc::new(
                    naslos_agent::zfs::DirectRunner::with_timeout(
                        naslos_agent::zfs::RECURSIVE_ACL_TIMEOUT,
                    ),
                )),
        ))
    };

    // There is no opt-out: the agent is privileged and must prove callers are
    // the API.
    let auth_token = std::env::var("AGENT_TOKEN").unwrap_or_default();
    if auth_token.is_empty() {
        eprintln!("AGENT_TOKEN is required; mount it from the naslos-agent Secret");
        std::process::exit(1);
    }

    // The agent is hostNetwork, so the bearer token must not cross the LAN in
    // cleartext. Both TLS vars must be set together or we refuse to start.
    let tls_cert = std::env::var("AGENT_TLS_CERT").unwrap_or_default();
    let tls_key = std::env::var("AGENT_TLS_KEY").unwrap_or_default();
    let tls_client_ca = std::env::var("AGENT_TLS_CLIENT_CA").unwrap_or_default();
    if (tls_cert.is_empty()) != (tls_key.is_empty()) {
        eprintln!("AGENT_TLS_CERT and AGENT_TLS_KEY must be set together");
        std::process::exit(1);
    }
    if tls_cert.is_empty() {
        // Fail closed: the token is root-equivalent and the agent is
        // hostNetwork. Plaintext must be an explicit, visible choice (the
        // chart sets AGENT_ALLOW_PLAINTEXT=1 only when agent.tls.enabled=false).
        if std::env::var("AGENT_ALLOW_PLAINTEXT").as_deref() != Ok("1") {
            eprintln!(
                "AGENT_TLS_CERT/AGENT_TLS_KEY are unset and AGENT_ALLOW_PLAINTEXT is not 1; refusing to serve the agent token in cleartext"
            );
            std::process::exit(1);
        }
        tracing::warn!("the agent is serving plaintext (AGENT_ALLOW_PLAINTEXT=1)");
    }

    // SMART is read-only and optional: without the bundled binary the endpoint
    // still returns the ZFS half of the per-disk health page.
    let smart = Arc::new(SmartClient::from_env(HOST_ROOT));

    let server = Server::new(
        cli.listen.clone(),
        zfs,
        shares_client,
        Some(smart),
        Options {
            auth_token,
            tls_cert_file: tls_cert,
            tls_key_file: tls_key,
            tls_client_ca_file: tls_client_ca,
        },
    );

    tracing::info!("naslos-agent listening on {}", cli.listen);

    tokio::select! {
        res = server.start() => {
            if let Err(e) = res {
                eprintln!("Agent server error: {e}");
                std::process::exit(1);
            }
        }
        _ = shutdown_signal() => {
            tracing::info!("Shutting down...");
        }
    }
}

/// Accept Go's single-dash long flags (`-listen`, `-node`) as well as `--…`.
fn normalize_args(mut argv: Vec<String>) -> Vec<String> {
    for arg in argv.iter_mut().skip(1) {
        match arg.as_str() {
            "-listen" => *arg = "--listen".to_string(),
            "-node" => *arg = "--node".to_string(),
            _ => {}
        }
    }
    argv
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}
