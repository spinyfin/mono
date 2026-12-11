use super::*;
use crate::test_support::{
    create_ready_chore_execution, create_test_chore, create_test_product, create_test_product_named, open_db,
};
use boss_protocol::{BossBugComponent, GatekeeperResolution, GatekeeperTriggerKind, ReasoningMode};

fn turn(db: &WorkDb, product: &str, name: &str) -> GatekeeperBinding {
    let task = create_test_chore(db, product, name);
    let execution = create_ready_chore_execution(db, task.id.clone());
    db.start_execution_run(&execution.id, "worker", "session", "lease", "workspace", "/tmp/fixture")
        .unwrap();
    db.enqueue_gatekeeper_live_signal(
        &execution.id,
        GatekeeperTriggerKind::LiveBlocked,
        r#"{"failure_reason":"new_head_sha_inflight","attempt_id":"attempt_original"}"#,
    )
    .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    GatekeeperBinding {
        event_id: event.id,
        spawn_token: "session".into(),
    }
}

fn report(name: &str) -> GatekeeperBugAction {
    GatekeeperBugAction::File {
        report: Box::new(
            GatekeeperBugReport::builder()
                .name(name)
                .component(BossBugComponent::Engine)
                .observed("Superseded CI repair attempts consume the repair allowance.")
                .expected("Count only attempts that tested the failing head.")
                .evidence(
                    r#"Event payload: {"failure_reason":"new_head_sha_inflight","attempt_id":"attempt_original"}"#,
                )
                .dedup_reason("Reviewed every open Boss item; none covers superseded repair accounting.")
                .effort(EffortLevel::Small)
                .effort_matched_rule("rule 7")
                .effort_reasons("A localized accounting correction.")
                .reasoning(ReasoningMode::Standard)
                .build(),
        ),
    }
}

fn search(db: &WorkDb, binding: &GatekeeperBinding) -> GatekeeperEventDetail {
    db.gatekeeper_boss_bug(binding, true, GatekeeperBugAction::Search)
        .unwrap()
}

#[test]
fn mode_off_refuses_search_and_filing_without_creating_a_chore() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let binding = turn(&db, &product.id, "Repair decision");
    let before = open_items(&db.connect().unwrap(), &product.id).unwrap();
    for action in [GatekeeperBugAction::Search, report("Fix repair accounting")] {
        assert!(
            db.gatekeeper_boss_bug(&binding, false, action)
                .unwrap_err()
                .to_string()
                .contains("coordinator.direct_developer_mode")
        );
    }
    assert_eq!(open_items(&db.connect().unwrap(), &product.id).unwrap(), before);
    assert!(
        db.list_gatekeeper_actions_for_event(&binding.event_id)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn duplicate_is_referenced_without_new_work_or_edits() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let existing = create_test_chore(&db, &product.id, "Correct repair accounting");
    let binding = turn(&db, &product.id, "Repair decision");
    let before = open_items(&db.connect().unwrap(), &product.id).unwrap();
    let found = search(&db, &binding);
    assert!(found.actions.iter().any(|a| a.detail_json.contains(&existing.id)));
    let detail = db
        .gatekeeper_boss_bug(
            &binding,
            true,
            GatekeeperBugAction::Duplicate {
                task_id: existing.id.clone(),
                reason: "Already covers superseded attempts.".into(),
            },
        )
        .unwrap();
    assert!(
        detail
            .actions
            .iter()
            .any(|a| a.action_kind == Kind::LinkBossBug && a.target_id == existing.id)
    );
    assert!(detail.event.decision_summary.unwrap().contains(&existing.name));
    assert_eq!(open_items(&db.connect().unwrap(), &product.id).unwrap(), before);
}

