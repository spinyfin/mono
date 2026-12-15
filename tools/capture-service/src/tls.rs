//! Capture-specific mTLS with atomic trust and policy reload. Every RPC checks
//! the current trust bundle, expiry and identity, including existing channels.
use std::collections::BTreeSet;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};

use anyhow::{Context as _, Result, bail};
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::ClientCertVerifier;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::server::TlsStream;
use tonic::transport::server::Connected;
use tonic::{Request, Status};
use x509_parser::extensions::GeneralName;

pub const CLIENT_ROLE_PREFIX: &str = "urn:capture:client:";

pub(crate) enum AuthorizationError {
    Unauthenticated(&'static str),
    PermissionDenied(&'static str),
}

impl From<AuthorizationError> for Status {
    fn from(error: AuthorizationError) -> Self {
        match error {
            AuthorizationError::Unauthenticated(message) => Self::unauthenticated(message),
            AuthorizationError::PermissionDenied(message) => Self::permission_denied(message),
        }
    }
}

pub struct Trust {
    pub(crate) server: Arc<rustls::ServerConfig>,
    verifier: Arc<dyn ClientCertVerifier>,
    allowed: BTreeSet<String>,
}

impl Trust {
    /// PEM material comes from protected operator files, never from a plan.
    pub fn from_pem(cert: &[u8], key: &[u8], ca: &[u8], hostname: &str, allowed: BTreeSet<String>) -> Result<Self> {
        if allowed
            .iter()
            .any(|id| !id.starts_with(CLIENT_ROLE_PREFIX) || id.len() == CLIENT_ROLE_PREFIX.len())
        {
            bail!("allowed identities must use urn:capture:client:<identity>");
        }
        let certs = rustls_pemfile::certs(&mut &*cert).collect::<Result<Vec<_>, _>>()?;
        let leaf = certs.first().context("empty server certificate")?;
        let (_, parsed) =
            x509_parser::parse_x509_certificate(leaf).map_err(|_| anyhow::anyhow!("invalid server certificate"))?;
        let san = parsed
            .subject_alternative_name()?
            .context("server certificate has no SAN")?;
        if hostname.is_empty()
            || !parsed.validity().is_valid()
            || !san
                .value
                .general_names
                .iter()
                .any(|n| matches!(n, GeneralName::DNSName(dns) if *dns == hostname))
        {
            bail!("server certificate must be current and name the configured host exactly");
        }
        let remaining = parsed.validity().not_after.timestamp()
            - std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs() as i64;
        if remaining < 30 * 24 * 60 * 60 {
            eprintln!(
                "capture server certificate expires in {} days; rotate the protected leaf files",
                remaining / 86400
            );
        }
        let key = rustls_pemfile::private_key(&mut &*key)?.context("missing server key")?;
        let mut roots = rustls::RootCertStore::empty();
        for cert in rustls_pemfile::certs(&mut &*ca) {
            roots.add(cert?)?;
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build()?;
        let mut server = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(verifier.clone())
            .with_single_cert(certs, key)?;
        server.alpn_protocols = vec![b"h2".to_vec()];
        Ok(Self {
            server: Arc::new(server),
            verifier,
            allowed,
        })
    }
}

#[derive(Clone)]
pub struct Security(Arc<RwLock<Arc<Trust>>>);

impl Security {
    pub fn new(trust: Trust) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(trust))))
    }

    pub fn reload(&self, trust: Trust) {
        *self.0.write().expect("trust lock poisoned") = Arc::new(trust);
    }

    pub(crate) fn snapshot(&self) -> Arc<Trust> {
        self.0.read().expect("trust lock poisoned").clone()
    }

    pub(crate) fn authorize<T>(&self, request: &Request<T>) -> Result<String, AuthorizationError> {
        let peer = request
            .extensions()
            .get::<Peer>()
            .ok_or(AuthorizationError::Unauthenticated("mTLS required"))?;
        let (leaf, chain) = peer
            .0
            .split_first()
            .ok_or(AuthorizationError::Unauthenticated("client certificate required"))?;
        let trust = self.snapshot();
        trust
            .verifier
            .verify_client_cert(leaf, chain, UnixTime::now())
            .map_err(|_| AuthorizationError::Unauthenticated("client certificate is no longer trusted or current"))?;
        let (_, cert) = x509_parser::parse_x509_certificate(leaf)
            .map_err(|_| AuthorizationError::Unauthenticated("invalid client certificate"))?;
        let san = cert
            .subject_alternative_name()
            .map_err(|_| AuthorizationError::Unauthenticated("invalid client SAN"))?
            .ok_or(AuthorizationError::PermissionDenied("capture-client role required"))?;
        let identities: BTreeSet<_> = san
            .value
            .general_names
            .iter()
            .filter_map(|name| match name {
                GeneralName::URI(uri) if uri.starts_with(CLIENT_ROLE_PREFIX) => Some(*uri),
                _ => None,
            })
            .collect();
        if identities.len() != 1 {
            return Err(AuthorizationError::PermissionDenied(
                "exactly one capture-client identity required",
            ));
        }
        let identity = identities.first().expect("one identity");
        if !trust.allowed.contains(*identity) {
            return Err(AuthorizationError::PermissionDenied(
                "capture-client identity is not allowed",
            ));
        }
        Ok((*identity).to_owned())
    }
}

#[derive(Clone)]
pub(crate) struct Peer(Vec<CertificateDer<'static>>);

pub(crate) struct Connection(pub TlsStream<TcpStream>);

impl Connected for Connection {
    type ConnectInfo = Peer;
    fn connect_info(&self) -> Peer {
        Peer(self.0.get_ref().1.peer_certificates().unwrap_or_default().to_vec())
    }
}

impl AsyncRead for Connection {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
