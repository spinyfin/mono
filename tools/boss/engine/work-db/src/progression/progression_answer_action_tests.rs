//! A progression question whose answers the engine carries out.
//!
//! An owner's answer bound to a board change is carried out by the engine in
//! the answer transaction. The fixture is a pull request stuck behind a
//! cancelled CI-fix revision with conflict work queued behind it; the tests
//! cover success, stale targets, authorization, scope and rollback.

use super::*;
use boss_protocol::{OperatorAnswer, OperatorQuestionError, OperatorQuestionStatus};

struct Stuck {
    item: String,
    ci_fix: String,
    conflict_work: String,
    attempt: String,
}

fn stuck(fx: &Fx) -> Stuck {
    // Every check on the head passes, but the pending merge-queue attempt
    // keeps the stored CI state at `fail`.
    let item = fx.pr_item("Show a banner", "fail");
    let ci_fix = fx.revision_of(&item, "Fix failing CI: build", "todo");
    fx.sql(&format!(
        "UPDATE tasks SET autostart = 0, created_via = 'ci-fix:cir_1' WHERE id = '{ci_fix}'"
    ));
    fx.db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&ci_fix)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Cancelled)
                .build(),
        )
        .unwrap();
    let attempt = fx
        .db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: fx.product.clone(),
            work_item_id: item.clone(),
            pr_url: fx.task(&item).pr_url.unwrap(),
            pr_number: 100,
            head_branch: "feature".into(),
            head_sha_at_trigger: "mq:head-1".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "merge_queue_rebounce".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap()
        .id;
    let conflict_work = fx.revision_of(&item, "Unstick: Show a banner", "blocked");
    fx.sql(&format!(
        "UPDATE ci_remediations SET revision_task_id = '{ci_fix}' WHERE id = '{attempt}';
         UPDATE tasks SET blocked_reason = 'dependency', autostart = 1 WHERE id = '{conflict_work}';
         INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, created_at)
         VALUES ('{conflict_work}', '{ci_fix}', 'now')"
    ));
    fx.db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&conflict_work)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::WaitingDependency)
                .build(),
        )
        .unwrap();
    Stuck {
        item,
        ci_fix,
        conflict_work,
        attempt,
    }
}

const EXPLANATION: &str = "Context:\nThe pull request conflicts with main and a cancelled build-fix blocks the conflict \
     work.\nYes:\nThe build-fix is skipped and the conflict work starts.\nNo:\nThe build-fix runs first, then the \
     conflict work.\nRecommendation:\nI recommend Yes because the pull request head already passes its checks.";

/// The first question that was asked, with the change each answer means bound to it.
fn skip_or_run(stuck: &Stuck) -> serde_json::Value {
    json!({
        "outcome": "blocked", "summary": "A cancelled build-fix blocks the conflict work", "criterion": "2",
        "question": {"text": "Skip that build-fix so we can resolve the conflicts with main?",
                     "answer_type": {"kind": "yes_no"}, "explanation": EXPLANATION},
        "answer_actions": [
            {"answer": "yes", "action": {"kind": "archive_revision", "revision": stuck.ci_fix}},
            {"answer": "no", "action": {"kind": "start", "item": stuck.ci_fix}},
        ],
    })
}

/// Ask `payload` from a fresh run on the stuck item and park the item on it.
fn ask(fx: &Fx, stuck: &Stuck, payload: serde_json::Value) -> String {
    let run = fx.run(&stuck.item, FINGERPRINT, "S13_revision_chain");
    let asked = done(fx, &run, payload, "ask");
    assert_eq!(
        asked.proposal.state,
        ProposalState::Applied,
        "{:?}",
        asked.proposal.decision_reason
    );
    fx.db.finish_progression_declared(&run).unwrap();
    assert_eq!(
        fx.task(&stuck.item).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    run
}

fn rejection(fx: &Fx, run: &str, payload: serde_json::Value, key: &str) -> String {
    let outcome = done(fx, run, payload, key);
    assert_eq!(outcome.proposal.state, ProposalState::Rejected);
    outcome.proposal.decision_reason.expect("a rejection says why")
}

fn attempt_row(fx: &Fx, id: &str) -> CiRemediation {
    query_ci_remediation(&fx.db.connect().unwrap(), id).unwrap().unwrap()
}

fn answer(fx: &Fx, item: &str, answer: OperatorAnswer) -> Result<OperatorAnswerOutcome> {
    fx.db.answer_operator_question_with(item, answer, &fx.checker)
}

/// What made the run ask in the first place, and ask again after each Yes: its
/// own verb needs the parent PR green, and the dead revision's own pending
/// attempt is what keeps the stored state red.
#[test]
fn the_agents_own_archive_is_refused_while_the_dead_fix_keeps_ci_reported_red() {
    let fx = fx();
    let stuck = stuck(&fx);
    let run = fx.run(&stuck.item, FINGERPRINT, "S13_revision_chain");
    let refusal = fx
        .submit(
            &run,
            ProposalKind::ArchiveRevision,
            json!({"revision": stuck.ci_fix, "reason": "cancelled and moot"}),
        )
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("is not green"), "{refusal}");
    assert_eq!(fx.task(&stuck.ci_fix).status, TaskStatus::Todo);
}

#[test]
fn the_owners_yes_closes_the_dead_revision_and_releases_what_waited_on_it() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(&fx, &stuck, skip_or_run(&stuck));

    let outcome = answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).expect("the answer is applied");

    // The revision is closed, as the owner, by the answer.
    let closed = fx.task(&stuck.ci_fix);
    assert_eq!(closed.status, TaskStatus::Archived);
    assert!(closed.deleted_at.is_some());
    assert_eq!(
        closed.archived_by.as_deref(),
        Some(crate::answer_actions::ARCHIVE_MECHANISM_OWNER_ANSWER)
    );
    assert_eq!(fx.actor(&stuck.ci_fix), "human");
    let ended = attempt_row(&fx, &stuck.attempt);
    assert_eq!(ended.status, "abandoned");
    assert_eq!(ended.failure_reason.as_deref(), Some("revision_archived_by_owner"));
    assert!(
        fx.db
            .active_ci_remediation_for_work_item(&stuck.item)
            .unwrap()
            .is_none()
    );
    // The conflict work is released.
    assert!(fx.db.gating_prereqs_for(&stuck.conflict_work).unwrap().is_empty());
    assert_ne!(fx.task(&stuck.conflict_work).status, TaskStatus::Blocked);
    // The answer is recorded, the item is back in review, and the change is confirmed where the next run reads it.
    assert_eq!(
        fx.db.list_operator_questions(&stuck.item).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );
    let item = fx.task(&stuck.item);
    assert_eq!(item.status, TaskStatus::InReview);
    assert!(
        item.description
            .contains("The engine made the change bound to this answer (`archive-revision"),
        "{}",
        item.description
    );
    assert!(item.description.contains("closed revision"), "{}", item.description);
    assert!(
        item.description.contains("the CI attempt that created it was retired"),
        "{}",
        item.description
    );
    // The board is told about every row that moved.
    for moved in [&stuck.ci_fix, &stuck.conflict_work] {
        assert!(outcome.touched_work_item_ids.contains(moved), "{moved}");
    }
    assert_eq!(outcome.retired_ci_attempts.len(), 1);
    assert_eq!(outcome.retired_ci_attempts[0].id, stuck.attempt);
    assert_eq!(outcome.retired_ci_attempts[0].status, "abandoned");
    // Answering again is the idempotent repeat it always was.
    answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).expect("idempotent repeat");
}

#[test]
fn the_owners_no_starts_the_revision_instead() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(&fx, &stuck, skip_or_run(&stuck));

    answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: false }).expect("the answer is applied");

    let started = fx.task(&stuck.ci_fix);
    assert!(!started.status.is_terminal(), "{:?}", started.status);
    assert!(
        fx.executions(&stuck.ci_fix)
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready),
        "the build-fix must have a run queued: {:?}",
        fx.executions(&stuck.ci_fix)
            .iter()
            .map(|execution| execution.status.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(attempt_row(&fx, &stuck.attempt).status, "pending");
    assert!(
        fx.task(&stuck.item)
            .description
            .contains("The engine made the change bound to this answer (`start")
    );
    // The conflict work still waits behind it: this is the order the owner chose.
    assert_eq!(
        fx.db.gating_prereqs_for(&stuck.conflict_work).unwrap(),
        vec![stuck.ci_fix.clone()]
    );
}

#[test]
fn a_change_that_cannot_be_made_refuses_the_answer_and_leaves_the_question_open() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(&fx, &stuck, skip_or_run(&stuck));
    // A worker got onto the revision after the question was asked.
    fx.db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&stuck.ci_fix)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let before = fx.task(&stuck.item);

    let error = answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).unwrap_err();

    let Some(OperatorQuestionError::ValidationFailed { message }) = error.downcast_ref::<OperatorQuestionError>()
    else {
        panic!("expected a typed refusal the card can show, got {error:#}");
    };
    assert!(message.contains("archive-revision"), "{message}");
    assert!(message.contains("a worker is on"), "{message}");
    assert!(message.contains("the question is still open"), "{message}");
    // Nothing was recorded: not the answer, not the change, not the note.
    assert_eq!(
        fx.db.list_operator_questions(&stuck.item).unwrap()[0].status,
        OperatorQuestionStatus::Open
    );
    assert_eq!(fx.task(&stuck.ci_fix).status, TaskStatus::Todo);
    assert_eq!(attempt_row(&fx, &stuck.attempt).status, "pending");
    let after = fx.task(&stuck.item);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(after.description, before.description);
    // The other answer is still there to pick, and is already true: the build-fix is running.
    answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: false }).expect("the other answer applies");
    assert!(fx.task(&stuck.item).description.contains("nothing was left to change"));
}

