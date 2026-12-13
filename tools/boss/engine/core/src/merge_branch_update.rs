//! Keep requested merges moving when GitHub requires an up-to-date branch.
use crate::merge_when_ready::{DirectMergeExecutor, MergeFailure};
use crate::work::{MergeIntentEnd, PendingMergeCheck, WorkDb};
use anyhow::{Context, Result, anyhow};
use boss_execution_contracts::ExecutionPublisher;
use boss_github::gh_runner::GhRunner;
use boss_observation_contracts::{
    OpenPrCiStatus, OpenPrMergeability, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};

/// Returning true prevents continuations from acting on this pass's old head.
pub async fn reconcile(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    executor: &dyn DirectMergeExecutor,
    enabled: bool,
) -> bool {
    match reconcile_inner(db, publisher, candidate, probe, executor, enabled).await {
        Ok(handled) => handled,
        Err(error) => {
            tracing::warn!(?error, work_item_id = %candidate.work_item_id, "could not update behind merge");
            // Do not submit a merge using an observation predating a possible update.
            true
        }
    }
}

async fn reconcile_inner(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    executor: &dyn DirectMergeExecutor,
    enabled: bool,
) -> Result<bool> {
    let Some(intent) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
        return Ok(false);
    };
    let PrLifecycleState::Open(open) = &probe.state else {
        return Ok(false);
    };
    if db.is_parked_or_assume_not(&candidate.work_item_id, "update behind merge") {
        return Ok(false);
    }
    if let (Some(observed), Some(approved)) = (probe.head_ref_oid.as_deref(), intent.approved_head_sha.as_deref())
        && let Some(age) = db.merge_branch_update_observation_age(&intent.id, observed, approved)?
    {
        if age >= 300 {
            pause(
                db,
                &intent.id,
                probe,
                "GitHub still reports the previous head five minutes after the branch update. Check the pull request, then request the merge again.",
            )?;
            publish(publisher, candidate).await;
        }
        return Ok(true);
    }
    if intent.reason.as_deref() == Some("updating_branch") {
        if db.merge_branch_update_expired(&intent.id)? {
            pause(
                db,
                &intent.id,
                probe,
                "The branch update did not return a confirmed head within five minutes. Check the pull request, then request the merge again.",
            )?;
            publish(publisher, candidate).await;
        }
        return Ok(true);
    }
    if !probe.raw_merge_state_status.eq_ignore_ascii_case("BEHIND") {
        return Ok(false);
    }
    if crate::ci_watch::auto_pr_maintenance_disabled(db, candidate, &probe.labels) {
        pause(
            db,
            &intent.id,
            probe,
            "This pull request needs an update from its base branch. Automatic PR maintenance is disabled. Update the branch, then request the merge again.",
        )?;
        publish(publisher, candidate).await;
        return Ok(true);
    }
    // BEHIND on a requested merge is GitHub's own up-to-date requirement
    // signal, including rulesets and repositories whose protection is not readable.
    if open.mergeability == OpenPrMergeability::Conflict {
        db.hold_merge_intent_for_repair(&intent.id)?;
        crate::merge_conflict_handoff::start_resolution_for_standing_request(
            db,
            &candidate.work_item_id,
            &candidate.pr_url,
            probe.base_ref_name.as_deref(),
        );
        publish(publisher, candidate).await;
        return Ok(true);
    }
    if open.mergeability != OpenPrMergeability::Clean || probe.in_merge_queue {
        return Ok(false);
    }
    if matches!(probe.review, PrReviewState::ChangesRequested { .. })
        || matches!(open.ci, OpenPrCiStatus::Failing { .. })
        || db.merge_intent_repair_pending(&intent)?
        || db.merge_conflict_resolution_requested(&candidate.work_item_id, &candidate.pr_url)?
    {
        return Ok(false);
    }
    let Some(head) = probe.head_ref_oid.as_deref().filter(|head| !head.is_empty()) else {
        return Ok(false);
    };
    let refusal = if !enabled {
        Some(
            "This pull request needs an update from its base branch. Automatic branch updates are disabled. Update the branch, then request the merge again.",
        )
    } else if accepted_update_head(db, candidate, &intent, head)? {
        None
    } else if db.merge_intent_repaired_head(&intent, head)?
        || db.merge_intent_review_fix_head_accounted(&intent, head)?
    {
        // The repair gate has not assessed this head yet. Leave the request
        // standing so settle can authorize it and record waiting_for_branch_update.
        return Ok(false);
    } else {
        Some(
            "The pull request changed before its branch could be updated. Review the new commits, then request the merge again.",
        )
    };
    if let Some(detail) = refusal {
        pause(db, &intent.id, probe, detail)?;
        publish(publisher, candidate).await;
        return Ok(true);
    }
    let base = probe.base_ref_name.as_deref().unwrap_or("the base branch");
    let detail =
        format!("Updating branch with {base}. GitHub requires the pull request to be up to date before merging.");
    if !db.reserve_merge_branch_update(&intent.id, head, &detail)? {
        // Another poll may have reserved or completed this update since our read.
        // Its reservation owns the write and its bounded settling window.
        let current = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?;
        if current.as_ref().is_none_or(|current| {
            current.id != intent.id
                || current.reason.as_deref() == Some("updating_branch")
                || current.approved_head_sha != intent.approved_head_sha
        }) {
            return Ok(true);
        }
        pause(
            db,
            &intent.id,
            probe,
            "The pull request is still behind its base branch. Automatic updates stopped at the limit of one attempt per head and three updates per merge request. Check the branch and request the merge again when ready.",
        )?;
        publish(publisher, candidate).await;
        return Ok(true);
    }
    db.observe_merge_lifecycle_detail(&candidate.work_item_id, "deferred", "updating_branch", Some(&detail));
    publish(publisher, candidate).await;
    // Authorization can be withdrawn while publication awaits.
    if db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
        .as_ref()
        .map(|i| &i.id)
        != Some(&intent.id)
    {
        return Ok(true);
    }
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        executor.update_branch(&candidate.pr_url, head),
    )
    .await
    .context("GitHub branch update timed out")
    .and_then(|result| result);
    match result {
        Ok(updated) => {
            db.finish_merge_branch_update(&intent.id, head, &updated)?;
            db.observe_merge_lifecycle_detail(
                &candidate.work_item_id,
                "deferred",
                "branch_update_ci",
                Some(&format!(
                    "Updated {head} to {updated}; waiting for checks on the new head."
                )),
            );
        }
        Err(error) if matches!(error.downcast_ref::<MergeFailure>(), Some(MergeFailure::Conflict)) => {
            db.hold_merge_intent_for_repair(&intent.id)?;
            crate::merge_conflict_handoff::start_resolution_for_standing_request(
                db,
                &candidate.work_item_id,
                &candidate.pr_url,
                probe.base_ref_name.as_deref(),
            );
        }
        Err(error) => {
            pause(
                db,
                &intent.id,
                probe,
                &format!(
                    "GitHub could not confirm the branch update: {error:#}. Check the pull request, then request the merge again."
                ),
            )?;
        }
    }
    publish(publisher, candidate).await;
    Ok(true)
}

