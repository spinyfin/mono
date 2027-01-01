use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{
    create_active_chore, create_execution_started_now, create_product, open_db, request_manual_execution,
};
use boss_protocol::{
    CandidateRejectReason, CandidateReviewVerdict as Verdict, FrontendRequest, GatekeeperEventState,
    GatekeeperResolution, GatekeeperTriggerKind, OperatorAnswerType, OperatorQuestion, ProposalKind, WorkItemPatch,
};
use rusqlite::params;

const RAISE_EXPLANATION: &str = "Context:\nKeep this later work in the candidate tray, or drop it.\nYes:\nKeep the candidate.\nNo:\nReject the candidate.\nRecommendation:\nI recommend Yes because the work is still coherent.";

fn flags() -> ProposalApplyFlags {
    ProposalApplyFlags {
        background_coordinator: true,
        ..ProposalApplyFlags::default()
    }
}

fn payload(name: &str, description: &str, rationale: &str) -> String {
    serde_json::json!({
        "category": "later",
        "summary": format!("{name}: {description}"),
        "reason": rationale,
    })
    .to_string()
}

fn submit(
    db: &WorkDb,
    origin: &str,
    execution: &str,
    key: &str,
    body: &str,
    apply: ProposalApplyFlags,
) -> SubmitWorkerProposalOutcome {
    // Generic tray decisions concern work left over after its origin finished.
    // Unfinished-origin disposition rules have dedicated coverage below.
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "merge",
        "engine",
        "UPDATE tasks SET status = 'done' WHERE id = ?1",
        [origin],
    )
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: execution,
            work_item_id: origin,
            kind: ProposalKind::DeferredScope,
            payload_json: body,
            idempotency_key: key,
        },
        apply,
    )
    .unwrap()
    .unwrap()
}

fn parser_body() -> String {
    payload(
        "Repair widget parser",
        "Widget parser drops the final record",
        "Reproduced a dropped record",
    )
}

fn noise_body() -> String {
    payload(
        "Trim log noise",
        "Drop redundant traces",
        "Noise hides the real failure",
    )
}

fn fixture() -> (tempfile::TempDir, WorkDb, String, String, String) {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let execution = create_execution_started_now(&db, &origin);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/91' WHERE id = ?1",
            [&origin],
        )
        .unwrap();
    let outcome = submit(&db, &origin, &execution, "followup-1", &parser_body(), flags());
    let candidate_id = outcome.proposal.applied_ref.clone().expect("stored candidate");
    (dir, db, origin, candidate_id, product)
}

// Existing ordinary candidates remain owner-decidable even though their intake
// and automatic retry sweep are retired. Keep active-origin coverage for them.
fn historical_fixture() -> (tempfile::TempDir, WorkDb, String, String, String) {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let execution = create_execution_started_now(&db, &origin);
    let intake = crate::CandidateIntake::builder()
        .source_key("historical-followup")
        .work_item_id(&origin)
        .name("Repair widget parser")
        .description("Widget parser drops the final record")
        .rationale("Reproduced a dropped record")
        .build();
    let crate::CandidateIntakeOutcome::Created(id) = db
        .intake_candidate_with_review(&intake, true, Some(&execution))
        .unwrap()
    else {
        panic!("expected a historical candidate");
    };
    (dir, db, origin, id, product)
}

fn claim(db: &WorkDb, origin: &str) -> GatekeeperBinding {
    let event = db.get_active_gatekeeper_event_for_item(origin).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("reviewer"))
        .unwrap()
        .unwrap();
    GatekeeperBinding {
        event_id: event.id,
        spawn_token: "reviewer".into(),
    }
}

fn candidate(db: &WorkDb, id: &str) -> CandidateTask {
    db.get_candidate(id).unwrap().unwrap()
}

fn task_count(db: &WorkDb, product: &str) -> usize {
    db.list_tasks(product, None, None, false).unwrap().len()
}

fn raise_resolution() -> GatekeeperResolution {
    GatekeeperResolution::CandidateReview {
        verdict: Verdict::Raise,
        reason: None,
        question: Some(Box::new(OperatorQuestion {
            text: "Keep the parser repair in the later-work tray?".into(),
            explanation: RAISE_EXPLANATION.into(),
            answer_type: OperatorAnswerType::YesNo,
        })),
    }
}

#[test]
fn candidate_owner_decision_withdraws_raise_and_stale_reviewer_cannot_overwrite_it() {
    for accept in [false, true] {
        let (_dir, db, origin, id, _product) = fixture();
        let binding = claim(&db, &origin);
        db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
            .unwrap();
        let question = db.list_operator_questions(&origin).unwrap().remove(0);
        if accept {
            db.accept_candidate(&id, "human", true).unwrap();
        } else {
            db.reject_candidate(&id, None).unwrap();
        }
        let stored = db.list_operator_questions(&question.question.id).unwrap().remove(0);
        assert_eq!(stored.status, boss_protocol::OperatorQuestionStatus::Withdrawn);
        assert_eq!(
            stored.withdrawn_reason.as_deref(),
            Some(if accept {
                "candidate_accepted"
            } else {
                "candidate_rejected"
            })
        );
        assert!(
            db.resolve_gatekeeper_event(
                &binding,
                "Stale review",
                GatekeeperResolution::CandidateReview {
                    verdict: Verdict::Keep,
                    reason: None,
                    question: None,
                }
            )
            .is_err()
        );
        assert_eq!(candidate(&db, &id).state, if accept { "accepted" } else { "rejected" });
        if !accept {
            let restored = db.restore_candidate(&id).unwrap();
            assert_eq!(restored.candidate.state, "unreviewed");
            assert!(restored.candidate.owner_final);
            db.set_bg_coordinator_available(true).unwrap();
            db.enqueue_deferral_origin_candidate_reviews().unwrap();
            assert!(
                db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none(),
                "owner-final restored candidate must not be re-enqueued for review"
            );
            let accepted = db.accept_candidate(&id, "human", true).unwrap();
            assert_eq!(
                candidate(&db, &id).accepted_task_id.as_deref(),
                Some(accepted.id.as_str())
            );
        }
    }
}

