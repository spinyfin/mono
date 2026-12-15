use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use boss_github::pr_files::{PrComparisonRevision, PrFileInventoryEntry};
use boss_http_retry::RetryPolicy;
use boss_protocol::{PrDiffFileStatus, PrDiffPatchOmissionReason};
use tokio::sync::{Barrier, Notify};

use super::*;

pub(super) const PR_URL: &str = "https://github.com/spinyfin/mono/pull/42";
pub(super) const SAMPLE_PATCH: &str = "@@ -1,2 +1,3 @@\n line1\n-old\n+new\n+added";

pub(super) fn sample_meta(base_sha: &str, head_sha: &str, changed_files: u64) -> PrComparisonRevision {
    PrComparisonRevision {
        base_sha: base_sha.to_owned(),
        head_sha: head_sha.to_owned(),
        changed_files,
    }
}

pub(super) fn sample_file(path: &str, patch: Option<&str>, additions: u64, deletions: u64) -> PrFileInventoryEntry {
    PrFileInventoryEntry::builder()
        .filename(path)
        .status("modified")
        .additions(additions)
        .deletions(deletions)
        .maybe_patch(patch)
        .build()
}

struct FakeState {
    metadata_script: VecDeque<Result<PrComparisonRevision, PrDiffApiError>>,
    files_script: VecDeque<Result<Vec<PrFileInventoryEntry>, PrDiffApiError>>,
    default_metadata: PrComparisonRevision,
    default_files: Vec<PrFileInventoryEntry>,
}

