//! Owner-pending digest count: only items still waiting on the owner.

use super::gatekeeper_routing_tests::{sample_question, start_chore_execution, submit_run_done_question};
use crate::WorkDb;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_test_chore, create_test_product, open_db};
use crate::{ProposalApplyFlags, SubmitWorkerProposalInput};
use boss_protocol::{
    GatekeeperDisposition, GatekeeperEventState, GatekeeperResolution, GatekeeperTriggerKind, OperatorAnswer,
    ProposalKind, WorkItemPatch, WorkerFailureBasis,
};

fn binding(event_id: &str) -> GatekeeperBinding {
    GatekeeperBinding {
        event_id: event_id.to_owned(),
        spawn_token: "session".into(),
    }
}

fn enqueue_question(db: &WorkDb, name: &str, key: &str) -> (String, String) {
    let product = create_test_product(db);
    let chore = create_test_chore(db, product.id, name);
    let exec_id = start_chore_execution(db, &chore.id);
    let question = sample_question(&format!("Approve {name}?"));
    submit_run_done_question(db, &exec_id, &chore.id, &question, true, key);
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    (chore.id, event.id)
}

#[test]
fn digest_owner_pending_count_excludes_resolved_and_counts_unanswered_owner_work() {
    let (_dir, db) = open_db();

    let only_resolved = {
        let (_chore, event_id) = enqueue_question(&db, "Answered by coordinator", "ans-1");
        db.resolve_gatekeeper_event(
            &binding(&event_id),
            "Answered from stored context",
            GatekeeperResolution::Answer {
                answer: Some(OperatorAnswer::YesNo { value: true }),
            },
        )
        .unwrap();
        db.gatekeeper_digest(None, 20).unwrap()
    };
    assert_eq!(only_resolved.events.len(), 1);
    assert_eq!(
        only_resolved.events[0].event.disposition,
        Some(GatekeeperDisposition::Answered)
    );
    assert_eq!(
        only_resolved.owner_pending_count, 0,
        "coordinator-answered events must not badge"
    );

    let (forwarded_chore, forwarded_event) = enqueue_question(&db, "Forwarded to owner", "fwd-1");
    let question = sample_question("Approve Forwarded to owner?");
    db.resolve_gatekeeper_event(
        &binding(&forwarded_event),
        "Rewrote for the owner",
        GatekeeperResolution::Forward {
            text: question.text.clone(),
            explanation: question.explanation.clone(),
            retry_ci_on_yes: None,
        },
    )
    .unwrap();
    let with_forward = db.gatekeeper_digest(None, 20).unwrap();
    assert_eq!(with_forward.owner_pending_count, 1);
    assert!(
        with_forward.events.len() >= 2,
        "resolved activity stays in the digest: {}",
        with_forward.events.len()
    );

    let product = create_test_product(&db);
    let queued_chore = create_test_chore(&db, product.id, "Still queued");
    let queued_exec = start_chore_execution(&db, &queued_chore.id);
    db.enqueue_gatekeeper_live_signal(&queued_exec, GatekeeperTriggerKind::LiveBlocked, "needs help")
        .unwrap();
    let with_unresolved = db.gatekeeper_digest(None, 20).unwrap();
    assert_eq!(with_unresolved.owner_pending_count, 2);

    let truncated = db.gatekeeper_digest(None, 1).unwrap();
    assert_eq!(truncated.events.len(), 1);
    assert_eq!(
        truncated.owner_pending_count, 2,
        "owner-pending count is independent of the digest event limit"
    );

    let open = db.list_operator_questions(&forwarded_chore).unwrap();
    assert_eq!(open.len(), 1);
    db.answer_operator_question(&open[0].question.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    let after_answer = db.gatekeeper_digest(None, 20).unwrap();
    assert_eq!(after_answer.owner_pending_count, 1);
    assert!(
        after_answer
            .events
            .iter()
            .any(|detail| detail.event.id == forwarded_event),
        "answered forwarded cards remain browsable in the digest"
    );
}

#[test]
fn owner_pending_passthrough_followups_remain_until_owner_dismisses_batch() {
    use crate::{ProposalApplyFlags, SubmitWorkerProposalInput};
    use boss_protocol::ProposalKind;
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id, "Followup origin");
    let exec = start_chore_execution(&db, &task.id);
    let payload = serde_json::json!({
        "proposed_name": "Remove dead helper",
        "proposed_description": "Remove the unused helper function.",
        "rationale": "The helper has no callers"
    })
    .to_string();
    let proposal = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &exec,
                work_item_id: &task.id,
                kind: ProposalKind::FollowupTask,
                payload_json: &payload,
                idempotency_key: "pending-followup",
            },
            ProposalApplyFlags::default(),
        )
        .unwrap()
        .unwrap();
    let group = proposal.staged_followup.unwrap().1;
    let events = db.enqueue_pending_followup_batches(usize::MAX).unwrap().enqueued;
    assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 1);
    db.promote_gatekeeper_event_passthrough(&events[0], GatekeeperDisposition::PassthroughTimeout)
        .unwrap();
    assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 1);
    db.update_task(
        &task.id,
        boss_protocol::WorkItemPatch::builder().status("done").build(),
        "human",
    )
    .unwrap();
    assert_eq!(
        db.gatekeeper_digest(None, 20).unwrap().owner_pending_count,
        1,
        "completing the origin does not decide its pending followups"
    );
    db.dismiss_attention(&group.id, Some("Owner declined".into())).unwrap();
    assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 0);
}

