//! `CommentsReviseDoc` — batch-address every unaddressed `revision`-classified
//! comment on a design/investigation-owned `pr_doc`
//! artifact (the unified buckets 1 & 3 path). Design:
//! `tools/boss/docs/designs/comment-triggered-document-revisions.md`
//! §"Buckets 1 & 3 — unified (revision)".

use super::*;
use crate::task_status_audit::WriteAttribution;

/// Outcome of the guarded batch UPDATE that claims comments for a freshly
/// created revision/chore. See [`claim_revisable_comments_in_tx`].
#[derive(Debug)]
pub(super) enum ClaimOutcome {
    /// The comments actually claimed by this call's task (may be a subset
    /// of the candidates under a partial race).
    Claimed(Vec<String>),
    /// Every candidate was already claimed by a concurrent
    /// `CommentsReviseDoc` call between the read and this update; carries
    /// that call's task id.
    AlreadyInFlight(String),
    /// Nothing left to claim and no other claim was found either (the
    /// candidates were resolved/dismissed out-of-band in the interim).
    NoneLeft,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Resolve the doc's owner, apply the revision-vs-chore decision table,
    /// create the work item, and stamp/transition the addressed comments —
    /// the full `handle_comments_revise_doc` recipe from the design.
    ///
    /// `pr_checker` is threaded straight through to [`WorkDb::create_revision`]
    /// (production: [`GhPrStateChecker`]; tests: a fake).
    pub fn revise_doc(&self, input: ReviseDocInput, pr_checker: &dyn PrStateChecker) -> Result<ReviseDocOutcome> {
        self.revise_doc_with_attribution(
            input,
            pr_checker,
            WriteAttribution {
                actor: boss_protocol::LAST_STATUS_ACTOR_ENGINE,
                provenance: None,
            },
        )
    }

    /// Like [`Self::revise_doc`], but records `attribution.actor` on the created
    /// revision's ledger insert row instead of `engine` (this path has no ledger provenance).
    pub fn revise_doc_with_attribution(
        &self,
        input: ReviseDocInput,
        pr_checker: &dyn PrStateChecker,
        attribution: WriteAttribution<'_>,
    ) -> Result<ReviseDocOutcome> {
        let actor = attribution.actor;
        if input.artifact_kind == "pr_review_guide" {
            return self.revise_guide_pr(input, pr_checker, actor);
        }
        self.revise_doc_with_approval(input, pr_checker, actor, None)
    }

