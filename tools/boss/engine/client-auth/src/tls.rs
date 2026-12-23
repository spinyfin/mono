//! Engine-owned ECDSA P-256 root CA and server leaf certificate bootstrap
//! for the client API TLS 1.3 listener.
//!
//! Layout under `<state_root>/client-api-tls/` (mode `0700`):
//! - `ca.pem`, `ca-key.pem` (10-year self-signed ECDSA P-256 root CA)
//! - `server.pem`, `server-key.pem` (397-day leaf cert, auto-rotated on startup
//!   when expiring within 30 days or when requested SANs change, keeping the CA
//!   stable so pinned clients never need to re-pair)
//!
//! Private key files are written atomically with mode `0600`. Loading fails
//! closed if the directory or any private key is readable/writable by other
//! users, or if a CA certificate exists without its key.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::net::IpAddr;
#[cfg(test)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::PublicKeyData as _;
use rcgen::string::Ia5String;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use thiserror::Error;
use x509_parser::extensions::GeneralName;

pub const CA_CERT_FILE: &str = "ca.pem";
pub const CA_KEY_FILE: &str = "ca-key.pem";
pub const SERVER_CERT_FILE: &str = "server.pem";
pub const SERVER_KEY_FILE: &str = "server-key.pem";

const CA_COMMON_NAME: &str = "Boss client API root CA";
const SERVER_COMMON_NAME: &str = "Boss client API";

/// Validity window for the self-signed root CA (10 years).
pub const CA_LIFETIME: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);
/// Validity window for the leaf server certificate (397 days, matching Apple's limit).
pub const LEAF_LIFETIME: Duration = Duration::from_secs(397 * 24 * 60 * 60);
/// Regenerate the leaf server certificate on startup when remaining validity drops below 30 days.
pub const LEAF_RENEWAL_WINDOW: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CLOCK_SKEW_ALLOWANCE: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Error)]
pub enum TlsError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path} is accessible by other users; TLS material must be owner-only")]
    InsecurePermissions { path: PathBuf },
    #[error("{path} must be a regular file or directory of the expected type, not a symlink")]
    InvalidFileType { path: PathBuf },
    #[error("{path} exists without its private key; refusing to replace the pinned CA")]
    CaKeyMissing { path: PathBuf },
    #[error("{path} does not match the CA private key; refusing to issue an invalid chain")]
    CaKeyMismatch { path: PathBuf },
    #[error("no SAN entries (IP addresses or DNS names) were provided for the server certificate")]
    NoSans,
    #[error("invalid DNS SAN {value:?}: {reason}")]
    InvalidDnsSan { value: String, reason: String },
    #[error("failed to parse PEM material from {path}: {reason}")]
    InvalidPem { path: PathBuf, reason: String },
    #[error("certificate error: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("rustls configuration error: {0}")]
    Rustls(#[from] rustls::Error),
}

/// Requested Subject Alternative Names and metadata for the leaf server certificate.
#[derive(Debug, Clone, Default, bon::Builder)]
pub struct TlsIdentitySpec {
    #[builder(default)]
    pub ip_sans: Vec<IpAddr>,
    #[builder(default)]
    pub dns_sans: Vec<String>,
}

/// Loaded TLS identity ready to build a `rustls::ServerConfig` and encode pairing URIs.
#[derive(Clone)]
pub struct ClientTlsIdentity {
    /// Pairing trust anchor DER. `None` for override files requires system trust.
    pub ca_cert_der: Option<Vec<u8>>,
    /// Engine-managed root CA PEM (`None` when using operator override cert/key files).
    pub ca_cert_pem: Option<String>,
    /// Server certificate chain PEM.
    pub server_cert_pem: String,
    /// Server private key PEM (never printed in `Debug`).
    pub server_key_pem: String,
    /// True when the leaf certificate was freshly generated or rotated during this call.
    pub leaf_rotated: bool,
}