fn attempts(db: &WorkDb, candidate_id: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COALESCE(attempts, 0) FROM candidate_reviews WHERE candidate_id = ?1",
            [candidate_id],
            |row| row.get(0),
        )
        .unwrap_or(0)
}

fn age_out(db: &WorkDb, origin: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET resolved_at = '0' WHERE work_item_id = ?1 AND trigger_kind = 'candidate_review'",
            [origin],
        )
        .unwrap();
}

#[test]
fn intake_keep_creates_no_task_or_execution() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let before = task_count(&db, &product);
    let event = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
    assert_eq!(event.trigger_kind, GatekeeperTriggerKind::CandidateReview);
    assert!(event.original_payload_json.contains("Repair widget parser"));
    assert!(event.original_payload_json.contains(&candidate_id));
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(
        &binding,
        "Coherent later work",
        GatekeeperResolution::CandidateReview {
            verdict: Verdict::Keep,
            reason: None,
            question: None,
        },
    )
    .unwrap();
    assert_eq!(candidate(&db, &candidate_id).state, "kept");
    assert!(candidate(&db, &candidate_id).accepted_task_id.is_none());
    assert_eq!(task_count(&db, &product), before);
    assert!(db.latest_execution_for_work_item(&candidate_id).unwrap().is_none());
    let origin_task = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert!(!origin_task.description.contains("KEEP:"));
    assert_eq!(origin_task.id, origin);
}

#[test]
fn structured_candidate_review_records_the_digest_outcome() {
    let (_dir, db, origin, _candidate_id, _product) = fixture();
    let binding = claim(&db, &origin);
    let outcome = boss_protocol::GatekeeperOutcome {
        situation: "A follow-up candidate needs triage.".into(),
        decision: "Keep the candidate for a later capability.".into(),
        reason: "The work is coherent and still absent from the codebase.".into(),
        actions: vec!["Kept [the candidate](https://example.com/candidates/candidate_1).".into()],
    };
    let detail = db
        .resolve_structured_gatekeeper_event(
            &binding,
            &outcome,
            GatekeeperResolution::CandidateReview {
                verdict: Verdict::Keep,
                reason: None,
                question: None,
            },
        )
        .unwrap();
    let resolve_action = detail
        .actions
        .iter()
        .find(|action| action.action_kind == boss_protocol::GatekeeperActionKind::ResolveEvent)
        .expect("candidate review must record its resolution action");
    let audit: serde_json::Value = serde_json::from_str(&resolve_action.detail_json).unwrap();
    assert_eq!(audit["outcome"], serde_json::to_value(&outcome).unwrap());
    assert_eq!(
        detail.event.decision_summary.as_deref(),
        Some(
            "Keep the candidate for a later capability. — The work is coherent and still absent from the codebase.\n\
             Situation: A follow-up candidate needs triage.\n\
             Actions:\n\
             - Kept [the candidate](https://example.com/candidates/candidate_1)."
        )
    );
}

#[test]
fn reject_records_closed_reason_and_creates_no_task() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let before = task_count(&db, &product);
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(
        &binding,
        "Already landed on main",
        GatekeeperResolution::CandidateReview {
            verdict: Verdict::Keep,
            reason: Some(CandidateRejectReason::AlreadyDone),
            question: None,
        },
    )
    .unwrap_err();
    db.resolve_gatekeeper_event(
        &binding,
        "Already landed on main",
        GatekeeperResolution::CandidateReview {
            verdict: Verdict::Reject,
            reason: None,
            question: None,
        },
    )
    .unwrap_err();
    db.resolve_gatekeeper_event(
        &binding,
        "Already landed on main",
        GatekeeperResolution::CandidateReview {
            verdict: Verdict::Reject,
            reason: Some(CandidateRejectReason::AlreadyDone),
            question: None,
        },
    )
    .unwrap();
    let stored = candidate(&db, &candidate_id);
    assert_eq!(stored.state, "rejected");
    assert_eq!(stored.rejection_reason.as_deref(), Some("already_done"));
    assert_eq!(task_count(&db, &product), before);
    let origin_task = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert!(!origin_task.description.contains("REJECT:"));
}

#[test]
fn raise_asks_on_the_origin_without_creating_or_dispatching_work() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let before = task_count(&db, &product);
    let origin_before = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    assert!(
        db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
            .is_err()
    );
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    assert_eq!(db.list_operator_questions(&origin).unwrap().len(), 1);
    assert_eq!(task_count(&db, &product), before);
    let origin_after = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert_eq!(origin_after.status, origin_before.status);
    assert_eq!(origin_after.autostart, origin_before.autostart);
    assert_eq!(origin_after.blocked_reason, origin_before.blocked_reason);
}

#[test]
fn owner_yes_creates_task_and_owner_no_rejects_without_touching_origin_status() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let before = task_count(&db, &product);
    let origin_before = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    let question = db.list_operator_questions(&origin).unwrap().remove(0).question.id;
    db.answer_operator_question(&question, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    let accepted = candidate(&db, &candidate_id);
    assert_eq!(accepted.state, "accepted");
    assert!(accepted.owner_final);
    let task_id = accepted.accepted_task_id.expect("Raise-Yes must create a task");
    let created = query_task(&db.connect().unwrap(), &task_id).unwrap().unwrap();
    assert_eq!(created.status, boss_protocol::TaskStatus::Todo);
    assert!(!created.autostart);
    assert_eq!(task_count(&db, &product), before + 1);
    let origin_yes = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert_eq!(origin_yes.status, origin_before.status);
    assert_eq!(origin_yes.autostart, origin_before.autostart);

    let other = create_active_chore(&db, &product, "Separate origin");
    let exec = create_execution_started_now(&db, &other);
    let second = submit(&db, &other, &exec, "followup-no", &noise_body(), flags())
        .proposal
        .applied_ref
        .unwrap();
    let binding = claim(&db, &other);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    let question = db.list_operator_questions(&other).unwrap().remove(0).question.id;
    db.answer_operator_question(&question, boss_protocol::OperatorAnswer::YesNo { value: false })
        .unwrap();
    let stored = candidate(&db, &second);
    assert_eq!(stored.state, "rejected");
    assert!(stored.owner_final);
    assert_eq!(stored.rejection_reason.as_deref(), Some("owner_declined"));
    let origin_no = query_task(&db.connect().unwrap(), &other).unwrap().unwrap();
    assert_eq!(origin_no.status, origin_before.status);
    assert_eq!(task_count(&db, &product), before + 2);
}

