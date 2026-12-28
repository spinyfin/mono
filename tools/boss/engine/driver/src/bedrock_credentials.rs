//! Shared Bedrock bearer-token storage and credential-recovery probes.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::anyhow;

/// Env var overriding the Bedrock bearer-token file path (isolated engines and
/// tests). Mirrors `APIKeyStore.bedrockFileOverrideEnvVar` in the macOS app.
pub const BOSS_BEDROCK_TOKEN_FILE_ENV: &str = "BOSS_BEDROCK_TOKEN_FILE";
pub(crate) const BEDROCK_SECRET_STORE_FILENAME: &str = "bedrock-bearer-token";
/// Codex `env_key` / pane export for the Bedrock OpenAI-compatible API.
pub const AWS_BEARER_TOKEN_BEDROCK_ENV: &str = "AWS_BEARER_TOKEN_BEDROCK";
pub const BEDROCK_AWS_REGION: &str = "us-east-2";

/// Resolve the path to the Bedrock bearer-token file written by the app's
/// `APIKeyStore` file backend (`~/Library/Application Support/Boss/bedrock-bearer-token`),
/// or the explicit override in `BOSS_BEDROCK_TOKEN_FILE` when non-empty.
///
/// Both dev and release macOS builds currently use the 0600 file backend
/// (see `APIKeyStore.swift`). If a future Keychain-backed store is enabled for
/// signed builds, the engine will need a shared Keychain access group with the
/// app to read it directly.
pub fn bedrock_token_store_path() -> Option<PathBuf> {
    if let Some(inputs) = crate::test_support::bedrock::inputs() {
        return Some(inputs.token_file);
    }
    if let Ok(override_path) = std::env::var(BOSS_BEDROCK_TOKEN_FILE_ENV)
        && !override_path.is_empty()
    {
        return Some(PathBuf::from(override_path));
    }
    default_credential_store_path(BEDROCK_SECRET_STORE_FILENAME)
}

/// Default app-managed credential location, without any provider override.
pub(crate) fn default_credential_store_path(filename: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("Boss")
            .join(filename),
    )
}

/// Read a Bedrock bearer token from an explicit file path.
/// Trims surrounding whitespace and newlines; treats missing, unreadable, or
/// whitespace-only files as absent.
pub fn read_bedrock_bearer_token_from(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Read the Bedrock bearer token fresh from the app's secret-store file.
/// Trims surrounding whitespace and newlines; treats missing, unreadable, or
/// whitespace-only files as absent.
pub fn read_bedrock_bearer_token() -> Option<String> {
    let path = bedrock_token_store_path()?;
    read_bedrock_bearer_token_from(&path)
}

/// Credential-recovery probe against an explicit secret-store file path.
pub fn probe_bedrock_credentials_at(path: &Path) -> anyhow::Result<()> {
    read_bedrock_bearer_token_from(path)
        .map(|_| ())
        .ok_or_else(|| anyhow!("Bedrock bearer token is missing or empty at {}", path.display()))
}

/// Credential-recovery probe for `bedrock`: succeeds iff the secret-store file
/// currently yields a non-empty bearer token.
pub fn probe_bedrock_credentials() -> anyhow::Result<()> {
    match bedrock_token_store_path() {
        Some(path) => probe_bedrock_credentials_at(&path),
        None => Err(anyhow!(
            "Bedrock bearer token is missing or empty at ~/Library/Application Support/Boss/{BEDROCK_SECRET_STORE_FILENAME}"
        )),
    }
}

#[cfg(test)]
pub(crate) use crate::scoped_home::SCOPED_HOME_ENV_TEST_LOCK as BEDROCK_TOKEN_ENV_TEST_LOCK;
