//! Same-PR revision dispatch and per-comment outcomes for review-guide
//! feedback. Design: `tools/boss/docs/designs/automatic-pr-review-guides.md`
//! §"Comments target the implementation".

use super::feedback_target::FeedbackTarget;
use super::revise_doc::{ClaimOutcome, claim_revisable_comments_in_tx, push_comment_directive_block};
use super::revision_helpers::assert_parent_revisable_and_insert_with_attribution;
use super::*;
use crate::task_status_audit::WriteAttribution;
use boss_protocol::{GuideCommentOutcome, THREAD_ENTRY_AUTHOR_ENGINE};

/// Result of recording a grounded per-comment guide outcome. Regeneration
/// is attempted after the outcome writes commit, so a retry failure does
/// not roll back the recorded disposition — and, because the outcome is
/// already durably recorded at that point, a regeneration failure is
/// reported as a warning inside this `Ok` result rather than surfacing as
/// an `Err` from [`WorkDb::record_guide_comment_outcome`]: the caller must
/// still treat the outcome as successfully recorded (publish the comment
/// invalidation, etc.) even when regeneration failed.
#[derive(Debug)]
pub struct RecordedGuideCommentOutcome {
    pub comment: WorkComment,
    /// `Some(Ok(_))` when regeneration was requested and queued
    /// successfully, `Some(Err(_))` when it was requested but the retry
    /// call itself failed (the error's `Display` text), `None` when
    /// regeneration was not requested at all.
    pub regeneration: Option<Result<RetryReviewGuideOutcome, String>>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Same-PR revision for a `pr_review_guide` artifact. Claims comments and
    /// inserts the revision in one transaction so a losing concurrent claim
    /// creates no spare task. Closed/merged/missing PRs return `PrClosed`
    /// with no chore fallback.
    pub(crate) fn revise_guide_pr(
        &self,
        input: ReviseDocInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
    ) -> Result<ReviseDocOutcome> {
        self.revise_guide_pr_with_approval(input, pr_checker, actor, None)
    }

    /// [`Self::revise_guide_pr`], optionally approving an answer proposal
    /// `(entry_id, edited instruction)` in the same transaction that claims
    /// the comment and inserts the revision. Any outcome other than `Created`
    /// rolls the approval back.
    pub(crate) fn revise_guide_pr_with_approval(
        &self,
        input: ReviseDocInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        approval: Option<(&str, Option<String>)>,
    ) -> Result<ReviseDocOutcome> {
        // A retry of an approved proposal answers with its revision even after
        // the PR has since closed.
        if let Some((entry_id, _)) = &approval
            && let Some(task_id) = self.approved_proposal_revision(entry_id)?
        {
            return Ok(ReviseDocOutcome::AlreadyInFlight { task_id });
        }
        let Some(FeedbackTarget::PullRequestImplementation {
            series_id,
            canonical_pr,
            chain_root_id,
            pr_lifecycle,
            pr_url,
            ..
        }) = self.resolve_feedback_target(&input.artifact_kind, &input.artifact_id)?
        else {
            return Ok(ReviseDocOutcome::NotApplicable {
                reason: format!(
                    "{}:{} is not a review-guide series bound to an implementation PR",
                    input.artifact_kind, input.artifact_id
                ),
            });
        };
        if pr_lifecycle != DocOwnerPrLifecycle::Open {
            return Ok(ReviseDocOutcome::PrClosed {
                reason: "This PR can no longer be revised.".to_owned(),
            });
        }

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((entry_id, instruction)) = &approval {
            // Re-check under the write lock: two approvals may both have seen
            // the proposal as open before either took it.
            let entry = comment_thread_entries::load_entry(&tx, entry_id)?;
            if let Some(proposal) = entry.proposed_edit
                && proposal.state == boss_protocol::ProposedEditState::Approved
            {
                return Ok(ReviseDocOutcome::AlreadyInFlight {
                    task_id: proposal.revision_id.context("approved proposal has no revision")?,
                });
            }
            comment_thread_entries::prepare_approval(&tx, entry_id, instruction.clone())?;
        }
        let candidates = comments::query_revisable_comments(
            &tx,
            &input.artifact_kind,
            &input.artifact_id,
            input.comment_ids.as_deref(),
        )?;
        if candidates.is_empty() {
            return Ok(ReviseDocOutcome::NoUnresolvedComments);
        }

        let directive = compose_guide_comment_directive(&tx, &canonical_pr, &series_id, &candidates);
        let name = format!(
            "Address {} reviewer comment{}",
            candidates.len(),
            if candidates.len() == 1 { "" } else { "s" }
        );
        let created_via = format!("{CREATED_VIA_GUIDE_COMMENT_PREFIX}{series_id}");
        let revision_input = CreateRevisionInput::builder()
            .parent_task_id(chain_root_id)
            .description(directive)
            .name(name)
            .created_via(created_via)
            .force_duplicate(true)
            .build();

        let mut pending = PendingEvents::new();
        let trigger = boss_protocol::CreationTrigger::CommentFeedback {
            comment_series_id: Some(series_id.to_string()),
            artifact_kind: Some(input.artifact_kind.clone()),
            artifact_id: Some(input.artifact_id.clone()),
        };
        let task = match assert_parent_revisable_and_insert_with_attribution(
            &mut pending,
            &tx,
            revision_input,
            pr_checker,
            WriteAttribution {
                actor,
                provenance: None,
            },
            trigger,
        ) {
            Ok(task) => task,
            Err(err) if err.downcast_ref::<RevisionGateError>().is_some() => {
                return Ok(ReviseDocOutcome::PrClosed {
                    reason: "This PR can no longer be revised.".to_owned(),
                });
            }
            Err(err) => return Err(err),
        };

        match claim_revisable_comments_in_tx(&tx, &candidates, &task.id)? {
            ClaimOutcome::Claimed(addressed_comment_ids) => {
                let excluded_comment_ids =
                    comments::query_excluded_revisable_comment_ids(&tx, &input.artifact_kind, &input.artifact_id)?
                        .into_iter()
                        .filter(|id| !addressed_comment_ids.contains(id))
                        .collect::<Vec<_>>();
                let task_id = task.id.clone();
                if let Some((entry_id, _)) = &approval {
                    let entry = comment_thread_entries::load_entry(&tx, entry_id)?;
                    let mut proposal = entry.proposed_edit.context("approved answer has no proposal")?;
                    proposal.revision_id = Some(task_id.clone());
                    comment_thread_entries::save_proposal(&tx, entry_id, &proposal)?;
                }
                commit_and_publish(tx, pending, self.event_bus())?;
                Ok(ReviseDocOutcome::Created {
                    task_id,
                    task_kind: "revision".to_owned(),
                    addressed_comment_ids,
                    excluded_comment_ids,
                    pr_url,
                })
            }
            ClaimOutcome::AlreadyInFlight(winner_task_id) => {
                drop(tx);
                Ok(ReviseDocOutcome::AlreadyInFlight {
                    task_id: winner_task_id,
                })
            }
            ClaimOutcome::NoneLeft => {
                drop(tx);
                Ok(ReviseDocOutcome::NoUnresolvedComments)
            }
        }
    }

