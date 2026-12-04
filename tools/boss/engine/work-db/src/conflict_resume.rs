//! Resume handling and churn-guard reset when an owner resumes a blocked
//! revision or merge-conflict remediation episode.

use boss_protocol::{
    CREATED_VIA_MERGE_CONFLICT_PREFIX, ChoiceDisposition, DispatchAdmissionEntryPoint, ExecutionKind, ExecutionStatus,
    LAST_STATUS_ACTOR_HUMAN, OperatorAnswer, OperatorAnswerType, OperatorQuestionView, ProgressionQuestionCriterion,
    RequestExecutionInput, TaskKind, TaskStatus,
};
use rusqlite::{Connection, OptionalExtension, params};

use super::*;

const CONFLICT_CHURN_RESET_ROWID_PREFIX: &str = "conflict_churn_reset_rowid:";

fn churn_reset_metadata_key(work_item_id: &str) -> String {
    format!("{CONFLICT_CHURN_RESET_ROWID_PREFIX}{work_item_id}")
}

/// Highest `conflict_resolutions.rowid` waived by an explicit human resume for
/// `work_item_id` (or `0` when no human resume has occurred).
///
/// Only attempts inserted *after* this `rowid` count toward
/// [`CHURN_GUARD_THRESHOLD`], so a human explicitly choosing `resume` resets
/// the repeated-attempts stop for that retry while preserving the cap if 3 new
/// attempts fail again after the resume.
pub(crate) fn human_conflict_churn_reset_rowid_on(conn: &Connection, work_item_id: &str) -> Result<i64> {
    let key = churn_reset_metadata_key(work_item_id);
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [&key], |row| row.get(0))
        .optional()?;
    Ok(raw.and_then(|s| s.parse::<i64>().ok()).unwrap_or(0))
}

/// Record that a human explicitly chose to retry/resume conflict work on
/// `work_item_id` (or one of its revision descendants).
///
/// Advances `conflict_churn_reset_rowid:<root_id>` to the root's current
/// `MAX(rowid)` in `conflict_resolutions`, releases any prior
/// `churn_threshold_exceeded` row's `(work_item_id, base_sha_at_trigger,
/// head_sha_before)` slot so a fresh re-arm is not blocked by the old stop
/// record, and resolves `conflict_remediation_stopped` attention on the root.
pub(crate) fn record_human_conflict_churn_reset_on(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
) -> Result<Option<(String, i64)>> {
    let root_id = chain_root(conn, work_item_id).unwrap_or_else(|_| work_item_id.to_owned());
    let max_rowid: i64 = conn.query_row(
        "SELECT COALESCE(MAX(rowid), 0) FROM conflict_resolutions WHERE work_item_id = ?1",
        [&root_id],
        |row| row.get(0),
    )?;
    if max_rowid == 0 {
        return Ok(None);
    }

    let key = churn_reset_metadata_key(&root_id);
    let val = max_rowid.to_string();
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, val],
    )?;

    let released = conn.execute(
        "UPDATE conflict_resolutions
            SET status              = 'superseded',
                base_sha_at_trigger = NULL,
                failure_reason      = 'superseded_human_resume'
          WHERE work_item_id = ?1
            AND status = 'abandoned'
            AND failure_reason = ?2",
        params![root_id, CHURN_GUARD_REASON],
    )?;
    resolve_attention_kind_in_tx(conn, &root_id, CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND)?;
    if released > 0 {
        stage_task_board_change(pending, conn, &root_id)?;
    }

    tracing::info!(
        root_work_item_id = %root_id,
        resumed_work_item_id = %work_item_id,
        reset_rowid = max_rowid,
        released_churn_rows = released,
        "conflict_resume: human resume reset conflict churn guard watermark",
    );
    Ok(Some((root_id, max_rowid)))
}

fn offers_non_resume_disposition(answer_type: &OperatorAnswerType) -> bool {
    matches!(
        answer_type,
        OperatorAnswerType::MultipleChoice { options, .. }
            if options.iter().any(|o| o.disposition != ChoiceDisposition::Resume)
    )
}

