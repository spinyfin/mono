//! Boss release storage on Cloudflare R2. Credentials and signed headers are never logged.
pub(crate) mod manifest;
pub(crate) mod public;
mod retention;
mod ship;

use anyhow::{Context, Result, bail, ensure};
use r2_client::{Client, ClientConfig, Condition, Payload, PutResult, RequestError, Store};
use serde::Deserialize;

pub use manifest::{Manifest, Release};
pub use ship::{ShipOptions, ship};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct R2Config {
    /// A non-empty BOSS_R2_ENDPOINT overrides this value.
    #[serde(default)]
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub public_url: String,
    pub keep: usize,
}

impl R2Config {
    fn configured(config: &crate::ReleaseConfig) -> Result<Self> {
        Self::configured_with_endpoint(config, std::env::var("BOSS_R2_ENDPOINT").ok())
    }

    fn configured_with_endpoint(config: &crate::ReleaseConfig, endpoint: Option<String>) -> Result<Self> {
        let mut r2 = config.r2.clone().context("release config has no [r2] table")?;
        r2.override_endpoint(endpoint);
        ensure!(config.tag_prefix == "boss-v", "R2 shipping supports Boss releases only");
        ensure!(r2.keep > 0, "R2 keep must be positive");
        r2.client_config()
            .validate()
            .context("configure the R2 endpoint and public_url (see buildkite-r2-secrets-setup.md)")?;
        Ok(r2)
    }

    /// An unset or empty override leaves the configured endpoint in place.
    fn override_endpoint(&mut self, endpoint: Option<String>) {
        if let Some(endpoint) = endpoint.filter(|v| !v.is_empty()) {
            self.endpoint = endpoint;
        }
    }

    fn client_config(&self) -> ClientConfig {
        ClientConfig {
            endpoint: self.endpoint.clone(),
            bucket: self.bucket.clone(),
            region: self.region.clone(),
            public_url: self.public_url.clone(),
        }
    }

