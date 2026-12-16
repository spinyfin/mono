use std::collections::HashMap;

use crate::ExecutionPublisher;
use crate::ci_watch;
use crate::host::SweepHost;
use crate::probe::{OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState};
use crate::sweep::update_pr_poll_state;
use crate::work::{PendingMergeCheck, WorkDb};

/// Probe an item held for an owner question only to retire a moot CI-fix or
/// withdraw a progression question whose PR premises no longer hold. While the
/// question stays open, its hold stays and the item is not admitted to
/// [`crate::sweep::sweep_one`].
pub(crate) async fn observe_awaiting_answer_pr_state(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    host: Option<&dyn SweepHost>,
    candidate: &PendingMergeCheck,
    probe_results: &HashMap<String, std::result::Result<PrLifecycleProbe, String>>,
    caller: &'static str,
) {
    if !work_db.feature_flag_enabled(boss_feature_flags::PROGRESSION_QUESTION_PREMISE_WITHDRAWAL_FLAG, true) {
        return;
    }
    let probe_result = match probe_results.get(&candidate.pr_url) {
        Some(Ok(state)) => state,
        _ => return,
    };
    let open = match &probe_result.state {
        PrLifecycleState::Open(open) => open,
        PrLifecycleState::Merged | PrLifecycleState::ClosedUnmerged => {
            let terminal = match &probe_result.state {
                PrLifecycleState::Merged => "merged",
                PrLifecycleState::ClosedUnmerged => "closed",
                PrLifecycleState::Open(_) => unreachable!(),
            };
            if work_db
                .withdraw_progression_question_for_terminal_pr(&candidate.work_item_id, terminal)
                .unwrap_or(false)
            {
                publisher
                    .publish_work_item_changed(
                        &candidate.product_id,
                        &candidate.work_item_id,
                        "progression_question_withdrawn",
                    )
                    .await;
            }
            return;
        }
    };
    let known_queue = retire_moot_revisions(work_db, publisher, host, candidate, probe_result, open)
        .await
        .then_some(None);
    update_pr_poll_state(work_db, publisher, candidate, probe_result, known_queue, caller).await;
}

/// Close engine-created conflict / CI-fix revisions made moot by the probe.
///
/// `on_resolved` / `on_ci_resolved` only run while the parent still carries a
/// blocking signal and only see the *active* attempt, so a revision parked
/// after its attempt ended (e.g. `retriggered`, `failed`) keeps the parent in
/// Review > Blocked on a PR that has since recovered. Runs once per open
/// probe, outside the mergeability routing, so a PR that is both conflicting
/// and CI-green still has its stale CI-fix revision closed. The conflict-side
/// sweep needs a definitive `Clean` mergeability; `Unknown` and `Conflict`
/// leave conflict revisions alone. Publishes a work-item invalidation when
/// anything was archived, since neither retire path notifies the board.
///
/// A green head also retires CI-fix attempts that are still *active* but can
/// no longer run (`ci_watch::retire_moot_pending_ci_fixes`). Returns whether
/// any was, so the caller does not write the PR's poll state from a snapshot
/// of an attempt that has just ended.
pub(crate) async fn retire_moot_revisions(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    host: Option<&dyn SweepHost>,
    candidate: &PendingMergeCheck,
    probe_result: &PrLifecycleProbe,
    open: &OpenPrStatus,
) -> bool {
    let mut closed = 0;
    let mut attempts_retired = 0;
    if open.mergeability == OpenPrMergeability::Clean
        && let Some(host) = host
    {
        closed += host.retire_moot_conflict_revisions(work_db, candidate, &probe_result.labels);
    }
    if matches!(open.ci, OpenPrCiStatus::Clean) {
        closed += ci_watch::retire_moot_ci_fix_revisions(work_db, candidate, &probe_result.labels);
        if work_db.feature_flag_enabled(boss_feature_flags::MOOT_CI_FIX_RETIREMENT_FLAG, true) {
            attempts_retired = ci_watch::retire_moot_pending_ci_fixes(
                work_db,
                publisher,
                candidate,
                open.mergeability == OpenPrMergeability::Conflict,
            )
            .await;
        }
    }
    if closed + attempts_retired > 0 {
        publisher
            .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "moot_revisions_closed")
            .await;
    }
    attempts_retired > 0
}
