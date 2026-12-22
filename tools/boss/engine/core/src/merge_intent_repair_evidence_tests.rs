//! A standing merge request across a repair revision that runs again after
//! its attempt was already retired on an earlier push: the later push is
//! still the repair's, a push from outside is still not, and a repair whose
//! record is incomplete says which part is missing.

use super::*;
use boss_engine_merge_intent_review::Decision;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The commit the repair revision's second run pushed.
const PUSHED_AGAIN: &str = "eeeeeee5555555555555555555555555555555ee";

const ENDED_BEFORE_THE_MISSING_LINK: &str =
    "Review before merging again: the PR changed beyond what the automatic fixes account for (aaaaaaa → eeeeeee).";

struct FixRunningAgain {
    attempt: String,
    revision: Task,
    /// The run dispatched after the attempt was retired. It has not finished.
    second_run: WorkExecution,
}

/// A conflict fix ([`APPROVED`] to [`RESOLVED`]), then a CI fix whose
/// attempt the poller retires on the revision's first push ([`FIXED`]) while
/// that run is still going. The run fails and the revision is dispatched
/// again from [`FIXED`], with no new attempt.
fn ci_fix_running_again(f: &Fixture) -> FixRunningAgain {
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let conflict = conflict_attempt(f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&conflict, Some(RESOLVED))
        .unwrap();
    let attempt = ci_attempt(f, RESOLVED);
    let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{attempt}"));
    f.db.set_ci_remediation_revision_task_id(&attempt, &revision.id)
        .unwrap();
    let first_run = f.start_running(&revision);
    f.db.set_execution_pr_head_before(&first_run.id, RESOLVED).unwrap();
    f.db.mark_ci_remediation_abandoned_with_head(&attempt, "new_head_sha_inflight", Some(FIXED))
        .unwrap()
        .unwrap();
    f.db.record_worker_failure(&first_run.id, "checks still failing")
        .unwrap();
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'todo' WHERE id = ?1", [&revision.id])
        .unwrap();
    let second_run = f.start_running(&revision);
    FixRunningAgain {
        attempt,
        revision,
        second_run,
    }
}

impl FixRunningAgain {
    /// The second run was dispatched at [`FIXED`], pushes [`PUSHED_AGAIN`]
    /// and completes. The attempt keeps the commit it was retired on.
    fn push_again(&self, f: &Fixture) {
        f.db.set_execution_pr_head_before(&self.second_run.id, FIXED).unwrap();
        f.finish_pushing(&self.second_run, &self.revision, PUSHED_AGAIN);
        assert_eq!(
            f.db.get_ci_remediation(&self.attempt)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            Some(FIXED),
            "only the run records the second push"
        );
    }

    /// The parent no longer needs the repair revision.
    fn archive(&self, f: &Fixture) {
        let archived = crate::work::archive_revision_task_as_actor(
            &f.db.connect().unwrap(),
            &mut boss_work_db::event_publish::PendingEvents::new(),
            &self.revision.id,
            &crate::work::now_string(),
            crate::work::ArchiveProvenance::new("test", "parent moved on"),
            "engine",
        )
        .unwrap();
        assert_eq!(archived, 1);
    }
}

fn comparing(repaired: &'static str, verdict: Decision) -> VerdictReview {
    VerdictReview {
        repaired,
        verdict,
        calls: AtomicUsize::new(0),
    }
}

/// The shape that ended the request on mono#5153: the attempt was retired on
/// one commit, the revision's later run pushed another, and the revision was
/// archived before the next clean probe.
#[tokio::test]
async fn a_repair_run_again_after_its_attempt_was_retired_is_compared_and_merged_again() {
    let f = fixture(APPROVED);
    let fix = ci_fix_running_again(&f);
    fix.push_again(&f);
    fix.archive(&f);
    f.probe(PUSHED_AGAIN, "success");
    let review = comparing(PUSHED_AGAIN, Decision::Equivalent("Same approved behavior".into()));
    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
    capture_repair_detail(&f);

    assert_eq!(
        review.calls.load(Ordering::SeqCst),
        1,
        "the repaired patch is compared with the approved one before it is merged"
    );
    assert_eq!(f.github.merges(), [PUSHED_AGAIN]);
    assert!(f.standing().is_some());
}