impl std::fmt::Debug for ClientTlsIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientTlsIdentity")
            .field("has_ca_cert", &self.ca_cert_der.is_some())
            .field("leaf_rotated", &self.leaf_rotated)
            .finish()
    }
}

impl ClientTlsIdentity {
    /// Build a `rustls::ServerConfig` enforcing TLS 1.3 and ALPN `["h2"]`.
    pub fn server_config(&self) -> Result<ServerConfig, TlsError> {
        build_server_config(&self.server_cert_pem, &self.server_key_pem)
    }

    /// The leaf's first non-wildcard DNS SAN: the hostname a client relying on
    /// system trust (operator override certificates) must dial.
    pub fn leaf_dns_name(&self) -> Option<String> {
        let certs = parse_cert_chain(&self.server_cert_pem).ok()?;
        let (_, leaf) = x509_parser::parse_x509_certificate(certs.first()?.as_ref()).ok()?;
        let san = leaf.subject_alternative_name().ok()??;
        san.value.general_names.iter().find_map(|name| match name {
            GeneralName::DNSName(dns) if !dns.contains('*') => Some((*dns).to_owned()),
            _ => None,
        })
    }
}

/// Load or initialize the engine-owned ECDSA P-256 CA and server leaf cert in `dir`.
pub fn load_or_create_tls_identity(
    dir: &Path,
    spec: &TlsIdentitySpec,
    now: SystemTime,
) -> Result<ClientTlsIdentity, TlsError> {
    if spec.ip_sans.is_empty() && spec.dns_sans.is_empty() {
        return Err(TlsError::NoSans);
    }
    ensure_private_dir(dir)?;

    let ca_key_path = dir.join(CA_KEY_FILE);
    let ca_cert_path = dir.join(CA_CERT_FILE);
    let server_key_path = dir.join(SERVER_KEY_FILE);
    let server_cert_path = dir.join(SERVER_CERT_FILE);

    let ca_key = match read_private_file(&ca_key_path)? {
        Some(pem) => KeyPair::from_pem(&pem)?,
        None => {
            if ca_cert_path.exists() {
                return Err(TlsError::CaKeyMissing { path: ca_cert_path });
            }
            let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
            write_private_file(&ca_key_path, key.serialize_pem().as_bytes())?;
            key
        }
    };

    let ca_cert_pem = match read_optional_string(&ca_cert_path)? {
        Some(pem) => pem,
        None => {
            let pem = self_sign_ca(&ca_key, now)?;
            write_private_file(&ca_cert_path, pem.as_bytes())?;
            pem
        }
    };

    let ca_cert_der = parse_single_cert_der(&ca_cert_path, &ca_cert_pem)?;
    let (_, ca) = x509_parser::parse_x509_certificate(&ca_cert_der).map_err(|error| TlsError::InvalidPem {
        path: ca_cert_path.clone(),
        reason: error.to_string(),
    })?;
    if ca.public_key().raw != ca_key.subject_public_key_info() {
        return Err(TlsError::CaKeyMismatch { path: ca_cert_path });
    }
    let issuer = Issuer::from_ca_cert_pem(&ca_cert_pem, ca_key)?;

    let existing_server_cert = read_optional_string(&server_cert_path)?;
    let existing_server_key = read_private_file(&server_key_path)?;

    let reuse = match (&existing_server_cert, &existing_server_key) {
        (Some(cert_pem), Some(key_pem)) => leaf_is_reusable(cert_pem, key_pem, &ca_cert_der, spec, now),
        _ => false,
    };

    let (server_cert_pem, server_key_pem, leaf_rotated) = if reuse {
        (
            existing_server_cert.expect("checked Some"),
            existing_server_key.expect("checked Some"),
            false,
        )
    } else {
        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let leaf_pem = sign_server_leaf(&leaf_key, &issuer, spec, now)?;
        let leaf_key_pem = leaf_key.serialize_pem();
        write_private_file(&server_key_path, leaf_key_pem.as_bytes())?;
        write_private_file(&server_cert_path, leaf_pem.as_bytes())?;
        (leaf_pem, leaf_key_pem, true)
    };

    Ok(ClientTlsIdentity {
        ca_cert_der: Some(ca_cert_der),
        ca_cert_pem: Some(ca_cert_pem),
        server_cert_pem,
        server_key_pem,
        leaf_rotated,
    })
}

