use super::*;
use boss_protocol::{
    OperatorAnswer, ProjectPlanConvergence, ProjectPlanConvergenceSummary, ProjectPlanSimplerApproach,
};

fn assessment() -> ProjectPlanConvergence {
    ProjectPlanConvergence {
        trend: "Findings stayed open while the plan grew.".into(),
        cause: "Proving every flagged path executed adds counters and rare-switch rules.".into(),
        cost_assessment: "Existing enabled-duration records are enough for the cleanup goal.".into(),
        simpler_approach: Some(ProjectPlanSimplerApproach {
            description: "Use existing enabled-duration records for flag cleanup eligibility.".into(),
            gives_up: "No proof that every flagged path executed.".into(),
            dropped_requirement: "Execution proof for every flag.".into(),
        }),
        no_simpler_approach: None,
        summary: Some(ProjectPlanConvergenceSummary {
            cause: "Proving every flagged path ran keeps adding rules.".into(),
            approach: Some("Existing records already show when a flag is safe to remove.".into()),
            gives_up: Some("Proof that every flagged path ran.".into()),
            no_simpler_approach: None,
        }),
    }
}

fn resolve(db: &WorkDb, design: &str, resolution: GatekeeperResolution) {
    let binding = claim_review_event(db, design);
    db.resolve_structured_gatekeeper_event(&binding, &review_outcome("Review complete."), resolution)
        .unwrap();
}

fn send_findings(db: &WorkDb, design: &str) {
    resolve(
        db,
        design,
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::RequestChanges,
            findings: vec!["Execution counters require a rare-path policy.".into()],
            question: None,
        },
    );
}

fn current(db: &WorkDb, design: &str) -> ProjectPlanRecord {
    db.project_plan_for_design_task(design).unwrap().unwrap()
}

fn answer(db: &WorkDb, design: &str, answer: OperatorAnswer) {
    db.answer_operator_question_from(
        &current(db, design).review.escalation_question_id.unwrap(),
        answer,
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
}

#[test]
fn second_review_prompt_has_findings_and_sizes_across_an_owner_reset() {
    let (_dir, db, design, execution) = fixture();
    for round in 1..=3 {
        let mut plan = plan(&format!("Attempt {round}"));
        plan.entries[0].estimated_changed_lines = round * 100;
        submit_with_bg(&db, &design, &execution, &plan, &format!("round-{round}"));
        let event = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
        let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json).unwrap();
        let guidance = db.project_plan_convergence_guidance(&event).unwrap();
        if round == 1 {
            assert!(guidance.is_empty());
        } else {
            assert!(guidance.starts_with("Before detailed checks"));
            assert_eq!(
                payload["prior_rounds"][0]["findings"][0],
                "Execution counters require a rare-path policy."
            );
            assert_eq!(payload["prior_rounds"][0]["plan_size"]["estimated_changed_lines"], 100);
        }
        if round == 3 {
            db.set_project_plan_convergence_review(false).unwrap();
        }
        send_findings(&db, &design);
    }
    db.set_project_plan_convergence_review(true).unwrap();
    answer(&db, &design, OperatorAnswer::YesNo { value: false });
    // Simulate pre-upgrade records: recover each footprint from its own event,
    // not from the latest stored plan after the owner's reset.
    let mut history = current(&db, &design).review.history;
    for round in &mut history {
        round.plan_size = None;
    }
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET review_history_json = ?2 WHERE design_task_id = ?1",
            params![design, serde_json::to_string(&history).unwrap()],
        )
        .unwrap();
    submit_with_bg(&db, &design, &execution, &plan("After reset"), "after-reset");
    let event = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
    let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json).unwrap();
    assert_eq!(payload["review_round"], 1);
    for (index, lines) in [100, 200, 300].into_iter().enumerate() {
        assert_eq!(
            payload["prior_rounds"][index]["plan_size"]["estimated_changed_lines"],
            lines
        );
        assert_eq!(payload["prior_rounds"][index]["plan_size"]["rows"], 1);
    }
    assert!(
        db.project_plan_convergence_guidance(&event)
            .unwrap()
            .contains("ALL prior_rounds")
    );
    db.set_project_plan_convergence_review(false).unwrap();
    assert!(db.project_plan_convergence_guidance(&event).unwrap().is_empty());
}

