//! Placement tests covering every follow-up and candidate accept path:
//! human follow-up accept, background coordinator accept, forwarded decision
//! card, human candidate accept, and candidate RAISE owner Yes.

use super::gatekeeper_routing_tests::{load_task, sample_question};
use super::*;
use crate::test_support::{
    create_ready_chore_execution, create_test_chore, create_test_product, create_test_product_named, open_db,
};
use boss_protocol::{
    CreateAttentionInput, CreateProjectInput, CreateTaskInput, FollowupMemberOverride, GatekeeperFollowupAction,
    OperatorAnswer, ProposalKind, TaskKind,
};

fn create_project(db: &WorkDb, product_id: &str, name: &str) -> boss_protocol::Project {
    db.create_project(
        CreateProjectInput::builder()
            .product_id(product_id)
            .name(name)
            .autostart(false)
            .no_design_task(true)
            .build(),
    )
    .unwrap()
}

fn create_project_task(db: &WorkDb, product_id: &str, project_id: &str, name: &str) -> boss_protocol::Task {
    db.create_task(
        CreateTaskInput::builder()
            .product_id(product_id)
            .project_id(project_id)
            .name(name)
            .autostart(false)
            .build(),
    )
    .unwrap()
}

fn archive_project(db: &WorkDb, project_id: &str) {
    db.connect()
        .unwrap()
        .execute("UPDATE projects SET status = 'archived' WHERE id = ?1", [project_id])
        .unwrap();
}

/// Create a revision row whose own `project_id` is explicitly cleared to NULL
/// (simulating a legacy row or post-creation root move) so tests prove
/// placement resolves through `chain_root`.
fn create_revision_with_null_project(db: &WorkDb, root: &boss_protocol::Task, name: &str) -> boss_protocol::Task {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/4242', status = 'in_review' WHERE id = ?1",
        [&root.id],
    )
    .unwrap();
    drop(conn);
    let rev = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&root.id)
                .name(name)
                .description("Revise implementation")
                .autostart(false)
                .build(),
            &crate::pr_state::FakePrStateChecker::always(crate::pr_state::PrOpenState::Open),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET project_id = NULL WHERE id = ?1", [&rev.id])
        .unwrap();
    load_task(db, &rev.id)
}

fn stage_bg_followup(
    db: &WorkDb,
    origin_id: &str,
    name: &str,
    work_kind: Option<&str>,
    key: &str,
) -> (crate::gatekeeper_guard::GatekeeperBinding, String) {
    let execution = create_ready_chore_execution(db, origin_id);
    let mut payload = serde_json::json!({
        "proposed_name": name,
        "proposed_description": "Small follow-up change.",
        "rationale": "Found while implementing the originating task",
    });
    if let Some(kind) = work_kind {
        payload["proposed_work_kind"] = serde_json::json!(kind);
    }
    let result = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: origin_id,
                kind: ProposalKind::FollowupTask,
                payload_json: &payload.to_string(),
                idempotency_key: key,
            },
            ProposalApplyFlags {
                background_coordinator: true,
                bg_coordinator_followup_triage: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    let event = db.list_gatekeeper_events_for_item(origin_id).unwrap().remove(0);
    db.mark_gatekeeper_event_evaluating(&event.id, Some("placement-tok"))
        .unwrap()
        .unwrap();
    (
        crate::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "placement-tok".into(),
        },
        result.proposal.id,
    )
}