#[test]
fn new_defect_autostarts_in_boss_with_evidence_and_survives_resolution() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let other = create_test_product_named(&db, "Other");
    let binding = turn(&db, &other.id, "Repair decision");
    search(&db, &binding);
    let detail = db
        .gatekeeper_boss_bug(&binding, true, report("Correct repair accounting"))
        .unwrap();
    let action = detail
        .actions
        .iter()
        .find(|a| a.action_kind == Kind::FileBossBug)
        .unwrap();
    let task = query_task(&db.connect().unwrap(), &action.target_id).unwrap().unwrap();
    assert_eq!(task.product_id, boss.id);
    assert_eq!(task.kind, TaskKind::Chore);
    assert!(task.autostart);
    assert_eq!(task.reasoning, Some(ReasoningMode::Standard));
    assert_eq!(task.effort_level, Some(EffortLevel::Small));
    assert_eq!(task.effort_matched_rule.as_deref(), Some("rule 7"));
    assert!(
        task.description
            .contains(r#"{"failure_reason":"new_head_sha_inflight","attempt_id":"attempt_original"}"#)
    );
    assert!(task.description.contains("Do not suppress errors"));
    assert!(
        task.description
            .contains("Count only attempts that tested the failing head.")
    );
    assert!(
        db.gatekeeper_boss_bug(&binding, true, report("Duplicate retry"))
            .unwrap_err()
            .to_string()
            .contains("already filed")
    );
    let resolved = db
        .resolve_gatekeeper_event(
            &binding,
            "Repair decision handled.",
            GatekeeperResolution::ReBrief {
                description: "Retry the failing check and report the result.".into(),
            },
        )
        .unwrap();
    assert!(
        resolved
            .event
            .decision_summary
            .unwrap()
            .contains("Filed bug: Correct repair accounting")
    );
    assert_eq!(open_items(&db.connect().unwrap(), &boss.id).unwrap().len(), 1);
}

#[test]
fn cap_is_durable_visible_and_does_not_consume_duplicates() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    for n in 0..DAILY_LIMIT {
        let binding = turn(&db, &boss.id, &format!("Repair decision {n}"));
        search(&db, &binding);
        let detail = db
            .gatekeeper_boss_bug(&binding, true, report(&format!("Accounting defect {n}")))
            .unwrap();
        assert!(detail.actions.iter().any(|a| a.action_kind == Kind::FileBossBug));
    }
    let binding = turn(&db, &boss.id, "Another repair decision");
    search(&db, &binding);
    let before = open_items(&db.connect().unwrap(), &boss.id).unwrap();
    let detail = db
        .gatekeeper_boss_bug(&binding, true, report("Another accounting defect"))
        .unwrap();
    let action = detail
        .actions
        .iter()
        .find(|a| a.action_kind == Kind::BossBugLimit)
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(&action.detail_json).unwrap();
    assert_eq!(data["count"], DAILY_LIMIT);
    assert_eq!(data["limit"], DAILY_LIMIT);
    assert!(detail.event.decision_summary.unwrap().contains("daily cap reached"));
    assert_eq!(open_items(&db.connect().unwrap(), &boss.id).unwrap(), before);
    let existing = before.iter().find(|i| i["name"] == "Accounting defect 0").unwrap();
    db.gatekeeper_boss_bug(
        &binding,
        true,
        GatekeeperBugAction::Duplicate {
            task_id: existing["id"].as_str().unwrap().into(),
            reason: "Same defect.".into(),
        },
    )
    .unwrap();
    assert!(
        db.gatekeeper_event_detail(&binding.event_id)
            .unwrap()
            .actions
            .iter()
            .any(|a| a.action_kind == Kind::BossBugLimit)
    );
}