#[test]
fn replay_merges_origins_and_refreshes_queued_payload_without_a_second_review() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let extra = create_active_chore(&db, &product, "Follow-on investigation");
    let exec = create_execution_started_now(&db, &extra);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/92' WHERE id = ?1",
            [&extra],
        )
        .unwrap();
    let merged = submit(
        &db,
        &extra,
        &exec,
        "followup-2",
        &payload(
            "Repair widget parser",
            "Widget parser drops the final record",
            "Also seen on the follow-on branch",
        ),
        flags(),
    );
    assert_eq!(merged.proposal.applied_ref.as_deref(), Some(candidate_id.as_str()));
    let events = db.list_gatekeeper_events_for_item(&origin).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].trigger_kind, GatekeeperTriggerKind::CandidateReview);
    assert!(events[0].original_payload_json.contains(&candidate_id));
    assert!(events[0].original_payload_json.contains(&origin));
    assert!(events[0].original_payload_json.contains(&extra));
    let origins = db.candidate_origins(&candidate_id).unwrap();
    assert_eq!(origins.len(), 2);
    assert_eq!(origins[0].work_item_id, origin);
    assert_eq!(origins[0].chain_root_id, origin);
    assert_eq!(
        origins[0].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/91")
    );
    assert_eq!(origins[1].work_item_id, extra);
    assert_eq!(origins[1].rationale, "Also seen on the follow-on branch");
}

#[test]
fn stale_sha_and_wrong_session_cannot_mutate_the_candidate() {
    let (_dir, db, origin, candidate_id, _product) = fixture();
    let binding = claim(&db, &origin);
    let wrong = GatekeeperBinding {
        event_id: binding.event_id.clone(),
        spawn_token: "other-session".into(),
    };
    assert!(
        db.resolve_gatekeeper_event(
            &wrong,
            "Keep",
            GatekeeperResolution::CandidateReview {
                verdict: Verdict::Keep,
                reason: None,
                question: None,
            },
        )
        .is_err()
    );
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET description = description || ' edited', updated_at = ?2 WHERE id = ?1",
            params![origin, now_string()],
        )
        .unwrap();
    assert!(
        db.resolve_gatekeeper_event(
            &binding,
            "Keep",
            GatekeeperResolution::CandidateReview {
                verdict: Verdict::Keep,
                reason: None,
                question: None,
            },
        )
        .is_err()
    );
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
}

#[test]
fn cross_candidate_binding_cannot_resolve_another_candidate() {
    let (_dir, db, origin, first, product) = fixture();
    let other = create_active_chore(&db, &product, "Other origin");
    let exec = create_execution_started_now(&db, &other);
    let second = submit(&db, &other, &exec, "followup-b", &noise_body(), flags())
        .proposal
        .applied_ref
        .unwrap();
    let event_a = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET original_payload_json = json_set(original_payload_json, '$.candidate_id', ?2) WHERE id = ?1",
            params![event_a.id, second],
        )
        .unwrap();
    let binding = claim(&db, &origin);
    assert!(
        db.resolve_gatekeeper_event(
            &binding,
            "Keep",
            GatekeeperResolution::CandidateReview {
                verdict: Verdict::Keep,
                reason: None,
                question: None,
            },
        )
        .is_err()
    );
    assert_eq!(candidate(&db, &first).state, "unreviewed");
    assert_eq!(candidate(&db, &second).state, "unreviewed");
}

#[test]
fn generic_answer_resolution_and_origin_archive_are_refused() {
    let (_dir, db, origin, candidate_id, _product) = fixture();
    let binding = claim(&db, &origin);
    assert!(
        db.resolve_gatekeeper_event(
            &binding,
            "Not a candidate verdict",
            GatekeeperResolution::Answer { answer: None },
        )
        .is_err()
    );
    assert!(
        db.apply_gatekeeper_mutation(
            &binding,
            FrontendRequest::UpdateWorkItem {
                id: origin.clone(),
                patch: Box::new(WorkItemPatch::builder().status("archived").build()),
            },
            |_| false,
        )
        .is_err()
    );
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    let origin_task = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert_ne!(origin_task.status, boss_protocol::TaskStatus::Archived);
}

#[test]
fn unavailable_and_timeout_leave_candidate_unreviewed_with_bounded_retry() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let execution = create_execution_started_now(&db, &origin);
    db.set_bg_coordinator_available(false).unwrap();
    let outcome = submit(&db, &origin, &execution, "followup-unavail", &parser_body(), flags());
    let candidate_id = outcome.proposal.applied_ref.unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none());
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    assert_eq!(attempts(&db, &candidate_id), 0);

    db.set_bg_coordinator_available(true).unwrap();
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    let first = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    assert_eq!(
        db.get_gatekeeper_event(&first.id).unwrap().unwrap().state,
        GatekeeperEventState::Passthrough
    );
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none());
    age_out(&db, &origin);
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    let retry = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
    assert_ne!(retry.id, first.id);
    assert_eq!(attempts(&db, &candidate_id), 2);

    for _ in 0..6 {
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
        age_out(&db, &origin);
        db.enqueue_deferral_origin_candidate_reviews().unwrap();
    }
    assert_eq!(attempts(&db, &candidate_id), 8);
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    age_out(&db, &origin);
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none());
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
}