/// Whether the owner's answer on `question` instructs the engine to resume and
/// re-dispatch a blocked revision (rather than merely recording a policy note
/// or leaving an unbound "keep waiting" option waiting).
fn resume_answer_starts_revision(
    conn: &Connection,
    proposal_id: &str,
    question: &OperatorQuestionView,
    disposition: Option<ChoiceDisposition>,
) -> Result<bool> {
    if disposition != Some(ChoiceDisposition::Resume) {
        return Ok(false);
    }
    if proposal_id.is_empty() {
        return Ok(true);
    }
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM worker_proposals WHERE id = ?1 AND kind = 'run_done'",
            [proposal_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(payload) = payload else {
        return Ok(true);
    };
    let Ok(actions) = boss_protocol::run_done_answer_actions(&payload) else {
        return Ok(false);
    };
    if !actions.is_empty() {
        // When the question carried `--on-answer` actions, only the choice
        // bound to an executable action mutates board state (already applied by
        // `answer_actions`); an unbound alternative (such as "Keep waiting")
        // carries the decision without forcing a worker start.
        return Ok(false);
    }
    let asks_for_an_action = matches!(
        boss_protocol::run_done_question_criterion(&payload),
        Some(ProgressionQuestionCriterion::HumanOnlyAction | ProgressionQuestionCriterion::VerbsExhausted)
    );
    Ok(asks_for_an_action || offers_non_resume_disposition(&question.answer_type))
}

fn prior_revision_workspace(conn: &Connection, rev_id: &str) -> Result<(Option<String>, bool)> {
    let row: Option<(Option<String>, bool)> = conn
        .query_row(
            "SELECT COALESCE(NULLIF(cube_workspace_id, ''), NULLIF(preferred_workspace_id, '')),
                    COALESCE(preserved_commit_id IS NOT NULL AND preserved_commit_id != '', 0)
               FROM work_executions
              WHERE work_item_id = ?1
                AND kind = 'revision_implementation'
              ORDER BY created_at DESC, id DESC
              LIMIT 1",
            [rev_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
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
    pub chosen: &'a OperatorAnswer,
    pub disposition: Option<ChoiceDisposition>,
    pub pr_checker: &'a dyn PrStateChecker,
    pub actor: &'a str,
    pub provenance: Option<&'a str>,
    pub now: &'a str,
    #[builder(default)]
    pub suppress_start: bool,
}

/// Complete revision resume and conflict churn-guard reset inside
/// [`WorkDb::answer_operator_question_from`].
///
/// Ensures that:
/// 1. Answering `resume` to a progression-diagnosed or worker-asked question on
///    a failed/blocked revision transitions the revision back to `todo`
///    (`autostart = true`), re-opens any retired spawning attempt, and mints a
///    `Ready` (or `WaitingDependency`) `RevisionImplementation` execution
///    inheriting the prior worker's warm workspace.
/// 2. Any human `resume` on a conflict revision (or its parent PR item) resets
///    the conflict churn-guard watermark on that PR's root so pre-resume
///    attempts (such as host push-hook failures) cannot pre-abandon the retry
///    with `churn_threshold_exceeded`.
pub(crate) fn apply_post_answer_resume_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    input: PostAnswerResumeInput<'_>,
    effect: &mut crate::question_dedup::ItemAnswerEffect,
) -> Result<()> {
    let ladder_question = crate::progression_ladder::is_ladder_question(tx, &input.question.id)?;
    let has_mismatch_attempt = crate::conflict_mismatch::attempt_for_question(tx, &input.question.id)?.is_some();

    let mut candidate_ids: Vec<String> = vec![input.work_item_id.to_owned()];
    for linked_id in &effect.touched_work_item_ids {
        if !candidate_ids.contains(linked_id) {
            candidate_ids.push(linked_id.clone());
        }
    }

    let is_human_affirmative_resume = input.actor == LAST_STATUS_ACTOR_HUMAN
        && (input.disposition == Some(ChoiceDisposition::Resume)
            || matches!(
                (input.chosen, &input.question.answer_type),
                (OperatorAnswer::YesNo { value: true }, OperatorAnswerType::YesNo)
            ));

    if is_human_affirmative_resume {
        for item_id in &candidate_ids {
            if let Some((root_id, _)) = record_human_conflict_churn_reset_on(pending, tx, item_id)?
                && root_id != input.work_item_id
                && !effect.touched_work_item_ids.contains(&root_id)
            {
                effect.touched_work_item_ids.push(root_id);
            }
        }
    }

    if ladder_question || has_mismatch_attempt {
        return Ok(());
    }
    if !resume_answer_starts_revision(tx, input.proposal_id, input.question, input.disposition)? {
        return Ok(());
    }
    let _ = input.pr_checker;

    let basis = crate::task_status_audit::compose_basis("operator_question_revision_resume", input.provenance);
    for item_id in candidate_ids {
        let Some(rev) = query_task(tx, &item_id)? else {
            continue;
        };
        if rev.kind != TaskKind::Revision
            || rev.deleted_at.is_some()
            || matches!(
                rev.status,
                TaskStatus::Done | TaskStatus::Archived | TaskStatus::InReview
            )
        {
            continue;
        }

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
            if existing_pref.is_none()
                && let Some(ws) = prior_workspace.as_deref()
            {
                tx.execute(
                    "UPDATE work_executions
                        SET preferred_workspace_id = ?2,
                            allow_dirty            = CASE WHEN ?3 != 0 THEN 1 ELSE allow_dirty END,
                            prefer_is_soft         = CASE WHEN ?3 != 0 THEN 1 ELSE prefer_is_soft END
                      WHERE id = ?1",
                    params![exec_id, ws, i64::from(has_preserved)],
                )?;
            }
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
            if let Some((exec_id, existing_pref)) = non_terminal_revision_execution(tx, &rev.id)?
                && existing_pref.is_none()
                && let Some(ws) = prior_workspace.as_deref()
            {
                tx.execute(
                    "UPDATE work_executions
                        SET preferred_workspace_id = ?2,
                            allow_dirty            = CASE WHEN ?3 != 0 THEN 1 ELSE allow_dirty END,
                            prefer_is_soft         = CASE WHEN ?3 != 0 THEN 1 ELSE prefer_is_soft END
                      WHERE id = ?1",
                    params![exec_id, ws, i64::from(has_preserved)],
                )?;
            }
            continue;
        }

        let mut started_explicitly = false;
        if !input.suppress_start {
            tx.execute_batch("SAVEPOINT conflict_resume_explicit_start")?;
            let started = request_execution_in_tx_with_live_check(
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
            if let Some((exec_id, existing_pref)) = non_terminal_revision_execution(tx, &rev.id)?
                && existing_pref.is_none()
                && let Some(ws) = prior_workspace.as_deref()
            {
                tx.execute(
                    "UPDATE work_executions
                        SET preferred_workspace_id = ?2,
                            allow_dirty            = CASE WHEN ?3 != 0 THEN 1 ELSE allow_dirty END,
                            prefer_is_soft         = CASE WHEN ?3 != 0 THEN 1 ELSE prefer_is_soft END
                      WHERE id = ?1",
                    params![exec_id, ws, i64::from(has_preserved)],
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
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT work_item_id, rowid FROM conflict_resolutions WHERE id = ?1",
                [attempt_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((work_item_id, rowid)) = row else {
            return Ok(false);
        };
        let reset_rowid = human_conflict_churn_reset_rowid_on(&conn, &work_item_id)?;
        Ok(reset_rowid >= rowid)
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
        CreateExecutionInput, CreateRevisionInput, MERGE_BLOCKING_KIND_CONFLICT, ProposalKind, ProposalState,
        ReviewSection,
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
    fn progression_resume_redispatches_failed_conflict_revision_and_keeps_it_live() {
        let db = WorkDb::open(":memory:".into()).unwrap();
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
        let db = WorkDb::open(":memory:".into()).unwrap();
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
        let db = WorkDb::open(":memory:".into()).unwrap();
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
            assert_eq!(card.status, TaskStatus::Blocked);
            assert_eq!(card.blocked_reason.as_deref(), Some("merge_conflict"));
            assert!(
                !card.has_in_progress_revision,
                "archived conflict revision must not keep has_in_progress_revision true"
            );
            assert!(card.merge_queue_state.is_none());
            let blocking = card
                .merge_blocking_state
                .as_ref()
                .expect("stopped conflict must project a merge_blocking_state");
            assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_CONFLICT);
            assert!(
                blocking.badge_label.contains("needs a human"),
                "badge_label should surface human action needed, got: {}",
                blocking.badge_label
            );
            assert!(
                blocking.status_line.contains("needs a human"),
                "status_line should surface human action needed, got: {}",
                blocking.status_line
            );
            assert_eq!(card.review_section, Some(ReviewSection::Blocked));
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

        // Filing a manual replacement revision and starting its worker (`status = 'active', autostart = 0`)
        // must flip the card back from "needs a human" to "Resolving conflict" while the worker runs.
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let manual_rev = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore_id)
                    .description("Manually resolve conflict")
                    .force_duplicate(true)
                    .build(),
                &checker,
            )
            .unwrap();
        let manual_exec = db.list_executions(Some(&manual_rev.id)).unwrap().pop().unwrap();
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
}