pub(super) struct FakeSource {
    state: Mutex<FakeState>,
    metadata_calls: AtomicUsize,
    files_calls: AtomicUsize,
    files_gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

impl FakeSource {
    pub(super) fn new(meta: PrComparisonRevision, files: Vec<PrFileInventoryEntry>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeState {
                metadata_script: VecDeque::new(),
                files_script: VecDeque::new(),
                default_metadata: meta,
                default_files: files,
            }),
            metadata_calls: AtomicUsize::new(0),
            files_calls: AtomicUsize::new(0),
            files_gate: Mutex::new(None),
        })
    }

    fn set_state(&self, meta: PrComparisonRevision, files: Vec<PrFileInventoryEntry>) {
        let mut state = self.state.lock().unwrap();
        state.default_metadata = meta;
        state.default_files = files;
    }

    fn push_metadata(&self, item: Result<PrComparisonRevision, PrDiffApiError>) {
        self.state.lock().unwrap().metadata_script.push_back(item);
    }

    pub(super) fn push_files(&self, item: Result<Vec<PrFileInventoryEntry>, PrDiffApiError>) {
        self.state.lock().unwrap().files_script.push_back(item);
    }

    fn metadata_calls(&self) -> usize {
        self.metadata_calls.load(Ordering::SeqCst)
    }

    pub(super) fn files_calls(&self) -> usize {
        self.files_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PrDiffSource for FakeSource {
    async fn fetch_metadata(&self, _pr: &CanonicalPrId) -> Result<PrComparisonRevision, PrDiffApiError> {
        self.metadata_calls.fetch_add(1, Ordering::SeqCst);
        let mut state = self.state.lock().unwrap();
        if let Some(next) = state.metadata_script.pop_front() {
            return next;
        }
        Ok(state.default_metadata.clone())
    }

    async fn fetch_files(
        &self,
        _pr: &CanonicalPrId,
        revision: &PrComparisonRevision,
    ) -> Result<Vec<PrFileInventoryEntry>, PrDiffApiError> {
        self.files_calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.files_gate.lock().unwrap().clone();
        if let Some((entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(next) = state.files_script.pop_front() {
            return next.map(|files| bind_fixture(files, &revision.head_sha));
        }
        Ok(bind_fixture(state.default_files.clone(), &revision.head_sha))
    }
}

#[tokio::test]
async fn cache_reuse_avoids_refetching_patches_for_unchanged_pr() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("src/lib.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let service = PrDiffService::with_source(source.clone());

    let first = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert_eq!(first.base_sha, "base1");
    assert_eq!(first.head_sha, "head1");
    assert_eq!(first.files.len(), 1);
    assert_eq!(first.files[0].patch.as_deref(), Some(SAMPLE_PATCH));
    assert_eq!(source.files_calls(), 1);
    assert_eq!(source.metadata_calls(), 2); // pre + post consistency check

    // Reopening unchanged PR checks metadata once and serves cached patches without refetching files.
    let second = service
        .get_pr_diff("https://github.com/SpinyFin/Mono/pull/42", false)
        .await
        .unwrap();
    assert_eq!(second, first);
    assert_eq!(source.files_calls(), 1);
    assert_eq!(source.metadata_calls(), 3);
}

#[tokio::test]
async fn head_change_invalidates_cache_and_refetches() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("src/a.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let service = PrDiffService::with_source(source.clone());

    let first = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert_eq!(first.head_sha, "head1");
    assert_eq!(source.files_calls(), 1);

    source.set_state(
        sample_meta("base1", "head2", 1),
        vec![sample_file("src/b.rs", Some("@@ -0,0 +1,1 @@\n+hello"), 1, 0)],
    );

    let second = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert_eq!(second.head_sha, "head2");
    assert_eq!(second.files[0].path, "src/b.rs");
    assert_eq!(source.files_calls(), 2);
}

#[tokio::test]
async fn base_movement_with_same_head_invalidates_cache_and_refetches() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("src/a.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let service = PrDiffService::with_source(source.clone());

    let first = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert_eq!(first.base_sha, "base1");
    assert_eq!(source.files_calls(), 1);

    // Base branch moved while head SHA remained identical.
    source.set_state(
        sample_meta("base2", "head1", 1),
        vec![sample_file("src/a.rs", Some("@@ -1,1 +1,2 @@\n keep\n+extra"), 1, 0)],
    );

    let second = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert_eq!(second.base_sha, "base2");
    assert_eq!(second.head_sha, "head1");
    assert_eq!(source.files_calls(), 2);
}

#[tokio::test]
async fn concurrent_head_change_retries_and_converges_without_mislabeling() {
    let source = FakeSource::new(sample_meta("base1", "head2", 1), vec![]);
    // Pre-fetch observes head1, post-fetch observes head2, retry observes head2 consistently.
    source.push_metadata(Ok(sample_meta("base1", "head1", 1)));
    source.push_metadata(Ok(sample_meta("base1", "head2", 1)));
    source.push_metadata(Ok(sample_meta("base1", "head2", 1)));
    source.push_files(Ok(vec![sample_file("stale.rs", Some(SAMPLE_PATCH), 2, 1)]));
    source.push_files(Ok(vec![sample_file("fresh.rs", Some("@@ -0,0 +1,1 @@\n+ok"), 1, 0)]));

    let service = PrDiffService::with_config(
        source.clone(),
        DEFAULT_MAX_ENTRIES,
        DEFAULT_MAX_BYTES,
        DEFAULT_MAX_PATCH_BYTES,
        RetryPolicy::new(3, Duration::from_millis(100), Duration::from_millis(100)),
    );
    let started = tokio::time::Instant::now();
    let diff = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(75));
    assert_eq!(diff.head_sha, "head2");
    assert_eq!(diff.files[0].path, "fresh.rs");
    assert_eq!(source.files_calls(), 2);
}

#[tokio::test]
async fn persistent_concurrent_head_change_returns_explicit_error() {
    let source = FakeSource::new(sample_meta("base1", "head3", 1), vec![]);
    source.push_metadata(Ok(sample_meta("base1", "head1", 1)));
    source.push_metadata(Ok(sample_meta("base1", "head2", 1)));
    source.push_metadata(Ok(sample_meta("base1", "head3", 1)));
    source.push_files(Ok(vec![sample_file("a.rs", Some(SAMPLE_PATCH), 2, 1)]));
    source.push_files(Ok(vec![sample_file("b.rs", Some(SAMPLE_PATCH), 2, 1)]));

    let service = PrDiffService::with_source(source);
    let err = service.get_pr_diff(PR_URL, false).await.unwrap_err();
    assert!(matches!(err, PrDiffError::ConcurrentChange { .. }), "got: {err:?}");
}

#[tokio::test]
async fn explicit_refresh_bypasses_cache() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("src/lib.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let service = PrDiffService::with_source(source.clone());

    let _ = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert_eq!(source.files_calls(), 1);

    let _ = service.get_pr_diff(PR_URL, true).await.unwrap();
    assert_eq!(source.files_calls(), 2);
}

#[tokio::test]
async fn failed_refresh_preserves_cached_snapshot() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("src/lib.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let service = PrDiffService::with_source(source.clone());
    let original = service.get_pr_diff(PR_URL, false).await.unwrap();
    source.push_files(Err(PrDiffApiError::new(
        PrDiffApiErrorKind::RateLimited,
        "quota exhausted",
    )));
    assert!(matches!(
        service.get_pr_diff(PR_URL, true).await,
        Err(PrDiffError::RateLimited(_))
    ));
    let calls = source.files_calls();
    assert_eq!(service.get_pr_diff(PR_URL, false).await.unwrap(), original);
    assert_eq!(source.files_calls(), calls);
}

#[tokio::test]
async fn cancelled_leader_promotes_waiter() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("src/lib.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *source.files_gate.lock().unwrap() = Some((entered.clone(), release.clone()));
    let service = Arc::new(PrDiffService::with_source(source.clone()));
    let leader_service = service.clone();
    let leader = tokio::spawn(async move { leader_service.get_pr_diff(PR_URL, false).await });
    entered.notified().await;
    // Poll the waiter into the pending flight before aborting its leader.
    let waiter = service.get_pr_diff(PR_URL, false);
    tokio::pin!(waiter);
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(waiter.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    leader.abort();
    assert!(leader.await.unwrap_err().is_cancelled());
    release.notify_one();
    let diff = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(diff.head_sha, "head1");
    assert_eq!(diff.files[0].patch.as_deref(), Some(SAMPLE_PATCH));
    assert_eq!(source.files_calls(), 2);
}

#[tokio::test]
async fn concurrent_reads_coalesce_into_single_flight() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("src/lib.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *source.files_gate.lock().unwrap() = Some((entered.clone(), release.clone()));

    let service = Arc::new(PrDiffService::with_source(source.clone()));
    let barrier = Arc::new(Barrier::new(3));

    let s1 = service.clone();
    let b1 = barrier.clone();
    let t1 = tokio::spawn(async move {
        b1.wait().await;
        s1.get_pr_diff(PR_URL, false).await
    });

    let s2 = service.clone();
    let b2 = barrier.clone();
    let t2 = tokio::spawn(async move {
        b2.wait().await;
        s2.get_pr_diff(PR_URL, false).await
    });

    barrier.wait().await;
    entered.notified().await;
    // Give the second task a moment to attach to the in-flight slot.
    tokio::task::yield_now().await;
    release.notify_waiters();

    let (r1, r2) = tokio::join!(t1, t2);
    let d1 = r1.unwrap().unwrap();
    let d2 = r2.unwrap().unwrap();
    assert_eq!(d1, d2);
    assert_eq!(source.files_calls(), 1);
}

#[tokio::test]
async fn github_traffic_paused_rejects_without_upstream_calls() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("src/lib.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let service = PrDiffService::with_source(source.clone());

    let err =
        boss_github::with_github_traffic_enabled_for_test(false, async { service.get_pr_diff(PR_URL, false).await })
            .await
            .unwrap_err();

    assert_eq!(err, PrDiffError::TrafficPaused);
    assert_eq!(source.metadata_calls(), 0);
    assert_eq!(source.files_calls(), 0);
}

#[tokio::test]
async fn rate_limit_error_fails_fast_without_retrying() {
    let source = FakeSource::new(sample_meta("base1", "head1", 1), vec![]);
    source.push_metadata(Err(PrDiffApiError::new(
        PrDiffApiErrorKind::RateLimited,
        "API rate limit exceeded",
    )));
    let service = PrDiffService::with_source(source.clone());

    let err = service.get_pr_diff(PR_URL, false).await.unwrap_err();
    assert!(matches!(err, PrDiffError::RateLimited(_)), "got: {err:?}");
    assert_eq!(source.metadata_calls(), 1);
}

#[tokio::test]
async fn transient_network_errors_retry_and_recover_or_fail_explicitly() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("src/lib.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    source.push_metadata(Err(PrDiffApiError::new(
        PrDiffApiErrorKind::Unreachable,
        "connection reset",
    )));
    source.push_metadata(Ok(sample_meta("base1", "head1", 1)));
    let service = PrDiffService::with_source(source.clone());

    let ok = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert_eq!(ok.files.len(), 1);
    assert_eq!(source.metadata_calls(), 3); // 1 failed + 1 succeeded pre + 1 post

    // Exhaust all retries -> explicit Upstream error, never an empty diff.
    let failing_source = FakeSource::new(sample_meta("base1", "head1", 1), vec![]);
    for _ in 0..3 {
        failing_source.push_metadata(Err(PrDiffApiError::new(
            PrDiffApiErrorKind::Unreachable,
            "network down",
        )));
    }
    let failing_service = PrDiffService::with_source(failing_source.clone());
    let err = failing_service.get_pr_diff(PR_URL, false).await.unwrap_err();
    assert!(matches!(err, PrDiffError::Upstream(_)), "got: {err:?}");
    assert_eq!(failing_source.metadata_calls(), 3);
}