/// Accounting for the commit is not approving it: the comparison still
/// decides, and a repair it does not accept is not merged.
#[tokio::test]
async fn a_repair_run_again_is_not_merged_when_the_comparison_does_not_accept_it() {
    let f = fixture(APPROVED);
    let fix = ci_fix_running_again(&f);
    fix.push_again(&f);
    f.probe(PUSHED_AGAIN, "success");
    let review = comparing(
        PUSHED_AGAIN,
        Decision::NeedsReview("src/feature.rs changes enrollment".into()),
    );
    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
    capture_repair_detail(&f);

    assert_eq!(review.calls.load(Ordering::SeqCst), 1);
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn with_the_kill_switch_off_a_repair_run_again_ends_the_request_as_it_did_before() {
    let f = fixture(APPROVED);
    f.db.set_merge_intent_durable_repair_evidence(false).unwrap();
    let fix = ci_fix_running_again(&f);
    fix.push_again(&f);
    f.probe(PUSHED_AGAIN, "success");
    f.settle().await;
    capture_repair_detail(&f);

    assert!(f.github.merges().is_empty());
    assert!(f.standing().is_none());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert_eq!(shown.detail.as_deref(), Some(ENDED_BEFORE_THE_MISSING_LINK));
}

/// Someone pushes after the repair finished. No run recorded that commit,
/// so the request ends without a comparison and says what the last recorded
/// commit was.
#[tokio::test]
async fn a_push_from_outside_after_the_repair_ends_the_request_and_names_the_last_recorded_commit() {
    let f = fixture(APPROVED);
    let fix = ci_fix_running_again(&f);
    fix.push_again(&f);
    f.probe(OUTSIDE, "success");
    let review = comparing(OUTSIDE, Decision::Equivalent("Same approved behavior".into()));
    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
    capture_repair_detail(&f);

    assert_eq!(
        review.calls.load(Ordering::SeqCst),
        0,
        "an unaccounted commit is not offered for comparison"
    );
    assert!(f.github.merges().is_empty());
    assert!(f.standing().is_none());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert_eq!(
        shown.detail.as_deref(),
        Some(
            "Review before merging again: the PR changed beyond what the automatic fixes account for \
             (aaaaaaa → ddddddd). Missing link: no automatic fix recorded pushing ddddddd. The last commit a fix \
             recorded is eeeeeee. 1 repair run ended without recording a commit."
        )
    );
}

/// The run finished at the PR's commit but never recorded where it started,
/// so nothing shows that it was the one that pushed.
#[tokio::test]
async fn a_repair_with_no_recorded_starting_commit_ends_the_request_and_says_so() {
    let f = fixture(APPROVED);
    let fix = ci_fix_running_again(&f);
    f.finish_pushing(&fix.second_run, &fix.revision, PUSHED_AGAIN);
    f.probe(PUSHED_AGAIN, "success");
    f.settle().await;
    capture_repair_detail(&f);

    assert!(f.github.merges().is_empty());
    let shown = f.on_card().unwrap();
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert_eq!(
        shown.detail.as_deref(),
        Some(
            format!(
                "{ENDED_BEFORE_THE_MISSING_LINK} Missing link: a repair run finished at eeeeeee but recorded no \
                 starting commit, so nothing shows that the run pushed it."
            )
            .as_str()
        )
    );
}

/// The second run was orphaned before it recorded anything, and the
/// revision was archived. The commit now on the PR has no record at all.
#[tokio::test]
async fn an_orphaned_repair_that_recorded_no_commit_ends_the_request_and_counts_the_silent_runs() {
    let f = fixture(APPROVED);
    let fix = ci_fix_running_again(&f);
    f.db.record_worker_failure(&fix.second_run.id, "worker disappeared")
        .unwrap();
    fix.archive(&f);
    f.probe(PUSHED_AGAIN, "success");
    f.settle().await;
    capture_repair_detail(&f);

    assert!(f.github.merges().is_empty());
    assert_eq!(
        f.on_card().unwrap().detail.as_deref(),
        Some(
            format!(
                "{ENDED_BEFORE_THE_MISSING_LINK} Missing link: no automatic fix recorded pushing eeeeeee. The last \
                 commit a fix recorded is bbbbbbb. 2 repair runs ended without recording a commit."
            )
            .as_str()
        )
    );
}

#[tokio::test]
async fn a_failed_attempt_does_not_account_for_an_outside_push() {
    let f = fixture(APPROVED);
    let requested = f.request_accepted(APPROVED);
    f.attempt_ended();
    let attempt = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_failed(&attempt, "worker_gave_up")
        .unwrap();
    f.db.clear_chore_blocked_merge_conflict(&f.candidate.work_item_id, PR)
        .unwrap();
    // Someone outside the engine pushes; the review of that head is clean.
    f.probe(OUTSIDE, "success");
    f.settle().await;
    capture_repair_detail(&f);

    assert!(f.github.merges().is_empty(), "the approval was for different content");
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, requested.id);
    assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
}

#[tokio::test]
async fn a_repair_receipt_does_not_authorize_an_unrelated_push() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let attempt = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&attempt, Some(FIXED)).unwrap();
    f.probe(OUTSIDE, "success");
    f.settle().await;
    capture_repair_detail(&f);

    assert!(f.github.merges().is_empty());
    let shown = f.on_card().unwrap();
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert!(
        shown
            .detail
            .unwrap()
            .contains("beyond what the automatic fixes account for")
    );
}

#[tokio::test]
async fn an_outside_push_before_retry_keeps_review_even_for_an_equivalent_patch() {
    let f = fixture(APPROVED);
    let fix = ci_fix_running_again(&f);
    f.db.set_execution_pr_head_before(&fix.second_run.id, OUTSIDE).unwrap();
    f.finish_pushing(&fix.second_run, &fix.revision, PUSHED_AGAIN);
    fix.archive(&f);
    f.probe(PUSHED_AGAIN, "success");
    let review = comparing(PUSHED_AGAIN, Decision::Equivalent("Same approved behavior".into()));
    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
    capture_repair_detail(&f);

    assert_eq!(review.calls.load(Ordering::SeqCst), 0);
    assert!(f.github.merges().is_empty());
    assert!(f.standing().is_none());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert_eq!(shown.detail.as_deref(), Some(format!(
        "{ENDED_BEFORE_THE_MISSING_LINK} Missing link: a repair run finished at eeeeeee, but its starting commit ddddddd is not connected to the approved commit by recorded automatic fixes."
    ).as_str()));
}

/// Preserve real settle output for the headless card/popover harness.
fn capture_repair_detail(f: &Fixture) {
    if let Ok(directory) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("repair-detail").replace("::", "-");
        std::fs::write(
            std::path::Path::new(&directory).join(format!("{name}.json")),
            serde_json::to_vec_pretty(&serde_json::json!({"task": f.task()})).unwrap(),
        )
        .unwrap();
    }
}
