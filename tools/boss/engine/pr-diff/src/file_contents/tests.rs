use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};

use boss_protocol::{PrDiffFile, PrDiffFileStatus, PrDiffView};

use super::*;
use crate::PrDiffApiErrorKind;

const URL: &str = "https://github.com/spinyfin/mono/pull/42";

struct BlockingRead {
    permits: tokio::sync::Semaphore,
    started: tokio::sync::Notify,
}

#[derive(Default)]
struct Source {
    files: Mutex<HashMap<(String, String), Vec<u8>>>,
    reads: Mutex<Vec<(String, String)>>,
    merges: AtomicUsize,
    failures: Mutex<VecDeque<PrDiffApiErrorKind>>,
    gate: Mutex<Option<Arc<BlockingRead>>>,
}

#[async_trait]
impl PrFileSource for Source {
    async fn fetch_file(&self, _: &CanonicalPrId, path: &str, commit: &str) -> Result<Option<Vec<u8>>, PrDiffApiError> {
        let key = (commit.to_owned(), path.to_owned());
        self.reads.lock().unwrap().push(key.clone());
        let gate = self.gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.started.notify_one();
            gate.permits.acquire().await.unwrap().forget();
        }
        tokio::task::yield_now().await;
        if let Some(kind) = self.failures.lock().unwrap().pop_front() {
            return Err(PrDiffApiError::new(kind, "injected failure"));
        }
        Ok(self.files.lock().unwrap().get(&key).cloned())
    }
}

#[async_trait]
impl PrContentsSource for Source {
    async fn merge_base(&self, _: &CanonicalPrId, base: &str, head: &str) -> Result<String, PrDiffApiError> {
        assert_eq!(base, "base-tip");
        assert_eq!(head, "head");
        self.merges.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        Ok("merge-base".into())
    }
}

fn query(sides: PrFileContentsSides) -> PrFileContentsQuery {
    PrFileContentsQuery {
        pr_url: URL.into(),
        base_sha: "base-tip".into(),
        head_sha: "head".into(),
        path: "new.rs".into(),
        sides,
    }
}

fn fixture() -> (Arc<PrFileContentsService>, Arc<Source>) {
    let diff = Arc::new(PrDiffService::with_source(Arc::new(crate::GhPrDiffSource)));
    diff.cache.lock().unwrap().insert(
        PrDiffView::builder()
            .pr_url(URL)
            .base_sha("base-tip")
            .head_sha("head")
            .fetched_at("now")
            .files(vec![
                PrDiffFile::builder()
                    .path("new.rs")
                    .previous_path("old.rs")
                    .status(PrDiffFileStatus::Renamed)
                    .additions(1)
                    .deletions(1)
                    .build(),
                PrDiffFile::builder()
                    .path("second.rs")
                    .status(PrDiffFileStatus::Modified)
                    .additions(1)
                    .deletions(1)
                    .build(),
            ])
            .build(),
    );
    let source = Arc::new(Source::default());
    source.files.lock().unwrap().extend([
        (
            ("merge-base".into(), "old.rs".into()),
            b"old\r\nwithout final newline".to_vec(),
        ),
        (("head".into(), "new.rs".into()), b"new\n".to_vec()),
        (("base-tip".into(), "old.rs".into()), b"wrong base tip".to_vec()),
    ]);
    (
        Arc::new(PrFileContentsService::with_source(diff, source.clone())),
        source,
    )
}

fn text(s: &str) -> PrFileContent {
    PrFileContent::Text { text: s.into() }
}