#[test]
fn owner_pending_passthrough_live_signals_follow_attention_lifecycle() {
    use boss_protocol::CreateAttentionItemInput;
    for (trigger, kind) in [
        (GatekeeperTriggerKind::LiveBlocked, "worker_blocked"),
        (GatekeeperTriggerKind::EffortEscalation, "worker_escalation"),
    ] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, product.id, "Needs owner help");
        let exec = start_chore_execution(&db, &task.id);
        db.create_attention_item(
            CreateAttentionItemInput::builder()
                .execution_id(&exec)
                .kind(kind)
                .title("Needs owner help")
                .body_markdown("Owner decision needed")
                .build(),
        )
        .unwrap();
        db.enqueue_gatekeeper_live_signal(&exec, trigger, "Needs owner help")
            .unwrap();
        let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
        assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 1);
        db.promote_gatekeeper_event_passthrough(&event.id, GatekeeperDisposition::PassthroughUnavailable)
            .unwrap();
        assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 1);
        db.resolve_worker_signal_attentions_for_execution(&exec).unwrap();
        assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 0);
    }
}

#[test]
fn owner_pending_raised_card_filters_by_target_and_product() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let unrelated_product = create_test_product(&db);
    let source = create_test_chore(&db, product.id.clone(), "Source signal");
    let exec = start_chore_execution(&db, &source.id);
    db.enqueue_gatekeeper_live_signal(&exec, GatekeeperTriggerKind::LiveBlocked, "Owner decision")
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&source.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session")).unwrap();
    let created = db
        .apply_gatekeeper_mutation(
            &binding(&event.id),
            boss_protocol::FrontendRequest::CreateChore {
                input: boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Owner decision target")
                    .build(),
            },
            |_| false,
        )
        .unwrap();
    let boss_protocol::FrontendEvent::WorkItemCreated { item } = created.response else {
        panic!("expected created item")
    };
    let boss_protocol::WorkItem::Chore(target) = item else {
        panic!("expected chore")
    };
    db.apply_gatekeeper_mutation(
        &binding(&event.id),
        boss_protocol::FrontendRequest::AddDependency {
            input: boss_protocol::AddDependencyInput {
                dependent: source.id.clone(),
                prerequisite: target.id.clone(),
                relation: Some("blocks".into()),
            },
        },
        |_| false,
    )
    .unwrap();
    db.resolve_gatekeeper_event(
        &binding(&event.id),
        "Ask owner on target",
        GatekeeperResolution::RaiseCard {
            on_item: target.id.clone(),
            question: Box::new(sample_question("Approve target?")),
            complete_item_on_yes: false,
            retry_ci_on_yes: None,
        },
    )
    .unwrap();
    assert_eq!(
        db.gatekeeper_digest_filtered(Some(&product.id), Some(&target.id), 20)
            .unwrap()
            .owner_pending_count,
        1
    );
    assert_eq!(
        db.gatekeeper_digest_filtered(Some(&product.id), Some(&source.id), 20)
            .unwrap()
            .owner_pending_count,
        1
    );
    assert_eq!(
        db.gatekeeper_digest(Some(&unrelated_product.id), 20)
            .unwrap()
            .owner_pending_count,
        0
    );
    let unrelated = create_test_chore(&db, product.id, "Unrelated");
    assert_eq!(
        db.gatekeeper_digest_filtered(None, Some(&unrelated.id), 20)
            .unwrap()
            .owner_pending_count,
        0
    );
    let question = db.list_operator_questions(&target.id).unwrap().remove(0);
    db.answer_operator_question(&question.question.id, OperatorAnswer::YesNo { value: false })
        .unwrap();
    assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 0);
}

