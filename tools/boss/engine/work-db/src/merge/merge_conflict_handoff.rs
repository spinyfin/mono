//! Hand a conflict found while a merge was requested to conflict resolution.
//!
//! However the engine learns that a PR with a standing merge request
//! conflicts (GitHub's typed refusal of the request, a probe that reads the
//! PR as conflicting while the request waits for checks, or a queue
//! eviction), the person is never asked to resolve it. The card enters the
//! resolving state; the conflict watcher turns that into a revision (and
//! declines when one is already running or queued, so repeated signals never
//! duplicate one), and the merge poller continues the request once the
//! conflict is resolved.
//!
//! This module holds the database half of that hand-off so both the app's
//! Merge handler and the poller-driven continuations share one rule.

use crate::{ConflictDeferralEnd, WorkDb};

/// What the caller knows about a conflict on a PR with a merge request.
pub struct ConflictEvidence<'a> {
    /// The conflict is established (GitHub's mergeability, or its typed
    /// refusal of the request). Otherwise resolution starts only for a
    /// conflict the ledger was already holding back.
    pub confirmed: bool,
    /// The PR's base branch when the caller knows it.
    pub base_branch: Option<&'a str>,
    /// The PR's current head SHA when the caller probed it, so recording a
    /// standing merge request stamps `approved_head_sha` even if the poller
    /// has not yet written `tasks.pr_head_sha`.
    pub head_sha: Option<&'a str>,
}

/// A conflict that was handed to resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionHandoff {
    /// The base branch the resolution rebases onto.
    pub base_branch: String,
    /// A resolution was already running or queued, so the watcher adds none.
    pub resolution_already_running: bool,
}

/// Put the card into the resolving state for `pr_url` and release any
/// conflict the ledger was holding back for this request. Returns `None` when
/// the card could not enter the resolving state (so the caller keeps its
/// error), when it is already resolving, or when the conflict is unconfirmed
/// and nothing was deferred. Already-resolving observations perform no writes.
///
/// This never creates a revision and never records or ends the merge request:
/// the caller owns the request it is keeping.
pub fn start_resolution(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    evidence: &ConflictEvidence<'_>,
) -> Option<ResolutionHandoff> {
    start_resolution_inner(work_db, work_item_id, pr_url, evidence, false)
}

/// Start confirmed conflict resolution only when a standing merge request
/// already exists for `pr_url`. Callers keep their own publication of the
/// board change; this is the shared policy for the poller, conflict watcher,
/// and queue-eviction paths.
pub fn start_resolution_for_standing_request(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    base_branch: Option<&str>,
) -> bool {
    if !matches!(work_db.active_merge_intent(work_item_id, pr_url), Ok(Some(_))) {
        return false;
    }
    start_resolution(
        work_db,
        work_item_id,
        pr_url,
        &ConflictEvidence {
            confirmed: true,
            base_branch,
            head_sha: None,
        },
    )
    .is_some()
}

/// Like [`start_resolution`], but also records (or replaces) the standing
/// `merge_intents` row in the same database transaction. If either write fails,
/// neither takes effect and `None` is returned.
pub fn start_resolution_with_intent(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    evidence: &ConflictEvidence<'_>,
) -> Option<ResolutionHandoff> {
    start_resolution_inner(work_db, work_item_id, pr_url, evidence, true)
}

fn start_resolution_inner(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    evidence: &ConflictEvidence<'_>,
    record_intent: bool,
) -> Option<ResolutionHandoff> {
    let deferral = match work_db.open_conflict_deferral(work_item_id) {
        Ok(deferral) => deferral.filter(|deferral| deferral.pr_url == pr_url),
        Err(err) => {
            tracing::warn!(%work_item_id, ?err, "merge conflict: could not read the deferred conflict");
            None
        }
    };
    if deferral.is_none() && !evidence.confirmed {
        return None;
    }
    let base_branch = deferral
        .as_ref()
        .map(|deferral| deferral.base_branch.as_str())
        .filter(|base| !base.is_empty())
        .or(evidence.base_branch.filter(|base| !base.is_empty()))
        .map(str::to_owned)
        .or_else(|| {
            work_db
                .latest_conflict_attempt_for_work_item(work_item_id)
                .ok()
                .flatten()
                .filter(|attempt| attempt.pr_url == pr_url && !attempt.base_branch.is_empty())
                .map(|attempt| attempt.base_branch)
        })
        .unwrap_or_else(|| "main".to_owned());
    if !record_intent && work_db.merge_conflict_resolution_requested(work_item_id, pr_url).ok()? {
        return None;
    }
    let started = if record_intent {
        work_db.start_merge_conflict_resolution_with_intent_at_head(
            work_item_id,
            pr_url,
            &base_branch,
            evidence.head_sha,
        )
    } else {
        work_db.start_merge_conflict_resolution(work_item_id, pr_url, &base_branch)
    };
    match started {
        Ok(true) => {}
        Ok(false) => return None,
        Err(err) => {
            tracing::warn!(%work_item_id, ?err, "merge conflict: could not start resolution for the merge request");
            return None;
        }
    }
    if deferral.is_some()
        && let Err(err) = work_db.end_conflict_deferral(work_item_id, ConflictDeferralEnd::MergeRequested)
    {
        // The durable request also releases the deferral on the next watcher pass.
        tracing::warn!(%work_item_id, %pr_url, ?err, "merge conflict: deferred conflict will be released by the poller");
    }
    Some(ResolutionHandoff {
        base_branch,
        resolution_already_running: work_db.has_live_conflict_revision_for_pr(pr_url).unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorkItemPatch;

    const PR: &str = "https://github.com/example/repo/pull/42";

    fn in_review_chore() -> (WorkDb, String) {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Handoff");
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Standing request");
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        (db, task.id)
    }

    #[test]
    fn standing_request_helper_projects_only_when_a_merge_request_exists() {
        let (db, id) = in_review_chore();
        assert!(
            !start_resolution_for_standing_request(&db, &id, PR, Some("main")),
            "no standing request: do not project resolving"
        );
        assert!(!db.merge_conflict_resolution_requested(&id, PR).unwrap());

        db.record_merge_intent(&id, PR, Some("head")).unwrap();
        assert!(start_resolution_for_standing_request(&db, &id, PR, Some("release")));
        assert!(db.merge_conflict_resolution_requested(&id, PR).unwrap());
        let crate::WorkItem::Chore(task) = db.get_work_item(&id).unwrap() else {
            panic!("chore");
        };
        assert_eq!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
        let detail = task.merge_queue_detail.expect("status label");
        assert!(detail.contains("Resolving conflicts with release"), "{detail}");
    }

    #[test]
    fn standing_request_helper_does_not_reproject_an_already_resolving_card() {
        let (db, id) = in_review_chore();
        db.record_merge_intent(&id, PR, Some("head")).unwrap();
        assert!(start_resolution_for_standing_request(&db, &id, PR, Some("main")));
        assert!(
            !start_resolution_for_standing_request(&db, &id, PR, Some("main")),
            "already resolving: callers must not publish again"
        );
        assert!(db.merge_conflict_resolution_requested(&id, PR).unwrap());
    }
}
