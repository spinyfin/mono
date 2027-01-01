//! The permanent pre-merge category bar and configured changed-lines skip threshold.

use std::path::Path;
use std::sync::Arc;

use tempfile::tempdir;

use super::*;
use crate::feature_flags::FeatureFlagsStore;

fn flags_in(dir: &Path) -> Arc<FeatureFlagsStore> {
    // Persisted experiment overrides cannot reinstate either dropped treatment.
    std::fs::write(
        dir.join("feature-flags.toml"),
        concat!(
            "token_experiments = true\n",
            "min_review_changed_lines = true\n",
            "min_review_changed_lines_ab_split = true\n",
            "min_review_changed_lines_v2 = true\n",
            "min_review_changed_lines_v2_ab_split = false\n",
        ),
    )
    .unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.join("feature-flags.toml")));
    flags.load().unwrap();
    // These fixtures isolate review policy with compatibility PR inference.
    flags.set("proposal_only_pr_reports", false).unwrap();
    flags.set("pr_inference_recovery_only", false).unwrap();
    flags
}

fn review_result_json(pr_url: &str, severity: &str, category: &str) -> String {
    serde_json::json!({
        "pr_url": pr_url,
        "head_sha": "sha_reviewed_abc123",
        "summary": "One finding.",
        "revision_warranted": true,
        "findings": [{
            "severity": severity,
            "category": category,
            "file": "tools/boss/engine/core/src/lib.rs",
            "location": "fn init, ~L10",
            "title": "Forward-port dropped the autostart feature",
            "detail": "The autostart flag was removed during conflict resolution; restore it.",
            "confidence": "high"
        }],
        "regression_check": {"performed": true, "suspected_deletions": []}
    })
    .to_string()
}

// ---- legacy single-reviewer severity bar ---------------------------------------------------

/// Run one legacy review pass over a one-finding result. Returns the stop outcome and the
/// comments the verifier was asked to post.
async fn legacy_pass(severity: &str, category: &str) -> (StopOutcome, Vec<(String, String)>) {
    legacy_pass_with_launch(severity, category, false).await
}

/// As [`legacy_pass`], with every family in the `review_fix_severity_bar` treatment arm.
async fn treated_legacy_pass(severity: &str, category: &str) -> (StopOutcome, Vec<(String, String)>) {
    run_legacy_pass(severity, category, false, true).await
}

async fn legacy_pass_with_launch(
    severity: &str,
    category: &str,
    explicit: bool,
) -> (StopOutcome, Vec<(String, String)>) {
    run_legacy_pass(severity, category, explicit, false).await
}

async fn run_legacy_pass(
    severity: &str,
    category: &str,
    explicit: bool,
    treated: bool,
) -> (StopOutcome, Vec<(String, String)>) {
    let workspace = tempdir().unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/88";
    let json = review_result_json(pr_url, severity, category);
    let (dir, db, _product_id, chore_id, exec_id, _pr_url) = pr_review_exec_fixture(workspace.path(), Some(&json));
    if explicit {
        db.record_explicit_launch(&chore_id).unwrap();
    }
    let verifier = StubBranchVerifier::ok("unused");
    let flags = flags_in(dir.path());
    if treated {
        flags
            .set(boss_feature_flags::REVIEW_FIX_SEVERITY_BAR_EXPERIMENT, true)
            .unwrap();
        flags
            .set(boss_feature_flags::REVIEW_FIX_SEVERITY_BAR_AB_SPLIT_FLAG, false)
            .unwrap();
    }
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_pr_state_checker(open_pr_checker())
        .with_feature_flags(flags)
        .with_branch_verifier(verifier.clone());
    let outcome = handler.on_stop(&exec_id).await;
    (outcome, verifier.posted_comments_snapshot())
}

#[tokio::test]
async fn legacy_pass_posts_a_low_always_on_finding_instead_of_a_revision() {
    let (outcome, comments) = legacy_pass("low", "regression").await;
    assert!(
        !matches!(outcome, StopOutcome::ReviewPassRevisionCreated { .. }),
        "the raised bar must keep a low finding from minting a revision; got {outcome:?}"
    );
    let [(pr_url, body)] = comments.as_slice() else {
        panic!("expected exactly one comment, got {comments:?}");
    };
    assert_eq!(pr_url, "https://github.com/spinyfin/mono/pull/88");
    assert!(body.contains("Forward-port dropped the autostart feature"), "{body}");
}