    /// Document revision and optional proposal approval share one transaction.
    pub(crate) fn revise_doc_with_approval(
        &self,
        input: ReviseDocInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        approval: Option<(&str, Option<String>)>,
    ) -> Result<ReviseDocOutcome> {
        if let Some((entry_id, _)) = &approval
            && let Some(task_id) = self.approved_proposal_revision(entry_id)?
        {
            return Ok(ReviseDocOutcome::AlreadyInFlight { task_id });
        }
        let Some(owner) = self.resolve_doc_owner(&input.artifact_kind, &input.artifact_id)? else {
            let reason = if input.artifact_kind == "work_item" {
                "Revisions are not available for task description comments. You can dismiss this comment.".to_owned()
            } else {
                format!(
                    "{}:{} is not a design/investigation-owned document",
                    input.artifact_kind, input.artifact_id
                )
            };
            return Ok(ReviseDocOutcome::NotApplicable { reason });
        };

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((entry_id, instruction)) = &approval {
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

        let directive = compose_doc_comment_directive(&tx, &input.artifact_id, &candidates);
        let name = format!(
            "Address {} reviewer comment{}",
            candidates.len(),
            if candidates.len() == 1 { "" } else { "s" }
        );
        let created_via = format!(
            "{CREATED_VIA_DOC_COMMENT_PREFIX}{}:{}",
            input.artifact_kind, input.artifact_id
        );

        let trigger = boss_protocol::CreationTrigger::CommentFeedback {
            comment_series_id: None,
            artifact_kind: Some(input.artifact_kind.clone()),
            artifact_id: Some(input.artifact_id.clone()),
        };
        let mut pending = PendingEvents::new();
        let (task_id, task_kind, pr_url) = match owner.pr_lifecycle {
            DocOwnerPrLifecycle::Open => {
                match revision_helpers::assert_parent_revisable_and_insert_with_attribution(
                    &mut pending,
                    &tx,
                    CreateRevisionInput::builder()
                        .parent_task_id(owner.chain_root_id.clone())
                        .description(directive.clone())
                        .name(name.clone())
                        .created_via(created_via.clone())
                        // Two racing CommentsReviseDoc calls on the same
                        // artifact produce identical task names; the
                        // guarded UPDATE in `claim_revisable_comments_in_tx` is
                        // the single source of race arbitration
                        // (AlreadyInFlight), so the recent-duplicate guard
                        // must not preempt it here.
                        .force_duplicate(true)
                        // Deliberately left on the inherit side (unlike the
                        // PR-review/CI/conflict producers, which pin
                        // `standard`): this fires from a human clicking
                        // "address these doc comments" against a
                        // design/investigation-owned doc, and the
                        // deliverable is design thinking on that doc, not a
                        // described diff. The chain root's reasoning mode
                        // is real evidence about the shape of this work, so
                        // it should inherit rather than pin `standard`.
                        .build(),
                    pr_checker,
                    WriteAttribution {
                        actor,
                        provenance: None,
                    },
                    trigger.clone(),
                ) {
                    Ok(task) => (task.id, "revision".to_owned(), owner.pr_url.clone()),
                    Err(err) if err.downcast_ref::<RevisionGateError>().is_some() => {
                        // Raced merge/close between render and click:
                        // `assert_parent_revisable` is the backstop — fall
                        // through to the chore branch (design §"Edge cases").
                        tracing::info!(
                            artifact_id = %input.artifact_id,
                            owner_task_id = %owner.task_id,
                            error = %format!("{err:#}"),
                            "revise_doc: create_revision gate refused; falling through to a chore",
                        );
                        let task = create_doc_comment_chore_on(&tx, &owner, &directive, &name, &created_via, trigger)?;
                        (task.id, "chore".to_owned(), None)
                    }
                    Err(err) => return Err(err),
                }
            }
            DocOwnerPrLifecycle::Merged | DocOwnerPrLifecycle::NoPr => {
                let task = create_doc_comment_chore_on(&tx, &owner, &directive, &name, &created_via, trigger)?;
                (task.id, "chore".to_owned(), None)
            }
        };

        match claim_revisable_comments_in_tx(&tx, &candidates, &task_id)? {
            ClaimOutcome::Claimed(addressed_comment_ids) => {
                // Read the exclusions AFTER the claim so the comments this
                // batch just moved to `in_revision` aren't reported as its
                // own leftovers.
                let excluded_comment_ids = {
                    comments::query_excluded_revisable_comment_ids(&tx, &input.artifact_kind, &input.artifact_id)?
                        .into_iter()
                        .filter(|id| !addressed_comment_ids.contains(id))
                        .collect::<Vec<_>>()
                };
                if !excluded_comment_ids.is_empty() {
                    tracing::info!(
                        artifact_id = %input.artifact_id,
                        task_id = %task_id,
                        excluded = excluded_comment_ids.len(),
                        "revise_doc: batch excluded comments badged revision whose status disqualified them",
                    );
                }
                if let Some((entry_id, _)) = &approval {
                    let entry = comment_thread_entries::load_entry(&tx, entry_id)?;
                    let mut proposal = entry.proposed_edit.context("approved answer has no proposal")?;
                    proposal.revision_id = Some(task_id.clone());
                    comment_thread_entries::save_proposal(&tx, entry_id, &proposal)?;
                }
                commit_and_publish(tx, pending, self.event_bus())?;
                Ok(ReviseDocOutcome::Created {
                    task_id,
                    task_kind,
                    addressed_comment_ids,
                    excluded_comment_ids,
                    pr_url,
                })
            }
            ClaimOutcome::AlreadyInFlight(winner_task_id) => Ok(ReviseDocOutcome::AlreadyInFlight {
                task_id: winner_task_id,
            }),
            ClaimOutcome::NoneLeft => Ok(ReviseDocOutcome::NoUnresolvedComments),
        }
    }
}

/// Preserve the document revision rule: merged, closed, or missing PRs use a chore.
fn create_doc_comment_chore_on(
    conn: &Connection,
    owner: &DocOwner,
    directive: &str,
    name: &str,
    created_via: &str,
    trigger: boss_protocol::CreationTrigger,
) -> Result<Task> {
    let owner_task =
        query_task(conn, &owner.task_id)?.with_context(|| format!("doc owner task not found: {}", owner.task_id))?;
    insert_chore_in_tx_with_creation_provenance(
        conn,
        CreateChoreInput::builder()
            .product_id(owner_task.product_id)
            .name(name)
            .description(directive)
            .created_via(created_via)
            .force_duplicate(true)
            .build(),
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        None,
        None,
        trigger,
    )
}

/// Guarded batch UPDATE used by both document and guide `[Revise]` paths.
pub(super) fn claim_revisable_comments_in_tx(
    conn: &Connection,
    candidates: &[WorkComment],
    task_id: &str,
) -> Result<ClaimOutcome> {
    if candidates.is_empty() {
        return Ok(ClaimOutcome::NoneLeft);
    }
    let now = now_string();
    let candidate_ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();
    let placeholders = std::iter::repeat_n("?", candidate_ids.len())
        .collect::<Vec<_>>()
        .join(",");

    let revisable = comments::revisable_comment_predicate();
    let update_sql = format!(
        "UPDATE work_comments
         SET status = '{COMMENT_STATUS_IN_REVISION}', revise_task_id = ?, status_actor = 'engine',
             updated_at = ?, reopened_at = NULL,
             revise_failed_at = NULL, revise_error = NULL, revise_needs_attention = 0
         WHERE id IN ({placeholders}) AND {revisable}"
    );
    let mut update_params: Vec<&dyn rusqlite::ToSql> = vec![&task_id, &now];
    for id in &candidate_ids {
        update_params.push(id);
    }
    let affected = conn.execute(&update_sql, update_params.as_slice())?;

    if affected == 0 {
        // Only a genuinely in-flight claim counts as a winner here.
        // `revise_task_id` is intentionally left un-cleared when a
        // comment transitions out of `in_revision` (see its doc
        // comment), so without the status filter a comment carrying a
        // stale id from a prior, already-completed batch would be
        // misreported as `AlreadyInFlight`.
        let winner_sql = format!(
            "SELECT revise_task_id FROM work_comments
                 WHERE id IN ({placeholders}) AND revise_task_id IS NOT NULL
                   AND status = '{COMMENT_STATUS_IN_REVISION}' LIMIT 1"
        );
        let winner_params: Vec<&dyn rusqlite::ToSql> =
            candidate_ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        let winner: Option<String> = conn
            .query_row(&winner_sql, winner_params.as_slice(), |row| row.get(0))
            .optional()?;
        return Ok(match winner {
            Some(winner_task_id) => ClaimOutcome::AlreadyInFlight(winner_task_id),
            None => ClaimOutcome::NoneLeft,
        });
    }

    let select_sql = format!("SELECT id FROM work_comments WHERE id IN ({placeholders}) AND revise_task_id = ?");
    let mut select_params: Vec<&dyn rusqlite::ToSql> =
        candidate_ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
    select_params.push(&task_id);
    let mut stmt = conn.prepare(&select_sql)?;
    let addressed: Vec<String> = collect_rows(stmt.query_map(select_params.as_slice(), |row| row.get(0))?)?;
    comments::reconcile_comment_revision_attention_for_artifact_on(
        conn,
        &candidates[0].artifact_kind,
        &candidates[0].artifact_id,
    )?;
    Ok(ClaimOutcome::Claimed(addressed))
}

/// Assemble the worker directive from every addressed comment: the doc's
/// artifact id, then each comment's block from [`push_comment_directive_block`]
/// (design §"Risks" — "directive assembly includes doc path, quoted anchors,
/// and comment bodies").
fn compose_doc_comment_directive(conn: &Connection, artifact_id: &str, comments: &[WorkComment]) -> String {
    let mut out = format!(
        "Reviewer comment{} on `{artifact_id}` request{} the following change{}:\n\n",
        if comments.len() == 1 { "" } else { "s" },
        if comments.len() == 1 { "s" } else { "" },
        if comments.len() == 1 { "" } else { "s" },
    );
    for comment in comments {
        push_comment_directive_block(conn, &mut out, comment);
    }
    out.push_str("Please update the document accordingly.");
    out
}

/// Render one comment's quoted section, body, and bridge context into a
/// directive being assembled, shared by [`compose_doc_comment_directive`]
/// and `guide_feedback::compose_guide_comment_directive` so the two targets
/// cannot drift apart on what context a directive carries. Also appends, per
/// comment, any bucket-2 bridge context (P3c §"Bridging a bucket-2 answer
/// into a revision") — a comment that arrived here via a follow-up bridge
/// (`awaiting_followup → active`, design §"Reclassifying follow-ups")
/// carries a prior answer-agent reply and the operator's follow-up that
/// asked for the change; comments that never went through bucket 2 simply
/// have no thread entries and this is a no-op for them. Reuse the existing
/// connection so guide revisions can compose inside their claim transaction
/// without attempting to acquire the single pooled connection again.
pub fn push_comment_directive_block(conn: &Connection, out: &mut String, comment: &WorkComment) {
    let anchor_lost = comment.status == COMMENT_STATUS_ORPHANED
        || comment.last_resolved_with.as_deref() == Some(RESOLVED_WITH_ORPHAN);
    if anchor_lost {
        out.push_str("Originally selected text (exact place could not be found in the current document):\n> ");
    } else {
        out.push_str("Quoted section:\n> ");
    }
    out.push_str(&comment.anchor.exact);
    if anchor_lost {
        out.push_str(
            "\n\nNote: This comment's anchor was lost — the exact place of the originally selected text \
             could not be found in the current document. Use the original quote and comment below to locate \
             the relevant section and apply the requested change.",
        );
    }
    out.push_str("\n\nComment:\n> ");
    out.push_str(&comment.body);
    out.push('\n');

    let entries = super::comment_thread_entries::list_comment_thread_entries_on(conn, &comment.id).unwrap_or_default();
    // Approval assigns the revision id only after this directive is composed
    // in the same transaction, so an approved proposal with no revision yet
    // is the one being approved now; earlier approvals are conversation history.
    let approved_answers: Vec<_> = entries
        .iter()
        .filter(|entry| {
            entry.proposed_edit.as_ref().is_some_and(|edit| {
                edit.state == boss_protocol::ProposedEditState::Approved && edit.revision_id.is_none()
            })
        })
        .collect();
    // Only a genuinely `replied` run is bridge context. A run the operator
    // stood down by reclassifying the comment (`superseded`) is a question
    // they retracted — feeding its answer into the directive would put a
    // stale answer to a withdrawn question in front of the worker. Guarding
    // on the status rather than on `reply_body` being present keeps that
    // true even if a future terminal state starts carrying a partial body.
    // Skip the prior-reply block when an approved original answer below is
    // the same text, so the worker sees the answer once.
    if let Ok(Some(run)) = super::answer_agent_runs::latest_answer_agent_run_for_comment_on(conn, &comment.id)
        && run.status == ANSWER_AGENT_RUN_STATUS_REPLIED
        && let Some(reply) = run.reply_body.as_deref()
        && !approved_answers.iter().any(|entry| entry.body == reply)
    {
        out.push_str("\nPrior answer-agent reply on this thread (bucket-2 bridge context):\n> ");
        out.push_str(reply);
        out.push('\n');
    }
    for entry in &approved_answers {
        let Some(edit) = entry.proposed_edit.as_ref() else {
            continue;
        };
        out.push_str(&format!(
            "\nApproved proposed edit: {}\nOriginating comment: {} (answer {})\n{}\n",
            edit.proposal.title, comment.id, entry.id, edit.proposal.instruction
        ));
        out.push_str("\nOriginal answer:\n");
        out.push_str(&entry.body);
        out.push('\n');
        for replacement in &edit.proposal.replacements {
            out.push_str(&format!(
                "\n{}\nOld text:\n{}\nNew text:\n{}\n",
                replacement.path, replacement.old_text, replacement.new_text
            ));
        }
    }
    for entry in entries
        .iter()
        .filter(|e| e.entry_kind == THREAD_ENTRY_KIND_OPERATOR_FOLLOWUP)
    {
        out.push_str("\nOperator follow-up on this thread:\n> ");
        out.push_str(&entry.body);
        out.push('\n');
    }
    out.push('\n');
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{FakePrStateChecker, PrOpenState, WorkDb};
    use boss_protocol::{
        CommentAnchor, CreateCommentInput, CreateProductInput, CreateProjectInput, SetProjectDesignDocInput,
        THREAD_ENTRY_KIND_ANSWER, THREAD_ENTRY_KIND_OPERATOR_FOLLOWUP, TaskKind, WorkComment, WorkItemPatch,
    };
    use std::path::PathBuf;

    const REPO: &str = "git@github.com:o/r.git";
    const DOC_PATH: &str = "tools/boss/docs/designs/x.md";

    pub(crate) fn mem_db() -> WorkDb {
        crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap()
    }

    pub(crate) fn open_checker() -> FakePrStateChecker {
        FakePrStateChecker::always(PrOpenState::Open)
    }

    fn claim_revisable_comments(db: &WorkDb, candidates: &[WorkComment], task_id: &str) -> ClaimOutcome {
        let mut conn = db.connect().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let outcome = claim_revisable_comments_in_tx(&tx, candidates, task_id).unwrap();
        tx.commit().unwrap();
        outcome
    }

    /// Stand up a product + project, point the project's design-doc
    /// pointer at `DOC_PATH` on `main`, and return the auto-created
    /// design task plus the `pr_doc:*` artifact id that resolves to it
    /// (mirrors `resolve_doc_owner_matches_project_design_doc_pointer` in
    /// `work/tests/t11.rs`).
    pub(crate) fn seed_design_owned_artifact(db: &WorkDb) -> (Task, String) {
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("proto")
                    .repo_remote_url(REPO.to_owned())
                    .build(),
            )
            .unwrap();
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(product.id.clone())
                    .name("proj")
                    .build(),
            )
            .unwrap();
        db.set_project_design_doc(SetProjectDesignDocInput {
            project_id: project.id.clone(),
            design_doc_repo_remote_url: Some(REPO.to_owned()),
            design_doc_branch: Some("main".to_owned()),
            design_doc_path: Some(DOC_PATH.to_owned()),
            unset: false,
        })
        .unwrap();
        let design = db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|t| t.kind == TaskKind::Design)
            .expect("project should have an auto-created design task");
        let artifact_id = format!("pr_doc:{REPO}:main:{DOC_PATH}");
        (design, artifact_id)
    }

    pub(crate) fn make_comment(db: &WorkDb, artifact_id: &str, exact: &str) -> WorkComment {
        db.create_comment(CreateCommentInput {
            artifact_kind: "pr_doc".to_owned(),
            artifact_id: artifact_id.to_owned(),
            doc_version: "v0".to_owned(),
            anchor: CommentAnchor {
                exact: exact.to_owned(),
                prefix: String::new(),
                suffix: String::new(),
            },
            body: format!("please change {exact}"),
            author: "user:test@example.com".to_owned(),
            plain_text_projection_version: 1,
        })
        .unwrap()
    }

    #[test]
    fn not_applicable_for_work_item_artifact_kind() {
        let db = mem_db();
        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("work_item")
                    .artifact_id("task_x")
                    .build(),
                &open_checker(),
            )
            .unwrap();
        assert!(matches!(outcome, ReviseDocOutcome::NotApplicable { .. }));
    }

    #[test]
    fn no_unresolved_comments_when_none_classified() {
        let db = mem_db();
        let (_design, artifact_id) = seed_design_owned_artifact(&db);
        // No comments at all on this artifact.
        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        assert!(matches!(outcome, ReviseDocOutcome::NoUnresolvedComments));
    }

    #[test]
    fn creates_revision_for_open_pr_and_claims_comments() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        let pr_url = "https://github.com/o/r/pull/1".to_owned();
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url.clone()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let c2 = make_comment(&db, &artifact_id, "beta");
        db.set_comment_intent(&c2.id, "revision", 0.9).unwrap();
        // A question-intent comment must never be swept into the batch.
        let c3 = make_comment(&db, &artifact_id, "gamma");
        db.set_comment_intent(&c3.id, "question", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created {
            task_id,
            task_kind,
            addressed_comment_ids,
            excluded_comment_ids,
            pr_url: outcome_pr_url,
        } = outcome
        else {
            panic!("expected Created, got {outcome:?}");
        };
        assert!(
            excluded_comment_ids.is_empty(),
            "every revisable comment on this artifact was addressed",
        );
        assert_eq!(task_kind, "revision");
        assert_eq!(outcome_pr_url.as_deref(), Some(pr_url.as_str()));
        assert_eq!(addressed_comment_ids.len(), 2);
        assert!(addressed_comment_ids.contains(&c1.id));
        assert!(addressed_comment_ids.contains(&c2.id));
        assert!(!addressed_comment_ids.contains(&c3.id));

        let reloaded1 = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded1.status, "in_revision");
        assert_eq!(reloaded1.revise_task_id.as_deref(), Some(task_id.as_str()));
        let reloaded3 = db.get_comment(&c3.id).unwrap().unwrap();
        assert_eq!(
            reloaded3.status, "active",
            "question-intent comment must stay untouched"
        );
    }

    #[test]
    fn banner_state_reflects_revise_doc_lifecycle() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        let pr_url = "https://github.com/o/r/pull/1".to_owned();
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        // No comments yet: doc has an owner, but nothing unresolved.
        let state = db.comments_banner_state("pr_doc", &artifact_id).unwrap();
        assert!(!state.revisable);
        assert_eq!(state.unresolved_count, 0);
        assert_eq!(state.in_revision_count, 0);
        assert_eq!(state.doc_kind, Some(TaskKind::Design));

        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let c2 = make_comment(&db, &artifact_id, "beta");
        db.set_comment_intent(&c2.id, "question", 0.9).unwrap();

        // One revision comment: revisable, and the question-intent one
        // must not count toward `unresolved_count`.
        let state = db.comments_banner_state("pr_doc", &artifact_id).unwrap();
        assert!(state.revisable);
        assert_eq!(state.unresolved_count, 1);
        assert_eq!(state.in_revision_count, 0);

        db.revise_doc(
            ReviseDocInput::builder()
                .artifact_kind("pr_doc")
                .artifact_id(artifact_id.clone())
                .build(),
            &open_checker(),
        )
        .unwrap();

        // Claimed by the revision: no longer unresolved, now in_revision.
        let state = db.comments_banner_state("pr_doc", &artifact_id).unwrap();
        assert!(!state.revisable);
        assert_eq!(state.unresolved_count, 0);
        assert_eq!(state.in_revision_count, 1);
        assert_eq!(state.doc_kind, Some(TaskKind::Design));
    }

    #[test]
    fn creates_chore_when_pr_merged() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("done".to_owned()),
                pr_url: Some("https://github.com/o/r/pull/1".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_kind, pr_url, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(task_kind, "chore");
        assert!(pr_url.is_none());
    }

    #[test]
    fn creates_chore_when_no_pr() {
        let db = mem_db();
        let (_design, artifact_id) = seed_design_owned_artifact(&db);
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_kind, pr_url, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(task_kind, "chore");
        assert!(pr_url.is_none());
    }

    #[test]
    fn no_op_on_double_revise() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/o/r/pull/1".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let first = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id.clone())
                    .build(),
                &open_checker(),
            )
            .unwrap();
        assert!(matches!(first, ReviseDocOutcome::Created { .. }));

        // Nothing new landed since; a second click finds no active
        // revision comments left and is a no-op.
        let second = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        assert!(matches!(second, ReviseDocOutcome::NoUnresolvedComments));
    }

    #[test]
    fn manual_subset_via_comment_ids() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/o/r/pull/1".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();
        let c2 = make_comment(&db, &artifact_id, "beta");
        db.set_comment_intent(&c2.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .comment_ids(vec![c1.id.clone()])
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created {
            addressed_comment_ids, ..
        } = outcome
        else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(addressed_comment_ids, vec![c1.id.clone()]);

        // c2 was never a candidate for this batch, so it's still active.
        let reloaded2 = db.get_comment(&c2.id).unwrap().unwrap();
        assert_eq!(reloaded2.status, "active");
    }

    #[test]
    fn falls_through_to_chore_when_gate_refuses_at_click_time() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        let pr_url = "https://github.com/o/r/pull/1".to_owned();
        // DB lifecycle still reads Open (in_review + pr_url set)...
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url.clone()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        // ...but the live checker reports the PR merged, so the gate
        // refuses at click time and this must fall through to a chore
        // rather than propagating the RevisionGateError.
        let checker = FakePrStateChecker::always(PrOpenState::Merged);
        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &checker,
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_kind, pr_url, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(task_kind, "chore");
        assert!(pr_url.is_none());
    }

    #[test]
    fn already_in_flight_when_comment_claimed_by_concurrent_call() {
        let db = mem_db();
        let (_design, artifact_id) = seed_design_owned_artifact(&db);
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        // Exercise `claim_revisable_comments_in_tx` directly with a candidate
        // list captured while the comment was still `active` (as
        // `revise_doc` would read it), then simulate the loser of a
        // concurrent `CommentsReviseDoc` race: the comment is claimed
        // (still `in_revision`) for some other task's batch before this
        // call's guarded UPDATE runs.
        let candidate = db.get_comment(&c1.id).unwrap().unwrap();
        let winner_task_id = "task_winner".to_owned();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_comments SET status = 'in_revision', revise_task_id = ? WHERE id = ?",
                rusqlite::params![winner_task_id, c1.id],
            )
            .unwrap();
        }

        let outcome = claim_revisable_comments(&db, &[candidate], "task_loser");
        assert!(matches!(
            outcome,
            ClaimOutcome::AlreadyInFlight(task_id) if task_id == winner_task_id
        ));
    }

    #[test]
    fn stale_revise_task_id_does_not_report_already_in_flight() {
        let db = mem_db();
        let (_design, artifact_id) = seed_design_owned_artifact(&db);
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        // Exercise `claim_revisable_comments_in_tx` directly with a candidate
        // list captured (as `revise_doc` would) while the comment was
        // still `active`, but the row has since gone non-active out of
        // band, carrying a `revise_task_id` from a prior, already
        // completed batch. The guarded UPDATE therefore affects 0 rows,
        // and the stale id must not be mistaken for a genuinely
        // in-flight claim.
        let candidate = db.get_comment(&c1.id).unwrap().unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_comments SET status = 'resolved', revise_task_id = 'task_old' WHERE id = ?",
                rusqlite::params![c1.id],
            )
            .unwrap();
        }

        let outcome = claim_revisable_comments(&db, &[candidate], "task_new");
        assert!(matches!(outcome, ClaimOutcome::NoneLeft));
    }

    // --- Completion reconciliation (design §"Reconciliation", task 2c) ---

    #[test]
    fn resolves_comment_when_chore_pr_merges() {
        let db = mem_db();
        let (_design, artifact_id) = seed_design_owned_artifact(&db);
        // No PR on the owner yet -> decision table picks the chore vehicle.
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, task_kind, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(task_kind, "chore");

        db.update_work_item(
            &task_id,
            WorkItemPatch {
                pr_url: Some("https://github.com/o/r/pull/9".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        db.mark_chore_pr_merged(&task_id, "https://github.com/o/r/pull/9")
            .unwrap();

        let reloaded = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded.status, "resolved");
        assert_eq!(
            reloaded.revise_task_id.as_deref(),
            Some(task_id.as_str()),
            "revise_task_id is provenance and must survive resolution"
        );
    }

    #[test]
    fn resolves_comment_when_revision_pr_merges() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        let pr_url = "https://github.com/o/r/pull/1".to_owned();
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url.clone()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, task_kind, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(task_kind, "revision");

        // Simulate the revision having pushed its commit and moved to
        // in_review, mirroring `mark_chore_pr_merged_keeps_in_review_revision_done_not_blocked`.
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
                rusqlite::params![task_id],
            )
            .unwrap();
        }

        // The chain root's PR merges; `flip_in_review_revisions_to_done`
        // must fan out reconciliation to the revision's comments (their
        // `revise_task_id` is the revision, not the chain root).
        db.mark_chore_pr_merged(&design.id, &pr_url).unwrap();

        let reloaded = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded.status, "resolved");
        assert_eq!(reloaded.revise_task_id.as_deref(), Some(task_id.as_str()));
    }

    pub(crate) fn submit_revision_plan(db: &WorkDb, design: &str, execution: &str, revision: &str, pr_url: &str) {
        let payload = serde_json::json!({
            "design_task_id": design,
            "submitted_execution_id": execution,
            "pr_url": pr_url,
            "plan": {
                "entries": [{"title": "Implement document changes", "kind": "project_task",
                    "deliverables": ["Ship the designed behavior"], "likely_changed_files": ["src/lib.rs"],
                    "estimated_changed_files": 1, "estimated_changed_lines": 100, "effort": "small",
                    "reasoning": "One bounded implementation", "description": "Implement the revised design"}],
                "edges": [], "merge_order_hints": [], "confidence": "high", "notes": "One bounded change"
            }
        });
        let proposal = db
            .submit_worker_proposal(crate::SubmitWorkerProposalInput {
                execution_id: execution,
                work_item_id: revision,
                kind: boss_protocol::ProposalKind::ProjectPlan,
                payload_json: &payload.to_string(),
                idempotency_key: "revision-plan",
            })
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(proposal.state, boss_protocol::ProposalState::Applied, "{proposal:?}");
    }

    #[test]
    fn resolves_comment_when_revision_lands_before_chain_root_merges() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        let pr_url = "https://github.com/o/r/pull/1".to_owned();
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url.clone()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, task_kind, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(task_kind, "revision");

        // Drive the revision worker's own on-Stop PR-completion signal —
        // its commit lands on the chain root's PR branch — independent of
        // the chain root's PR ever merging.
        let exec = db
            .request_execution(RequestExecutionInput::builder().work_item_id(task_id.clone()).build())
            .unwrap();
        db.start_execution_run(&exec.id, "agent", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        submit_revision_plan(&db, &design.id, &exec.id, &task_id, &pr_url);
        db.record_worker_pr_completion(&exec.id, &pr_url, None, None, WorkerPrCompletionTarget::InReview, None)
            .unwrap()
            .unwrap();

        // The comment must already read resolved — the reviewer's re-read
        // of the updated doc happens now, well before the chain root PR
        // merges.
        let reloaded = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded.status, "resolved");
        assert_eq!(reloaded.revise_task_id.as_deref(), Some(task_id.as_str()));

        let WorkItem::Task(revision_task) = db.get_work_item(&task_id).unwrap() else {
            panic!("expected a task work item");
        };
        assert_eq!(revision_task.status, TaskStatus::InReview);

        // The merge-time backstop must be a harmless no-op for a comment
        // already resolved here — re-firing must not error or change it.
        db.mark_chore_pr_merged(&design.id, &pr_url).unwrap();
        let reloaded_again = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded_again.status, "resolved");
    }

    #[test]
    fn reopens_comment_resolved_by_revision_landing_when_chain_root_pr_closes_unmerged() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        let pr_url = "https://github.com/o/r/pull/1".to_owned();
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url.clone()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };

        let exec = db
            .request_execution(RequestExecutionInput::builder().work_item_id(task_id.clone()).build())
            .unwrap();
        db.start_execution_run(&exec.id, "agent", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        submit_revision_plan(&db, &design.id, &exec.id, &task_id, &pr_url);
        db.record_worker_pr_completion(&exec.id, &pr_url, None, None, WorkerPrCompletionTarget::InReview, None)
            .unwrap()
            .unwrap();

        let resolved = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(
            resolved.status, "resolved",
            "the revision's commit landing must resolve it up front"
        );

        // The chain root's PR later closes unmerged: the commit that
        // resolved the comment never made it to `main`, so the reopen
        // sweep must find it via `revise_task_id` (the resolve arm never
        // clears it) even though its status is `resolved`, not `in_revision`.
        let reopened = db.reopen_comments_for_closed_unmerged_pr(&design.id).unwrap();
        assert_eq!(reopened, 1);

        let reloaded = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded.status, "active");
        assert!(
            reloaded.revise_task_id.is_none(),
            "reopened comment must clear revise_task_id so a fresh [Revise] can re-claim it"
        );
        assert!(
            reloaded.reopened_at.is_some(),
            "reopened comment must stamp reopened_at so the sidebar can render the Reopened chip"
        );
    }

    #[test]
    fn reopens_comment_when_chore_pr_closed_unmerged() {
        let db = mem_db();
        let (_design, artifact_id) = seed_design_owned_artifact(&db);
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };

        let reopened = db.reopen_comments_for_closed_unmerged_pr(&task_id).unwrap();
        assert_eq!(reopened, 1);

        let reloaded = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded.status, "active");
        assert!(
            reloaded.revise_task_id.is_none(),
            "reopened comment must clear revise_task_id so a fresh [Revise] can re-claim it"
        );
        assert!(
            reloaded.reopened_at.is_some(),
            "reopened comment must stamp reopened_at so the sidebar can render the Reopened chip"
        );
    }

    #[test]
    fn reopens_comment_when_revision_chain_pr_closed_unmerged() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/o/r/pull/1".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, task_kind, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(task_kind, "revision");
        let before = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(
            before.revise_task_id.as_deref(),
            Some(task_id.as_str()),
            "comment must be claimed by the revision, not the chain root"
        );

        // The chain root's PR closed unmerged: the revision never had its
        // own PR (its commit rides the chain root's), so the reopen hook
        // must walk the chain to find the revision-owned comment.
        let reopened = db.reopen_comments_for_closed_unmerged_pr(&design.id).unwrap();
        assert_eq!(reopened, 1);

        let reloaded = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded.status, "active");
        assert!(reloaded.revise_task_id.is_none());
        assert!(
            reloaded.reopened_at.is_some(),
            "reopened comment must stamp reopened_at so the sidebar can render the Reopened chip"
        );
    }

    #[test]
    fn reclaiming_a_reopened_comment_clears_reopened_at() {
        let db = mem_db();
        let (_design, artifact_id) = seed_design_owned_artifact(&db);
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id.clone())
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };

        let reopened = db.reopen_comments_for_closed_unmerged_pr(&task_id).unwrap();
        assert_eq!(reopened, 1);
        assert!(db.get_comment(&c1.id).unwrap().unwrap().reopened_at.is_some());

        // A fresh [Revise] claim must clear `reopened_at`: that is the
        // regression that would silently restore the old "never claimed"
        // vs "claimed, then abandoned" conflation.
        let reclaim_outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        assert!(
            matches!(reclaim_outcome, ReviseDocOutcome::Created { .. }),
            "expected a fresh claim to succeed, got {reclaim_outcome:?}"
        );
        let reclaimed = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reclaimed.status, "in_revision");
        assert!(
            reclaimed.reopened_at.is_none(),
            "reclaiming a reopened comment must clear reopened_at"
        );
    }

    #[test]
    fn reopen_is_noop_once_already_resolved() {
        let db = mem_db();
        let (_design, artifact_id) = seed_design_owned_artifact(&db);
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        db.update_work_item(
            &task_id,
            WorkItemPatch {
                pr_url: Some("https://github.com/o/r/pull/9".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        db.mark_chore_pr_merged(&task_id, "https://github.com/o/r/pull/9")
            .unwrap();

        // A late/duplicate close-unmerged sweep on an already-resolved
        // task must not reopen it — reconciliation is guarded on
        // `status = 'in_revision'`.
        let reopened = db.reopen_comments_for_closed_unmerged_pr(&task_id).unwrap();
        assert_eq!(reopened, 0);
        let reloaded = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded.status, "resolved");
    }

    // --- Bucket-2 bridge context in the directive (P3c) ---

    #[test]
    fn directive_includes_bridged_bucket2_context_when_present() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        let pr_url = "https://github.com/o/r/pull/1".to_owned();
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        // A comment that started as a `question`, got an answer-agent
        // reply, then an operator follow-up that reclassified it into a
        // directive — the bucket-2 → bucket-1&3 bridge (design
        // §"Bridging a bucket-2 answer into a revision").
        let c1 = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&c1.id, "question", 0.9).unwrap();
        db.transition_comment_to_answering(&c1.id).unwrap();
        let run = db
            .create_answer_agent_run(&c1.id, "pr_doc", &artifact_id, "v0", 0)
            .unwrap();
        db.complete_answer_agent_run(&run.id, "replied", Some("You should reword this to Y."), None)
            .unwrap();
        db.create_comment_thread_entry(
            &c1.id,
            THREAD_ENTRY_KIND_ANSWER,
            "engine",
            "You should reword this to Y.",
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
            "ok, please make that change",
            None,
            None,
        )
        .unwrap();
        db.reclassify_comment_intent(&c1.id, "revision", 0.85).unwrap();
        db.transition_comment_awaiting_followup_to_active(&c1.id).unwrap();

        // An ordinary directive comment with no bucket-2 history alongside
        // it — its directive text must not gain any bridge context.
        let c2 = make_comment(&db, &artifact_id, "beta");
        db.set_comment_intent(&c2.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        let task = match db.get_work_item(&task_id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t,
            other => panic!("expected a task/chore work item, got {other:?}"),
        };
        assert!(task.description.contains("You should reword this to Y."));
        assert!(task.description.contains("ok, please make that change"));
        // The ordinary comment's own request is still present.
        assert!(task.description.contains("beta"));
    }

    // --- A manually-reclassified answered question re-enters the
    // revise pool with its full thread ---

    #[test]
    fn revise_picks_up_a_manually_reclassified_answered_question_with_its_thread() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        let pr_url = "https://github.com/o/r/pull/1".to_owned();
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        // A comment auto-classified `question`, answered by the answer
        // agent, then manually reclassified to `revision` by the user
        // via the sidebar intent badge — reproducing the
        // design doc (PR spinyfin/mono#1791): the answer agent has already
        // finished (status = 'answered'), so there is no bucket-2 bridge in
        // play here, just a direct manual override.
        let c1 = make_comment(&db, &artifact_id, "widget config");
        db.set_comment_intent(&c1.id, "question", 0.9).unwrap();
        db.transition_comment_to_answering(&c1.id).unwrap();
        let run = db
            .create_answer_agent_run(&c1.id, "pr_doc", &artifact_id, "v0", 0)
            .unwrap();
        db.complete_answer_agent_run(&run.id, "replied", Some("It lives in config.rs."), None)
            .unwrap();
        db.create_comment_thread_entry(
            &c1.id,
            THREAD_ENTRY_KIND_ANSWER,
            "engine",
            "It lives in config.rs.",
            None,
            Some(&run.id),
        )
        .unwrap();
        let answered = db.transition_comment_to_answered(&c1.id).unwrap();
        assert_eq!(answered.status, "answered");

        // The user reclassifies to `revision` — before the fix, this
        // left the comment stuck at status='answered', invisible to
        // `[Revise]`.
        let overridden = db.override_comment_intent(&c1.id, "revision").unwrap();
        assert_eq!(overridden.status, "active");

        // An ordinary revision comment alongside it, to mirror the
        // repro's "four other larger-change comments" batch.
        let c2 = make_comment(&db, &artifact_id, "beta");
        db.set_comment_intent(&c2.id, "revision", 0.9).unwrap();

        // The banner must count the reclassified comment before dispatch.
        let banner = db.comments_banner_state("pr_doc", &artifact_id).unwrap();
        assert_eq!(banner.unresolved_count, 2);

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created {
            task_id,
            addressed_comment_ids,
            ..
        } = outcome
        else {
            panic!("expected Created, got {outcome:?}");
        };

        // Both comments — including the reclassified one — are claimed into
        // this batch.
        assert_eq!(addressed_comment_ids.len(), 2);
        assert!(addressed_comment_ids.contains(&c1.id));
        assert!(addressed_comment_ids.contains(&c2.id));
        let reloaded1 = db.get_comment(&c1.id).unwrap().unwrap();
        assert_eq!(reloaded1.status, "in_revision");
        assert_eq!(reloaded1.revise_task_id.as_deref(), Some(task_id.as_str()));

        // The revision prompt carries the full thread: the original user
        // comment and the answer-agent's reply.
        let task = match db.get_work_item(&task_id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t,
            other => panic!("expected a task/chore work item, got {other:?}"),
        };
        assert!(task.description.contains("please change widget config"));
        assert!(task.description.contains("It lives in config.rs."));
    }

    /// Stand up a design-owned artifact whose owning task has an open PR —
    /// the `Created`-producing branch of the decision table.
    fn seed_open_pr_design_artifact(db: &WorkDb) -> String {
        let (design, artifact_id) = seed_design_owned_artifact(db);
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/o/r/pull/1".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        artifact_id
    }

    #[test]
    fn created_reports_revisable_looking_comments_the_batch_left_behind() {
        let db = mem_db();
        let artifact_id = seed_open_pr_design_artifact(&db);

        let addressable = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&addressable.id, "revision", 0.9).unwrap();
        // Badged `revision` in the sidebar, but still `answering` from an
        // in-flight run after a mid-flight label write — so the batch cannot
        // claim it yet and must report it in `excluded_comment_ids`.
        let answering = make_comment(&db, &artifact_id, "beta");
        db.set_comment_intent(&answering.id, "question", 0.9).unwrap();
        db.transition_comment_to_answering(&answering.id).unwrap();
        db.reclassify_comment_intent(&answering.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created {
            addressed_comment_ids,
            excluded_comment_ids,
            ..
        } = outcome
        else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(addressed_comment_ids, vec![addressable.id]);
        assert_eq!(
            excluded_comment_ids,
            vec![answering.id],
            "a comment badged revisable whose status disqualifies it must be reported when dropped",
        );
    }

    #[test]
    fn orphaned_comment_whose_text_was_removed_still_creates_revision_with_original_quote_and_note() {
        let db = mem_db();
        let artifact_id = seed_open_pr_design_artifact(&db);

        let removed_quote = "ship local Unix-socket daemon placement first";
        let comment = db
            .create_comment(CreateCommentInput {
                artifact_kind: "pr_doc".to_owned(),
                artifact_id: artifact_id.clone(),
                doc_version: "v0".to_owned(),
                anchor: CommentAnchor {
                    exact: removed_quote.to_owned(),
                    prefix: "Decision S2 (".to_owned(),
                    suffix: ", proven alongside remote spoke execution)".to_owned(),
                },
                body: "Split local socket lifecycle from remote spoke transport.".to_owned(),
                author: "user:reviewer".to_owned(),
                plain_text_projection_version: 1,
            })
            .unwrap();
        db.set_comment_intent(&comment.id, "revision", 0.85).unwrap();

        // The quoted sentence is removed from the document before revision
        // creation runs, flipping the comment to `orphaned`.
        let resolved = db
            .resolve_comments(
                "pr_doc",
                &artifact_id,
                "Completely rewritten rollout section without the earlier sentence.",
                1,
                &boss_comment_anchor::CommentFuzzyConfig::default(),
            )
            .unwrap();
        assert_eq!(resolved[0].resolution.kind, "orphan");
        assert_eq!(db.get_comment(&comment.id).unwrap().unwrap().status, "orphaned");

        // Banner still counts the orphaned revision comment as unresolved.
        let banner = db.comments_banner_state("pr_doc", &artifact_id).unwrap();
        assert!(banner.revisable);
        assert_eq!(banner.unresolved_count, 1);

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .comment_ids(vec![comment.id.clone()])
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created {
            task_id,
            addressed_comment_ids,
            excluded_comment_ids,
            ..
        } = outcome
        else {
            panic!("expected Created for orphaned comment, got {outcome:?}");
        };
        assert_eq!(addressed_comment_ids, vec![comment.id.clone()]);
        assert!(excluded_comment_ids.is_empty());

        let claimed = db.get_comment(&comment.id).unwrap().unwrap();
        assert_eq!(claimed.status, "in_revision");
        assert_eq!(claimed.last_resolved_with.as_deref(), Some("orphan"));
        assert_eq!(claimed.revise_task_id.as_deref(), Some(task_id.as_str()));

        let task = match db.get_work_item(&task_id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t,
            other => panic!("expected task/chore, got {other:?}"),
        };
        assert!(
            task.description.contains(removed_quote),
            "directive must carry the originally selected quote: {}",
            task.description
        );
        assert!(
            task.description
                .contains("Split local socket lifecycle from remote spoke transport."),
            "directive must carry the comment body: {}",
            task.description
        );
        assert!(
            task.description
                .contains("exact place could not be found in the current document"),
            "directive must explain that the exact place could not be found: {}",
            task.description
        );
    }

    #[test]
    fn a_superseded_answer_agent_reply_is_not_carried_into_the_directive() {
        let db = mem_db();
        let artifact_id = seed_open_pr_design_artifact(&db);

        // A question whose answer agent was stood down when the operator
        // reclassified the comment — the answer, if it had landed, would be
        // an answer to a question they withdrew.
        let comment = make_comment(&db, &artifact_id, "widget config");
        db.set_comment_intent(&comment.id, "question", 0.9).unwrap();
        db.transition_comment_to_answering(&comment.id).unwrap();
        let run = db
            .create_answer_agent_run(&comment.id, "pr_doc", &artifact_id, "v0", 0)
            .unwrap();
        // A stand-down carries no reply body; force one on to prove the guard
        // keys on the run's terminal state and not merely on the body's absence.
        db.complete_answer_agent_run(
            &run.id,
            ANSWER_AGENT_RUN_STATUS_SUPERSEDED,
            Some("a stale answer to a retracted question"),
            Some("reclassified"),
        )
        .unwrap();
        let overridden = db.override_comment_intent(&comment.id, "revision").unwrap();
        assert_eq!(overridden.status, "active");

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        let task = match db.get_work_item(&task_id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t,
            other => panic!("expected a task/chore work item, got {other:?}"),
        };
        assert!(task.description.contains("please change widget config"));
        assert!(
            !task.description.contains("a stale answer to a retracted question"),
            "a stood-down run's reply must not become revision context",
        );
    }

    #[test]
    fn revise_doc_with_attribution_records_actor_without_provenance() {
        for (idx, (actor, provenance)) in [
            ("engine", None),
            ("human", None),
            ("boss", Some("rpc:revise_doc peer=cli")),
            ("human", Some("   ")),
        ]
        .into_iter()
        .enumerate()
        {
            let db = mem_db();
            let (design, artifact_id) = seed_design_owned_artifact(&db);
            db.update_work_item(
                &design.id,
                WorkItemPatch {
                    status: Some("in_review".to_owned()),
                    pr_url: Some("https://github.com/o/r/pull/1".to_owned()),
                    ..WorkItemPatch::default()
                },
            )
            .unwrap();
            let comment = make_comment(&db, &artifact_id, &format!("attr-{idx}"));
            db.set_comment_intent(&comment.id, "revision", 0.9).unwrap();
            let outcome = db
                .revise_doc_with_attribution(
                    ReviseDocInput::builder()
                        .artifact_kind("pr_doc")
                        .artifact_id(&artifact_id)
                        .build(),
                    &open_checker(),
                    WriteAttribution { actor, provenance },
                )
                .unwrap();
            let ReviseDocOutcome::Created { task_id, .. } = outcome else {
                panic!("expected Created, got {outcome:?}");
            };
            let row: (String, String) = db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT actor, basis FROM task_status_audit
                     WHERE work_item_id = ?1 AND property = 'status' AND old_value IS NULL
                     ORDER BY id LIMIT 1",
                    [&task_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(row, (actor.to_owned(), "insert_revision_in_tx".to_owned()));
        }
    }
}
