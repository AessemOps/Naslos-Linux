//! Mutual TLS (mTLS) server configuration and kubelet-safe acceptor.
//!
//! Kubelet `httpGet` (`scheme: HTTPS`) probes on `/health` cannot present a
//! client certificate, so the TLS handshake uses
//! `WebPkiClientVerifier::builder_with_provider(...).allow_unauthenticated()`.
//! `MtlsAcceptor` inspects the completed rustls handshake and injects
//! `ClientCertVerified(bool)` into every request's extensions; `require_auth`
//! enforces `ClientCertVerified(true)` on every `/api/*` route when a client
//! CA is configured.

use axum::http::Request;
use axum_server::accept::Accept;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use rustls::server::WebPkiClientVerifier;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite};

/// Extension attached to every HTTP request by `MtlsAcceptor` indicating
/// whether the TLS peer presented a certificate chain verified against the
/// configured client CA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientCertVerified(pub bool);

/// Build a `RustlsConfig` from PEM cert/key files and an optional client CA
/// PEM file for mTLS.
pub fn build_rustls_config(
    cert_file: &str,
    key_file: &str,
    client_ca_file: &str,
) -> anyhow::Result<RustlsConfig> {
    #[allow(deprecated)] // ring matches the rest of the workspace
    let _ = rustls::crypto::ring::default_provider().install_default();
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| {
            #[allow(deprecated)]
            Arc::new(rustls::crypto::ring::default_provider())
        });

    let cert_pem = std::fs::read(cert_file)
        .map_err(|e| anyhow::anyhow!("reading TLS cert {cert_file}: {e}"))?;
    let key_pem =
        std::fs::read(key_file).map_err(|e| anyhow::anyhow!("reading TLS key {key_file}: {e}"))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut io::BufReader::new(cert_pem.as_slice()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("parsing TLS cert {cert_file}: {e}"))?;
    if certs.is_empty() {
        anyhow::bail!("TLS cert {cert_file} contains no certificates");
    }
    let key = rustls_pemfile::private_key(&mut io::BufReader::new(key_pem.as_slice()))
        .map_err(|e| anyhow::anyhow!("parsing TLS key {key_file}: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("TLS key {key_file} contains no private key"))?;

    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("configuring TLS versions: {e}"))?;

    let mut server_config = if !client_ca_file.trim().is_empty() {
        let ca_pem = std::fs::read(client_ca_file.trim())
            .map_err(|e| anyhow::anyhow!("reading mTLS client CA {client_ca_file}: {e}"))?;
        let mut roots = rustls::RootCertStore::empty();
        for c in rustls_pemfile::certs(&mut io::BufReader::new(ca_pem.as_slice())) {
            roots
                .add(c.map_err(|e| anyhow::anyhow!("parsing mTLS client CA: {e}"))?)
                .map_err(|e| anyhow::anyhow!("adding mTLS client CA: {e}"))?;
        }
        if roots.is_empty() {
            anyhow::bail!("mTLS client CA {client_ca_file} contains no certificates");
        }
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
            .allow_unauthenticated()
            .build()
            .map_err(|e| anyhow::anyhow!("building mTLS client verifier: {e}"))?;
        builder
            .with_client_cert_verifier(verifier)
            .with_single_cert(certs, key)
            .map_err(|e| anyhow::anyhow!("building mTLS ServerConfig: {e}"))?
    } else {
        builder
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| anyhow::anyhow!("building TLS ServerConfig: {e}"))?
    };

    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(RustlsConfig::from_config(Arc::new(server_config)))
}

#[derive(Clone)]
pub struct MtlsAcceptor {
    inner: RustlsAcceptor,
}

impl MtlsAcceptor {
    pub fn new(config: RustlsConfig) -> Self {
        Self {
            inner: RustlsAcceptor::new(config),
        }
    }
}

#[derive(Clone)]
pub struct MtlsService<S> {
    inner: S,
    verified: bool,
}

impl<S, B> tower::Service<Request<B>> for MtlsService<S>
where
    S: tower::Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> Self::Future {
        req.extensions_mut()
            .insert(ClientCertVerified(self.verified));
        self.inner.call(req)
    }
}

impl<I, S> Accept<I, S> for MtlsAcceptor
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Send + 'static,
{
    type Stream = <RustlsAcceptor as Accept<I, S>>::Stream;
    type Service = MtlsService<<RustlsAcceptor as Accept<I, S>>::Service>;
    type Future = Pin<Box<dyn Future<Output = io::Result<(Self::Stream, Self::Service)>> + Send>>;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        let inner = self.inner.clone();
        Box::pin(async move {
            let (tls_stream, svc) = inner.accept(stream, service).await?;
            let verified = tls_stream
                .get_ref()
                .1
                .peer_certificates()
                .is_some_and(|certs| !certs.is_empty());
            Ok((
                tls_stream,
                MtlsService {
                    inner: svc,
                    verified,
                },
            ))
        })
    }
}
