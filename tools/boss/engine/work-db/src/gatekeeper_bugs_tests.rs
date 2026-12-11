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
    db.gatekeeper_boss_bug(binding, true, GatekeeperBugAction::Search { query: None })
        .unwrap()
}

#[test]
fn mode_off_refuses_search_and_filing_without_creating_a_chore() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let binding = turn(&db, &product.id, "Repair decision");
    let before = open_items(&db.connect().unwrap(), &product.id).unwrap();
    for action in [
        GatekeeperBugAction::Search { query: None },
        report("Fix repair accounting"),
    ] {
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
    let err = db
        .gatekeeper_boss_bug(&binding, true, report("Accounting defect"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("stale"), "{err}");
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
#[test]
fn terminal_paths_keep_the_filed_bug_name_and_their_transition_reason() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);

    let deadline_binding = turn(&db, &boss.id, "Repair decision");
    search(&db, &deadline_binding);
    db.gatekeeper_boss_bug(&deadline_binding, true, report("Deadline path accounting defect"))
        .unwrap();
    db.promote_overdue_gatekeeper_events(boss_engine_utils::epoch_time::now_epoch_secs() + 60, 0, 0)
        .unwrap();
    let deadline = db.gatekeeper_event_detail(&deadline_binding.event_id).unwrap();
    let summary = deadline.event.decision_summary.unwrap();
    assert!(summary.contains("deadline elapsed"), "{summary}");
    assert!(
        summary.contains("Filed bug: Deadline path accounting defect"),
        "{summary}"
    );

    let supersede_binding = turn(&db, &boss.id, "Superseded repair decision");
    search(&db, &supersede_binding);
    db.gatekeeper_boss_bug(&supersede_binding, true, report("Supersede path accounting defect"))
        .unwrap();
    let event = db.gatekeeper_event_detail(&supersede_binding.event_id).unwrap().event;
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    crate::gatekeeper::supersede_active_events_for_execution_in_tx(&tx, &event.execution_id, &now_string()).unwrap();
    tx.commit().unwrap();
    drop(conn);
    let superseded = db.gatekeeper_event_detail(&supersede_binding.event_id).unwrap();
    let summary = superseded.event.decision_summary.unwrap();
    assert!(summary.contains("Superseded by newer gatekeeper event"), "{summary}");
    assert!(
        summary.contains("Filed bug: Supersede path accounting defect"),
        "{summary}"
    );
}

#[test]
fn vocabulary_filter_allows_product_component_names() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let binding = turn(&db, &boss.id, "Repair decision");
    search(&db, &binding);

    let GatekeeperBugAction::File { mut report } =
        report("Operator question cards are not withdrawn when the gatekeeper event is superseded")
    else {
        unreachable!()
    };
    report.observed = "The coordinator leaves operator question cards open for a chore after supersession.".into();
    report.expected = "The gatekeeper and operator surfaces agree on the chore state.".into();
    assert!(validate_report(&report).is_ok());
    let detail = db
        .gatekeeper_boss_bug(&binding, true, GatekeeperBugAction::File { report: report.clone() })
        .unwrap();
    assert!(
        detail
            .actions
            .iter()
            .any(|action| action.action_kind == Kind::FileBossBug)
    );

    report.observed = "The operator asked the coordinator to handle this event.".into();
    assert!(validate_report(&report).is_err());
    report.observed = "The coordinator leaves the chore open.".into();
    report.evidence = "Short selector T12 leaked into the brief.".into();
    assert!(validate_report(&report).is_err());
}

