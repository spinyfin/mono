use anyhow::{Context, Result, ensure};

use crate::{
    CommandRunner, GitHubRelease, ReleaseConfig,
    commands::{Asset, resolve_tag_sha, stage_assets},
    draft_claim::strip_claim,
    release_api::view_release,
};

use super::{
    R2Config,
    client::{Client, Condition, Store},
    manifest::{self, Release},
    retention,
    transfer::Payload,
};

const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// Copies a published GitHub release to R2. The caller decides whether a
/// mirror failure is fatal; the additive Buildkite flow reports a warning.
pub fn ship(runner: &impl CommandRunner, config: &ReleaseConfig, tag: &str, asset: &Asset) -> Result<()> {
    let r2 = R2Config::configured(config)?;
    let version = tag.strip_prefix("boss-v").context("expected a boss-v release tag")?;
    manifest::version(version)?;
    let name = format!("Boss-{version}.zip");
    ensure!(
        asset.name.replace("{version}", version) == name,
        "ship accepts only the versioned Boss zip"
    );
    let stage = stage_assets(&[Asset {
        name: name.clone(),
        source: asset.source.clone(),
    }])?;
    let zip = Payload::File(stage.path().join(&name));
    let sums = zip.checksums()?;
    let published = view_release(runner, config, tag)?;
    ensure!(
        !published.is_draft,
        "publish the GitHub release before shipping its R2 copy"
    );
    let github_zip = published
        .assets
        .iter()
        .find(|a| a.name == name)
        .context("GitHub release has no Boss zip")?;
    crate::asset_check::verify_uploaded(github_zip, sums.size, &sums.sha256)?;
    let sidecar = Payload::File(stage.path().join(format!("{name}.sha256")));
    let sidecar_sums = sidecar.checksums()?;
    let github_sidecar = published
        .assets
        .iter()
        .find(|a| a.name == format!("{name}.sha256"))
        .context("GitHub release has no checksum sidecar")?;
    crate::asset_check::verify_uploaded(github_sidecar, sidecar_sums.size, &sidecar_sums.sha256)?;
    let commit = resolve_tag_sha(
        runner,
        config,
        Some(&GitHubRelease {
            tag_name: tag.into(),
            ..Default::default()
        }),
    )?
    .context("could not resolve release commit")?;
    ensure!(
        commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid release commit"
    );
    let (zip_key, sha256_key) = manifest::keys(version, &sums.sha256);
    let notes = published.body.as_deref().unwrap_or_default();
    let release = Release {
        version: version.into(),
        tag: tag.into(),
        commit,
        published_at: published
            .published_at
            .context("GitHub release has no publication time")?,
        zip_key,
        sha256_key,
        size: sums.size,
        sha256: sums.sha256.clone(),
        notes_url: format!("https://github.com/{}/releases/tag/{tag}", config.repo),
        notes: strip_claim(notes).unwrap_or_else(|| notes.into()),
    };
    let client = Client::from_env(r2.clone())?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            upload(&client, &release.zip_key, &zip).await?;
            upload(&client, &release.sha256_key, &sidecar).await?;
            client.public_head(&release.zip_key, sums.size).await?;
            client.public_head(&release.sha256_key, sidecar_sums.size).await?;
            let (manifest, objects) = manifest::publish(&client, &release, r2.keep).await?;
            eprintln!("R2 manifest lists {tag}; verified zip and sidecar");
            if let Err(error) = retention::prune(&client, &manifest, &objects).await {
                eprintln!("warning: R2 pruning failed: {error:#}");
            }
            Ok(())
        })
}

pub(super) async fn upload(store: &impl Store, key: &str, payload: &Payload) -> Result<()> {
    let sums = payload.checksums()?;
    for attempt in 1..=5 {
        let uploaded = store.put(key, payload, &sums, Condition::Absent, IMMUTABLE).await;
        // A 412 or transport interruption may mean an earlier PUT succeeded.
        let head = store.head(key).await;
        if let Ok(head) = &head {
            let verified = sums.verify(head);
            if verified.is_ok() {
                return Ok(());
            }
            if uploaded.is_ok() {
                return verified;
            } // A stored mismatch is never overwritten.
        }
        // A failed HEAD proves nothing about the stored object: retry, and the
        // next create-once PUT answers 412 if the earlier one landed.
        if attempt == 5 {
            return match (uploaded, head) {
                (Err(error), _) | (Ok(_), Err(error)) => Err(error),
                (Ok(_), Ok(_)) => unreachable!("a verified or mismatching HEAD returned above"),
            }
            .context("R2 upload failed after five attempts");
        }
        eprintln!("R2 upload attempt {attempt}/5 failed; retrying");
        tokio::time::sleep(std::time::Duration::from_secs(attempt * 2)).await;
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::r2::{
        client::{Object, PutResult},
        transfer::{Checksums, ObjectHead},
    };
    use std::{cell::Cell, collections::HashMap};

    struct UploadStore {
        head: ObjectHead,
        writes: Cell<usize>,
        lost_response: bool,
    }
    impl Store for UploadStore {
        async fn get(&self, _: &str) -> Result<Option<Object>> {
            unreachable!()
        }
        async fn head(&self, _: &str) -> Result<ObjectHead> {
            Ok(self.head.clone())
        }
        async fn list(&self) -> Result<HashMap<String, u64>> {
            unreachable!()
        }
        async fn delete(&self, _: &str) -> Result<()> {
            unreachable!()
        }
        async fn public_head(&self, _: &str, _: u64) -> Result<()> {
            unreachable!()
        }
        async fn put(
            &self,
            _: &str,
            _: &Payload,
            _: &Checksums,
            condition: Condition<'_>,
            cache: &str,
        ) -> Result<PutResult> {
            assert!(matches!(condition, Condition::Absent));
            assert_eq!(cache, IMMUTABLE);
            self.writes.set(self.writes.get() + 1);
            if self.lost_response {
                anyhow::bail!("lost PUT response");
            }
            Ok(PutResult::Conflict)
        }
    }
    #[tokio::test]
    async fn ambiguous_put_and_existing_keys_require_independent_verification() {
        let payload = Payload::Bytes(b"signed zip".to_vec());
        let sum = payload.checksums().unwrap();
        for lost_response in [false, true] {
            let store = UploadStore {
                head: ObjectHead {
                    size: sum.size,
                    sha256: Some(sum.sha256_base64.clone()),
                    etag: None,
                },
                writes: Cell::new(0),
                lost_response,
            };
            upload(&store, "key", &payload).await.unwrap();
            assert_eq!(store.writes.get(), 1);
        }
        let store = UploadStore {
            head: ObjectHead {
                size: sum.size,
                sha256: Some("wrong".into()),
                etag: None,
            },
            writes: Cell::new(0),
            lost_response: false,
        };
        assert!(upload(&store, "key", &payload).await.is_err());
        assert_eq!(store.writes.get(), 1, "immutable collisions must never be overwritten");
    }
}
