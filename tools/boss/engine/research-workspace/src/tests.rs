use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::anyhow;
use boss_execution_contracts::{CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease};

use super::*;

#[derive(Default)]
struct FakeCube {
    next_lease: AtomicUsize,
    fail_goto: AtomicBool,
    fail_release: AtomicBool,
    /// Lease task labels and positioning calls, in order.
    calls: StdMutex<Vec<String>>,
    released: StdMutex<Vec<String>>,
}

boss_execution_contracts::stub_cube_client! { FakeCube {
    async fn ensure_repo(&self, origin: &str) -> anyhow::Result<CubeRepoHandle> {
        self.calls.lock().unwrap().push(format!("ensure:{origin}"));
        Ok(CubeRepoHandle { repo_id: format!("ensured-{origin}") })
    }
    async fn lease_workspace(
        &self,
        repo_id: &str,
        task: &str,
        _prefer: Option<&str>,
        _allow_dirty: bool,
        _exclude: &[&str],
    ) -> anyhow::Result<CubeWorkspaceLease> {
        let n = self.next_lease.fetch_add(1, Ordering::SeqCst) + 1;
        self.calls.lock().unwrap().push(format!("lease:{task}"));
        Ok(CubeWorkspaceLease {
            lease_id: format!("lease-{n}"),
            workspace_id: format!("{repo_id}-agent-{n}"),
            workspace_path: PathBuf::from(format!("/tmp/cube-ws/{n}")),
            dirty_verified: None,
        })
    }
    async fn goto_workspace(&self, workspace_path: &Path, pr: u64) -> anyhow::Result<()> {
        if self.fail_goto.load(Ordering::SeqCst) {
            return Err(anyhow!("simulated goto failure"));
        }
        self.calls.lock().unwrap().push(format!("{}:pr:{pr}", workspace_path.display()));
        Ok(())
    }
    async fn goto_workspace_revision(&self, workspace_path: &Path, sha: &str) -> anyhow::Result<()> {
        if self.fail_goto.load(Ordering::SeqCst) {
            return Err(anyhow!("simulated revision goto failure"));
        }
        self.calls.lock().unwrap().push(format!("{}:rev:{sha}", workspace_path.display()));
        Ok(())
    }
    async fn release_workspace(&self, lease_id: &str) -> anyhow::Result<()> {
        if self.fail_release.load(Ordering::SeqCst) {
            return Err(anyhow!("simulated release failure"));
        }
        self.released.lock().unwrap().push(lease_id.to_owned());
        Ok(())
    }
    async fn list_repos(&self) -> anyhow::Result<Vec<CubeRepoSummary>> {
        Ok(vec![CubeRepoSummary {
            repo_id: "mono".to_owned(),
            origin: "git@github.com:spinyfin/mono.git".to_owned(),
            main_branch: "main".to_owned(),
            workspace_root: PathBuf::from("/tmp/cube-ws"),
            workspace_prefix: "mono-agent-".to_owned(),
            source: None,
        }])
    }
} }

#[derive(Default)]
struct FakeStore {
    record: StdMutex<Option<String>>,
    workers: StdMutex<HashMap<String, String>>,
    fail_worker_leases: AtomicBool,
    fail_save: AtomicBool,
}

impl ResearchLeaseStore for FakeStore {
    fn load_record(&self) -> anyhow::Result<Option<String>> {
        Ok(self.record.lock().unwrap().clone())
    }
    fn save_record(&self, record: &str) -> anyhow::Result<()> {
        if self.fail_save.load(Ordering::SeqCst) {
            return Err(anyhow!("simulated save failure"));
        }
        *self.record.lock().unwrap() = Some(record.to_owned());
        Ok(())
    }
    fn worker_leases(&self) -> anyhow::Result<HashMap<String, String>> {
        if self.fail_worker_leases.load(Ordering::SeqCst) {
            return Err(anyhow!("simulated database failure"));
        }
        Ok(self.workers.lock().unwrap().clone())
    }
}

#[derive(Default)]
struct Fixture {
    cube: Arc<FakeCube>,
    store: FakeStore,
    lock: Mutex<()>,
}

impl Fixture {
    async fn lease(&self, repo: &str, pr: Option<u64>, revision: Option<&str>) -> Result<String, String> {
        let cube: Arc<dyn CubeClient> = self.cube.clone();
        ResearchWorkspaces::new(&cube, &self.store, &self.lock)
            .lease(Some("instance-a".to_owned()), repo, "audit", pr, revision)
            .await
            .map(|outcome| match outcome {
                ResearchWorkspaceOutcome::Leased { lease_id, repo_id, .. } => format!("{lease_id} {repo_id}"),
                other => panic!("expected Leased, got {other:?}"),
            })
    }

    async fn release(&self, caller: &str, lease_id: &str) -> Result<ResearchWorkspaceOutcome, String> {
        let cube: Arc<dyn CubeClient> = self.cube.clone();
        ResearchWorkspaces::new(&cube, &self.store, &self.lock)
            .release(Some(caller), lease_id)
            .await
    }

    fn recorded(&self) -> String {
        self.store.record.lock().unwrap().clone().unwrap_or_default()
    }