#[test]
fn busy_origin_slot_does_not_burn_attempts() {
    let (_dir, db, origin, _first, _product) = fixture();
    let execution = db.latest_execution_for_work_item(&origin).unwrap().unwrap();
    let second = submit(&db, &origin, &execution.id, "followup-slot", &noise_body(), flags())
        .proposal
        .applied_ref
        .unwrap();
    assert_eq!(attempts(&db, &second), 0);
    assert_eq!(candidate(&db, &second).state, "unreviewed");
    let events = db.list_gatekeeper_events_for_item(&origin).unwrap();
    assert_eq!(events.len(), 1);
}

#[test]
fn origin_done_does_not_supersede_candidate_review() {
    let (_dir, db, origin, candidate_id, _product) = historical_fixture();
    let event = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "merge",
        "engine",
        "UPDATE tasks SET status = 'done' WHERE id = ?1",
        [&origin],
    )
    .unwrap();
    assert_eq!(
        db.get_gatekeeper_event(&event.id).unwrap().unwrap().state,
        GatekeeperEventState::Queued
    );
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
}

#[test]
fn raise_survives_origin_status_change_and_stays_answerable() {
    let (_dir, db, origin, candidate_id, _product) = fixture();
    let origin_before = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "merge",
        "engine",
        "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
        [&origin],
    )
    .unwrap();
    let questions = db.list_operator_questions(&origin).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
    let origin_task = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert!(origin_task.operator_question.is_some());
    assert_eq!(origin_task.status, boss_protocol::TaskStatus::InReview);
    db.answer_operator_question(
        &questions[0].question.id,
        boss_protocol::OperatorAnswer::YesNo { value: true },
    )
    .unwrap();
    let accepted = candidate(&db, &candidate_id);
    assert_eq!(accepted.state, "accepted");
    assert!(accepted.accepted_task_id.is_some());
    let origin_after = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert_eq!(origin_after.status, boss_protocol::TaskStatus::InReview);
    assert_eq!(origin_after.autostart, origin_before.autostart);
}

#[test]
fn raise_shares_the_origin_with_a_worker_question_in_both_orderings() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let worker_question = OperatorQuestion {
        text: "Approve expanding this change?".into(),
        explanation: RAISE_EXPLANATION.into(),
        answer_type: OperatorAnswerType::YesNo,
    };
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at, question_kind)
             VALUES ('oq_worker', ?1, ?2, 'open', ?3, 'worker')",
            params![origin, serde_json::to_string(&worker_question).unwrap(), now_string()],
        )
        .unwrap();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "gatekeeper_hold",
        "engine",
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        [&origin],
    )
    .unwrap();
    let questions = db.list_operator_questions(&origin).unwrap();
    assert_eq!(
        questions
            .iter()
            .filter(|q| q.status == boss_protocol::OperatorQuestionStatus::Open)
            .count(),
        2
    );
    db.answer_operator_question(&origin, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    let after_item = db.list_operator_questions(&origin).unwrap();
    assert!(
        after_item
            .iter()
            .any(|q| q.status == boss_protocol::OperatorQuestionStatus::Answered
                && q.question.text.contains("Approve expanding"))
    );
    assert!(
        after_item
            .iter()
            .any(|q| q.status == boss_protocol::OperatorQuestionStatus::Open
                && q.question.text.contains("parser repair"))
    );
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    let raise_id = after_item
        .iter()
        .find(|q| q.question.text.contains("parser repair"))
        .unwrap()
        .question
        .id
        .clone();
    db.answer_operator_question(&raise_id, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    let accepted = candidate(&db, &candidate_id);
    assert_eq!(accepted.state, "accepted");
    assert!(accepted.accepted_task_id.is_some());

    let other = create_active_chore(&db, &product, "Second origin");
    let exec = create_execution_started_now(&db, &other);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/93' WHERE id = ?1",
            [&other],
        )
        .unwrap();
    let second = submit(&db, &other, &exec, "followup-order", &noise_body(), flags())
        .proposal
        .applied_ref
        .unwrap();
    let binding = claim(&db, &other);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at, question_kind)
             VALUES ('oq_worker_2', ?1, ?2, 'open', ?3, 'worker')",
            params![other, serde_json::to_string(&worker_question).unwrap(), now_string()],
        )
        .unwrap();
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "gatekeeper_hold",
        "engine",
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_gatekeeper' WHERE id = ?1",
        [&other],
    )
    .unwrap();
    let open = db.list_operator_questions(&other).unwrap();
    assert!(
        open.iter()
            .any(|q| q.status == boss_protocol::OperatorQuestionStatus::Open
                && q.question.text.contains("parser repair")),
        "candidate raise must survive the origin parking for its own question"
    );
    let raise_id = open
        .iter()
        .find(|q| q.question.text.contains("parser repair"))
        .unwrap()
        .question
        .id
        .clone();
    db.answer_operator_question(&raise_id, boss_protocol::OperatorAnswer::YesNo { value: false })
        .unwrap();
    assert_eq!(candidate(&db, &second).state, "rejected");
}

#[test]
fn reviewer_timeout_leaves_candidate_unreviewed_with_bounded_retry() {
    let (_dir, db, origin, candidate_id, _product) = fixture();
    let first = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
    let created: i64 = first.created_at.parse().unwrap();
    db.promote_overdue_gatekeeper_events(created + 10_000, 180, 300)
        .unwrap();
    let timed_out = db.get_gatekeeper_event(&first.id).unwrap().unwrap();
    assert_eq!(timed_out.state, GatekeeperEventState::Passthrough);
    assert_eq!(
        timed_out.disposition,
        Some(boss_protocol::GatekeeperDisposition::PassthroughTimeout)
    );
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none());
    age_out(&db, &origin);
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    let retry = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
    assert_ne!(retry.id, first.id);
    assert_eq!(attempts(&db, &candidate_id), 2);
}

