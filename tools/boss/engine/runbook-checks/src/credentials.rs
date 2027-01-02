//! Credential resolution and HTTP client construction for runbook checks.
//!
//! Resolves App Store Connect credentials and Buildkite API tokens from Boss's
//! credential store first, then falls back to local config (`~/.config/bk.yaml`
//! for Buildkite) and environment variables. Returns `None` only when no usable
//! credential is present.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::Deserialize;
use testflight::AppStoreConnectCredentials;

use crate::asc_api::{AscClient, HttpAscClient, TestflightJwtSource};
use crate::buildkite_api::{BuildkiteClient, HttpBuildkiteClient};

pub const BUILDKITE_TOKEN_KEYCHAIN_SERVICE: &str = "boss.buildkite.api-token";
pub const BUILDKITE_TOKEN_KEYCHAIN_ACCOUNT: &str = "default";
pub const BUILDKITE_TOKEN_FILE_FALLBACK_NAME: &str = "buildkite_api_token";

pub const ASC_KEYCHAIN_SERVICE: &str = "boss.app-store-connect.api-key";
pub const ASC_KEYCHAIN_ACCOUNT: &str = "default";
pub const ASC_FILE_FALLBACK_NAME: &str = "app_store_connect_credentials";

#[derive(Debug, Deserialize)]
struct StoredAscCredentials {
    key_id: String,
    issuer_id: String,
    private_key: String,
}

/// Parse JSON-serialized App Store Connect credentials stored in the keychain
/// or credential store file fallback, validating through `testflight`.
pub fn parse_asc_credentials_json(raw: &str) -> Result<AppStoreConnectCredentials> {
    let parsed: StoredAscCredentials =
        serde_json::from_str(raw).context("failed to parse stored App Store Connect credentials JSON")?;
    AppStoreConnectCredentials::from_vars(|name| match name {
        "APP_STORE_CONNECT_KEY_ID" => Some(parsed.key_id.clone()),
        "APP_STORE_CONNECT_ISSUER_ID" => Some(parsed.issuer_id.clone()),
        "APP_STORE_CONNECT_PRIVATE_KEY" => Some(parsed.private_key.clone()),
        _ => None,
    })
}

/// Resolve App Store Connect credentials from the credential store first, then
/// fall back to `APP_STORE_CONNECT_*` environment variables.
pub fn resolve_asc_credentials(
    store_raw: Option<&str>,
    get_env: impl FnMut(&str) -> Option<String>,
) -> Option<AppStoreConnectCredentials> {
    if let Some(raw) = store_raw.map(str::trim).filter(|value| !value.is_empty()) {
        match parse_asc_credentials_json(raw) {
            Ok(creds) => return Some(creds),
            Err(error) => {
                tracing::warn!(%error, "ignoring malformed App Store Connect credentials in credential store");
            }
        }
    }
    AppStoreConnectCredentials::from_vars(get_env).ok()
}

/// Parse a Buildkite API token from `~/.config/bk.yaml`.
///
/// Accepts either a top-level `api_token` / `token` string or the first
/// non-empty `api_token` / `token` under `organizations:`.
pub fn parse_bk_yaml_token(yaml: &str) -> Option<String> {
    let value: serde_yaml::Value = serde_yaml::from_str(yaml).ok()?;
    let mapping = value.as_mapping()?;
    for key in ["api_token", "token"] {
        if let Some(token) = mapping
            .get(serde_yaml::Value::String(key.to_owned()))
            .and_then(serde_yaml::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(token.to_owned());
        }
    }
    let orgs = mapping
        .get(serde_yaml::Value::String("organizations".to_owned()))
        .and_then(serde_yaml::Value::as_mapping)?;
    for org_value in orgs.values() {
        let Some(org_map) = org_value.as_mapping() else {
            continue;
        };
        for key in ["api_token", "token"] {
            if let Some(token) = org_map
                .get(serde_yaml::Value::String(key.to_owned()))
                .and_then(serde_yaml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(token.to_owned());
            }
        }
    }
    None
}

/// Read `~/.config/bk.yaml` if present.
pub fn read_bk_yaml_from_home(home: Option<&Path>) -> Option<String> {
    let path = home?.join(".config").join("bk.yaml");
    std::fs::read_to_string(path).ok()
}

