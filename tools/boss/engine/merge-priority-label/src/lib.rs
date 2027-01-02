//! Keep a GitHub PR label in sync with active human merge requests so CI runs
//! builds for those PRs at merge-queue priority.
//!
//! # Lifecycle
//! - **Desired:** any PR bound to a non-deleted, non-parked task with an active
//!   non-automatic `merge_intent` or an in-flight `merge_preparation` (so a
//!   CI-blocked rebase is labeled before it pushes).
//! - **Immediate press path:** [`spawn_mark_pr_now`] fires a best-effort add as
//!   soon as Merge is pressed, without blocking or delaying the merge or repair
//!   push.
//! - **Reconciliation:** [`reconcile_all`] runs on merge-poller passes (both
//!   targeted `PrReconcileRequested` events and periodic full sweeps) so failed
//!   calls, crashes mid-POST, SQL-trigger endings (delete, park, rebind, move
//!   out of review), and manual label removals all self-heal.
//! - **Crash safety:** before sending `POST .../labels`, the row is written as
//!   `adding`. A failed call records the error and backs off without dropping
//!   the tracked row. A tracked row is cleared only after a `DELETE` succeeds
//!   (404 means already absent or deleted). A failed write of `adding` aborts
//!   before the POST so a label can never exist without a tracking row.
//! - **Kill switch:** [`MERGE_PRIORITY_LABELS`] gates adding the label at
//!   runtime. Turning it off stops new adds but still removes labels already
//!   tracked in `pr_priority_labels`.
//! - **Bounded calls:** every GitHub label call runs under a short timeout so
//!   a hung request records an error, releases the per-PR lock, and lets the
//!   retry backoff apply.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use async_trait::async_trait;
use boss_feature_flags::FeatureFlagsStore;
use boss_gh_telemetry::{callers, scope as gh_scope};
use boss_github::gh_runner::{CommandGhRunner, GhRunner, gh_output, parse_http_status_from_stderr};
use boss_github::pr_url::parse_pr_url_parts;
use boss_work_db::{MERGE_PRIORITY_LABEL_PRESENT, MergePriorityLabelRecord, WorkDb};
use tokio::sync::Mutex as AsyncMutex;

mod flags;
#[cfg(test)]
mod work_priority_tests;
pub use flags::{FLAG_DECLARATION, MERGE_PRIORITY_LABELS, WORK_PRIORITY_LABELS};

/// GitHub PR label that signals CI to run the PR's builds at merge-queue
/// priority. Must stay in step with `CI_REMOTE_MERGE_REQUESTED_LABEL` in
/// `.buildkite/steps/remote-execution.sh`.
pub const MERGE_REQUESTED_LABEL: &str = "merge-requested";

/// GraphQL `labels(first: 10)` limit in `merge-poller/src/probe.rs`. If a probe
/// returned fewer labels than this, absence of [`MERGE_REQUESTED_LABEL`] is
/// definitive; at or above this limit, the list may be truncated.
pub const OBSERVED_LABELS_TRUNCATION_LIMIT: usize = 10;

/// Minimum seconds between retry attempts after a failed GitHub label call.
pub const RETRY_BACKOFF_SECS: i64 = 60;

/// Upper bound on a single GitHub label add/remove call. A timeout is recorded
/// as an error like any other failure so the retry backoff applies and the
/// per-PR lock is released.
pub const LABEL_API_TIMEOUT: Duration = Duration::from_secs(10);

/// Abstraction over adding/removing a PR label on GitHub.
#[async_trait]
pub trait MergePriorityLabelApi: Send + Sync {
    /// Ensure `label` is present on `pr_url` (idempotent on GitHub).
    async fn add_label(&self, pr_url: &str, label: &str) -> Result<()>;

    /// Remove `label` from `pr_url`. Must treat HTTP 404 (label already absent
    /// or PR deleted) as `Ok(())`.
    async fn remove_label(&self, pr_url: &str, label: &str) -> Result<()>;
}

/// Production [`MergePriorityLabelApi`] backed by `gh api` (same credentials
/// and telemetry as the rest of the engine).
pub struct GhMergePriorityLabelApi {
    runner: CommandGhRunner,
}

impl Default for GhMergePriorityLabelApi {
    fn default() -> Self {
        Self::new()
    }
}

impl GhMergePriorityLabelApi {
    pub fn new() -> Self {
        Self {
            runner: CommandGhRunner,
        }
    }
}