#[test]
fn a_change_the_engine_already_made_is_not_an_error_when_the_answer_arrives() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(&fx, &stuck, skip_or_run(&stuck));
    // Simulate a pre-upgrade question stored before premises were recorded, so
    // closing the revision leaves the card open for the late answer to hit.
    fx.sql("DELETE FROM metadata WHERE key LIKE 'operator_question.premises.%'");
    assert_eq!(fx.db.retire_moot_pending_ci_fixes(&stuck.item, true).unwrap().len(), 1);
    assert_eq!(fx.task(&stuck.ci_fix).status, TaskStatus::Archived);

    answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).expect("nothing left to do is not a failure");

    let item = fx.task(&stuck.item);
    assert!(
        item.description.contains("nothing was left to change"),
        "{}",
        item.description
    );
    assert_eq!(
        fx.db.list_operator_questions(&stuck.item).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );
}

fn poll_pr<'a>(head_sha: Option<&'a str>, ci_state: &'a str, mergeable: &'a str) -> PrPollStateInput<'a> {
    PrPollStateInput {
        caller: "test",
        ci_required_state: ci_state,
        review_required_state: "pending",
        ci_required_detail: None,
        review_required_detail: None,
        merge_queue_state: None,
        merge_queue_detail: None,
        preserve_merge_queue_state: false,
        pr_mergeable_state: mergeable,
        pr_merge_state_status: None,
        pr_head_sha: head_sha,
        pr_updated_at: None,
    }
}

#[tokio::test]
async fn deleting_the_referenced_row_withdraws_the_card_and_restores_the_item() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(&fx, &stuck, skip_or_run(&stuck));
    let mut sub = fx.db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::WorkItemChanged,
    ));

    fx.db.delete_work_item(&stuck.ci_fix).unwrap();

    let record = &fx.db.list_operator_questions(&stuck.item).unwrap()[0];
    assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
    let reason = record.withdrawn_reason.as_deref().expect("withdrawn reason recorded");
    assert!(reason.contains("withdrawn: the row it asked about"), "{reason}");
    assert!(reason.contains(&stuck.ci_fix), "{reason}");
    assert!(reason.contains("was deleted"), "{reason}");

    let item = fx.task(&stuck.item);
    assert_eq!(item.status, TaskStatus::InReview);
    assert_eq!(item.blocked_reason, None);

    let mut notified_parent = false;
    while let Ok(Some(event)) = tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv()).await {
        if matches!(event, boss_event_bus::Event::WorkItemChanged { task_id, .. } if task_id == stuck.item) {
            notified_parent = true;
            break;
        }
    }
    assert!(notified_parent, "withdrawing the card must notify board subscribers");

    let late = answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).unwrap_err();
    assert!(
        matches!(
            late.downcast_ref::<OperatorQuestionError>(),
            Some(OperatorQuestionError::Conflict { state, .. }) if state == "withdrawn"
        ),
        "expected Conflict(withdrawn), got {late:#}"
    );
}

#[test]
fn deleting_a_row_named_only_in_question_details_withdraws_the_card() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(
        &fx,
        &stuck,
        json!({
            "outcome": "blocked",
            "summary": "Conflicting guidance between revisions",
            "criterion": "3",
            "question": {
                "text": "Keep the banner layout from the earlier revision?",
                "answer_type": {"kind": "yes_no"},
                "explanation": format!(
                    "Context:\nTwo revisions touch the banner.\nYes:\nKeep the layout.\nNo:\nDrop it.\n\
                     Recommendation:\nI recommend Yes because it is simpler.\nDetails:\nReferences {}.",
                    stuck.ci_fix
                )
            }
        }),
    );

    fx.db.delete_work_item(&stuck.ci_fix).unwrap();

    let record = &fx.db.list_operator_questions(&stuck.item).unwrap()[0];
    assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
    assert!(
        record
            .withdrawn_reason
            .as_deref()
            .is_some_and(|r| r.contains("was deleted")),
        "{:?}",
        record.withdrawn_reason
    );
}

