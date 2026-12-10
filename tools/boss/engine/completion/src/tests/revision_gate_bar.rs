//! The `revision_gate_bar` and `min_review_changed_lines` experiments: arm resolution, the legacy
//! single-reviewer severity bar, and the changed-lines skip threshold.

use std::path::Path;
use std::sync::Arc;

use tempfile::tempdir;

use super::*;
use crate::feature_flags::{
    FeatureFlagsStore, MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG, MIN_REVIEW_CHANGED_LINES_EXPERIMENT,
    MIN_REVIEW_CHANGED_LINES_TREATMENT, REVISION_GATE_BAR_AB_SPLIT_FLAG, REVISION_GATE_BAR_EXPERIMENT,
    TOKEN_EXPERIMENTS_FLAG,
};
use crate::work::experiment_bucket;
use crate::{effective_min_review_changed_lines, revision_gate_bar_for_family};
use boss_pr_review::AlwaysOnCategoryBar;

fn flags_in(dir: &Path, experiment: Option<(&str, &str)>) -> Arc<FeatureFlagsStore> {
    let flags = Arc::new(FeatureFlagsStore::new(dir.join("feature-flags.toml")));
    flags.load().unwrap();
    if let Some((key, split)) = experiment {
        flags.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
        flags.set(key, true).unwrap();
        flags.set(split, true).unwrap();
    }
    flags
}

fn bar_flags(dir: &Path) -> Arc<FeatureFlagsStore> {
    flags_in(
        dir,
        Some((REVISION_GATE_BAR_EXPERIMENT, REVISION_GATE_BAR_AB_SPLIT_FLAG)),
    )
}

fn skip_flags(dir: &Path) -> Arc<FeatureFlagsStore> {
    flags_in(
        dir,
        Some((
            MIN_REVIEW_CHANGED_LINES_EXPERIMENT,
            MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG,
        )),
    )
}