/// Load operator-supplied PEM certificate and key files (e.g. `tailscale cert`).
/// Pairing URIs omit the CA in this mode; clients must validate using system trust,
/// including the endpoint hostname. Private-CA overrides require a system-installed root.
pub fn load_override_tls_identity(cert_path: &Path, key_path: &Path) -> Result<ClientTlsIdentity, TlsError> {
    let server_cert_pem = fs::read_to_string(cert_path).map_err(io_error(cert_path))?;
    let server_key_pem = read_private_file(key_path)?
        .ok_or_else(|| io_error(key_path)(io::Error::new(io::ErrorKind::NotFound, "TLS private key is missing")))?;
    // Validate that the pair actually builds a rustls ServerConfig immediately.
    let _ = build_server_config(&server_cert_pem, &server_key_pem)?;
    Ok(ClientTlsIdentity {
        ca_cert_der: None,
        ca_cert_pem: None,
        server_cert_pem,
        server_key_pem,
        leaf_rotated: false,
    })
}

/// Build a `rustls::ServerConfig` with the `ring` crypto provider and ALPN `["h2"]`.
pub fn build_server_config(cert_pem: &str, key_pem: &str) -> Result<ServerConfig, TlsError> {
    let certs = parse_cert_chain(cert_pem)?;
    let key = parse_private_key(key_pem)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(config)
}

pub use boss_tls_material::pem_encode;
use boss_tls_material::{ca_params, random_serial, to_offset};

fn self_sign_ca(key: &KeyPair, now: SystemTime) -> Result<String, TlsError> {
    let params = ca_params(
        CA_COMMON_NAME,
        now.checked_sub(CLOCK_SKEW_ALLOWANCE).unwrap_or(UNIX_EPOCH),
        now + CA_LIFETIME,
    );
    Ok(params.self_signed(key)?.pem())
}

fn sign_server_leaf(
    key: &KeyPair,
    issuer: &Issuer<'static, KeyPair>,
    spec: &TlsIdentitySpec,
    now: SystemTime,
) -> Result<String, TlsError> {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    let cn = spec
        .dns_sans
        .first()
        .cloned()
        .or_else(|| spec.ip_sans.first().map(|ip| ip.to_string()))
        .unwrap_or_else(|| SERVER_COMMON_NAME.to_owned());
    params.distinguished_name.push(DnType::CommonName, cn);
    let mut sans = Vec::with_capacity(spec.ip_sans.len() + spec.dns_sans.len());
    for ip in &spec.ip_sans {
        sans.push(SanType::IpAddress(*ip));
    }
    for dns in &spec.dns_sans {
        let ia5 = Ia5String::try_from(dns.as_str()).map_err(|err| TlsError::InvalidDnsSan {
            value: dns.clone(),
            reason: err.to_string(),
        })?;
        sans.push(SanType::DnsName(ia5));
    }
    params.subject_alt_names = sans;
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    params.not_before = to_offset(now.checked_sub(CLOCK_SKEW_ALLOWANCE).unwrap_or(UNIX_EPOCH));
    params.not_after = to_offset(now + LEAF_LIFETIME);
    params.serial_number = Some(random_serial());
    Ok(params.signed_by(key, issuer)?.pem())
}

