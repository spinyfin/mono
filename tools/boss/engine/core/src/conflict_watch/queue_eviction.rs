//! Conflict remediation for a PR the merge queue evicted for a merge conflict.
//!
//! [`super::on_conflict_detected`] is driven by GitHub reporting the PR
//! `CONFLICTING`. A queue eviction is different evidence: the queue could not
//! build its merge commit, which happens when the PR conflicts with a change
//! merged or queued just ahead of it. GitHub can read the same head as
//! `MERGEABLE` for the whole episode, so a remediation that waits for GitHub
//! to agree never starts and the PR sits evicted until someone notices.
//!
//! This entry point acts on the queue's verdict directly. It opens one
//! attempt tagged [`CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION`] and spawns
//! the usual merge-conflict revision for it. Three things differ from the
//! GitHub-evidenced path, all because the PR head looks clean:
//!
//!   - the parent is not flipped to `blocked: merge_conflict` — the caller
//!     has already returned the card to Review with the queue's own reason;
//!   - the mechanical rebase rung is skipped, because its "already clean"
//!     exit would read a mergeable head as nothing to do;
//!   - the attempt is not retired by a clean mergeability probe until its
//!     revision has come to rest (`boss_work_db`'s signal retirement).
//!
//! Per-PR sequencing is the conflict lane's own: a live conflict revision or
//! an in-flight mechanical rung means the PR already has a writer, and
//! nothing is added.
//!
//! [`CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION`]: crate::work::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION

use boss_engine_merge_poller::QueueConflictHandoff;
use boss_execution_contracts::ExecutionPublisher;

use super::ConflictSpawn;
use crate::merge_poller::{PrLifecycleProbe, stored_pr_number};
use crate::work::{
    CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE, CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION, ConflictResolution,
    ConflictResolutionInsertInput, PendingMergeCheck, PrStateChecker, REVISION_CREATE_FAILED_REASON,
    REVISION_CREATE_TRANSIENT_REASON, WorkDb,
};

/// `failure_reason` stamped on an attempt this path ends to make room for a
/// fresh one.
const SUPERSEDED_REASON: &str = "superseded_by_queue_eviction";

/// Consecutive transient revision-creation failures tolerated for one PR head
/// before the eviction is reported as not started. A transient failure retries
/// on the next sweep without spending churn budget, so without a cap a fault
/// that never clears would add a ledger row every sweep indefinitely.
const MAX_TRANSIENT_CREATE_FAILURES: usize = 5;

fn not_started(reason: &str) -> QueueConflictHandoff {
    QueueConflictHandoff::NotStarted {
        reason: reason.to_owned(),
    }
}

fn retryable_failure(reason: &str) -> QueueConflictHandoff {
    QueueConflictHandoff::RetryableFailure {
        reason: reason.to_owned(),
    }
}

/// Project a PR with a standing merge request into the neutral resolving state
/// when a queue eviction hands it to conflict remediation.
async fn project_resolving_for_standing_request(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    base_branch: Option<&str>,
) {
    if crate::merge_conflict_handoff::start_resolution_for_standing_request(
        work_db,
        &candidate.work_item_id,
        &candidate.pr_url,
        base_branch,
    ) {
        publisher
            .publish_work_item_changed(
                &candidate.product_id,
                &candidate.work_item_id,
                "merge_conflict_resolution_requested",
            )
            .await;
    }
}

/// Ensure exactly one live conflict remediation exists for a PR the merge
/// queue evicted for a merge conflict. `probe` supplies the branch names,
/// SHAs and labels; its mergeability is deliberately not consulted.
/// `colliding_pr` names the queued sibling PR when Trunk's eviction comment
/// identified one.
pub async fn on_queue_conflict_eviction(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    colliding_pr: Option<u64>,
) -> QueueConflictHandoff {
    on_queue_conflict_eviction_with_notifier(
        work_db,
        publisher,
        pr_checker,
        candidate,
        probe,
        super::ConflictRevisionSpawnOptions {
            colliding_pr,
            use_small_agent_profile: false,
            live_worker_notifier: None,
            feature_flags: None,
        },
    )
    .await
}