#[test]
fn status_edge_and_pr_changes_withdraw_progression_cards_whose_premises_break() {
    // 1. Moot-fix reconciliation archives the referenced revision.
    {
        let fx = fx();
        let stuck = stuck(&fx);
        ask(&fx, &stuck, skip_or_run(&stuck));

        assert_eq!(fx.db.retire_moot_pending_ci_fixes(&stuck.item, true).unwrap().len(), 1);

        let record = &fx.db.list_operator_questions(&stuck.item).unwrap()[0];
        assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
        assert!(
            record
                .withdrawn_reason
                .as_deref()
                .is_some_and(|r| r.contains("was archived")),
            "{:?}",
            record.withdrawn_reason
        );
        assert_eq!(fx.task(&stuck.item).status, TaskStatus::InReview);
    }

    // 2. Referenced row changes status (`todo` -> `active`).
    {
        let fx = fx();
        let stuck = stuck(&fx);
        ask(&fx, &stuck, skip_or_run(&stuck));

        fx.db
            .update_work_item(
                &stuck.ci_fix,
                WorkItemPatch {
                    status: Some("active".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let record = &fx.db.list_operator_questions(&stuck.item).unwrap()[0];
        assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
        assert!(
            record
                .withdrawn_reason
                .as_deref()
                .is_some_and(|r| r.contains("changed status (todo -> active)")),
            "{:?}",
            record.withdrawn_reason
        );
    }

    // 3. Blocking edge removed (`conflict_work -> ci_fix`).
    {
        let fx = fx();
        let stuck = stuck(&fx);
        ask(&fx, &stuck, skip_or_run(&stuck));

        assert!(
            fx.db
                .remove_dependency(RemoveDependencyInput {
                    dependent: stuck.conflict_work.clone(),
                    prerequisite: stuck.ci_fix.clone(),
                    relation: None,
                    reason: None,
                })
                .unwrap()
        );

        let record = &fx.db.list_operator_questions(&stuck.item).unwrap()[0];
        assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
        assert!(
            record
                .withdrawn_reason
                .as_deref()
                .is_some_and(|r| r.contains("blocking edge") && r.contains("was removed")),
            "{:?}",
            record.withdrawn_reason
        );
    }

    // 4. PR head advances (`head-1` -> `head-2`).
    {
        let fx = fx();
        let stuck = stuck(&fx);
        fx.sql(&format!(
            "UPDATE tasks SET pr_head_sha = 'head-1', pr_mergeable_state = 'conflicting' WHERE id = '{}'",
            stuck.item
        ));
        ask(&fx, &stuck, skip_or_run(&stuck));

        let outcome = fx
            .db
            .update_task_pr_poll_state(&stuck.item, poll_pr(Some("head-2"), "fail", "conflicting"))
            .unwrap();
        assert!(outcome.changed);

        let record = &fx.db.list_operator_questions(&stuck.item).unwrap()[0];
        assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
        assert!(
            record
                .withdrawn_reason
                .as_deref()
                .is_some_and(|r| r.contains("pull request head moved (head-1 -> head-2)")),
            "{:?}",
            record.withdrawn_reason
        );
        assert_eq!(fx.task(&stuck.item).status, TaskStatus::InReview);
    }

    // 5. PR checks flip from `fail` to `success` on a CI-premised question.
    {
        let fx = fx();
        let stuck = stuck(&fx);
        fx.sql(&format!(
            "UPDATE tasks SET pr_head_sha = 'head-1', pr_mergeable_state = 'conflicting' WHERE id = '{}'",
            stuck.item
        ));
        ask(&fx, &stuck, skip_or_run(&stuck));

        fx.db
            .update_task_pr_poll_state(&stuck.item, poll_pr(Some("head-1"), "success", "conflicting"))
            .unwrap();

        let record = &fx.db.list_operator_questions(&stuck.item).unwrap()[0];
        assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
        assert!(
            record
                .withdrawn_reason
                .as_deref()
                .is_some_and(|r| r.contains("pull request checks changed (fail -> success)")),
            "{:?}",
            record.withdrawn_reason
        );
    }
}

#[test]
fn a_card_whose_premise_still_holds_stays_open() {
    let fx = fx();
    let stuck = stuck(&fx);
    fx.sql(&format!(
        "UPDATE tasks SET pr_head_sha = 'head-1', pr_mergeable_state = 'conflicting' WHERE id = '{}'",
        stuck.item
    ));
    let unreferenced_sibling = fx.revision_of(&stuck.item, "Unrelated typo fix", "todo");
    let unrelated_chore = fx.chore("Separate backlog chore");
    ask(&fx, &stuck, skip_or_run(&stuck));

    // Deleting or editing rows the question did not ask about must not touch it.
    fx.db.delete_work_item(&unrelated_chore).unwrap();
    fx.db.delete_work_item(&unreferenced_sibling).unwrap();

    // Re-polling the PR with the same head and failing check state leaves the premise true.
    fx.db
        .update_task_pr_poll_state(&stuck.item, poll_pr(Some("head-1"), "fail", "conflicting"))
        .unwrap();

    let record = &fx.db.list_operator_questions(&stuck.item).unwrap()[0];
    assert_eq!(record.status, OperatorQuestionStatus::Open);
    assert_eq!(record.withdrawn_reason, None);
    assert_eq!(
        fx.task(&stuck.item).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );

    // A non-CI product question on a PR item stays open when background CI finishes at the same head.
    fx.keys.set(fx.keys.get() + 1);
    let product_decision_item = fx.pr_item("Feature needing product call", "pending");
    fx.sql(&format!(
        "UPDATE tasks SET pr_head_sha = 'head-a' WHERE id = '{product_decision_item}'"
    ));
    fx.fail(&product_decision_item, "declared_blocked");
    let run = fx.run(&product_decision_item, FINGERPRINT, "S7_worker_failed");
    let asked = done(
        &fx,
        &run,
        json!({
            "outcome": "blocked",
            "summary": "Worker needs a product decision",
            "criterion": "3",
            "question": {
                "text": "Should the empty state show an illustration?",
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nTwo designs exist.\nYes:\nShow it.\nNo:\nText only.\n\
                                 Recommendation:\nI recommend Yes because it matches onboarding."
            }
        }),
        "ask-product",
    );
    assert_eq!(asked.proposal.state, ProposalState::Applied);
    fx.db.finish_progression_declared(&run).unwrap();

    // A push or rebase moves the head; a question that does not depend on the
    // pull request's state still applies, so it stays and its hold remains.
    fx.db
        .update_task_pr_poll_state(&product_decision_item, poll_pr(Some("head-b"), "success", "mergeable"))
        .unwrap();

    let decision_record = &fx.db.list_operator_questions(&product_decision_item).unwrap()[0];
    assert_eq!(
        decision_record.status,
        OperatorQuestionStatus::Open,
        "a product question that did not depend on the PR must stay open when CI finishes or the head moves"
    );
    assert_eq!(
        fx.task(&product_decision_item).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
}

/// A product question about an item with a PR, raised after `stuck_kind`'s diagnosis.
fn ask_product_question(fx: &Fx, item: &str, stuck_kind: &str, key: &str) {
    fx.fail(item, "declared_blocked");
    let run = fx.run(item, FINGERPRINT, stuck_kind);
    let asked = done(
        fx,
        &run,
        json!({
            "outcome": "blocked",
            "summary": "Worker needs a product decision",
            "criterion": "3",
            "question": {
                "text": "Should the empty state show an illustration?",
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nTwo designs exist.\nYes:\nShow it.\nNo:\nText only.\n\
                                 Recommendation:\nI recommend Yes because it matches onboarding."
            }
        }),
        key,
    );
    assert_eq!(asked.proposal.state, ProposalState::Applied);
    fx.db.finish_progression_declared(&run).unwrap();
}

fn only_question(fx: &Fx, item: &str) -> boss_protocol::OperatorQuestionRecord {
    fx.db.list_operator_questions(item).unwrap().remove(0)
}

fn premise_rows(fx: &Fx) -> i64 {
    fx.db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM metadata WHERE key LIKE 'operator_question.premises.%'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn a_question_about_the_head_is_withdrawn_when_it_moves() {
    let fx = fx();
    let item = fx.pr_item("Conflicting feature", "pending");
    fx.sql(&format!(
        "UPDATE tasks SET pr_head_sha = 'head-a', pr_mergeable_state = 'conflicting' WHERE id = '{item}'"
    ));
    ask_product_question(&fx, &item, "S5_merge_conflict", "ask-conflict");

    fx.db
        .update_task_pr_poll_state(&item, poll_pr(Some("head-b"), "pending", "conflicting"))
        .unwrap();

    let record = only_question(&fx, &item);
    assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
    assert!(
        record
            .withdrawn_reason
            .as_deref()
            .is_some_and(|r| r.contains("pull request head moved (head-a -> head-b)")),
        "{:?}",
        record.withdrawn_reason
    );
}

#[test]
fn a_question_about_mergeability_is_withdrawn_when_it_changes() {
    let fx = fx();
    let item = fx.pr_item("Conflicting feature", "pending");
    fx.sql(&format!(
        "UPDATE tasks SET pr_head_sha = 'head-a', pr_mergeable_state = 'conflicting' WHERE id = '{item}'"
    ));
    ask_product_question(&fx, &item, "S5_merge_conflict", "ask-conflict");

    fx.db
        .update_task_pr_poll_state(&item, poll_pr(Some("head-a"), "pending", "mergeable"))
        .unwrap();

    let record = only_question(&fx, &item);
    assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
    assert!(
        record
            .withdrawn_reason
            .as_deref()
            .is_some_and(|r| r.contains("pull request mergeability changed (conflicting -> mergeable)")),
        "{:?}",
        record.withdrawn_reason
    );
    assert_eq!(fx.task(&item).status, TaskStatus::InReview);
}

#[test]
fn a_merged_pull_request_withdraws_the_card_and_returns_the_item_to_review() {
    let fx = fx();
    let item = fx.pr_item("Feature needing product call", "pending");
    ask_product_question(&fx, &item, "S7_worker_failed", "ask-product");
    assert_eq!(premise_rows(&fx), 1);

    assert!(
        fx.db
            .withdraw_progression_question_for_terminal_pr(&item, "merged")
            .unwrap()
    );

    let record = only_question(&fx, &item);
    assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(
        record.withdrawn_reason.as_deref(),
        Some("withdrawn: pull request merged")
    );
    let task = fx.task(&item);
    assert_eq!(task.status, TaskStatus::InReview);
    assert_eq!(task.blocked_reason, None);
    assert_eq!(premise_rows(&fx), 0, "premises leave with the open question");
    assert!(
        !fx.db
            .withdraw_progression_question_for_terminal_pr(&item, "merged")
            .unwrap()
    );
}

#[test]
fn a_new_dependent_behind_a_referenced_row_leaves_the_card_open_but_a_new_prerequisite_withdraws_it() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(&fx, &stuck, skip_or_run(&stuck));

    let new_dependent = fx.chore("Queued behind the fix");
    fx.db
        .add_dependency(boss_protocol::AddDependencyInput {
            dependent: new_dependent,
            prerequisite: stuck.ci_fix.clone(),
            relation: None,
        })
        .unwrap();
    assert_eq!(only_question(&fx, &stuck.item).status, OperatorQuestionStatus::Open);

    let new_prerequisite = fx.chore("Now gates the item");
    fx.db
        .add_dependency(boss_protocol::AddDependencyInput {
            dependent: stuck.item.clone(),
            prerequisite: new_prerequisite,
            relation: None,
        })
        .unwrap();
    let record = only_question(&fx, &stuck.item);
    assert_eq!(record.status, OperatorQuestionStatus::Withdrawn);
    assert!(
        record
            .withdrawn_reason
            .as_deref()
            .is_some_and(|r| r.contains("blocking edge") && r.contains("was added")),
        "{:?}",
        record.withdrawn_reason
    );
}

#[test]
fn an_escalation_question_is_withdrawn_and_restores_the_item_it_parked() {
    let fx = fx();
    let item = fx.pr_item("Stuck feature", "pending");
    fx.fail(&item, "declared_blocked");
    fx.run(&item, FINGERPRINT, "S7_worker_failed");
    {
        let mut conn = fx.db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingEvents::new();
        crate::progression_ladder::file_question(
            &tx,
            &mut pending,
            &item,
            crate::progression_ladder::LadderReason::LadderExhausted,
        )
        .unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(
        fx.task(&item).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    assert_eq!(premise_rows(&fx), 1);

    let prerequisite = fx.chore("Now gates the item");
    fx.db
        .add_dependency(boss_protocol::AddDependencyInput {
            dependent: item.clone(),
            prerequisite,
            relation: None,
        })
        .unwrap();

    assert_eq!(only_question(&fx, &item).status, OperatorQuestionStatus::Withdrawn);
    let task = fx.task(&item);
    assert_ne!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(premise_rows(&fx), 0);
}

#[test]
fn kill_switches_off_suppress_premise_withdrawal_and_moot_ci_fix_retirement() {
    use std::sync::Arc;

    let fx = fx();
    let stuck = stuck(&fx);
    ask(&fx, &stuck, skip_or_run(&stuck));

    fx.db.set_feature_flag_checker(Arc::new(|flag| {
        flag != crate::MOOT_CI_FIX_RETIREMENT_FLAG && flag != crate::PROGRESSION_QUESTION_PREMISE_WITHDRAWAL_FLAG
    }));

    // Moot CI-fix retirement is a no-op when its flag is off.
    assert!(
        fx.db
            .retire_moot_pending_ci_fixes(&stuck.item, true)
            .unwrap()
            .is_empty(),
        "moot_ci_fix_retirement=false must not retire pending CI-fix attempts"
    );

    // Dependency edit leaves the open question untouched when premise withdrawal is off.
    let new_prerequisite = fx.chore("Now gates the item");
    fx.db
        .add_dependency(boss_protocol::AddDependencyInput {
            dependent: stuck.item.clone(),
            prerequisite: new_prerequisite,
            relation: None,
        })
        .unwrap();
    assert_eq!(only_question(&fx, &stuck.item).status, OperatorQuestionStatus::Open);

    // Terminal-PR withdrawal is also suppressed while the flag is off.
    assert!(
        !fx.db
            .withdraw_progression_question_for_terminal_pr(&stuck.item, "merged")
            .unwrap(),
        "progression_question_premise_withdrawal=false must not withdraw on terminal PR"
    );
    assert_eq!(only_question(&fx, &stuck.item).status, OperatorQuestionStatus::Open);
    assert_eq!(premise_rows(&fx), 1);
}

#[tokio::test]
async fn a_status_write_that_has_no_event_queue_still_notifies_the_board_when_it_withdraws() {
    let fx = fx();
    let item = fx.pr_item("Feature needing product call", "pending");
    let named = fx.chore("Row the question names");
    fx.sql(&format!("UPDATE tasks SET status = 'active' WHERE id = '{named}'"));
    fx.fail(&item, "declared_blocked");
    let run = fx.run(&item, FINGERPRINT, "S7_worker_failed");
    let asked = done(
        &fx,
        &run,
        json!({
            "outcome": "blocked",
            "summary": "Worker needs a product decision",
            "criterion": "3",
            "question": {
                "text": "Keep the layout from the other row?",
                "answer_type": {"kind": "yes_no"},
                "explanation": format!(
                    "Context:\nTwo rows touch the layout.\nYes:\nKeep it.\nNo:\nDrop it.\n\
                     Recommendation:\nI recommend Yes because it is simpler.\nDetails:\nReferences {named}."
                )
            }
        }),
        "ask-named",
    );
    assert_eq!(asked.proposal.state, ProposalState::Applied);
    fx.db.finish_progression_declared(&run).unwrap();
    let mut sub = fx.db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::WorkItemChanged,
    ));

    // A status write that goes through the audited write path, not `update_work_item`.
    assert!(fx.db.demote_active_work_item_to_todo(&named).unwrap());

    assert_eq!(only_question(&fx, &item).status, OperatorQuestionStatus::Withdrawn);
    let mut notified = false;
    while let Ok(Some(event)) = tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv()).await {
        if matches!(event, boss_event_bus::Event::WorkItemChanged { task_id, .. } if task_id == item) {
            notified = true;
            break;
        }
    }
    assert!(
        notified,
        "the withdrawal must reach board subscribers without a further write"
    );
}

#[test]
fn a_project_id_in_the_question_is_not_taken_for_a_task() {
    let fx = fx();
    let stuck = stuck(&fx);
    let short_id = fx.task(&stuck.ci_fix).short_id.expect("short id");
    ask(
        &fx,
        &stuck,
        json!({
            "outcome": "blocked",
            "summary": "Product call",
            "criterion": "3",
            "question": {
                "text": format!("Should this wait for project P{short_id}?"),
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nA project may land first.\nYes:\nWait.\nNo:\nGo ahead.\n\
                                 Recommendation:\nI recommend Yes because it is safer."
            }
        }),
    );

    fx.db
        .update_work_item(
            &stuck.ci_fix,
            WorkItemPatch {
                status: Some("active".into()),
                ..Default::default()
            },
        )
        .unwrap();

    assert_eq!(only_question(&fx, &stuck.item).status, OperatorQuestionStatus::Open);
}

#[test]
fn a_dependency_can_be_dropped_by_the_owners_choice() {
    let fx = fx();
    let stuck = stuck(&fx);
    let choices = ["Start the conflict work now", "Keep waiting for the build-fix"];
    let options = [
        json!({"label": choices[0], "disposition": "resume"}),
        json!({"label": choices[1], "disposition": "resume"}),
    ];
    ask(
        &fx,
        &stuck,
        json!({
            "outcome": "blocked", "summary": "The conflict work waits on a cancelled build-fix", "criterion": "2",
            "question": {"text": "Start the conflict work without waiting for the cancelled build-fix?",
                         "answer_type": {"kind": "multiple_choice", "choices": choices, "options": options},
                         "explanation": "Context:\nEither the conflict work starts now, or it keeps waiting.\n\
                                         Recommendation:\nStart it now, because the head already passes its checks."},
            "answer_actions": [{"answer": choices[0], "action": {
                "kind": "undepend", "dependent": stuck.conflict_work, "prerequisite": stuck.ci_fix}}],
        }),
    );

    answer(
        &fx,
        &stuck.item,
        OperatorAnswer::MultipleChoice {
            value: choices[0].into(),
        },
    )
    .expect("the answer is applied");

    assert!(fx.db.gating_prereqs_for(&stuck.conflict_work).unwrap().is_empty());
    assert_ne!(fx.task(&stuck.conflict_work).status, TaskStatus::Blocked);
    // Only the edge went: the build-fix row is as it was.
    assert_eq!(fx.task(&stuck.ci_fix).status, TaskStatus::Todo);
    assert_eq!(attempt_row(&fx, &stuck.attempt).status, "pending");
    assert!(fx.task(&stuck.item).description.contains("no longer waits on"));
}

#[test]
fn an_option_with_no_bound_change_still_only_carries_the_decision() {
    let fx = fx();
    let stuck = stuck(&fx);
    let choices = ["Start the conflict work now", "Keep waiting for the build-fix"];
    let options = [
        json!({"label": choices[0], "disposition": "resume"}),
        json!({"label": choices[1], "disposition": "resume"}),
    ];
    ask(
        &fx,
        &stuck,
        json!({
            "outcome": "blocked", "summary": "Waits on a cancelled build-fix", "criterion": "2",
            "question": {"text": "Start the conflict work without waiting for the cancelled build-fix?",
                         "answer_type": {"kind": "multiple_choice", "choices": choices, "options": options},
                         "explanation": "Context:\nEither it starts now, or it keeps waiting.\nRecommendation:\nStart it."},
            "answer_actions": [{"answer": choices[0], "action": {
                "kind": "undepend", "dependent": stuck.conflict_work, "prerequisite": stuck.ci_fix}}],
        }),
    );

    answer(
        &fx,
        &stuck.item,
        OperatorAnswer::MultipleChoice {
            value: choices[1].into(),
        },
    )
    .expect("the answer is recorded");

    assert_eq!(
        fx.db.gating_prereqs_for(&stuck.conflict_work).unwrap(),
        vec![stuck.ci_fix.clone()]
    );
    assert!(!fx.task(&stuck.item).description.contains("The engine made the change"));
}

/// The three questions that reached the owner. None could have changed
/// anything, and the last two told the owner to make the change.
#[test]
fn a_question_no_answer_to_which_could_change_anything_is_refused() {
    let fx = fx();
    let stuck = stuck(&fx);
    let run = fx.run(&stuck.item, FINGERPRINT, "S13_revision_chain");
    let question = |text: &str, answer_type: serde_json::Value, explanation: &str| json!({"text": text, "answer_type": answer_type, "explanation": explanation});
    let asking = |criterion: &str, question: &serde_json::Value| {
        json!({"outcome": "blocked", "summary": "Blocked on a cancelled build-fix", "criterion": criterion,
               "question": question})
    };

    // 1. Asked for an action, bound none: whatever the owner picks, nothing moves.
    let first = question(
        "Skip that build-fix so we can resolve the conflicts with main?",
        json!({"kind": "yes_no"}),
        EXPLANATION,
    );
    for (criterion, key) in [("1", "q1a"), ("2", "q1b")] {
        let reason = rejection(&fx, &run, asking(criterion, &first), key);
        assert!(reason.contains("none of its answers is carried out"), "{reason}");
        assert!(reason.contains("--on-answer"), "{reason}");
    }

    // 2. "Yes: You archive the cancelled build-fix."
    let second = question(
        "Skipping the cancelled build-fix did not unblock the conflict work. Archive it so conflict resolution \
         can start?",
        json!({"kind": "yes_no"}),
        "Context:\nThe conflict work cannot start.\nYes:\nYou archive the cancelled build-fix. The conflict work \
         then starts.\nNo:\nThe build-fix runs after all.\nRecommendation:\nArchive the cancelled build-fix.",
    );
    let reason = rejection(&fx, &run, asking("2", &second), "q2");
    assert!(reason.contains("you archive"), "{reason}");
    assert!(reason.contains("the explanation of what an answer does"), "{reason}");

    // 3. "Please delete that row on the board", with "I will delete the cancelled row now" as an option.
    let third_text = "Answering yes did not remove the cancelled build-fix. Please delete that row on the board so \
                      conflict work can start, or start that row to run the build-fix first?";
    let third_explanation = "Context:\nDeleting the cancelled row on the board lets the conflict work \
                             start.\nRecommendation:\nDelete the cancelled row on the board, because the pull \
                             request already passes its checks.";
    let resume_mc = |labels: [&str; 2]| {
        json!({
            "kind": "multiple_choice",
            "choices": labels,
            "options": [
                {"label": labels[0], "disposition": "resume"},
                {"label": labels[1], "disposition": "resume"}
            ]
        })
    };
    let third = question(
        third_text,
        resume_mc(["I will delete the cancelled row now", "Start the cancelled build-fix"]),
        third_explanation,
    );
    // The option is refused before the question reaches the engine, for every kind of run.
    let invalid = boss_engine_proposal_validation::validate_payload(ProposalKind::RunDone, &asking("2", &third))
        .expect_err("an option that speaks as the owner is not a valid payload");
    assert!(
        invalid.iter().any(|error| error.field == "question.answer_type.choices"
            && error.message.contains("speaks as the person answering")),
        "{invalid:?}"
    );
    // With the option reworded, the question still tells the owner to do it.
    let neutral_options = resume_mc(["Delete the cancelled row", "Start the cancelled build-fix"]);
    let reason = rejection(
        &fx,
        &run,
        asking("2", &question(third_text, neutral_options.clone(), third_explanation)),
        "q3",
    );
    assert!(reason.contains("please delete"), "{reason}");
    // And with the question reworded too, the recommendation still does.
    let reason = rejection(
        &fx,
        &run,
        asking("2", &question("Which first?", neutral_options, third_explanation)),
        "q3b",
    );
    assert!(reason.contains("delete … on the board"), "{reason}");

    // Binding the change does not excuse the wording.
    let mut bound = asking("2", &second);
    bound["answer_actions"] =
        json!([{"answer": "yes", "action": {"kind": "archive_revision", "revision": stuck.ci_fix}}]);
    assert!(rejection(&fx, &run, bound, "q2-bound").contains("you archive"));

    assert!(
        fx.db.list_operator_questions(&stuck.item).unwrap().is_empty(),
        "a refused question never reaches the owner"
    );
    assert_eq!(fx.db.progression_disposition(&run).unwrap(), None);
}

#[test]
fn an_action_question_may_offer_the_item_dispositions_the_engine_carries_out() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(
        &fx,
        &stuck,
        json!({
            "outcome": "blocked", "summary": "Nothing left to try", "criterion": "1",
            "question": {"text": "This change has stalled. Archive it, or keep it?",
                         "answer_type": {"kind": "multiple_choice",
                                         "choices": ["Archive this item", "Keep it"],
                                         "options": [
                                             {"label": "Archive this item", "disposition": "archive"},
                                             {"label": "Keep it", "disposition": "resume"}
                                         ]},
                         "explanation": "Context:\nNothing is working it.\nRecommendation:\nKeep it."},
        }),
    );
}

#[test]
fn a_bound_change_must_be_in_reach_possible_and_still_needed() {
    let fx = fx();
    let stuck = stuck(&fx);
    let elsewhere = fx.chore("Unrelated work");
    let closed = fx.revision_of(&stuck.item, "Already closed", "archived");
    let run = fx.run(&stuck.item, FINGERPRINT, "S13_revision_chain");
    let with = |action: serde_json::Value| {
        let mut payload = skip_or_run(&stuck);
        payload["answer_actions"] = json!([{"answer": "yes", "action": action}]);
        payload
    };

    let outside = rejection(&fx, &run, with(json!({"kind": "start", "item": elsewhere})), "k1");
    assert!(outside.contains("outside the neighbourhood"), "{outside}");

    let itself = rejection(
        &fx,
        &run,
        with(json!({"kind": "archive_revision", "revision": stuck.item})),
        "k2",
    );
    assert!(itself.contains("Archive this item"), "{itself}");

    let nothing = rejection(
        &fx,
        &run,
        with(json!({"kind": "archive_revision", "revision": closed})),
        "k3",
    );
    assert!(nothing.contains("would change nothing"), "{nothing}");

    let no_edge = rejection(
        &fx,
        &run,
        with(json!({"kind": "undepend", "dependent": stuck.ci_fix, "prerequisite": stuck.conflict_work})),
        "k4",
    );
    assert!(no_edge.contains("would change nothing"), "{no_edge}");

    // An ordinary worker has no neighbourhood to bound a change by.
    let worker = fx
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&stuck.item)
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let from_worker = rejection(&fx, &worker.id, skip_or_run(&stuck), "k5");
    assert!(from_worker.contains("only a progression run"), "{from_worker}");
}

#[test]
fn a_coordinator_answer_does_not_make_the_bound_change() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(&fx, &stuck, skip_or_run(&stuck));

    let error = fx
        .db
        .answer_operator_question_from(
            &stuck.item,
            OperatorAnswer::YesNo { value: true },
            &fx.checker,
            boss_protocol::LAST_STATUS_ACTOR_BOSS,
            None,
            false,
        )
        .unwrap_err();
    let Some(OperatorQuestionError::ValidationFailed { message }) = error.downcast_ref::<OperatorQuestionError>()
    else {
        panic!("expected a typed refusal, got {error:#}");
    };
    assert!(message.contains("only the owner"), "{message}");
    assert_eq!(
        fx.db.list_operator_questions(&stuck.item).unwrap()[0].status,
        OperatorQuestionStatus::Open
    );
    assert_eq!(fx.task(&stuck.ci_fix).status, TaskStatus::Todo);
    assert_eq!(attempt_row(&fx, &stuck.attempt).status, "pending");
}