#[test]
fn early_escalation_with_findings_delivers_owner_direction_and_resumes_live_design() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("First"), "first");
    send_findings(&db, &design);
    submit_with_bg(&db, &design, &execution, &plan("Second"), "second");
    resolve(
        &db,
        &design,
        GatekeeperResolution::ProjectPlanConvergenceEscalation {
            assessment: assessment(),
            findings: vec![
                "Execution counters are incomplete.".into(),
                "Rollback test missing.".into(),
            ],
        },
    );
    let before = current(&db, &design);
    assert_eq!(before.review.round, 2);
    assert_eq!(before.review.status, ProjectPlanReviewStatus::Escalated);
    assert_eq!(before.review.findings.len(), 2);
    let question = db.list_operator_questions(&design).unwrap().pop().unwrap().question;
    assert!(question.explanation.contains(&assessment().cause));
    assert!(
        question
            .explanation
            .contains("No proof that every flagged path executed.")
    );
    assert!(!task(&db, &design).description.contains("Owner direction:"));
    assert!(
        db.answer_operator_question_from(
            &question.id,
            OperatorAnswer::MultipleChoice {
                value: boss_plan_review::SIMPLIFY.into()
            },
            db.pr_state_checker.as_ref(),
            "bg_coordinator",
            None,
            false,
        )
        .is_err()
    );
    assert_eq!(current(&db, &design).review.status, ProjectPlanReviewStatus::Escalated);
    // A switch toggle must not strand a choice already offered to the owner.
    db.set_project_plan_convergence_review(false).unwrap();
    answer(
        &db,
        &design,
        OperatorAnswer::MultipleChoice {
            value: boss_plan_review::SIMPLIFY.into(),
        },
    );
    let after = current(&db, &design);
    assert_eq!(
        after.plan, before.plan,
        "the reviewer and answer handler do not rewrite the plan"
    );
    assert_eq!(after.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert_eq!(after.review.round, 0);
    let design = task(&db, &design);
    assert_eq!(design.status, TaskStatus::Active);
    assert!(
        design
            .description
            .contains("Owner direction: Use existing enabled-duration records")
    );
    assert!(
        design
            .description
            .contains("Earlier findings about the dropped requirement no longer apply")
    );
    assert!(design.description.contains("address unrelated findings"));
    assert!(
        after
            .review
            .summary
            .unwrap()
            .contains("No proof that every flagged path executed.")
    );
}

#[test]
fn convergence_approval_card_lists_human_step_metadata() {
    let (_dir, db, design, execution) = fixture();
    let mut plan = plan("Human step convergence");
    let mut human = plan.entries[0].clone();
    human.handle = Some("apple-setup".to_owned());
    human.title = "Create App Store Connect app record".to_owned();
    human.deliverables.clear();
    human.likely_changed_files.clear();
    human.estimated_changed_files = 0;
    human.estimated_changed_lines = 0;
    human.human_step = Some(boss_protocol::ProjectPlanHumanStep {
        action: "Create the app record and accept the agreements.".to_owned(),
        why_required: "Uploads fail without the app record.".to_owned(),
        why_human: "Requires Apple Developer sign-in.".to_owned(),
        done_when: "The app record exists.".to_owned(),
    });
    plan.entries.push(human);
    submit_with_bg(&db, &design, &execution, &plan, "human-convergence");
    resolve(
        &db,
        &design,
        GatekeeperResolution::ProjectPlanConvergenceEscalation {
            assessment: assessment(),
            findings: vec!["The setup is required.".into()],
        },
    );

    let question = db.list_operator_questions(&design).unwrap().pop().unwrap().question;
    assert!(
        question
            .explanation
            .contains("[Owner action — human task] Create App Store Connect app record")
    );
    assert!(
        question
            .explanation
            .contains("Why required: Uploads fail without the app record.")
    );
    assert!(
        question
            .explanation
            .contains("Why human: Requires Apple Developer sign-in.")
    );
    assert!(question.explanation.contains("Done when: The app record exists."));
}

#[test]
fn convergence_card_recovery_retains_the_approach_and_approval_still_works() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Current"), "current");
    resolve(
        &db,
        &design,
        GatekeeperResolution::ProjectPlanConvergenceEscalation {
            assessment: assessment(),
            findings: vec!["Execution counters are incomplete.".into()],
        },
    );
    let first = current(&db, &design).review.escalation_question_id.unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn' WHERE id = ?1",
            [&first],
        )
        .unwrap();
    db.enqueue_project_plan_reviews().unwrap();
    let next = current(&db, &design).review.escalation_question_id.unwrap();
    assert_ne!(first, next);
    let questions = db.list_operator_questions(&design).unwrap();
    let old = questions.iter().find(|q| q.question.id == first).unwrap();
    let new = questions.iter().find(|q| q.question.id == next).unwrap();
    assert_eq!(old.question.answer_type, new.question.answer_type);
    assert_eq!(old.question.explanation, new.question.explanation);
    answer(
        &db,
        &design,
        OperatorAnswer::MultipleChoice {
            value: boss_plan_review::APPROVE.into(),
        },
    );
    assert_eq!(current(&db, &design).review.status, ProjectPlanReviewStatus::Approved);
    assert!(!task(&db, &design).description.contains("Owner direction:"));
}