    /// The revision an already-approved proposal created, if any.
    pub(crate) fn approved_proposal_revision(&self, entry_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let entry = comment_thread_entries::load_entry(&conn, entry_id)?;
        let Some(proposal) = entry.proposed_edit else {
            return Ok(None);
        };
        if proposal.state != boss_protocol::ProposedEditState::Approved {
            return Ok(None);
        }
        Ok(Some(proposal.revision_id.context("approved proposal has no revision")?))
    }

    /// Record a grounded per-comment outcome for a guide-feedback revision.
    /// The comment must already be claimed by `revise_task_id`. Load, claim
    /// check, outcome upsert, thread-entry write, and optional resolve all
    /// run in one IMMEDIATE transaction so a concurrent reopen/reclaim
    /// cannot be overwritten by a stale caller. Re-recording the same
    /// `(comment_id, revise_task_id)` updates the existing answer thread
    /// entry in place rather than appending a duplicate. If the revision
    /// has already been delivered successfully (`in_review`, or `done`/
    /// `archived`), the comment resolves immediately.
    pub fn record_guide_comment_outcome(
        &self,
        revise_task_id: &str,
        outcome: GuideCommentOutcome,
    ) -> Result<RecordedGuideCommentOutcome> {
        self.record_guide_comment_outcome_applied(revise_task_id, outcome, None)
    }