#[test]
fn a_multiple_choice_handoff_in_context_is_refused_even_when_another_option_is_bound() {
    let fx = fx();
    let stuck = stuck(&fx);
    let run = fx.run(&stuck.item, FINGERPRINT, "S13_revision_chain");
    let reason = rejection(
        &fx,
        &run,
        json!({
            "outcome": "blocked", "summary": "A cancelled build-fix blocks the conflict work", "criterion": "2",
            "question": {
                "text": "Skip that build-fix so we can resolve the conflicts with main?",
                "answer_type": {
                    "kind": "multiple_choice",
                    "choices": ["Skip", "Keep"],
                    "options": [
                        {"label": "Skip", "disposition": "resume"},
                        {"label": "Keep", "disposition": "resume"}
                    ]
                },
                "explanation": "Context:\nSkip: you delete the cancelled row on the board.\nKeep: the engine \
                                archives it.\nRecommendation:\nKeep it."
            },
            "answer_actions": [{"answer": "Keep", "action": {
                "kind": "archive_revision", "revision": stuck.ci_fix}}]
        }),
        "mc-context",
    );
    assert!(reason.contains("you delete"), "{reason}");
    assert!(reason.contains("the explanation of what an answer does"), "{reason}");
}

#[test]
fn a_prerequisite_question_is_an_executable_answer_under_criterion_2() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(
        &fx,
        &stuck,
        json!({
            "outcome": "blocked", "summary": "Needs a precursor first", "criterion": "2",
            "question": {
                "text": "Create a prerequisite to land the fixture fix first?",
                "answer_type": {"kind": "create_prerequisite_task", "name": "Fix the fixture race",
                                "brief": "The fixture races retention cleanup."},
                "explanation": "Context:\nThe next run cannot start until that work lands.\nYes:\nThat work is \
                                created and this item waits on it.\nNo:\nThis item continues without it.\n\
                                Recommendation:\nI recommend Yes because the next run cannot start until it lands."
            }
        }),
    );
    assert_eq!(
        fx.db.list_operator_questions(&stuck.item).unwrap()[0].status,
        OperatorQuestionStatus::Open
    );
}