fn leaf_is_reusable(
    cert_pem: &str,
    key_pem: &str,
    ca_cert_der: &[u8],
    spec: &TlsIdentitySpec,
    now: SystemTime,
) -> bool {
    if build_server_config(cert_pem, key_pem).is_err() {
        return false;
    }
    let Ok(certs) = parse_cert_chain(cert_pem) else {
        return false;
    };
    let Some(first) = certs.first() else {
        return false;
    };
    let (Ok((_, leaf)), Ok((_, ca))) = (
        x509_parser::parse_x509_certificate(first.as_ref()),
        x509_parser::parse_x509_certificate(ca_cert_der),
    ) else {
        return false;
    };
    if leaf.issuer().as_raw() != ca.subject().as_raw() || leaf.verify_signature(Some(ca.public_key())).is_err() {
        return false;
    }
    let renew_after = unix_secs(now + LEAF_RENEWAL_WINDOW);
    if leaf.validity().not_after.timestamp() <= renew_after {
        return false;
    }
    let mut cert_ips = BTreeSet::new();
    let mut cert_dns = BTreeSet::new();
    if let Ok(Some(san)) = leaf.subject_alternative_name() {
        for name in &san.value.general_names {
            match name {
                GeneralName::IPAddress(bytes) => {
                    if let Ok(arr) = <[u8; 4]>::try_from(*bytes) {
                        cert_ips.insert(IpAddr::from(arr));
                    } else if let Ok(arr) = <[u8; 16]>::try_from(*bytes) {
                        cert_ips.insert(IpAddr::from(arr));
                    }
                }
                GeneralName::DNSName(dns) => {
                    cert_dns.insert((*dns).to_ascii_lowercase());
                }
                _ => {}
            }
        }
    }
    spec.ip_sans.iter().all(|ip| cert_ips.contains(ip))
        && spec
            .dns_sans
            .iter()
            .all(|dns| cert_dns.contains(&dns.to_ascii_lowercase()))
}

fn parse_single_cert_der(path: &Path, pem: &str) -> Result<Vec<u8>, TlsError> {
    let certs = parse_cert_chain(pem).map_err(|_| TlsError::InvalidPem {
        path: path.to_owned(),
        reason: "expected a certificate PEM block".to_owned(),
    })?;
    certs
        .into_iter()
        .next()
        .map(|der| der.to_vec())
        .ok_or_else(|| TlsError::InvalidPem {
            path: path.to_owned(),
            reason: "no certificate found".to_owned(),
        })
}

fn parse_cert_chain(pem: &str) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let mut cursor = io::Cursor::new(pem.as_bytes());
    let certs = rustls_pemfile::certs(&mut cursor)
        .collect::<io::Result<Vec<_>>>()
        .map_err(|err| TlsError::InvalidPem {
            path: PathBuf::from("<memory>"),
            reason: err.to_string(),
        })?;
    if certs.is_empty() {
        return Err(TlsError::InvalidPem {
            path: PathBuf::from("<memory>"),
            reason: "no CERTIFICATE PEM block found".to_owned(),
        });
    }
    Ok(certs)
}

fn parse_private_key(pem: &str) -> Result<PrivateKeyDer<'static>, TlsError> {
    let mut cursor = io::Cursor::new(pem.as_bytes());
    rustls_pemfile::private_key(&mut cursor)
        .map_err(|err| TlsError::InvalidPem {
            path: PathBuf::from("<memory>"),
            reason: err.to_string(),
        })?
        .ok_or_else(|| TlsError::InvalidPem {
            path: PathBuf::from("<memory>"),
            reason: "no private key PEM block found".to_owned(),
        })
}

fn unix_secs(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn read_optional_string(path: &Path) -> Result<Option<String>, TlsError> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_error(path)(err)),
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), TlsError> {
    boss_tls_material::ensure_private_dir(path, boss_tls_material::FileTypePolicy::RejectSymlinks).map_err(Into::into)
}

fn read_private_file(path: &Path) -> Result<Option<String>, TlsError> {
    boss_tls_material::read_private_file(path, boss_tls_material::FileTypePolicy::RejectSymlinks).map_err(Into::into)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), TlsError> {
    boss_tls_material::write_private_file(path, bytes).map_err(Into::into)
}