    /// [`Self::record_guide_comment_outcome`] that also records a spoke
    /// submission's result in the same transaction as the outcome. A replay
    /// whose result row exists re-reads the comment and writes nothing, so a
    /// comment that has since moved on is not refused for an applied outcome.
    pub fn record_guide_comment_outcome_applied(
        &self,
        revise_task_id: &str,
        outcome: GuideCommentOutcome,
        application: Option<crate::SpokeWriteApplication<'_>>,
    ) -> Result<RecordedGuideCommentOutcome> {
        let disposition = outcome.disposition.as_str();
        anyhow::ensure!(
            !outcome.response.trim().is_empty(),
            "guide comment outcome response may not be empty"
        );

        let now = now_string();
        let mut request_regeneration = outcome.request_regeneration;
        let comment_id = outcome.comment_id.clone();
        let series_id;
        {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let comment = super::comments::query_comment(&tx, &comment_id)?
                .with_context(|| format!("unknown comment: {comment_id}"))?;
            if let Some(application) = application.as_ref()
                && let Some(existing) = crate::spoke_projection::get_spoke_applied_write_on(&tx, application.key)?
            {
                if !existing.accepted {
                    tx.commit()?;
                    return Ok(RecordedGuideCommentOutcome {
                        comment,
                        regeneration: None,
                    });
                }
                // Replay of a crash after the outcome row committed: if the
                // stored row asked for regeneration, still run the token-
                // keyed retry. AlreadyRequested is the expected answer when
                // the first attempt already queued it.
                let stored: Option<i64> = tx
                    .query_row(
                        "SELECT request_regeneration FROM guide_comment_outcomes WHERE comment_id = ?1",
                        [&comment_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                request_regeneration = stored == Some(1);
                series_id = comment.artifact_id.clone();
                tx.commit()?;
            } else {
                anyhow::ensure!(
                    comment.artifact_kind == "pr_review_guide",
                    "guide outcomes apply only to review-guide comments"
                );
                anyhow::ensure!(
                    comment.revise_task_id.as_deref() == Some(revise_task_id),
                    "comment {} is not claimed by revision {revise_task_id}",
                    comment.id
                );
                anyhow::ensure!(
                    comment.status == COMMENT_STATUS_IN_REVISION,
                    "comment {} is not in_revision",
                    comment.id
                );
                series_id = comment.artifact_id.clone();
                tx.execute(
                    "INSERT INTO guide_comment_outcomes
                 (comment_id, revise_task_id, disposition, response, request_regeneration, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(comment_id) DO UPDATE SET
                     revise_task_id = excluded.revise_task_id,
                     disposition = excluded.disposition,
                     response = excluded.response,
                     request_regeneration = excluded.request_regeneration,
                     created_at = excluded.created_at",
                    params![
                        comment_id,
                        revise_task_id,
                        disposition,
                        outcome.response,
                        request_regeneration as i64,
                        now
                    ],
                )?;
                // A re-record for the same comment (retry after a transport
                // failure, or the worker re-running `boss comment guide-outcome`)
                // must update the existing thread entry rather than append a
                // duplicate — the outcome upsert above is already idempotent on
                // `comment_id`, so the thread entry should be too.
                let existing_entry_id: Option<String> = tx
                    .query_row(
                        &format!(
                            "SELECT id FROM comment_thread_entries
                         WHERE comment_id = ?1 AND revise_task_id = ?2 AND entry_kind = '{THREAD_ENTRY_KIND_ANSWER}'"
                        ),
                        params![comment_id, revise_task_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match existing_entry_id {
                    Some(entry_id) => {
                        tx.execute(
                            "UPDATE comment_thread_entries SET body = ?2, created_at = ?3 WHERE id = ?1",
                            params![entry_id, outcome.response, now],
                        )?;
                    }
                    None => {
                        let entry_id = next_id("cte");
                        tx.execute(
                            "INSERT INTO comment_thread_entries \
                         (id, comment_id, entry_kind, author, body, revise_task_id, answer_agent_run_id, created_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
                            params![
                                entry_id,
                                comment_id,
                                THREAD_ENTRY_KIND_ANSWER,
                                THREAD_ENTRY_AUTHOR_ENGINE,
                                outcome.response,
                                revise_task_id,
                                now
                            ],
                        )?;
                    }
                }
                if self.guide_revision_was_delivered_successfully_on(&tx, revise_task_id)? {
                    tx.execute(
                        &format!(
                            "UPDATE work_comments
                         SET status = '{COMMENT_STATUS_RESOLVED}',
                             status_actor = 'engine',
                             updated_at = ?2,
                             dismissed_at = ?2
                         WHERE id = ?1
                           AND status = '{COMMENT_STATUS_IN_REVISION}'
                           AND revise_task_id = ?3"
                        ),
                        params![comment_id, now, revise_task_id],
                    )?;
                }
                crate::spoke_projection::record_application_on(&tx, application)?;
                tx.commit()?;
            }
        }

        let regeneration = if request_regeneration {
            match self.root_task_id_for_review_guide_series(&series_id)? {
                Some(root) => {
                    let token = format!("guide-regen:{revise_task_id}");
                    match self.retry_pr_review_guide(&root, Some(&token), boss_review_guide::PROMPT_VERSION) {
                        Ok(outcome) => Some(Ok(outcome)),
                        Err(err) => {
                            // The outcome row, thread entry, and any
                            // resolve above already committed — this
                            // comment's disposition is durably recorded
                            // regardless of what happens here. Report the
                            // failure inside the `Ok` result (see the
                            // field doc) instead of returning `Err`, so the
                            // caller doesn't treat an already-recorded
                            // outcome as failed and skip the comment
                            // invalidation.
                            tracing::error!(
                                revise_task_id,
                                comment_id = %comment_id,
                                series_id = %series_id,
                                error = %format!("{err:#}"),
                                "guide outcome recorded but regeneration request failed"
                            );
                            Some(Err(format!("{err:#}")))
                        }
                    }
                }
                None => {
                    tracing::warn!(
                        revise_task_id,
                        comment_id = %comment_id,
                        series_id = %series_id,
                        "guide outcome requested regeneration but the series has no root task"
                    );
                    None
                }
            }
        } else {
            None
        };

        let comment = self
            .get_comment(&comment_id)?
            .with_context(|| format!("missing comment after outcome: {comment_id}"))?;
        Ok(RecordedGuideCommentOutcome { comment, regeneration })
    }

    fn guide_revision_was_delivered_successfully_on(&self, conn: &Connection, task_id: &str) -> Result<bool> {
        let Some(task) = query_task(conn, task_id)? else {
            return Ok(false);
        };
        Ok(matches!(
            task.status,
            TaskStatus::InReview | TaskStatus::Done | TaskStatus::Archived
        ))
    }
}

/// Select no-op attention in the transaction that reconciles comments.
pub(super) fn no_op_attention_on(conn: &Connection, task_id: &str) -> Result<Option<CreateAttentionItemInput>> {
    let mut statement = conn.prepare(
        "SELECT id FROM work_comments c WHERE revise_task_id = ?1
         AND NOT EXISTS (SELECT 1 FROM guide_comment_outcomes o
                         WHERE o.comment_id = c.id AND o.revise_task_id = ?1)
         ORDER BY id",
    )?;
    let outstanding = statement
        .query_map([task_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if outstanding.is_empty() {
        return Ok(None);
    }
    Ok(Some(CreateAttentionItemInput {
        kind: boss_engine_storage_values::attention_kinds::REVISION_NO_OP_ATTENTION_KIND.into(),
        title: "Guide revision closed with outstanding comments".into(),
        body_markdown: format!(
            "The guide revision closed without recording a disposition for these comments: {}. They remain outstanding; inspect their threads and complete their outcomes.",
            outstanding.join(", ")
        ),
        ..Default::default()
    }))
}

/// Resolve-side of guide-aware reconciliation: document comments still
/// resolve on task completion; guide comments resolve only when a
/// disposition was recorded. Missing dispositions stay `in_revision`.
pub(crate) fn resolve_guide_aware_comments(conn: &Connection, task_id: &str, now: &str) -> Result<usize> {
    conn.execute(
        &format!(
            "UPDATE work_comments
             SET status = '{COMMENT_STATUS_RESOLVED}',
                 status_actor = 'engine',
                 updated_at = ?2,
                 dismissed_at = ?2
             WHERE revise_task_id = ?1
               AND status = '{COMMENT_STATUS_IN_REVISION}'
               AND (
                   artifact_kind != 'pr_review_guide'
                   OR EXISTS (
                       SELECT 1 FROM guide_comment_outcomes o
                       WHERE o.comment_id = work_comments.id
                         AND o.revise_task_id = ?1
                   )
               )"
        ),
        params![task_id, now],
    )
    .map_err(Into::into)
}

/// Assemble the worker directive from every addressed guide comment: the
/// comment id, its guide version triple, then its block from
/// [`push_comment_directive_block`] (quoted section, body, and any
/// answer-agent-reply / operator-follow-up bridge context — the same
/// bridging `compose_doc_comment_directive` supplies for the document path,
/// which matters here because `spawn_followup_classifier` can reclassify a
/// guide follow-up into a revision). The same-PR revision instructions and
/// the `boss comment guide-outcome` usage line are NOT repeated here — they
/// live in `compose_revision_directive`'s `CREATED_VIA_GUIDE_COMMENT_PREFIX`
/// branch (`runner/prompt.rs`), which fires for every dispatch of this
/// revision, so keeping one copy avoids the two prose blocks drifting apart.
fn compose_guide_comment_directive(
    conn: &Connection,
    canonical_pr: &str,
    series_id: &str,
    comments: &[WorkComment],
) -> String {
    let mut out = format!(
        "Reviewer comment{} on review guide `{series_id}` for `{canonical_pr}` request{} a change to the PR implementation/tests.\n\n",
        if comments.len() == 1 { "" } else { "s" },
        if comments.len() == 1 { "s" } else { "" },
    );
    for comment in comments {
        out.push_str(&format!("Comment {}:\n", comment.id));
        if let Some(context) = &comment.guide_context {
            out.push_str(&format!(
                "Guide version {} (comparison {}, head {}).\n",
                context.version_id, context.comparison_id, context.head_sha
            ));
        }
        push_comment_directive_block(conn, &mut out, comment);
    }
    out.push_str(
        "Please update the PR implementation and tests. Do not treat a regenerated guide as completing this work.",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{open_db, review_guide_source_packet};
    use crate::{FakePrStateChecker, PrOpenState, RetryReviewGuideOutcome, WorkerPrCompletionTarget};
    use boss_protocol::{
        CreateExecutionInput, ExecutionKind, ExecutionStatus, FinishExecutionRunInput, GuideCommentDisposition,
        GuideCommentOutcome, THREAD_ENTRY_KIND_ANSWER, THREAD_ENTRY_KIND_OPERATOR_FOLLOWUP, TaskKind, WorkItem,
        WorkItemPatch,
    };

    fn open_checker() -> FakePrStateChecker {
        FakePrStateChecker::always(PrOpenState::Open)
    }

    fn seed_open_guide(db: &WorkDb) -> (String, String, String) {
        let (root, series) = crate::test_support::seed_published_guide(db, 9);
        (root, series, "https://github.com/acme/widget/pull/9".to_owned())
    }

    fn make_guide_comment(db: &WorkDb, series: &str, body: &str) -> WorkComment {
        crate::test_support::add_guide_comment(db, series, body)
    }

    #[test]
    fn revise_guide_creates_same_pr_revision_and_claims_comments() {
        let (_dir, db) = open_db();
        let (root, series, pr_url) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let question = make_guide_comment(&db, &series, "why retry?");
        db.set_comment_intent(&question.id, "question", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series.clone())
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created {
            task_id,
            task_kind,
            addressed_comment_ids,
            pr_url: outcome_pr,
            ..
        } = outcome
        else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(task_kind, "revision");
        assert_eq!(outcome_pr.as_deref(), Some(pr_url.as_str()));
        assert_eq!(addressed_comment_ids, vec![c1.id.clone()]);
        let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&task_id).unwrap() else {
            panic!("expected task");
        };
        assert_eq!(task.parent_task_id.as_deref(), Some(root.as_str()));
        assert!(task.created_via.starts_with(CREATED_VIA_GUIDE_COMMENT_PREFIX));
        assert!(task.description.contains("a change to the PR implementation/tests"));
        assert!(task.description.contains(&c1.id));
        let reloaded = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded.status, COMMENT_STATUS_IN_REVISION);
        assert_eq!(db.get_comment(&question.id).unwrap().unwrap().status, "active");
    }

    #[test]
    fn directive_includes_bridged_bucket2_context_when_present() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);

        // Guide follow-ups are classified as PullRequest, so a reclassified
        // question must carry the prior answer and the operator follow-up
        // into the guide directive — the same bridging
        // `push_comment_directive_block` supplies for the document path.
        let c1 = make_guide_comment(&db, &series, "why retry?");
        db.set_comment_intent(&c1.id, "question", 0.9).unwrap();
        db.transition_comment_to_answering(&c1.id).unwrap();
        let run = db
            .create_answer_agent_run(&c1.id, "pr_review_guide", &series, "v0", 0)
            .unwrap();
        db.complete_answer_agent_run(&run.id, "replied", Some("It stops after 3 attempts."), None)
            .unwrap();
        db.create_comment_thread_entry(
            &c1.id,
            THREAD_ENTRY_KIND_ANSWER,
            "engine",
            "It stops after 3 attempts.",
            None,
            Some(&run.id),
        )
        .unwrap();
        db.transition_comment_to_answered(&c1.id).unwrap();
        db.transition_comment_to_awaiting_followup(&c1.id).unwrap();
        db.create_comment_thread_entry(
            &c1.id,
            THREAD_ENTRY_KIND_OPERATOR_FOLLOWUP,
            "user:test@example.com",
            "please make it stop after 5 instead",
            None,
            None,
        )
        .unwrap();
        db.reclassify_comment_intent(&c1.id, "revision", 0.85).unwrap();
        db.transition_comment_awaiting_followup_to_active(&c1.id).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&task_id).unwrap() else {
            panic!("expected task");
        };
        assert!(task.description.contains("It stops after 3 attempts."));
        assert!(task.description.contains("please make it stop after 5 instead"));
    }

    #[test]
    fn closed_pr_refuses_without_chore() {
        let (_dir, db) = open_db();
        let (root, series, _) = seed_open_guide(&db);
        db.update_work_item(
            &root,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        assert!(matches!(outcome, ReviseDocOutcome::PrClosed { .. }));
        let (WorkItem::Task(root_task) | WorkItem::Chore(root_task)) = db.get_work_item(&root).unwrap() else {
            panic!("expected root");
        };
        let chores = db.list_tasks(&root_task.product_id, None, None, false).unwrap();
        assert_eq!(chores.iter().filter(|t| t.kind == TaskKind::Chore).count(), 1);
    }

    #[test]
    fn raced_merge_refuses_without_chore() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let checker = FakePrStateChecker::always(PrOpenState::Merged);
        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &checker,
            )
            .unwrap();
        assert!(matches!(outcome, ReviseDocOutcome::PrClosed { .. }));
    }

    fn start_live_revision_execution(db: &WorkDb, task_id: &str) -> String {
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(task_id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Ready)
                    .repo_remote_url("https://github.com/test/repo")
                    .build(),
            )
            .unwrap();
        let (exec, run) = db
            .start_execution_run(&exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/workspaces/ws-1")
            .unwrap();
        db.finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&exec.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::WaitingHuman)
                .run_status("completed")
                .build(),
        )
        .unwrap();
        exec.id
    }

