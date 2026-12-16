//! Optional Boss release mirror. Credentials and signed headers are never logged.
mod manifest;
mod retention;
mod ship;

use anyhow::{Context, Result, ensure};
use r2_client::{Client, ClientConfig, Condition, Payload, PutResult, Store};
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
        r2.client_config()
            .validate()
            .context("configure the R2 endpoint and public_url (see buildkite-r2-secrets-setup.md)")?;
        Ok(r2)
    }

    fn client_config(&self) -> ClientConfig {
        ClientConfig {
            endpoint: self.endpoint.clone(),
            bucket: self.bucket.clone(),
            region: self.region.clone(),
            public_url: self.public_url.clone(),
        }
    }

    /// Builds a client with the keys scoped to the release executable.
    fn client(&self) -> Result<Client> {
        let secret = |name| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .with_context(|| format!("missing {name}"))
        };
        Client::new(
            self.client_config(),
            secret("BOSS_R2_ACCESS_KEY_ID")?,
            secret("BOSS_R2_SECRET_ACCESS_KEY")?,
        )
    }
}

/// Every object this mirror writes lives under this key prefix.
const PREFIX: &str = "boss/";

fn now() -> chrono::DateTime<chrono::Utc> {
    std::time::SystemTime::now().into()
}

/// Exercises bucket credentials, checksum behaviour, conditions, and public
/// routing using a disposable object; never changes latest.json or a release.
pub fn check(config: &crate::ReleaseConfig) -> Result<()> {
    let client = R2Config::configured(config)?.client()?;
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
        store.list(PREFIX).await?.get(key) == Some(&sums.size),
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