#[tokio::test]
async fn old_uses_merge_base_and_previous_path_and_only_fetches_requested_side() {
    let (service, source) = fixture();
    let reply = service.get(&query(PrFileContentsSides::Old)).await.unwrap();
    assert_eq!(reply.old, Some(text("old\r\nwithout final newline")));
    assert_eq!(reply.new, None);
    assert_eq!(reply.merge_base_sha.as_deref(), Some("merge-base"));
    assert_eq!(*source.reads.lock().unwrap(), [("merge-base".into(), "old.rs".into())]);
    let reply = service.get(&query(PrFileContentsSides::Both)).await.unwrap();
    assert_eq!(reply.new, Some(text("new\n")));
    assert_eq!(source.reads.lock().unwrap().len(), 2);
    assert_eq!(source.merges.load(Ordering::SeqCst), 1);
    service.get(&query(PrFileContentsSides::Both)).await.unwrap();
    assert_eq!(source.reads.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn new_only_skips_merge_base_and_uses_head() {
    let (service, source) = fixture();
    let reply = service.get(&query(PrFileContentsSides::New)).await.unwrap();
    assert_eq!(reply.old, None);
    assert_eq!(reply.merge_base_sha, None);
    assert_eq!(reply.new, Some(text("new\n")));
    assert_eq!(source.merges.load(Ordering::SeqCst), 0);
    assert_eq!(*source.reads.lock().unwrap(), [("head".into(), "new.rs".into())]);
}

#[tokio::test]
async fn overlapping_sides_and_files_share_flights_and_merge_base() {
    let (service, source) = fixture();
    let old = query(PrFileContentsSides::Old);
    let both = query(PrFileContentsSides::Both);
    let mut other = old.clone();
    other.path = "second.rs".into();
    let (a, b, c) = tokio::join!(service.get(&old), service.get(&both), service.get(&other));
    assert_eq!(a.unwrap().old, b.unwrap().old);
    assert_eq!(
        c.unwrap().old,
        Some(PrFileContent::Missing {
            reason: PrFileContentMissingReason::Absent
        })
    );
    assert_eq!(source.merges.load(Ordering::SeqCst), 1);
    assert_eq!(source.reads.lock().unwrap().len(), 3);
}

#[test]
fn omissions_preserve_absence_binary_size_and_empty_text() {
    use PrFileContentMissingReason::*;
    for (bytes, reason) in [
        (None, Absent),
        (Some(vec![0xff]), NotText),
        (Some(b"a\0b".to_vec()), NotText),
        (Some(vec![b'a'; 5]), TooLarge),
    ] {
        assert_eq!(classify_content(bytes, 4), PrFileContent::Missing { reason });
    }
    assert_eq!(classify_content(Some(vec![]), 4), text(""));
    assert_eq!(classify_content(Some("éé".as_bytes().to_vec()), 4), text("éé"));
}

#[tokio::test]
async fn negative_results_are_cached_and_transport_errors_are_not() {
    let (service, source) = fixture();
    source.files.lock().unwrap().clear();
    source
        .failures
        .lock()
        .unwrap()
        .push_back(PrDiffApiErrorKind::RateLimited);
    assert!(matches!(
        service.get(&query(PrFileContentsSides::New)).await,
        Err(PrDiffError::RateLimited(_))
    ));
    assert_eq!(source.reads.lock().unwrap().len(), 1);
    let reply = service.get(&query(PrFileContentsSides::New)).await.unwrap();
    assert_eq!(
        reply.new,
        Some(PrFileContent::Missing {
            reason: PrFileContentMissingReason::Absent
        })
    );
    service.get(&query(PrFileContentsSides::New)).await.unwrap();
    assert_eq!(source.reads.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn retries_transient_errors_and_honors_pause_even_with_cached_contents() {
    let (service, source) = fixture();
    source
        .failures
        .lock()
        .unwrap()
        .push_back(PrDiffApiErrorKind::Unreachable);
    service.get(&query(PrFileContentsSides::Both)).await.unwrap();
    assert_eq!(source.reads.lock().unwrap().len(), 3);
    let paused =
        boss_github::with_github_traffic_enabled_for_test(false, service.get(&query(PrFileContentsSides::Both))).await;
    assert_eq!(paused, Err(PrDiffError::TrafficPaused));
    assert_eq!(source.reads.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn unknown_file_or_changed_snapshot_is_rejected_without_github_calls() {
    let (service, source) = fixture();
    let mut q = query(PrFileContentsSides::Both);
    q.path = "unlisted.rs".into();
    assert!(service.get(&q).await.is_err());
    q.path = "new.rs".into();
    q.base_sha = "moved-base".into();
    assert!(service.get(&q).await.is_err());
    q.base_sha = "base-tip".into();
    q.head_sha = "pushed-head".into();
    assert!(service.get(&q).await.is_err());
    assert!(source.reads.lock().unwrap().is_empty());
    assert_eq!(source.merges.load(Ordering::SeqCst), 0);
    // A stale reader cannot invalidate a newer retained snapshot.
    service.get(&query(PrFileContentsSides::New)).await.unwrap();
}

#[tokio::test]
async fn cancelled_leader_releases_waiters() {
    let (service, source) = fixture();
    let gate = Arc::new(BlockingRead {
        permits: tokio::sync::Semaphore::new(0),
        started: tokio::sync::Notify::new(),
    });
    *source.gate.lock().unwrap() = Some(gate.clone());
    let task_service = service.clone();
    let leader = tokio::spawn(async move { task_service.get(&query(PrFileContentsSides::New)).await });
    gate.started.notified().await;
    let task_service = service.clone();
    let waiter = tokio::spawn(async move { task_service.get(&query(PrFileContentsSides::New)).await });
    tokio::task::yield_now().await;
    leader.abort();
    assert!(leader.await.unwrap_err().is_cancelled());
    gate.permits.add_permits(1);
    assert_eq!(waiter.await.unwrap().unwrap().new, Some(text("new\n")));
    assert_eq!(source.reads.lock().unwrap().len(), 2);
}

#[test]
fn lru_is_bounded_by_bytes_and_entry_count_including_missing_values() {
    let key = |i: usize| Key::File {
        pr: URL.into(),
        commit: "head".into(),
        path: i.to_string(),
    };
    let value = Arc::new(Value::File(text("file contents")));
    let mut cache = Cache {
        entries: LruCache::new_unbounded(),
        bytes: 0,
        max_bytes: 750,
    };
    cache.insert(key(0), value.clone());
    cache.insert(key(1), value.clone());
    assert!(cache.get(&key(0)).is_some());
    cache.insert(key(2), value);
    assert!(cache.get(&key(0)).is_some());
    assert!(cache.get(&key(1)).is_none());
    assert!(cache.bytes <= cache.max_bytes);
    cache.max_bytes = MAX_CONTENTS_CACHE_BYTES;
    for i in 3..1000 {
        cache.insert(
            key(i),
            Arc::new(Value::File(PrFileContent::Missing {
                reason: PrFileContentMissingReason::Absent,
            })),
        );
    }
    assert!(cache.entries.len() <= MAX_CACHE_ENTRIES);
    assert!(cache.get(&key(999)).is_some());
    assert!(cache.get(&key(0)).is_none());
    let mut tiny = Cache {
        entries: LruCache::new_unbounded(),
        bytes: 0,
        max_bytes: 1,
    };
    tiny.insert(key(0), Arc::new(Value::File(text(""))));
    assert!(tiny.entries.is_empty());
}

#[test]
fn thirty_large_sides_fit_under_the_contents_cache_bound() {
    // Live #4984 old sides peaked at 196 KiB. Thirty such files, both sides,
    // is the worst snapshot the client cap of 6 can still feed into the cache
    // if the user jumps around; 16 MiB leaves more than 5x headroom.
    let payload = "x".repeat(200 * 1024);
    let mut cache = Cache {
        entries: LruCache::new_unbounded(),
        bytes: 0,
        max_bytes: MAX_CONTENTS_CACHE_BYTES,
    };
    for i in 0..30 {
        for commit in ["merge-base", "head"] {
            cache.insert(
                Key::File {
                    pr: URL.into(),
                    commit: commit.into(),
                    path: format!("f{i:02}.rs"),
                },
                Arc::new(Value::File(text(&payload))),
            );
        }
    }
    assert_eq!(cache.entries.len(), 60);
    assert!(
        cache.bytes < MAX_CONTENTS_CACHE_BYTES,
        "60 × 200 KiB sides plus keys must stay under 16 MiB, got {}",
        cache.bytes
    );
    assert!(cache.bytes > 30 * 200 * 1024);
}
