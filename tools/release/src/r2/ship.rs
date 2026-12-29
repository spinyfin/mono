use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use r2_client::{Condition, Payload, Store};
use tempfile::TempDir;

use crate::{
    CommandRunner, ReleaseConfig,
    commands::{Asset, resolve_tag_name_sha, stage_assets},
    draft_claim::strip_claim,
    http_runtime::tokio_runtime,
    release_api::view_release,
    release_state::{Pages, list_releases, restore_untagged_draft_tags},
};

use super::{
    R2Config,
    manifest::{self, Manifest, Release},
    retention::{self, RetentionPolicy},
};

const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// Controls how `bin/release ship` applies R2 retention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShipOptions {
    /// Whether the asynchronous GitHub mirror is enabled
    /// (`BOSS_RELEASE_GITHUB_MIRROR != 0`). When enabled, retention preserves
    /// up to 10 older releases whose GitHub release is still a draft, and skips
    /// pruning if GitHub cannot be queried. When disabled, retention keeps the
    /// newest `r2.keep` releases only.
    pub github_mirror_enabled: bool,
}

impl Default for ShipOptions {
    fn default() -> Self {
        Self {
            github_mirror_enabled: true,
        }
    }
}

/// Uploads a signed Boss zip and its checksum sidecar to Cloudflare R2,
/// verifies them via S3 HEAD and the public origin, atomically commits
/// `boss/latest.json`, and prunes older unlisted objects.
///
/// Writing `boss/latest.json` is the ship point: once it succeeds, the release
/// is live on R2 even while the GitHub release is still a draft waiting for
/// `bin/release mirror`. If the GitHub release is already published (for
/// example on a manual backfill), its uploaded assets must match the local zip
/// and sidecar before shipping.
pub fn ship(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    tag: &str,
    asset: &Asset,
    options: ShipOptions,
) -> Result<()> {
    let r2 = R2Config::configured(config)?;
    let prepared = prepare_ship(runner, config, &r2, tag, asset, options)?;
    let client = r2.client()?;
    tokio_runtime().block_on(ship_to_store(&client, &prepared))?;
    Ok(())
}

#[cfg(test)]
async fn ship_with_store(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    tag: &str,
    asset: &Asset,
    r2: &R2Config,
    store: &impl Store,
) -> Result<()> {
    let prepared = prepare_ship(runner, config, r2, tag, asset, ShipOptions::default())?;
    ship_to_store(store, &prepared).await?;
    Ok(())
}

struct PreparedShip {
    _stage: TempDir,
    release: Release,
    zip: Payload,
    sidecar: Payload,
    sidecar_size: u64,
    policy: RetentionPolicy,
}

fn prepare_ship(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    r2: &R2Config,
    tag: &str,
    asset: &Asset,
    options: ShipOptions,
) -> Result<PreparedShip> {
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
    let sidecar = Payload::File(stage.path().join(format!("{name}.sha256")));
    let sidecar_sums = sidecar.checksums()?;

    let github_release = view_release(runner, config, tag)?;
    if !github_release.is_draft {
        // Guard invariant 3: never ship different bytes for a version already
        // published on GitHub.
        let github_zip = github_release
            .assets
            .iter()
            .find(|a| a.name == name)
            .context("published GitHub release has no Boss zip")?;
        crate::asset_check::verify_uploaded(github_zip, sums.size, &sums.sha256)?;
        let github_sidecar = github_release
            .assets
            .iter()
            .find(|a| a.name == format!("{name}.sha256"))
            .context("published GitHub release has no checksum sidecar")?;
        crate::asset_check::verify_uploaded(github_sidecar, sidecar_sums.size, &sidecar_sums.sha256)?;
    }

    let commit = resolve_tag_name_sha(runner, config, tag)?.context("could not resolve release commit")?;
    ensure!(
        commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid release commit"
    );
    let (zip_key, sha256_key) = manifest::keys(version, &sums.sha256);
    let notes = github_release.body.as_deref().unwrap_or_default();
    let published_at = github_release
        .published_at
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| super::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let release = Release {
        version: version.into(),
        tag: tag.into(),
        commit,
        published_at,
        zip_key,
        sha256_key,
        size: sums.size,
        sha256: sums.sha256.clone(),
        notes_url: format!("https://github.com/{}/releases/tag/{tag}", config.repo),
        notes: strip_claim(notes).unwrap_or_else(|| notes.into()),
    };
    let policy = resolve_retention_policy(runner, config, r2.keep, options);
    Ok(PreparedShip {
        _stage: stage,
        release,
        zip,
        sidecar,
        sidecar_size: sidecar_sums.size,
        policy,
    })
}