#[test]
fn runtime_switch_refuses_new_convergence_escalations() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Current"), "current");
    let binding = claim_review_event(&db, &design);
    db.set_project_plan_convergence_review(false).unwrap();
    let error = db
        .resolve_structured_gatekeeper_event(
            &binding,
            &review_outcome("Escalate."),
            GatekeeperResolution::ProjectPlanConvergenceEscalation {
                assessment: assessment(),
                findings: vec![],
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("project_plan_convergence_review is off"));
    assert_eq!(current(&db, &design).review.status, ProjectPlanReviewStatus::Pending);
}

#[test]
fn round_limit_requires_an_explanation_and_send_back_keeps_the_requirements() {
    let (_dir, db, design, execution) = fixture();
    for round in 1..=2 {
        submit_with_bg(
            &db,
            &design,
            &execution,
            &plan(&format!("Draft {round}")),
            &format!("draft-{round}"),
        );
        send_findings(&db, &design);
    }
    submit_with_bg(&db, &design, &execution, &plan("Last draft"), "last");
    let binding = claim_review_event(&db, &design);
    let error = db
        .resolve_structured_gatekeeper_event(
            &binding,
            &review_outcome("Still stuck."),
            GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::RequestChanges,
                findings: vec!["Counters still need a rare-path policy.".into()],
                question: None,
            },
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("round limit requires an explained owner decision")
    );
    assert_eq!(current(&db, &design).review.status, ProjectPlanReviewStatus::Pending);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("The execution-proof requirement drives complexity."),
        GatekeeperResolution::ProjectPlanConvergenceEscalation {
            assessment: assessment(),
            findings: vec!["Counters still need a rare-path policy.".into()],
        },
    )
    .unwrap();
    answer(
        &db,
        &design,
        OperatorAnswer::MultipleChoice {
            value: boss_plan_review::SEND_BACK.into(),
        },
    );
    let revised = task(&db, &design);
    assert!(revised.description.contains("Operator chose:** Send back"));
    assert!(!revised.description.contains("Option addendum:"));
    assert_eq!(
        current(&db, &design).review.status,
        ProjectPlanReviewStatus::ChangesRequested
    );
    assert_eq!(current(&db, &design).review.round, 0);
}

