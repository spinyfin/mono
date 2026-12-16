use super::test_store::FakeStore;
use super::*;
use r2_client::{Checksums, Object, ObjectHead};
use std::{cell::RefCell, collections::HashMap};

#[test]
fn config_validates_product_and_endpoint_override_without_mutating_process_environment() {
    let mut config = crate::ReleaseConfig::parse(include_str!("../../../boss/release.toml")).unwrap();
    let endpoint = "https://account.r2.cloudflarestorage.com";
    assert_eq!(
        R2Config::configured_with_endpoint(&config, Some(endpoint.into()))
            .unwrap()
            .endpoint,
        endpoint
    );
    config.r2.as_mut().unwrap().endpoint = endpoint.into();
    assert_eq!(
        R2Config::configured_with_endpoint(&config, None).unwrap().endpoint,
        endpoint
    );
    assert!(R2Config::configured_with_endpoint(&config, Some("invalid".into())).is_err());
    config.tag_prefix = "other-v".into();
    assert!(
        R2Config::configured_with_endpoint(&config, None)
            .unwrap_err()
            .to_string()
            .contains("Boss releases only")
    );
}

#[tokio::test]
async fn probe_exercises_checksum_conditions_and_downloadability_without_a_manifest() {
    let store = FakeStore::default();
    probe(&store, "boss/preflight/test").await.unwrap();
    assert!(!store.manifest_written());
    assert!(store.objects.borrow().contains_key("boss/preflight/test"));
}

#[tokio::test]
async fn probe_rejects_broken_checksum_conditions_and_public_routing() {
    for broken in ["checksum", "absent", "matches", "get", "list"] {
        let store = FakeStore {
            broken_probe: Some(broken),
            ..Default::default()
        };
        assert!(probe(&store, "boss/preflight/test").await.is_err(), "{broken}");
        assert!(!store.manifest_written());
    }
    let store = FakeStore {
        fail: Some("public"),
        ..Default::default()
    };
    assert!(probe(&store, "boss/preflight/test").await.is_err());
}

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
