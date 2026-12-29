//! GitHub App installation-token credential support for the Check Runs fallback.
//!
//! Reads `CHECKS_GITHUB_APP_ID`, `CHECKS_GITHUB_APP_PRIVATE_KEY`, and optional
//! `CHECKS_GITHUB_INSTALLATION_ID`, then delegates JWT signing, installation
//! discovery, and token exchange to [`github_app_auth`].
//!
//! **Secret handling:** private keys and tokens are never logged. `AppCreds`
//! does not implement `Debug`; the acquired token is returned as an opaque
//! `String`.

use anyhow::Result;
pub use github_app_auth::{AppCreds, build_jwt, build_jwt_at};
use http_retry::RetrySettings;

use crate::github_http::{GITHUB_API_TIMEOUT, GithubRetryPolicy};

/// `CHECKS_GITHUB_APP_ID`: GitHub App numeric ID.
pub const CHECKS_GITHUB_APP_ID_ENV: &str = "CHECKS_GITHUB_APP_ID";
/// `CHECKS_GITHUB_APP_PRIVATE_KEY`: RSA private key for the GitHub App (PEM-encoded).
pub const CHECKS_GITHUB_APP_PRIVATE_KEY_ENV: &str = "CHECKS_GITHUB_APP_PRIVATE_KEY";
/// `CHECKS_GITHUB_INSTALLATION_ID`: optional installation ID override. When absent,
/// the installation is discovered via `GET /repos/{owner}/{repo}/installation`.
pub const CHECKS_GITHUB_INSTALLATION_ID_ENV: &str = "CHECKS_GITHUB_INSTALLATION_ID";

/// Read GitHub App credentials from env vars.
///
/// Returns `None` if either required var (`CHECKS_GITHUB_APP_ID` or
/// `CHECKS_GITHUB_APP_PRIVATE_KEY`) is absent or empty.
pub fn read_app_creds_from_env() -> Option<AppCreds> {
    let app_id = std::env::var(CHECKS_GITHUB_APP_ID_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let private_key_pem = std::env::var(CHECKS_GITHUB_APP_PRIVATE_KEY_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let installation_id = std::env::var(CHECKS_GITHUB_INSTALLATION_ID_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty());
    Some(AppCreds {
        app_id: app_id.trim().to_owned(),
        private_key_pem,
        installation_id: installation_id.map(|s| s.trim().to_owned()),
    })
}

/// Acquire a short-lived GitHub App installation access token for `owner_repo`.
///
/// Returns `Ok(None)` when the App credential env vars are not set. Returns
/// `Ok(Some(token))` on success, or `Err` when creds are present but signing or
/// token exchange fails.
pub async fn acquire_installation_token(owner_repo: &str, base_url: &str) -> Result<Option<String>> {
    let Some(creds) = read_app_creds_from_env() else {
        return Ok(None);
    };
    let retry = GithubRetryPolicy::production();
    let started = std::time::Instant::now();
    let remaining = || retry.budget.saturating_sub(started.elapsed());
    let settings = RetrySettings {
        max_attempts: retry.max_attempts,
        base_delay: retry.base_delay,
        max_delay: retry.max_delay,
        jitter: retry.jitter,
        not_found_base_delay: None,
        remaining: Some(&remaining),
        request_timeout: Some(GITHUB_API_TIMEOUT),
    };
    github_app_auth::acquire_installation_token(&creds, owner_repo, base_url, "checkleft-cli", &settings)
        .await
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_app_creds_returns_none_when_vars_absent() {
        let before_id = std::env::var(CHECKS_GITHUB_APP_ID_ENV);
        let before_key = std::env::var(CHECKS_GITHUB_APP_PRIVATE_KEY_ENV);
        if before_id.is_err() && before_key.is_err() {
            assert!(read_app_creds_from_env().is_none());
        }
    }

    #[tokio::test]
    async fn acquire_installation_token_returns_none_without_env_vars() {
        let id_set = std::env::var(CHECKS_GITHUB_APP_ID_ENV).is_ok_and(|v| !v.is_empty());
        let key_set = std::env::var(CHECKS_GITHUB_APP_PRIVATE_KEY_ENV).is_ok_and(|v| !v.is_empty());
        if !id_set && !key_set {
            let result = acquire_installation_token("owner/repo", "https://api.github.com")
                .await
                .unwrap();
            assert!(result.is_none());
        }
    }
}
