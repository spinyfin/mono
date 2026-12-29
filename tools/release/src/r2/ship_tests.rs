use super::*;
use crate::fake_github::{FakeGitHub, ok};
use crate::r2::{manifest::Manifest, test_store::FakeStore};
use crate::{Command, CommandOutput, RunnerError};

struct GitHub(FakeGitHub);
impl CommandRunner for GitHub {}

impl release_process::CommandRunner for GitHub {
    fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError> {
        if command.program == "git" {
            return ok(&"a".repeat(40));
        }
        self.0.run(command)
    }
}
fn fixture(draft: bool) -> (GitHub, ReleaseConfig, tempfile::TempDir, Asset) {
    let config = ReleaseConfig::parse(include_str!("../../../boss/release.toml")).unwrap();
    let github = FakeGitHub::new(&config.repo);
    github.add_release(FakeGitHub::release(1, "boss-v1.0.2", "Boss", draft, "release notes"));
    github.add_verified_asset(1, "Boss-1.0.2.zip", b"signed zip");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("signed.zip");
    std::fs::write(&path, b"signed zip").unwrap();
    (
        GitHub(github),
        config,
        dir,
        Asset {
            name: "Boss-{version}.zip".into(),
            source: path,
        },
    )
}
async fn run(github: &GitHub, config: &ReleaseConfig, asset: &Asset, store: &FakeStore) -> Result<()> {
    ship_with_store(github, config, "boss-v1.0.2", asset, config.r2.as_ref().unwrap(), store).await
}
#[tokio::test]
async fn ships_drafts_and_refuses_mismatched_published_github_digests_before_r2_writes() {
    let (github, config, _dir, asset) = fixture(true);
    let store = FakeStore::default();
    run(&github, &config, &asset, &store).await.unwrap();
    assert!(store.manifest_written());

    let (github, config, _dir, asset) = fixture(false);
    github.0.add_verified_asset(1, "Boss-1.0.2.zip", b"other zip!");
    let store = FakeStore::default();
    let error = run(&github, &config, &asset, &store).await.unwrap_err().to_string();
    assert!(error.contains("sha256"), "{error}");
    assert!(store.events.borrow().is_empty());
}
#[tokio::test(start_paused = true)]
async fn failed_upload_verification_or_public_access_never_publishes_manifest() {
    for fail in ["put", "verify", "public"] {
        let (github, config, _dir, asset) = fixture(false);
        let store = FakeStore {
            fail: Some(fail),
            ..Default::default()
        };
        assert!(run(&github, &config, &asset, &store).await.is_err());
        assert!(!store.manifest_written(), "{fail}");
    }
}
#[tokio::test]
async fn publishes_only_after_both_public_objects_verify_and_prune_failure_is_warning() {
    let (github, config, _dir, asset) = fixture(false);
    let store = FakeStore {
        fail: Some("delete"),
        ..Default::default()
    };
    let (old, _) = manifest::keys("1.0.1", &"a".repeat(64));
    store.objects.borrow_mut().insert(old.clone(), vec![1]);
    run(&github, &config, &asset, &store).await.unwrap();
    let objects = store.objects.borrow();
    let manifest = Manifest::parse(&objects[manifest::KEY]).unwrap();
    let release = &manifest.releases[0];
    assert_eq!(objects[&release.zip_key], b"signed zip");
    assert!(objects.contains_key(&release.sha256_key));
    let events = store.events.borrow();
    let commit = events.iter().position(|e| e == "put boss/latest.json").unwrap();
    for key in [&release.zip_key, &release.sha256_key] {
        assert!(events.iter().position(|e| e == &format!("public {key}")).unwrap() < commit);
    }
    assert!(events.iter().position(|e| e == &format!("delete {old}")).unwrap() > commit);
}
#[tokio::test]
async fn stale_unlisted_retry_is_rejected_before_uploading() {
    let (github, config, _dir, asset) = fixture(false);
    let store = FakeStore::default();
    run(&github, &config, &asset, &store).await.unwrap();
    let mut manifest = Manifest::parse(&store.objects.borrow()[manifest::KEY]).unwrap();
    let release = &mut manifest.releases[0];
    release.version = "1.0.3".into();
    release.tag = "boss-v1.0.3".into();
    (release.zip_key, release.sha256_key) = manifest::keys(&release.version, &release.sha256);
    store
        .objects
        .borrow_mut()
        .insert(manifest::KEY.into(), serde_json::to_vec(&manifest).unwrap());
    store.events.borrow_mut().clear();
    let error = run(&github, &config, &asset, &store).await.unwrap_err();
    assert!(error.to_string().contains("below the latest"));
    assert!(!store.events.borrow().iter().any(|e| e.starts_with("put ")));
}
#[tokio::test(start_paused = true)]
async fn whole_mirror_deadline_bounds_a_hanging_store() {
    let (github, config, _dir, asset) = fixture(false);
    let store = FakeStore {
        fail: Some("hang"),
        ..Default::default()
    };
    let start = tokio::time::Instant::now();
    let error = run(&github, &config, &asset, &store).await.unwrap_err();
    assert!(error.to_string().contains("overall deadline"));
    assert_eq!(start.elapsed(), std::time::Duration::from_secs(600));
    assert!(!store.manifest_written());
}

#[tokio::test(start_paused = true)]
async fn retries_share_one_deadline_instead_of_resetting_it() {
    let (github, config, _dir, asset) = fixture(false);
    let store = FakeStore {
        fail: Some("slow_put"),
        ..Default::default()
    };
    let start = tokio::time::Instant::now();
    let error = run(&github, &config, &asset, &store).await.unwrap_err();
    assert!(error.to_string().contains("overall deadline"));
    assert_eq!(start.elapsed(), std::time::Duration::from_secs(600));
    assert_eq!(
        store.events.borrow().iter().filter(|e| e.starts_with("put ")).count(),
        3
    );
    assert!(!store.manifest_written());
}