fn human_accept_followup(
    db: &WorkDb,
    origin_id: &str,
    name: &str,
    work_kind: Option<&str>,
    override_: FollowupMemberOverride,
) -> (boss_protocol::Task, Option<String>) {
    let execution = create_ready_chore_execution(db, origin_id);
    let mut payload = serde_json::json!({
        "proposed_name": name,
        "proposed_description": "Small follow-up change.",
        "rationale": "Found while implementing the originating task",
    });
    if let Some(kind) = work_kind {
        payload["proposed_work_kind"] = serde_json::json!(kind);
    }
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: origin_id,
            kind: ProposalKind::FollowupTask,
            payload_json: &payload.to_string(),
            idempotency_key: &format!("human-{name}"),
        })
        .unwrap()
        .unwrap();
    let member = submitted.staged_followup.as_ref().unwrap().0.clone();
    let group = db.answer_attention(&member.id, None, false, false).unwrap();
    let overrides = std::collections::HashMap::from([(member.id.clone(), override_)]);
    let actioned = db
        .action_attention_group(
            &group.id,
            false,
            &overrides,
            &crate::pr_state::FakePrStateChecker::always(crate::pr_state::PrOpenState::Open),
        )
        .unwrap();
    let created = load_task(db, &actioned.produced_work_item_ids[0]);
    let reason = db
        .list_worker_proposals_for_work_item(origin_id, None, None)
        .unwrap()
        .into_iter()
        .find(|p| p.id == submitted.proposal.id)
        .and_then(|p| p.decision_reason);
    (created, reason)
}

fn candidate_input(origin: &boss_protocol::Task, key: &str, name: &str, work_kind: Option<&str>) -> CandidateIntake {
    CandidateIntake::builder()
        .source_key(key)
        .work_item_id(&origin.id)
        .name(name)
        .description("Small follow-up change.")
        .rationale("Found while implementing the originating task")
        .maybe_work_kind(work_kind.map(str::to_owned))
        .build()
}

fn candidate_id(outcome: CandidateIntakeOutcome) -> String {
    match outcome {
        CandidateIntakeOutcome::Created(id) | CandidateIntakeOutcome::Merged(id) => id,
        other => panic!("expected candidate created/merged, got {other:?}"),
    }
}

fn accept_via_candidate_raise(db: &WorkDb, origin: &boss_protocol::Task, cand_id: &str) -> boss_protocol::Task {
    let conn = db.connect().unwrap();
    let event_id = next_id("gke");
    let question_id = next_id("oq");
    let now = now_string();
    conn.execute(
        "INSERT INTO gatekeeper_events
         (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
          task_snapshot_updated_at, task_description_sha256, state, created_at)
         VALUES (?1, ?2, ?3, 'exec_raise', 'candidate_review', '{}', ?4, 'sha', 'resolved', ?4)",
        params![event_id, origin.id, origin.product_id, now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO candidate_reviews (candidate_id, event_id, verdict, reason, decided_at)
         VALUES (?1, ?2, 'RAISE', 'Worth asking the owner', ?3)",
        params![cand_id, event_id, now],
    )
    .unwrap();
    let question = serde_json::to_string(&sample_question("Accept this follow-up?")).unwrap();
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, question_json, status, created_at, gatekeeper_event_id, complete_item_on_yes)
         VALUES (?1, ?2, NULL, ?3, 'open', ?4, ?5, 0)",
        params![question_id, origin.id, question, now, event_id],
    )
    .unwrap();
    drop(conn);
    db.answer_operator_question_with_candidate_flags(
        &origin.id,
        OperatorAnswer::YesNo { value: true },
        &crate::pr_state::FakePrStateChecker::always(crate::pr_state::PrOpenState::Open),
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        None,
        false,
        true,
        true,
    )
    .unwrap();
    let accepted_id = db
        .get_candidate(cand_id)
        .unwrap()
        .unwrap()
        .accepted_task_id
        .expect("RAISE Yes should accept candidate");
    load_task(db, &accepted_id)
}

