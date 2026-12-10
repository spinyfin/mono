//! The `single_review_pass` experiment's treatment: a PR family gets one
//! automated pre-merge review pass, so a head published by the revision that
//! fixes its findings is not reviewed again.
//!
//! Only automatic admission consults this. Manual reviews, the merge-intent
//! delta review and post-merge review do not. Every other later change
//! (CI-fix, merge-conflict, owner and external pushes) follows the normal
//! gates, comparing against the fix head where it is newer than the last
//! reviewed head.

use crate::feature_flags::FeatureFlagsStore;
use crate::work::{WorkDb, WorkExecution, WorkItem};
use crate::{BranchVerifier, CREATED_VIA_PR_REVIEW_PREFIX, ExecutionKind};

/// Whether the family rooted at `root` is in the treatment arm. Without the
/// experiment enabled every family is control.
fn treated(work_db: &WorkDb, flags: &FeatureFlagsStore, root: &str) -> bool {
    crate::family_is_treated(work_db, flags, root, boss_feature_flags::SINGLE_REVIEW_PASS_EXPERIMENT)
}

/// Whether the push `execution` is delivering is a review fix that the
/// treatment does not review. Decided from the producing task, because the
/// run's published head is not recorded until after the review gate.
pub(super) fn exempts_execution(
    work_db: &WorkDb,
    flags: &FeatureFlagsStore,
    execution: &WorkExecution,
    root: &str,
) -> bool {
    if execution.kind != ExecutionKind::RevisionImplementation || !treated(work_db, flags, root) {
        return false;
    }
    match work_db.get_work_item(&execution.work_item_id) {
        Ok(WorkItem::Task(task) | WorkItem::Chore(task)) => {
            task.created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX)
                && !task
                    .created_via
                    .starts_with(boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX)
        }
        Ok(_) => false,
        Err(err) => {
            tracing::warn!(
                root,
                ?err,
                "single_review_pass: producing task unreadable; reviewing as usual"
            );
            false
        }
    }
}

/// Whether `head` was published by a review fix that the treatment does not
/// review. For triggers that see a head rather than the run that pushed it.
pub(super) fn exempts_head(work_db: &WorkDb, flags: &FeatureFlagsStore, root: &str, head: &str) -> bool {
    treated(work_db, flags, root)
        && work_db.review_fix_published_head(root, head).unwrap_or_else(|err| {
            tracing::warn!(
                root,
                ?err,
                "single_review_pass: fix heads unreadable; reviewing as usual"
            );
            false
        })
}

/// [`exempts_head`] for an admission that has run none of the no-op gates, and
/// so would otherwise review a rebase of the unreviewed fix.
pub(super) async fn exempts_admission(
    work_db: &WorkDb,
    flags: &FeatureFlagsStore,
    verifier: &dyn BranchVerifier,
    root: &str,
    pr_url: &str,
    head: &str,
) -> bool {
    if super::run_done_declaration::merge_request_authorizes_review(work_db, flags, root, Some(head)) {
        return false;
    }
    if exempts_head(work_db, flags, root, head) {
        return true;
    }
    if !treated(work_db, flags, root) {
        return false;
    }
    let inputs = work_db
        .unreviewed_review_fix_head(root)
        .and_then(|fix_head| Ok((fix_head, work_db.resolve_repo_for_task(root)?)));
    match inputs {
        Ok((Some(fix_head), Some(repo))) => {
            crate::review_skip::clean_skip_baseline(verifier, &repo, pr_url, "pure_rebase", Some(&fix_head), Some(head))
                .await
                .is_some()
        }
        Ok(_) => false,
        Err(err) => {
            tracing::warn!(
                root,
                ?err,
                "single_review_pass: fix heads unreadable; reviewing as usual"
            );
            false
        }
    }
}

/// The no-op baseline for the push `execution` is delivering. A review fix that
/// is not reviewed is measured from the reviewed head: its own head may already
/// be recorded, and comparing it with itself would report a substantive fix as
/// a no-op. Every other push uses [`skip_baseline`].
pub(super) fn delivery_baseline(
    work_db: &WorkDb,
    flags: &FeatureFlagsStore,
    execution: &WorkExecution,
    root: &str,
    last_reviewed: Option<String>,
) -> Option<String> {
    if exempts_execution(work_db, flags, execution, root) {
        return last_reviewed;
    }
    skip_baseline(work_db, flags, root, last_reviewed)
}

/// The head a later push is compared with by the no-op gates. In the treatment
/// an unreviewed review-fix head stands in for the older reviewed one, so a
/// rebase of the fix does not bring the fix back to review.
pub(super) fn skip_baseline(
    work_db: &WorkDb,
    flags: &FeatureFlagsStore,
    root: &str,
    last_reviewed: Option<String>,
) -> Option<String> {
    if !treated(work_db, flags, root) {
        return last_reviewed;
    }
    match work_db.unreviewed_review_fix_head(root) {
        Ok(fix_head) => fix_head.or(last_reviewed),
        Err(err) => {
            tracing::warn!(
                root,
                ?err,
                "single_review_pass: fix heads unreadable; keeping the reviewed baseline"
            );
            last_reviewed
        }
    }
}