#[test]
fn merged_intake_honors_retry_cap_and_backoff() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    age_out(&db, &origin);
    for _ in 0..7 {
        db.enqueue_deferral_origin_candidate_reviews().unwrap();
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
        age_out(&db, &origin);
    }
    assert_eq!(attempts(&db, &candidate_id), 8);
    let extra = create_active_chore(&db, &product, "Follow-on investigation");
    let exec = create_execution_started_now(&db, &extra);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/94' WHERE id = ?1",
            [&extra],
        )
        .unwrap();
    let merged = submit(
        &db,
        &extra,
        &exec,
        "followup-cap",
        &payload(
            "Repair widget parser",
            "Widget parser drops the final record",
            "Also seen on the follow-on branch",
        ),
        flags(),
    );
    assert_eq!(merged.proposal.applied_ref.as_deref(), Some(candidate_id.as_str()));
    assert!(db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none());
    assert_eq!(attempts(&db, &candidate_id), 8);
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    let stalled = db
        .list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::CANDIDATE_REVIEW_STALLED_ATTENTION_KIND,
        )
        .unwrap();
    assert_eq!(stalled.len(), 1);
    assert_eq!(stalled[0].work_item_id.as_deref(), Some(origin.as_str()));
}

#[test]
fn turning_candidate_review_off_promotes_queued_events() {
    let (_dir, db, origin, candidate_id, _product) = fixture();
    let binding = claim(&db, &origin);
    let promoted = db.promote_active_candidate_review_events_unavailable().unwrap();
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].event_id, binding.event_id);
    assert_eq!(
        db.get_gatekeeper_event(&binding.event_id).unwrap().unwrap().state,
        GatekeeperEventState::Passthrough
    );
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    assert!(
        db.resolve_gatekeeper_event(
            &binding,
            "Keep",
            GatekeeperResolution::CandidateReview {
                verdict: Verdict::Keep,
                reason: None,
                question: None,
            },
        )
        .is_err()
    );
}

#[test]
fn exhausted_attempts_file_stalled_attention() {
    let (_dir, db, origin, candidate_id, _product) = fixture();
    for _ in 0..7 {
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
        age_out(&db, &origin);
        db.enqueue_deferral_origin_candidate_reviews().unwrap();
    }
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    age_out(&db, &origin);
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    assert_eq!(attempts(&db, &candidate_id), 8);
    let stalled = db
        .list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::CANDIDATE_REVIEW_STALLED_ATTENTION_KIND,
        )
        .unwrap();
    assert_eq!(stalled.len(), 1);
    assert_eq!(stalled[0].work_item_id.as_deref(), Some(origin.as_str()));
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
}

#[test]
fn ordinary_followups_use_attention_member_intake() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let execution = create_execution_started_now(&db, &origin);
    let outcome = db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &execution,
            work_item_id: &origin,
            kind: ProposalKind::FollowupTask,
            payload_json: r#"{"proposed_name":"Repair widget parser","proposed_description":"Drops final record","rationale":"Reproduced data loss"}"#,
            idempotency_key: "ordinary-followup",
        },
        ProposalApplyFlags::default(),
    ).unwrap().unwrap();
    assert!(outcome.staged_followup.is_some());
    assert!(db.list_candidates(&product).unwrap().is_empty());
    assert!(
        db.list_gatekeeper_events_for_item(&origin)
            .unwrap()
            .iter()
            .all(|event| event.trigger_kind != GatekeeperTriggerKind::CandidateReview)
    );
}