#[async_trait]
impl MergePriorityLabelApi for GhMergePriorityLabelApi {
    async fn add_label(&self, pr_url: &str, label: &str) -> Result<()> {
        let Some((owner, repo, number)) = parse_pr_url_parts(pr_url) else {
            bail!("cannot parse GitHub PR URL: {pr_url}");
        };
        let path = format!("repos/{owner}/{repo}/issues/{number}/labels");
        let body = serde_json::json!({ "labels": [label] });
        match tokio::time::timeout(
            LABEL_API_TIMEOUT,
            gh_scope(callers::MERGE_POLLER_SWEEP, self.runner.rest_post(&path, &body, None)),
        )
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => Err(anyhow::anyhow!(
                "failed to add label `{label}` to {pr_url}: {}",
                err.message
            )),
            Err(_) => bail!(
                "timed out after {}s adding label `{label}` to {pr_url}",
                LABEL_API_TIMEOUT.as_secs()
            ),
        }
    }

    async fn remove_label(&self, pr_url: &str, label: &str) -> Result<()> {
        let Some((owner, repo, number)) = parse_pr_url_parts(pr_url) else {
            bail!("cannot parse GitHub PR URL: {pr_url}");
        };
        let path = format!("repos/{owner}/{repo}/issues/{number}/labels/{label}");
        let args = ["api", "-X", "DELETE", &path];
        let output = match tokio::time::timeout(
            LABEL_API_TIMEOUT,
            gh_scope(callers::MERGE_POLLER_SWEEP, gh_output(&args)),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => bail!(
                "timed out after {}s removing label `{label}` from {pr_url}",
                LABEL_API_TIMEOUT.as_secs()
            ),
        };
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if parse_http_status_from_stderr(&stderr) == Some(404) {
            return Ok(());
        }
        bail!("failed to remove label `{label}` from {pr_url}: {}", stderr.trim())
    }
}

/// Summary of one [`reconcile_all`] or [`reconcile_one`] call.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileStats {
    pub added: usize,
    pub removed: usize,
    pub synced_from_probe: usize,
    pub errors: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObservedLabel {
    Present,
    Absent,
    Unknown,
}

fn classify_observed(labels: Option<&[String]>, label: &str) -> ObservedLabel {
    let Some(labels) = labels else {
        return ObservedLabel::Unknown;
    };
    if labels.iter().any(|l| l == label) {
        ObservedLabel::Present
    } else if labels.len() < OBSERVED_LABELS_TRUNCATION_LIMIT {
        ObservedLabel::Absent
    } else {
        ObservedLabel::Unknown
    }
}