#[test]
fn project_origin_keeps_project_across_every_accept_path_and_proposed_kind() {
    for proposed_kind in [Some("chore"), Some("task"), None] {
        // 1. Human follow-up accept.
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Remote coordinator");
        let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
        let (created, _) = human_accept_followup(
            &db,
            &origin.id,
            "Add stop button",
            proposed_kind,
            FollowupMemberOverride::default(),
        );
        assert_eq!(created.kind, TaskKind::ProjectTask, "human kind={proposed_kind:?}");
        assert_eq!(created.project_id.as_deref(), Some(project.id.as_str()));

        // 2. Background coordinator accept.
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Remote coordinator");
        let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
        let (binding, proposal) = stage_bg_followup(&db, &origin.id, "Add stop button", proposed_kind, "bg-acc");
        let outcome = db
            .triage_followup_proposal(
                &binding,
                &proposal,
                GatekeeperFollowupAction::Accept {
                    overrides: FollowupMemberOverride::default(),
                    reason: None,
                    shape: small_followup_shape(),
                },
            )
            .unwrap();
        let created = load_task(&db, &outcome.created_task_id.unwrap());
        assert_eq!(created.kind, TaskKind::ProjectTask, "bg accept kind={proposed_kind:?}");
        assert_eq!(created.project_id.as_deref(), Some(project.id.as_str()));

        // 3. Background coordinator forward as decision card.
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Remote coordinator");
        let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
        let (binding, proposal) = stage_bg_followup(&db, &origin.id, "Add stop button", proposed_kind, "bg-fwd");
        let outcome = db
            .triage_followup_proposal(
                &binding,
                &proposal,
                GatekeeperFollowupAction::Forward {
                    question: Box::new(sample_question("Add stop button?")),
                    overrides: FollowupMemberOverride::default(),
                    shape: small_followup_shape(),
                },
            )
            .unwrap();
        let card = load_task(&db, &outcome.created_task_id.unwrap());
        assert_eq!(card.kind, TaskKind::ProjectTask, "bg forward kind={proposed_kind:?}");
        assert_eq!(card.project_id.as_deref(), Some(project.id.as_str()));
        assert!(
            card.operator_question
                .unwrap()
                .explanation
                .contains("container is a task")
        );

        // 4. Candidate human accept.
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Remote coordinator");
        let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
        let cid = candidate_id(
            db.intake_candidate(&candidate_input(
                &origin,
                "cand-human",
                "Add stop button",
                proposed_kind,
            ))
            .unwrap(),
        );
        let created = db.accept_candidate(&cid, "human", true).unwrap();
        assert_eq!(created.kind, TaskKind::ProjectTask, "candidate kind={proposed_kind:?}");
        assert_eq!(created.project_id.as_deref(), Some(project.id.as_str()));

        // 5. Candidate owner RAISE Yes.
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Remote coordinator");
        let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
        let cid = candidate_id(
            db.intake_candidate(&candidate_input(
                &origin,
                "cand-raise",
                "Add stop button",
                proposed_kind,
            ))
            .unwrap(),
        );
        let created = accept_via_candidate_raise(&db, &origin, &cid);
        assert_eq!(created.kind, TaskKind::ProjectTask, "raise kind={proposed_kind:?}");
        assert_eq!(created.project_id.as_deref(), Some(project.id.as_str()));
    }
}

#[test]
fn revision_origin_with_null_project_inherits_chain_root_project_across_paths() {
    // 1. Human accept.
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = create_project(&db, &product.id, "Remote coordinator");
    let root = create_project_task(&db, &product.id, &project.id, "Root task");
    let rev = create_revision_with_null_project(&db, &root, "Review fix");
    let (created, _) = human_accept_followup(
        &db,
        &rev.id,
        "Add stop button",
        Some("chore"),
        FollowupMemberOverride::default(),
    );
    assert_eq!(created.kind, TaskKind::ProjectTask);
    assert_eq!(created.project_id.as_deref(), Some(project.id.as_str()));

    // 2. Background accept and forward.
    for forward in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Remote coordinator");
        let root = create_project_task(&db, &product.id, &project.id, "Root task");
        let rev = create_revision_with_null_project(&db, &root, "Review fix");
        let (binding, proposal) = stage_bg_followup(&db, &rev.id, "Add stop button", Some("chore"), "rev-bg");
        let action = if forward {
            GatekeeperFollowupAction::Forward {
                question: Box::new(sample_question("Add stop button?")),
                overrides: FollowupMemberOverride::default(),
                shape: small_followup_shape(),
            }
        } else {
            GatekeeperFollowupAction::Accept {
                overrides: FollowupMemberOverride::default(),
                reason: None,
                shape: small_followup_shape(),
            }
        };
        let outcome = db.triage_followup_proposal(&binding, &proposal, action).unwrap();
        let created = load_task(&db, &outcome.created_task_id.unwrap());
        assert_eq!(created.kind, TaskKind::ProjectTask, "forward={forward}");
        assert_eq!(created.project_id.as_deref(), Some(project.id.as_str()));
    }

    // 3. Candidate accept (including legacy candidate row whose stored project_id is NULL).
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = create_project(&db, &product.id, "Remote coordinator");
    let root = create_project_task(&db, &product.id, &project.id, "Root task");
    let rev = create_revision_with_null_project(&db, &root, "Review fix");
    let cid = candidate_id(
        db.intake_candidate(&candidate_input(&rev, "cand-rev", "Add stop button", Some("chore")))
            .unwrap(),
    );
    // Intake already resolves chain root project.
    assert_eq!(
        db.get_candidate(&cid).unwrap().unwrap().project_id.as_deref(),
        Some(project.id.as_str())
    );
    // Even if a pre-existing row has NULL project_id, accept still resolves via origin chain.
    db.connect()
        .unwrap()
        .execute("UPDATE candidate_tasks SET project_id = NULL WHERE id = ?1", [&cid])
        .unwrap();
    let created = db.accept_candidate(&cid, "human", true).unwrap();
    assert_eq!(created.kind, TaskKind::ProjectTask);
    assert_eq!(created.project_id.as_deref(), Some(project.id.as_str()));
}