#[test]
fn owner_pending_cap_passthrough_card_and_pushback() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Cap passthrough");
    for i in 0..crate::gatekeeper::MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS {
        let exec = start_chore_execution(&db, &chore.id);
        submit_run_done_question(
            &db,
            &exec,
            &chore.id,
            &sample_question("Try again?"),
            true,
            &format!("cap-{i}"),
        );
        let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event.id, Some("session")).unwrap();
        db.resolve_gatekeeper_event(
            &binding(&event.id),
            "Worker can proceed",
            GatekeeperResolution::PushBack {
                feedback: "Use the existing implementation and proceed".into(),
            },
        )
        .unwrap();
    }
    let exec = start_chore_execution(&db, &chore.id);
    submit_run_done_question(
        &db,
        &exec,
        &chore.id,
        &sample_question("Owner must decide?"),
        true,
        "cap-pending",
    );
    db.record_worker_awaiting_operator_answer(&exec, "blocked", &sample_question("Owner must decide?"))
        .unwrap()
        .unwrap();
    let task = chore.id;
    let event = db
        .list_gatekeeper_events_for_item(&task)
        .unwrap()
        .into_iter()
        .find(|e| e.disposition == Some(GatekeeperDisposition::PassthroughLoopCap))
        .unwrap();
    assert_eq!(event.state, boss_protocol::GatekeeperEventState::Passthrough);
    assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 1);
    let question = db
        .list_operator_questions(&task)
        .unwrap()
        .into_iter()
        .find(|q| q.status == boss_protocol::OperatorQuestionStatus::Open)
        .unwrap();
    db.answer_operator_question(&question.question.id, OperatorAnswer::YesNo { value: false })
        .unwrap();
    assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 0);
    let (_, event) = enqueue_question(&db, "Push back", "push-pending");
    db.resolve_gatekeeper_event(
        &binding(&event),
        "Worker can proceed",
        GatekeeperResolution::PushBack {
            feedback: "Use the existing implementation and proceed".into(),
        },
    )
    .unwrap();
    assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 0);
}

fn submit_followup(db: &WorkDb, exec: &str, task: &str, key: &str, name: &str) {
    let payload = serde_json::json!({
        "proposed_name": name,
        "proposed_description": format!("{name} description."),
        "rationale": "Follow-on work"
    })
    .to_string();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: exec,
            work_item_id: task,
            kind: ProposalKind::FollowupTask,
            payload_json: &payload,
            idempotency_key: key,
        },
        ProposalApplyFlags {
            background_coordinator: true,
            bg_coordinator_followup_triage: true,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap();
}

#[test]
fn owner_pending_counts_one_followup_group_across_passthrough_events() {
    let (_dir, db) = open_db();
    db.set_bg_coordinator_available(false).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id, "Followup origin");
    let exec = start_chore_execution(&db, &task.id);
    submit_followup(&db, &exec, &task.id, "fu-a", "Remove dead helper");
    submit_followup(&db, &exec, &task.id, "fu-b", "Trim unused import");
    let events = db.list_gatekeeper_events_for_item(&task.id).unwrap();
    assert_eq!(events.len(), 2);
    assert!(
        events.iter().all(|e| e.state == GatekeeperEventState::Passthrough
            && e.trigger_kind == GatekeeperTriggerKind::FollowupProposals)
    );
    assert_eq!(
        db.gatekeeper_digest(None, 20).unwrap().owner_pending_count,
        1,
        "two fail-open follow-up events in one group are one owner item"
    );

    db.set_bg_coordinator_available(true).unwrap();
    submit_followup(&db, &exec, &task.id, "fu-c", "Document the helper");
    let events = db.list_gatekeeper_events_for_item(&task.id).unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(
        events
            .iter()
            .filter(|e| e.state == GatekeeperEventState::Queued)
            .count(),
        1
    );
    assert_eq!(
        db.gatekeeper_digest(None, 20).unwrap().owner_pending_count,
        1,
        "a later queued event for the same group must not double-count passthrough"
    );
}

#[test]
fn owner_pending_counts_one_declared_blocked_task_across_passthrough_events() {
    let (_dir, db) = open_db();
    db.set_bg_coordinator_available(false).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id, "Repeated block");
    let exec = start_chore_execution(&db, &task.id);
    db.record_worker_failure_with_gatekeeper(&exec, "first block", WorkerFailureBasis::DeclaredBlocked, true)
        .unwrap()
        .unwrap();
    assert_eq!(db.gatekeeper_digest(None, 20).unwrap().owner_pending_count, 1);

    db.update_task(&task.id, WorkItemPatch::builder().status("todo").build(), "human")
        .unwrap();
    let exec = start_chore_execution(&db, &task.id);
    db.record_worker_failure_with_gatekeeper(&exec, "second block", WorkerFailureBasis::DeclaredBlocked, true)
        .unwrap()
        .unwrap();
    let events = db.list_gatekeeper_events_for_item(&task.id).unwrap();
    assert_eq!(events.len(), 2);
    assert!(
        events.iter().all(|e| e.state == GatekeeperEventState::Passthrough
            && e.trigger_kind == GatekeeperTriggerKind::DeclaredBlocked)
    );
    assert_eq!(
        db.gatekeeper_digest(None, 20).unwrap().owner_pending_count,
        1,
        "repeated fail-open declared_blocked on one task is one owner item"
    );
}