#[test]
fn capture_owner_cards_from_the_real_builders() {
    let findings = vec![
        "Execution counters are incomplete.".into(),
        "Rollback test missing.".into(),
    ];
    let legacy_card = |closed| {
        RoundLimit::builder()
            .design_name("Feature flag cleanup")
            .round(3)
            .max_rounds(3)
            .findings(&findings)
            .summary("The plan still has open findings.")
            .task_titles(vec![
                "Add execution counters",
                "Classify rare switches",
                "Remove eligible flags",
            ])
            .design_is_closed(closed)
            .build()
            .card()
            .question
    };
    let after = boss_plan_review::convergence_card(&assessment(), &findings, false);
    let mut no_alternative = assessment();
    no_alternative.simpler_approach = None;
    no_alternative.no_simpler_approach = Some("No simpler approach preserves the required audit guarantee.".into());
    let no_alternative = boss_plan_review::convergence_card(&no_alternative, &findings, false);
    let output = std::path::PathBuf::from(std::env::var("TEST_UNDECLARED_OUTPUTS_DIR").unwrap());
    for (name, card) in [
        ("before", legacy_card(false)),
        ("before-closed", legacy_card(true)),
        ("after", after),
        ("no-alternative", no_alternative),
    ] {
        boss_protocol::validate_gatekeeper_card(&card).unwrap();
        std::fs::write(
            output.join(format!("plan-review-{name}.json")),
            serde_json::to_string_pretty(&card).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn selecting_simpler_approach_restarts_a_stopped_design_once() {
    let (_dir, db, design, execution) = fixture();
    owner_decision_tests::set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    submit_with_bg(&db, &design, &execution, &plan("Current"), "current");
    resolve(
        &db,
        &design,
        GatekeeperResolution::ProjectPlanConvergenceEscalation {
            assessment: assessment(),
            findings: vec!["Execution counters are incomplete.".into()],
        },
    );
    owner_decision_tests::stop(&db, &design, &execution);
    answer(
        &db,
        &design,
        OperatorAnswer::MultipleChoice {
            value: boss_plan_review::SIMPLIFY.into(),
        },
    );
    let queued = owner_decision_tests::pending_runs(&db, &design);
    assert_eq!(queued.len(), 1);
    assert_eq!(task(&db, &design).status, TaskStatus::Todo);
    assert!(
        task(&db, &design)
            .description
            .contains("Owner direction: Use existing enabled-duration records")
    );
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    db.reconcile_product_executions(&task(&db, &design).product_id).unwrap();
    assert_eq!(owner_decision_tests::pending_runs(&db, &design), queued);
}

#[test]
fn round_limit_accepts_yes_no_escalation_without_findings() {
    let (_dir, db, design, execution) = fixture();
    for round in 1..=2 {
        submit_with_bg(
            &db,
            &design,
            &execution,
            &plan(&format!("Draft {round}")),
            &format!("draft-{round}"),
        );
        send_findings(&db, &design);
    }
    submit_with_bg(&db, &design, &execution, &plan("Final draft"), "final");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Need owner clarification on brief ambiguity."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec![],
            question: Some(Box::new(boss_protocol::OperatorQuestion {
                text: "Should cleanup also include deprecated flags?".into(),
                explanation:
                    "Context:\nThe brief is ambiguous about deprecated flags.\nYes:\nInclude them.\nNo:\nExclude them.\nRecommendation:\nNo."
                        .into(),
                answer_type: boss_protocol::OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let record = current(&db, &design);
    assert_eq!(record.review.status, ProjectPlanReviewStatus::Escalated);
    let question = db.list_operator_questions(&design).unwrap().pop().unwrap().question;
    assert_eq!(question.text, "Should cleanup also include deprecated flags?");
    assert_eq!(question.answer_type, boss_protocol::OperatorAnswerType::YesNo);
}

#[test]
fn over_long_short_versions_are_refused_until_the_switch_is_off() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Current"), "current");
    let binding = claim_review_event(&db, &design);
    let mut over_long = assessment();
    over_long.summary.as_mut().unwrap().cause = format!("{}.", "x".repeat(400));
    let escalate = || {
        db.resolve_structured_gatekeeper_event(
            &binding,
            &review_outcome("Review complete."),
            GatekeeperResolution::ProjectPlanConvergenceEscalation {
                assessment: over_long.clone(),
                findings: vec![],
            },
        )
    };
    let error = escalate().unwrap_err();
    assert!(error.to_string().contains("summary.cause is 401 characters"), "{error}");
    assert!(db.list_operator_questions(&design).unwrap().is_empty());
    db.set_project_plan_decision_summaries(false).unwrap();
    escalate().unwrap();
    let question = db.list_operator_questions(&design).unwrap().pop().unwrap().question;
    assert_eq!(question.text, "The plan is stuck. How should it proceed?");
    assert!(question.explanation.contains(&over_long.cause));
}

#[test]
fn convergence_card_with_hand_off_wording_in_a_human_step_survives_recovery_and_merge() {
    let (_dir, db, design, execution) = fixture();
    let mut plan = plan("Hand-off wording");
    let mut human = plan.entries[0].clone();
    human.handle = Some("certificate".to_owned());
    human.title = "Manually export the P12 certificate".to_owned();
    human.deliverables.clear();
    human.likely_changed_files.clear();
    human.estimated_changed_files = 0;
    human.estimated_changed_lines = 0;
    human.human_step = Some(boss_protocol::ProjectPlanHumanStep {
        action: "Manually export the P12 certificate.".to_owned(),
        why_required: "Signing fails without it.".to_owned(),
        why_human: "Only you can open the keychain by hand.".to_owned(),
        done_when: "The certificate file exists.".to_owned(),
    });
    plan.entries.push(human);
    submit_with_bg(&db, &design, &execution, &plan, "hand-off-wording");
    resolve(
        &db,
        &design,
        GatekeeperResolution::ProjectPlanConvergenceEscalation {
            assessment: assessment(),
            findings: vec!["The setup is required.".into()],
        },
    );
    let withdraw = |id: &str| {
        db.connect()
            .unwrap()
            .execute("UPDATE operator_questions SET status = 'withdrawn' WHERE id = ?1", [id])
            .unwrap();
    };
    let assert_card_lists_step = |previous: &str| {
        let next = current(&db, &design).review.escalation_question_id.unwrap();
        assert_ne!(next, previous);
        let questions = db.list_operator_questions(&design).unwrap();
        let card = questions.iter().find(|q| q.question.id == next).unwrap();
        assert!(
            card.question
                .explanation
                .contains("Manually export the P12 certificate.")
        );
        next
    };

    let first = current(&db, &design).review.escalation_question_id.unwrap();
    withdraw(&first);
    db.enqueue_project_plan_reviews().unwrap();
    let recovered = assert_card_lists_step(&first);

    // The merge observation raises the card in its own transaction.
    withdraw(&recovered);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&design])
        .unwrap();
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    let mut pending = PendingEvents::new();
    ensure_merged_design_plan_route_forward_in_tx(&tx, &mut pending, &design, true, "200").unwrap();
    tx.commit().unwrap();
    drop(conn);
    assert_card_lists_step(&recovered);
}