/// GitHub may update this head: it is the originally approved commit, a
/// continuation already waiting for an update, or a head the repair gate
/// re-armed (auto-merge is live on `decided_head_sha`).
fn accepted_update_head(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    intent: &boss_protocol::MergeIntent,
    head: &str,
) -> Result<bool> {
    if intent.approved_head_sha.as_deref() == Some(head) {
        return Ok(true);
    }
    if intent.reason.as_deref() == Some("waiting_for_branch_update") && intent.decided_head_sha.as_deref() == Some(head)
    {
        return Ok(true);
    }
    Ok(intent.decided_head_sha.as_deref() == Some(head)
        && db
            .get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
            .is_some_and(|github| github.head_sha == head))
}

fn pause(db: &WorkDb, id: &str, probe: &PrLifecycleProbe, detail: &str) -> Result<()> {
    db.end_merge_intent(
        id,
        &MergeIntentEnd {
            status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
            reason: "branch_update_stopped",
            detail: Some(detail.into()),
            decided_head_sha: probe.head_ref_oid.clone(),
        },
    )?;
    Ok(())
}

async fn publish(publisher: &dyn ExecutionPublisher, candidate: &PendingMergeCheck) {
    publisher
        .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "merge_branch_update")
        .await;
}

/// Use the shared instrumented GitHub transport. MERGE preserves the approved
/// commits and the mutation pins the expected head; no admin or force option.
pub(crate) async fn update_on_github(runner: &dyn GhRunner, url: &str, head: &str) -> Result<String> {
    let response = runner
        .graphql(
            "query($url:URI!){resource(url:$url){... on PullRequest{id}}}",
            &[("url", url)],
            None,
        )
        .await
        .map_err(|error| anyhow!(error.message))?;
    let id = response
        .pointer("/data/resource/id")
        .and_then(|value| value.as_str())
        .context("missing pull request ID")?;
    let response = runner.graphql(
        "mutation($id:ID!,$head:GitObjectID!){updatePullRequestBranch(input:{pullRequestId:$id,expectedHeadOid:$head,updateMethod:MERGE}){pullRequest{headRefOid headRef{target{... on Commit{parents(first:3){nodes{oid}}}}}}}}",
        &[("id", id), ("head", head)], None,
    ).await.map_err(|error| {
        if error.message.to_ascii_lowercase().contains("conflict") {
            anyhow::Error::from(MergeFailure::Conflict)
        } else { anyhow!(error.message) }
    })?;
    let pr = response
        .pointer("/data/updatePullRequestBranch/pullRequest")
        .context("missing updated pull request")?;
    let updated = pr["headRefOid"].as_str().context("missing updated head")?;
    let parents = pr
        .pointer("/headRef/target/parents/nodes")
        .and_then(|value| value.as_array())
        .context("missing updated commit parents")?;
    anyhow::ensure!(
        updated != head && parents.len() == 2 && parents[0]["oid"].as_str() == Some(head),
        "GitHub did not confirm a base merge onto the expected head"
    );
    Ok(updated.into())
}

#[cfg(test)]
#[path = "merge_branch_update_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "merge_branch_update_transport_tests.rs"]
mod transport_tests;