    fn released(&self) -> Vec<String> {
        self.cube.released.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn leases_resolve_the_repo_and_position_on_a_pr_or_revision() {
    let fixture = Fixture::default();
    assert_eq!(
        fixture.lease("spinyfin/mono", Some(7), None).await.unwrap(),
        "lease-1 mono"
    );
    assert_eq!(
        fixture.lease("mono", None, Some(" deadbeef ")).await.unwrap(),
        "lease-2 mono"
    );
    assert_eq!(
        *fixture.cube.calls.lock().unwrap(),
        [
            "lease:coordinator research: audit",
            "/tmp/cube-ws/1:pr:7",
            "lease:coordinator research: audit",
            "/tmp/cube-ws/2:rev:deadbeef",
        ]
    );
    assert!(fixture.released().is_empty());
}

#[tokio::test]
async fn unregistered_repositories_are_refused_without_registering_or_leasing() {
    let fixture = Fixture::default();
    for selector in ["example/new", "https://example.com/new/repo.git", "/tmp/attacker-repo"] {
        let err = fixture.lease(selector, None, None).await.unwrap_err();
        assert!(err.contains("not registered"), "{selector}: {err}");
    }
    assert!(fixture.cube.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_requests_lease_nothing() {
    let fixture = Fixture::default();
    assert!(fixture.lease(" ", None, None).await.is_err());
    assert!(fixture.lease("mono", Some(1), Some("abc")).await.is_err());
    assert!(fixture.lease("mono", None, Some(" ")).await.is_err());
    assert!(fixture.cube.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_the_owner_may_release_a_recorded_lease_once() {
    let fixture = Fixture::default();
    fixture.lease("mono", None, None).await.unwrap();
    let unowned = fixture.release("instance-a", "lease-9").await.unwrap_err();
    assert!(unowned.contains("unowned lease"), "{unowned}");
    let other = fixture.release("instance-b", "lease-1").await.unwrap_err();
    assert!(other.contains("instance-a"), "{other}");
    fixture
        .store
        .workers
        .lock()
        .unwrap()
        .insert("worker-lease".to_owned(), "execution".to_owned());
    let worker = fixture.release("instance-a", "worker-lease").await.unwrap_err();
    assert!(worker.contains("worker execution"), "{worker}");
    assert!(fixture.released().is_empty());

    fixture.release("instance-a", "lease-1").await.unwrap();
    assert!(fixture.release("instance-a", "lease-1").await.is_err());
    assert_eq!(fixture.released(), ["lease-1"]);
}

#[tokio::test]
async fn failed_positioning_releases_and_forgets_the_lease() {
    let fixture = Fixture::default();
    fixture.cube.fail_goto.store(true, Ordering::SeqCst);
    let err = fixture.lease("mono", Some(7), None).await.unwrap_err();
    assert!(err.contains("released lease lease-1"), "{err}");
    assert_eq!(fixture.released(), ["lease-1"]);
    assert_eq!(fixture.recorded(), "{}");
}

#[tokio::test]
async fn failed_cleanup_keeps_the_lease_recorded_for_a_retry() {
    let fixture = Fixture::default();
    fixture.cube.fail_goto.store(true, Ordering::SeqCst);
    fixture.cube.fail_release.store(true, Ordering::SeqCst);
    let err = fixture.lease("mono", None, Some("abc")).await.unwrap_err();
    assert!(err.contains("lease-1"), "{err}");
    assert!(err.contains("simulated release failure"), "{err}");
    assert!(fixture.recorded().contains("lease-1"));

    // A retry that also fails keeps the record.
    assert!(fixture.release("instance-a", "lease-1").await.is_err());
    assert!(fixture.recorded().contains("lease-1"));

    fixture.cube.fail_release.store(false, Ordering::SeqCst);
    fixture.release("instance-a", "lease-1").await.unwrap();
    assert_eq!(fixture.recorded(), "{}");
}

#[tokio::test]
async fn unreadable_worker_leases_neither_expose_nor_release_the_lease() {
    let fixture = Fixture::default();
    fixture.store.fail_worker_leases.store(true, Ordering::SeqCst);
    let err = fixture.lease("mono", Some(7), None).await.unwrap_err();
    assert!(err.contains("neither exposed nor released"), "{err}");
    assert!(fixture.released().is_empty());
    // Leased, but never positioned.
    assert_eq!(
        *fixture.cube.calls.lock().unwrap(),
        ["lease:coordinator research: audit"]
    );
}

#[tokio::test]
async fn a_lease_already_held_by_a_worker_is_refused_and_left_alone() {
    let fixture = Fixture::default();
    fixture
        .store
        .workers
        .lock()
        .unwrap()
        .insert("lease-1".to_owned(), "execution".to_owned());
    let err = fixture.lease("mono", None, None).await.unwrap_err();
    assert!(err.contains("worker execution"), "{err}");
    assert!(fixture.released().is_empty());
}

#[tokio::test]
async fn a_lease_that_cannot_be_recorded_is_released_or_named() {
    let fixture = Fixture::default();
    fixture.store.fail_save.store(true, Ordering::SeqCst);
    let err = fixture.lease("mono", None, None).await.unwrap_err();
    assert!(err.contains("released lease lease-1"), "{err}");
    assert_eq!(fixture.released(), ["lease-1"]);

    fixture.cube.fail_release.store(true, Ordering::SeqCst);
    let err = fixture.lease("mono", None, None).await.unwrap_err();
    assert!(err.contains("lease-2") && err.contains("not recorded"), "{err}");
}