/// A family id whose deterministic bucket for `experiment` falls in the wanted arm.
fn id_in_arm(experiment: &str, treated: bool) -> String {
    (0..500)
        .map(|idx| format!("family-{idx}"))
        .find(|id| (experiment_bucket(id, experiment) < 50) == treated)
        .expect("a family id in the wanted arm")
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

#[test]
fn the_bar_is_raised_only_for_a_treated_family() {
    let dir = tempdir().unwrap();
    let (_db_dir, db) = open_db();
    let flags = bar_flags(dir.path());
    assert_eq!(
        revision_gate_bar_for_family(&db, &flags, &id_in_arm(REVISION_GATE_BAR_EXPERIMENT, true)),
        AlwaysOnCategoryBar::MediumOrAbove
    );
    assert_eq!(
        revision_gate_bar_for_family(&db, &flags, &id_in_arm(REVISION_GATE_BAR_EXPERIMENT, false)),
        AlwaysOnCategoryBar::Any
    );
}

#[test]
fn the_bar_stays_at_todays_gate_when_the_experiment_is_off() {
    let dir = tempdir().unwrap();
    let (_db_dir, db) = open_db();
    let flags = flags_in(dir.path(), None);
    assert_eq!(
        revision_gate_bar_for_family(&db, &flags, &id_in_arm(REVISION_GATE_BAR_EXPERIMENT, true)),
        AlwaysOnCategoryBar::Any
    );
}

/// The bar for a family whose first launch recorded `arm`, read while the split is off (when a
/// family that holds no arm is treated).
fn bar_with_the_split_off_for_a_family_that_recorded(arm: Option<&str>) -> AlwaysOnCategoryBar {
    let workspace = tempdir().unwrap();
    let (dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let flags = bar_flags(dir.path());
    if let Some(arm) = arm {
        let arms = serde_json::json!({ REVISION_GATE_BAR_EXPERIMENT: arm }).to_string();
        db.record_execution_launch(&boss_work_db::ExecutionLaunchRecord {
            execution_id: &execution_id,
            driver: "claude",
            model: "opus",
            effort_level: None,
            experiment_arms: Some(&arms),
        })
        .unwrap();
    }
    flags.set(REVISION_GATE_BAR_AB_SPLIT_FLAG, false).unwrap();
    revision_gate_bar_for_family(&db, &flags, &chore_id)
}

/// Turning the split off must not start treating a family its launches count as control: the
/// gate reads the arm the family holds, not the flags of the moment.
#[test]
fn the_bar_follows_the_arm_the_family_holds_when_the_split_is_turned_off() {
    for (recorded, bar) in [
        (Some("control"), AlwaysOnCategoryBar::Any),
        (Some("treatment"), AlwaysOnCategoryBar::MediumOrAbove),
        (Some("unsplit"), AlwaysOnCategoryBar::MediumOrAbove),
        (Some("not_applicable"), AlwaysOnCategoryBar::Any),
        (Some("not_eligible"), AlwaysOnCategoryBar::Any),
        // A stopped record is not a held arm, and a family that recorded nothing holds none:
        // both resolve as a first assignment would.
        (Some("stopped"), AlwaysOnCategoryBar::MediumOrAbove),
        (None, AlwaysOnCategoryBar::MediumOrAbove),
    ] {
        assert_eq!(
            bar_with_the_split_off_for_a_family_that_recorded(recorded),
            bar,
            "recorded {recorded:?}"
        );
    }
}

#[test]
fn the_changed_lines_threshold_is_raised_only_for_a_treated_family() {
    let dir = tempdir().unwrap();
    let (_db_dir, db) = open_db();
    let flags = skip_flags(dir.path());
    let treated = id_in_arm(MIN_REVIEW_CHANGED_LINES_EXPERIMENT, true);
    let control = id_in_arm(MIN_REVIEW_CHANGED_LINES_EXPERIMENT, false);
    assert_eq!(
        effective_min_review_changed_lines(&db, &flags, &treated, 0),
        MIN_REVIEW_CHANGED_LINES_TREATMENT
    );
    assert_eq!(effective_min_review_changed_lines(&db, &flags, &control, 0), 0);
    assert_eq!(
        effective_min_review_changed_lines(&db, &flags, &control, 25),
        25,
        "control keeps the operator setting"
    );
}

#[test]
fn a_larger_configured_threshold_still_applies_to_a_treated_family() {
    let dir = tempdir().unwrap();
    let (_db_dir, db) = open_db();
    let flags = skip_flags(dir.path());
    let treated = id_in_arm(MIN_REVIEW_CHANGED_LINES_EXPERIMENT, true);
    assert_eq!(effective_min_review_changed_lines(&db, &flags, &treated, 40), 40);
}

#[test]
fn the_changed_lines_threshold_is_the_configured_one_when_the_experiment_is_off() {
    let dir = tempdir().unwrap();
    let (_db_dir, db) = open_db();
    let flags = flags_in(dir.path(), None);
    let id = id_in_arm(MIN_REVIEW_CHANGED_LINES_EXPERIMENT, true);
    assert_eq!(effective_min_review_changed_lines(&db, &flags, &id, 0), 0);
    assert_eq!(effective_min_review_changed_lines(&db, &flags, &id, 7), 7);
}

// ---- legacy single-reviewer severity bar ---------------------------------------------------

/// Run one legacy review pass over a one-finding result for a family in the wanted arm. Returns
/// the stop outcome and the comments the verifier was asked to post.
async fn legacy_pass(
    running: bool,
    treated: bool,
    severity: &str,
    category: &str,
) -> (StopOutcome, Vec<(String, String)>) {
    legacy_pass_with_launch(running, treated, severity, category, false).await
}

async fn legacy_pass_with_launch(
    running: bool,
    treated: bool,
    severity: &str,
    category: &str,
    explicit: bool,
) -> (StopOutcome, Vec<(String, String)>) {
    for _ in 0..200 {
        let workspace = tempdir().unwrap();
        let pr_url = "https://github.com/spinyfin/mono/pull/88";
        let json = review_result_json(pr_url, severity, category);
        let (dir, db, _product_id, chore_id, exec_id, _pr_url) = pr_review_exec_fixture(workspace.path(), Some(&json));
        if (experiment_bucket(&chore_id, REVISION_GATE_BAR_EXPERIMENT) < 50) != treated {
            continue;
        }
        let flags = if running {
            bar_flags(dir.path())
        } else {
            flags_in(dir.path(), None)
        };
        if explicit {
            db.record_explicit_launch(&chore_id).unwrap();
        }
        let verifier = StubBranchVerifier::ok("unused");
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_pr_state_checker(open_pr_checker())
            .with_feature_flags(flags)
            .with_branch_verifier(verifier.clone());
        let outcome = handler.on_stop(&exec_id).await;
        return (outcome, verifier.posted_comments_snapshot());
    }
    panic!("failed to draw a review target in arm treated={treated}");
}

#[tokio::test]
async fn legacy_pass_for_a_treated_family_posts_a_low_always_on_finding_instead_of_a_revision() {
    let (outcome, comments) = legacy_pass(true, true, "low", "regression").await;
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
async fn legacy_pass_for_a_treated_family_still_mints_a_revision_at_medium_severity() {
    let (outcome, comments) = legacy_pass(true, true, "medium", "regression").await;
    assert!(
        matches!(outcome, StopOutcome::ReviewPassRevisionCreated { .. }),
        "got {outcome:?}"
    );
    assert!(comments.is_empty());
}

#[tokio::test]
async fn legacy_pass_for_an_explicitly_launched_treated_family_keeps_todays_gate() {
    let (outcome, comments) = legacy_pass_with_launch(true, true, "low", "regression", true).await;
    assert!(
        matches!(outcome, StopOutcome::ReviewPassRevisionCreated { .. }),
        "a manual review is exempt from the raised bar; got {outcome:?}"
    );
    assert!(comments.is_empty());
}

#[tokio::test]
async fn legacy_pass_for_a_control_family_keeps_todays_gate() {
    let (outcome, comments) = legacy_pass(true, false, "low", "regression").await;
    assert!(
        matches!(outcome, StopOutcome::ReviewPassRevisionCreated { .. }),
        "got {outcome:?}"
    );
    assert!(comments.is_empty());
}

#[tokio::test]
async fn legacy_pass_with_the_experiment_off_keeps_todays_gate() {
    let (outcome, comments) = legacy_pass(false, true, "low", "regression").await;
    assert!(
        matches!(outcome, StopOutcome::ReviewPassRevisionCreated { .. }),
        "got {outcome:?}"
    );
    assert!(comments.is_empty());
}

// ---- changed-lines skip --------------------------------------------------------------------

/// Stop a worker that pushed `changed_lines` lines since the last reviewed commit, for a family
/// in the wanted `min_review_changed_lines` arm.
async fn push_with_changed_lines(
    flags: impl Fn(&Path) -> Arc<FeatureFlagsStore>,
    treated: bool,
    changed_lines: u64,
    last_reviewed_sha: Option<&str>,
    configured: u64,
) -> StopOutcome {
    for _ in 0..200 {
        let workspace = tempdir().unwrap();
        let (dir, db, chore_id, execution_id, staged, branch) = noop_skip_fixture(workspace.path(), last_reviewed_sha);
        if (experiment_bucket(&chore_id, MIN_REVIEW_CHANGED_LINES_EXPERIMENT) < 50) != treated {
            continue;
        }
        let verifier = StubBranchVerifier::ok(&branch);
        verifier.set_head_oid(Ok("sha_new".to_owned())).await;
        verifier.set_diff_line_count(Ok(changed_lines)).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_staged_pr_urls(staged)
            .with_branch_verifier(verifier)
            .with_feature_flags(flags(dir.path()))
            .with_min_review_changed_lines(configured);
        return handler.on_stop(&execution_id).await;
    }
    panic!("failed to draw a family in arm treated={treated}");
}

#[tokio::test]
async fn a_treated_family_skips_the_review_of_a_push_under_ten_changed_lines() {
    let outcome = push_with_changed_lines(skip_flags, true, 9, Some("sha_old"), 0).await;
    assert!(
        matches!(outcome, StopOutcome::PrDetected { .. }),
        "a 9-line push must skip the re-review; got {outcome:?}"
    );
}

#[tokio::test]
async fn a_treated_family_still_reviews_a_push_of_ten_changed_lines() {
    let outcome = push_with_changed_lines(skip_flags, true, 10, Some("sha_old"), 0).await;
    assert!(
        matches!(outcome, StopOutcome::ReviewerEnqueued { .. }),
        "a 10-line push meets the threshold; got {outcome:?}"
    );
}

#[tokio::test]
async fn a_control_family_reviews_a_push_under_ten_changed_lines() {
    let outcome = push_with_changed_lines(skip_flags, false, 9, Some("sha_old"), 0).await;
    assert!(
        matches!(outcome, StopOutcome::ReviewerEnqueued { .. }),
        "control keeps the shipped threshold of 0; got {outcome:?}"
    );
}

#[tokio::test]
async fn with_the_experiment_off_a_small_push_is_still_reviewed() {
    let outcome = push_with_changed_lines(|dir| flags_in(dir, None), true, 9, Some("sha_old"), 0).await;
    assert!(
        matches!(outcome, StopOutcome::ReviewerEnqueued { .. }),
        "the experiment ships inert; got {outcome:?}"
    );
}

#[tokio::test]
async fn a_larger_operator_setting_still_skips_for_a_treated_family() {
    let outcome = push_with_changed_lines(skip_flags, true, 30, Some("sha_old"), 40).await;
    assert!(
        matches!(outcome, StopOutcome::PrDetected { .. }),
        "the operator's 40-line setting still applies; got {outcome:?}"
    );
}

#[tokio::test]
async fn a_treated_familys_first_review_is_never_skipped() {
    let outcome = push_with_changed_lines(skip_flags, true, 1, None, 0).await;
    assert!(
        matches!(outcome, StopOutcome::ReviewerEnqueued { .. }),
        "a PR's first review is never skipped; got {outcome:?}"
    );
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

/// Run the declared-delivery reviewer decision for a treated family whose push changed
/// `changed_lines` lines since the last reviewed commit; returns how many enqueues were reached.
async fn declared_delivery_enqueues(changed_lines: u64) -> usize {
    for _ in 0..200 {
        let workspace = tempdir().unwrap();
        let (dir, db, chore_id, execution_id, _staged, branch) = noop_skip_fixture(workspace.path(), Some("sha_old"));
        if experiment_bucket(&chore_id, MIN_REVIEW_CHANGED_LINES_EXPERIMENT) >= 50 {
            continue;
        }
        let verifier = StubBranchVerifier::ok(&branch);
        verifier.set_head_oid(Ok("sha_new".to_owned())).await;
        verifier.set_diff_line_count(Ok(changed_lines)).await;
        let flags = skip_flags(dir.path());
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
            0,
            1,
            &execution,
            &chore_id,
            &execution.repo_remote_url,
            "https://github.com/spinyfin/mono/pull/88",
        )
        .await;
        return enqueuer.0.load(std::sync::atomic::Ordering::SeqCst);
    }
    panic!("failed to draw a treated family");
}

#[tokio::test]
async fn declared_delivery_for_a_treated_family_skips_a_push_under_ten_changed_lines() {
    assert_eq!(
        declared_delivery_enqueues(9).await,
        0,
        "a 9-line push is a trivial diff"
    );
}

#[tokio::test]
async fn declared_delivery_for_a_treated_family_reviews_a_push_of_ten_changed_lines() {
    assert_eq!(declared_delivery_enqueues(10).await, 1);
}