impl From<boss_tls_material::MaterialError> for TlsError {
    fn from(error: boss_tls_material::MaterialError) -> Self {
        match error {
            boss_tls_material::MaterialError::Io { path, source } => Self::Io { path, source },
            boss_tls_material::MaterialError::InsecurePermissions { path } => Self::InsecurePermissions { path },
            boss_tls_material::MaterialError::InvalidFileType { path } => Self::InvalidFileType { path },
        }
    }
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> TlsError + '_ {
    move |source| TlsError::Io {
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::RootCertStore;
    use rustls::pki_types::ServerName;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    fn spec(ip: &str, dns: &str) -> TlsIdentitySpec {
        TlsIdentitySpec::builder()
            .ip_sans(vec![ip.parse().unwrap()])
            .dns_sans(vec![dns.to_owned()])
            .build()
    }

    #[test]
    fn bootstrap_creates_private_ca_and_reuses_then_rotates_leaf() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("client-api-tls");
        let now = SystemTime::now();
        let initial_spec = spec("100.64.0.1", "mac.tailnet.ts.net");

        let first = load_or_create_tls_identity(&dir, &initial_spec, now).unwrap();
        assert!(first.leaf_rotated);
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(dir.join(CA_KEY_FILE)).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dir.join(SERVER_KEY_FILE)).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let second = load_or_create_tls_identity(&dir, &initial_spec, now + Duration::from_secs(60)).unwrap();
        assert!(!second.leaf_rotated);
        assert_eq!(first.ca_cert_der, second.ca_cert_der);
        assert_eq!(first.server_cert_pem, second.server_cert_pem);

        // Within 30 days of expiry, leaf rotates while CA stays pinned.
        let near_expiry = now + LEAF_LIFETIME - Duration::from_secs(10 * 24 * 60 * 60);
        let rotated = load_or_create_tls_identity(&dir, &initial_spec, near_expiry).unwrap();
        assert!(rotated.leaf_rotated);
        assert_eq!(first.ca_cert_der, rotated.ca_cert_der);
        assert_ne!(first.server_cert_pem, rotated.server_cert_pem);