#[test]
fn raise_survives_origin_start_and_stays_answerable() {
    let (_dir, db, origin, candidate_id, _product) = historical_fixture();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    request_manual_execution(&db, &origin);
    let open = db
        .list_operator_questions(&origin)
        .unwrap()
        .into_iter()
        .filter(|q| q.status == boss_protocol::OperatorQuestionStatus::Open)
        .count();
    assert_eq!(open, 1);
    db.answer_operator_question(&origin, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    let accepted = candidate(&db, &candidate_id);
    assert_eq!(accepted.state, "accepted");
    assert!(accepted.accepted_task_id.is_some());
}

#[test]
fn origin_with_only_a_candidate_raise_stays_eligible_for_progression() {
    let (_dir, db, origin, _candidate_id, _product) = historical_fixture();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    let clauses = db.progression_clauses(&origin).unwrap().unwrap();
    assert!(clauses.eligible_item, "{clauses:?}");
}

#[test]
fn dismissed_raise_is_not_re_reviewed() {
    let (_dir, db, origin, candidate_id, _product) = historical_fixture();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    let question_id = db.list_operator_questions(&origin).unwrap()[0].question.id.clone();
    db.dismiss_operator_question_from(&question_id, None, Some("not now"), "human", None)
        .unwrap();
    let (verdict, owner): (Option<String>, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT verdict, owner_decision FROM candidate_reviews WHERE candidate_id = ?1",
            [&candidate_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(verdict.as_deref(), Some("RAISE"));
    assert_eq!(owner.as_deref(), Some("DISMISSED"));
    age_out(&db, &origin);
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none());
    assert!(
        db.list_operator_questions(&origin)
            .unwrap()
            .iter()
            .all(|q| q.status != boss_protocol::OperatorQuestionStatus::Open)
    );
}

#[test]
fn deleting_an_origin_moves_an_open_raise_to_another_live_origin() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let other = create_active_chore(&db, &product, "Follow-on investigation");
    let exec = create_execution_started_now(&db, &other);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/95' WHERE id = ?1",
            [&other],
        )
        .unwrap();
    let merged = submit(&db, &other, &exec, "followup-move", &parser_body(), flags());
    assert_eq!(merged.proposal.applied_ref.as_deref(), Some(candidate_id.as_str()));
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    db.delete_work_item(&origin).unwrap();
    let moved = db.list_operator_questions(&other).unwrap();
    assert_eq!(
        moved
            .iter()
            .filter(|q| q.status == boss_protocol::OperatorQuestionStatus::Open)
            .count(),
        1
    );
    db.answer_operator_question(&other, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    let accepted = candidate(&db, &candidate_id);
    assert_eq!(accepted.state, "accepted");
    assert!(accepted.accepted_task_id.is_some());
}

#[test]
fn deleting_the_last_origin_resets_an_open_raise() {
    let (_dir, db, origin, candidate_id, _product) = fixture();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    db.delete_work_item(&origin).unwrap();
    let (verdict, owner): (Option<String>, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT verdict, owner_decision FROM candidate_reviews WHERE candidate_id = ?1",
            [&candidate_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(verdict.is_none());
    assert!(owner.is_none());
    assert!(
        db.list_operator_questions(&origin)
            .unwrap()
            .iter()
            .all(|q| q.status != boss_protocol::OperatorQuestionStatus::Open)
    );
}

#[test]
fn review_sweep_skips_originless_unreviewed_candidates_without_starving_newer_ones() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    db.set_bg_coordinator_available(false).unwrap();

    // Create enough older candidates with deleted origins to exceed the sweep slot limit,
    // and force closure_reason = NULL as if legacy rows were left open without live origins.
    let cap = crate::gatekeeper::FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS + 2;
    for i in 0..cap {
        let origin = create_active_chore(&db, &product, &format!("Old origin {i}"));
        let exec = create_execution_started_now(&db, &origin);
        let body = payload(
            &format!("Stale candidate {i}"),
            &format!("Stale description {i}"),
            "Old rationale",
        );
        let cid = submit(&db, &origin, &exec, &format!("old-{i}"), &body, flags())
            .proposal
            .applied_ref
            .unwrap();
        db.delete_work_item(&origin).unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE candidate_tasks SET closure_reason = NULL WHERE id = ?1", [&cid])
            .unwrap();
    }

    // Newer candidate with a live origin must still be selected and enqueued by the sweep.
    let live_origin = create_active_chore(&db, &product, "Live origin");
    let live_exec = create_execution_started_now(&db, &live_origin);
    let live_cid = submit(&db, &live_origin, &live_exec, "live-1", &parser_body(), flags())
        .proposal
        .applied_ref
        .unwrap();

    db.set_bg_coordinator_available(true).unwrap();
    db.enqueue_deferral_origin_candidate_reviews().unwrap();

    let event = db
        .get_active_gatekeeper_event_for_item(&live_origin)
        .unwrap()
        .expect("live candidate must not be starved by originless candidates");
    assert_eq!(event.trigger_kind, GatekeeperTriggerKind::CandidateReview);
    assert!(event.original_payload_json.contains(&live_cid));
}

#[test]
fn restored_rejected_candidate_is_owner_final_and_excluded_from_review_enqueue() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Inspect parser");
    let candidate_id = match db
        .intake_candidate(
            &crate::CandidateIntake::builder()
                .source_key("deferred-scope:restore-final")
                .work_item_id(&origin)
                .name("Repair final record")
                .description("Preserve final record")
                .rationale("Reproduced lost data")
                .build(),
        )
        .unwrap()
    {
        crate::CandidateIntakeOutcome::Created(id) => id,
        other => panic!("expected created candidate, got {other:?}"),
    };
    db.set_bg_coordinator_available(true).unwrap();
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    let binding = claim(&db, &origin);
    // The coordinator may not drop left-out work on its own judgment, so it
    // rejects this one as already done.
    db.resolve_gatekeeper_event(
        &binding,
        "Already done",
        GatekeeperResolution::CandidateReview {
            verdict: Verdict::Reject,
            reason: Some(boss_protocol::CandidateRejectReason::AlreadyDone),
            question: None,
        },
    )
    .unwrap();
    assert!(!candidate(&db, &candidate_id).owner_final);

    let restored = db.restore_candidate(&candidate_id).unwrap();
    assert_eq!(restored.candidate.state, "unreviewed");
    assert!(restored.candidate.owner_final);

    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none());
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none());

    let task = db.accept_candidate(&candidate_id, "human", true).unwrap();
    assert_eq!(candidate(&db, &candidate_id).state, "accepted");
    assert_eq!(
        candidate(&db, &candidate_id).accepted_task_id.as_deref(),
        Some(task.id.as_str())
    );
}

