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
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    if cli.files_worker {
        std::process::exit(run_worker_main());
    }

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
        eprintln!("FILES_TOKEN is required; mount it from the naslos-files Secret");
        std::process::exit(1);
    }

    // One port of the vmd pattern: both TLS vars must be set together, and
    // plaintext requires the explicit chart opt-in.
    let tls_cert = std::env::var("FILES_TLS_CERT").unwrap_or_default();
    let tls_key = std::env::var("FILES_TLS_KEY").unwrap_or_default();
    if tls_cert.is_empty() != tls_key.is_empty() {
        eprintln!("FILES_TLS_CERT and FILES_TLS_KEY must be set together");
        std::process::exit(1);
    }
    if tls_cert.is_empty() {
        if std::env::var("FILES_ALLOW_PLAINTEXT").as_deref() != Ok("1") {
            eprintln!(
                "FILES_TLS_CERT/FILES_TLS_KEY are unset and FILES_ALLOW_PLAINTEXT is not 1; refusing to serve the files token in cleartext"
            );
            std::process::exit(1);
        }
        tracing::warn!("naslos-files is serving plaintext (FILES_ALLOW_PLAINTEXT=1)");
    }

    let datasets_root = PathBuf::from(
        std::env::var("FILES_DATASETS_ROOT").unwrap_or_else(|_| "/var/mnt".to_string()),
    );
    let identity = match IdentityResolver::from_env() {
        Ok(resolver) => Arc::new(resolver),
        Err(e) => {
            eprintln!("naslos-files LDAP identity configuration failed: {e}");
            std::process::exit(1);
        }
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("naslos-files cannot resolve its own executable: {e}");
            std::process::exit(1);
        }
    };
    let workers = Arc::new(WorkerManager::new(exe, datasets_root.clone()));

    let server = Server::new(
        cli.listen.clone(),
        Options {
            auth_token,
            tls_cert_file: tls_cert,
            tls_key_file: tls_key,
            datasets_root,
            identity,
            workers: Some(workers),
            root_probe: None,
        },
    );

    tracing::info!("naslos-files listening on {}", cli.listen);

    tokio::select! {
        res = server.start() => {
            if let Err(e) = res {
                eprintln!("files server error: {e}");
                std::process::exit(1);
            }
        }
        _ = shutdown_signal() => {
            tracing::info!("Shutting down...");
        }
    }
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