#[tokio::test]
async fn legacy_pass_still_mints_a_revision_at_medium_severity() {
    let (outcome, comments) = legacy_pass("medium", "regression").await;
    assert!(
        matches!(outcome, StopOutcome::ReviewPassRevisionCreated { .. }),
        "got {outcome:?}"
    );
    assert!(comments.is_empty());
}

#[tokio::test]
async fn legacy_pass_for_an_explicitly_launched_family_keeps_the_any_severity_gate() {
    let (outcome, comments) = legacy_pass_with_launch("low", "regression", true).await;
    assert!(
        matches!(outcome, StopOutcome::ReviewPassRevisionCreated { .. }),
        "a manual review is exempt from the raised bar; got {outcome:?}"
    );
    assert!(comments.is_empty());
}

#[tokio::test]
async fn treated_legacy_pass_comments_on_a_medium_finding_instead_of_revising() {
    let (outcome, comments) = treated_legacy_pass("medium", "correctness").await;
    assert!(
        !matches!(outcome, StopOutcome::ReviewPassRevisionCreated { .. }),
        "got {outcome:?}"
    );
    let [(_, body)] = comments.as_slice() else {
        panic!("expected exactly one comment, got {comments:?}");
    };
    assert!(body.contains("Forward-port dropped the autostart feature"), "{body}");
}

#[tokio::test]
async fn treated_legacy_pass_still_revises_for_a_high_finding() {
    let (outcome, comments) = treated_legacy_pass("high", "correctness").await;
    assert!(
        matches!(outcome, StopOutcome::ReviewPassRevisionCreated { .. }),
        "got {outcome:?}"
    );
    assert!(comments.is_empty());
}

// ---- changed-lines skip --------------------------------------------------------------------

/// Stop a worker that pushed `changed_lines` lines since the last reviewed commit.
async fn push_with_changed_lines(changed_lines: u64, last_reviewed_sha: Option<&str>, configured: u64) -> StopOutcome {
    let workspace = tempdir().unwrap();
    let (dir, db, _chore_id, execution_id, staged, branch) = noop_skip_fixture(workspace.path(), last_reviewed_sha);
    let verifier = StubBranchVerifier::ok(&branch);
    verifier.set_head_oid(Ok("sha_new".to_owned())).await;
    verifier.set_diff_line_count(Ok(changed_lines)).await;
    declare_delivered(&db, &execution_id);
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_staged_pr_urls(staged)
        .with_branch_verifier(verifier)
        .with_feature_flags(flags_in(dir.path()))
        .with_min_review_changed_lines(configured);
    handler.on_stop(&execution_id).await
}

#[tokio::test]
async fn a_small_push_is_reviewed_despite_stale_experiment_overrides() {
    let outcome = push_with_changed_lines(9, Some("sha_old"), 0).await;
    assert!(matches!(outcome, StopOutcome::ReviewerEnqueued { .. }), "{outcome:?}");
}

#[tokio::test]
async fn the_operator_setting_still_skips_small_pushes() {
    let outcome = push_with_changed_lines(30, Some("sha_old"), 40).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
}

#[tokio::test]
async fn the_first_review_is_never_skipped_even_with_an_operator_threshold() {
    let outcome = push_with_changed_lines(1, None, 40).await;
    assert!(matches!(outcome, StopOutcome::ReviewerEnqueued { .. }), "{outcome:?}");
}

// ---- changed-lines skip on the declared-delivery path ---------------------------------------

/// Counts how often a reviewer enqueue is reached, deferring admission each time.
struct CountingEnqueuer(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl crate::ReviewBatchEnqueuer for CountingEnqueuer {
    async fn enqueue_with_mode(
        &self,
        work_db: &WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
        _decision: boss_observation_contracts::DeltaRereviewDecision,
    ) -> anyhow::Result<crate::work::ReviewBatchDispatch> {
        self.enqueue(work_db, work_item_id, repo_remote_url, pr_url, review_pool_size)
            .await
    }

    async fn enqueue(
        &self,
        _work_db: &WorkDb,
        _work_item_id: &str,
        _repo_remote_url: &str,
        _pr_url: &str,
        _review_pool_size: usize,
    ) -> anyhow::Result<crate::work::ReviewBatchDispatch> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(crate::work::ReviewBatchDispatch::AdmissionDeferred)
    }
}