#[tokio::test]
async fn classifies_binary_oversized_truncated_and_renamed_files() {
    let entries = vec![
        // Binary file: 0/0 with no patch
        PrFileInventoryEntry::builder()
            .filename("assets/logo.png")
            .status("added")
            .additions(0)
            .deletions(0)
            .build(),
        // Oversized by GitHub API (omitted patch with non-zero line counts)
        PrFileInventoryEntry::builder()
            .filename("generated/huge.json")
            .status("modified")
            .additions(5000)
            .deletions(10)
            .build(),
        // Oversized by Boss per-file cap
        PrFileInventoryEntry::builder()
            .filename("src/over_cap.rs")
            .status("added")
            .additions(1)
            .deletions(0)
            .patch(format!("@@ -0,0 +1,1 @@\n+{}", "x".repeat(200)))
            .build(),
        // Truncated / malformed patch (hunk says 2 new lines, only 1 present)
        PrFileInventoryEntry::builder()
            .filename("src/truncated.rs")
            .status("modified")
            .additions(2)
            .deletions(1)
            .patch("@@ -1,1 +1,2 @@\n-old\n+only_one")
            .build(),
        // Renamed with edits
        PrFileInventoryEntry::builder()
            .filename("src/new_name.rs")
            .previous_filename("src/old_name.rs")
            .status("renamed")
            .additions(1)
            .deletions(1)
            .patch("@@ -1,1 +1,1 @@\n-a\n+b")
            .build(),
        // Patchless rename: content type cannot be inferred from line counts.
        PrFileInventoryEntry::builder()
            .filename("src/moved.rs")
            .previous_filename("src/orig.rs")
            .status("renamed")
            .additions(0)
            .deletions(0)
            .build(),
        // Deleted text file
        PrFileInventoryEntry::builder()
            .filename("src/deleted.rs")
            .status("removed")
            .additions(0)
            .deletions(1)
            .patch("@@ -1,1 +0,0 @@\n-gone")
            .build(),
    ];

    let source = FakeSource::new(sample_meta("base1", "head1", entries.len() as u64), entries);
    let service = PrDiffService::with_config(
        source,
        DEFAULT_MAX_ENTRIES,
        DEFAULT_MAX_BYTES,
        128, // small per-file patch cap for testing
        RetryPolicy::new(1, Duration::ZERO, Duration::ZERO),
    );

    let diff = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert_eq!(diff.files.len(), 7);

    assert_eq!(diff.files[0].status, PrDiffFileStatus::Added);
    assert_eq!(diff.files[0].patch, None);
    assert_eq!(
        diff.files[0].omission_reason,
        Some(PrDiffPatchOmissionReason::NoTextPatch)
    );

    assert_eq!(diff.files[1].status, PrDiffFileStatus::Modified);
    assert_eq!(diff.files[1].patch, None);
    assert_eq!(
        diff.files[1].omission_reason,
        Some(PrDiffPatchOmissionReason::Oversized)
    );

    assert_eq!(diff.files[2].patch, None);
    assert_eq!(
        diff.files[2].omission_reason,
        Some(PrDiffPatchOmissionReason::Oversized)
    );

    assert_eq!(diff.files[3].patch, None);
    assert_eq!(
        diff.files[3].omission_reason,
        Some(PrDiffPatchOmissionReason::Incomplete)
    );

    assert_eq!(diff.files[4].status, PrDiffFileStatus::Renamed);
    assert_eq!(diff.files[4].previous_path.as_deref(), Some("src/old_name.rs"));
    assert_eq!(diff.files[4].patch.as_deref(), Some("@@ -1,1 +1,1 @@\n-a\n+b"));
    assert_eq!(diff.files[4].omission_reason, None);

    assert_eq!(diff.files[5].status, PrDiffFileStatus::Renamed);
    assert_eq!(diff.files[5].previous_path.as_deref(), Some("src/orig.rs"));
    assert_eq!(diff.files[5].patch, None);
    assert_eq!(
        diff.files[5].omission_reason,
        Some(PrDiffPatchOmissionReason::NoTextPatch)
    );

    assert_eq!(diff.files[6].status, PrDiffFileStatus::Deleted);
    assert_eq!(diff.files[6].patch.as_deref(), Some("@@ -1,1 +0,0 @@\n-gone"));
    assert_eq!(diff.files[6].omission_reason, None);
}