fn resolve_retention_policy(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    keep: usize,
    options: ShipOptions,
) -> RetentionPolicy {
    if !options.github_mirror_enabled {
        return RetentionPolicy::KeepNewestOnly { keep };
    }
    match list_releases(runner, &config.repo, Pages::All).and_then(|mut releases| {
        restore_untagged_draft_tags(&mut releases, config, None)?;
        Ok(releases)
    }) {
        Ok(releases) => {
            let draft_tags: HashSet<String> = releases
                .into_iter()
                .filter(|release| release.draft)
                .map(|release| release.tag_name)
                .collect();
            RetentionPolicy::KeepWithPendingDrafts {
                keep,
                max_extra: retention::MAX_EXTRA_WAITING_MIRROR,
                draft_tags,
            }
        }
        Err(error) => {
            eprintln!(
                "warning: could not query GitHub drafts for R2 retention ({error}); keeping existing manifest entries and skipping R2 pruning for this run"
            );
            RetentionPolicy::SkipPruning
        }
    }
}

async fn ship_to_store(store: &impl Store, prepared: &PreparedShip) -> Result<Manifest> {
    // One deadline covers manifest reads, both objects, retries, verification,
    // publication and cleanup. A degraded ship must not occupy the release slot.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    let (manifest, objects) = tokio::time::timeout_at(deadline, async {
        if let Some(previous) = store.get(manifest::KEY).await? {
            manifest::Manifest::parse(&previous.bytes)?.check_candidate(&prepared.release)?;
        }
        upload(store, &prepared.release.zip_key, &prepared.zip).await?;
        upload(store, &prepared.release.sha256_key, &prepared.sidecar).await?;
        store
            .public_head(&prepared.release.zip_key, prepared.release.size)
            .await?;
        store
            .public_head(&prepared.release.sha256_key, prepared.sidecar_size)
            .await?;
        manifest::publish(store, &prepared.release, &prepared.policy).await
    })
    .await
    .context("R2 ship exceeded its 10-minute overall deadline")??;
    eprintln!("R2 manifest lists {}; verified zip and sidecar", prepared.release.tag);
    if prepared.policy.allows_pruning() {
        match tokio::time::timeout_at(deadline, retention::prune(store, &manifest, &objects)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("warning: R2 pruning failed: {error:#}"),
            Err(_) => eprintln!("warning: R2 pruning exceeded the ship deadline"),
        }
    } else {
        eprintln!("R2 pruning skipped for this run");
    }
    Ok(manifest)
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
    use crate::draft_claim::DraftClaim;
    use crate::fake_github::FakeGitHub;
    use crate::{Command, CommandOutput, RunnerError};
    use r2_client::{Checksums, Object, ObjectHead, PutResult};
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};
    use tempfile::NamedTempFile;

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
        async fn list(&self, _: &str) -> Result<HashMap<String, u64>> {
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

    struct StoredObject {
        bytes: Vec<u8>,
        sums: Checksums,
        etag: String,
    }

    #[derive(Default)]
    struct MemoryStore {
        objects: RefCell<HashMap<String, StoredObject>>,
        revision: Cell<usize>,
        public_heads: RefCell<Vec<(String, u64)>>,
        deleted: RefCell<Vec<String>>,
    }

    impl MemoryStore {
        fn insert_bytes(&self, key: &str, bytes: Vec<u8>) {
            let sums = Payload::Bytes(bytes.clone()).checksums().unwrap();
            let rev = self.revision.get() + 1;
            self.revision.set(rev);
            self.objects.borrow_mut().insert(
                key.to_owned(),
                StoredObject {
                    bytes,
                    sums,
                    etag: format!("\"{rev}\""),
                },
            );
        }
    }

    impl Store for MemoryStore {
        async fn get(&self, key: &str) -> Result<Option<Object>> {
            Ok(self.objects.borrow().get(key).map(|obj| Object {
                bytes: obj.bytes.clone(),
                etag: obj.etag.clone(),
            }))
        }

        async fn head(&self, key: &str) -> Result<ObjectHead> {
            let objects = self.objects.borrow();
            let obj = objects.get(key).context("object not found")?;
            Ok(ObjectHead {
                size: obj.sums.size,
                sha256: Some(obj.sums.sha256_base64.clone()),
                etag: Some(obj.etag.clone()),
            })
        }

        async fn put(
            &self,
            key: &str,
            payload: &Payload,
            sums: &Checksums,
            condition: Condition<'_>,
            _cache: &str,
        ) -> Result<PutResult> {
            let bytes = match payload {
                Payload::Bytes(bytes) => bytes.clone(),
                Payload::File(path) => std::fs::read(path)?,
            };
            let mut objects = self.objects.borrow_mut();
            match condition {
                Condition::Absent if objects.contains_key(key) => return Ok(PutResult::Conflict),
                Condition::Matches(expected) => match objects.get(key) {
                    Some(obj) if obj.etag == expected => {}
                    _ => return Ok(PutResult::Conflict),
                },
                Condition::Absent => {}
            }
            let rev = self.revision.get() + 1;
            self.revision.set(rev);
            objects.insert(
                key.to_owned(),
                StoredObject {
                    bytes,
                    sums: sums.clone(),
                    etag: format!("\"{rev}\""),
                },
            );
            Ok(PutResult::Written)
        }

        async fn list(&self, prefix: &str) -> Result<HashMap<String, u64>> {
            Ok(self
                .objects
                .borrow()
                .iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .map(|(k, obj)| (k.clone(), obj.bytes.len() as u64))
                .collect())
        }

        async fn delete(&self, key: &str) -> Result<()> {
            self.objects.borrow_mut().remove(key);
            self.deleted.borrow_mut().push(key.to_owned());
            Ok(())
        }

        async fn public_head(&self, key: &str, size: u64) -> Result<()> {
            let objects = self.objects.borrow();
            let obj = objects.get(key).context("public object missing")?;
            ensure!(obj.bytes.len() as u64 == size, "public size mismatch");
            self.public_heads.borrow_mut().push((key.to_owned(), size));
            Ok(())
        }
    }

    struct ShipRunner {
        github: FakeGitHub,
        commits: HashMap<String, String>,
    }

    impl CommandRunner for ShipRunner {}

    impl release_process::CommandRunner for ShipRunner {
        fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError> {
            if command.program == "git" && command.args.first().map(String::as_str) == Some("rev-list") {
                let tag = command.args.last().map(String::as_str).unwrap_or_default();
                if let Some(sha) = self.commits.get(tag) {
                    return Ok(CommandOutput {
                        success: true,
                        stdout: format!("{sha}\n"),
                        stderr: String::new(),
                    });
                }
            }
            self.github.run(command)
        }

        fn sleep(&self, _duration: Duration) {}

        fn now(&self) -> SystemTime {
            self.github.now()
        }
    }

    fn boss_config(keep: usize) -> (ReleaseConfig, R2Config) {
        let config = ReleaseConfig::parse(&format!(
            r#"
repo = "spinyfin/mono"
tag_prefix = "boss-v"
title_prefix = "Boss"
change_paths = ["tools/boss/"]
required_assets = ["Boss-{{version}}.zip"]
optional_assets = []

[version]
scheme = "patch-counter"
major_minor = "1.0"

[notes]
source = "github-generated"

[r2]
endpoint = "https://example.r2.cloudflarestorage.com"
bucket = "boss-downloads"
region = "auto"
public_url = "https://downloads.dubh.dev"
keep = {keep}
"#
        ))
        .expect("parse boss config");
        let r2 = config.r2.clone().expect("r2 config");
        (config, r2)
    }

    fn seed_release(store: &MemoryStore, patch: u64) -> Release {
        let version = format!("1.0.{patch}");
        let zip_bytes = format!("boss zip bytes {patch}").into_bytes();
        let sums = Payload::Bytes(zip_bytes.clone()).checksums().unwrap();
        let (zip_key, sha256_key) = manifest::keys(&version, &sums.sha256);
        let sidecar_bytes = format!("{}  Boss-{version}.zip\n", sums.sha256).into_bytes();
        store.insert_bytes(&zip_key, zip_bytes);
        store.insert_bytes(&sha256_key, sidecar_bytes);
        Release {
            version: version.clone(),
            tag: format!("boss-v{version}"),
            commit: format!("{patch:040x}"),
            published_at: "2026-12-15T00:00:00Z".into(),
            zip_key,
            sha256_key,
            size: sums.size,
            sha256: sums.sha256,
            notes_url: format!("https://github.com/spinyfin/mono/releases/tag/boss-v{version}"),
            notes: format!("Notes for {version}\n"),
        }
    }

    #[tokio::test]
    async fn ships_a_draft_github_release_strips_claim_and_keeps_waiting_drafts_in_retention() {
        let (config, r2) = boss_config(2);
        let store = MemoryStore::default();
        let r1 = seed_release(&store, 1);
        let r2_old = seed_release(&store, 2);
        let r3 = seed_release(&store, 3);
        let existing = Manifest {
            releases: vec![r3.clone(), r2_old.clone(), r1.clone()],
            ..Manifest::empty()
        };
        store.insert_bytes(manifest::KEY, serde_json::to_vec(&existing).unwrap());

        let github = FakeGitHub::new("spinyfin/mono");
        // r1 is published (should be pruned once r4 ships because keep=2 -> keeps r4, r3);
        // r2 is still a GitHub draft (must be kept beyond keep=2 while waiting for mirror);
        // r3 is published;
        // r4 is the new GitHub draft being shipped now, carrying a draft claim in its notes.
        github.add_release(FakeGitHub::release(1, "boss-v1.0.1", "Boss 1.0.1", false, "n1"));
        github.add_release(FakeGitHub::release(2, "boss-v1.0.2", "Boss 1.0.2", true, "n2"));
        github.add_release(FakeGitHub::release(3, "boss-v1.0.3", "Boss 1.0.3", false, "n3"));
        let claim = DraftClaim {
            claimed_at: 1_800_000_000,
            scheduled_resumes: 0,
            tag: Some("boss-v1.0.4".into()),
            build_url: None,
        };
        github.add_release(FakeGitHub::release(
            4,
            "boss-v1.0.4",
            "Boss 1.0.4",
            true,
            &claim.write_into("## Changes\n\n* feature\n"),
        ));

        let runner = ShipRunner {
            github,
            commits: HashMap::from([("boss-v1.0.4".into(), "4".repeat(40))]),
        };
        let zip_file = NamedTempFile::new().unwrap();
        std::fs::write(zip_file.path(), b"signed boss 1.0.4 zip").unwrap();
        let asset = Asset {
            name: "Boss-{version}.zip".into(),
            source: zip_file.path().to_path_buf(),
        };

        let prepared = prepare_ship(&runner, &config, &r2, "boss-v1.0.4", &asset, ShipOptions::default())
            .expect("prepare ship for draft release");
        let manifest = ship_to_store(&store, &prepared).await.expect("ship to R2");

        // Newest 2 (1.0.4, 1.0.3) + older waiting draft (1.0.2). 1.0.1 is pruned.
        let versions: Vec<&str> = manifest.releases.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(versions, vec!["1.0.4", "1.0.3", "1.0.2"]);
        assert_eq!(manifest.releases[0].notes, "## Changes\n\n* feature\n");
        assert!(!manifest.releases[0].published_at.is_empty());
        // Public HEAD checked for both zip and sidecar.
        assert_eq!(store.public_heads.borrow().len(), 2);
        // Only r1's objects were pruned; r2's waiting-draft objects remain in R2.
        let mut deleted = store.deleted.borrow().clone();
        deleted.sort();
        let mut expected_deleted = vec![r1.zip_key.clone(), r1.sha256_key.clone()];
        expected_deleted.sort();
        assert_eq!(deleted, expected_deleted);
        assert!(store.objects.borrow().contains_key(&r2_old.zip_key));
        // GitHub release stays a draft: ship never publishes to GitHub.
        assert!(!runner.github.is_published(4));
    }

    #[tokio::test]
    async fn mirror_disabled_drops_older_drafts_beyond_keep() {
        let (config, r2) = boss_config(2);
        let store = MemoryStore::default();
        let r1 = seed_release(&store, 1);
        let r2_old = seed_release(&store, 2);
        let existing = Manifest {
            releases: vec![r2_old.clone(), r1.clone()],
            ..Manifest::empty()
        };
        store.insert_bytes(manifest::KEY, serde_json::to_vec(&existing).unwrap());

        let github = FakeGitHub::new("spinyfin/mono");
        github.add_release(FakeGitHub::release(1, "boss-v1.0.1", "Boss 1.0.1", true, "n1"));
        github.add_release(FakeGitHub::release(2, "boss-v1.0.2", "Boss 1.0.2", true, "n2"));
        github.add_release(FakeGitHub::release(3, "boss-v1.0.3", "Boss 1.0.3", true, "n3"));

        let runner = ShipRunner {
            github,
            commits: HashMap::from([("boss-v1.0.3".into(), "3".repeat(40))]),
        };
        let zip_file = NamedTempFile::new().unwrap();
        std::fs::write(zip_file.path(), b"signed boss 1.0.3 zip").unwrap();
        let asset = Asset {
            name: "Boss-{version}.zip".into(),
            source: zip_file.path().to_path_buf(),
        };

        let prepared = prepare_ship(
            &runner,
            &config,
            &r2,
            "boss-v1.0.3",
            &asset,
            ShipOptions {
                github_mirror_enabled: false,
            },
        )
        .expect("prepare ship");
        let manifest = ship_to_store(&store, &prepared).await.expect("ship");

        let versions: Vec<&str> = manifest.releases.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(versions, vec!["1.0.3", "1.0.2"]);
        assert!(store.deleted.borrow().contains(&r1.zip_key));
    }

    #[tokio::test]
    async fn github_list_failure_during_retention_ships_without_pruning() {
        let (config, r2) = boss_config(1);
        let store = MemoryStore::default();
        let r1 = seed_release(&store, 1);
        let existing = Manifest {
            releases: vec![r1.clone()],
            ..Manifest::empty()
        };
        store.insert_bytes(manifest::KEY, serde_json::to_vec(&existing).unwrap());

        let github = FakeGitHub::new("spinyfin/mono");
        github.add_release(FakeGitHub::release(1, "boss-v1.0.1", "Boss 1.0.1", true, "n1"));
        github.add_release(FakeGitHub::release(2, "boss-v1.0.2", "Boss 1.0.2", true, "n2"));
        // view_release uses Pages::Newest (`gh api repos/spinyfin/mono/releases -X GET -F per_page=100`),
        // whereas retention uses Pages::All (`gh api repos/spinyfin/mono/releases --paginate ...`).
        github.fail("gh api repos/spinyfin/mono/releases --paginate", 3);

        let runner = ShipRunner {
            github,
            commits: HashMap::from([("boss-v1.0.2".into(), "2".repeat(40))]),
        };
        let zip_file = NamedTempFile::new().unwrap();
        std::fs::write(zip_file.path(), b"signed boss 1.0.2 zip").unwrap();
        let asset = Asset {
            name: "Boss-{version}.zip".into(),
            source: zip_file.path().to_path_buf(),
        };

        let prepared = prepare_ship(&runner, &config, &r2, "boss-v1.0.2", &asset, ShipOptions::default())
            .expect("prepare ship succeeds despite retention list error");
        let manifest = ship_to_store(&store, &prepared).await.expect("ship succeeds");

        // Release still shipped, older entry kept, and nothing deleted.
        let versions: Vec<&str> = manifest.releases.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(versions, vec!["1.0.2", "1.0.1"]);
        assert!(store.deleted.borrow().is_empty());
        assert!(store.objects.borrow().contains_key(&r1.zip_key));
    }
}

#[cfg(test)]
#[path = "ship_tests.rs"]
mod ship_tests;
