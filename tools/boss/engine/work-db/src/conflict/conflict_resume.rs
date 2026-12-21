//! Resume handling and churn-guard reset when an owner resumes a blocked
//! revision or merge-conflict remediation episode.

use boss_protocol::{
    CREATED_VIA_MERGE_CONFLICT_PREFIX, ChoiceDisposition, DispatchAdmissionEntryPoint, ExecutionKind, ExecutionStatus,
    LAST_STATUS_ACTOR_HUMAN, OperatorQuestionView, RequestExecutionInput, TaskKind, TaskStatus,
};
use rusqlite::{Connection, OptionalExtension, params};

use crate::*;

const CONFLICT_CHURN_RESET_WATERMARK_PREFIX: &str = "conflict_churn_reset_watermark:";

/// Composite watermark `(created_at, rowid)` recorded when a human explicitly
/// resumes conflict work on a PR chain.
///
/// Comparing `created_at` first keeps the watermark durable across table-rebuild
/// migrations that may renumber `rowid` on a `TEXT`-PK table, while `rowid`
/// breaks ties for multiple attempts inserted within the same integer second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HumanChurnResetWatermark {
    pub created_at: i64,
    pub rowid: i64,
}

fn churn_reset_metadata_key(work_item_id: &str) -> String {
    format!("{CONFLICT_CHURN_RESET_WATERMARK_PREFIX}{work_item_id}")
}

fn parse_churn_reset_watermark(raw: &str) -> Option<HumanChurnResetWatermark> {
    let (ts, rowid) = raw.split_once(':')?;
    Some(HumanChurnResetWatermark {
        created_at: ts.parse::<i64>().ok()?,
        rowid: rowid.parse::<i64>().ok()?,
    })
}

/// Latest `(created_at, rowid)` watermark waived by an explicit human resume
/// for `work_item_id` (or `None` when no human resume has occurred).
///
/// Only attempts inserted *after* this watermark count toward
/// [`CHURN_GUARD_THRESHOLD`], so a human explicitly choosing `resume` resets
/// the repeated-attempts stop for that retry while preserving the cap if 3 new
/// attempts fail again after the resume.
pub(crate) fn human_conflict_churn_reset_watermark_on(
    conn: &Connection,
    work_item_id: &str,
) -> Result<Option<HumanChurnResetWatermark>> {
    let key = churn_reset_metadata_key(work_item_id);
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [&key], |row| row.get(0))
        .optional()?;
    Ok(raw.as_deref().and_then(parse_churn_reset_watermark))
}

pub(crate) fn is_merge_conflict_revision(task: &Task) -> bool {
    task.kind == TaskKind::Revision
        && task
            .created_via
            .strip_prefix(CREATED_VIA_MERGE_CONFLICT_PREFIX)
            .is_some_and(|id| !id.trim().is_empty())
}

/// True when `task` is either a `merge-conflict:` revision or a root item
/// currently `blocked: merge_conflict`.
pub(crate) fn is_conflict_work_item(task: &Task) -> bool {
    is_merge_conflict_revision(task)
        || (task.kind != TaskKind::Revision
            && task.status == TaskStatus::Blocked
            && task.blocked_reason.as_deref() == Some("merge_conflict"))
}