#[tokio::test]
async fn empty_diff_returns_empty_files_with_zero_content_requests() {
    let source = FakeSource::new(sample_meta("base1", "head1", 0), vec![]);
    let service = PrDiffService::with_source(source.clone());

    let diff = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert!(diff.files.is_empty());
    assert_eq!(source.files_calls(), 0);
    assert_eq!(source.metadata_calls(), 1);
}

#[tokio::test]
async fn incomplete_file_coverage_fails_explicitly() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 3),
        vec![sample_file("src/a.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let service = PrDiffService::with_source(source);

    let err = service.get_pr_diff(PR_URL, false).await.unwrap_err();
    assert_eq!(
        err,
        PrDiffError::IncompleteCoverage {
            pr_url: PR_URL.to_owned(),
            expected: 3,
            actual: 1,
        }
    );
}

#[tokio::test]
async fn rejects_non_canonical_pr_urls() {
    let source = FakeSource::new(sample_meta("base1", "head1", 0), vec![]);
    let service = PrDiffService::with_source(source.clone());

    for bad in [
        "",
        "spinyfin/mono#42",
        "https://github.com/spinyfin/mono/pull/42/files",
        "https://github.com/spinyfin/mono/pull/42?w=1",
        "https://gitlab.com/spinyfin/mono/pull/42",
    ] {
        let err = service.get_pr_diff(bad, false).await.unwrap_err();
        assert!(matches!(err, PrDiffError::InvalidPrUrl(_)), "for {bad:?}, got {err:?}");
    }
    assert_eq!(source.metadata_calls(), 0);
}

#[test]
fn cache_evicts_lru_entries_by_count_and_bytes() {
    let mut cache = cache::PrDiffCache::new(2, 1024 * 1024);
    let mk = |n: u64| {
        PrDiffView::builder()
            .pr_url(format!("https://github.com/spinyfin/mono/pull/{n}"))
            .base_sha("base")
            .head_sha("head")
            .fetched_at("1")
            .build()
    };

    cache.insert(mk(1));
    cache.insert(mk(2));
    assert_eq!(cache.len(), 2);
    // Touch PR #1 so PR #2 becomes least recently used.
    assert!(
        cache
            .get("https://github.com/spinyfin/mono/pull/1", "head", "base")
            .is_some()
    );
    cache.insert(mk(3));
    assert_eq!(cache.len(), 2);
    assert!(
        cache
            .get("https://github.com/spinyfin/mono/pull/2", "head", "base")
            .is_none()
    );
    assert!(
        cache
            .get("https://github.com/spinyfin/mono/pull/1", "head", "base")
            .is_some()
    );
    assert!(
        cache
            .get("https://github.com/spinyfin/mono/pull/3", "head", "base")
            .is_some()
    );

    // Byte bound: entry larger than max_bytes is not cached and does not corrupt total_bytes.
    let mut tiny_cache = cache::PrDiffCache::new(4, 10);
    tiny_cache.insert(mk(1));
    assert_eq!(tiny_cache.len(), 0);
    assert_eq!(tiny_cache.total_bytes(), 0);
}

fn bind_fixture(mut files: Vec<PrFileInventoryEntry>, head: &str) -> Vec<PrFileInventoryEntry> {
    for file in &mut files {
        if file.contents_ref.is_none() {
            file.contents_ref = Some(head.to_owned());
        }
    }
    files
}
