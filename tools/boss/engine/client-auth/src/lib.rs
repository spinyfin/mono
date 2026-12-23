//! Client API authentication, pinned-CA TLS identity, pairing URIs, and
//! live bearer-token revocation for networked Boss clients over Tailscale.
//!
//! Completely independent of the hub/spoke worker-host subsystem.

pub mod pairing;
pub mod store;
pub mod tls;

use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub use pairing::{
    BEARER_TOKEN_BYTES, BEARER_TOKEN_PREFIX, DEFAULT_INVITE_TTL_SECS, DEFAULT_MAX_INVITE_FAILED_ATTEMPTS,
    DeviceBearerToken, INVITE_SECRET_BYTES, InviteSecret, PAIRING_URI_SCHEME, PAIRING_URI_VERSION, PairingError,
    PairingUri,
};
pub use store::{
    ClientAuthStore, CreatedInvite, RedeemInviteInput, RedeemInviteResult, RedeemRejection, VerifiedDevice,
};
pub use tls::{
    CA_CERT_FILE, CA_KEY_FILE, CA_LIFETIME, ClientTlsIdentity, LEAF_LIFETIME, LEAF_RENEWAL_WINDOW, SERVER_CERT_FILE,
    SERVER_KEY_FILE, TlsError, TlsIdentitySpec, build_server_config, load_or_create_tls_identity,
    load_override_tls_identity, pem_encode,
};

/// Optional process environment override for `client_api.listen` in `settings.toml`.
pub const LISTEN_ENV: &str = "BOSS_CLIENT_LISTEN";
/// Optional PEM server certificate override (for example `tailscale cert`).
pub const TLS_CERT_ENV: &str = "BOSS_CLIENT_TLS_CERT";
/// Optional PEM server private key override paired with [`TLS_CERT_ENV`].
pub const TLS_KEY_ENV: &str = "BOSS_CLIENT_TLS_KEY";
/// Directory under `<state_root>` storing the engine-owned client-API CA and leaf cert.
pub const TLS_DIR_NAME: &str = "client-api-tls";

/// True when `ip` lies in Tailscale's IPv4 CGNAT prefix (`100.64.0.0/10`).
pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000
}

/// True when `ip` lies in Tailscale's IPv6 ULA prefix (`fd7a:115c:a1e0::/48`).
pub fn is_tailscale_ipv6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0
}

/// True when `ip` falls inside either Tailscale prefix.
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_tailscale_ipv4(v4),
        IpAddr::V6(v6) => is_tailscale_ipv6(v6),
    }
}

/// Parsed listen target for the client API network listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenSpec {
    /// Auto-resolve the host's active Tailscale IPv4 address on the given port.
    TailscalePort(u16),
    /// Explicit socket address (verified to be Tailscale, or loopback in isolated fixtures).
    Addr(SocketAddr),
}

impl ListenSpec {
    /// Parse a `client_api.listen` / `BOSS_CLIENT_LISTEN` value.
    pub fn parse(raw: &str, allow_loopback: bool) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("client API listen spec must not be empty");
        }
        if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("client API listen spec must not contain whitespace or control characters: {raw:?}");
        }
        if let Some(port_str) = trimmed.strip_prefix("tailscale:") {
            if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                bail!("invalid port in `tailscale:<port>`: {raw:?}");
            }
            let port: u16 = port_str
                .parse()
                .with_context(|| format!("port out of range 1..=65535 in {raw:?}"))?;
            if port == 0 {
                bail!("client API listen port must be in 1..=65535: {raw:?}");
            }
            return Ok(Self::TailscalePort(port));
        }
        let addr: SocketAddr = trimmed.parse().with_context(|| {
            format!("invalid client API listen address {raw:?}; expected `tailscale:<port>` or `<tailscale-ip>:<port>`")
        })?;
        if addr.port() == 0 && !(allow_loopback && addr.ip().is_loopback()) {
            bail!("client API listen port must be in 1..=65535: {raw:?}");
        }
        if !is_tailscale_ip(addr.ip()) && !(allow_loopback && addr.ip().is_loopback()) {
            bail!(
                "client API listen IP {} is outside Tailscale ranges (100.64.0.0/10, fd7a:115c:a1e0::/48)",
                addr.ip()
            );
        }
        Ok(Self::Addr(addr))
    }
}

/// Configuration for the client API network listener and TLS identity.
#[derive(Debug, Clone, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct ClientApiConfig {
    /// Effective listen string (`BOSS_CLIENT_LISTEN` overrides `settings.toml` `client_api.listen`).
    pub listen: Option<String>,
    /// Optional custom TLS certificate PEM path (`BOSS_CLIENT_TLS_CERT`).
    pub tls_cert: Option<PathBuf>,
    /// Optional custom TLS private key PEM path (`BOSS_CLIENT_TLS_KEY`).
    pub tls_key: Option<PathBuf>,
    /// Engine-owned TLS directory (defaults to `<state_root>/client-api-tls`).
    pub tls_dir: Option<PathBuf>,
}