#[test]
fn missing_or_stale_search_and_cross_product_duplicate_are_refused() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let other = create_test_product_named(&db, "Other");
    let unrelated = create_test_chore(&db, other.id, "Other defect");
    let binding = turn(&db, &boss.id, "Repair decision");
    assert!(
        db.gatekeeper_boss_bug(&binding, true, report("Accounting defect"))
            .is_err()
    );
    search(&db, &binding);
    create_test_chore(&db, &boss.id, "New concurrent bug");
    assert!(
        db.gatekeeper_boss_bug(&binding, true, report("Accounting defect"))
            .unwrap_err()
            .to_string()
            .contains("stale")
    );
    search(&db, &binding);
    assert!(
        db.gatekeeper_boss_bug(
            &binding,
            true,
            GatekeeperBugAction::Duplicate {
                task_id: unrelated.id,
                reason: "Not a Boss bug.".into(),
            }
        )
        .is_err()
    );
    let wrong_session = GatekeeperBinding {
        event_id: binding.event_id,
        spawn_token: "retired".into(),
    };
    assert!(
        db.gatekeeper_boss_bug(&wrong_session, true, report("Accounting defect"))
            .is_err()
    );
}

#[test]
fn ci_judgement_turn_can_file_without_opening_generic_mutations() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let binding = turn(&db, &boss.id, "Repair decision");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET trigger_kind = 'ci_exhausted_budget' WHERE id = ?1",
            [&binding.event_id],
        )
        .unwrap();
    search(&db, &binding);
    db.gatekeeper_boss_bug(&binding, true, report("Accounting defect"))
        .unwrap();
    assert!(
        db.apply_gatekeeper_mutation(
            &binding,
            boss_protocol::FrontendRequest::CreateChore {
                input: CreateChoreInput::builder()
                    .product_id(boss.id)
                    .name("Unscoped creation")
                    .build(),
            },
            |_| false
        )
        .is_err()
    );
}

#[test]
fn same_title_is_linked_even_when_filing_was_requested() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let existing = create_test_chore(&db, &boss.id, "Accounting defect");
    let binding = turn(&db, &boss.id, "Repair decision");
    search(&db, &binding);
    let before = open_items(&db.connect().unwrap(), &boss.id).unwrap();
    let detail = db
        .gatekeeper_boss_bug(&binding, true, report(" accounting DEFECT "))
        .unwrap();
    assert!(
        detail
            .actions
            .iter()
            .any(|a| a.action_kind == Kind::LinkBossBug && a.target_id == existing.id)
    );
    assert_eq!(open_items(&db.connect().unwrap(), &boss.id).unwrap(), before);
}

#[test]
fn previous_utc_day_does_not_spend_todays_allowance() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let yesterday = boss_engine_utils::epoch_time::now_epoch_secs() / 86400 - 1;
    db.set_metadata(
        &format!("bg_coordinator.bugs.day.{yesterday}"),
        &DAILY_LIMIT.to_string(),
    )
    .unwrap();
    let binding = turn(&db, &boss.id, "Repair decision");
    search(&db, &binding);
    let detail = db
        .gatekeeper_boss_bug(&binding, true, report("Accounting defect"))
        .unwrap();
    let filed = detail
        .actions
        .iter()
        .find(|a| a.action_kind == Kind::FileBossBug)
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(&filed.detail_json).unwrap();
    assert_eq!(data["count"], 1);
}

#[test]
fn empty_evidence_and_max_effort_cannot_create_work() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let binding = turn(&db, &boss.id, "Repair decision");
    search(&db, &binding);
    let before = open_items(&db.connect().unwrap(), &boss.id).unwrap();
    let GatekeeperBugAction::File { mut report } = report("Accounting defect") else {
        unreachable!()
    };
    report.evidence.clear();
    assert!(
        db.gatekeeper_boss_bug(&binding, true, GatekeeperBugAction::File { report: report.clone() })
            .is_err()
    );
    report.evidence = "failure_reason=new_head_sha_inflight".into();
    report.effort = EffortLevel::Max;
    assert!(
        db.gatekeeper_boss_bug(&binding, true, GatekeeperBugAction::File { report })
            .is_err()
    );
    assert_eq!(open_items(&db.connect().unwrap(), &boss.id).unwrap(), before);
}