#[test]
fn search_is_bounded_and_matches_name_and_description() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let oldest = create_test_chore(&db, &boss.id, "Oldest unique defect");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET created_at = '1' WHERE id = ?1", [&oldest.id])
        .unwrap();
    for n in 0..60 {
        let item = create_test_chore(&db, &boss.id, &format!("Bulk defect {n}"));
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET description = ?2 WHERE id = ?1",
                params![item.id, format!("needle {}", "x".repeat(4096))],
            )
            .unwrap();
    }
    let body_match = create_test_chore(&db, &boss.id, "Unrelated title");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET description = 'A unique-search-token appears in this body.' WHERE id = ?1",
            [&body_match.id],
        )
        .unwrap();
    let binding = turn(&db, &boss.id, "Repair decision");
    let detail = db
        .gatekeeper_boss_bug(
            &binding,
            true,
            GatekeeperBugAction::Search {
                query: Some("NEEDLE".into()),
            },
        )
        .unwrap();
    let search = detail
        .actions
        .iter()
        .find(|action| action.action_kind == Kind::SearchBossBugs)
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(&search.detail_json).unwrap();
    assert_eq!(data["result_count"], SEARCH_RESULT_LIMIT);
    assert_eq!(data["total_matches"], 60);
    assert_eq!(data["truncated"], true);
    assert!(
        data["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|candidate| candidate.get("description").is_none())
    );
    assert!(
        search.detail_json.len() < 20_000,
        "bounded search output was {} bytes",
        search.detail_json.len()
    );

    let body_match_search = db
        .gatekeeper_boss_bug(
            &binding,
            true,
            GatekeeperBugAction::Search {
                query: Some("unique-search-token".into()),
            },
        )
        .unwrap();
    let search = body_match_search
        .actions
        .iter()
        .rev()
        .find(|action| action.action_kind == Kind::SearchBossBugs)
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(&search.detail_json).unwrap();
    assert_eq!(data["total_matches"], 1);
    assert_eq!(data["candidates"][0]["id"], body_match.id);

    let unfiltered = db
        .gatekeeper_boss_bug(&binding, true, GatekeeperBugAction::Search { query: None })
        .unwrap();
    let search = unfiltered
        .actions
        .iter()
        .rev()
        .find(|action| action.action_kind == Kind::SearchBossBugs)
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(&search.detail_json).unwrap();
    assert_eq!(data["truncated"], true);
    assert!(
        !data["result_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id.as_str() == Some(oldest.id.as_str())),
        "the oldest open item must fall outside the bounded page so chore show can still link it"
    );
    let linked = db
        .gatekeeper_boss_bug(
            &binding,
            true,
            GatekeeperBugAction::Duplicate {
                task_id: oldest.id.clone(),
                reason: "Inspected the truncated miss with chore show.".into(),
            },
        )
        .unwrap();
    assert!(
        linked
            .actions
            .iter()
            .any(|action| action.action_kind == Kind::LinkBossBug && action.target_id == oldest.id)
    );
}

#[test]
fn search_staleness_ignores_description_edits_and_items_leaving_the_open_set() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let edited = create_test_chore(&db, &boss.id, "Existing defect");
    let binding = turn(&db, &boss.id, "Repair decision");
    search(&db, &binding);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET description = 'Edited after the search.' WHERE id = ?1",
            [&edited.id],
        )
        .unwrap();
    assert!(
        db.gatekeeper_boss_bug(&binding, true, report("First accounting defect"))
            .is_ok()
    );

    let closing = create_test_chore(&db, &boss.id, "Closing defect");
    let second_binding = turn(&db, &boss.id, "Second repair decision");
    search(&db, &second_binding);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&closing.id])
        .unwrap();
    assert!(
        db.gatekeeper_boss_bug(&second_binding, true, report("Second accounting defect"))
            .is_ok()
    );
}
#[test]
fn unavailable_withdrawal_and_operator_override_keep_the_filed_bug_outcome() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);

    let unavailable = turn(&db, &boss.id, "Unavailable decision");
    search(&db, &unavailable);
    db.gatekeeper_boss_bug(&unavailable, true, report("Unavailable path accounting defect"))
        .unwrap();
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    let summary = db
        .gatekeeper_event_detail(&unavailable.event_id)
        .unwrap()
        .event
        .decision_summary
        .unwrap();
    assert!(summary.contains("background coordinator unavailable"), "{summary}");
    assert!(
        summary.contains("Filed bug: Unavailable path accounting defect"),
        "{summary}"
    );

    let withdrawn = turn(&db, &boss.id, "Withdrawn decision");
    search(&db, &withdrawn);
    db.gatekeeper_boss_bug(&withdrawn, true, report("Withdrawal path accounting defect"))
        .unwrap();
    let event = db.gatekeeper_event_detail(&withdrawn.event_id).unwrap().event;
    let question_id = "oq_bug_outcome_withdrawal";
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, question_json, status, created_at)
         VALUES (?1, ?2, ?3, '{\"text\":\"Continue?\",\"answer_type\":{\"kind\":\"yes_no\"}}', 'pending_gatekeeper', ?4)",
        params![question_id, event.work_item_id, event.execution_id, now_string()],
    )
    .unwrap();
    conn.execute(
        "UPDATE gatekeeper_events SET operator_question_id = ?2 WHERE id = ?1",
        params![withdrawn.event_id, question_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE operator_questions
         SET status = 'withdrawn', withdrawn_reason = 'task_not_parkable'
         WHERE id = ?1",
        [question_id],
    )
    .unwrap();
    drop(conn);
    let summary = db
        .gatekeeper_event_detail(&withdrawn.event_id)
        .unwrap()
        .event
        .decision_summary
        .unwrap();
    assert!(summary.contains("question withdrawn: task_not_parkable"), "{summary}");
    assert!(
        summary.contains("Filed bug: Withdrawal path accounting defect"),
        "{summary}"
    );

    let overridden = turn(&db, &boss.id, "Operator overridden decision");
    search(&db, &overridden);
    db.gatekeeper_boss_bug(&overridden, true, report("Operator path accounting defect"))
        .unwrap();
    let event = db.gatekeeper_event_detail(&overridden.event_id).unwrap().event;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET deleted_at = ?2 WHERE id = ?1",
            params![event.work_item_id, now_string()],
        )
        .unwrap();
    let summary = db
        .gatekeeper_event_detail(&overridden.event_id)
        .unwrap()
        .event
        .decision_summary
        .unwrap();
    assert!(summary.contains("Superseded by an operator edit"), "{summary}");
    assert!(
        summary.contains("Filed bug: Operator path accounting defect"),
        "{summary}"
    );
}

#[test]
fn read_time_outcome_enrichment_repairs_legacy_terminal_summaries() {
    let (_dir, db) = open_db();
    let boss = create_test_product(&db);
    let binding = turn(&db, &boss.id, "Repair decision");
    search(&db, &binding);
    db.gatekeeper_boss_bug(&binding, true, report("Legacy terminal accounting defect"))
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET decision_summary = 'legacy terminal reason' WHERE id = ?1",
            [&binding.event_id],
        )
        .unwrap();
    let summary = db
        .gatekeeper_event_detail(&binding.event_id)
        .unwrap()
        .event
        .decision_summary
        .unwrap();
    assert!(summary.contains("legacy terminal reason"), "{summary}");
    assert!(
        summary.contains("Filed bug: Legacy terminal accounting defect"),
        "{summary}"
    );
}