#[test]
fn raise_yes_on_deferral_candidate_creates_task_with_origin_dependency_and_respects_kill_switch() {
    // With candidate_decisions enabled, Raise-Yes creates the task with origin-chain dependency.
    let (_dir, db) = open_db();
    // The coordinator only raises left-out work with left_out_work_outcomes off.
    db.set_left_out_work_outcomes(false).unwrap();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Inspect parser");
    let candidate_id = match db
        .intake_candidate(
            &crate::CandidateIntake::builder()
                .source_key("deferred-scope:raise-yes")
                .work_item_id(&origin)
                .name("Repair final record")
                .description("Preserve final record")
                .rationale("Reproduced lost data")
                .build(),
        )
        .unwrap()
    {
        crate::CandidateIntakeOutcome::Created(id) => id,
        other => panic!("expected created candidate, got {other:?}"),
    };
    db.set_bg_coordinator_available(true).unwrap();
    db.enqueue_deferral_origin_candidate_reviews().unwrap();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    let question_id = db.list_operator_questions(&origin).unwrap().remove(0).question.id;
    db.answer_operator_question(&question_id, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();

    let accepted = candidate(&db, &candidate_id);
    assert_eq!(accepted.state, "accepted");
    assert!(accepted.owner_final);
    let task_id = accepted.accepted_task_id.expect("Raise-Yes must create a task");
    let task = query_task(&db.connect().unwrap(), &task_id).unwrap().unwrap();
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert!(!task.autostart);
    let edges = crate::work_dependencies::prerequisites_of(&db.connect().unwrap(), &task_id, None).unwrap();
    assert!(
        edges
            .iter()
            .any(|edge| edge.prerequisite_id == origin && edge.relation == "blocks")
    );

    // With candidate_decisions disabled, Raise-Yes falls back to keeping the candidate only.
    let (_dir2, db2, origin2, candidate_id2, product2) = fixture();
    let before = task_count(&db2, &product2);
    let binding2 = claim(&db2, &origin2);
    db2.resolve_gatekeeper_event(&binding2, "Owner must choose", raise_resolution())
        .unwrap();
    let question_id2 = db2.list_operator_questions(&origin2).unwrap().remove(0).question.id;
    db2.answer_operator_question_with_candidate_flags(
        &question_id2,
        boss_protocol::OperatorAnswer::YesNo { value: true },
        &GhPrStateChecker,
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        None,
        false,
        false,
        true,
    )
    .unwrap();
    let kept = candidate(&db2, &candidate_id2);
    assert_eq!(kept.state, "kept");
    assert!(kept.accepted_task_id.is_none());
    assert_eq!(task_count(&db2, &product2), before);
}

#[test]
fn coordinator_actor_cannot_answer_candidate_raise_when_candidate_decisions_enabled() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let before = task_count(&db, &product);
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    let question_id = db.list_operator_questions(&origin).unwrap().remove(0).question.id;

    for value in [true, false] {
        let err = db
            .answer_operator_question_with_candidate_flags(
                &question_id,
                boss_protocol::OperatorAnswer::YesNo { value },
                &GhPrStateChecker,
                "coordinator",
                None,
                false,
                true,
                true,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("only the owner"), "{err}");
        let stored = candidate(&db, &candidate_id);
        assert_eq!(stored.state, "unreviewed");
        assert!(!stored.owner_final);
        assert!(stored.accepted_task_id.is_none());
        assert_eq!(task_count(&db, &product), before);
        let q = db
            .list_operator_questions(&origin)
            .unwrap()
            .into_iter()
            .find(|q| q.question.id == question_id)
            .unwrap();
        assert_eq!(q.status, boss_protocol::OperatorQuestionStatus::Open);
        let owner_decision: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT owner_decision FROM candidate_reviews WHERE candidate_id = ?1",
                [&candidate_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(owner_decision.is_none());
    }
}

#[test]
fn raise_yes_on_duplicate_closed_candidate_closes_card_and_reports_existing_task() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    let question_id = db.list_operator_questions(&origin).unwrap().remove(0).question.id;

    // Creating a matching task closes the candidate as duplicate_task without withdrawing the Raise.
    let saved = candidate(&db, &candidate_id);
    let existing = db
        .create_chore(
            crate::CreateChoreInput::builder()
                .product_id(&product)
                .name(saved.name)
                .description(saved.description)
                .autostart(false)
                .build(),
        )
        .unwrap();
    let closed = candidate(&db, &candidate_id);
    assert_eq!(closed.closure_reason.as_deref(), Some("duplicate_task"));
    assert_eq!(closed.duplicate_task_id.as_deref(), Some(existing.id.as_str()));
    let before = task_count(&db, &product);

    let outcome = db
        .answer_operator_question(&question_id, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert_eq!(task_count(&db, &product), before);
    assert!(
        outcome.touched_work_item_ids.contains(&existing.id),
        "expected existing duplicate task {} in {:?}",
        existing.id,
        outcome.touched_work_item_ids
    );
    let q = db
        .list_operator_questions(&origin)
        .unwrap()
        .into_iter()
        .find(|q| q.question.id == question_id)
        .unwrap();
    assert_eq!(q.status, boss_protocol::OperatorQuestionStatus::Answered);
    let owner_decision: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT owner_decision FROM candidate_reviews WHERE candidate_id = ?1",
            [&candidate_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner_decision.as_deref(), Some("YES"));
}

#[test]
fn left_out_work_on_an_open_item_is_kept_only_with_a_follow_up_that_fits() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Move the readers");
    let execution = create_execution_started_now(&db, &origin);
    let deferral = serde_json::to_string(
        &boss_protocol::DeferredScopeProposalPayload::builder()
            .category(boss_protocol::DeferredScopeCategory::Later)
            .summary("Move the remaining readers")
            .reason("Too much for one PR")
            .build(),
    )
    .unwrap();
    let id = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &origin,
                kind: ProposalKind::DeferredScope,
                payload_json: &deferral,
                idempotency_key: "later-readers",
            },
            flags(),
        )
        .unwrap()
        .unwrap()
        .proposal
        .applied_ref
        .unwrap();
    let binding = claim(&db, &origin);
    let refused = |resolution: GatekeeperResolution| {
        db.resolve_gatekeeper_event(&binding, "Reviewed", resolution)
            .unwrap_err()
            .to_string()
    };
    let keep = |follow_up: boss_protocol::ProposedOutcome| GatekeeperResolution::CandidateKeep {
        follow_up: Box::new(follow_up),
    };
    let part = |title: &str, fits_one_pr: bool| boss_protocol::FollowupPart {
        title: title.into(),
        brief: format!("{title} as described."),
        fits_one_pr,
    };

    let error = refused(raise_resolution());
    assert!(error.contains("--follow-up"), "{error}");
    let error = refused(GatekeeperResolution::CandidateReview {
        verdict: Verdict::Keep,
        reason: None,
        question: None,
    });
    assert!(error.contains("KEEP needs --follow-up"), "{error}");
    let error = refused(keep(boss_protocol::ProposedOutcome::File {
        parts: vec![part("Move every reader", false)],
    }));
    assert!(error.contains("fits one PR"), "{error}");

    db.resolve_gatekeeper_event(
        &binding,
        "Split in two",
        keep(boss_protocol::ProposedOutcome::File {
            parts: vec![
                part("Move the report readers", true),
                part("Move the export readers", true),
            ],
        }),
    )
    .unwrap();
    assert_eq!(candidate(&db, &id).state, "kept");
    let reviewed = crate::left_out_work::stored_outcome(&db.connect().unwrap(), &id).unwrap();
    let mut later: boss_protocol::DeferredScopeProposalPayload = serde_json::from_str(&deferral).unwrap();
    later.proposed_outcome = Some(boss_protocol::ProposedOutcome::Drop {
        reason: "Worker proposes a different outcome".into(),
    });
    let merged = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &origin,
                kind: ProposalKind::DeferredScope,
                payload_json: &serde_json::to_string(&later).unwrap(),
                idempotency_key: "later-readers-again",
            },
            flags(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(merged.proposal.applied_ref.as_deref(), Some(id.as_str()));
    assert_eq!(
        crate::left_out_work::stored_outcome(&db.connect().unwrap(), &id).unwrap(),
        reviewed
    );

    // The owner's choice files the split the review settled on.
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status = 'running'", [])
        .unwrap();
    db.record_worker_pr_completion(
        &execution,
        "https://github.com/spinyfin/mono/pull/92",
        None,
        None,
        WorkerPrCompletionTarget::InReview,
        None,
    )
    .unwrap();
    let question = db.list_operator_questions(&origin).unwrap().remove(0).question;
    db.answer_operator_question(
        &question.id,
        boss_protocol::OperatorAnswer::PerItemChoice {
            choices: [(id.clone(), boss_protocol::LEFT_OUT_FILE.to_owned())].into(),
        },
    )
    .unwrap();
    assert_eq!(task_count(&db, &product), 3);
}