#[test]
fn leaving_project_requires_explicit_no_project_not_work_kind_chore() {
    // Human: `work_kind: Some("chore")` alone keeps the project.
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = create_project(&db, &product.id, "Remote coordinator");
    let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
    let (kept, _) = human_accept_followup(
        &db,
        &origin.id,
        "Stay in project",
        Some("task"),
        FollowupMemberOverride {
            work_kind: Some("chore".into()),
            ..Default::default()
        },
    );
    assert_eq!(kept.kind, TaskKind::ProjectTask);
    assert_eq!(kept.project_id.as_deref(), Some(project.id.as_str()));

    // Human: `no_project: true` detaches to a standalone chore and records the reason.
    let (detached, reason) = human_accept_followup(
        &db,
        &origin.id,
        "Leave project",
        Some("task"),
        FollowupMemberOverride {
            no_project: true,
            ..Default::default()
        },
    );
    assert_eq!(detached.kind, TaskKind::Chore);
    assert!(detached.project_id.is_none());
    assert!(
        reason.as_deref().unwrap_or_default().contains("no_project"),
        "{reason:?}"
    );

    // Background coordinator accept: `work_kind: Some("chore")` keeps the project.
    {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Remote coordinator");
        let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
        let (binding, p_stay) = stage_bg_followup(&db, &origin.id, "BG stay", Some("task"), "bg-stay");
        let stay = db
            .triage_followup_proposal(
                &binding,
                &p_stay,
                GatekeeperFollowupAction::Accept {
                    overrides: FollowupMemberOverride {
                        work_kind: Some("chore".into()),
                        ..Default::default()
                    },
                    reason: None,
                    shape: small_followup_shape(),
                },
            )
            .unwrap();
        let stay_task = load_task(&db, &stay.created_task_id.unwrap());
        assert_eq!(stay_task.kind, TaskKind::ProjectTask);
        assert_eq!(stay_task.project_id.as_deref(), Some(project.id.as_str()));
    }

    // Background coordinator accept: `no_project: true` leaves the project and records the reason.
    {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Remote coordinator");
        let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
        let (binding, p_leave) = stage_bg_followup(&db, &origin.id, "BG leave", Some("chore"), "bg-leave");
        let leave = db
            .triage_followup_proposal(
                &binding,
                &p_leave,
                GatekeeperFollowupAction::Accept {
                    overrides: FollowupMemberOverride {
                        no_project: true,
                        ..Default::default()
                    },
                    reason: None,
                    shape: small_followup_shape(),
                },
            )
            .unwrap();
        let leave_task = load_task(&db, &leave.created_task_id.unwrap());
        assert_eq!(leave_task.kind, TaskKind::Chore);
        assert!(leave_task.project_id.is_none());
        let proposal_reason = db
            .list_worker_proposals_for_work_item(&origin.id, None, None)
            .unwrap()
            .into_iter()
            .find(|p| p.id == p_leave)
            .and_then(|p| p.decision_reason)
            .unwrap_or_default();
        assert!(proposal_reason.contains("no_project"), "{proposal_reason}");
    }

    // Background coordinator forward: `no_project: true` detaches the card and explains chore.
    {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Remote coordinator");
        let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
        let (binding, p_fwd) = stage_bg_followup(&db, &origin.id, "BG fwd leave", Some("chore"), "bg-fwd-leave");
        let fwd = db
            .triage_followup_proposal(
                &binding,
                &p_fwd,
                GatekeeperFollowupAction::Forward {
                    question: Box::new(sample_question("Create standalone chore?")),
                    overrides: FollowupMemberOverride {
                        no_project: true,
                        ..Default::default()
                    },
                    shape: small_followup_shape(),
                },
            )
            .unwrap();
        let card = load_task(&db, &fwd.created_task_id.unwrap());
        assert_eq!(card.kind, TaskKind::Chore);
        assert!(card.project_id.is_none());
        assert!(
            card.operator_question
                .unwrap()
                .explanation
                .contains("container is a chore")
        );
    }
}

