//! Pairing secrets, device bearer tokens, and `boss-pair://v1` URI encoding.

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore as _;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

pub const PAIRING_URI_SCHEME: &str = "boss-pair";
pub const PAIRING_URI_VERSION: &str = "v1";

/// Bytes of OS entropy in a single-use pairing invite secret (256 bits).
pub const INVITE_SECRET_BYTES: usize = 32;
/// Bytes of OS entropy in a device bearer token (256 bits).
pub const BEARER_TOKEN_BYTES: usize = 32;
/// Required prefix on encoded device bearer tokens.
pub const BEARER_TOKEN_PREFIX: &str = "boss_dev_";

/// Default lifetime for a single-use pairing invite (10 minutes).
pub const DEFAULT_INVITE_TTL_SECS: i64 = 600;
/// Default consecutive failed redemption attempts before locking out open invites.
pub const DEFAULT_MAX_INVITE_FAILED_ATTEMPTS: i64 = 5;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PairingError {
    #[error("invalid pairing URI: {0}")]
    InvalidUri(String),
    #[error("unsupported pairing URI scheme {0:?}; expected \"boss-pair\"")]
    InvalidScheme(String),
    #[error("unsupported pairing URI version {0:?}; expected \"v1\"")]
    InvalidVersion(String),
    #[error("pairing URI missing required parameter {0:?}")]
    MissingParam(&'static str),
    #[error("pairing URI parameter {0:?} is invalid: {1}")]
    InvalidParam(&'static str, String),
    #[error("duplicate pairing URI parameter {0:?}")]
    DuplicateParam(&'static str),
}

/// 256-bit single-use pairing invite secret. Only [`Self::sha256_digest`] is
/// persisted; `Debug` never prints secret material.
#[derive(Clone, PartialEq, Eq)]
pub struct InviteSecret([u8; INVITE_SECRET_BYTES]);

impl InviteSecret {
    pub fn generate() -> Self {
        let mut bytes = [0u8; INVITE_SECRET_BYTES];
        OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        <[u8; INVITE_SECRET_BYTES]>::try_from(bytes).ok().map(Self)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    pub fn decode(raw: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(raw.trim()).ok()?;
        Self::from_bytes(&bytes)
    }

    /// SHA-256 digest of the raw 32-byte invite secret.
    pub fn sha256_digest(&self) -> [u8; 32] {
        Sha256::digest(self.0).into()
    }
}

impl std::fmt::Debug for InviteSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InviteSecret(..)")
    }
}

/// 256-bit paired-device bearer token encoded as `boss_dev_<base64url-no-pad>`.
/// Only [`Self::sha256_digest`] is persisted; `Debug` never prints secret material.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceBearerToken(String);

impl DeviceBearerToken {
    pub fn generate() -> Self {
        let mut bytes = [0u8; BEARER_TOKEN_BYTES];
        OsRng.fill_bytes(&mut bytes);
        Self(format!("{BEARER_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let rest = trimmed.strip_prefix(BEARER_TOKEN_PREFIX)?;
        let decoded = URL_SAFE_NO_PAD.decode(rest).ok()?;
        if decoded.len() != BEARER_TOKEN_BYTES {
            return None;
        }
        Some(Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// SHA-256 digest of the canonical `boss_dev_<base64url>` token string.
    pub fn sha256_digest(&self) -> [u8; 32] {
        Sha256::digest(self.0.as_bytes()).into()
    }
}

impl std::fmt::Debug for DeviceBearerToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceBearerToken(..)")
    }
}

/// An omitted `ca` parameter requires system trust (operator override certificates).
/// Decoded `boss-pair://v1?endpoint=<host:port>&ca=<base64url-der>&invite=<base64url-secret>&name=<engine-host>`.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingUri {
    pub endpoint: String,
    /// Explicit trust anchor, or system trust when absent. Clients must still
    /// validate the endpoint hostname; absence never disables TLS verification.
    pub ca_der: Option<Vec<u8>>,
    pub invite_secret: InviteSecret,
    pub engine_name: String,
}

impl std::fmt::Debug for PairingUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingUri")
            .field("endpoint", &self.endpoint)
            .field("ca_der_len", &self.ca_der.as_ref().map(Vec::len))
            .field("invite_secret", &self.invite_secret)
            .field("engine_name", &self.engine_name)
            .finish()
    }
}

impl PairingUri {
    pub fn encode(&self) -> Result<String, PairingError> {
        if self.endpoint.trim().is_empty() {
            return Err(PairingError::InvalidParam("endpoint", "must not be empty".into()));
        }
        if self.ca_der.as_ref().is_some_and(Vec::is_empty) {
            return Err(PairingError::InvalidParam("ca", "must not be empty".into()));
        }
        if self.engine_name.trim().is_empty() {
            return Err(PairingError::InvalidParam("name", "must not be empty".into()));
        }
        let mut url = Url::parse(&format!("{PAIRING_URI_SCHEME}://{PAIRING_URI_VERSION}"))
            .map_err(|err| PairingError::InvalidUri(err.to_string()))?;
        url.query_pairs_mut()
            .append_pair("endpoint", self.endpoint.trim())
            .append_pair("invite", &self.invite_secret.encode())
            .append_pair("name", self.engine_name.trim());
        if let Some(ca_der) = &self.ca_der {
            url.query_pairs_mut().append_pair("ca", &URL_SAFE_NO_PAD.encode(ca_der));
        }
        Ok(url.into())
    }

    pub fn decode(raw: &str) -> Result<Self, PairingError> {
        let url = Url::parse(raw.trim()).map_err(|err| PairingError::InvalidUri(err.to_string()))?;
        if url.scheme() != PAIRING_URI_SCHEME {
            return Err(PairingError::InvalidScheme(url.scheme().to_owned()));
        }
        let version = url.host_str().unwrap_or("");
        if version != PAIRING_URI_VERSION {
            return Err(PairingError::InvalidVersion(version.to_owned()));
        }
        let mut params: HashMap<String, String> = HashMap::new();
        for (key, value) in url.query_pairs() {
            let key_owned = key.into_owned();
            if params.insert(key_owned.clone(), value.into_owned()).is_some() {
                let static_key = match key_owned.as_str() {
                    "endpoint" => "endpoint",
                    "ca" => "ca",
                    "invite" => "invite",
                    "name" => "name",
                    _ => "unknown",
                };
                return Err(PairingError::DuplicateParam(static_key));
            }
        }
        let ca_raw = params.remove("ca");
        let mut take = |key: &'static str| -> Result<String, PairingError> {
            let val = params.remove(key).ok_or(PairingError::MissingParam(key))?;
            if val.trim().is_empty() {
                return Err(PairingError::InvalidParam(key, "must not be empty".into()));
            }
            Ok(val)
        };
        let endpoint = take("endpoint")?;
        let invite_raw = take("invite")?;
        let engine_name = take("name")?;

        let ca_der = ca_raw
            .map(|raw| {
                let der = URL_SAFE_NO_PAD
                    .decode(raw.trim())
                    .map_err(|err| PairingError::InvalidParam("ca", err.to_string()))?;
                if der.is_empty() {
                    return Err(PairingError::InvalidParam("ca", "must not be empty".into()));
                }
                Ok(der)
            })
            .transpose()?;
        let invite_secret = InviteSecret::decode(&invite_raw)
            .ok_or_else(|| PairingError::InvalidParam("invite", "expected 32-byte base64url secret".into()))?;

        Ok(Self {
            endpoint,
            ca_der,
            invite_secret,
            engine_name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_and_tokens_round_trip_and_redact_debug() {
        let secret = InviteSecret::generate();
        assert_eq!(InviteSecret::decode(&secret.encode()), Some(secret.clone()));
        assert_eq!(format!("{secret:?}"), "InviteSecret(..)");
        assert!(InviteSecret::decode("too-short").is_none());

        let token = DeviceBearerToken::generate();
        assert!(token.as_str().starts_with(BEARER_TOKEN_PREFIX));
        assert_eq!(DeviceBearerToken::parse(token.as_str()), Some(token.clone()));
        assert_eq!(format!("{token:?}"), "DeviceBearerToken(..)");
        assert!(DeviceBearerToken::parse("boss_wrong_abc").is_none());
        assert_ne!(token.sha256_digest(), DeviceBearerToken::generate().sha256_digest());
    }

    #[test]
    fn system_trust_round_trip_rejects_explicitly_empty_or_invalid_ca() {
        let mut uri = PairingUri {
            endpoint: "mac.tailnet.ts.net:9443".into(),
            ca_der: None,
            invite_secret: InviteSecret::generate(),
            engine_name: "Mac".into(),
        };
        let encoded = uri.encode().unwrap();
        assert_eq!(PairingUri::decode(&encoded).unwrap(), uri);
        for suffix in ["&ca=", "&ca=!!!", "&ca=AA&ca=AA"] {
            assert!(PairingUri::decode(&(encoded.clone() + suffix)).is_err());
        }
        uri.ca_der = Some(Vec::new());
        assert!(uri.encode().is_err());
    }

    #[test]
    fn pairing_uri_round_trips_and_rejects_malformed_inputs() {
        let uri = PairingUri {
            endpoint: "100.64.0.1:9443".into(),
            ca_der: Some(vec![0x30, 0x82, 0x01, 0x0a]),
            invite_secret: InviteSecret::generate(),
            engine_name: "mac-studio".into(),
        };
        let encoded = uri.encode().unwrap();
        assert!(encoded.starts_with("boss-pair://v1?"));
        let decoded = PairingUri::decode(&encoded).unwrap();
        assert_eq!(decoded, uri);
        assert!(!format!("{decoded:?}").contains(&uri.invite_secret.encode()));

        assert!(matches!(
            PairingUri::decode("https://v1?endpoint=a&ca=AA&invite=AA&name=x"),
            Err(PairingError::InvalidScheme(_))
        ));
        assert!(matches!(
            PairingUri::decode("boss-pair://v2?endpoint=a&ca=AA&invite=AA&name=x"),
            Err(PairingError::InvalidVersion(_))
        ));
        assert!(matches!(
            PairingUri::decode("boss-pair://v1?endpoint=100.64.0.1:9443"),
            Err(PairingError::MissingParam("invite"))
        ));
    }
}