    /// Validates `public_url` for credential-free reads without requiring
    /// S3 credentials or `endpoint`.
    pub(crate) fn public_origin(config: &crate::ReleaseConfig) -> Result<Option<String>> {
        let Some(r2) = config.r2.as_ref() else {
            return Ok(None);
        };
        ensure!(config.tag_prefix == "boss-v", "R2 storage supports Boss releases only");
        let url = reqwest::Url::parse(&r2.public_url).context("R2 public_url is not a valid URL")?;
        ensure!(
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/",
            "R2 public_url must be an HTTPS origin without credentials, paths or query strings"
        );
        Ok(Some(r2.public_url.trim_end_matches('/').to_owned()))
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

/// What the public R2 manifest says about which releases have shipped.
pub(crate) enum PublicManifest {
    /// The product has no `[r2]` table, so nothing ever ships on R2.
    NotConfigured,
    Read(Manifest),
    /// The manifest could not be read: which releases have shipped is unknown,
    /// which is not the same as nothing having shipped.
    Unavailable,
}

impl PublicManifest {
    pub(crate) fn manifest(&self) -> Option<&Manifest> {
        match self {
            Self::Read(manifest) => Some(manifest),
            Self::NotConfigured | Self::Unavailable => None,
        }
    }
}

/// Reads `boss/latest.json` from the public R2 origin without credentials.
///
/// - Returns `NotConfigured` when the product has no `[r2]` table.
/// - Treats HTTP 404 as "nothing shipped yet" (`Read(Manifest::empty())`).
/// - On any other read or parse error: fails when `r2_enabled` is true (so
///   `prepare` never guesses and deletes a shipped draft); warns and returns
///   `Unavailable` when `r2_enabled` is false (`BOSS_RELEASE_R2=0`), so a dead
///   R2 cannot block the GitHub fallback.
pub(crate) fn read_public_manifest(
    runner: &impl crate::CommandRunner,
    config: &crate::ReleaseConfig,
    r2_enabled: bool,
) -> Result<PublicManifest> {
    let Some(origin) = R2Config::public_origin(config)? else {
        return Ok(PublicManifest::NotConfigured);
    };
    let url = format!("{origin}/{}", manifest::KEY);
    let read = runner
        .fetch_public_bytes(&url)
        .map_err(|error| anyhow::anyhow!("{error}"))
        .and_then(|bytes| match bytes {
            None => Ok(Manifest::empty()),
            Some(bytes) => Manifest::parse(&bytes),
        });
    match read {
        Ok(manifest) => Ok(PublicManifest::Read(manifest)),
        Err(error) if r2_enabled => Err(error).with_context(|| {
            format!("could not read R2 release manifest from {url}; refusing to guess which drafts have shipped")
        }),
        Err(error) => {
            eprintln!(
                "warning: BOSS_RELEASE_R2=0 and R2 manifest at {url} could not be read ({error:#}); continuing with GitHub state only"
            );
            Ok(PublicManifest::Unavailable)
        }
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
    // Correct payload signature, deliberately wrong checksum header. Only a
    // digest rejection proves R2 checks it: any other refusal (a malformed
    // request, a permission error) would reject a correct PUT too.
    let mut wrong = sums.clone();
    wrong.sha256_base64 = Payload::Bytes(b"different".to_vec()).checksums()?.sha256_base64;
    match store.put(key, &payload, &wrong, Condition::Absent, "no-store").await {
        Ok(_) => bail!("R2 accepted a mismatched SHA-256 checksum"),
        Err(error) if is_checksum_mismatch(&error) => {}
        Err(error) => {
            return Err(error.context(
                "R2 preflight step 1 (PUT with a deliberately wrong SHA-256): R2 refused the request \
                 for a reason other than a checksum mismatch, so checksum validation is unproven",
            ));
        }
    }
    ensure!(
        store
            .get(key)
            .await
            .context("R2 preflight step 1 (GET after the rejected PUT)")?
            .is_none(),
        "bad-checksum PUT created an object"
    );
    eprintln!("R2 preflight: mismatched SHA-256 rejected");
    let step = |n, what: &str| format!("R2 preflight step {n} ({what})");
    ensure!(
        store
            .put(key, &payload, &sums, Condition::Absent, "no-store")
            .await
            .with_context(|| step(2, "create-once PUT with the correct SHA-256"))?
            == PutResult::Written,
        "preflight key already exists"
    );
    let head = store
        .head(key)
        .await
        .with_context(|| step(3, "HEAD for checksum exposure"))?;
    sums.verify(&head)
        .with_context(|| step(3, "at least one whole-file checksum must verify"))?;
    eprintln!(
        "R2 preflight: HEAD SHA-256 returned={}, single-PUT MD5 ETag={}",
        head.sha256.is_some(),
        head.etag.as_deref().is_some_and(|v| v.trim_matches('"') == sums.md5)
    );
    let object = store
        .get(key)
        .await
        .with_context(|| step(4, "GET"))?
        .ok_or_else(|| anyhow::anyhow!("preflight object disappeared"))?;
    ensure!(
        object.bytes == b"Boss R2 preflight\n",
        "R2 GET returned different bytes"
    );
    ensure!(
        store.list(PREFIX).await.with_context(|| step(5, "LIST"))?.get(key) == Some(&sums.size),
        "R2 LIST omitted preflight object"
    );
    store
        .public_head(key, sums.size)
        .await
        .with_context(|| step(6, "public-domain HEAD"))?;
    ensure!(
        store
            .put(key, &payload, &sums, Condition::Absent, "no-store")
            .await
            .with_context(|| step(7, "If-None-Match: * PUT over an existing object"))?
            == PutResult::Conflict,
        "R2 ignored If-None-Match"
    );
    ensure!(
        store
            .put(key, &payload, &sums, Condition::Matches("\"stale\""), "no-store")
            .await
            .with_context(|| step(8, "If-Match PUT with a stale ETag"))?
            == PutResult::Conflict,
        "R2 ignored If-Match"
    );
    ensure!(
        store
            .put(key, &payload, &sums, Condition::Matches(&object.etag), "no-store")
            .await
            .with_context(|| step(9, "If-Match PUT with the current ETag"))?
            == PutResult::Written,
        "R2 rejected a matching ETag"
    );
    eprintln!("R2 preflight: GET, LIST, public HEAD and conditional PUT passed");
    Ok(())
}

fn is_checksum_mismatch(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<RequestError>()
        .is_some_and(RequestError::is_checksum_mismatch)
}

#[cfg(test)]
mod test_store;
#[cfg(test)]
mod tests;