#[test]
fn a_link_prerequisite_question_is_an_executable_answer_under_criterion_2() {
    let fx = fx();
    let stuck = stuck(&fx);
    fx.keys.set(fx.keys.get() + 1);
    let other = fx.pr_item("Land the wiring", "pass");
    ask(
        &fx,
        &stuck,
        json!({
            "outcome": "blocked", "summary": "Wait for the open wiring PR", "criterion": "2",
            "question": {
                "text": "Wait for the wiring that already has a pull request?",
                "answer_type": {"kind": "link_prerequisite_task", "existing_id": other,
                                "name": "Land the wiring"},
                "explanation": "Context:\nThat pull request is already open.\nYes:\nThis item waits for it.\nNo:\n\
                                This item continues without it.\nRecommendation:\nI recommend Yes because that \
                                work already exists."
            }
        }),
    );
    assert_eq!(
        fx.db.list_operator_questions(&stuck.item).unwrap()[0].status,
        OperatorQuestionStatus::Open
    );
}

// ── A dependency the owner decided to drop ───────────────────────────────────
//
// Conflict work on a pull request waits on another revision of the same pull
// request, which has a run waiting to start. The agent's own `undepend` is
// refused for the waiting run; a dependency drop bound to the owner's answer is
// carried out by the engine, which reorders the two revisions.

struct Reorder {
    item: String,
    /// The revision the conflict work waited on.
    occupancy: String,
    occupancy_run: String,
    conflict_work: String,
}

fn reorder(fx: &Fx, occupancy_run: ExecutionStatus) -> Reorder {
    let item = fx.pr_item("Show occupancy", "success");
    let occupancy = fx.revision_of(&item, "Review: count occupancy once", "todo");
    let occupancy_run = fx
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&occupancy)
                .kind(ExecutionKind::RevisionImplementation)
                .status(occupancy_run)
                .build(),
        )
        .unwrap()
        .id;
    let conflict_work = fx.revision_of(&item, "Resolve conflicts with main", "blocked");
    fx.sql(&format!(
        "UPDATE tasks SET blocked_reason = 'dependency', autostart = 1 WHERE id = '{conflict_work}';
         INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, created_at)
         VALUES ('{conflict_work}', '{occupancy}', 'now')"
    ));
    Reorder {
        item,
        occupancy,
        occupancy_run,
        conflict_work,
    }
}

const DROP_CHOICES: [&str; 2] = ["Rebase first", "Keep waiting"];

fn drop_or_wait(bound: Option<(&str, &str)>) -> serde_json::Value {
    let options = DROP_CHOICES.map(|label| json!({"label": label, "disposition": "resume"}));
    let mut payload = json!({
        "outcome": "blocked", "summary": "The conflict work waits on another revision", "criterion": "3",
        "question": {"text": "Rebase onto main before the other revision runs?",
                     "answer_type": {"kind": "multiple_choice", "choices": DROP_CHOICES, "options": options},
                     "explanation": "Context:\nEither the rebase goes first, or it keeps waiting for the other \
                                     revision.\nRecommendation:\nRebase first, because the checks already pass."},
    });
    if let Some((dependent, prerequisite)) = bound {
        payload["answer_actions"] = json!([{"answer": DROP_CHOICES[0], "action": {
            "kind": "undepend", "dependent": dependent, "prerequisite": prerequisite}}]);
    }
    payload
}

fn execution_status(fx: &Fx, id: &str) -> String {
    let conn = fx.db.connect().unwrap();
    conn.query_row("SELECT status FROM work_executions WHERE id = ?1", [id], |row| {
        row.get(0)
    })
    .unwrap()
}

fn count(fx: &Fx, sql: &str, id: &str) -> i64 {
    fx.db.connect().unwrap().query_row(sql, [id], |row| row.get(0)).unwrap()
}

