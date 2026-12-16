use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail, ensure};
use r2_client::{Condition, Payload, PutResult, Store};
use serde::{Deserialize, Serialize};

pub(crate) const KEY: &str = "boss/latest.json";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Release {
    pub version: String,
    pub tag: String,
    pub commit: String,
    pub published_at: String,
    pub zip_key: String,
    pub sha256_key: String,
    pub size: u64,
    pub sha256: String,
    pub notes_url: String,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub product: String,
    pub generated_at: String,
    pub releases: Vec<Release>,
}

pub(crate) fn version(value: &str) -> Result<[u64; 3]> {
    let parts: Vec<_> = value.split('.').collect();
    ensure!(
        parts.len() == 3
            && parts.iter().all(|s| !s.is_empty()
                && s.bytes().all(|b| b.is_ascii_digit())
                && (s.len() == 1 || !s.starts_with('0'))),
        "invalid release version"
    );
    Ok([parts[0].parse()?, parts[1].parse()?, parts[2].parse()?])
}

pub(crate) fn keys(version: &str, sha: &str) -> (String, String) {
    let zip = format!("boss/v{version}/{}/Boss-{version}.zip", &sha[..16]);
    let sidecar = format!("{zip}.sha256");
    (zip, sidecar)
}

impl Manifest {
    pub fn empty() -> Self {
        Self {
            schema_version: 1,
            product: "boss".into(),
            generated_at: String::new(),
            releases: vec![],
        }
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let manifest: Self = serde_json::from_slice(bytes)?;
        ensure!(
            manifest.schema_version == 1 && manifest.product == "boss",
            "unsupported R2 manifest"
        );
        let mut versions = HashSet::new();
        for release in &manifest.releases {
            version(&release.version)?;
            ensure!(versions.insert(&release.version), "duplicate manifest version");
            ensure!(
                release.sha256.len() == 64
                    && release
                        .sha256
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "invalid manifest SHA-256"
            );
            ensure!(
                (release.zip_key.clone(), release.sha256_key.clone()) == keys(&release.version, &release.sha256),
                "invalid manifest keys"
            );
            ensure!(
                release.tag == format!("boss-v{}", release.version),
                "invalid manifest tag"
            );
        }
        Ok(manifest)
    }

    pub fn latest(&self) -> Result<[u64; 3]> {
        self.releases
            .iter()
            .map(|r| version(&r.version))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max()
            .context("empty R2 manifest")
    }

    pub(super) fn check_candidate(&self, release: &Release) -> Result<bool> {
        if let Some(previous) = self.releases.iter().find(|r| r.version == release.version) {
            ensure!(
                previous.sha256 == release.sha256 && previous.size == release.size,
                "version already shipped with different bytes"
            );
            return Ok(true);
        }
        if !self.releases.is_empty() {
            ensure!(
                version(&release.version)? >= self.latest()?,
                "refusing to publish a version below the latest R2 release"
            );
        }
        Ok(false)
    }

    fn merge(
        &mut self,
        release: &Release,
        objects: &HashMap<String, u64>,
        policy: &super::retention::RetentionPolicy,
    ) -> Result<()> {
        let previous_published_at = self
            .releases
            .iter()
            .find(|r| r.version == release.version)
            .map(|r| r.published_at.clone());
        self.releases.retain(|r| {
            let intact = objects.get(&r.zip_key) == Some(&r.size) && objects.contains_key(&r.sha256_key);
            if !intact {
                eprintln!("warning: dropping unavailable R2 release {}", r.version);
            }
            intact && r.version != release.version
        });
        let mut entry = release.clone();
        if let Some(published_at) = previous_published_at.filter(|s| !s.is_empty()) {
            entry.published_at = published_at;
        }
        self.releases.push(entry);
        self.releases
            .sort_by_cached_key(|r| std::cmp::Reverse(version(&r.version).expect("validated version")));
        super::retention::apply(&mut self.releases, policy);
        self.generated_at = super::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        Ok(())
    }
}

