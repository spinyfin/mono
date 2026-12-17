//! Optional Boss release mirror. Credentials and signed headers are never logged.
mod manifest;
mod retention;
mod ship;

use anyhow::{Context, Result, bail, ensure};
use r2_client::{Client, ClientConfig, Condition, Payload, PutResult, RequestError, Store};
use serde::Deserialize;

pub use ship::ship;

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
        let mut r2 = config.r2.clone().context("release config has no [r2] table")?;
        r2.override_endpoint(std::env::var("BOSS_R2_ENDPOINT").ok());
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
mod tests {
    use super::*;
    use r2_client::{Checksums, Object, ObjectHead};
    use std::{cell::RefCell, collections::HashMap};

    /// One-object bucket that enforces checksums and conditions like R2, and
    /// refuses a mismatched checksum with `rejection` as the S3 error code.
    struct Bucket {
        rejection: &'static str,
        object: RefCell<Option<Vec<u8>>>,
        puts: RefCell<usize>,
    }
    impl Bucket {
        fn new(rejection: &'static str) -> Self {
            Self {
                rejection,
                object: RefCell::new(None),
                puts: RefCell::new(0),
            }
        }
        fn etag(&self) -> Option<String> {
            let bytes = self.object.borrow().clone()?;
            Some(format!("\"{}\"", Payload::Bytes(bytes).checksums().unwrap().md5))
        }
    }
    impl Store for Bucket {
        async fn get(&self, _: &str) -> Result<Option<Object>> {
            Ok(self.object.borrow().clone().map(|bytes| Object {
                bytes,
                etag: self.etag().unwrap(),
            }))
        }
        async fn head(&self, _: &str) -> Result<ObjectHead> {
            let bytes = self.object.borrow().clone().context("missing")?;
            let sums = Payload::Bytes(bytes).checksums()?;
            Ok(ObjectHead {
                size: sums.size,
                sha256: Some(sums.sha256_base64),
                etag: self.etag(),
            })
        }
        async fn list(&self, prefix: &str) -> Result<HashMap<String, u64>> {
            let key = format!("{prefix}preflight/key");
            Ok(self
                .object
                .borrow()
                .iter()
                .map(|b| (key.clone(), b.len() as u64))
                .collect())
        }
        async fn delete(&self, _: &str) -> Result<()> {
            self.object.replace(None);
            Ok(())
        }
        async fn public_head(&self, _: &str, size: u64) -> Result<()> {
            ensure!(self.object.borrow().as_ref().map(|b| b.len() as u64) == Some(size));
            Ok(())
        }
        async fn put(
            &self,
            key: &str,
            payload: &Payload,
            sums: &Checksums,
            condition: Condition<'_>,
            _: &str,
        ) -> Result<PutResult> {
            *self.puts.borrow_mut() += 1;
            if payload.checksums()?.sha256_base64 != sums.sha256_base64 {
                return Err(RequestError {
                    operation: format!("PUT {key}"),
                    status: 400,
                    code: Some(self.rejection.into()),
                    message: None,
                }
                .into());
            }
            let current = self.etag();
            let allowed = match condition {
                Condition::Absent => current.is_none(),
                Condition::Matches(etag) => current.as_deref() == Some(etag),
            };
            if !allowed {
                return Ok(PutResult::Conflict);
            }
            let Payload::Bytes(bytes) = payload else { unreachable!() };
            self.object.replace(Some(bytes.clone()));
            Ok(PutResult::Written)
        }
    }

    #[tokio::test]
    async fn preflight_passes_when_r2_rejects_the_wrong_checksum_as_a_bad_digest() {
        let bucket = Bucket::new("BadDigest");
        probe(&bucket, "boss/preflight/key").await.unwrap();
        assert_eq!(*bucket.puts.borrow(), 5);
    }

    #[tokio::test]
    async fn preflight_fails_when_the_wrong_checksum_is_refused_for_another_reason() {
        let bucket = Bucket::new("InvalidRequest");
        let error = probe(&bucket, "boss/preflight/key").await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("R2 preflight step 1"), "{text}");
        assert!(text.contains("HTTP 400 InvalidRequest"), "{text}");
        assert_eq!(
            *bucket.puts.borrow(),
            1,
            "no later probe runs on an unproven checksum check"
        );
    }

    fn committed() -> R2Config {
        let config: crate::ReleaseConfig = toml::from_str(include_str!("../../../boss/release.toml")).unwrap();
        config.r2.unwrap()
    }

    #[test]
    fn committed_boss_config_is_usable_without_an_override() {
        committed().client_config().validate().unwrap();
    }

    #[test]
    fn only_a_non_empty_override_replaces_the_configured_endpoint() {
        let configured = committed();
        let mut r2 = configured.clone();
        r2.override_endpoint(None);
        r2.override_endpoint(Some(String::new()));
        assert_eq!(r2, configured);
        r2.override_endpoint(Some("https://other.r2.cloudflarestorage.com".into()));
        assert_eq!(r2.endpoint, "https://other.r2.cloudflarestorage.com");
    }
}
