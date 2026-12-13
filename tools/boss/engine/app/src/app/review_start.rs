//! Explicit review-start admission and PR-number disambiguation.

use super::*;

/// `bossctl review start --pr <n>`: re-enqueue the automated review
/// pipeline on demand, using the same batch admission as automatic review.
pub(super) async fn handle_trigger_pr_review(ctx: Dispatch, req: FrontendRequest) {
    handle_trigger_pr_review_with(
        ctx,
        req,
        boss_engine_completion::review_admission::fetch_review_admission_metadata,
    )
    .await;
}

async fn handle_trigger_pr_review_with<F, Fut>(ctx: Dispatch, req: FrontendRequest, fetch_metadata: F)
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<serde_json::Value>>,
{
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::TriggerPrReview { pr_number, repo } = req else {
        unreachable!()
    };
    {
        let matches = match work_db.find_work_items_by_pr(pr_number) {
            Ok(matches) => matches,
            Err(err) => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::WorkError {
                        message: err.to_string(),
                    },
                );
                return;
            }
        };
        // Repo filter (when given) matches by substring against the PR
        // URL — same disambiguation shape `boss task by-pr --repo` uses:
        // the same PR number can exist in more than one repo, and the PR
        // URL (not any per-task repo override) is authoritative for which
        // repo a PR lives in.
        let matches: Vec<_> = match repo.as_deref().filter(|r| !r.is_empty()) {
            Some(repo_filter) => matches
                .into_iter()
                .filter(|m| m.owner.pr_url.as_deref().is_some_and(|url| url.contains(repo_filter)))
                .collect(),
            None => matches,
        };
        let matches = match collapse_to_cycle_roots(&work_db, matches) {
            Ok(matches) => matches,
            Err(err) => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::WorkError {
                        message: err.to_string(),
                    },
                );
                return;
            }
        };
        let owner = match matches.len() {
            0 => {
                let scope = repo
                    .as_deref()
                    .map(|r| format!(" in a repo matching {r:?}"))
                    .unwrap_or_default();
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::WorkError {
                        message: format!("no work item bound to PR #{pr_number}{scope}"),
                    },
                );
                return;
            }
            1 => matches.into_iter().next().expect("len checked == 1"),
            n => {
                let urls: Vec<&str> = matches.iter().filter_map(|owner| owner.pr_url.as_deref()).collect();
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::WorkError {
                        message: format!(
                            "PR #{pr_number} is ambiguous across {n} repos ({}) — pass --repo to disambiguate",
                            urls.join(", ")
                        ),
                    },
                );
                return;
            }
        };
        let result = admit_or_requeue_review(
            &work_db,
            &owner,
            usize::from(server_state.review_pool_size),
            fetch_metadata,
        )
        .await
        .and_then(|dispatch| match dispatch {
            boss_work_db::ReviewBatchDispatch::Created { batch, executions } => {
                BatchOutcome::new(batch, executions, false)
            }
            boss_work_db::ReviewBatchDispatch::ExistingBatch { batch, executions } => {
                work_db.reevaluate_review_batch_for_pool(&batch.id, usize::from(server_state.review_pool_size))?;
                let executions = executions
                    .iter()
                    .map(|execution| work_db.get_execution(&execution.id))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                BatchOutcome::new(batch, executions, true)
            }
            other => {
                anyhow::bail!("cannot start review batch: unexpected admission outcome {other:?}")
            }
        });
        match result {
            Ok(outcome) => {
                let execution = outcome.execution();
                let (batch_id, batch_generation, batch_execution_ids, already_active) = outcome.batch_fields();
                tracing::info!(
                    work_item_id = %owner.id,
                    execution_id = %execution.id,
                    pr_number,
                    already_active,
                    "review start: dispatched pr_review",
                );
                server_state.execution_coordinator.kick();
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::PrReviewTriggered {
                        execution,
                        work_item_id: owner.id,
                        pr_url: owner.pr_url.unwrap_or_default(),
                        batch_id,
                        batch_generation,
                        batch_execution_ids,
                        already_active,
                    },
                );
            }
            Err(err) => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::WorkError {
                        message: err.to_string(),
                    },
                );
            }
        }
    }
}