fn per_pr_lock(work_db: &WorkDb, pr_url: &str) -> Arc<AsyncMutex<()>> {
    type LockKey = (PathBuf, String);
    static LOCKS: OnceLock<Mutex<HashMap<LockKey, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    LOCKS
        .get_or_init(Default::default)
        .lock()
        .expect("merge priority label locks poisoned")
        .entry((work_db.path().to_owned(), pr_url.to_owned()))
        .or_default()
        .clone()
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn in_retry_backoff(record: &MergePriorityLabelRecord, now_epoch_s: i64) -> bool {
    record.last_error.is_some() && now_epoch_s.saturating_sub(record.last_attempt_at) < RETRY_BACKOFF_SECS
}

/// Reconcile the merge-requested label for a single PR. Serialized per
/// `(db.path(), pr_url)` so concurrent immediate presses and periodic sweeps
/// cannot send `POST` and `DELETE` out of order.
pub async fn reconcile_one(
    work_db: &WorkDb,
    api: &dyn MergePriorityLabelApi,
    pr_url: &str,
    observed_labels: Option<&[String]>,
    now_epoch_s: i64,
    bypass_backoff: bool,
    features: Option<&FeatureFlagsStore>,
) -> ReconcileStats {
    reconcile_one_for(
        work_db,
        api,
        pr_url,
        observed_labels,
        (MERGE_REQUESTED_LABEL, now_epoch_s, bypass_backoff),
        features,
    )
    .await
}

async fn reconcile_one_for(
    work_db: &WorkDb,
    api: &dyn MergePriorityLabelApi,
    pr_url: &str,
    observed_labels: Option<&[String]>,
    request: (&str, i64, bool),
    features: Option<&FeatureFlagsStore>,
) -> ReconcileStats {
    let (label, now_epoch_s, bypass_backoff) = request;
    let mut stats = ReconcileStats::default();
    if pr_url.trim().is_empty() || parse_pr_url_parts(pr_url).is_none() {
        stats.skipped += 1;
        return stats;
    }
    let lock = per_pr_lock(work_db, pr_url);
    let _guard = lock.lock().await;

    let desired = match desired_prs(work_db, label).map(|urls| urls.iter().any(|url| url == pr_url)) {
        Ok(desired) => desired,
        Err(err) => {
            tracing::warn!(%pr_url, ?err, "merge priority label: failed to read desired state");
            stats.errors += 1;
            return stats;
        }
    };
    let record = match work_db.scoped_merge_priority_label_record(label, pr_url) {
        Ok(record) => record,
        Err(err) => {
            tracing::warn!(%pr_url, ?err, "merge priority label: failed to read tracked state");
            stats.errors += 1;
            return stats;
        }
    };
    let observed = classify_observed(observed_labels, label);
    let adding_enabled = features.is_none_or(|flags| {
        flags.is_enabled(if label == MERGE_REQUESTED_LABEL {
            &MERGE_PRIORITY_LABELS
        } else {
            &WORK_PRIORITY_LABELS
        })
    });

    if desired && adding_enabled {
        if observed == ObservedLabel::Present {
            let needs_db_sync = record
                .as_ref()
                .is_none_or(|r| r.state != MERGE_PRIORITY_LABEL_PRESENT || r.last_error.is_some());
            if needs_db_sync {
                if let Err(err) = work_db.scoped_mark_merge_priority_label_present(label, pr_url, now_epoch_s) {
                    tracing::warn!(%pr_url, ?err, "merge priority label: failed to persist present state");
                    stats.errors += 1;
                } else {
                    stats.synced_from_probe += 1;
                }
            } else {
                stats.skipped += 1;
            }
            return stats;
        }
        if let Some(ref rec) = record
            && rec.state == MERGE_PRIORITY_LABEL_PRESENT
            && observed != ObservedLabel::Absent
        {
            stats.skipped += 1;
            return stats;
        }
        if !bypass_backoff
            && let Some(ref rec) = record
            && in_retry_backoff(rec, now_epoch_s)
        {
            stats.skipped += 1;
            return stats;
        }
        if boss_github::is_github_traffic_paused() {
            stats.skipped += 1;
            return stats;
        }
        // Record intent to add before calling GitHub so a crash mid-POST still
        // leaves the PR tracked for cleanup after restart. If the intent cannot
        // be persisted, do not send the POST: an untracked label would never be
        // reconciled away.
        if let Err(err) = work_db.scoped_mark_merge_priority_label_adding(label, pr_url, now_epoch_s) {
            tracing::warn!(%pr_url, ?err, "merge priority label: failed to persist adding state");
            stats.errors += 1;
            return stats;
        }
        let add_result = match tokio::time::timeout(LABEL_API_TIMEOUT, api.add_label(pr_url, label)).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!(
                "timed out after {}s adding label `{label}` to {pr_url}",
                LABEL_API_TIMEOUT.as_secs()
            )),
        };
        match add_result {
            Ok(()) => {
                tracing::info!(%pr_url, label, "merge priority label added");
                if let Err(err) = work_db.scoped_mark_merge_priority_label_present(label, pr_url, now_epoch_s) {
                    tracing::warn!(%pr_url, ?err, "merge priority label: failed to persist present state after add");
                }
                stats.added += 1;
            }
            Err(err) => {
                let message = format!("{err:#}");
                tracing::warn!(%pr_url, label, error = %message, "merge priority label: add failed (will retry)");
                if let Err(db_err) =
                    work_db.scoped_record_merge_priority_label_error(label, pr_url, now_epoch_s, &message)
                {
                    tracing::warn!(%pr_url, ?db_err, "merge priority label: failed to record add error");
                }
                stats.errors += 1;
            }
        }
        return stats;
    }

    // Not desired, or adding is switched off: remove any tracked label. The
    // tracked row stays until DELETE succeeds; a stale probe from earlier in
    // the pass cannot prove the label is gone because it may predate a POST.
    let Some(rec) = record else {
        stats.skipped += 1;
        return stats;
    };
    if !bypass_backoff && in_retry_backoff(&rec, now_epoch_s) {
        stats.skipped += 1;
        return stats;
    }
    if boss_github::is_github_traffic_paused() {
        stats.skipped += 1;
        return stats;
    }
    let remove_result = match tokio::time::timeout(LABEL_API_TIMEOUT, api.remove_label(pr_url, label)).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(
            "timed out after {}s removing label `{label}` from {pr_url}",
            LABEL_API_TIMEOUT.as_secs()
        )),
    };
    match remove_result {
        Ok(()) => {
            tracing::info!(%pr_url, label, "merge priority label removed");
            if let Err(err) = work_db.scoped_clear_merge_priority_label(label, pr_url) {
                tracing::warn!(%pr_url, ?err, "merge priority label: failed to clear label record after remove");
            }
            stats.removed += 1;
        }
        Err(err) => {
            let message = format!("{err:#}");
            tracing::warn!(%pr_url, label, error = %message, "merge priority label: remove failed (will retry)");
            if let Err(db_err) = work_db.scoped_record_merge_priority_label_error(label, pr_url, now_epoch_s, &message)
            {
                tracing::warn!(%pr_url, ?db_err, "merge priority label: failed to record remove error");
            }
            stats.errors += 1;
        }
    }
    stats
}