pub(crate) async fn on_queue_conflict_eviction_with_notifier(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    options: super::ConflictRevisionSpawnOptions<'_>,
) -> QueueConflictHandoff {
    let colliding_pr = options.colliding_pr;
    if super::auto_pr_maintenance_disabled(work_db, candidate, &probe.labels) {
        return not_started("automatic PR maintenance is turned off for this PR");
    }
    match work_db.has_live_conflict_revision_for_pr(&candidate.pr_url) {
        Ok(true) => {
            project_resolving_for_standing_request(work_db, publisher, candidate, probe.base_ref_name.as_deref()).await;
            return QueueConflictHandoff::AlreadyInFlight;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "conflict_watch: could not check for a live conflict revision after a queue eviction",
            );
            return retryable_failure("the engine could not check whether a rebase is already in progress");
        }
    }
    if let Err(handoff) = clear_dead_attempts(work_db, candidate) {
        return handoff;
    }
    match consecutive_transient_failures(work_db, candidate, probe) {
        Ok(count) if count >= MAX_TRANSIENT_CREATE_FAILURES => {
            return not_started("creating the rebase task kept failing for this PR head");
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "conflict_watch: could not count earlier rebase-task failures after a queue eviction",
            );
            return retryable_failure("the engine could not check earlier rebase attempts");
        }
    }
    let attempt = match insert_attempt(work_db, candidate, probe) {
        Ok(attempt) => attempt,
        Err(handoff) => return handoff,
    };
    // Conflict pre-empts CI: a CI-fix attempt still open for this PR would
    // race the rebase for the same branch.
    super::supersede_stale_ci_remediation(work_db, publisher, candidate).await;
    let outcome = super::spawn_conflict_revision_for_queue_eviction(
        work_db, publisher, pr_checker, candidate, probe, &attempt, options,
    )
    .await;
    match outcome {
        ConflictSpawn::Spawned => {
            project_resolving_for_standing_request(work_db, publisher, candidate, probe.base_ref_name.as_deref()).await;
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                attempt_id = %attempt.id,
                ?colliding_pr,
                "conflict_watch: spawned a merge-conflict revision for a queue conflict eviction",
            );
            QueueConflictHandoff::RevisionSpawned
        }
        ConflictSpawn::Absorbed { revision_task_id } => {
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                attempt_id = %attempt.id,
                absorbing_revision_id = %revision_task_id,
                ?colliding_pr,
                "conflict_watch: existing revision on PR absorbed queue conflict eviction",
            );
            QueueConflictHandoff::AlreadyInFlight
        }
        ConflictSpawn::Deferred => retryable_failure("the rebase task could not be created"),
        ConflictSpawn::Transient => retryable_failure("the rebase task could not be created"),
        ConflictSpawn::Refused(why) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                attempt_id = %attempt.id,
                reason = %why,
                "conflict_watch: the revision gate refused a queue-eviction conflict revision",
            );
            not_started(&format!("the rebase task could not be created: {why}"))
        }
    }
}

/// A live attempt owns the PR; a dead `pending` one (no worker, no rung) is
/// ended so it cannot shadow the attempt about to be opened.
fn clear_dead_attempts(work_db: &WorkDb, candidate: &PendingMergeCheck) -> Result<(), QueueConflictHandoff> {
    let could_not_check = |err: anyhow::Error| {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            ?err,
            "conflict_watch: could not inspect open conflict attempts after a queue eviction",
        );
        retryable_failure("the engine could not check whether a rebase is already in progress")
    };
    let active = work_db
        .active_conflict_resolutions_for_work_item(&candidate.work_item_id)
        .map_err(could_not_check)?;
    for attempt in active.iter().filter(|a| a.event_source != "speculative_predicted") {
        if work_db
            .conflict_attempt_holds_live_worker(attempt)
            .map_err(could_not_check)?
        {
            return Err(QueueConflictHandoff::AlreadyInFlight);
        }
        work_db
            .abandon_conflict_resolution_for_supersede(&attempt.id, SUPERSEDED_REASON)
            .map_err(|err| {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    attempt_id = %attempt.id,
                    ?err,
                    "conflict_watch: failed to end a dead conflict attempt superseded by a queue eviction",
                );
                retryable_failure("the engine could not end an earlier rebase attempt")
            })?;
        super::close_superseded_moot_revision(
            work_db,
            &candidate.work_item_id,
            attempt.revision_task_id.as_deref(),
            "superseded: the merge queue evicted the PR for a conflict and a fresh attempt replaces this one",
        );
    }
    Ok(())
}