#[test]
fn archived_origin_project_creates_chore_and_records_reason_across_paths() {
    // 1. Human accept.
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = create_project(&db, &product.id, "Retired project");
    let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
    archive_project(&db, &project.id);
    let (created, reason) = human_accept_followup(
        &db,
        &origin.id,
        "Follow-up after archive",
        Some("task"),
        FollowupMemberOverride::default(),
    );
    assert_eq!(created.kind, TaskKind::Chore);
    assert!(created.project_id.is_none());
    assert!(reason.as_deref().unwrap_or_default().contains("archived"), "{reason:?}");

    // 2. Background coordinator accept and forward.
    for forward in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = create_project(&db, &product.id, "Retired project");
        let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
        archive_project(&db, &project.id);
        let (binding, proposal) = stage_bg_followup(&db, &origin.id, "Follow-up after archive", Some("task"), "arch");
        let action = if forward {
            GatekeeperFollowupAction::Forward {
                question: Box::new(sample_question("Create chore?")),
                overrides: FollowupMemberOverride::default(),
                shape: small_followup_shape(),
            }
        } else {
            GatekeeperFollowupAction::Accept {
                overrides: FollowupMemberOverride::default(),
                reason: None,
                shape: small_followup_shape(),
            }
        };
        let outcome = db.triage_followup_proposal(&binding, &proposal, action).unwrap();
        let created = load_task(&db, &outcome.created_task_id.unwrap());
        assert_eq!(created.kind, TaskKind::Chore, "forward={forward}");
        assert!(created.project_id.is_none(), "forward={forward}");
        let detail = db.gatekeeper_event_detail(&binding.event_id).unwrap();
        let detail_json: serde_json::Value = serde_json::from_str(&detail.actions[0].detail_json).unwrap();
        let reason_str = detail_json["decision_reason"].as_str().unwrap_or_default();
        assert!(reason_str.contains("archived"), "forward={forward}: {reason_str}");
    }

    // 3. Candidate accept (with no review event and with an active review event).
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = create_project(&db, &product.id, "Retired project");
    let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
    let cid = candidate_id(
        db.intake_candidate(&candidate_input(
            &origin,
            "cand-arch",
            "Follow-up after archive",
            Some("task"),
        ))
        .unwrap(),
    );
    archive_project(&db, &project.id);
    let created = db.accept_candidate(&cid, "human", true).unwrap();
    assert_eq!(created.kind, TaskKind::Chore);
    assert!(created.project_id.is_none());
    assert!(
        created.description.contains("archived"),
        "description should record archived origin project: {}",
        created.description
    );

    let cid_reviewed = candidate_id(
        db.intake_candidate(&candidate_input(
            &origin,
            "cand-arch-reviewed",
            "Reviewed follow-up after archive",
            Some("task"),
        ))
        .unwrap(),
    );
    let conn = db.connect().unwrap();
    let ev_id = next_id("gke");
    let now = now_string();
    conn.execute(
        "INSERT INTO gatekeeper_events
         (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
          task_snapshot_updated_at, task_description_sha256, state, created_at)
         VALUES (?1, ?2, ?3, 'exec_arch', 'candidate_review', '{}', ?4, 'sha', 'queued', ?4)",
        params![ev_id, origin.id, origin.product_id, now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO candidate_reviews (candidate_id, event_id, verdict, reason, decided_at)
         VALUES (?1, ?2, NULL, NULL, NULL)",
        params![cid_reviewed, ev_id],
    )
    .unwrap();
    drop(conn);
    let created_reviewed = db.accept_candidate(&cid_reviewed, "human", true).unwrap();
    assert_eq!(created_reviewed.kind, TaskKind::Chore);
    assert!(created_reviewed.description.contains("archived"));
    let summary: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT decision_summary FROM gatekeeper_events WHERE id = ?1",
            [&ev_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(summary.contains("archived"), "{summary}");
}

#[test]
fn different_product_without_project_creates_chore_and_origin_without_project_creates_chore() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let other_product = create_test_product_named(&db, "Other");
    let project = create_project(&db, &product.id, "Origin project");
    let proj_origin = create_project_task(&db, &product.id, &project.id, "Project task");
    let chore_origin = create_test_chore(&db, product.id.clone(), "Standalone chore");

    // Different product (human accept).
    let (reparented, reason) = human_accept_followup(
        &db,
        &proj_origin.id,
        "Cross-product followup",
        Some("task"),
        FollowupMemberOverride {
            product_id: Some(other_product.id.clone()),
            ..Default::default()
        },
    );
    assert_eq!(reparented.product_id, other_product.id);
    assert_eq!(reparented.kind, TaskKind::Chore);
    assert!(reparented.project_id.is_none());
    assert!(
        reason.as_deref().unwrap_or_default().contains(&other_product.id),
        "{reason:?}"
    );

    // Different product (background coordinator accept).
    let (binding, p_cross) = stage_bg_followup(&db, &proj_origin.id, "BG cross-product", Some("task"), "bg-cross");
    let outcome = db
        .triage_followup_proposal(
            &binding,
            &p_cross,
            GatekeeperFollowupAction::Accept {
                overrides: FollowupMemberOverride {
                    product_id: Some(other_product.id.clone()),
                    ..Default::default()
                },
                reason: None,
                shape: small_followup_shape(),
            },
        )
        .unwrap();
    let bg_cross = load_task(&db, &outcome.created_task_id.unwrap());
    assert_eq!(bg_cross.product_id, other_product.id);
    assert_eq!(bg_cross.kind, TaskKind::Chore);
    assert!(bg_cross.project_id.is_none());

    // Origin with no project gives a chore across human, bg accept, bg forward, candidate.
    let (human_chore, _) = human_accept_followup(
        &db,
        &chore_origin.id,
        "From chore human",
        Some("task"),
        FollowupMemberOverride::default(),
    );
    assert_eq!(human_chore.kind, TaskKind::Chore);
    assert!(human_chore.project_id.is_none());

    let (binding, p_chore) = stage_bg_followup(&db, &chore_origin.id, "From chore bg", Some("task"), "bg-chore");
    let bg_chore = load_task(
        &db,
        &db.triage_followup_proposal(
            &binding,
            &p_chore,
            GatekeeperFollowupAction::Accept {
                overrides: FollowupMemberOverride::default(),
                reason: None,
                shape: small_followup_shape(),
            },
        )
        .unwrap()
        .created_task_id
        .unwrap(),
    );
    assert_eq!(bg_chore.kind, TaskKind::Chore);
    assert!(bg_chore.project_id.is_none());

    let cid = candidate_id(
        db.intake_candidate(&candidate_input(
            &chore_origin,
            "cand-chore",
            "From chore cand",
            Some("task"),
        ))
        .unwrap(),
    );
    let cand_chore = db.accept_candidate(&cid, "human", true).unwrap();
    assert_eq!(cand_chore.kind, TaskKind::Chore);
    assert!(cand_chore.project_id.is_none());
}