/// Fully validated plan for bringing up the client API TLS listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientListenerPlan {
    pub listen: ListenSpec,
    pub tls: ClientTlsSource,
}

/// Source of TLS server certificate and key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientTlsSource {
    /// Generate/load the engine-owned ECDSA P-256 CA and leaf cert in `dir`.
    ManagedDir(PathBuf),
    /// Load operator-supplied PEM cert and key files.
    OverrideFiles { cert: PathBuf, key: PathBuf },
}

impl ClientApiConfig {
    /// Default directory path for the engine-owned client API TLS material.
    pub fn default_tls_dir(state_root: &Path) -> PathBuf {
        state_root.join(TLS_DIR_NAME)
    }

    /// Load configuration from `settings.toml`'s `client_api.listen` value plus
    /// process environment overrides (`BOSS_CLIENT_LISTEN`,
    /// `BOSS_CLIENT_TLS_CERT`, `BOSS_CLIENT_TLS_KEY`).
    pub fn load_from(
        settings_listen: Option<&str>,
        state_root: &Path,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self> {
        let nonempty = |name: &str| -> Option<String> {
            lookup(name)
                .map(|val| val.to_string_lossy().into_owned())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let path = |name: &str| {
            lookup(name)
                .filter(|val| !val.to_string_lossy().trim().is_empty())
                .map(PathBuf::from)
        };
        let listen = nonempty(LISTEN_ENV).or_else(|| {
            settings_listen
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let config = Self {
            listen,
            tls_cert: path(TLS_CERT_ENV),
            tls_key: path(TLS_KEY_ENV),
            tls_dir: Some(Self::default_tls_dir(state_root)),
        };
        // Reject partial cert/key overrides eagerly.
        if config.tls_cert.is_some() != config.tls_key.is_some() {
            bail!("{TLS_CERT_ENV} and {TLS_KEY_ENV} must both be set when overriding client API TLS identity");
        }
        Ok(config)
    }

    /// Confine test fixtures to loopback-only listen addresses and a derived
    /// TLS directory. Inherited production certificate overrides or non-loopback
    /// listen addresses are stripped so tests never bind Tailscale or read
    /// production keys.
    pub fn isolate_for_fixture(self, is_test_fixture: bool, derived_tls_dir: Option<PathBuf>) -> Self {
        if !is_test_fixture {
            return self;
        }
        let ClientApiConfig {
            listen,
            tls_cert,
            tls_key,
            tls_dir: _,
        } = self;
        let listen = listen.filter(|raw| fixture_safe_listen(raw));
        let tls_cert = tls_cert.filter(|path| {
            derived_tls_dir
                .as_ref()
                .is_some_and(|root| fixture_owned_path(path, root))
        });
        let tls_key = tls_key.filter(|path| {
            derived_tls_dir
                .as_ref()
                .is_some_and(|root| fixture_owned_path(path, root))
        });
        let (tls_cert, tls_key) = if tls_cert.is_some() && tls_key.is_some() {
            (tls_cert, tls_key)
        } else {
            (None, None)
        };
        if let (Some(listen), Some(tls_dir)) = (listen, derived_tls_dir) {
            Self {
                listen: Some(listen),
                tls_cert,
                tls_key,
                tls_dir: Some(tls_dir),
            }
        } else {
            Self {
                listen: None,
                tls_cert: None,
                tls_key: None,
                tls_dir: None,
            }
        }
    }

    /// Validate and resolve the listener plan. Returns `Ok(None)` when disabled.
    pub fn listener_plan(&self, is_test_fixture: bool) -> Result<Option<ClientListenerPlan>> {
        let Some(raw_listen) = self.listen.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let listen = ListenSpec::parse(raw_listen, is_test_fixture)?;
        let tls = match (&self.tls_cert, &self.tls_key) {
            (Some(cert), Some(key)) => ClientTlsSource::OverrideFiles {
                cert: cert.clone(),
                key: key.clone(),
            },
            (None, None) => {
                let dir = self
                    .tls_dir
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("client API TLS directory is required when listen is set"))?;
                ClientTlsSource::ManagedDir(dir)
            }
            _ => bail!("{TLS_CERT_ENV} and {TLS_KEY_ENV} must both be set when overriding client API TLS identity"),
        };
        Ok(Some(ClientListenerPlan { listen, tls }))
    }
}

fn fixture_safe_listen(raw: &str) -> bool {
    raw.trim()
        .parse::<SocketAddr>()
        .is_ok_and(|addr| addr.ip().is_loopback())
}

fn fixture_owned_path(path: &Path, root: &Path) -> bool {
    match (path.canonicalize(), root.canonicalize()) {
        (Ok(path), Ok(root)) => path.starts_with(&root) && path != root,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(*v))
    }

    #[test]
    fn tailscale_ip_classification_matches_documented_prefixes() {
        assert!(is_tailscale_ip("100.64.0.1".parse().unwrap()));
        assert!(is_tailscale_ip("100.127.255.254".parse().unwrap()));
        assert!(!is_tailscale_ip("100.63.255.255".parse().unwrap()));
        assert!(!is_tailscale_ip("100.128.0.0".parse().unwrap()));
        assert!(!is_tailscale_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_tailscale_ip("0.0.0.0".parse().unwrap()));
        assert!(is_tailscale_ip("fd7a:115c:a1e0::1".parse().unwrap()));
        assert!(!is_tailscale_ip("fd7a:115c:a1e1::1".parse().unwrap()));
        assert!(!is_tailscale_ip("::1".parse().unwrap()));
    }

    #[test]
    fn env_overrides_settings_and_rejects_partial_tls_override() {
        let state = Path::new("/tmp/boss-state");
        let from_settings = ClientApiConfig::load_from(Some("tailscale:9443"), state, env(&[])).unwrap();
        assert_eq!(from_settings.listen.as_deref(), Some("tailscale:9443"));
        assert_eq!(from_settings.tls_dir, Some(state.join(TLS_DIR_NAME)));

        let overridden =
            ClientApiConfig::load_from(Some("tailscale:9443"), state, env(&[(LISTEN_ENV, "100.64.1.2:8443")])).unwrap();
        assert_eq!(overridden.listen.as_deref(), Some("100.64.1.2:8443"));

        assert!(ClientApiConfig::load_from(Some("tailscale:9443"), state, env(&[(TLS_CERT_ENV, "/a.pem")])).is_err());
    }

    #[test]
    fn isolate_for_fixture_confines_to_loopback_and_derived_dir() {
        let root = tempfile::tempdir().unwrap();
        let derived = root.path().join("tls");
        std::fs::create_dir(&derived).unwrap();
        let inside_cert = derived.join("server.pem");
        let inside_key = derived.join("server-key.pem");
        let outside = root.path().join("outside.pem");
        std::fs::write(&inside_cert, "cert").unwrap();
        std::fs::write(&inside_key, "key").unwrap();
        std::fs::write(&outside, "outside").unwrap();
        let escaping_link = derived.join("link.pem");
        std::os::unix::fs::symlink(&outside, &escaping_link).unwrap();

        // Non-loopback listen is dropped in fixture mode.
        let tailscale_cfg = ClientApiConfig::builder()
            .listen("100.64.0.1:9443")
            .tls_dir(root.path().to_path_buf())
            .build()
            .isolate_for_fixture(true, Some(derived.clone()));
        assert!(tailscale_cfg.listener_plan(true).unwrap().is_none());

        // Loopback listen with escaping symlink cert falls back to managed derived dir.
        let escaping_cfg = ClientApiConfig::builder()
            .listen("127.0.0.1:0")
            .tls_cert(escaping_link)
            .tls_key(inside_key.clone())
            .build()
            .isolate_for_fixture(true, Some(derived.clone()));
        let plan = escaping_cfg.listener_plan(true).unwrap().unwrap();
        assert_eq!(plan.listen, ListenSpec::Addr("127.0.0.1:0".parse().unwrap()));
        assert_eq!(plan.tls, ClientTlsSource::ManagedDir(derived.clone()));

        // Loopback listen with files strictly inside derived dir is kept.
        let inside_cfg = ClientApiConfig::builder()
            .listen("127.0.0.1:0")
            .tls_cert(inside_cert.clone())
            .tls_key(inside_key.clone())
            .build()
            .isolate_for_fixture(true, Some(derived));
        let plan = inside_cfg.listener_plan(true).unwrap().unwrap();
        assert_eq!(
            plan.tls,
            ClientTlsSource::OverrideFiles {
                cert: inside_cert,
                key: inside_key,
            }
        );
    }

    #[test]
    fn listen_spec_allows_loopback_zero_port_only_for_fixtures() {
        assert!(ListenSpec::parse("127.0.0.1:0", false).is_err());
        assert!(ListenSpec::parse("127.0.0.1:9443", false).is_err());
        assert_eq!(
            ListenSpec::parse("127.0.0.1:0", true).unwrap(),
            ListenSpec::Addr("127.0.0.1:0".parse().unwrap())
        );
        assert_eq!(
            ListenSpec::parse("tailscale:9443", false).unwrap(),
            ListenSpec::TailscalePort(9443)
        );
    }
}