/// Resolve a Buildkite API token from the credential store first, then
/// `~/.config/bk.yaml`, then `BUILDKITE_API_TOKEN` / `BUILDKITE_TOKEN`.
pub fn resolve_buildkite_token(
    store_raw: Option<&str>,
    bk_yaml_raw: Option<&str>,
    mut get_env: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    if let Some(token) = store_raw.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(token.to_owned());
    }
    if let Some(yaml) = bk_yaml_raw
        && let Some(token) = parse_bk_yaml_token(yaml)
    {
        return Some(token);
    }
    for var in ["BUILDKITE_API_TOKEN", "BUILDKITE_TOKEN"] {
        if let Some(token) = get_env(var).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
            return Some(token);
        }
    }
    None
}

/// Construct a production [`AscClient`] when usable credentials are present.
pub fn build_asc_client(
    store_raw: Option<&str>,
    get_env: impl FnMut(&str) -> Option<String>,
) -> Option<Arc<dyn AscClient>> {
    let creds = resolve_asc_credentials(store_raw, get_env)?;
    let jwt_source = Arc::new(TestflightJwtSource::new(creds));
    match HttpAscClient::production(jwt_source) {
        Ok(client) => Some(Arc::new(client)),
        Err(error) => {
            tracing::warn!(%error, "failed to construct App Store Connect HTTP client");
            None
        }
    }
}

/// Construct a production [`BuildkiteClient`] when a usable token is present.
pub fn build_buildkite_client(
    store_raw: Option<&str>,
    bk_yaml_raw: Option<&str>,
    get_env: impl FnMut(&str) -> Option<String>,
) -> Option<Arc<dyn BuildkiteClient>> {
    let token = resolve_buildkite_token(store_raw, bk_yaml_raw, get_env)?;
    match HttpBuildkiteClient::production(token) {
        Ok(client) => Some(Arc::new(client)),
        Err(error) => {
            tracing::warn!(%error, "failed to construct Buildkite HTTP client");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_ASC_JSON: &str = r#"{
        "key_id": "ABC123DEF4",
        "issuer_id": "00000000-1111-2222-3333-444444444444",
        "private_key": "-----BEGIN PRIVATE KEY-----\\nMII\\n-----END PRIVATE KEY-----"
    }"#;

    #[test]
    fn asc_client_is_none_when_no_credentials_exist() {
        assert!(build_asc_client(None, |_| None).is_none());
    }

    #[test]
    fn asc_client_uses_credential_store_first() {
        let client = build_asc_client(Some(VALID_ASC_JSON), |_| None);
        assert!(client.is_some());
    }

    #[test]
    fn asc_client_falls_back_to_env_when_store_is_empty() {
        let client = build_asc_client(None, |name| match name {
            "APP_STORE_CONNECT_KEY_ID" => Some("ENVKEY1234".into()),
            "APP_STORE_CONNECT_ISSUER_ID" => Some("11111111-2222-3333-4444-555555555555".into()),
            "APP_STORE_CONNECT_PRIVATE_KEY" => {
                Some("-----BEGIN PRIVATE KEY-----\\nENV\\n-----END PRIVATE KEY-----".into())
            }
            _ => None,
        });
        assert!(client.is_some());
    }

    #[test]
    fn buildkite_client_is_none_when_no_token_exists() {
        assert!(build_buildkite_client(None, None, |_| None).is_none());
    }

    #[test]
    fn buildkite_token_prefers_store_then_bk_yaml_then_env() {
        let yaml = "organizations:\n  spinyfin:\n    api_token: bkua_yaml_token\n";
        assert_eq!(
            resolve_buildkite_token(Some("bkua_store_token"), Some(yaml), |_| Some("bkua_env_token".into())),
            Some("bkua_store_token".into())
        );
        assert_eq!(
            resolve_buildkite_token(None, Some(yaml), |_| Some("bkua_env_token".into())),
            Some("bkua_yaml_token".into())
        );
        assert_eq!(
            resolve_buildkite_token(None, None, |name| (name == "BUILDKITE_API_TOKEN")
                .then(|| "bkua_env_token".into())),
            Some("bkua_env_token".into())
        );
        assert!(build_buildkite_client(Some("bkua_store_token"), None, |_| None).is_some());
    }
}