/// Returns the committed manifest and the bucket listing it was reconciled
/// against. The bucket is listed again after every manifest read, so a release
/// a concurrent publisher committed since the last attempt is still seen as
/// available rather than dropped.
pub(super) async fn publish(
    store: &impl Store,
    release: &Release,
    policy: &super::retention::RetentionPolicy,
) -> Result<(Manifest, HashMap<String, u64>)> {
    let mut last_error = None;
    for attempt in 0..=3 {
        let previous = store.get(KEY).await?;
        let mut manifest = match &previous {
            Some(object) => Manifest::parse(&object.bytes)?,
            None => Manifest::empty(),
        };
        let listed = manifest.check_candidate(release)?;
        // Reconcile an ambiguous PUT even after the last permitted write.
        let objects = store.list(super::PREFIX).await?;
        if attempt > 0 && listed {
            return Ok((manifest, objects));
        }
        if attempt == 3 {
            let detail = last_error.map_or_else(|| "conflicting writes".to_string(), |e| format!("{e:#}"));
            bail!("R2 manifest update did not converge after three writes (last: {detail})");
        }
        manifest.merge(release, &objects, policy)?;
        let body = Payload::Bytes(serde_json::to_vec_pretty(&manifest)?);
        let condition = match &previous {
            Some(object) => Condition::Matches(&object.etag),
            None => Condition::Absent,
        };
        match store.put(KEY, &body, &body.checksums()?, condition, "no-cache").await {
            Ok(PutResult::Written) => return Ok((manifest, objects)),
            Ok(PutResult::Conflict) => {
                eprintln!("R2 manifest write conflicted; reading again");
                last_error = Some(anyhow::anyhow!("precondition failed (concurrent update)"));
            }
            Err(error) => {
                eprintln!("R2 manifest write failed ({error:#}); reading again to reconcile");
                last_error = Some(error);
            }
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::r2::retention;
    use r2_client::{Checksums, Object, ObjectHead};
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        bytes: RefCell<Option<Vec<u8>>>,
        revision: Cell<usize>,
        puts: Cell<usize>,
        mode: Cell<u8>,
        listing: RefCell<HashMap<String, u64>>,
        late: RefCell<HashMap<String, u64>>,
        deleted: RefCell<Vec<String>>,
    }
    impl Store for Fake {
        async fn get(&self, _: &str) -> Result<Option<Object>> {
            Ok(self.bytes.borrow().as_ref().map(|b| Object {
                bytes: b.clone(),
                etag: self.revision.get().to_string(),
            }))
        }
        async fn head(&self, _: &str) -> Result<ObjectHead> {
            unreachable!()
        }
        async fn list(&self, _: &str) -> Result<HashMap<String, u64>> {
            Ok(self.listing.borrow().clone())
        }
        async fn public_head(&self, _: &str, _: u64) -> Result<()> {
            unreachable!()
        }
        async fn delete(&self, key: &str) -> Result<()> {
            let current = Manifest::parse(self.bytes.borrow().as_ref().unwrap())?;
            ensure!(
                current.releases.iter().all(|r| r.zip_key != key && r.sha256_key != key),
                "deleted a listed object"
            );
            self.deleted.borrow_mut().push(key.into());
            Ok(())
        }
        async fn put(
            &self,
            _: &str,
            payload: &Payload,
            _: &Checksums,
            condition: Condition<'_>,
            cache: &str,
        ) -> Result<PutResult> {
            assert_eq!(cache, "no-cache");
            match condition {
                Condition::Absent => assert!(self.bytes.borrow().is_none()),
                Condition::Matches(etag) => assert_eq!(etag, self.revision.get().to_string()),
            }
            self.puts.set(self.puts.get() + 1);
            if self.mode.get() == 1 || self.mode.get() == 3 {
                if self.mode.get() == 1 {
                    self.mode.set(0);
                    let mut concurrent = Manifest::empty();
                    concurrent.releases.push(release(1));
                    self.bytes.replace(Some(serde_json::to_vec(&concurrent)?));
                    self.revision.set(self.revision.get() + 1);
                    let late = self.late.take();
                    self.listing.borrow_mut().extend(late);
                }
                return Ok(PutResult::Conflict);
            }
            let Payload::Bytes(bytes) = payload else { unreachable!() };
            self.bytes.replace(Some(bytes.clone()));
            self.revision.set(self.revision.get() + 1);
            if self.mode.get() == 2 {
                bail!("connection lost after commit");
            }
            Ok(PutResult::Written)
        }
    }
    fn release(patch: u64) -> Release {
        let version = format!("1.0.{patch}");
        let sha256 = Payload::Bytes(version.clone().into_bytes()).checksums().unwrap().sha256;
        let (zip_key, sha256_key) = keys(&version, &sha256);
        Release {
            version: version.clone(),
            tag: format!("boss-v{version}"),
            commit: "a".repeat(40),
            published_at: "2026-12-15T00:00:00Z".into(),
            zip_key,
            sha256_key,
            size: patch,
            sha256,
            notes_url: String::new(),
            notes: "notes".into(),
        }
    }
    fn objects(releases: &[Release]) -> HashMap<String, u64> {
        releases
            .iter()
            .flat_map(|r| [(r.zip_key.clone(), r.size), (r.sha256_key.clone(), 80)])
            .collect()
    }
    async fn run(store: &Fake, release: &Release, listed: HashMap<String, u64>) -> Result<Manifest> {
        store.listing.replace(listed);
        publish(store, release, &retention::RetentionPolicy::KeepNewestOnly { keep: 20 })
            .await
            .map(|(manifest, _)| manifest)
    }
    #[tokio::test]
    async fn rerunning_an_older_listed_release_is_not_a_downgrade() {
        let releases = [release(1), release(2)];
        let store = Fake::default();
        run(&store, &releases[0], objects(&releases)).await.unwrap();
        run(&store, &releases[1], objects(&releases)).await.unwrap();
        let manifest = run(&store, &releases[0], objects(&releases)).await.unwrap();
        assert_eq!(manifest.releases.len(), 2);
    }
    #[tokio::test]
    async fn concurrent_and_ambiguous_writes_are_reconciled() {
        let releases = [release(1), release(2)];
        for mode in [1, 2] {
            let store = Fake::default();
            store.mode.set(mode);
            // In mode 1 the competing release's objects appear only after the
            // first listing, when its manifest commit lands.
            let first_listing = if mode == 1 {
                objects(&releases[1..])
            } else {
                objects(&releases)
            };
            if mode == 1 {
                store.late.replace(objects(&releases[..1]));
            }
            let result = run(&store, &releases[1], first_listing).await.unwrap();
            assert_eq!(result.releases[0].version, "1.0.2");
            if mode == 1 {
                assert_eq!(result.releases[1].version, "1.0.1");
            }
            let writes = store.puts.get();
            store.mode.set(0);
            run(&store, &releases[1], objects(&releases)).await.unwrap();
            assert_eq!(store.puts.get(), writes + 1); // reruns repair retention too
            let mut changed = releases[1].clone();
            changed.sha256 = "0".repeat(64);
            assert!(run(&store, &changed, objects(&releases)).await.is_err());
            assert!(run(&store, &release(0), objects(&releases)).await.is_err());
        }
        let store = Fake::default();
        store.mode.set(3);
        assert!(run(&store, &releases[1], objects(&releases)).await.is_err());
        assert_eq!(store.puts.get(), 3);
    }
    #[tokio::test]
    async fn pruning_follows_manifest_commit_and_preserves_newer_and_unknown_keys() {
        let releases: Vec<_> = (1..=22).map(release).collect();
        let store = Fake::default();
        let previous = Manifest {
            releases: releases[..21].to_vec(),
            ..Manifest::empty()
        };
        store.bytes.replace(Some(serde_json::to_vec(&previous).unwrap()));
        let mut listed = objects(&releases);
        listed.insert("boss/operator-note".into(), 7);
        listed.insert(release(23).zip_key.clone(), 23);
        let manifest = run(&store, &releases[21], listed.clone()).await.unwrap();
        assert_eq!(manifest.releases.first().unwrap().version, "1.0.22");
        assert_eq!(manifest.releases.last().unwrap().version, "1.0.3");
        retention::prune(&store, &manifest, &listed).await.unwrap();
        let mut deleted = store.deleted.borrow().clone();
        deleted.sort();
        let mut expected: Vec<_> = objects(&releases[..2]).into_keys().collect();
        expected.sort();
        assert_eq!(deleted, expected);
    }
    #[tokio::test]
    async fn missing_sidecar_and_wrong_zip_size_are_removed_before_retention() {
        let releases = [release(1), release(2), release(3)];
        let store = Fake::default();
        let previous = Manifest {
            releases: releases[..2].to_vec(),
            ..Manifest::empty()
        };
        store.bytes.replace(Some(serde_json::to_vec(&previous).unwrap()));
        let mut listed = objects(&releases);
        listed.remove(&releases[0].sha256_key);
        listed.insert(releases[1].zip_key.clone(), 1000);
        let manifest = run(&store, &releases[2], listed).await.unwrap();
        assert_eq!(
            manifest.releases.iter().map(|r| r.version.as_str()).collect::<Vec<_>>(),
            ["1.0.3"]
        );
    }
}
