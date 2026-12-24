use super::gatekeeper_routing_tests::{load_task, sample_question};
use super::*;
use crate::test_support::{
    create_ready_chore_execution, create_test_chore, create_test_product, create_test_product_named, open_db,
};
use boss_protocol::{FollowupMemberOverride, FollowupShapeAssessment, GatekeeperFollowupAction};

fn triage_fixture(
    kind: &str,
    description: &str,
) -> (
    WorkDb,
    crate::gatekeeper_guard::GatekeeperBinding,
    String,
    String,
    tempfile::TempDir,
) {
    triage_fixture_with_placement(Some(kind), description, false, None)
}

fn triage_fixture_with_placement(
    kind: Option<&str>,
    description: &str,
    in_project: bool,
    effort: Option<&str>,
) -> (
    WorkDb,
    crate::gatekeeper_guard::GatekeeperBinding,
    String,
    String,
    tempfile::TempDir,
) {
    let (dir, db) = open_db();
    let product = create_test_product(&db);
    let origin = create_test_chore(&db, product.id, "Origin");
    if in_project {
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(&origin.product_id)
                    .name("Origin project")
                    .build(),
            )
            .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE tasks SET project_id = ?2 WHERE id = ?1",
                params![origin.id, project.id],
            )
            .unwrap();
    }
    let execution = create_ready_chore_execution(&db, &origin.id);
    let payload = serde_json::json!({
        "proposed_name": "Improve attention filing", "proposed_description": description,
        "proposed_work_kind": kind, "proposed_effort": effort, "rationale": "Unfixed follow-on work"
    })
    .to_string();
    let result = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &origin.id,
                kind: boss_protocol::ProposalKind::FollowupTask,
                payload_json: &payload,
                idempotency_key: "shape",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                bg_coordinator_followup_triage: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    let event = db.list_gatekeeper_events_for_item(&origin.id).unwrap().remove(0);
    db.mark_gatekeeper_event_evaluating(&event.id, Some("shape-token"))
        .unwrap()
        .unwrap();
    (
        db,
        crate::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "shape-token".into(),
        },
        result.proposal.id,
        origin.id,
        dir,
    )
}

fn large_shape() -> FollowupShapeAssessment {
    FollowupShapeAssessment {
        estimated_pr_count: 5,
        estimated_file_count: 86,
        single_pr_file_target: 25,
        rationale:
            "Newtype first, database entry points second, engine callers crate by crate; source footprint 86 files"
                .into(),
    }
}

#[test]
fn multi_pr_task_becomes_project_with_parked_design_seed_and_audit() {
    let (db, binding, proposal, origin, _dir) = triage_fixture(
        "task",
        "About 86 files across several ordered PRs: newtype first, database entry points, then engine callers crate by crate.",
    );
    let result = db
        .triage_followup_proposal(
            &binding,
            &proposal,
            GatekeeperFollowupAction::Accept {
                overrides: Default::default(),
                reason: None,
                shape: large_shape(),
            },
        )
        .unwrap();
    let seed = load_task(&db, &result.created_task_id.unwrap());
    assert_eq!(seed.kind, TaskKind::Design);
    assert!(!seed.autostart);
    assert!(seed.description.contains("86 files"));
    let project = db.get_project(seed.project_id.as_deref().unwrap()).unwrap();
    assert_eq!(project.name, "Improve attention filing");
    let proposals = db.list_worker_proposals(None, Some(&origin), None, None, None).unwrap();
    let reason = proposals[0].decision_reason.as_deref().unwrap();
    assert!(reason.contains("5 PR(s), 86 changed files"), "{reason}");
    assert!(reason.contains("task -> project"), "{reason}");
    let digest = db.gatekeeper_digest(Some(&seed.product_id), 10).unwrap();
    assert!(serde_json::to_string(&digest).unwrap().contains("Shape check:"));
}