async fn admit_or_requeue_review<F, Fut>(
    db: &WorkDb,
    owner: &Task,
    pool: usize,
    fetch_metadata: F,
) -> anyhow::Result<boss_work_db::ReviewBatchDispatch>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<serde_json::Value>>,
{
    db.refuse_if_parked(&owner.id)?;
    let url = owner
        .pr_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("task has no PR URL"))?;
    let metadata = fetch_metadata(url.to_owned())
        .await
        .map_err(|err| anyhow::anyhow!("cannot start review batch: PR metadata unavailable: {err}"))?;
    // A merged PR cannot admit another pre-merge review, but its existing
    // safety-net reviewer needs the same explicit recovery path. Bind to the
    // actual merge commit so an old batch is never retargeted or duplicated.
    if metadata.get("state").and_then(serde_json::Value::as_str) == Some("MERGED")
        && let Some(merge_sha) = metadata.pointer("/mergeCommit/oid").and_then(serde_json::Value::as_str)
        && let Some(batch) = db
            .review_batches_for_cycle_root(&db.resolve_review_cycle_root(&owner.id)?)?
            .into_iter()
            .find(|batch| {
                batch.pr_url == url
                    && batch.phase == boss_protocol::ReviewBatchPhase::PostMerge
                    && batch.target_sha == merge_sha
                    && matches!(
                        batch.status,
                        boss_protocol::ReviewBatchStatus::Collecting | boss_protocol::ReviewBatchStatus::Supervising
                    )
            })
    {
        db.record_explicit_launch(&batch.cycle_root_id)?;
        let executions = db
            .review_batch_members(&batch.id)?
            .into_iter()
            .filter_map(|member| member.execution_id)
            .map(|id| db.get_execution(&id))
            .collect::<anyhow::Result<Vec<_>>>()?;
        return Ok(boss_work_db::ReviewBatchDispatch::ExistingBatch { batch, executions });
    }
    boss_engine_completion::review_admission::admit_review(db, &owner.id, Some(url), pool, |_| async { Ok(metadata) })
        .await
}

/// Collapse work items sharing one PR to that PR's review-cycle root.
///
/// A task and its revisions all carry the same `pr_url`, but review batches
/// are keyed on the non-revision chain root, so several matches for one
/// (repo, PR) are one target, not an ambiguity. Only matches resolving to
/// different roots remain as candidates.
fn collapse_to_cycle_roots(
    work_db: &boss_work_db::WorkDb,
    matches: Vec<boss_work_db::PrWorkItemMatch>,
) -> anyhow::Result<Vec<Task>> {
    let mut by_root: Vec<(String, Task)> = Vec::new();
    for found in matches {
        let owner = found.owner;
        let root_id = work_db.resolve_review_cycle_root(&owner.id)?;
        match by_root.iter_mut().find(|(id, _)| *id == root_id) {
            // Prefer the root itself over a revision as the representative.
            Some((_, existing)) => {
                if owner.id == root_id {
                    *existing = owner;
                }
            }
            None => by_root.push((root_id, owner)),
        }
    }
    Ok(by_root.into_iter().map(|(_, owner)| owner).collect())
}

/// One admitted batch and whether it was freshly created or reused, carrying
/// enough to report both the arbitrary leaf `execution` (legacy shape) and
/// the full membership (fanout-aware shape).
struct BatchOutcome {
    batch: boss_work_db::ReviewBatch,
    executions: Vec<boss_work_db::WorkExecution>,
    already_active: bool,
}

impl BatchOutcome {
    fn new(
        batch: boss_work_db::ReviewBatch,
        executions: Vec<boss_work_db::WorkExecution>,
        already_active: bool,
    ) -> Result<Self, anyhow::Error> {
        if executions.is_empty() {
            anyhow::bail!("review batch has no executions");
        }
        Ok(Self {
            batch,
            executions,
            already_active,
        })
    }
    /// An arbitrary (first) leaf execution — kept for callers that only care
    /// whether *something* is running, not full fan-out membership.
    fn execution(&self) -> boss_work_db::WorkExecution {
        self.executions[0].clone()
    }

    fn batch_fields(&self) -> (Option<String>, Option<i64>, Vec<String>, bool) {
        (
            Some(self.batch.id.clone()),
            Some(self.batch.generation),
            self.executions.iter().map(|execution| execution.id.clone()).collect(),
            self.already_active,
        )
    }
}

#[cfg(test)]
#[path = "review_start_tests.rs"]
mod tests;
