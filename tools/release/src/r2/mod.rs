//! Optional Boss release mirror. Credentials and signed headers are never logged.
mod client;
mod manifest;
mod retention;
mod ship;
mod sigv4;
mod transfer;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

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

use client::{Client, Condition, PutResult, Store};
use transfer::Payload;

/// Exercises bucket credentials, checksum behaviour, conditions, and public
/// routing using a disposable object; never changes latest.json or a release.
pub fn check(config: &crate::ReleaseConfig) -> Result<()> {
    let client = Client::from_env(R2Config::configured(config)?)?;
    let key = format!(
        "boss/preflight/{}-{}",
        now().timestamp_nanos_opt().unwrap_or_default(),
        std::process::id()
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let result = probe(&client, &key).await;
            let cleanup = client.delete(&key).await;
            // Report a probe failure before anything else so it is not masked.
            if let Err(error) = result {
                if cleanup.is_err() {
                    eprintln!("warning: R2 preflight cleanup failed for {key}");
                }
                return Err(error);
            }
            if cleanup.is_ok() {
                ensure!(
                    client.get(&key).await?.is_none(),
                    "R2 preflight DELETE did not remove the object"
                );
                eprintln!("R2 preflight: DELETE permission confirmed");
            } else {
                eprintln!("warning: R2 preflight cleanup failed for {key}");
            }
            cleanup?;
            Ok(())
        })
}

async fn probe(store: &impl Store, key: &str) -> Result<()> {
    let payload = Payload::Bytes(b"Boss R2 preflight\n".to_vec());
    let sums = payload.checksums()?;
    // Correct payload signature and MD5, deliberately wrong checksum header.
    let mut wrong = sums.clone();
    wrong.sha256_base64 = Payload::Bytes(b"different".to_vec()).checksums()?.sha256_base64;
    ensure!(
        store
            .put(key, &payload, &wrong, Condition::Absent, "no-store")
            .await
            .is_err(),
        "R2 accepted a mismatched SHA-256 checksum"
    );
    ensure!(store.get(key).await?.is_none(), "bad-checksum PUT created an object");
    eprintln!("R2 preflight: mismatched SHA-256 rejected");
    ensure!(
        store.put(key, &payload, &sums, Condition::Absent, "no-store").await? == PutResult::Written,
        "preflight key already exists"
    );
    let head = store.head(key).await?;
    sums.verify(&head)?;
    eprintln!(
        "R2 preflight: HEAD SHA-256 returned={}, single-PUT MD5 ETag={}",
        head.sha256.is_some(),
        head.etag.as_deref().is_some_and(|v| v.trim_matches('"') == sums.md5)
    );
    let object = store
        .get(key)
        .await?
        .ok_or_else(|| anyhow::anyhow!("preflight object disappeared"))?;
    ensure!(
        object.bytes == b"Boss R2 preflight\n",
        "R2 GET returned different bytes"
    );
    ensure!(
        store.list().await?.get(key) == Some(&sums.size),
        "R2 LIST omitted preflight object"
    );
    store.public_head(key, sums.size).await?;
    ensure!(
        store.put(key, &payload, &sums, Condition::Absent, "no-store").await? == PutResult::Conflict,
        "R2 ignored If-None-Match"
    );
    ensure!(
        store
            .put(key, &payload, &sums, Condition::Matches("\"stale\""), "no-store")
            .await?
            == PutResult::Conflict,
        "R2 ignored If-Match"
    );
    ensure!(
        store
            .put(key, &payload, &sums, Condition::Matches(&object.etag), "no-store")
            .await?
            == PutResult::Written,
        "R2 rejected a matching ETag"
    );
    eprintln!("R2 preflight: GET, LIST, public HEAD and conditional PUT passed");
    Ok(())
}