/// The decision is carried out in full: the edge is gone, the run that stood in
/// the way left the queue with a recorded cause, the conflict work has a run to
/// dispatch, the other revision waits its turn, and nothing is asked.
fn assert_rebase_goes_first(fx: &Fx, board: &Reorder, asked_of: &str) {
    assert!(fx.db.gating_prereqs_for(&board.conflict_work).unwrap().is_empty());
    assert_eq!(fx.task(&board.conflict_work).status, TaskStatus::Todo);
    assert_eq!(
        count(
            fx,
            "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1 AND status = 'ready'
             AND kind = 'revision_implementation'",
            &board.conflict_work
        ),
        1,
        "the conflict work is dispatched"
    );
    assert_eq!(execution_status(fx, &board.occupancy_run), "abandoned");
    assert_eq!(
        count(
            fx,
            "SELECT COUNT(*) FROM task_status_audit WHERE execution_id = ?1
             AND reason_code = 'owner_answer_dropped_dependency'",
            &board.occupancy_run
        ),
        1,
        "the withdrawn run records why"
    );
    // The other revision is not lost: it waits for the conflict work.
    assert_eq!(
        fx.db.gating_prereqs_for(&board.occupancy).unwrap(),
        vec![board.conflict_work.clone()]
    );
    let occupancy = fx.task(&board.occupancy);
    assert_eq!(occupancy.status, TaskStatus::Blocked);
    assert_eq!(occupancy.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(
        count(
            fx,
            "SELECT COUNT(*) FROM operator_questions WHERE work_item_id = ?1 AND status = 'open'",
            asked_of
        ),
        0,
        "the owner is not asked again"
    );
}

#[test]
fn dropping_a_dependency_withdraws_the_waiting_run_in_its_way_and_dispatches_the_conflict_work() {
    let fx = fx();
    let board = reorder(&fx, ExecutionStatus::Ready);
    let run = fx.run(&board.item, FINGERPRINT, "S13_revision_chain");
    let asked = done(
        &fx,
        &run,
        drop_or_wait(Some((&board.conflict_work, &board.occupancy))),
        "ask",
    );
    assert_eq!(
        asked.proposal.state,
        ProposalState::Applied,
        "{:?}",
        asked.proposal.decision_reason
    );
    fx.db.finish_progression_declared(&run).unwrap();

    answer(
        &fx,
        &board.item,
        OperatorAnswer::MultipleChoice {
            value: DROP_CHOICES[0].into(),
        },
    )
    .expect("the answer is applied");

    assert_rebase_goes_first(&fx, &board, &board.item);
    let description = fx.task(&board.item).description;
    assert!(description.contains("now waits on"), "{description}");
}

/// An answer that binds no change decides nothing the engine can carry out, so
/// it never lends the next run the owner's authority: the run's own `undepend`
/// keeps its normal refusal and a new question is still allowed.
#[test]
fn an_unbound_answer_does_not_let_a_run_reorder_dependencies() {
    for (who, choice) in [
        (boss_protocol::LAST_STATUS_ACTOR_HUMAN, DROP_CHOICES[0]),
        (boss_protocol::LAST_STATUS_ACTOR_HUMAN, DROP_CHOICES[1]),
        (boss_protocol::LAST_STATUS_ACTOR_BOSS, DROP_CHOICES[0]),
        (boss_protocol::LAST_STATUS_ACTOR_BOSS, DROP_CHOICES[1]),
    ] {
        let fx = fx();
        let board = reorder(&fx, ExecutionStatus::WaitingDependency);
        let asking = fx.run(&board.conflict_work, FINGERPRINT, "S4_dependency");
        let asked = done(&fx, &asking, drop_or_wait(None), "ask");
        assert_eq!(asked.proposal.state, ProposalState::Applied);
        fx.db.finish_progression_declared(&asking).unwrap();
        fx.db
            .answer_operator_question_from(
                &board.conflict_work,
                OperatorAnswer::MultipleChoice { value: choice.into() },
                &fx.checker,
                who,
                None,
                false,
            )
            .expect("the answer is recorded");

        let next = fx.run(&board.conflict_work, FINGERPRINT, "S4_dependency");
        let refused = fx.refused(&next, ProposalKind::Undepend, json!({"on": board.occupancy}));
        assert!(refused.contains("live or pending work"), "{choice}: {refused}");
        let again = done(
            &fx,
            &next,
            drop_or_wait(Some((&board.conflict_work, &board.occupancy))),
            "ask-again",
        );
        assert_eq!(
            again.proposal.state,
            ProposalState::Applied,
            "{choice}: {:?}",
            again.proposal.decision_reason
        );
        assert_eq!(
            fx.db.gating_prereqs_for(&board.conflict_work).unwrap(),
            vec![board.occupancy.clone()]
        );
    }
}

/// A coordinator's answer is recorded under the coordinator, not as the owner.
#[test]
fn the_answer_records_who_gave_it() {
    let fx = fx();
    let board = reorder(&fx, ExecutionStatus::WaitingDependency);
    let asking = fx.run(&board.conflict_work, FINGERPRINT, "S4_dependency");
    done(&fx, &asking, drop_or_wait(None), "ask");
    fx.db.finish_progression_declared(&asking).unwrap();
    fx.db
        .answer_operator_question_from(
            &board.conflict_work,
            OperatorAnswer::MultipleChoice {
                value: DROP_CHOICES[1].into(),
            },
            &fx.checker,
            boss_protocol::LAST_STATUS_ACTOR_BOSS,
            None,
            false,
        )
        .expect("the answer is recorded");
    assert_eq!(
        fx.db.list_operator_questions(&board.conflict_work).unwrap()[0]
            .answered_by
            .as_deref(),
        Some(boss_protocol::LAST_STATUS_ACTOR_BOSS)
    );
}

/// A worker already on the other revision is not stopped and the owner is not
/// asked to wait for it: the dependency goes, the conflict work gets its run,
/// and one-writer-per-pull-request dispatch starts it when the worker stops.
#[test]
fn a_worker_on_the_other_revision_is_left_to_finish_and_nothing_is_asked() {
    let fx = fx();
    let board = reorder(&fx, ExecutionStatus::Running);
    fx.sql(&format!(
        "UPDATE tasks SET status = 'active' WHERE id = '{}'",
        board.occupancy
    ));
    let run = fx.run(&board.item, FINGERPRINT, "S13_revision_chain");
    let asked = done(
        &fx,
        &run,
        drop_or_wait(Some((&board.conflict_work, &board.occupancy))),
        "ask",
    );
    assert_eq!(
        asked.proposal.state,
        ProposalState::Applied,
        "{:?}",
        asked.proposal.decision_reason
    );
    fx.db.finish_progression_declared(&run).unwrap();

    answer(
        &fx,
        &board.item,
        OperatorAnswer::MultipleChoice {
            value: DROP_CHOICES[0].into(),
        },
    )
    .expect("the answer is applied");

    let conn = fx.db.connect().unwrap();
    assert!(
        crate::work_dependencies::query_edge(&conn, &board.conflict_work, &board.occupancy, "blocks")
            .unwrap()
            .is_none()
    );
    drop(conn);
    assert_eq!(execution_status(&fx, &board.occupancy_run), "running");
    assert_eq!(fx.task(&board.occupancy).status, TaskStatus::Active);
    assert_eq!(
        count(
            &fx,
            "SELECT COUNT(*) FROM operator_questions WHERE work_item_id = ?1 AND status = 'open'",
            &board.item
        ),
        0
    );
    let description = fx.task(&board.item).description;
    assert!(description.contains("is left to finish"), "{description}");
}

/// A yes/no question under criterion 1 whose answers carry the given changes.
fn bound(actions: serde_json::Value) -> serde_json::Value {
    json!({
        "outcome": "blocked", "summary": "The owner decides what happens to the pull request", "criterion": "1",
        "question": {"text": "Should the engine act on this pull request now?",
                     "answer_type": {"kind": "yes_no"}, "explanation": EXPLANATION},
        "answer_actions": actions,
    })
}

fn live_worker(fx: &Fx, item: &str) -> String {
    fx.db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(item)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap()
        .id
}

#[test]
fn the_owners_answer_sets_a_priority_including_critical() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(
        &fx,
        &stuck,
        bound(
            json!([{"answer": "yes", "action": {"kind": "set_priority", "item": stuck.item, "priority": "critical"}}]),
        ),
    );

    let outcome = answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).expect("applied");

    let item = fx.task(&stuck.item);
    assert_eq!(item.priority, "critical");
    assert_eq!(fx.actor(&stuck.item), "human");
    assert!(item.description.contains("set the priority"), "{}", item.description);
    assert!(outcome.touched_work_item_ids.contains(&stuck.item));
}

#[test]
fn a_priority_that_is_not_one_is_refused_when_the_question_is_asked() {
    let fx = fx();
    let stuck = stuck(&fx);
    let run = fx.run(&stuck.item, FINGERPRINT, "S13_revision_chain");
    let reason = rejection(
        &fx,
        &run,
        bound(json!([{"answer": "yes", "action": {"kind": "set_priority", "item": stuck.item, "priority": "urgent"}}])),
        "bad-priority",
    );
    assert!(reason.contains("urgent"), "{reason}");
}

#[test]
fn a_priority_target_that_is_gone_refuses_the_answer_and_leaves_the_question_open() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(
        &fx,
        &stuck,
        bound(json!([{"answer": "yes", "action": {"kind": "set_priority", "item": stuck.ci_fix, "priority": "high"}}])),
    );
    let ci_fix = stuck.ci_fix.clone();
    fx.sql(&format!(
        "UPDATE tasks SET status = 'archived', deleted_at = 'now' WHERE id = '{ci_fix}'"
    ));

    let error = answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).unwrap_err();

    assert!(matches!(
        error.downcast_ref::<OperatorQuestionError>(),
        Some(OperatorQuestionError::ValidationFailed { .. })
    ));
    assert_eq!(
        fx.db.list_operator_questions(&stuck.item).unwrap()[0].status,
        OperatorQuestionStatus::Open
    );
}

#[test]
fn a_coordinator_cannot_raise_priority_through_an_answer() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(
        &fx,
        &stuck,
        bound(
            json!([{"answer": "yes", "action": {"kind": "set_priority", "item": stuck.item, "priority": "critical"}}]),
        ),
    );
    let before = fx.task(&stuck.item).priority;

    let error = fx
        .db
        .answer_operator_question_from(
            &stuck.item,
            OperatorAnswer::YesNo { value: true },
            &fx.checker,
            boss_protocol::LAST_STATUS_ACTOR_BOSS,
            None,
            false,
        )
        .unwrap_err();

    assert!(error.downcast_ref::<OperatorQuestionError>().is_some(), "{error:#}");
    assert_eq!(fx.task(&stuck.item).priority, before);
    assert_eq!(
        fx.db.list_operator_questions(&stuck.item).unwrap()[0].status,
        OperatorQuestionStatus::Open
    );
}

#[test]
fn the_owners_answer_stops_the_worker_and_names_the_run_to_tear_down() {
    let fx = fx();
    let stuck = stuck(&fx);
    let worker = live_worker(&fx, &stuck.ci_fix);
    ask(
        &fx,
        &stuck,
        bound(json!([{"answer": "yes", "action": {"kind": "stop_worker", "item": stuck.ci_fix}}])),
    );

    let outcome = answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).expect("applied");

    assert_eq!(execution_status(&fx, &worker), "cancelled");
    assert_eq!(outcome.stopped_execution_ids, vec![worker]);
    assert!(outcome.touched_work_item_ids.contains(&stuck.ci_fix));
    assert!(fx.task(&stuck.item).description.contains("stopped the worker"));
}