#[test]
fn single_pr_chore_is_unchanged_and_single_pr_project_becomes_chore() {
    for kind in ["chore", "project"] {
        let (db, binding, proposal, _, _dir) = triage_fixture(kind, "Improve one parser and its tests in four files.");
        let result = db
            .triage_followup_proposal(
                &binding,
                &proposal,
                GatekeeperFollowupAction::Accept {
                    overrides: Default::default(),
                    reason: None,
                    shape: small_followup_shape(),
                },
            )
            .unwrap();
        let task = load_task(&db, &result.created_task_id.unwrap());
        assert_eq!(task.kind, TaskKind::Chore);
        assert_eq!(task.name, "Improve attention filing");
        assert!(task.project_id.is_none());
        assert!(!task.autostart);
    }
}

#[test]
fn oversized_single_pr_is_split_and_invalid_assessment_does_not_consume_proposal() {
    let (db, binding, proposal, _, _dir) = triage_fixture("task", "Touch 26 files to update the entry points.");
    let mut shape = small_followup_shape();
    shape.estimated_file_count = 0;
    assert!(
        db.triage_followup_proposal(
            &binding,
            &proposal,
            GatekeeperFollowupAction::Accept {
                overrides: Default::default(),
                reason: None,
                shape: shape.clone(),
            }
        )
        .is_err()
    );
    shape.estimated_file_count = 26;
    let result = db
        .triage_followup_proposal(
            &binding,
            &proposal,
            GatekeeperFollowupAction::Accept {
                overrides: Default::default(),
                reason: None,
                shape,
            },
        )
        .unwrap();
    assert_eq!(load_task(&db, &result.created_task_id.unwrap()).kind, TaskKind::Design);
}

#[test]
fn forwarded_multi_pr_task_explains_project_and_yes_or_no_preserves_that_shape() {
    for yes in [true, false] {
        let (db, binding, proposal, _, _dir) =
            triage_fixture("task", "86 files: newtype, database, then callers in ordered PRs.");
        let result = db
            .triage_followup_proposal(
                &binding,
                &proposal,
                GatekeeperFollowupAction::Forward {
                    overrides: FollowupMemberOverride::default(),
                    shape: large_shape(),
                    question: Box::new(sample_question("Approve improving attention filing?")),
                },
            )
            .unwrap();
        let id = result.created_task_id.unwrap();
        let seed = load_task(&db, &id);
        assert_eq!(seed.kind, TaskKind::Design);
        let question = seed.operator_question.unwrap();
        assert!(question.explanation.contains("project with a design seed"));
        assert!(question.explanation.contains("86 changed files"));
        db.answer_operator_question(&id, boss_protocol::OperatorAnswer::YesNo { value: yes })
            .unwrap();
        let after = load_task(&db, &id);
        assert!(!after.autostart);
        assert_eq!(after.status, if yes { TaskStatus::Todo } else { TaskStatus::Archived });
        let project = db.get_project(after.project_id.as_deref().unwrap()).unwrap();
        assert_eq!(
            project.status,
            if yes {
                boss_protocol::ProjectStatus::Planned
            } else {
                boss_protocol::ProjectStatus::Archived
            }
        );
    }
}

#[test]
fn contradictory_or_oversized_placement_overrides_are_refused_on_accept_and_forward() {
    let (db, binding, proposal, origin, _dir) = triage_fixture("task", "86 files across ordered PRs.");
    let product_id = load_task(&db, &origin).product_id;
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product_id)
                .name("Existing project")
                .no_design_task(true)
                .build(),
        )
        .unwrap();
    let other_product = create_test_product_named(&db, "Other product");
    let multi_pr = FollowupMemberOverride {
        project_id: Some(project.id),
        ..Default::default()
    };
    let detached_task = FollowupMemberOverride {
        no_project: true,
        work_kind: Some("task".into()),
        ..Default::default()
    };
    let cross_product_task = FollowupMemberOverride {
        product_id: Some(other_product.id),
        work_kind: Some("task".into()),
        ..Default::default()
    };
    let cases = [
        (multi_pr, large_shape(), "drop project_id"),
        (detached_task, small_followup_shape(), "cannot combine no_project"),
        (
            cross_product_task,
            small_followup_shape(),
            "requires an explicit project_id",
        ),
    ];
    for (overrides, shape, expected) in cases {
        for action in [
            GatekeeperFollowupAction::Accept {
                overrides: overrides.clone(),
                reason: None,
                shape: shape.clone(),
            },
            GatekeeperFollowupAction::Forward {
                overrides: overrides.clone(),
                shape: shape.clone(),
                question: Box::new(sample_question("Approve improving attention filing?")),
            },
        ] {
            let error = db.triage_followup_proposal(&binding, &proposal, action).unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{expected}: {error:#}");
        }
    }
}

