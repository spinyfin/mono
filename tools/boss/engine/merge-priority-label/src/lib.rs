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
//!   the tracked row. A 404 on `DELETE` (already absent or deleted PR) clears
//!   tracking cleanly.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use async_trait::async_trait;
use boss_gh_telemetry::{callers, scope as gh_scope};
use boss_github::gh_runner::{CommandGhRunner, GhRunner, gh_output, parse_http_status_from_stderr};
use boss_github::pr_url::parse_pr_url_parts;
use boss_work_db::{MERGE_PRIORITY_LABEL_PRESENT, MergePriorityLabelRecord, WorkDb};
use tokio::sync::Mutex as AsyncMutex;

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
        gh_scope(callers::MERGE_POLLER_SWEEP, self.runner.rest_post(&path, &body, None))
            .await
            .map(|_| ())
            .map_err(|err| anyhow::anyhow!("failed to add label `{label}` to {pr_url}: {}", err.message))
    }

    async fn remove_label(&self, pr_url: &str, label: &str) -> Result<()> {
        let Some((owner, repo, number)) = parse_pr_url_parts(pr_url) else {
            bail!("cannot parse GitHub PR URL: {pr_url}");
        };
        let path = format!("repos/{owner}/{repo}/issues/{number}/labels/{label}");
        let args = ["api", "-X", "DELETE", &path];
        let output = gh_scope(callers::MERGE_POLLER_SWEEP, gh_output(&args)).await?;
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

fn classify_observed(labels: Option<&[String]>) -> ObservedLabel {
    let Some(labels) = labels else {
        return ObservedLabel::Unknown;
    };
    if labels.iter().any(|l| l == MERGE_REQUESTED_LABEL) {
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
) -> ReconcileStats {
    let mut stats = ReconcileStats::default();
    if pr_url.trim().is_empty() || parse_pr_url_parts(pr_url).is_none() {
        stats.skipped += 1;
        return stats;
    }
    let lock = per_pr_lock(work_db, pr_url);
    let _guard = lock.lock().await;

    let desired = match work_db.merge_priority_label_is_desired(pr_url) {
        Ok(desired) => desired,
        Err(err) => {
            tracing::warn!(%pr_url, ?err, "merge priority label: failed to read desired state");
            stats.errors += 1;
            return stats;
        }
    };
    let record = match work_db.merge_priority_label_record(pr_url) {
        Ok(record) => record,
        Err(err) => {
            tracing::warn!(%pr_url, ?err, "merge priority label: failed to read tracked state");
            stats.errors += 1;
            return stats;
        }
    };
    let observed = classify_observed(observed_labels);

    if desired {
        if observed == ObservedLabel::Present {
            let needs_db_sync = record
                .as_ref()
                .is_none_or(|r| r.state != MERGE_PRIORITY_LABEL_PRESENT || r.last_error.is_some());
            if needs_db_sync {
                if let Err(err) = work_db.mark_merge_priority_label_present(pr_url, now_epoch_s) {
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
        // leaves the PR tracked for cleanup after restart.
        if let Err(err) = work_db.mark_merge_priority_label_adding(pr_url, now_epoch_s) {
            tracing::warn!(%pr_url, ?err, "merge priority label: failed to persist adding state");
        }
        match api.add_label(pr_url, MERGE_REQUESTED_LABEL).await {
            Ok(()) => {
                tracing::info!(%pr_url, label = MERGE_REQUESTED_LABEL, "merge priority label added");
                if let Err(err) = work_db.mark_merge_priority_label_present(pr_url, now_epoch_s) {
                    tracing::warn!(%pr_url, ?err, "merge priority label: failed to persist present state after add");
                }
                stats.added += 1;
            }
            Err(err) => {
                let message = format!("{err:#}");
                tracing::warn!(%pr_url, label = MERGE_REQUESTED_LABEL, error = %message, "merge priority label: add failed (will retry)");
                if let Err(db_err) = work_db.record_merge_priority_label_error(pr_url, now_epoch_s, &message) {
                    tracing::warn!(%pr_url, ?db_err, "merge priority label: failed to record add error");
                }
                stats.errors += 1;
            }
        }
        return stats;
    }

    // Not desired: clear if tracked.
    let Some(rec) = record else {
        stats.skipped += 1;
        return stats;
    };
    if observed == ObservedLabel::Absent {
        if let Err(err) = work_db.clear_merge_priority_label(pr_url) {
            tracing::warn!(%pr_url, ?err, "merge priority label: failed to clear absent label record");
            stats.errors += 1;
        } else {
            stats.synced_from_probe += 1;
        }
        return stats;
    }
    if !bypass_backoff && in_retry_backoff(&rec, now_epoch_s) {
        stats.skipped += 1;
        return stats;
    }
    if boss_github::is_github_traffic_paused() {
        stats.skipped += 1;
        return stats;
    }
    match api.remove_label(pr_url, MERGE_REQUESTED_LABEL).await {
        Ok(()) => {
            tracing::info!(%pr_url, label = MERGE_REQUESTED_LABEL, "merge priority label removed");
            if let Err(err) = work_db.clear_merge_priority_label(pr_url) {
                tracing::warn!(%pr_url, ?err, "merge priority label: failed to clear label record after remove");
            }
            stats.removed += 1;
        }
        Err(err) => {
            let message = format!("{err:#}");
            tracing::warn!(%pr_url, label = MERGE_REQUESTED_LABEL, error = %message, "merge priority label: remove failed (will retry)");
            if let Err(db_err) = work_db.record_merge_priority_label_error(pr_url, now_epoch_s, &message) {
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
) -> ReconcileStats {
    let mut urls = BTreeSet::new();
    match work_db.merge_priority_label_desired_prs() {
        Ok(desired) => urls.extend(desired),
        Err(err) => {
            tracing::warn!(?err, "merge priority label: failed to list desired PRs");
        }
    }
    match work_db.merge_priority_label_tracked() {
        Ok(tracked) => urls.extend(tracked.into_iter().map(|r| r.pr_url)),
        Err(err) => {
            tracing::warn!(?err, "merge priority label: failed to list tracked PRs");
        }
    }
    let mut total = ReconcileStats::default();
    for pr_url in urls {
        let observed = observed_labels.get(&pr_url).map(Vec::as_slice);
        let one = reconcile_one(work_db, api, &pr_url, observed, now_epoch_s, false).await;
        total.added += one.added;
        total.removed += one.removed;
        total.synced_from_probe += one.synced_from_probe;
        total.errors += one.errors;
        total.skipped += one.skipped;
    }
    total
}

/// Immediately reconcile `pr_url` after Merge is pressed, bypassing backoff.
/// Never returns an error; failures are logged and retried by reconciliation.
pub async fn mark_pr_now(work_db: &WorkDb, api: &dyn MergePriorityLabelApi, pr_url: &str) {
    let _ = reconcile_one(work_db, api, pr_url, None, now_epoch_secs(), true).await;
}

/// Fire-and-forget wrapper used by the Merge press handlers so a slow or
/// failing label call never blocks or delays the merge or repair push.
pub fn spawn_mark_pr_now(work_db: Arc<WorkDb>, api: Option<Arc<dyn MergePriorityLabelApi>>, pr_url: String) {
    let Some(api) = api else {
        return;
    };
    boss_task_scope::spawn(async move {
        mark_pr_now(&work_db, api.as_ref(), &pr_url).await;
    });
}

/// Helper for callers with a wall-clock reconcile pass.
pub async fn reconcile_all_now(
    work_db: &WorkDb,
    api: &dyn MergePriorityLabelApi,
    observed_labels: &HashMap<String, Vec<String>>,
) -> ReconcileStats {
    reconcile_all(work_db, api, observed_labels, now_epoch_secs()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_work_db::{MergePreparationFailure, WorkItemPatch};

    #[derive(Default)]
    struct FakeLabelApi {
        calls: Mutex<Vec<(String, String, String)>>,
        fail_next_add: Mutex<Option<String>>,
        fail_next_remove: Mutex<Option<String>>,
    }

    impl FakeLabelApi {
        fn calls(&self) -> Vec<(String, String, String)> {
            self.calls.lock().unwrap().clone()
        }

        fn clear_calls(&self) {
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
            if let Some(msg) = self.fail_next_remove.lock().unwrap().take() {
                bail!("{msg}");
            }
            Ok(())
        }
    }

    fn open_db() -> (tempfile::TempDir, WorkDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
        (dir, db)
    }

    fn seed_review_chore(db: &WorkDb, title: &str, pr_url: &str) -> String {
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
        let stats = reconcile_all(&db, &api, &empty, 1_000).await;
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
        let stats = reconcile_all(&db, &api, &empty, 1_010).await;
        assert_eq!(stats.added, 0);
        assert!(api.calls().is_empty());

        // Ending the intent removes the label and clears the tracked row.
        db.withdraw_merge_request(&task).unwrap();
        let stats = reconcile_all(&db, &api, &empty, 1_020).await;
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
        let stats = reconcile_all(&db, &api, &empty, 1_000).await;
        assert_eq!(stats.errors, 1);
        let rec = db.merge_priority_label_record(pr).unwrap().unwrap();
        assert_eq!(rec.state, boss_work_db::MERGE_PRIORITY_LABEL_ADDING);
        assert!(rec.last_error.as_deref().unwrap().contains("503"));

        // Inside backoff window: skipped.
        api.clear_calls();
        let stats = reconcile_all(&db, &api, &empty, 1_030).await;
        assert_eq!(stats.skipped, 1);
        assert!(api.calls().is_empty());

        // After backoff window: retried and succeeds.
        let stats = reconcile_all(&db, &api, &empty, 1_061).await;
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
        let stats = reconcile_all(&db, &api, &empty, 2_000).await;
        assert_eq!(stats.errors, 1);
        assert!(db.merge_priority_label_record(pr).unwrap().is_some());

        api.clear_calls();
        assert_eq!(reconcile_all(&db, &api, &empty, 2_020).await.skipped, 1);
        assert!(api.calls().is_empty());

        let stats = reconcile_all(&db, &api, &empty, 2_061).await;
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
        let stats = reconcile_all(&db, &api, &empty, 600).await;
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
        let stats = reconcile_all(&db, &api, &truncated, 1_010).await;
        assert_eq!(stats.added, 0);
        assert!(api.calls().is_empty());

        // Short list without merge-requested: definitive drift -> re-add.
        let mut missing = HashMap::new();
        missing.insert(pr.into(), vec!["bug".into()]);
        let stats = reconcile_all(&db, &api, &missing, 1_020).await;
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
        let stats = reconcile_all(&db, &api, &present, 1_040).await;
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
        let stats = reconcile_all(&db, &api, &empty, 1_000).await;
        assert_eq!(stats.added, 1);

        db.fail_merge_preparation(&task, pr, MergePreparationFailure::BaseUpdate, "failed")
            .unwrap();
        api.clear_calls();
        let stats = reconcile_all(&db, &api, &empty, 1_010).await;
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
        let stats = reconcile_all(&db, &api, &empty, 1_000).await;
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

        assert_eq!(reconcile_all(&db, &api, &empty, 1_000).await.added, 1);
        api.clear_calls();

        db.withdraw_merge_request(&first).unwrap();
        assert_eq!(reconcile_all(&db, &api, &empty, 1_010).await.removed, 0);
        assert!(api.calls().is_empty());

        db.withdraw_merge_request(&second).unwrap();
        assert_eq!(reconcile_all(&db, &api, &empty, 1_020).await.removed, 1);
    }

    #[tokio::test]
    async fn clear_from_probe_avoids_delete_when_label_already_absent() {
        let (_dir, db) = open_db();
        let api = FakeLabelApi::default();
        let pr = "https://github.com/spinyfin/mono/pull/108";
        db.mark_merge_priority_label_present(pr, 1_000).unwrap();

        let mut absent = HashMap::new();
        absent.insert(pr.into(), vec!["documentation".into()]);
        let stats = reconcile_all(&db, &api, &absent, 1_010).await;
        assert_eq!(stats.synced_from_probe, 1);
        assert!(api.calls().is_empty());
        assert!(db.merge_priority_label_record(pr).unwrap().is_none());
    }
}
