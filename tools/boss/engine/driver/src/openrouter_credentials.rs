//! OpenRouter's separate file-backed API key and missing-key recovery probe.

use std::path::{Path, PathBuf};

pub const BOSS_OPENROUTER_KEY_FILE_ENV: &str = "BOSS_OPENROUTER_KEY_FILE";
pub const BOSS_OPENROUTER_API_KEY_ENV: &str = "BOSS_OPENROUTER_API_KEY";

pub fn key_store_path() -> Option<PathBuf> {
    if let Some(inputs) = crate::test_support::openrouter::inputs() {
        return Some(inputs.token_file);
    }
    if let Some(path) = std::env::var_os(BOSS_OPENROUTER_KEY_FILE_ENV).filter(|path| !path.is_empty()) {
        return Some(path.into());
    }
    crate::bedrock_credentials::default_credential_store_path("openrouter-api-key")
}

pub fn read_key_from(path: &Path) -> Option<String> {
    // Share the existing whitespace/absent-file semantics, never the store path.
    crate::bedrock_credentials::read_bedrock_bearer_token_from(path)
}

pub fn read_key() -> Option<String> {
    read_key_from(&key_store_path()?)
}

pub fn probe_credentials_at(path: &Path) -> anyhow::Result<()> {
    read_key_from(path)
        .map(|_| ())
        .ok_or_else(|| anyhow::anyhow!("OpenRouter API key is missing or empty"))
}

pub fn probe_credentials() -> anyhow::Result<()> {
    read_key()
        .map(|_| ())
        .ok_or_else(|| anyhow::anyhow!("OpenRouter API key is missing or empty"))
}
