use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_active_chore, create_execution_started_now, create_product, open_db};
use boss_protocol::{
    CandidateRejectReason, CandidateReviewVerdict as Verdict, FrontendRequest, GatekeeperEventState,
    GatekeeperResolution, GatekeeperTriggerKind, OperatorAnswerType, OperatorQuestion, ProposalKind, WorkItemPatch,
};

const RAISE_EXPLANATION: &str = "Context:\nKeep this later work in the candidate tray, or drop it.\nYes:\nKeep the candidate.\nNo:\nReject the candidate.\nRecommendation:\nI recommend Yes because the work is still coherent.";

fn flags() -> ProposalApplyFlags {
    ProposalApplyFlags {
        candidate_tasks: true,
        background_coordinator: true,
        ..ProposalApplyFlags::default()
    }
}

fn payload(name: &str, description: &str, rationale: &str) -> String {
    serde_json::json!({
        "proposed_name": name,
        "proposed_description": description,
        "rationale": rationale,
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
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: execution,
            work_item_id: origin,
            kind: ProposalKind::FollowupTask,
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
fn owner_yes_keeps_and_owner_no_rejects_without_touching_origin_status() {
    let (_dir, db, origin, candidate_id, product) = fixture();
    let before = task_count(&db, &product);
    let origin_before = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    let binding = claim(&db, &origin);
    db.resolve_gatekeeper_event(&binding, "Owner must choose", raise_resolution())
        .unwrap();
    let question = db.list_operator_questions(&origin).unwrap().remove(0).question.id;
    db.answer_operator_question(&question, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert_eq!(candidate(&db, &candidate_id).state, "kept");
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
    assert_eq!(stored.rejection_reason.as_deref(), Some("owner_declined"));
    let origin_no = query_task(&db.connect().unwrap(), &other).unwrap().unwrap();
    assert_eq!(origin_no.status, origin_before.status);
    assert_eq!(task_count(&db, &product), before + 1);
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
    db.enqueue_candidate_reviews().unwrap();
    let first = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    assert_eq!(candidate(&db, &candidate_id).state, "unreviewed");
    assert_eq!(
        db.get_gatekeeper_event(&first.id).unwrap().unwrap().state,
        GatekeeperEventState::Passthrough
    );
    db.enqueue_candidate_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&origin).unwrap().is_none());
    age_out(&db, &origin);
    db.enqueue_candidate_reviews().unwrap();
    let retry = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
    assert_ne!(retry.id, first.id);
    assert_eq!(attempts(&db, &candidate_id), 2);

    for _ in 0..6 {
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
        age_out(&db, &origin);
        db.enqueue_candidate_reviews().unwrap();
    }
    assert_eq!(attempts(&db, &candidate_id), 8);
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    age_out(&db, &origin);
    db.enqueue_candidate_reviews().unwrap();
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
    let (_dir, db, origin, candidate_id, _product) = fixture();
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
fn flag_off_preserves_attention_member_intake() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let execution = create_execution_started_now(&db, &origin);
    let outcome = submit(
        &db,
        &origin,
        &execution,
        "followup-flag-off",
        &parser_body(),
        ProposalApplyFlags::default(),
    );
    assert!(outcome.staged_followup.is_some());
    assert!(db.list_candidates(&product).unwrap().is_empty());
    assert!(
        db.list_gatekeeper_events_for_item(&origin)
            .unwrap()
            .iter()
            .all(|event| event.trigger_kind != GatekeeperTriggerKind::CandidateReview)
    );
}
