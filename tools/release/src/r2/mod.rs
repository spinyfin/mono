//! Optional Boss release mirror. Credentials and signed headers are never logged.
mod client;
mod manifest;
mod preflight;
mod retention;
mod ship;
mod sigv4;
mod transfer;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

pub use preflight::check;
pub use ship::ship;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct R2Config {
    /// May also be supplied as BOSS_R2_ENDPOINT during bucket provisioning.
    #[serde(default)]
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub public_url: String,
    pub keep: usize,
}

impl R2Config {
    fn configured(config: &crate::ReleaseConfig) -> Result<Self> {
        let mut r2 = config.r2.clone().context("release config has no [r2] table")?;
        if let Ok(endpoint) = std::env::var("BOSS_R2_ENDPOINT") {
            r2.endpoint = endpoint;
        }
        ensure!(config.tag_prefix == "boss-v", "R2 shipping supports Boss releases only");
        ensure!(r2.keep > 0, "R2 keep must be positive");
        ensure!(r2.region == "auto", "R2 region must be auto");
        ensure!(
            !r2.bucket.is_empty()
                && r2
                    .bucket
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid R2 bucket"
        );
        for value in [&r2.endpoint, &r2.public_url] {
            let url = reqwest::Url::parse(value)
                .context("configure the R2 endpoint and public_url (see buildkite-r2-secrets-setup.md)")?;
            ensure!(
                url.scheme() == "https"
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.path() == "/",
                "R2 URLs must be HTTPS origins without credentials, paths or query strings"
            );
        }
        Ok(r2)
    }
}

fn now() -> chrono::DateTime<chrono::Utc> {
    std::time::SystemTime::now().into()
}