    #[test]
    fn sequential_duplicate_submit_finds_no_unresolved_comments() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let first = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series.clone())
                    .build(),
                &open_checker(),
            )
            .unwrap();
        assert!(matches!(first, ReviseDocOutcome::Created { .. }));
        let second = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        assert!(
            matches!(second, ReviseDocOutcome::NoUnresolvedComments),
            "a sequential duplicate after in-tx claim sees no remaining revisable comments, got {second:?}"
        );
    }

    #[test]
    fn claim_returns_already_in_flight_when_candidates_already_claimed() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let first = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = first else {
            panic!("expected Created");
        };
        let claimed = db.get_comment(&c1.id).unwrap().unwrap();
        let conn = db.connect().unwrap();
        match super::super::revise_doc::claim_revisable_comments_in_tx(&conn, &[claimed], "task_other").unwrap() {
            super::super::revise_doc::ClaimOutcome::AlreadyInFlight(winner) => assert_eq!(winner, task_id),
            other => panic!("expected AlreadyInFlight, got {other:?}"),
        }
    }

    #[test]
    fn no_op_completion_resolves_dispositioned_guide_comment_only() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let c2 = make_guide_comment(&db, &series, "also fix timeout");
        db.set_comment_intent(&c2.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };
        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::NoChange)
                .response("Current retry already stops on permission errors.")
                .build(),
        )
        .unwrap();
        let exec_id = start_live_revision_execution(&db, &task_id);
        db.record_worker_no_op_completion(&exec_id, "no code change needed", None)
            .unwrap()
            .expect("live execution must complete");
        assert_eq!(db.get_comment(&c1.id).unwrap().unwrap().status, COMMENT_STATUS_RESOLVED);
        assert_eq!(
            db.get_comment(&c2.id).unwrap().unwrap().status,
            COMMENT_STATUS_IN_REVISION,
            "missing disposition must remain outstanding"
        );
    }

    #[test]
    fn pr_completion_resolves_source_changed_guide_comment_only() {
        let (_dir, db) = open_db();
        let (_root, series, pr_url) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let c2 = make_guide_comment(&db, &series, "also fix timeout");
        db.set_comment_intent(&c2.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };
        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::SourceChanged)
                .response("Retry now stops on permission errors.")
                .build(),
        )
        .unwrap();
        let exec_id = start_live_revision_execution(&db, &task_id);
        db.record_worker_pr_completion(&exec_id, &pr_url, None, None, WorkerPrCompletionTarget::InReview, None)
            .unwrap()
            .expect("live execution must complete");
        assert_eq!(db.get_comment(&c1.id).unwrap().unwrap().status, COMMENT_STATUS_RESOLVED);
        assert_eq!(
            db.get_comment(&c2.id).unwrap().unwrap().status,
            COMMENT_STATUS_IN_REVISION,
            "missing disposition must remain outstanding"
        );
    }

    #[test]
    fn terminal_revision_resolves_outcome_immediately() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };
        db.update_work_item(
            &task_id,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let recorded = db
            .record_guide_comment_outcome(
                &task_id,
                GuideCommentOutcome::builder()
                    .comment_id(c1.id.clone())
                    .disposition(GuideCommentDisposition::Answered)
                    .response("Already documented in the current PR.")
                    .build(),
            )
            .unwrap();
        assert_eq!(recorded.comment.status, COMMENT_STATUS_RESOLVED);
    }

    #[test]
    fn outcome_rejects_comment_claimed_by_another_revision() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };
        let err = db
            .record_guide_comment_outcome(
                "task_other",
                GuideCommentOutcome::builder()
                    .comment_id(c1.id.clone())
                    .disposition(GuideCommentDisposition::Answered)
                    .response("wrong revision")
                    .build(),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains(&task_id) || err.to_string().contains("not claimed"),
            "got {err}"
        );
    }

    #[test]
    fn outcome_rejects_comment_no_longer_in_revision() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };
        db.update_work_item(
            &task_id,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::Answered)
                .response("done")
                .build(),
        )
        .unwrap();
        let err = db
            .record_guide_comment_outcome(
                &task_id,
                GuideCommentOutcome::builder()
                    .comment_id(c1.id)
                    .disposition(GuideCommentDisposition::NoChange)
                    .response("retry after resolve")
                    .build(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("not in_revision"), "got {err}");
    }

    #[test]
    fn request_regeneration_queues_a_retry() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };
        let recorded = db
            .record_guide_comment_outcome(
                &task_id,
                GuideCommentOutcome::builder()
                    .comment_id(c1.id)
                    .disposition(GuideCommentDisposition::SourceChanged)
                    .response("Fixed; the quoted guide is stale.")
                    .request_regeneration(true)
                    .build(),
            )
            .unwrap();
        assert!(
            matches!(recorded.regeneration, Some(Ok(RetryReviewGuideOutcome::Created(_)))),
            "got {:?}",
            recorded.regeneration
        );
    }

    #[test]
    fn a_replayed_outcome_still_queues_requested_regeneration() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };
        let outcome = GuideCommentOutcome::builder()
            .comment_id(c1.id.clone())
            .disposition(GuideCommentDisposition::SourceChanged)
            .response("Fixed; the quoted guide is stale.")
            .request_regeneration(true)
            .build();
        let application = crate::SpokeWriteApplication {
            key: "guide-1",
            host_id: "host-a",
            contract: "guide-outcome/1",
        };
        let recorded = db
            .record_guide_comment_outcome_applied(&task_id, outcome.clone(), Some(application))
            .unwrap();
        assert!(
            matches!(recorded.regeneration, Some(Ok(RetryReviewGuideOutcome::Created(_)))),
            "got {:?}",
            recorded.regeneration
        );
        // Replay after the applied-write row exists, even with the incoming
        // payload no longer asking for regeneration: the stored row is the
        // source of truth.
        let replay = GuideCommentOutcome::builder()
            .comment_id(c1.id)
            .disposition(GuideCommentDisposition::SourceChanged)
            .response("Fixed; the quoted guide is stale.")
            .request_regeneration(false)
            .build();
        let replayed = db
            .record_guide_comment_outcome_applied(&task_id, replay, Some(application))
            .unwrap();
        assert!(
            matches!(
                replayed.regeneration,
                Some(Ok(RetryReviewGuideOutcome::AlreadyRequested(_)))
            ),
            "got {:?}",
            replayed.regeneration
        );
    }

    /// A retry failure (no source comparison for the series) must not turn
    /// the whole outcome recording into an error — the disposition is
    /// already committed by the time regeneration is attempted, so the
    /// caller must still get `Ok` with the failure carried inside
    /// `regeneration`.
    #[test]
    fn regeneration_failure_does_not_fail_the_outcome_recording() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series.clone())
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };
        // No comparison at all makes `retry_pr_review_guide` return
        // `Ok(NoComparison)`, not an error, so force a genuine failure
        // instead: point the series' `selected_comparison_id` at a
        // comparison row that doesn't exist. `admit_pr_review_guide_attempt`
        // re-reads that column inside its transaction and sees it still
        // selected (matching what it just read), so the `ensure!` guard
        // passes — but the subsequent INSERT into `pr_review_guide_attempts`
        // trips its `REFERENCES pr_review_guide_source_comparisons(id)`
        // foreign key and returns a real `Err`.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_guide_source_series SET selected_comparison_id = 'prgc_missing' WHERE id = ?1",
                [&series],
            )
            .unwrap();
        let recorded = db
            .record_guide_comment_outcome(
                &task_id,
                GuideCommentOutcome::builder()
                    .comment_id(c1.id.clone())
                    .disposition(GuideCommentDisposition::SourceChanged)
                    .response("Fixed; the quoted guide is stale.")
                    .request_regeneration(true)
                    .build(),
            )
            .expect("recording the outcome must succeed even though regeneration will fail");
        assert_eq!(recorded.comment.id, c1.id, "the disposition must still be recorded");
        assert!(
            matches!(recorded.regeneration, Some(Err(_))),
            "got {:?}",
            recorded.regeneration
        );
        // The outcome row itself is durable, independent of the failed retry.
        let outcome_row: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM guide_comment_outcomes WHERE comment_id = ?1",
                [&c1.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(outcome_row, 1);
    }

    #[test]
    fn re_recording_outcome_replaces_thread_entry() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };
        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::Answered)
                .response("first response")
                .build(),
        )
        .unwrap();
        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::NoChange)
                .response("second response")
                .build(),
        )
        .unwrap();
        let entries = db.list_comment_thread_entries(&c1.id).unwrap();
        let answers: Vec<_> = entries
            .iter()
            .filter(|e| e.entry_kind == THREAD_ENTRY_KIND_ANSWER)
            .collect();
        assert_eq!(answers.len(), 1, "re-record must replace, not append: {answers:?}");
        assert_eq!(answers[0].body, "second response");
    }

    #[test]
    fn guide_directive_includes_followup_thread_context() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "why does this retry?");
        db.set_comment_intent(&c1.id, "question", 0.9).unwrap();
        db.transition_comment_to_answering(&c1.id).unwrap();
        let run = db
            .create_answer_agent_run(&c1.id, "pr_review_guide", &series, "hash", 0)
            .unwrap();
        db.complete_answer_agent_run(&run.id, "replied", Some("It retries on IO errors."), None)
            .unwrap();
        db.create_comment_thread_entry(
            &c1.id,
            THREAD_ENTRY_KIND_ANSWER,
            "engine",
            "It retries on IO errors.",
            None,
            Some(&run.id),
        )
        .unwrap();
        db.transition_comment_to_answered(&c1.id).unwrap();
        db.transition_comment_to_awaiting_followup(&c1.id).unwrap();
        db.create_comment_thread_entry(
            &c1.id,
            THREAD_ENTRY_KIND_OPERATOR_FOLLOWUP,
            "user:test",
            "ok, then make it stop on permission errors",
            None,
            None,
        )
        .unwrap();
        db.reclassify_comment_intent(&c1.id, "revision", 0.85).unwrap();
        db.transition_comment_awaiting_followup_to_active(&c1.id).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&task_id).unwrap() else {
            panic!("expected task");
        };
        assert!(
            task.description.contains("ok, then make it stop on permission errors"),
            "follow-up must appear in the directive:\n{}",
            task.description
        );
        assert!(
            task.description.contains("It retries on IO errors."),
            "bridged answer-agent reply must appear in the directive:\n{}",
            task.description
        );
    }

    #[test]
    fn source_changed_and_answered_dispositions_are_persisted() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let c2 = make_guide_comment(&db, &series, "why not exponential backoff?");
        db.set_comment_intent(&c2.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };

        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::SourceChanged)
                .response("Switched retries to stop after 3 attempts.")
                .build(),
        )
        .unwrap();
        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c2.id.clone())
                .disposition(GuideCommentDisposition::Answered)
                .response("Exponential backoff isn't needed here; the endpoint is idempotent.")
                .build(),
        )
        .unwrap();

        // Scoped so the connection guard (a single shared `Mutex<Connection>`,
        // not a pool — see `WorkDb::conn`) is released before the
        // `list_comment_thread_entries` calls below reacquire it; holding it
        // open across those calls deadlocks on the same thread.
        {
            let conn = db.connect().unwrap();
            let d1: String = conn
                .query_row(
                    "SELECT disposition FROM guide_comment_outcomes WHERE comment_id = ?1",
                    [&c1.id],
                    |row| row.get(0),
                )
                .unwrap();
            let d2: String = conn
                .query_row(
                    "SELECT disposition FROM guide_comment_outcomes WHERE comment_id = ?1",
                    [&c2.id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(d1, GuideCommentDisposition::SourceChanged.as_str());
            assert_eq!(d2, GuideCommentDisposition::Answered.as_str());
        }

        let entries1 = db.list_comment_thread_entries(&c1.id).unwrap();
        assert!(
            entries1
                .iter()
                .any(|e| e.body.contains("Switched retries to stop after 3 attempts."))
        );
        let entries2 = db.list_comment_thread_entries(&c2.id).unwrap();
        assert!(entries2.iter().any(|e| e.body.contains("the endpoint is idempotent")));
    }

    #[test]
    fn re_recording_an_outcome_updates_the_existing_thread_entry_without_duplicating() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };

        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::NoChange)
                .response("first pass response")
                .build(),
        )
        .unwrap();
        // A worker re-running `boss comment guide-outcome` for the same
        // comment — after a transport failure, or simply re-recording with
        // a refined response — must update the existing thread entry rather
        // than append a duplicate.
        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::SourceChanged)
                .response("refined response after re-record")
                .build(),
        )
        .unwrap();

        let entries = db.list_comment_thread_entries(&c1.id).unwrap();
        let answer_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.entry_kind == THREAD_ENTRY_KIND_ANSWER)
            .collect();
        assert_eq!(
            answer_entries.len(),
            1,
            "re-recording must not duplicate the thread entry: {entries:?}"
        );
        assert_eq!(answer_entries[0].body, "refined response after re-record");

        let conn = db.connect().unwrap();
        let disposition: String = conn
            .query_row(
                "SELECT disposition FROM guide_comment_outcomes WHERE comment_id = ?1",
                [&c1.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(disposition, GuideCommentDisposition::SourceChanged.as_str());
    }

    #[test]
    fn request_regeneration_triggers_a_new_guide_attempt() {
        let (_dir, db) = open_db();
        let (root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "the quoted section is stale prose");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };

        let count_before: i64 = db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM pr_review_guide_attempts", [], |row| row.get(0))
            .unwrap();

        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::SourceChanged)
                .response("Confirmed prose error; regenerating the guide.")
                .request_regeneration(true)
                .build(),
        )
        .unwrap();

        let count_after: i64 = db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM pr_review_guide_attempts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            count_after,
            count_before + 1,
            "request_regeneration must admit a new guide attempt for {root}"
        );

        let conn = db.connect().unwrap();
        let request_regeneration: i64 = conn
            .query_row(
                "SELECT request_regeneration FROM guide_comment_outcomes WHERE comment_id = ?1",
                [&c1.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(request_regeneration, 1);
    }

    #[test]
    fn banner_is_revisable_for_open_guide_and_closed_when_pr_done() {
        let (_dir, db) = open_db();
        let (root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let open = db.comments_banner_state("pr_review_guide", &series).unwrap();
        assert!(open.revisable);
        assert!(!open.pr_closed);
        db.update_work_item(
            &root,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let closed = db.comments_banner_state("pr_review_guide", &series).unwrap();
        assert!(!closed.revisable);
        assert!(closed.pr_closed);
    }

    #[test]
    fn stale_claimant_cannot_record_after_reopen_and_reclaim() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created {
            task_id: first_task_id, ..
        } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series.clone())
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };

        db.set_comment_status(&c1.id, COMMENT_STATUS_ACTIVE, Some("user:test"))
            .unwrap();
        let ReviseDocOutcome::Created {
            task_id: second_task_id,
            ..
        } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected second Created after reopen");
        };
        assert_ne!(first_task_id, second_task_id);
        db.update_work_item(
            &first_task_id,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        let err = db
            .record_guide_comment_outcome(
                &first_task_id,
                GuideCommentOutcome::builder()
                    .comment_id(c1.id.clone())
                    .disposition(GuideCommentDisposition::NoChange)
                    .response("stale claimant must not write")
                    .build(),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("not claimed by revision"),
            "stale claimant must fail the in-transaction claim check: {err}"
        );

        let reloaded = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded.status, COMMENT_STATUS_IN_REVISION);
        assert_eq!(reloaded.revise_task_id.as_deref(), Some(second_task_id.as_str()));

        {
            let conn = db.connect().unwrap();
            let outcome_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM guide_comment_outcomes WHERE comment_id = ?1",
                    [&c1.id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(outcome_count, 0, "stale claimant must not upsert an outcome row");
        }
        let answer_entries = db
            .list_comment_thread_entries(&c1.id)
            .unwrap()
            .into_iter()
            .filter(|e| e.entry_kind == THREAD_ENTRY_KIND_ANSWER)
            .count();
        assert_eq!(answer_entries, 0, "stale claimant must not write a thread answer");
    }

    #[test]
    fn outcome_recorded_after_in_review_delivery_resolves_immediately() {
        let (_dir, db) = open_db();
        let (_root, series, _) = seed_open_guide(&db);
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series)
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };

        db.update_work_item(
            &task_id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        {
            let now = now_string();
            let conn = db.connect().unwrap();
            super::resolve_guide_aware_comments(&conn, &task_id, &now).unwrap();
        }
        assert_eq!(
            db.get_comment(&c1.id).unwrap().unwrap().status,
            COMMENT_STATUS_IN_REVISION,
            "delivery without an outcome must leave the comment outstanding"
        );

        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::SourceChanged)
                .response("Switched retries to stop after 3 attempts.")
                .build(),
        )
        .unwrap();
        assert_eq!(
            db.get_comment(&c1.id).unwrap().unwrap().status,
            COMMENT_STATUS_RESOLVED,
            "recording an outcome after in_review delivery must resolve immediately"
        );
    }

    /// Full loop from design §"Comments target the implementation": a
    /// same-PR revision completes, the worker records a grounded outcome
    /// and requests regeneration, and the resulting new version is
    /// published against the NEW comparison the revision's push produced —
    /// while the original comment stays resolved with its immutable
    /// original quote/version, never rewritten onto the new prose.
    #[test]
    fn regenerate_after_revision_preserves_the_earlier_comment_and_version() {
        let (_dir, db) = open_db();
        let (root, series, _pr_url) = seed_open_guide(&db);
        let version1 = db
            .get_pr_review_guide_summary_for_root(&root)
            .unwrap()
            .unwrap()
            .readable_version_id
            .expect("seed_open_guide publishes an initial version");
        let c1 = make_guide_comment(&db, &series, "fix retry");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let ReviseDocOutcome::Created { task_id, .. } = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_review_guide")
                    .artifact_id(series.clone())
                    .build(),
                &open_checker(),
            )
            .unwrap()
        else {
            panic!("expected Created");
        };

        // The revision worker pushed to the same PR; the resulting
        // comparison is observed (mirroring `finalize_pr_transition`'s
        // completion-triggered reconciliation) and becomes the series'
        // desired comparison before the revision task's own completion is
        // recorded.
        db.persist_pr_review_guide_source_capture(
            &root,
            2,
            PrSourceCaptureTrigger::Completion,
            &review_guide_source_packet("base2", "head2"),
        )
        .unwrap();

        db.update_work_item(
            &task_id,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        // The real `boss comment guide-outcome --regenerate` path: a
        // grounded outcome plus a regeneration request.
        db.record_guide_comment_outcome(
            &task_id,
            GuideCommentOutcome::builder()
                .comment_id(c1.id.clone())
                .disposition(GuideCommentDisposition::SourceChanged)
                .response("Retry now stops immediately on permission errors.")
                .request_regeneration(true)
                .build(),
        )
        .unwrap();

        // The comment resolves immediately (its revision task is already
        // terminal) but its authored context is untouched.
        let resolved = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(resolved.status, COMMENT_STATUS_RESOLVED);
        let original_context = resolved.guide_context.clone().expect("guide context");
        assert_eq!(original_context.version_id, version1);

        // Regeneration targeted the NEW comparison. The old content stays
        // the readable version while the new attempt is generating —
        // "Refreshing with earlier content" in the design's state table.
        let mid_summary = db.get_pr_review_guide_summary_for_root(&root).unwrap().unwrap();
        assert_eq!(mid_summary.lifecycle, "generating");
        assert_eq!(mid_summary.readable_version_id.as_deref(), Some(version1.as_str()));
        assert_ne!(
            mid_summary.selected_comparison_id.as_deref(),
            Some(original_context.comparison_id.as_str()),
            "regeneration must target the newly observed comparison, not the one the resolved comment was authored against"
        );

        let live = db.live_pr_review_guide_attempts_for_series(&series).unwrap();
        assert_eq!(live.len(), 1, "regeneration must create exactly one new attempt");
        let attempt2 = &live[0];
        assert!(attempt2.execution_id.is_some(), "regeneration must bind an execution");

        let published = db
            .publish_pr_review_guide_version(
                &attempt2.id,
                "# Guide v2\n\n## Problem\n## Fix\n## Changes\n## Tests\n",
                "raw",
            )
            .unwrap();
        let PublishReviewGuideOutcome::Published(version2) = published else {
            panic!("regenerated attempt must publish")
        };
        assert_ne!(version2.id, version1);

        let refreshed = db.get_pr_review_guide_summary_for_root(&root).unwrap().unwrap();
        assert_eq!(refreshed.lifecycle, "ready");
        assert_eq!(refreshed.readable_version_id.as_deref(), Some(version2.id.as_str()));

        // Old feedback survives the refresh: still resolved, still pointed
        // at its original (now superseded) version and quote.
        let still_there = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(still_there.status, COMMENT_STATUS_RESOLVED);
        assert_eq!(still_there.guide_context, Some(original_context));
    }
}