#[test]
fn human_acceptance_of_project_followup_creates_design_seed() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let origin = create_test_chore(&db, product.id.clone(), "Origin");
    let (attention, _) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&origin.id)
                .source_kind("task_transcript")
                .source_task_id(&origin.id)
                .proposed_name("Typed attention filing")
                .proposed_work_kind("project")
                .proposed_description("Newtype first, then database entry points and callers in ordered PRs.")
                .build(),
        )
        .unwrap();
    let group = db.answer_attention(&attention.id, None, false, false).unwrap();
    let checker = crate::pr_state::FakePrStateChecker::always(crate::pr_state::PrOpenState::Open);
    let result = db
        .action_attention_group(&group.id, false, &Default::default(), &checker)
        .unwrap();
    let seed = load_task(&db, &result.produced_work_item_ids[0]);
    assert_eq!(seed.kind, TaskKind::Design);
    assert!(seed.description.contains("ordered PRs"));
    let project = db.get_project(seed.project_id.as_deref().unwrap()).unwrap();
    assert_eq!(project.product_id, product.id);
    assert_eq!(project.name, "Typed attention filing");
}

#[test]
fn unspecified_kind_retains_origin_project_on_accept_and_forward() {
    for forward in [false, true] {
        let (db, binding, proposal, origin, _dir) =
            triage_fixture_with_placement(None, "Improve one parser.", true, None);
        let action = if forward {
            GatekeeperFollowupAction::Forward {
                overrides: Default::default(),
                shape: small_followup_shape(),
                question: Box::new(sample_question("Approve improving the parser?")),
            }
        } else {
            GatekeeperFollowupAction::Accept {
                overrides: Default::default(),
                reason: None,
                shape: small_followup_shape(),
            }
        };
        let result = db.triage_followup_proposal(&binding, &proposal, action).unwrap();
        let task = load_task(&db, &result.created_task_id.unwrap());
        assert_eq!(task.kind, TaskKind::ProjectTask);
        assert_eq!(task.project_id, load_task(&db, &origin).project_id);
        assert!(task.project_id.is_some());
        if forward {
            assert!(
                task.operator_question
                    .unwrap()
                    .explanation
                    .contains("container is a task")
            );
        }
    }
}

#[test]
fn project_seed_retains_proposed_effort_and_honors_override() {
    for override_effort in [None, Some(boss_protocol::EffortLevel::Max)] {
        let (db, binding, proposal, _, _dir) = triage_fixture_with_placement(
            Some("task"),
            "Migrate callers across multiple PRs.",
            false,
            Some("large"),
        );
        let result = db
            .triage_followup_proposal(
                &binding,
                &proposal,
                GatekeeperFollowupAction::Accept {
                    overrides: FollowupMemberOverride {
                        effort: override_effort.map(|effort| effort.to_string()),
                        ..Default::default()
                    },
                    reason: None,
                    shape: large_shape(),
                },
            )
            .unwrap();
        let seed = load_task(&db, &result.created_task_id.unwrap());
        assert_eq!(
            seed.effort_level,
            Some(override_effort.unwrap_or(boss_protocol::EffortLevel::Large))
        );
    }
}