        // Adding a new SAN rotates the leaf while keeping the CA stable.
        let expanded_spec = spec("100.64.0.2", "mac.tailnet.ts.net");
        let san_rotated = load_or_create_tls_identity(&dir, &expanded_spec, near_expiry).unwrap();
        assert!(san_rotated.leaf_rotated);
        assert_eq!(first.ca_cert_der, san_rotated.ca_cert_der);
    }

    #[test]
    fn fails_closed_on_insecure_permissions_and_missing_ca_key() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("client-api-tls");
        let now = SystemTime::now();
        let s = spec("100.64.0.1", "mac.tailnet.ts.net");
        load_or_create_tls_identity(&dir, &s, now).unwrap();

        fs::set_permissions(dir.join(CA_KEY_FILE), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            load_or_create_tls_identity(&dir, &s, now),
            Err(TlsError::InsecurePermissions { .. })
        ));

        fs::remove_file(dir.join(CA_KEY_FILE)).unwrap();
        assert!(matches!(
            load_or_create_tls_identity(&dir, &s, now),
            Err(TlsError::CaKeyMissing { .. })
        ));
    }

    #[test]
    fn mismatched_ca_key_fails_without_replacing_leaf_or_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tls");
        let requested = spec("127.0.0.1", "localhost");
        let now = SystemTime::now();
        let original = load_or_create_tls_identity(&dir, &requested, now).unwrap();
        let foreign_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        write_private_file(&dir.join(CA_KEY_FILE), foreign_key.serialize_pem().as_bytes()).unwrap();
        assert!(matches!(
            load_or_create_tls_identity(&dir, &requested, now),
            Err(TlsError::CaKeyMismatch { .. })
        ));
        assert_eq!(
            fs::read_to_string(dir.join(SERVER_CERT_FILE)).unwrap(),
            original.server_cert_pem
        );
        assert_eq!(
            fs::read_to_string(dir.join(CA_CERT_FILE)).unwrap(),
            original.ca_cert_pem.unwrap()
        );
    }

    #[tokio::test]
    async fn tls13_handshake_succeeds_with_pinned_ca_and_h2_alpn() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("client-api-tls");
        let identity = load_or_create_tls_identity(&dir, &spec("127.0.0.1", "localhost"), SystemTime::now()).unwrap();
        assert_pinned_handshake(identity).await;
    }

    #[tokio::test]
    async fn replacing_ca_rotates_surviving_leaf_and_handshakes_with_new_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tls");
        let requested = spec("127.0.0.1", "localhost");
        let now = SystemTime::now();
        let old = load_or_create_tls_identity(&dir, &requested, now).unwrap();
        fs::remove_file(dir.join(CA_CERT_FILE)).unwrap();
        fs::remove_file(dir.join(CA_KEY_FILE)).unwrap();
        let recovered = load_or_create_tls_identity(&dir, &requested, now).unwrap();
        assert!(recovered.leaf_rotated);
        assert_ne!(old.ca_cert_der, recovered.ca_cert_der);
        assert_ne!(old.server_cert_pem, recovered.server_cert_pem);
        assert_pinned_handshake(recovered).await;
    }

    async fn assert_pinned_handshake(identity: ClientTlsIdentity) {
        let server_cfg = Arc::new(identity.server_config().unwrap());
        let acceptor = TlsAcceptor::from(server_cfg);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(stream).await.unwrap();
            assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            tls.write_all(b"pong").await.unwrap();
        });

        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(identity.ca_cert_der.clone().unwrap()))
            .unwrap();
        let mut client_cfg =
            rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        client_cfg.alpn_protocols = vec![b"h2".to_vec()];
        let connector = TlsConnector::from(Arc::new(client_cfg));

        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
        tls.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        tls.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"pong");

        server_task.await.unwrap();
    }

    #[test]
    fn override_loader_accepts_matching_pair_and_refuses_mismatch_or_public_key_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tls");
        let requested = spec("127.0.0.1", "localhost");
        let managed = load_or_create_tls_identity(&dir, &requested, SystemTime::now()).unwrap();
        let cert = dir.join(SERVER_CERT_FILE);
        let key = dir.join(SERVER_KEY_FILE);
        let loaded = load_override_tls_identity(&cert, &key).unwrap();
        assert_eq!(loaded.server_cert_pem, managed.server_cert_pem);
        assert!(loaded.ca_cert_der.is_none());
        let uri = crate::PairingUri {
            endpoint: "localhost:9443".into(),
            ca_der: loaded.ca_cert_der.clone(),
            invite_secret: crate::InviteSecret::generate(),
            engine_name: "override".into(),
        };
        let encoded = uri.encode().unwrap();
        assert!(!encoded.contains("&ca="));
        assert_eq!(crate::PairingUri::decode(&encoded).unwrap(), uri);
        assert!(!loaded.leaf_rotated);
        loaded.server_config().unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            load_override_tls_identity(&cert, &key),
            Err(TlsError::InsecurePermissions { .. })
        ));
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let other_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        write_private_file(&key, other_key.serialize_pem().as_bytes()).unwrap();
        assert!(load_override_tls_identity(&cert, &key).is_err());
    }

    #[test]
    fn debug_redacts_private_key() {
        let tmp = tempfile::tempdir().unwrap();
        let identity = load_or_create_tls_identity(
            &tmp.path().join("tls"),
            &spec("127.0.0.1", "localhost"),
            SystemTime::now(),
        )
        .unwrap();
        let debug = format!("{identity:?}");
        assert!(!debug.contains("PRIVATE KEY"));
    }
}