#[test]
fn a_worker_that_finished_before_the_answer_is_not_an_error_and_names_nothing_to_tear_down() {
    let fx = fx();
    let stuck = stuck(&fx);
    let worker = live_worker(&fx, &stuck.ci_fix);
    ask(
        &fx,
        &stuck,
        bound(json!([{"answer": "yes", "action": {"kind": "stop_worker", "item": stuck.ci_fix}}])),
    );
    fx.sql(&format!(
        "UPDATE work_executions SET status = 'completed' WHERE id = '{worker}'"
    ));

    let outcome = answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).expect("applied");

    assert!(outcome.stopped_execution_ids.is_empty());
    assert!(fx.task(&stuck.item).description.contains("nothing was left to change"));
}

#[test]
fn the_owners_answer_records_a_merge_request_for_the_items_pull_request() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(
        &fx,
        &stuck,
        bound(json!([{"answer": "yes", "action": {"kind": "merge", "item": stuck.item}}])),
    );
    let pr_url = fx.task(&stuck.item).pr_url.unwrap();
    assert!(fx.db.active_merge_intent(&stuck.item, &pr_url).unwrap().is_none());

    answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).expect("applied");

    assert!(fx.db.active_merge_intent(&stuck.item, &pr_url).unwrap().is_some());
    assert!(fx.task(&stuck.item).description.contains("merge"));
}

#[test]
fn a_merge_request_for_an_item_that_left_review_refuses_the_answer() {
    let fx = fx();
    let stuck = stuck(&fx);
    ask(
        &fx,
        &stuck,
        bound(json!([{"answer": "yes", "action": {"kind": "merge", "item": stuck.item}}])),
    );
    let item = stuck.item.clone();
    fx.sql(&format!("UPDATE tasks SET status = 'todo' WHERE id = '{item}'"));
    let pr_url = fx.task(&stuck.item).pr_url.unwrap();

    let error = answer(&fx, &stuck.item, OperatorAnswer::YesNo { value: true }).unwrap_err();

    assert!(error.downcast_ref::<OperatorQuestionError>().is_some(), "{error:#}");
    assert!(fx.db.active_merge_intent(&stuck.item, &pr_url).unwrap().is_none());
}

#[test]
fn a_change_outside_the_neighbourhood_is_refused_for_the_new_actions_too() {
    let fx = fx();
    let stuck = stuck(&fx);
    let stranger = fx.chore("Unrelated");
    let run = fx.run(&stuck.item, FINGERPRINT, "S13_revision_chain");
    for (n, action) in [
        json!({"kind": "set_priority", "item": stranger, "priority": "high"}),
        json!({"kind": "stop_worker", "item": stranger}),
        json!({"kind": "merge", "item": stranger}),
    ]
    .into_iter()
    .enumerate()
    {
        let reason = rejection(
            &fx,
            &run,
            bound(json!([{"answer": "yes", "action": action}])),
            &format!("stranger-{n}"),
        );
        assert!(reason.contains(&stranger), "{reason}");
    }
}

#[test]
fn answering_resume_disposition_on_progression_action_question_restores_autostart_and_mints_ready_execution() {
    for (criterion, resume_label) in [
        ("1", "Resume after fixing checkleft"),
        ("2", "Retry pushing the branch"),
    ] {
        let fx = fx();
        let root = fx.pr_item("Parent PR", "success");
        let rev = fx
            .db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root)
                    .description("Address review feedback")
                    .build(),
                &fx.checker,
            )
            .unwrap();
        // Simulate first worker start consuming single-shot autostart and failing.
        fx.sql(&format!(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = '{}';
             UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = '{}'",
            rev.id, rev.id
        ));
        assert!(!fx.task(&rev.id).autostart);

        let prog = fx.run(&rev.id, FINGERPRINT, "S13_revision_chain");
        let asked = done(
            &fx,
            &prog,
            json!({
                "outcome": "blocked",
                "summary": "Waiting on external repair before retrying",
                "criterion": criterion,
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
            }),
            "ask-resume",
        );
        assert_eq!(
            asked.proposal.state,
            ProposalState::Applied,
            "{criterion}: {:?}",
            asked.proposal.decision_reason
        );
        fx.db.finish_progression_declared(&prog).unwrap();
        assert!(!fx.task(&rev.id).autostart);

        let outcome = answer(
            &fx,
            &rev.id,
            OperatorAnswer::MultipleChoice {
                value: resume_label.into(),
            },
        )
        .expect("resume answer succeeds");

        assert!(
            outcome.minted_execution,
            "{criterion}: resume must mint a ready execution"
        );
        let updated = fx.task(&rev.id);
        assert_eq!(updated.status, TaskStatus::Todo, "{criterion}");
        assert!(updated.blocked_reason.is_none(), "{criterion}");
        assert!(updated.autostart, "{criterion}: resume must restore autostart = true");
        assert!(updated.description.contains(resume_label), "{criterion}");

        let ready: Vec<_> = fx
            .db
            .list_executions(Some(&rev.id))
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == ExecutionKind::RevisionImplementation && e.status == ExecutionStatus::Ready)
            .collect();
        assert_eq!(ready.len(), 1, "{criterion}: expected one Ready revision execution");
        assert_eq!(
            fx.db.claim_execution_for_dispatch(&ready[0].id).unwrap(),
            DispatchClaimOutcome::Won,
            "{criterion}: minted execution must be immediately claimable"
        );
    }
}

#[test]
fn choosing_wait_resume_option_on_multi_resume_card_does_not_launch_worker_or_enable_autostart() {
    let fx = fx();
    let root = fx.pr_item("Parent PR", "success");
    let rev = fx
        .db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&root)
                .description("Address review feedback")
                .build(),
            &fx.checker,
        )
        .unwrap();
    fx.sql(&format!(
        "UPDATE work_executions SET status = 'failed' WHERE work_item_id = '{}';
         UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = '{}'",
        rev.id, rev.id
    ));

    let prog = fx.run(&rev.id, FINGERPRINT, "S13_revision_chain");
    let asked = done(
        &fx,
        &prog,
        json!({
            "outcome": "blocked",
            "summary": "Waiting on upstream fix before retrying",
            "criterion": "1",
            "question": {
                "text": "Upstream is still broken. What should happen next?",
                "answer_type": {
                    "kind": "multiple_choice",
                    "choices": ["Resume now", "Wait for upstream", "Park this item"],
                    "options": [
                        {"label": "Resume now", "disposition": "resume"},
                        {"label": "Wait for upstream", "disposition": "resume"},
                        {"label": "Park this item", "disposition": "park"}
                    ]
                },
                "explanation": "Context:\nThe revision hit an upstream failure.\nRecommendation:\nWait for upstream."
            }
        }),
        "ask-multi-resume",
    );
    assert_eq!(
        asked.proposal.state,
        ProposalState::Applied,
        "{:?}",
        asked.proposal.decision_reason
    );
    fx.db.finish_progression_declared(&prog).unwrap();

    let outcome = answer(
        &fx,
        &rev.id,
        OperatorAnswer::MultipleChoice {
            value: "Wait for upstream".into(),
        },
    )
    .expect("wait answer succeeds");

    assert!(
        !outcome.minted_execution,
        "choosing a wait alternative on a multi-resume card must not mint an execution"
    );
    let updated = fx.task(&rev.id);
    assert!(!updated.autostart, "autostart must remain unchanged (false)");
    assert_eq!(updated.status, TaskStatus::Blocked);
    assert_eq!(updated.blocked_reason.as_deref(), Some("worker_failed"));
    assert!(
        fx.db
            .list_executions(Some(&rev.id))
            .unwrap()
            .into_iter()
            .all(|e| e.kind != ExecutionKind::RevisionImplementation || e.status.is_terminal()),
        "no new live revision execution may be minted"
    );
}

#[test]
fn criterion_3_policy_card_with_park_option_keeps_restore_to_progression_on_resume() {
    let fx = fx();
    let root = fx.pr_item("Parent PR", "success");
    let rev = fx
        .db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&root)
                .description("Address review feedback")
                .build(),
            &fx.checker,
        )
        .unwrap();
    fx.sql(&format!(
        "UPDATE work_executions SET status = 'failed' WHERE work_item_id = '{}';
         UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = '{}'",
        rev.id, rev.id
    ));

    let prog = fx.run(&rev.id, FINGERPRINT, "S13_revision_chain");
    let asked = done(
        &fx,
        &prog,
        json!({
            "outcome": "blocked",
            "summary": "Policy decision required",
            "criterion": "3",
            "question": {
                "text": "Should we keep the strict check or park this item?",
                "answer_type": {
                    "kind": "multiple_choice",
                    "choices": ["Keep the strict check", "Park this item"],
                    "options": [
                        {"label": "Keep the strict check", "disposition": "resume"},
                        {"label": "Park this item", "disposition": "park"}
                    ]
                },
                "explanation": "Context:\nPolicy choice.\nRecommendation:\nKeep the strict check."
            }
        }),
        "ask-criterion-3",
    );
    assert_eq!(
        asked.proposal.state,
        ProposalState::Applied,
        "{:?}",
        asked.proposal.decision_reason
    );
    fx.db.finish_progression_declared(&prog).unwrap();

    let outcome = answer(
        &fx,
        &rev.id,
        OperatorAnswer::MultipleChoice {
            value: "Keep the strict check".into(),
        },
    )
    .expect("policy answer succeeds");

    assert!(
        !outcome.minted_execution,
        "Criterion 3 policy card must restore to progression rather than minting a worker"
    );
    let updated = fx.task(&rev.id);
    assert!(!updated.autostart, "autostart must remain unchanged (false)");
    assert_eq!(updated.status, TaskStatus::Blocked);
}

