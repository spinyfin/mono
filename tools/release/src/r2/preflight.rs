use anyhow::{Result, ensure};

use super::{
    R2Config,
    client::{Client, Condition, PutResult, Store},
    transfer::Payload,
};

/// Exercises bucket credentials, checksum behaviour, conditions, and public
/// routing using a disposable object; never changes latest.json or a release.
pub fn check(config: &crate::ReleaseConfig) -> Result<()> {
    let client = Client::from_env(R2Config::configured(config)?)?;
    let key = format!(
        "boss/preflight/{}-{}",
        super::now().timestamp_nanos_opt().unwrap_or_default(),
        std::process::id()
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let result = probe(&client, &key).await;
            let cleanup = client.delete(&key).await;
            if cleanup.is_ok() {
                ensure!(
                    client.get(&key).await?.is_none(),
                    "R2 preflight DELETE did not remove the object"
                );
                eprintln!("R2 preflight: DELETE permission confirmed");
            } else {
                eprintln!("warning: R2 preflight cleanup failed for {key}");
            }
            result?;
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