/// Run the declared-delivery reviewer decision for a family whose push changed
/// `changed_lines` lines since the last reviewed commit; returns how many enqueues were reached.
async fn declared_delivery_enqueues(changed_lines: u64, configured: u64) -> usize {
    let workspace = tempdir().unwrap();
    let (dir, db, chore_id, execution_id, _staged, branch) = noop_skip_fixture(workspace.path(), Some("sha_old"));
    let verifier = StubBranchVerifier::ok(&branch);
    verifier.set_head_oid(Ok("sha_new".to_owned())).await;
    verifier.set_diff_line_count(Ok(changed_lines)).await;
    let flags = flags_in(dir.path());
    let enqueuer = CountingEnqueuer(std::sync::atomic::AtomicUsize::new(0));
    let publisher = Arc::new(RecordingPublisher::default());
    let execution = db.get_execution(&execution_id).unwrap();
    crate::run_done_declaration::maybe_enqueue_declared_delivery_reviewer(
        &db,
        publisher.as_ref(),
        verifier.as_ref(),
        &enqueuer,
        &flags,
        5,
        configured,
        1,
        &execution,
        &chore_id,
        &execution.repo_remote_url,
        "https://github.com/spinyfin/mono/pull/88",
    )
    .await;
    enqueuer.0.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test]
async fn declared_delivery_reviews_small_pushes_despite_stale_experiment_overrides() {
    assert_eq!(declared_delivery_enqueues(9, 0).await, 1);
}

#[tokio::test]
async fn declared_delivery_honors_the_operator_threshold() {
    assert_eq!(declared_delivery_enqueues(9, 10).await, 0);
    assert_eq!(declared_delivery_enqueues(10, 10).await, 1);
}

#[tokio::test]
async fn stale_v2_overrides_cannot_reactivate_interdiff_skip_on_stop_or_declared_delivery() {
    let workspace = tempdir().unwrap();
    let (dir, db, chore_id, execution_id, staged, branch) = noop_skip_fixture(workspace.path(), Some("old"));
    let verifier = StubBranchVerifier::ok(&branch);
    verifier.set_head_oid(Ok("new".into())).await;
    // If interdiff were reactivated, an empty patch pair would skip with empty_diff.
    verifier.set_diff_line_count(Ok(15)).await;
    for head in ["old", "new"] {
        verifier
            .compare_files_results
            .lock()
            .await
            .insert(("unchanged-base".into(), head.into()), Ok("[]".into()));
    }
    let flags = flags_in(dir.path());
    assert!(flags.get("min_review_changed_lines_v2").is_none());
    assert!(flags.get("min_review_changed_lines_v2_ab_split").is_none());

    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_staged_pr_urls(staged)
        .with_branch_verifier(verifier.clone())
        .with_feature_flags(flags.clone())
        .with_min_review_changed_lines(0);
    declare_delivered(&db, &execution_id);
    let outcome = handler.on_stop(&execution_id).await;
    assert!(matches!(outcome, StopOutcome::ReviewerEnqueued { .. }), "{outcome:?}");

    let enqueuer = CountingEnqueuer(std::sync::atomic::AtomicUsize::new(0));
    let publisher = RecordingPublisher::default();
    let execution = db.get_execution(&execution_id).unwrap();
    crate::run_done_declaration::maybe_enqueue_declared_delivery_reviewer(
        &db,
        &publisher,
        verifier.as_ref(),
        &enqueuer,
        &flags,
        5,
        0,
        1,
        &execution,
        &chore_id,
        &execution.repo_remote_url,
        "https://github.com/spinyfin/mono/pull/88",
    )
    .await;
    assert_eq!(enqueuer.0.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Operator compare threshold continues to govern declared delivery.
    let enqueuer = CountingEnqueuer(std::sync::atomic::AtomicUsize::new(0));
    crate::run_done_declaration::maybe_enqueue_declared_delivery_reviewer(
        &db,
        &publisher,
        verifier.as_ref(),
        &enqueuer,
        &flags,
        5,
        20,
        1,
        &execution,
        &chore_id,
        &execution.repo_remote_url,
        "https://github.com/spinyfin/mono/pull/88",
    )
    .await;
    assert_eq!(enqueuer.0.load(std::sync::atomic::Ordering::SeqCst), 0);
}