#[test]
fn coordinator_cli_resume_answer_starts_failed_revision_and_preserves_worker_workspace() {
    let fx = fx();
    let root = fx.pr_item("Parent PR", "success");
    let rev = fx
        .db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&root)
                .description("Address review feedback")
                .build(),
            &fx.checker,
        )
        .unwrap();
    let initial_exec = fx.db.list_executions(Some(&rev.id)).unwrap().pop().unwrap().id;
    fx.sql(&format!(
        "UPDATE work_executions
         SET status = 'failed', run_done_outcome = 'blocked', preferred_workspace_id = 'ws-preserved'
         WHERE id = '{initial_exec}';
         UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = '{}'",
        rev.id
    ));

    let prog = fx.run(&rev.id, FINGERPRINT, "S7_worker_failed");
    let asked = done(
        &fx,
        &prog,
        json!({
            "outcome": "blocked",
            "summary": "Waiting on tool repair before retrying",
            "criterion": "1",
            "question": {
                "text": "Restore the checkleft tool or park?",
                "answer_type": {
                    "kind": "multiple_choice",
                    "choices": ["Tool restored; resume publication", "Park this item"],
                    "options": [
                        {"label": "Tool restored; resume publication", "disposition": "resume"},
                        {"label": "Park this item", "disposition": "park"}
                    ]
                },
                "explanation": "Context:\nCheckleft failed during push.\nRecommendation:\nTool restored; resume publication."
            }
        }),
        "ask-boss-resume",
    );
    assert_eq!(asked.proposal.state, ProposalState::Applied);
    fx.db.finish_progression_declared(&prog).unwrap();

    let outcome = fx
        .db
        .answer_operator_question_from(
            &rev.id,
            OperatorAnswer::MultipleChoice {
                value: "Tool restored; resume publication".into(),
            },
            &fx.checker,
            boss_protocol::LAST_STATUS_ACTOR_BOSS,
            Some("rpc:answer"),
            false,
        )
        .expect("coordinator resume answer succeeds");

    assert!(
        outcome.minted_execution,
        "coordinator CLI resume must mint a ready execution"
    );
    let updated = fx.task(&rev.id);
    assert_eq!(updated.status, TaskStatus::Todo);
    assert!(updated.blocked_reason.is_none());
    assert!(updated.autostart);
    assert!(updated.description.contains("Tool restored; resume publication"));

    let ready: Vec<_> = fx
        .db
        .list_executions(Some(&rev.id))
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == ExecutionKind::RevisionImplementation && e.status == ExecutionStatus::Ready)
        .collect();
    assert_eq!(ready.len(), 1);
    assert_eq!(
        ready[0].preferred_workspace_id.as_deref(),
        Some("ws-preserved"),
        "resumed revision must keep the failed worker's preserved workspace across the progression run"
    );
    assert!(ready[0].allow_dirty);
}

#[test]
fn resume_answer_while_prerequisite_unfinished_waits_and_promotes_even_with_retired_attempt() {
    for actor in [
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        boss_protocol::LAST_STATUS_ACTOR_BOSS,
    ] {
        let fx = fx();
        let root = fx.pr_item("Parent PR", "fail");
        let prereq = fx.chore("Prerequisite repair");
        let rev = fx
            .db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root)
                    .description("Address CI failure")
                    .build(),
                &fx.checker,
            )
            .unwrap();
        let attempt = fx
            .db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: fx.product.clone(),
                work_item_id: root.clone(),
                pr_url: fx.task(&root).pr_url.unwrap(),
                pr_number: 100,
                head_branch: "feature".into(),
                head_sha_at_trigger: "head-1".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap()
            .id;
        fx.sql(&format!(
            "UPDATE tasks SET created_via = 'ci-fix:{attempt}' WHERE id = '{rev}';
             UPDATE ci_remediations SET revision_task_id = '{rev}', status = 'failed', failure_reason = 'tool missing' WHERE id = '{attempt}';
             UPDATE work_executions SET status = 'failed', run_done_outcome = 'blocked' WHERE work_item_id = '{rev}';
             UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = '{rev}';
             INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES ('{rev}', '{prereq}', 'blocks', '1')",
            rev = rev.id
        ));

        let prog = fx.run(&rev.id, FINGERPRINT, "S7_worker_failed");
        let asked = done(
            &fx,
            &prog,
            json!({
                "outcome": "blocked",
                "summary": "Waiting on tool repair before retrying",
                "criterion": "1",
                "question": {
                    "text": "Restore the checkleft tool or park?",
                    "answer_type": {
                        "kind": "multiple_choice",
                        "choices": ["Resume and retry pushing PR", "Park this item"],
                        "options": [
                            {"label": "Resume and retry pushing PR", "disposition": "resume"},
                            {"label": "Park this item", "disposition": "park"}
                        ]
                    },
                    "explanation": "Context:\nCheckleft failed locally.\nRecommendation:\nResume and retry pushing PR."
                }
            }),
            "ask-gated-resume",
        );
        assert_eq!(asked.proposal.state, ProposalState::Applied);
        fx.db.finish_progression_declared(&prog).unwrap();

        let outcome = fx
            .db
            .answer_operator_question_from(
                &rev.id,
                OperatorAnswer::MultipleChoice {
                    value: "Resume and retry pushing PR".into(),
                },
                &fx.checker,
                actor,
                None,
                false,
            )
            .expect("gated resume must succeed rather than failing");

        assert!(
            !outcome.minted_execution,
            "{actor}: gated item waits instead of minting ready"
        );
        let waiting_task = fx.task(&rev.id);
        assert_eq!(waiting_task.status, TaskStatus::Blocked, "{actor}");
        assert_eq!(waiting_task.blocked_reason.as_deref(), Some("dependency"), "{actor}");
        assert_eq!(
            waiting_task.blocked_detail.as_deref(),
            Some("Answered · waits for Prerequisite repair"),
            "{actor}"
        );
        assert!(waiting_task.autostart, "{actor}");
        assert_eq!(attempt_row(&fx, &attempt).status, "pending", "{actor}");

        let waiting_execs: Vec<_> = fx
            .db
            .list_executions(Some(&rev.id))
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == ExecutionKind::RevisionImplementation && !e.status.is_terminal())
            .collect();
        assert_eq!(
            waiting_execs.len(),
            1,
            "{actor}: must queue a waiting_dependency continuation"
        );
        assert_eq!(waiting_execs[0].status, ExecutionStatus::WaitingDependency, "{actor}");

        // Completing the prerequisite unblocks the revision and promotes its execution to Ready.
        fx.db
            .update_work_item(
                &prereq,
                WorkItemPatch {
                    status: Some("done".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let released = fx.task(&rev.id);
        assert_eq!(released.status, TaskStatus::Todo, "{actor}");
        assert!(released.blocked_reason.is_none(), "{actor}");
        let promoted = fx.db.get_execution(&waiting_execs[0].id).unwrap();
        assert_eq!(promoted.status, ExecutionStatus::Ready, "{actor}");
    }
}

#[test]
fn owner_park_answer_on_progression_question_parks_and_unpark_resumes() {
    for gated in [false, true] {
        let fx = fx();
        let root = fx.pr_item("Parent PR", "success");
        let prereq = gated.then(|| fx.chore("Upstream gate"));
        let rev = fx
            .db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root)
                    .description("Address review feedback")
                    .build(),
                &fx.checker,
            )
            .unwrap();
        fx.sql(&format!(
            "UPDATE work_executions SET status = 'failed', run_done_outcome = 'blocked' WHERE work_item_id = '{rev}';
             UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = '{rev}'",
            rev = rev.id
        ));
        if let Some(prereq_id) = &prereq {
            fx.sql(&format!(
                "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
                 VALUES ('{}', '{prereq_id}', 'blocks', '1')",
                rev.id
            ));
        }

        let prog = fx.run(&rev.id, FINGERPRINT, "S7_worker_failed");
        let asked = done(
            &fx,
            &prog,
            json!({
                "outcome": "blocked",
                "summary": "Waiting on tool repair before retrying",
                "criterion": "1",
                "question": {
                    "text": "Restore the checkleft tool or park?",
                    "answer_type": {
                        "kind": "multiple_choice",
                        "choices": ["Resume after fixing checkleft", "Park this item"],
                        "options": [
                            {"label": "Resume after fixing checkleft", "disposition": "resume"},
                            {"label": "Park this item", "disposition": "park"}
                        ]
                    },
                    "explanation": "Context:\nCheckleft failed locally.\nRecommendation:\nPark this item."
                }
            }),
            "ask-park",
        );
        assert_eq!(asked.proposal.state, ProposalState::Applied);
        fx.db.finish_progression_declared(&prog).unwrap();

        let outcome = answer(
            &fx,
            &rev.id,
            OperatorAnswer::MultipleChoice {
                value: "Park this item".into(),
            },
        )
        .expect("park answer succeeds");
        assert!(!outcome.minted_execution);
        assert!(fx.db.is_parked(&root).unwrap(), "gated={gated}");
        assert!(fx.db.is_parked(&rev.id).unwrap(), "gated={gated}");

        let parked_rev = fx.task(&rev.id);
        assert!(
            parked_rev.autostart,
            "gated={gated}: park must restore autostart for later unpark"
        );
        assert!(parked_rev.description.contains("Park this item"));
        if gated {
            assert_eq!(parked_rev.status, TaskStatus::Blocked);
            assert_eq!(parked_rev.blocked_reason.as_deref(), Some("dependency"));
        } else {
            assert_eq!(parked_rev.status, TaskStatus::Todo);
            assert!(parked_rev.blocked_reason.is_none());
        }
        assert!(
            fx.db
                .list_executions(Some(&rev.id))
                .unwrap()
                .into_iter()
                .all(|e| e.status.is_terminal()),
            "nothing stays queued while parked (gated={gated})"
        );

        // Unparking releases the chain and reconciles a single continuation.
        fx.db.park_work_item_as_actor(&root, false, None, "human").unwrap();
        fx.db.reconcile_item_execution(&rev.id).unwrap();
        let active_continuations: Vec<_> = fx
            .db
            .list_executions(Some(&rev.id))
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == ExecutionKind::RevisionImplementation && !e.status.is_terminal())
            .collect();
        assert_eq!(active_continuations.len(), 1, "gated={gated}");
        assert_eq!(
            active_continuations[0].status,
            if gated {
                ExecutionStatus::WaitingDependency
            } else {
                ExecutionStatus::Ready
            },
            "gated={gated}"
        );
    }
}