#[test]
fn candidate_with_project_work_kind_creates_new_project_seed() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = create_project(&db, &product.id, "Origin project");
    let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
    let cid = candidate_id(
        db.intake_candidate(&candidate_input(
            &origin,
            "cand-proj",
            "Multi-PR redesign",
            Some("project"),
        ))
        .unwrap(),
    );
    let seed = db.accept_candidate(&cid, "human", true).unwrap();
    assert_eq!(seed.kind, TaskKind::Design);
    let new_project_id = seed
        .project_id
        .as_deref()
        .expect("new project seed must have project_id");
    assert_ne!(new_project_id, project.id);
    assert_eq!(db.get_project(new_project_id).unwrap().name, "Multi-PR redesign");
}

#[test]
fn chore_size_hint_on_a_project_item_is_not_reported_as_a_placement_change() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = create_project(&db, &product.id, "Origin project");
    let origin = create_project_task(&db, &product.id, &project.id, "Origin task");

    let (task, reason) = human_accept_followup(
        &db,
        &origin.id,
        "Small cleanup",
        None,
        FollowupMemberOverride {
            work_kind: Some("chore".into()),
            ..Default::default()
        },
    );
    assert_eq!(task.project_id.as_deref(), Some(project.id.as_str()));
    assert_eq!(reason.as_deref(), Some("accepted as proposed"));
}

