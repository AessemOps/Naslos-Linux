//! naslos-files entry point.

use clap::Parser;
use naslos_files::identity::IdentityResolver;
use naslos_files::server::{Options, Server};
use naslos_files::worker::{run_worker_main, WorkerManager};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(name = "naslos-files", version, about = "Naslos file broker")]
struct Cli {
    /// HTTPS listen address for the file broker API.
    #[arg(long, default_value = ":9092")]
    listen: String,
    /// Internal worker-process mode. The broker spawns itself per identity.
    #[arg(long = "files-worker", hide = true)]
    files_worker: bool,
    /// Unprivileged extractor sidecar mode (FR-RAG-08/10/12). Runs from the
    /// same image with no data mounts and dropped capabilities.
    #[arg(long = "extract-server", hide = true)]
    extract_server: bool,
    /// Unix socket path for extractor sidecar mode.
    #[arg(long = "extract-socket", default_value = naslos_files::extract::DEFAULT_SOCKET)]
    extract_socket: String,
}

fn main() {
    let cli = Cli::parse();

    // Worker mode must run on the single main thread before Tokio creates any
    // other threads: PR_SET_NO_NEW_PRIVS, the bounding-set drop and capset are
    // per-thread, so a pre-existing runtime would leave sibling threads
    // privileged.
    if cli.files_worker {
        std::process::exit(run_worker_main());
    }
    if cli.extract_server {
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime,
            Err(e) => {
                eprintln!("naslos-files extractor: {e}");
                std::process::exit(1);
            }
        };
        let path = PathBuf::from(&cli.extract_socket);
        if let Err(e) = runtime.block_on(naslos_files::extract::run_extractor_server(&path)) {
            eprintln!("naslos-files extractor: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(e) = run(cli) {
        eprintln!("naslos-files: {e}");
        std::process::exit(1);
    }
}

#[tokio::main]
async fn run(cli: Cli) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // There is no opt-out: the broker is privileged and must prove callers
    // are the API (the vmd/agent bearer-token pattern).
    let auth_token = std::env::var("FILES_TOKEN").unwrap_or_default();
    if auth_token.is_empty() {
        anyhow::bail!("FILES_TOKEN is required; mount it from the naslos-files Secret");
    }

    // One port of the vmd pattern: both TLS vars must be set together, and
    // plaintext requires the explicit chart opt-in.
    let tls_cert = std::env::var("FILES_TLS_CERT").unwrap_or_default();
    let tls_key = std::env::var("FILES_TLS_KEY").unwrap_or_default();
    let tls_client_ca = std::env::var("FILES_TLS_CLIENT_CA").unwrap_or_default();
    if tls_cert.is_empty() != tls_key.is_empty() {
        anyhow::bail!("FILES_TLS_CERT and FILES_TLS_KEY must be set together");
    }
    if tls_cert.is_empty() {
        if std::env::var("FILES_ALLOW_PLAINTEXT").as_deref() != Ok("1") {
            anyhow::bail!(
                "FILES_TLS_CERT/FILES_TLS_KEY are unset and FILES_ALLOW_PLAINTEXT is not 1; refusing to serve the files token in cleartext"
            );
        }
        tracing::warn!("naslos-files is serving plaintext (FILES_ALLOW_PLAINTEXT=1)");
    }

    let datasets_root = PathBuf::from(
        std::env::var("FILES_DATASETS_ROOT").unwrap_or_else(|_| "/var/mnt".to_string()),
    );
    let identity = Arc::new(
        IdentityResolver::from_env()
            .map_err(|e| anyhow::anyhow!("LDAP identity configuration failed: {e}"))?,
    );
    let exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("cannot resolve own executable: {e}"))?;
    let workers = Arc::new(WorkerManager::new(exe, datasets_root.clone()));

    let server = Server::new(
        cli.listen.clone(),
        Options {
            auth_token,
            tls_cert_file: tls_cert,
            tls_key_file: tls_key,
            tls_client_ca_file: tls_client_ca,
            datasets_root,
            identity,
            workers: Some(workers),
            root_probe: None,
            in_process_ops: false,
            index_owner: None,
            extractor_socket: None,
        },
    );

    tracing::info!("naslos-files listening on {}", cli.listen);

    tokio::select! {
        res = server.start() => {
            res.map_err(|e| anyhow::anyhow!("files server error: {e}"))?;
        }
        _ = shutdown_signal() => {
            tracing::info!("Shutting down...");
        }
    }
    Ok(())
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