/// Reconcile every PR that is either desired (active non-automatic merge
/// request or in-flight merge preparation) or already tracked.
pub async fn reconcile_all(
    work_db: &WorkDb,
    api: &dyn MergePriorityLabelApi,
    observed_labels: &HashMap<String, Vec<String>>,
    now_epoch_s: i64,
    features: Option<&FeatureFlagsStore>,
) -> ReconcileStats {
    let mut total = ReconcileStats::default();
    for label in [MERGE_REQUESTED_LABEL, "high-priority", "critical-priority"] {
        let mut urls = BTreeSet::new();
        match desired_prs(work_db, label) {
            Ok(desired) => urls.extend(desired),
            Err(err) => {
                tracing::warn!(?err, "merge priority label: failed to list desired PRs");
            }
        }
        match work_db.scoped_merge_priority_label_tracked(label) {
            Ok(tracked) => urls.extend(tracked.into_iter().map(|r| r.pr_url)),
            Err(err) => {
                tracing::warn!(?err, "merge priority label: failed to list tracked PRs");
            }
        }
        for pr_url in urls {
            let observed = observed_labels.get(&pr_url).map(Vec::as_slice);
            let one = reconcile_one_for(work_db, api, &pr_url, observed, (label, now_epoch_s, false), features).await;
            total.added += one.added;
            total.removed += one.removed;
            total.synced_from_probe += one.synced_from_probe;
            total.errors += one.errors;
            total.skipped += one.skipped;
        }
    }
    total
}

fn desired_prs(work_db: &WorkDb, label: &str) -> Result<Vec<String>> {
    match label {
        "high-priority" => work_db.work_priority_label_desired_prs("high"),
        "critical-priority" => work_db.work_priority_label_desired_prs("critical"),
        _ => work_db.merge_priority_label_desired_prs(),
    }
}

/// Immediately reconcile `pr_url` after Merge is pressed, bypassing backoff.
/// Never returns an error; failures are logged and retried by reconciliation.
pub async fn mark_pr_now(
    work_db: &WorkDb,
    api: &dyn MergePriorityLabelApi,
    pr_url: &str,
    features: Option<&FeatureFlagsStore>,
) {
    let _ = reconcile_one(work_db, api, pr_url, None, now_epoch_secs(), true, features).await;
}

/// Fire-and-forget wrapper used by the Merge press handlers so a slow or
/// failing label call never blocks or delays the merge or repair push. The
/// kill switch is read inside the spawned task so a toggle takes effect on the
/// next press without a restart.
pub fn spawn_mark_pr_now(
    work_db: Arc<WorkDb>,
    api: Option<Arc<dyn MergePriorityLabelApi>>,
    pr_url: String,
    features: Option<Arc<FeatureFlagsStore>>,
) {
    let Some(api) = api else {
        return;
    };
    boss_task_scope::spawn(async move {
        mark_pr_now(&work_db, api.as_ref(), &pr_url, features.as_deref()).await;
    });
}