#[test]
fn conflicting_placement_overrides_are_refused() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = create_project(&db, &product.id, "Origin project");
    let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
    let (member, _) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&origin.id)
                .source_kind("task_transcript")
                .source_task_id(&origin.id)
                .proposed_name("Conflicting overrides")
                .proposed_description("d")
                .build(),
        )
        .unwrap();
    let group = db.answer_attention(&member.id, None, false, false).unwrap();
    let checker = crate::pr_state::FakePrStateChecker::always(crate::pr_state::PrOpenState::Open);

    for bad in [
        FollowupMemberOverride {
            no_project: true,
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        FollowupMemberOverride {
            no_project: true,
            work_kind: Some("task".into()),
            ..Default::default()
        },
        FollowupMemberOverride {
            no_project: true,
            work_kind: Some("project".into()),
            ..Default::default()
        },
        FollowupMemberOverride {
            project_id: Some(String::new()),
            ..Default::default()
        },
    ] {
        let overrides = std::collections::HashMap::from([(member.id.clone(), bad.clone())]);
        assert!(
            db.action_attention_group(&group.id, false, &overrides, &checker)
                .is_err(),
            "expected error for override {bad:?}"
        );
    }
}

fn open_db_with_origin_project_rule_off() -> (tempfile::TempDir, WorkDb) {
    let (dir, db) = open_db();
    db.set_metadata(boss_feature_flags::FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG, "false")
        .unwrap();
    (dir, db)
}

#[test]
fn kill_switch_off_lets_a_chore_leave_the_project_on_every_accept_path() {
    // Human follow-up accept.
    let (_dir, db) = open_db_with_origin_project_rule_off();
    let product = create_test_product(&db);
    let project = create_project(&db, &product.id, "Origin project");
    let origin = create_project_task(&db, &product.id, &project.id, "Origin task");
    let (task, _) = human_accept_followup(&db, &origin.id, "Small cleanup", Some("chore"), Default::default());
    assert_eq!(task.kind, TaskKind::Chore);
    assert_eq!(task.project_id, None);

    // Candidate accept.
    let cid = candidate_id(
        db.intake_candidate(&candidate_input(&origin, "off-cand", "Small tidy", Some("chore")))
            .unwrap(),
    );
    let task = db.accept_candidate(&cid, "human", true).unwrap();
    assert_eq!(task.kind, TaskKind::Chore);
    assert_eq!(task.project_id, None);

    // Background coordinator accept, which normalizes the shape first.
    let (binding, proposal_id) = stage_bg_followup(&db, &origin.id, "Small polish", Some("chore"), "off-bg");
    let result = db
        .triage_followup_proposal(
            &binding,
            &proposal_id,
            boss_protocol::GatekeeperFollowupAction::Accept {
                overrides: Default::default(),
                reason: None,
                shape: crate::tests::small_followup_shape(),
            },
        )
        .unwrap();
    let created = load_task(&db, &result.created_task_id.unwrap());
    assert_eq!(created.project_id, None);
}