#[test]
fn legacy_owner_approval_files_the_reviewed_split_after_commit() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Move the readers");
    let execution = create_execution_started_now(&db, &origin);
    let part = |name: &str, fits_one_pr| boss_protocol::FollowupPart {
        title: name.into(),
        brief: format!("Implement {name} with regression coverage"),
        fits_one_pr,
    };
    let payload = boss_protocol::DeferredScopeProposalPayload::builder()
        .category(boss_protocol::DeferredScopeCategory::Later)
        .summary("Move the remaining readers")
        .reason("Several independent PRs")
        .proposed_outcome(boss_protocol::ProposedOutcome::File {
            parts: vec![part("Move every reader", false)],
        })
        .build();
    let id = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &origin,
                kind: ProposalKind::DeferredScope,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "oversized-owner-file",
            },
            flags(),
        )
        .unwrap()
        .unwrap()
        .proposal
        .applied_ref
        .unwrap();
    let binding = claim(&db, &origin);
    let conn = db.connect().unwrap();
    // Older versions saved approval without creating work. Recover that
    // persisted decision when its pending review commits a split.
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, 'human')",
        [crate::left_out_filing::approval_key(&id)],
    )
    .unwrap();
    drop(conn);
    assert_eq!(task_count(&db, &product), 1);
    db.resolve_gatekeeper_event(
        &binding,
        "Split the approved follow-up",
        GatekeeperResolution::CandidateKeep {
            follow_up: Box::new(boss_protocol::ProposedOutcome::File {
                parts: vec![part("Move report readers", true), part("Move export readers", true)],
            }),
        },
    )
    .unwrap();
    assert_eq!(task_count(&db, &product), 3);
    assert_eq!(candidate(&db, &id).state, "accepted");
    let accepted = candidate(&db, &id).accepted_task_id.unwrap();
    let task = query_task(&db.connect().unwrap(), &accepted).unwrap().unwrap();
    assert_eq!(task.name, "Move report readers");
    assert_eq!(task.status, TaskStatus::Blocked);
    assert!(task.autostart);
}

#[test]
fn major_deferral_card_and_filing_use_the_reviewed_split() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Publish comparisons");
    let execution = create_execution_started_now(&db, &origin);
    let part = |title: &str, fits_one_pr| boss_protocol::FollowupPart {
        title: title.into(),
        brief: format!("Implement {title} with regression coverage"),
        fits_one_pr,
    };
    let payload = boss_protocol::DeferredScopeProposalPayload::builder()
        .category(boss_protocol::DeferredScopeCategory::Later)
        .summary("97 of 102 comparisons remain")
        .reason("Separate independent changes")
        .proposed_outcome(boss_protocol::ProposedOutcome::File {
            parts: vec![part("Remaining comparisons", false)],
        })
        .build();
    let proposal = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &origin,
                kind: ProposalKind::DeferredScope,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "major-reviewed-split",
            },
            flags(),
        )
        .unwrap()
        .unwrap()
        .proposal;
    let id = crate::left_out_proposals::candidate_for_proposal(&db.connect().unwrap(), &proposal.id)
        .unwrap()
        .unwrap();
    let before = db.list_operator_questions(&origin).unwrap().remove(0).question;
    assert!(
        before.explanation.contains("project design seeds") && before.explanation.contains("now"),
        "{}",
        before.explanation
    );
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(
        &binding,
        "Split the remaining work",
        GatekeeperResolution::CandidateKeep {
            follow_up: Box::new(boss_protocol::ProposedOutcome::File {
                parts: vec![part("Report comparisons", true), part("Export comparisons", true)],
            }),
        },
    )
    .unwrap();
    let question = db.list_operator_questions(&origin).unwrap().remove(0).question;
    assert!(
        question.explanation.contains("Report comparisons") && question.explanation.contains("Export comparisons"),
        "{}",
        question.explanation
    );
    db.answer_operator_question(
        &question.id,
        boss_protocol::OperatorAnswer::MultipleChoice {
            value: crate::deferred_scope_owner_gate::CHOICE_SHIP_AND_FOLLOWUP.into(),
        },
    )
    .unwrap();
    assert_eq!(candidate(&db, &id).state, "accepted");
    assert_eq!(task_count(&db, &product), 3);
}