fn has_open_conflict_remediation_stopped_attention(conn: &Connection, work_item_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM work_attention_items
              WHERE work_item_id = ?1
                AND kind = ?2
                AND status = 'open'
         )",
        params![work_item_id, CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Record that a human explicitly chose to retry/resume conflict work on
/// `work_item_id` (or one of its revision descendants).
///
/// Advances `conflict_churn_reset_watermark:<root_id>` to the root's latest
/// `(created_at, rowid)` in `conflict_resolutions`, releases any prior
/// `churn_threshold_exceeded` row's `(work_item_id, base_sha_at_trigger,
/// head_sha_before)` UNIQUE slot without altering its `status` or
/// `failure_reason`, and resolves `conflict_remediation_stopped` attention on
/// the root.
pub(crate) fn record_human_conflict_churn_reset_on(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
) -> Result<Option<(String, HumanChurnResetWatermark)>> {
    let root_id = chain_root(conn, work_item_id).unwrap_or_else(|_| work_item_id.to_owned());
    let latest: Option<(i64, i64)> = conn
        .query_row(
            "SELECT CAST(created_at AS INTEGER), rowid
               FROM conflict_resolutions
              WHERE work_item_id = ?1
              ORDER BY CAST(created_at AS INTEGER) DESC, rowid DESC
              LIMIT 1",
            [&root_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((created_at, rowid)) = latest else {
        return Ok(None);
    };
    let watermark = HumanChurnResetWatermark { created_at, rowid };

    let key = churn_reset_metadata_key(&root_id);
    let val = format!("{created_at}:{rowid}");
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, val],
    )?;

    let released = conn.execute(
        "UPDATE conflict_resolutions
            SET base_sha_at_trigger = NULL
          WHERE work_item_id = ?1
            AND status = 'abandoned'
            AND failure_reason IN (?2, ?3)
            AND base_sha_at_trigger IS NOT NULL",
        params![root_id, CHURN_GUARD_REASON, MERGE_REQUEST_LIMIT_REASON],
    )?;
    resolve_attention_kind_in_tx(conn, &root_id, CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND)?;
    if released > 0 {
        stage_task_board_change(pending, conn, &root_id)?;
    }

    tracing::info!(
        root_work_item_id = %root_id,
        resumed_work_item_id = %work_item_id,
        reset_created_at = created_at,
        reset_rowid = rowid,
        released_churn_rows = released,
        "conflict_resume: human resume reset conflict churn guard watermark",
    );
    Ok(Some((root_id, watermark)))
}

fn inherit_prior_workspace(
    conn: &Connection,
    exec_id: &str,
    existing_pref: Option<&str>,
    prior_workspace: Option<&str>,
    has_preserved: bool,
) -> Result<()> {
    let Some(ws) = prior_workspace else {
        return Ok(());
    };
    match existing_pref {
        None => {
            conn.execute(
                "UPDATE work_executions
                    SET preferred_workspace_id = ?2,
                        allow_dirty            = CASE WHEN ?3 != 0 THEN 1 ELSE allow_dirty END,
                        prefer_is_soft         = CASE WHEN ?3 != 0 THEN 1 ELSE prefer_is_soft END
                  WHERE id = ?1",
                params![exec_id, ws, i64::from(has_preserved)],
            )?;
        }
        Some(existing) if existing == ws && has_preserved => {
            conn.execute(
                "UPDATE work_executions
                    SET allow_dirty    = 1,
                        prefer_is_soft = 1
                  WHERE id = ?1",
                params![exec_id],
            )?;
        }
        Some(_) => {}
    }
    Ok(())
}

fn prior_revision_workspace(conn: &Connection, rev_id: &str) -> Result<(Option<String>, bool)> {
    let terminal = crate::recurring_read_indexes::terminal_execution_statuses_sql();
    let sql = format!(
        "SELECT COALESCE(NULLIF(cube_workspace_id, ''), NULLIF(preferred_workspace_id, '')),
                COALESCE(preserved_commit_id IS NOT NULL AND preserved_commit_id != '', 0)
           FROM work_executions
          WHERE work_item_id = ?1
            AND kind = 'revision_implementation'
            AND status IN ({terminal})
          ORDER BY CAST(created_at AS INTEGER) DESC, rowid DESC
          LIMIT 1"
    );
    let row: Option<(Option<String>, bool)> = conn
        .query_row(&sql, [rev_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    Ok(row.unwrap_or((None, false)))
}

fn non_terminal_revision_execution(conn: &Connection, rev_id: &str) -> Result<Option<(String, Option<String>)>> {
    conn.query_row(
        "SELECT id, NULLIF(preferred_workspace_id, '')
           FROM work_executions
          WHERE work_item_id = ?1
            AND kind = 'revision_implementation'
            AND status IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human')
          ORDER BY created_at DESC, id DESC
          LIMIT 1",
        [rev_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

fn revive_conflict_attempt_for_resumed_revision(
    pending: &mut PendingEvents,
    conn: &Connection,
    rev: &Task,
    now: &str,
) -> Result<Option<String>> {
    let Some(attempt_id) = rev
        .created_via
        .strip_prefix(CREATED_VIA_MERGE_CONFLICT_PREFIX)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let Some(attempt) = query_conflict_resolution(conn, attempt_id)? else {
        return Ok(None);
    };
    let _ = reopen_retired_spawning_attempt(conn, rev)?;
    conn.execute(
        "UPDATE conflict_resolutions
            SET revision_task_id = COALESCE(NULLIF(revision_task_id, ''), ?2)
          WHERE id = ?1",
        params![attempt_id, rev.id],
    )?;
    if attempt.base_sha_at_trigger.is_none() {
        let observed_base: Option<String> = conn
            .query_row(
                "SELECT NULLIF(TRIM(observed_base_sha), '') FROM conflict_resolutions WHERE id = ?1",
                [attempt_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        if let Some(observed_base) = observed_base.as_deref() {
            let collides: bool = conn.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM conflict_resolutions
                      WHERE work_item_id = ?1
                        AND id != ?2
                        AND base_sha_at_trigger IS ?3
                        AND head_sha_before IS ?4
                 )",
                params![attempt.work_item_id, attempt_id, observed_base, attempt.head_sha_before],
                |row| row.get(0),
            )?;
            if !collides {
                conn.execute(
                    "UPDATE conflict_resolutions SET base_sha_at_trigger = ?2 WHERE id = ?1 AND base_sha_at_trigger IS NULL",
                    params![attempt_id, observed_base],
                )?;
            }
        }
    }
    conn.execute(
        "UPDATE tasks
            SET blocked_attempt_id = ?2,
                blocked_detail     = NULL,
                updated_at         = ?3
          WHERE id = ?1
            AND status = 'blocked'
            AND blocked_reason = 'merge_conflict'
            AND deleted_at IS NULL",
        params![attempt.work_item_id, attempt_id, now],
    )?;
    resolve_attention_kind_in_tx(conn, &attempt.work_item_id, CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND)?;
    stage_task_board_change(pending, conn, &attempt.work_item_id)?;
    Ok(Some(attempt.work_item_id))
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct PostAnswerResumeInput<'a> {
    pub work_item_id: &'a str,
    pub question: &'a OperatorQuestionView,
    pub proposal_id: &'a str,
    pub disposition: Option<ChoiceDisposition>,
    pub pr_checker: &'a dyn PrStateChecker,
    pub actor: &'a str,
    pub provenance: Option<&'a str>,
    pub now: &'a str,
    #[builder(default)]
    pub suppress_start: bool,
}

/// Complete conflict-revision resume and churn-guard reset inside
/// [`WorkDb::answer_operator_question_from`].
///
/// Runs only when `resume_disposition_starts_item` confirms the owner's answer
/// actually authorizes resuming work (a Criterion 1/2 card with a single
/// `Resume` option plus terminal `Park`/`Archive` alternatives and no bound
/// `--on-answer` actions):
/// 1. For a human answer on a `merge-conflict:` revision or a conflict-stopped
///    root, advances the conflict churn-guard watermark so pre-resume attempts
///    cannot pre-abandon the retry with `churn_threshold_exceeded`.
/// 2. For a `merge-conflict:` revision, revives its spawning conflict attempt,
///    carries over the prior worker's warm workspace, and (when no non-terminal
///    execution was already minted by `question_restart`) transitions the
///    revision to `todo` (`autostart = true`) and mints a `Ready` (or
///    `WaitingDependency`) `RevisionImplementation` execution.
pub(crate) fn apply_post_answer_resume_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    input: PostAnswerResumeInput<'_>,
    effect: &mut crate::question_dedup::ItemAnswerEffect,
) -> Result<()> {
    // Recording an answer without admission must not revive attempts, clear
    // park attention, or make the revision eligible for reconciliation.
    if input.suppress_start {
        return Ok(());
    }
    let ladder_question = crate::progression_ladder::is_ladder_question(tx, &input.question.id)?;
    let has_mismatch_attempt = crate::conflict_mismatch::attempt_for_question(tx, &input.question.id)?.is_some();
    if ladder_question || has_mismatch_attempt {
        return Ok(());
    }
    if !crate::answer_actions::resume_disposition_starts_item(tx, input.proposal_id, input.question, input.disposition)?
    {
        return Ok(());
    }

    let mut candidate_ids: Vec<String> = vec![input.work_item_id.to_owned()];
    for linked_id in &effect.touched_work_item_ids {
        if !candidate_ids.contains(linked_id) {
            candidate_ids.push(linked_id.clone());
        }
    }

    let basis = crate::task_status_audit::compose_basis("operator_question_revision_resume", input.provenance);
    for item_id in candidate_ids {
        let Some(task) = query_task(tx, &item_id)? else {
            continue;
        };
        if task.deleted_at.is_some() || matches!(task.status, TaskStatus::Done | TaskStatus::Archived) {
            continue;
        }

        let is_conflict_item = is_conflict_work_item(&task)
            || (task.kind != TaskKind::Revision && has_open_conflict_remediation_stopped_attention(tx, &task.id)?);
        // Reset here even when a dependency or existing continuation prevents an
        // explicit start. Dispatch also resets for standalone CLI/board starts;
        // its idempotent write covers those paths independently of answers.
        if input.actor == LAST_STATUS_ACTOR_HUMAN
            && is_conflict_item
            && let Some((root_id, _)) = record_human_conflict_churn_reset_on(pending, tx, &task.id)?
            && root_id != input.work_item_id
            && !effect.touched_work_item_ids.contains(&root_id)
        {
            effect.touched_work_item_ids.push(root_id);
        }

        if !is_merge_conflict_revision(&task) || task.status == TaskStatus::InReview {
            continue;
        }
        let rev = task;

        let (prior_workspace, has_preserved) = prior_revision_workspace(tx, &rev.id)?;
        if !input.suppress_start
            && let Some(root_id) = revive_conflict_attempt_for_resumed_revision(pending, tx, &rev, input.now)?
            && root_id != input.work_item_id
            && !effect.touched_work_item_ids.contains(&root_id)
        {
            effect.touched_work_item_ids.push(root_id);
        }

        if let Some((exec_id, existing_pref)) = non_terminal_revision_execution(tx, &rev.id)? {
            if !input.suppress_start
                && let Some(retired) = retired_spawning_attempt(tx, &rev)?
                && conflict_attempt_preempting_ci_reopen(tx, &retired)?.is_none()
            {
                let _ = reopen_retired_spawning_attempt(tx, &rev)?;
            }
            inherit_prior_workspace(
                tx,
                &exec_id,
                existing_pref.as_deref(),
                prior_workspace.as_deref(),
                has_preserved,
            )?;
            continue;
        }

        crate::task_status_audit::execute(
            tx,
            &basis,
            input.actor,
            "UPDATE tasks
                SET status                 = 'todo',
                    blocked_reason         = NULL,
                    blocked_detail         = NULL,
                    blocked_attempt_id     = NULL,
                    dispatch_failed_reason = NULL,
                    dispatch_failed_error  = NULL,
                    dispatch_failed_at     = NULL,
                    autostart              = 1,
                    last_status_actor      = ?3,
                    updated_at             = ?2
              WHERE id = ?1
                AND deleted_at IS NULL
                AND status NOT IN ('done', 'archived', 'in_review')",
            params![rev.id, input.now, input.actor],
        )?;
        stage_task_board_change(pending, tx, &rev.id)?;
        crate::dispatch_admission::resolve_deliberate_park_attention(tx, &rev.id)?;

        if !parking::upkeep_eligible(tx, &rev.id)? {
            continue;
        }

        if !deps::gating_prereqs_for(tx, &rev.id)?.is_empty() {
            if !input.suppress_start
                && let Some(retired) = retired_spawning_attempt(tx, &rev)?
                && conflict_attempt_preempting_ci_reopen(tx, &retired)?.is_none()
            {
                let _ = reopen_retired_spawning_attempt(tx, &rev)?;
            }
            maybe_engine_block_dependent(pending, tx, &rev.id, input.now)?;
            let mut recon = ExecutionReconcileResult::default();
            reconcile_work_item_execution(
                tx,
                &mut recon,
                &rev.id,
                ExecutionKind::RevisionImplementation,
                ExecutionStatus::WaitingDependency,
            )?;
            if let Some((exec_id, existing_pref)) = non_terminal_revision_execution(tx, &rev.id)? {
                inherit_prior_workspace(
                    tx,
                    &exec_id,
                    existing_pref.as_deref(),
                    prior_workspace.as_deref(),
                    has_preserved,
                )?;
            }
            continue;
        }

        let mut started_explicitly = false;
        if !input.suppress_start {
            tx.execute_batch("SAVEPOINT conflict_resume_explicit_start")?;
            let started = request_execution_in_tx_with_pr_checker(
                pending,
                tx,
                RequestExecutionInput::builder()
                    .work_item_id(&rev.id)
                    .maybe_preferred_workspace_id(prior_workspace.clone())
                    .allow_dirty(has_preserved)
                    .entry_point(DispatchAdmissionEntryPoint::OperatorAnswer)
                    .explicit_start(true)
                    .audit_actor(input.actor)
                    .maybe_audit_basis(input.provenance.map(str::to_owned))
                    .build(),
                |_| true,
                input.actor,
                input.pr_checker,
            );
            match started {
                Ok(exec) => {
                    if has_preserved && prior_workspace.is_some() {
                        tx.execute(
                            "UPDATE work_executions SET prefer_is_soft = 1 WHERE id = ?1",
                            [&exec.id],
                        )?;
                    }
                    tx.execute_batch("RELEASE conflict_resume_explicit_start")?;
                    effect.minted_execution = true;
                    started_explicitly = true;
                }
                Err(err)
                    if err
                        .downcast_ref::<crate::bg_cross_product_target::RepoMismatch>()
                        .is_some() =>
                {
                    tx.execute_batch("RELEASE conflict_resume_explicit_start")?;
                    // The hold and cancellation are successful safety effects;
                    // do not roll them back or mint a reconciler continuation.
                    continue;
                }
                Err(err) => {
                    tx.execute_batch(
                        "ROLLBACK TO conflict_resume_explicit_start; RELEASE conflict_resume_explicit_start",
                    )?;
                    tracing::warn!(
                        ?err,
                        work_item_id = %rev.id,
                        "conflict_resume: explicit start after resume answer was refused; leaving continuation for reconciler",
                    );
                }
            }
        }

        if !started_explicitly
            && let Some(fresh_rev) = query_task(tx, &rev.id)?
            && retired_spawning_attempt(tx, &fresh_rev)?.is_none()
        {
            reconcile_revision_execution(pending, tx, &mut ExecutionReconcileResult::default(), &fresh_rev)?;
            if let Some((exec_id, existing_pref)) = non_terminal_revision_execution(tx, &rev.id)? {
                inherit_prior_workspace(
                    tx,
                    &exec_id,
                    existing_pref.as_deref(),
                    prior_workspace.as_deref(),
                    has_preserved,
                )?;
            }
        }
    }

    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record an explicit human retry/resume of conflict work on `work_item_id`
    /// (or a descendant revision), resetting the conflict churn-guard watermark
    /// up to the current `conflict_resolutions` history.
    pub fn record_human_conflict_churn_reset(&self, work_item_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let reset = record_human_conflict_churn_reset_on(&mut pending, &tx, work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(reset.is_some())
    }

    /// True when `attempt_id` was recorded at or before the latest explicit
    /// human resume watermark on its owning work item, meaning a human has
    /// already authorized retrying past that terminal attempt.
    pub fn is_conflict_attempt_waived_by_human_resume(&self, attempt_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let row: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT work_item_id, CAST(created_at AS INTEGER), rowid FROM conflict_resolutions WHERE id = ?1",
                [attempt_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((work_item_id, created_at, rowid)) = row else {
            return Ok(false);
        };
        let Some(watermark) = human_conflict_churn_reset_watermark_on(&conn, &work_item_id)? else {
            return Ok(false);
        };
        Ok(created_at < watermark.created_at || (created_at == watermark.created_at && rowid <= watermark.rowid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board_caches::BoardCaches;
    use crate::board_projection::CachedProjection;
    use crate::proposals::SubmitWorkerProposalInput;
    use crate::test_support::{create_test_chore_manual, create_test_product_with_repo};
    use boss_metrics::population_timing::PopulationTrace;
    use boss_protocol::{
        AddDependencyInput, CreateExecutionInput, CreateRevisionInput, LAST_STATUS_ACTOR_ENGINE,
        LAST_STATUS_ACTOR_PROGRESSION, MERGE_BLOCKING_KIND_CONFLICT, OperatorAnswer, ProposalKind, ProposalState,
        RemoveDependencyInput,
    };
    use serde_json::json;

    fn seed_conflicting_pr_with_revision(db: &WorkDb, pr_url: &str) -> (String, String, ConflictResolution, Task) {
        let product = create_test_product_with_repo(db, "conflict-resume-prod", Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(db, product.id.clone(), "Fix merge conflict");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_mergeable_state = 'conflicting', ci_required_state = 'success' WHERE id = ?1",
                [&chore.id],
            )
            .unwrap();
        db.mark_chore_blocked_merge_conflict(&chore.id, pr_url).unwrap();

        let attempt = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product.id.clone(),
                work_item_id: chore.id.clone(),
                pr_url: pr_url.into(),
                pr_number: 255,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-3".into()),
                head_sha_before: Some("head-255".into()),
            })
            .unwrap()
            .unwrap();
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let rev = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore.id)
                    .description("Resolve merge conflict")
                    .created_via(format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", attempt.id))
                    .build(),
                &checker,
            )
            .unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt.id, &rev.id)
            .unwrap();
        (product.id, chore.id, attempt, rev)
    }

    fn ask_progression_resume_or_park(db: &WorkDb, rev_id: &str, resume_label: &str) {
        let prog = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(rev_id)
                    .kind(ExecutionKind::Progression)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.capture_progression_neighbourhood(&prog.id).unwrap();
        db.record_progression_episode(&prog.id, "fp-checkleft", "S13_revision_chain")
            .unwrap();
        let payload = json!({
            "outcome": "blocked",
            "summary": "Waiting on external repair before retrying",
            "criterion": "1",
            "question": {
                "text": "The checkleft shim failed on this machine. What should happen next?",
                "answer_type": {
                    "kind": "multiple_choice",
                    "choices": [resume_label, "Park this item"],
                    "options": [
                        {"label": resume_label, "disposition": "resume"},
                        {"label": "Park this item", "disposition": "park"}
                    ]
                },
                "explanation": "Context:\nThe revision failed before pushing.\nRecommendation:\nResume once repaired."
            }
        })
        .to_string();
        let submitted = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &prog.id,
                work_item_id: rev_id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: "ask-resume-1",
            })
            .unwrap()
            .expect("proposal accepted");
        assert_eq!(
            submitted.proposal.state,
            ProposalState::Applied,
            "decision_reason={:?}",
            submitted.proposal.decision_reason
        );
        db.finish_progression_declared(&prog.id).unwrap();
    }

    #[test]
    fn no_autostart_answer_preserves_parked_conflict_revision() {
        let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let pr_url = "https://github.com/foo/bar/pull/268";
        let (product_id, root_id, stopped, rev) = seed_churn_stopped_pr(&db, pr_url, 268);
        fail_revision_worker(&db, &rev.id);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = ?1",
                [&rev.id],
            )
            .unwrap();
        ask_progression_resume_or_park(&db, &rev.id, "Resume pushing");
        let outcome = db
            .answer_operator_question_from(
                &rev.id,
                OperatorAnswer::MultipleChoice {
                    value: "Resume pushing".into(),
                },
                &FakePrStateChecker::always(PrOpenState::Open),
                LAST_STATUS_ACTOR_HUMAN,
                None,
                true,
            )
            .unwrap();
        assert!(!outcome.minted_execution);
        let conn = db.connect().unwrap();
        let updated = query_task(&conn, &rev.id).unwrap().unwrap();
        assert_eq!(updated.status, TaskStatus::Blocked);
        assert_eq!(updated.blocked_reason.as_deref(), Some("worker_failed"));
        assert!(!updated.autostart);
        assert!(non_terminal_revision_execution(&conn, &rev.id).unwrap().is_none());
        drop(conn);
        assert_churn_stop_intact(
            &db,
            &product_id,
            &root_id,
            pr_url,
            268,
            &stopped.id,
            "base-after-answer",
        );
    }

    #[test]
    fn progression_resume_redispatches_failed_conflict_revision_and_keeps_it_live() {
        let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let pr_url = "https://github.com/foo/bar/pull/255";
        let (_product_id, _chore_id, _attempt, rev) = seed_conflicting_pr_with_revision(&db, pr_url);

        let worker_exec = db.list_executions(Some(&rev.id)).unwrap().pop().unwrap_or_else(|| {
            db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&rev.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap()
        });
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions
                SET status = 'running',
                    preferred_workspace_id = 'ws-warm-255',
                    cube_workspace_id = 'ws-warm-255',
                    preserved_commit_id = '6926ed00'
              WHERE id = ?1",
            [&worker_exec.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'active', autostart = 0 WHERE id = ?1",
            [&rev.id],
        )
        .unwrap();
        drop(conn);
        db.record_worker_failure(&worker_exec.id, "bin/checkleft: dangling symlink in push hook")
            .unwrap();

        ask_progression_resume_or_park(&db, &rev.id, "Resume pushing");

        let outcome = db
            .answer_operator_question(
                &rev.id,
                OperatorAnswer::MultipleChoice {
                    value: "Resume pushing".into(),
                },
            )
            .unwrap();
        assert!(outcome.minted_execution, "answering resume must mint a ready execution");

        let updated = match outcome.item {
            WorkItem::Task(t) | WorkItem::Chore(t) => t,
            other => panic!("expected task, got {other:?}"),
        };
        assert_eq!(updated.status, TaskStatus::Todo);
        assert!(updated.blocked_reason.is_none());
        assert!(updated.autostart);
        assert!(
            db.is_conflict_revision_running_or_queued(&rev.id).unwrap(),
            "conflict_watch must see a human-resumed conflict revision as live/queued"
        );

        let ready: Vec<_> = db
            .list_executions(Some(&rev.id))
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == ExecutionKind::RevisionImplementation && e.status == ExecutionStatus::Ready)
            .collect();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].preferred_workspace_id.as_deref(), Some("ws-warm-255"));
        assert!(ready[0].allow_dirty);
        assert!(ready[0].prefer_is_soft);
    }

    #[test]
    fn human_resume_resets_churn_guard_while_preserving_subsequent_repeat_stop() {
        let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let pr_url = "https://github.com/foo/bar/pull/256";
        let (product_id, chore_id, a3, rev) = seed_conflicting_pr_with_revision(&db, pr_url);

        // Two earlier attempts in the same 1h window bring total prior attempts to 3.
        for base in ["base-1", "base-2"] {
            let earlier = db
                .insert_conflict_resolution(ConflictResolutionInsertInput {
                    product_id: product_id.clone(),
                    work_item_id: chore_id.clone(),
                    pr_url: pr_url.into(),
                    pr_number: 256,
                    head_branch: "feature".into(),
                    base_branch: "main".into(),
                    base_sha_at_trigger: Some(base.into()),
                    head_sha_before: Some("head-255".into()),
                })
                .unwrap()
                .unwrap();
            db.mark_conflict_resolution_failed(&earlier.id, "push_hook_failed")
                .unwrap();
        }
        // Re-ensure a3 is pending with its revision linked after the inserts above.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET status = 'pending', failure_reason = NULL, finished_at = NULL, revision_task_id = ?2 WHERE id = ?1",
                params![a3.id, rev.id],
            )
            .unwrap();

        let worker_exec = db.list_executions(Some(&rev.id)).unwrap().pop().unwrap_or_else(|| {
            db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&rev.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap()
        });
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                [&worker_exec.id],
            )
            .unwrap();
        db.record_worker_failure(&worker_exec.id, "push hook failed").unwrap();
        ask_progression_resume_or_park(&db, &rev.id, "Resume pushing");

        db.answer_operator_question(
            &rev.id,
            OperatorAnswer::MultipleChoice {
                value: "Resume pushing".into(),
            },
        )
        .unwrap();

        // Even if main advances and a fresh conflict_resolutions attempt is inserted
        // after the human resume, the 3 pre-resume attempts do NOT pre-abandon it.
        let post_resume_1 = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product_id.clone(),
                work_item_id: chore_id.clone(),
                pr_url: pr_url.into(),
                pr_number: 256,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-4".into()),
                head_sha_before: Some("head-256".into()),
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            post_resume_1.status, "pending",
            "human resume must reset the churn limit for that retry"
        );
        assert!(post_resume_1.failure_reason.is_none());

        // Three genuinely repeated failures after the human resume still trip the guard on the 4th.
        for base in ["base-5", "base-6"] {
            let next = db
                .insert_conflict_resolution(ConflictResolutionInsertInput {
                    product_id: product_id.clone(),
                    work_item_id: chore_id.clone(),
                    pr_url: pr_url.into(),
                    pr_number: 256,
                    head_branch: "feature".into(),
                    base_branch: "main".into(),
                    base_sha_at_trigger: Some(base.into()),
                    head_sha_before: Some("head-256".into()),
                })
                .unwrap()
                .unwrap();
            assert_eq!(next.status, "pending");
        }
        let stopped = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product_id.clone(),
                work_item_id: chore_id.clone(),
                pr_url: pr_url.into(),
                pr_number: 256,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-7".into()),
                head_sha_before: Some("head-256".into()),
            })
            .unwrap()
            .unwrap();
        assert_eq!(stopped.status, "abandoned");
        assert_eq!(stopped.failure_reason.as_deref(), Some(CHURN_GUARD_REASON));
    }

    #[test]
    fn archived_conflict_revision_and_abandoned_attempt_surface_needs_human_not_resolving() {
        let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let pr_url = "https://github.com/foo/bar/pull/257";
        let (product_id, chore_id, a1, rev) = seed_conflicting_pr_with_revision(&db, pr_url);

        // Simulate an active merge request that originally paused when the revision spawned
        // ("Merge paused: Conflict resolution needs a revision").
        db.record_merge_intent(&chore_id, pr_url, Some("head-255")).unwrap();
        db.start_merge_conflict_resolution(&chore_id, pr_url, "main").unwrap();
        db.set_conflict_resolution_revision_task_id(&a1.id, &rev.id).unwrap();

        let mut model: Option<CachedProjection> = None;
        let _ = db
            .refresh_board_projection(
                &product_id,
                &mut model,
                &mut PopulationTrace::disabled(),
                &BoardCaches::default(),
                1000,
            )
            .unwrap();

        // Archive the conflict revision via supersession and exhaust the churn cap.
        db.abandon_conflict_resolution_for_supersede(&a1.id, "superseded_stale_head")
            .unwrap();
        db.close_moot_revision_task(
            &rev.id,
            ArchiveProvenance::new(ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION, "superseded"),
        )
        .unwrap();
        for base in ["base-a", "base-b"] {
            db.insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product_id.clone(),
                work_item_id: chore_id.clone(),
                pr_url: pr_url.into(),
                pr_number: 257,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some(base.into()),
                head_sha_before: Some("head-255".into()),
            })
            .unwrap();
        }
        let stopped = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product_id.clone(),
                work_item_id: chore_id.clone(),
                pr_url: pr_url.into(),
                pr_number: 257,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-c".into()),
                head_sha_before: Some("head-255".into()),
            })
            .unwrap()
            .unwrap();
        assert_eq!(stopped.status, "abandoned");
        assert_eq!(stopped.failure_reason.as_deref(), Some(CHURN_GUARD_REASON));

        let from_item = match db.get_work_item(&chore_id).unwrap() {
            WorkItem::Chore(t) | WorkItem::Task(t) => t,
            other => panic!("expected chore, got {other:?}"),
        };
        let (incremental_tree, _) = db
            .refresh_board_projection(
                &product_id,
                &mut model,
                &mut PopulationTrace::disabled(),
                &BoardCaches::default(),
                1001,
            )
            .unwrap();
        let full_tree = db.get_work_tree_at(&product_id, 1001).unwrap();
        assert_eq!(
            serde_json::to_value(&incremental_tree).unwrap(),
            serde_json::to_value(&full_tree).unwrap(),
            "incremental board projection must match full rebuild after revision archival and churn stop"
        );
        let from_tree = incremental_tree.chores.into_iter().find(|c| c.id == chore_id).unwrap();

        for card in [&from_item, &from_tree] {
            // The failed repair remains visible inside the standing merge request.
            assert_eq!(card.status, TaskStatus::InReview);
            assert_eq!(card.blocked_reason.as_deref(), Some("merge_conflict"));
            assert!(
                !card.has_in_progress_revision,
                "archived conflict revision must not keep has_in_progress_revision true"
            );
            assert_eq!(
                card.merge_queue_state.as_deref(),
                Some(crate::merge_intent_board::REQUESTED)
            );
            let blocking = card
                .merge_blocking_state
                .as_ref()
                .expect("stopped conflict must project a merge_blocking_state");
            assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_CONFLICT);
            assert!(
                blocking.badge_label.contains("fix failed"),
                "badge_label should surface the failed conflict fix, got: {}",
                blocking.badge_label
            );
            assert!(
                blocking.status_line.contains("fix failed"),
                "status_line should surface the failed conflict fix, got: {}",
                blocking.status_line
            );
            assert_eq!(card.review_section, None);
            let queue_detail = card.merge_queue_detail.as_deref().unwrap_or_default();
            assert!(
                !queue_detail.contains("Conflict resolution needs a revision"),
                "stale 'Conflict resolution needs a revision' must be replaced on stop: {queue_detail}"
            );
            assert!(
                queue_detail.contains("stopped after repeated attempts"),
                "merge_queue_detail must reflect stopped remediation: {queue_detail}"
            );
        }

        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let unrelated = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore_id)
                    .description("Address review findings")
                    .force_duplicate(true)
                    .build(),
                &checker,
            )
            .unwrap();
        let parent = match db.get_work_item(&chore_id).unwrap() {
            WorkItem::Chore(t) | WorkItem::Task(t) => t,
            other => panic!("expected chore, got {other:?}"),
        };
        assert!(parent.merge_blocking_state.unwrap().badge_label.contains("fix failed"));
        db.close_moot_revision_task(
            &unrelated.id,
            ArchiveProvenance::new(ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION, "superseded"),
        )
        .unwrap();

        // Filing a manual replacement revision and starting its worker (`status = 'active', autostart = 0`)
        // must flip the card back from "fix failed" to "Resolving conflict" while the worker runs.
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let manual_rev = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore_id)
                    .description("Manually resolve conflict")
                    .created_via(format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", stopped.id))
                    .force_duplicate(true)
                    .build(),
                &checker,
            )
            .unwrap();
        let manual_exec = db
            .request_execution(
                RequestExecutionInput::builder()
                    .work_item_id(&manual_rev.id)
                    .explicit_start(true)
                    .audit_actor(LAST_STATUS_ACTOR_HUMAN)
                    .build(),
            )
            .unwrap();
        db.start_execution_run(
            &manual_exec.id,
            "worker-manual",
            "repo-257",
            "lease-257",
            "ws-257",
            "/tmp/ws-257",
        )
        .unwrap();
        let running_parent = match db.get_work_item(&chore_id).unwrap() {
            WorkItem::Chore(t) | WorkItem::Task(t) => t,
            other => panic!("expected chore, got {other:?}"),
        };
        assert!(running_parent.has_in_progress_revision);
        assert!(!running_parent.in_revision_blocked_only);
        let active_blocking = running_parent
            .merge_blocking_state
            .expect("active manual revision must project resolving_conflict");
        assert_eq!(
            active_blocking.kind,
            boss_protocol::MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
        );
    }

    #[test]
    fn attach_in_progress_revision_flag_clears_stale_flag_when_only_archived_revisions_remain() {
        let mut parent = Task::builder()
            .id("task_root")
            .product_id("prod_1")
            .kind(TaskKind::Chore)
            .name("Parent PR")
            .description("desc")
            .status(TaskStatus::Blocked)
            .blocked_reason("merge_conflict")
            .pr_url("https://github.com/foo/bar/pull/255")
            .has_in_progress_revision(true)
            .in_revision_blocked_only(false)
            .created_at("100")
            .updated_at("100")
            .build();
        let mut archived_rev = Task::builder()
            .id("task_rev")
            .product_id("prod_1")
            .parent_task_id("task_root")
            .kind(TaskKind::Revision)
            .name("Resolve merge conflict")
            .description("desc")
            .status(TaskStatus::Archived)
            .created_at("101")
            .updated_at("102")
            .build();
        archived_rev.archived_at = Some("102".into());
        archived_rev.archived_by = Some(ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION.into());

        let mut tasks = vec![archived_rev];
        let chores = std::slice::from_mut(&mut parent);
        attach_in_progress_revision_flag(&mut tasks, chores);
        assert!(!parent.has_in_progress_revision);
        assert!(!parent.in_revision_blocked_only);
    }

    /// Seed a conflicting PR with 3 prior attempts and a 4th `churn_threshold_exceeded`
    /// stop row (plus an open `conflict_remediation_stopped` attention on the root).
    fn seed_churn_stopped_pr(db: &WorkDb, pr_url: &str, pr_number: i64) -> (String, String, ConflictResolution, Task) {
        let (product_id, chore_id, _a1, rev) = seed_conflicting_pr_with_revision(db, pr_url);
        for base in ["base-2", "base-3-extra"] {
            let earlier = db
                .insert_conflict_resolution(ConflictResolutionInsertInput {
                    product_id: product_id.clone(),
                    work_item_id: chore_id.clone(),
                    pr_url: pr_url.into(),
                    pr_number,
                    head_branch: "feature".into(),
                    base_branch: "main".into(),
                    base_sha_at_trigger: Some(base.into()),
                    head_sha_before: Some("head-255".into()),
                })
                .unwrap()
                .unwrap();
            db.mark_conflict_resolution_failed(&earlier.id, "push_hook_failed")
                .unwrap();
        }
        let stopped = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product_id.clone(),
                work_item_id: chore_id.clone(),
                pr_url: pr_url.into(),
                pr_number,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-4-stop".into()),
                head_sha_before: Some("head-255".into()),
            })
            .unwrap()
            .unwrap();
        assert_eq!(stopped.status, "abandoned");
        assert_eq!(stopped.failure_reason.as_deref(), Some(CHURN_GUARD_REASON));
        let open_att = db
            .list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .into_iter()
            .filter(|a| a.kind == CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND && a.status == "open")
            .count();
        assert_eq!(open_att, 1, "seed must open conflict_remediation_stopped attention");
        (product_id, chore_id, stopped, rev)
    }

    fn assert_churn_stop_intact(
        db: &WorkDb,
        product_id: &str,
        chore_id: &str,
        pr_url: &str,
        pr_number: i64,
        stopped_id: &str,
        probe_base: &str,
    ) {
        let conn = db.connect().unwrap();
        assert_eq!(
            human_conflict_churn_reset_watermark_on(&conn, chore_id).unwrap(),
            None,
            "churn reset watermark must remain unset"
        );
        drop(conn);
        let open_att = db
            .list_attention_items_for_work_item(chore_id)
            .unwrap()
            .into_iter()
            .filter(|a| a.kind == CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND && a.status == "open")
            .count();
        assert_eq!(open_att, 1, "conflict_remediation_stopped attention must remain open");
        let stopped = db.get_conflict_resolution(stopped_id).unwrap().unwrap();
        assert_eq!(stopped.status, "abandoned");
        assert_eq!(stopped.failure_reason.as_deref(), Some(CHURN_GUARD_REASON));
        assert!(stopped.base_sha_at_trigger.is_some());

        let next = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product_id.to_owned(),
                work_item_id: chore_id.to_owned(),
                pr_url: pr_url.to_owned(),
                pr_number,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some(probe_base.to_owned()),
                head_sha_before: Some("head-255".into()),
            })
            .unwrap()
            .unwrap();
        assert_eq!(next.status, "abandoned");
        assert_eq!(next.failure_reason.as_deref(), Some(CHURN_GUARD_REASON));
    }

    fn fail_revision_worker(db: &WorkDb, rev_id: &str) {
        let worker_exec = db.list_executions(Some(rev_id)).unwrap().pop().unwrap_or_else(|| {
            db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(rev_id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap()
        });
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&worker_exec.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'active', autostart = 0 WHERE id = ?1",
            [rev_id],
        )
        .unwrap();
        drop(conn);
        db.record_worker_failure(&worker_exec.id, "worker failed before push")
            .unwrap();
    }

    fn submit_progression_question(db: &WorkDb, item_id: &str, payload: serde_json::Value, key: &str) {
        let prog = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(item_id)
                    .kind(ExecutionKind::Progression)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.capture_progression_neighbourhood(&prog.id).unwrap();
        db.record_progression_episode(&prog.id, key, "S13_revision_chain")
            .unwrap();
        let submitted = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &prog.id,
                work_item_id: item_id,
                kind: ProposalKind::RunDone,
                payload_json: &payload.to_string(),
                idempotency_key: key,
            })
            .unwrap()
            .expect("proposal accepted");
        assert_eq!(
            submitted.proposal.state,
            ProposalState::Applied,
            "decision_reason={:?}",
            submitted.proposal.decision_reason
        );
        db.finish_progression_declared(&prog.id).unwrap();
    }

    #[test]
    fn unbound_waiting_option_does_not_reset_churn_guard_or_resolve_stop_attention() {
        let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let pr_url = "https://github.com/foo/bar/pull/260";
        let (product_id, chore_id, stopped, rev) = seed_churn_stopped_pr(&db, pr_url, 260);
        let dep_chore = create_test_chore_manual(&db, product_id.clone(), "Build fix PR");
        db.add_dependency(AddDependencyInput {
            dependent: rev.id.clone(),
            prerequisite: dep_chore.id.clone(),
            relation: None,
        })
        .unwrap();
        fail_revision_worker(&db, &rev.id);

        let payload = json!({
            "outcome": "blocked",
            "summary": "Waiting on upstream build fix",
            "criterion": "1",
            "question": {
                "text": "The build is broken upstream. How should we proceed?",
                "answer_type": {
                    "kind": "multiple_choice",
                    "choices": ["Wait for the build fix", "Park this item"],
                    "options": [
                        {"label": "Wait for the build fix", "disposition": "resume"},
                        {"label": "Park this item", "disposition": "park"}
                    ]
                },
                "explanation": "Context:\nUpstream build is failing.\nRecommendation:\nWait for the build fix."
            },
            "answer_actions": [
                {
                    "answer": "Park this item",
                    "action": { "kind": "start", "item": dep_chore.id }
                }
            ]
        });
        submit_progression_question(&db, &rev.id, payload, "unbound-wait-260");

        let outcome = db
            .answer_operator_question(
                &rev.id,
                OperatorAnswer::MultipleChoice {
                    value: "Wait for the build fix".into(),
                },
            )
            .unwrap();
        assert!(
            !outcome.minted_execution,
            "unbound waiting option must not mint a continuation execution"
        );
        assert_churn_stop_intact(&db, &product_id, &chore_id, pr_url, 260, &stopped.id, "base-5-check");
    }

    #[test]
    fn unrelated_yes_no_answer_does_not_reset_churn_guard_or_resolve_stop_attention() {
        let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let pr_url = "https://github.com/foo/bar/pull/261";
        let (product_id, chore_id, stopped, rev) = seed_churn_stopped_pr(&db, pr_url, 261);
        fail_revision_worker(&db, &rev.id);

        let payload = json!({
            "outcome": "blocked",
            "summary": "Needs owner decision on unrelated policy",
            "criterion": "3",
            "question": {
                "text": "Keep the existing feature flag default?",
                "answer_type": { "kind": "yes_no" },
                "explanation": "Context:\nFeature flag default is ambiguous.\nYes:\nKeep default.\nNo:\nFlip default.\nRecommendation:\nI recommend Yes."
            }
        });
        submit_progression_question(&db, &rev.id, payload, "unrelated-yesno-261");

        let outcome = db
            .answer_operator_question(&rev.id, OperatorAnswer::YesNo { value: true })
            .unwrap();
        assert!(!outcome.minted_execution);
        assert_churn_stop_intact(&db, &product_id, &chore_id, pr_url, 261, &stopped.id, "base-5-check");
    }

    #[test]
    fn human_explicit_start_of_non_conflict_revision_does_not_reset_churn_guard_but_conflict_revision_does() {
        let mut db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        db.pr_state_checker = Arc::new(FakePrStateChecker::always(PrOpenState::Open));
        let pr_url = "https://github.com/foo/bar/pull/262";
        let (product_id, chore_id, stopped, conflict_rev) = seed_churn_stopped_pr(&db, pr_url, 262);
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let review_rev = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore_id)
                    .description("Address unrelated review comments")
                    .created_via("review-findings:batch-1")
                    .force_duplicate(true)
                    .build(),
                &checker,
            )
            .unwrap();
        // Clear any auto-created queued execution and sibling revision-chain dep on review_rev
        // so explicit start exercises request_execution_in_tx_body directly.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1",
                [&review_rev.id],
            )
            .unwrap();
        db.remove_dependency(RemoveDependencyInput {
            dependent: review_rev.id.clone(),
            prerequisite: conflict_rev.id.clone(),
            relation: None,
            reason: None,
        })
        .unwrap();

        // 1. Human explicit_start of a non-conflict revision must NOT reset the churn guard.
        db.request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&review_rev.id)
                .explicit_start(true)
                .audit_actor(LAST_STATUS_ACTOR_HUMAN)
                .build(),
        )
        .unwrap();
        assert_churn_stop_intact(
            &db,
            &product_id,
            &chore_id,
            pr_url,
            262,
            &stopped.id,
            "base-5-nonconflict",
        );

        // 2. Engine / progression explicit_start of a merge-conflict revision must NOT reset the churn guard.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1",
                [&conflict_rev.id],
            )
            .unwrap();
        for non_human_actor in [LAST_STATUS_ACTOR_ENGINE, LAST_STATUS_ACTOR_PROGRESSION] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1",
                    [&conflict_rev.id],
                )
                .unwrap();
            db.request_execution(
                RequestExecutionInput::builder()
                    .work_item_id(&conflict_rev.id)
                    .explicit_start(true)
                    .audit_actor(non_human_actor)
                    .build(),
            )
            .unwrap();
            assert_churn_stop_intact(
                &db,
                &product_id,
                &chore_id,
                pr_url,
                262,
                &stopped.id,
                &format!("base-5-{non_human_actor}"),
            );
        }

        // 3. Human explicit_start of the merge-conflict revision DOES reset the watermark,
        //    resolves conflict_remediation_stopped, frees the UNIQUE slot while keeping
        //    status='abandoned' + failure_reason='churn_threshold_exceeded' intact, and
        //    lets the next conflict attempt insert as pending.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1",
                [&conflict_rev.id],
            )
            .unwrap();
        db.request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&conflict_rev.id)
                .explicit_start(true)
                .audit_actor(LAST_STATUS_ACTOR_HUMAN)
                .build(),
        )
        .unwrap();

        let conn = db.connect().unwrap();
        assert!(
            human_conflict_churn_reset_watermark_on(&conn, &chore_id)
                .unwrap()
                .is_some(),
            "human explicit_start of a merge-conflict revision must set the churn reset watermark"
        );
        drop(conn);
        let open_att = db
            .list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .into_iter()
            .filter(|a| a.kind == CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND && a.status == "open")
            .count();
        assert_eq!(open_att, 0, "conflict_remediation_stopped attention must be resolved");

        // The churn stop row keeps status='abandoned' and failure_reason='churn_threshold_exceeded'
        // and only releases its base_sha_at_trigger UNIQUE slot.
        let stopped_after = db.get_conflict_resolution(&stopped.id).unwrap().unwrap();
        assert_eq!(stopped_after.status, "abandoned");
        assert_eq!(stopped_after.failure_reason.as_deref(), Some(CHURN_GUARD_REASON));
        assert!(
            stopped_after.base_sha_at_trigger.is_none(),
            "churn stop row must release its UNIQUE key slot without erasing history"
        );

        let post_reset = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id,
                work_item_id: chore_id,
                pr_url: pr_url.into(),
                pr_number: 262,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-6-post-reset".into()),
                head_sha_before: Some("head-255".into()),
            })
            .unwrap()
            .unwrap();
        assert_eq!(post_reset.status, "pending");
        assert!(post_reset.failure_reason.is_none());
    }

    #[test]
    fn multi_resume_card_and_criterion_3_card_do_not_start_worker_or_reset_churn_guard() {
        // (a) Multi-Resume card (two Resume options + Park) must stay on restore-to-progression
        //     and must not mint an execution, flip autostart, or reset the churn guard.
        {
            let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
            let pr_url = "https://github.com/foo/bar/pull/263";
            let (product_id, chore_id, stopped, rev) = seed_churn_stopped_pr(&db, pr_url, 263);
            fail_revision_worker(&db, &rev.id);

            let payload = json!({
                "outcome": "blocked",
                "summary": "Multiple resume strategies available",
                "criterion": "1",
                "question": {
                    "text": "How should we proceed?",
                    "answer_type": {
                        "kind": "multiple_choice",
                        "choices": ["Keep waiting", "Try alternate path", "Park this item"],
                        "options": [
                            {"label": "Keep waiting", "disposition": "resume"},
                            {"label": "Try alternate path", "disposition": "resume"},
                            {"label": "Park this item", "disposition": "park"}
                        ]
                    },
                    "explanation": "Context:\nTwo resume choices exist.\nRecommendation:\nKeep waiting."
                }
            });
            submit_progression_question(&db, &rev.id, payload, "multi-resume-263");

            let outcome = db
                .answer_operator_question(
                    &rev.id,
                    OperatorAnswer::MultipleChoice {
                        value: "Keep waiting".into(),
                    },
                )
                .unwrap();
            assert!(!outcome.minted_execution, "multi-Resume card must not start a worker");
            let updated = match outcome.item {
                WorkItem::Task(t) | WorkItem::Chore(t) => t,
                other => panic!("expected task, got {other:?}"),
            };
            assert_eq!(updated.status, TaskStatus::Blocked);
            assert!(!updated.autostart);
            assert_churn_stop_intact(&db, &product_id, &chore_id, pr_url, 263, &stopped.id, "base-5-multi");
        }

        // (b) Criterion-3 (PolicyJudgment) card with Resume + Park must stay on restore-to-progression
        //     and must not start a worker or reset the churn guard.
        {
            let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
            let pr_url = "https://github.com/foo/bar/pull/264";
            let (product_id, chore_id, stopped, rev) = seed_churn_stopped_pr(&db, pr_url, 264);
            fail_revision_worker(&db, &rev.id);

            let payload = json!({
                "outcome": "blocked",
                "summary": "Policy judgment required",
                "criterion": "3",
                "question": {
                    "text": "Should we keep the legacy fallback behavior?",
                    "answer_type": {
                        "kind": "multiple_choice",
                        "choices": ["Keep legacy fallback", "Park this item"],
                        "options": [
                            {"label": "Keep legacy fallback", "disposition": "resume"},
                            {"label": "Park this item", "disposition": "park"}
                        ]
                    },
                    "explanation": "Context:\nPolicy decision needed.\nRecommendation:\nKeep legacy fallback."
                }
            });
            submit_progression_question(&db, &rev.id, payload, "criterion-3-264");

            let outcome = db
                .answer_operator_question(
                    &rev.id,
                    OperatorAnswer::MultipleChoice {
                        value: "Keep legacy fallback".into(),
                    },
                )
                .unwrap();
            assert!(!outcome.minted_execution, "Criterion-3 card must not start a worker");
            let updated = match outcome.item {
                WorkItem::Task(t) | WorkItem::Chore(t) => t,
                other => panic!("expected task, got {other:?}"),
            };
            assert_eq!(updated.status, TaskStatus::Blocked);
            assert!(!updated.autostart);
            assert_churn_stop_intact(&db, &product_id, &chore_id, pr_url, 264, &stopped.id, "base-5-c3");
        }
    }

    #[test]
    fn post_answer_resume_transfers_preserved_workspace_to_existing_continuation() {
        // (a) Already-created Ready continuation with no workspace preference must inherit
        //     the prior terminal execution's workspace and both recovery flags rather than
        //     reading itself as the recovery source or minting a duplicate continuation.
        {
            let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
            let pr_url = "https://github.com/foo/bar/pull/265";
            let (_product_id, _chore_id, _attempt, rev) = seed_conflicting_pr_with_revision(&db, pr_url);

            let failed_exec = db.list_executions(Some(&rev.id)).unwrap().pop().unwrap_or_else(|| {
                db.create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&rev.id)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap()
            });
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions
                    SET status = 'running',
                        preferred_workspace_id = 'ws-warm-265',
                        cube_workspace_id = 'ws-warm-265',
                        preserved_commit_id = 'deadbeef01'
                  WHERE id = ?1",
                [&failed_exec.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'active', autostart = 0 WHERE id = ?1",
                [&rev.id],
            )
            .unwrap();
            drop(conn);
            db.record_worker_failure(&failed_exec.id, "push hook failed").unwrap();

            ask_progression_resume_or_park(&db, &rev.id, "Resume pushing");

            // Simulate a continuation already minted before apply_post_answer_resume_in_tx runs.
            let existing = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&rev.id)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();

            db.answer_operator_question(
                &rev.id,
                OperatorAnswer::MultipleChoice {
                    value: "Resume pushing".into(),
                },
            )
            .unwrap();

            let live: Vec<_> = db
                .list_executions(Some(&rev.id))
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == ExecutionKind::RevisionImplementation && !e.status.is_terminal())
                .collect();
            assert_eq!(live.len(), 1, "must keep exactly one non-terminal continuation");
            assert_eq!(live[0].id, existing.id);
            assert_eq!(live[0].preferred_workspace_id.as_deref(), Some("ws-warm-265"));
            assert!(
                live[0].allow_dirty,
                "allow_dirty must be transferred from terminal predecessor"
            );
            assert!(
                live[0].prefer_is_soft,
                "prefer_is_soft must be transferred from terminal predecessor"
            );
        }

        // (b) Already-created WaitingDependency continuation that already carries the same
        //     workspace preference but lacks allow_dirty/prefer_is_soft must receive both flags.
        {
            let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
            let pr_url = "https://github.com/foo/bar/pull/266";
            let (_product_id, _chore_id, _attempt, rev) = seed_conflicting_pr_with_revision(&db, pr_url);

            let failed_exec = db.list_executions(Some(&rev.id)).unwrap().pop().unwrap_or_else(|| {
                db.create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&rev.id)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap()
            });
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions
                    SET status = 'running',
                        preferred_workspace_id = 'ws-warm-266',
                        cube_workspace_id = 'ws-warm-266',
                        preserved_commit_id = 'deadbeef02'
                  WHERE id = ?1",
                [&failed_exec.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'active', autostart = 0 WHERE id = ?1",
                [&rev.id],
            )
            .unwrap();
            drop(conn);
            db.record_worker_failure(&failed_exec.id, "push hook failed").unwrap();

            ask_progression_resume_or_park(&db, &rev.id, "Resume pushing");

            let existing = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&rev.id)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::WaitingDependency)
                        .preferred_workspace_id("ws-warm-266")
                        .build(),
                )
                .unwrap();
            assert!(!existing.allow_dirty);
            assert!(!existing.prefer_is_soft);

            db.answer_operator_question(
                &rev.id,
                OperatorAnswer::MultipleChoice {
                    value: "Resume pushing".into(),
                },
            )
            .unwrap();

            let live: Vec<_> = db
                .list_executions(Some(&rev.id))
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == ExecutionKind::RevisionImplementation && !e.status.is_terminal())
                .collect();
            assert_eq!(live.len(), 1, "must keep exactly one non-terminal continuation");
            assert_eq!(live[0].id, existing.id);
            assert_eq!(live[0].preferred_workspace_id.as_deref(), Some("ws-warm-266"));
            assert!(
                live[0].allow_dirty,
                "allow_dirty must be applied when existing preference matches recovery workspace"
            );
            assert!(
                live[0].prefer_is_soft,
                "prefer_is_soft must be applied when existing preference matches recovery workspace"
            );
        }

        // (c) Already-created Ready continuation with a conflicting workspace preference must
        //     keep its preference and must not receive recovery flags for the other workspace.
        {
            let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
            let pr_url = "https://github.com/foo/bar/pull/267";
            let (_product_id, _chore_id, _attempt, rev) = seed_conflicting_pr_with_revision(&db, pr_url);

            let failed_exec = db.list_executions(Some(&rev.id)).unwrap().pop().unwrap_or_else(|| {
                db.create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&rev.id)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap()
            });
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions
                    SET status = 'running',
                        preferred_workspace_id = 'ws-warm-267',
                        cube_workspace_id = 'ws-warm-267',
                        preserved_commit_id = 'deadbeef03'
                  WHERE id = ?1",
                [&failed_exec.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'active', autostart = 0 WHERE id = ?1",
                [&rev.id],
            )
            .unwrap();
            drop(conn);
            db.record_worker_failure(&failed_exec.id, "push hook failed").unwrap();

            ask_progression_resume_or_park(&db, &rev.id, "Resume pushing");

            let existing = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&rev.id)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Ready)
                        .preferred_workspace_id("ws-other-267")
                        .build(),
                )
                .unwrap();

            db.answer_operator_question(
                &rev.id,
                OperatorAnswer::MultipleChoice {
                    value: "Resume pushing".into(),
                },
            )
            .unwrap();

            let live: Vec<_> = db
                .list_executions(Some(&rev.id))
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == ExecutionKind::RevisionImplementation && !e.status.is_terminal())
                .collect();
            assert_eq!(live.len(), 1, "must keep exactly one non-terminal continuation");
            assert_eq!(live[0].id, existing.id);
            assert_eq!(live[0].preferred_workspace_id.as_deref(), Some("ws-other-267"));
            assert!(!live[0].allow_dirty, "conflicting workspace must not get allow_dirty");
            assert!(
                !live[0].prefer_is_soft,
                "conflicting workspace must not get prefer_is_soft"
            );
        }
    }
}