/// Insert the attempt row, freeing a finished row that still holds this
/// `(base, head)` key once. The key repeats whenever the previous fix left
/// the head where it was — a rebase that found the branch already current,
/// or a success the queue has now contradicted.
fn insert_attempt(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> Result<ConflictResolution, QueueConflictHandoff> {
    let insert = || {
        work_db.insert_conflict_resolution_with_source(
            ConflictResolutionInsertInput {
                product_id: candidate.product_id.clone(),
                work_item_id: candidate.work_item_id.clone(),
                pr_url: candidate.pr_url.clone(),
                pr_number: stored_pr_number(&candidate.pr_url).unwrap_or(0),
                head_branch: probe.head_ref_name.as_deref().unwrap_or("").to_owned(),
                base_branch: probe.base_ref_name.as_deref().unwrap_or("").to_owned(),
                base_sha_at_trigger: probe.base_ref_oid.clone(),
                head_sha_before: probe.head_ref_oid.clone(),
            },
            CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION,
        )
    };
    let record_failed = |err: anyhow::Error| {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            ?err,
            "conflict_watch: failed to record a conflict attempt for a queue eviction",
        );
        retryable_failure("the engine could not record the rebase attempt")
    };
    let attempt = match insert().map_err(record_failed)? {
        Some(attempt) => attempt,
        None => {
            // A churn-stopped row is freed too: the insert's own churn guard
            // decides afresh, so a stop from hours ago cannot pin this head.
            // Any failure to inspect or free a holder is the database's, not
            // a durable verdict, so it is retried rather than reported.
            let release_failed = |what: &str, id: &str, err: anyhow::Error| {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    attempt_id = %id,
                    ?err,
                    "conflict_watch: {what} for a queue eviction",
                );
                retryable_failure("the engine could not clear an earlier rebase attempt for this PR head")
            };
            let holders = key_holders(work_db, candidate, probe)
                .map_err(|err| release_failed("could not list attempts", "", err))?;
            // An attempt the revision gate refused is a standing verdict for
            // this head: another attempt would be refused the same way, so
            // report it instead of adding a ledger row per sweep.
            if let Some(refused) = holders.iter().find(|row| {
                row.status == "abandoned"
                    && row
                        .failure_reason
                        .as_deref()
                        .is_some_and(|reason| reason.starts_with(REVISION_CREATE_FAILED_REASON))
            }) {
                let detail = refused
                    .failure_reason
                    .as_deref()
                    .and_then(|reason| reason.split_once(": ").map(|(_, rest)| rest))
                    .unwrap_or("the revision could not be created");
                return Err(not_started(&format!("the rebase task could not be created: {detail}")));
            }
            for row in holders {
                // A failed attempt, or one whose revision could not be created
                // for a transient reason, keeps its status and reason: the
                // insert's churn guard counts the former and ignores the
                // latter, so only the key is freed.
                let create_transient = row
                    .failure_reason
                    .as_deref()
                    .is_some_and(|reason| reason.starts_with(REVISION_CREATE_TRANSIENT_REASON));
                let freed = match row.status.as_str() {
                    "succeeded" => work_db.invalidate_stale_succeeded_conflict_resolution(&row.id, SUPERSEDED_REASON),
                    "failed" => work_db.release_conflict_resolution_key(&row.id),
                    "abandoned" if create_transient => work_db.release_conflict_resolution_key(&row.id),
                    "abandoned" => work_db.abandon_conflict_resolution_for_supersede(&row.id, SUPERSEDED_REASON),
                    _ => continue,
                };
                freed.map_err(|err| {
                    release_failed("failed to free a finished attempt holding this PR head", &row.id, err)
                })?;
            }
            // Every holder was inspected and freed without error, so a second
            // collision is durable, not a reason to retry forever.
            insert()
                .map_err(record_failed)?
                .ok_or_else(|| not_started("an earlier rebase attempt for this exact PR head could not be cleared"))?
        }
    };
    if attempt.status == "abandoned" {
        return Err(not_started(
            if attempt.failure_reason.as_deref() == Some(crate::work::MERGE_REQUEST_LIMIT_REASON) {
                "Boss resolved conflicts ten times for this request; request the merge again"
            } else {
                "too many rebase attempts were made for this PR in the last hour"
            },
        ));
    }
    Ok(attempt)
}

/// Every attempt row of the work item that occupies this probe's
/// `(base, head)` key. A lookup error is returned, never read as "no holders".
fn key_holders(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> anyhow::Result<Vec<ConflictResolution>> {
    let mut rows = work_db.list_conflict_resolutions(None, &[], Some(&candidate.work_item_id), None)?;
    // The listing leaves Merge-click rebase rows out; they share the key space.
    rows.extend(
        work_db
            .latest_conflict_resolution_for_source(&candidate.work_item_id, CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE)?,
    );
    rows.retain(|row| {
        row.base_sha_at_trigger.is_some()
            && row.base_sha_at_trigger == probe.base_ref_oid
            && row.head_sha_before == probe.head_ref_oid
    });
    Ok(rows)
}

fn created_secs(row: &ConflictResolution) -> i64 {
    row.created_at.parse().unwrap_or(0)
}

/// Consecutive transient revision-creation failures already recorded for this
/// PR head: the transient rows newer than the newest attempt that ended any
/// other way.
fn consecutive_transient_failures(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> anyhow::Result<usize> {
    let rows = work_db.list_conflict_resolutions(None, &[], Some(&candidate.work_item_id), None)?;
    let on_head = |row: &&ConflictResolution| {
        row.event_source == CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION && row.head_sha_before == probe.head_ref_oid
    };
    let is_transient = |row: &ConflictResolution| {
        row.status == "abandoned"
            && row
                .failure_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with(REVISION_CREATE_TRANSIENT_REASON))
    };
    let newest_other = rows
        .iter()
        .filter(on_head)
        .filter(|row| !is_transient(row))
        .map(created_secs)
        .max();
    Ok(rows
        .iter()
        .filter(on_head)
        .filter(|row| is_transient(row))
        .filter(|row| newest_other.is_none_or(|other| created_secs(row) > other))
        .count())
}