/// Helper for callers with a wall-clock reconcile pass.
pub async fn reconcile_all_now(
    work_db: &WorkDb,
    api: &dyn MergePriorityLabelApi,
    observed_labels: &HashMap<String, Vec<String>>,
    features: Option<&FeatureFlagsStore>,
) -> ReconcileStats {
    reconcile_all(work_db, api, observed_labels, now_epoch_secs(), features).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_work_db::{MergePreparationFailure, WorkItemPatch};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    pub(super) struct FakeLabelApi {
        calls: Mutex<Vec<(String, String, String)>>,
        fail_next_add: Mutex<Option<String>>,
        fail_next_remove: Mutex<Option<String>>,
        hang_next_add: AtomicBool,
        hang_next_remove: AtomicBool,
    }

    impl FakeLabelApi {
        pub(super) fn calls(&self) -> Vec<(String, String, String)> {
            self.calls.lock().unwrap().clone()
        }

        pub(super) fn clear_calls(&self) {
            self.calls.lock().unwrap().clear();
        }
    }

    #[async_trait]
    impl MergePriorityLabelApi for FakeLabelApi {
        async fn add_label(&self, pr_url: &str, label: &str) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(("add".into(), pr_url.into(), label.into()));
            if self.hang_next_add.swap(false, Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if let Some(msg) = self.fail_next_add.lock().unwrap().take() {
                bail!("{msg}");
            }
            Ok(())
        }

        async fn remove_label(&self, pr_url: &str, label: &str) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(("remove".into(), pr_url.into(), label.into()));
            if self.hang_next_remove.swap(false, Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if let Some(msg) = self.fail_next_remove.lock().unwrap().take() {
                bail!("{msg}");
            }
            Ok(())
        }
    }

    pub(super) fn open_db() -> (tempfile::TempDir, WorkDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
        (dir, db)
    }

    pub(super) fn flags_store(dir: &tempfile::TempDir) -> FeatureFlagsStore {
        let specs = crate::flags::FLAGS.iter().map(|entry| entry.spec.clone()).collect();
        let store = FeatureFlagsStore::with_registries(dir.path().join("feature-flags.toml"), specs, Vec::new());
        store.load().unwrap();
        store
    }

    pub(super) fn seed_review_chore(db: &WorkDb, title: &str, pr_url: &str) -> String {
        let product = boss_work_db::test_support::create_test_product(db);
        let task = boss_work_db::test_support::create_test_chore_manual(db, product.id, title);
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..Default::default()
            },
        )
        .unwrap();
        task.id
    }

    #[tokio::test]
    async fn sets_skips_redundant_and_clears_when_intent_ends() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/101";
        let task = seed_review_chore(&db, "PR 101", pr);
        db.record_merge_intent(&task, pr, Some("sha1")).unwrap();

        let empty = HashMap::new();
        let stats = reconcile_all(&db, &api, &empty, 1_000, None).await;
        assert_eq!(stats.added, 1);
        assert_eq!(
            api.calls(),
            vec![("add".into(), pr.into(), MERGE_REQUESTED_LABEL.into())]
        );
        assert_eq!(
            db.merge_priority_label_record(pr).unwrap().unwrap().state,
            MERGE_PRIORITY_LABEL_PRESENT
        );

        // Second reconcile without drift does not call GitHub again.
        api.clear_calls();
        let stats = reconcile_all(&db, &api, &empty, 1_010, None).await;
        assert_eq!(stats.added, 0);
        assert!(api.calls().is_empty());

        // Ending the intent removes the label and clears the tracked row.
        db.withdraw_merge_request(&task).unwrap();
        let stats = reconcile_all(&db, &api, &empty, 1_020, None).await;
        assert_eq!(stats.removed, 1);
        assert_eq!(
            api.calls(),
            vec![("remove".into(), pr.into(), MERGE_REQUESTED_LABEL.into())]
        );
        assert!(db.merge_priority_label_record(pr).unwrap().is_none());
    }

    #[tokio::test]
    async fn retries_failed_add_and_remove_after_backoff() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/102";
        let task = seed_review_chore(&db, "PR 102", pr);
        db.record_merge_intent(&task, pr, Some("sha1")).unwrap();
        let empty = HashMap::new();

        *api.fail_next_add.lock().unwrap() = Some("HTTP 503".into());
        let stats = reconcile_all(&db, &api, &empty, 1_000, None).await;
        assert_eq!(stats.errors, 1);
        let rec = db.merge_priority_label_record(pr).unwrap().unwrap();
        assert_eq!(rec.state, boss_work_db::MERGE_PRIORITY_LABEL_ADDING);
        assert!(rec.last_error.as_deref().unwrap().contains("503"));

        // Inside backoff window: skipped.
        api.clear_calls();
        let stats = reconcile_all(&db, &api, &empty, 1_030, None).await;
        assert_eq!(stats.skipped, 1);
        assert!(api.calls().is_empty());

        // After backoff window: retried and succeeds.
        let stats = reconcile_all(&db, &api, &empty, 1_061, None).await;
        assert_eq!(stats.added, 1);
        assert_eq!(
            db.merge_priority_label_record(pr).unwrap().unwrap().state,
            MERGE_PRIORITY_LABEL_PRESENT
        );

        // Failed remove keeps row tracked and retries after backoff.
        db.update_work_item(
            &task,
            WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
        api.clear_calls();
        *api.fail_next_remove.lock().unwrap() = Some("HTTP 502".into());
        let stats = reconcile_all(&db, &api, &empty, 2_000, None).await;
        assert_eq!(stats.errors, 1);
        assert!(db.merge_priority_label_record(pr).unwrap().is_some());

        api.clear_calls();
        assert_eq!(reconcile_all(&db, &api, &empty, 2_020, None).await.skipped, 1);
        assert!(api.calls().is_empty());

        let stats = reconcile_all(&db, &api, &empty, 2_061, None).await;
        assert_eq!(stats.removed, 1);
        assert!(db.merge_priority_label_record(pr).unwrap().is_none());
    }

    #[tokio::test]
    async fn crash_after_adding_and_task_ended_cleans_up_label() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/103";
        // Simulate engine crash mid-POST: row left in `adding` state while no
        // active merge intent remains.
        db.mark_merge_priority_label_adding(pr, 500).unwrap();

        let empty = HashMap::new();
        let stats = reconcile_all(&db, &api, &empty, 600, None).await;
        assert_eq!(stats.removed, 1);
        assert_eq!(
            api.calls(),
            vec![("remove".into(), pr.into(), MERGE_REQUESTED_LABEL.into())]
        );
        assert!(db.merge_priority_label_record(pr).unwrap().is_none());
    }

    #[tokio::test]
    async fn repairs_manual_removal_drift_and_respects_truncation_limit() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/104";
        let task = seed_review_chore(&db, "PR 104", pr);
        db.record_merge_intent(&task, pr, Some("sha1")).unwrap();
        db.mark_merge_priority_label_present(pr, 1_000).unwrap();

        // Truncated list (10 labels without merge-requested): do not assume drift.
        let mut truncated = HashMap::new();
        truncated.insert(
            pr.into(),
            (0..OBSERVED_LABELS_TRUNCATION_LIMIT).map(|i| format!("l{i}")).collect(),
        );
        let stats = reconcile_all(&db, &api, &truncated, 1_010, None).await;
        assert_eq!(stats.added, 0);
        assert!(api.calls().is_empty());

        // Short list without merge-requested: definitive drift -> re-add.
        let mut missing = HashMap::new();
        missing.insert(pr.into(), vec!["bug".into()]);
        let stats = reconcile_all(&db, &api, &missing, 1_020, None).await;
        assert_eq!(stats.added, 1);
        assert_eq!(
            api.calls(),
            vec![("add".into(), pr.into(), MERGE_REQUESTED_LABEL.into())]
        );

        // Probe confirming label present avoids POST when row was only `adding`.
        db.mark_merge_priority_label_adding(pr, 1_030).unwrap();
        api.clear_calls();
        let mut present = HashMap::new();
        present.insert(pr.into(), vec![MERGE_REQUESTED_LABEL.into()]);
        let stats = reconcile_all(&db, &api, &present, 1_040, None).await;
        assert_eq!(stats.synced_from_probe, 1);
        assert!(api.calls().is_empty());
        assert_eq!(
            db.merge_priority_label_record(pr).unwrap().unwrap().state,
            MERGE_PRIORITY_LABEL_PRESENT
        );
    }

    #[tokio::test]
    async fn labels_during_merge_preparation_and_clears_when_preparation_fails() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/105";
        let task = seed_review_chore(&db, "PR 105", pr);
        db.begin_merge_preparation(&task, pr, "Rebasing onto main").unwrap();

        let empty = HashMap::new();
        let stats = reconcile_all(&db, &api, &empty, 1_000, None).await;
        assert_eq!(stats.added, 1);

        db.fail_merge_preparation(&task, pr, MergePreparationFailure::BaseUpdate, "failed")
            .unwrap();
        api.clear_calls();
        let stats = reconcile_all(&db, &api, &empty, 1_010, None).await;
        assert_eq!(stats.removed, 1);
        assert!(db.merge_priority_label_record(pr).unwrap().is_none());
    }

    #[tokio::test]
    async fn ignores_automatic_merge_intents() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/106";
        let task = seed_review_chore(&db, "PR 106", pr);
        db.record_merge_intent(&task, pr, Some("sha1")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET origin = 'automatic' WHERE work_item_id = ?1",
                [&task],
            )
            .unwrap();

        let empty = HashMap::new();
        let stats = reconcile_all(&db, &api, &empty, 1_000, None).await;
        assert_eq!(stats.added, 0);
        assert!(api.calls().is_empty());
    }

    #[tokio::test]
    async fn keeps_label_while_second_item_shares_pr() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/107";
        let first = seed_review_chore(&db, "First", pr);
        let second = seed_review_chore(&db, "Second", pr);
        db.record_merge_intent(&first, pr, Some("sha1")).unwrap();
        db.record_merge_intent(&second, pr, Some("sha1")).unwrap();
        let empty = HashMap::new();

        assert_eq!(reconcile_all(&db, &api, &empty, 1_000, None).await.added, 1);
        api.clear_calls();

        db.withdraw_merge_request(&first).unwrap();
        assert_eq!(reconcile_all(&db, &api, &empty, 1_010, None).await.removed, 0);
        assert!(api.calls().is_empty());

        db.withdraw_merge_request(&second).unwrap();
        assert_eq!(reconcile_all(&db, &api, &empty, 1_020, None).await.removed, 1);
    }

    #[tokio::test]
    async fn stale_absent_probe_still_deletes_label_added_by_immediate_press() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/108";
        let task = seed_review_chore(&db, "PR 108", pr);
        db.record_merge_intent(&task, pr, Some("sha1")).unwrap();

        // The pass probed an unlabelled PR, then Merge was pressed and the
        // immediate path added the label before this reconcile ran.
        let mut stale_absent = HashMap::new();
        stale_absent.insert(pr.to_owned(), vec!["documentation".to_owned()]);
        mark_pr_now(&db, &api, pr, None).await;
        assert_eq!(
            api.calls(),
            vec![("add".into(), pr.into(), MERGE_REQUESTED_LABEL.into())]
        );
        assert!(db.merge_priority_label_record(pr).unwrap().is_some());

        // The request ends, and the same pass reconciles with its stale probe
        // that says the label is absent. The row must not be dropped without a
        // DELETE, or the label would stay on GitHub forever.
        db.withdraw_merge_request(&task).unwrap();
        api.clear_calls();
        let stats = reconcile_all(&db, &api, &stale_absent, 1_010, None).await;
        assert_eq!(stats.removed, 1);
        assert_eq!(
            api.calls(),
            vec![("remove".into(), pr.into(), MERGE_REQUESTED_LABEL.into())]
        );
        assert!(db.merge_priority_label_record(pr).unwrap().is_none());
    }

    #[tokio::test]
    async fn failed_adding_write_does_not_send_post() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/109";
        let task = seed_review_chore(&db, "PR 109", pr);
        db.record_merge_intent(&task, pr, Some("sha1")).unwrap();
        // Reject inserts into the tracking table while reads still work, so
        // persisting the `adding` intent fails.
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "CREATE TRIGGER reject_adding_insert BEFORE INSERT ON pr_priority_labels BEGIN SELECT RAISE(ABORT, 'disk full'); END",
                [],
            )
            .unwrap();
        }

        let empty = HashMap::new();
        let stats = reconcile_all(&db, &api, &empty, 1_000, None).await;
        assert_eq!(stats.errors, 1);
        assert!(
            api.calls().is_empty(),
            "a label must not be posted when its tracking row cannot be persisted"
        );
    }

    #[tokio::test]
    async fn kill_switch_off_stops_adds_and_removes_tracked_labels_at_runtime() {
        let (dir, db) = open_db();
        let store = flags_store(&dir);
        let api = FakeLabelApi::default();
        let pr_one = "https://github.com/spinyfin/mono/pull/110";
        let pr_two = "https://github.com/spinyfin/mono/pull/111";
        let task_one = seed_review_chore(&db, "PR 110", pr_one);
        let task_two = seed_review_chore(&db, "PR 111", pr_two);
        db.record_merge_intent(&task_one, pr_one, Some("sha1")).unwrap();
        assert!(store.is_enabled(&MERGE_PRIORITY_LABELS));

        let empty = HashMap::new();
        let stats = reconcile_all(&db, &api, &empty, 1_000, Some(&store)).await;
        assert_eq!(stats.added, 1);
        assert_eq!(
            api.calls(),
            vec![("add".into(), pr_one.into(), MERGE_REQUESTED_LABEL.into())]
        );

        // Switch off: the already-tracked label is removed and no new label is
        // added for another active request, so no PR remains at priority 20.
        db.record_merge_intent(&task_two, pr_two, Some("sha1")).unwrap();
        store.set(MERGE_PRIORITY_LABELS.name(), false).unwrap();
        api.clear_calls();
        let stats = reconcile_all(&db, &api, &empty, 1_010, Some(&store)).await;
        assert_eq!(stats.added, 0);
        assert_eq!(stats.removed, 1);
        assert_eq!(
            api.calls(),
            vec![("remove".into(), pr_one.into(), MERGE_REQUESTED_LABEL.into())]
        );
        assert!(db.merge_priority_label_record(pr_one).unwrap().is_none());
        assert!(db.merge_priority_label_record(pr_two).unwrap().is_none());

        // Switch back on at runtime: both active requests are labelled again.
        store.set(MERGE_PRIORITY_LABELS.name(), true).unwrap();
        api.clear_calls();
        let stats = reconcile_all(&db, &api, &empty, 1_020, Some(&store)).await;
        assert_eq!(stats.added, 2);
    }

    #[tokio::test]
    async fn merge_press_add_is_skipped_while_switch_is_off() {
        let (dir, db) = open_db();
        let store = flags_store(&dir);
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/112";
        let task = seed_review_chore(&db, "PR 112", pr);
        db.record_merge_intent(&task, pr, Some("sha1")).unwrap();

        store.set(MERGE_PRIORITY_LABELS.name(), false).unwrap();
        mark_pr_now(&db, &api, pr, Some(&store)).await;
        assert!(api.calls().is_empty());
        assert!(db.merge_priority_label_record(pr).unwrap().is_none());

        store.set(MERGE_PRIORITY_LABELS.name(), true).unwrap();
        mark_pr_now(&db, &api, pr, Some(&store)).await;
        assert_eq!(
            api.calls(),
            vec![("add".into(), pr.into(), MERGE_REQUESTED_LABEL.into())]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_add_times_out_records_error_and_can_be_retried() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/113";
        let task = seed_review_chore(&db, "PR 113", pr);
        db.record_merge_intent(&task, pr, Some("sha1")).unwrap();
        let empty = HashMap::new();

        api.hang_next_add.store(true, Ordering::SeqCst);
        let stats = reconcile_all(&db, &api, &empty, 1_000, None).await;
        assert_eq!(stats.errors, 1);
        let rec = db.merge_priority_label_record(pr).unwrap().unwrap();
        assert!(
            rec.last_error.as_deref().unwrap().contains("timed out"),
            "timeout must be recorded as the error: {:?}",
            rec.last_error
        );

        // Inside backoff: skipped. After backoff: retried (the per-PR lock was
        // released when the timed-out call returned) and succeeds.
        let stats = reconcile_all(&db, &api, &empty, 1_030, None).await;
        assert_eq!(stats.skipped, 1);
        let stats = reconcile_all(&db, &api, &empty, 1_061, None).await;
        assert_eq!(stats.added, 1);
        assert_eq!(
            db.merge_priority_label_record(pr).unwrap().unwrap().state,
            MERGE_PRIORITY_LABEL_PRESENT
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_remove_times_out_records_error_and_can_be_retried() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/114";
        db.mark_merge_priority_label_present(pr, 1_000).unwrap();
        let empty = HashMap::new();

        api.hang_next_remove.store(true, Ordering::SeqCst);
        let stats = reconcile_all(&db, &api, &empty, 2_000, None).await;
        assert_eq!(stats.errors, 1);
        let rec = db.merge_priority_label_record(pr).unwrap().unwrap();
        assert!(rec.last_error.as_deref().unwrap().contains("timed out"));
        assert!(db.merge_priority_label_record(pr).unwrap().is_some());

        let stats = reconcile_all(&db, &api, &empty, 2_061, None).await;
        assert_eq!(stats.removed, 1);
        assert!(db.merge_priority_label_record(pr).unwrap().is_none());
    }
}
