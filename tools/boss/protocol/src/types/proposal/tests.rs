use super::*;

#[test]
fn per_item_question_stored_before_subjects_and_item_details_still_parses() {
    let stored = serde_json::json!({
        "text": "Pick",
        "answer_type": {
            "kind": "per_item_choice",
            "items": [{"id": "C1", "label": "C1 [A] (a.rs) Title"}],
            "choices": ["In", "Out"]
        },
        "explanation": "Old text."
    });
    let question: OperatorQuestion = serde_json::from_value(stored.clone()).unwrap();
    let OperatorAnswerType::PerItemChoice { items, subject, .. } = &question.answer_type else {
        panic!("expected per-item choice");
    };
    assert_eq!(subject, &None);
    assert_eq!((items[0].file.as_deref(), items[0].detail.as_deref()), (None, None));
    // Absent optional fields stay absent on the wire.
    assert_eq!(serde_json::to_value(&question).unwrap(), stored);
}

#[test]
fn subject_and_item_detail_round_trip() {
    let question = OperatorQuestion {
        text: "Pick".into(),
        answer_type: OperatorAnswerType::PerItemChoice {
            items: vec![
                OperatorChoiceItem::builder()
                    .id("C1")
                    .label("Title")
                    .severity("high")
                    .summary("One-line finding summary.")
                    .file("a.rs")
                    .detail("Why it matters.")
                    .evidence("Checked a.rs:42.")
                    .recommendation("No recommendation.")
                    .source_url("https://github.com/o/r/pull/7#discussion_r1")
                    .source_label("Review comment")
                    .build(),
            ],
            choices: vec!["In".into(), "Out".into()],
            bulk_labels: vec!["In all".into(), "Out all".into()],
            subject: Some(OperatorQuestionSubject {
                pr_number: Some(7),
                pr_url: Some("https://github.com/o/r/pull/7".into()),
                work_item_id: Some("task_1".into()),
                work_item_name: Some("Work".into()),
            }),
        },
        explanation: "Text.".into(),
    };
    let json = serde_json::to_value(&question).unwrap();
    assert_eq!(json["answer_type"]["subject"]["pr_number"], 7);
    assert_eq!(json["answer_type"]["items"][0]["detail"], "Why it matters.");
    assert_eq!(json["answer_type"]["items"][0]["severity"], "high");
    assert_eq!(json["answer_type"]["items"][0]["evidence"], "Checked a.rs:42.");
    assert_eq!(json["answer_type"]["bulk_labels"][0], "In all");
    assert_eq!(serde_json::from_value::<OperatorQuestion>(json).unwrap(), question);
}

#[test]
fn question_and_answer_round_trip_and_reserved_tags_are_rejected() {
    let question = OperatorQuestion {
        text: "Approve the larger limit?".into(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "The requested change exceeds the current limit.".into(),
    };
    let payload = super::RunDoneProposalPayload {
        queue_ci_evidence: None,
        outcome: super::RunDoneOutcome::Blocked,
        summary: "A decision is required.".into(),
        question: Some(question),
        superseded_by: None,
    };
    let json = serde_json::to_value(&payload).unwrap();
    assert_eq!(json["question"]["answer_type"]["kind"], "yes_no");
    assert_eq!(
        serde_json::from_value::<super::RunDoneProposalPayload>(json).unwrap(),
        payload
    );
    for value in [true, false] {
        let answer = OperatorAnswer::YesNo { value };
        assert_eq!(
            serde_json::from_str::<OperatorAnswer>(&serde_json::to_string(&answer).unwrap()).unwrap(),
            answer
        );
    }
    for kind in ["prompt", "unknown"] {
        let json = serde_json::json!({"kind": kind});
        assert!(serde_json::from_value::<OperatorAnswerType>(json.clone()).is_err());
        assert!(serde_json::from_value::<OperatorAnswer>(json).is_err());
    }
    // The prerequisite type carries the proposed task and round-trips.
    let prerequisite = OperatorAnswerType::CreatePrerequisiteTask {
        name: "Fix fixture race".into(),
        brief: "Stand-alone brief".into(),
        file_count_bypass: None,
        option_labels: None,
        existing_id: None,
        existing_pr: None,
    };
    let json = serde_json::to_value(&prerequisite).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"kind": "create_prerequisite_task", "name": "Fix fixture race", "brief": "Stand-alone brief"})
    );
    assert_eq!(
        serde_json::from_value::<OperatorAnswerType>(json).unwrap(),
        prerequisite
    );
    let split = OperatorAnswerType::CreatePrerequisiteTask {
        name: "Extract the first PR".into(),
        brief: "Stand-alone brief".into(),
        file_count_bypass: Some(super::FileCountBypassSpec::new(48, 30)),
        option_labels: None,
        existing_id: None,
        existing_pr: None,
    };
    let json = serde_json::to_value(&split).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "kind": "create_prerequisite_task",
            "name": "Extract the first PR",
            "brief": "Stand-alone brief",
            "file_count_bypass": {"files": 48, "limit": 30}
        })
    );
    assert_eq!(serde_json::from_value::<OperatorAnswerType>(json).unwrap(), split);
    assert_eq!(
        split.file_count_bypass(),
        Some(&super::FileCountBypassSpec::new(48, 30))
    );
    assert_eq!(prerequisite.file_count_bypass(), None);
    assert!(split.over_limit_split().is_some());
    assert!(prerequisite.over_limit_split().is_none());
    assert!(
        serde_json::from_value::<OperatorAnswerType>(
            serde_json::json!({"kind": "create_prerequisite_task", "name": "x"})
        )
        .is_err(),
        "a prerequisite proposal without a brief is not decodable"
    );
    let link = OperatorAnswerType::LinkPrerequisiteTask {
        existing_id: Some("task_abc".into()),
        existing_pr: Some("https://github.com/acme/widget/pull/9".into()),
        work_item_id: String::new(),
        name: String::new(),
        pr_url: None,
    };
    let json = serde_json::to_value(&link).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "kind": "link_prerequisite_task",
            "existing_id": "task_abc",
            "existing_pr": "https://github.com/acme/widget/pull/9"
        })
    );
    assert_eq!(serde_json::from_value::<OperatorAnswerType>(json).unwrap(), link);
    let resolved = OperatorAnswerType::LinkPrerequisiteTask {
        existing_id: None,
        existing_pr: None,
        work_item_id: "task_abc".into(),
        name: "Land the wiring".into(),
        pr_url: Some("https://github.com/acme/widget/pull/9".into()),
    };
    assert_eq!(
        OperatorAnswerType::link_prerequisite_question_text("Land the wiring", Some("acme/widget#9")),
        "Wait for 'Land the wiring' (acme/widget#9)? This task will wait for it."
    );
    assert_eq!(
        serde_json::to_value(&resolved).unwrap()["kind"],
        "link_prerequisite_task"
    );
    assert_eq!(
        OperatorAnswerType::prerequisite_question_text("Fix fixture race"),
        "Create prerequisite task 'Fix fixture race'? This task will wait for it."
    );
    assert_eq!(
        OperatorAnswerType::file_count_split_question_text(
            "Extract the first PR",
            &super::FileCountBypassSpec::new(48, 30)
        ),
        "Split this 48-file change (limit 30) by landing 'Extract the first PR' first."
    );
    let old: super::RunDoneProposalPayload =
        serde_json::from_str(r#"{"outcome":"blocked","summary":"Waiting"}"#).unwrap();
    assert!(old.question.is_none());
    assert!(serde_json::to_value(old).unwrap().get("question").is_none());
}

fn choices(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn multiple_choice_question_and_answer_round_trip() {
    let question = OperatorAnswerType::multiple_choice(vec![
        OperatorChoiceOption::resume("Ship now"),
        OperatorChoiceOption::park("Wait a week"),
    ]);
    let json = serde_json::to_value(&question).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "kind": "multiple_choice",
            "choices": ["Ship now", "Wait a week"],
            "options": [
                {"disposition": "resume", "label": "Ship now"},
                {"disposition": "park", "label": "Wait a week"}
            ]
        })
    );
    assert_eq!(serde_json::from_value::<OperatorAnswerType>(json).unwrap(), question);
    assert!(question.validate_for_creation().is_ok());
    assert_eq!(
        question.choice_disposition("Wait a week"),
        Some(ChoiceDisposition::Park)
    );

    // Legacy rows stored before `options` existed still decode, while creation rejects them.
    let legacy: OperatorAnswerType =
        serde_json::from_value(serde_json::json!({"kind": "multiple_choice", "choices": ["Ship now", "Wait a week"]}))
            .unwrap();
    assert!(legacy.validate_for_creation().is_err());

    // Non-executable disposition combinations (archive + addendum) or unknown dispositions are rejected.
    let bad = OperatorAnswerType::multiple_choice(vec![
        OperatorChoiceOption {
            disposition: ChoiceDisposition::Archive,
            label: "Archive it".into(),
            addendum: Some("Keep running".into()),
            target: None,
        },
        OperatorChoiceOption::resume("Retry"),
    ]);
    assert!(bad.validate_for_creation().is_err());
    assert!("merge".parse::<ChoiceDisposition>().is_err());

    let answer = OperatorAnswer::MultipleChoice {
        value: "Ship now".into(),
    };
    let json = serde_json::to_value(&answer).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"kind": "multiple_choice", "value": "Ship now"})
    );
    assert_eq!(serde_json::from_value::<OperatorAnswer>(json).unwrap(), answer);
    // A multiple-choice type without options, or answer without a value, is not decodable.
    assert!(serde_json::from_value::<OperatorAnswerType>(serde_json::json!({"kind": "multiple_choice"})).is_err());
    assert!(serde_json::from_value::<OperatorAnswer>(serde_json::json!({"kind": "multiple_choice"})).is_err());
}

#[test]
fn choice_lists_must_be_two_to_six_distinct_non_empty_single_lines() {
    let ok = |items: &[&str]| OperatorAnswerType::validate_choices(&choices(items));
    assert!(ok(&["a", "b"]).is_ok());
    assert!(ok(&["a", "b", "c", "d", "e", "f"]).is_ok());
    assert!(ok(&[]).is_err());
    assert!(ok(&["only"]).is_err());
    assert!(ok(&["a", "b", "c", "d", "e", "f", "g"]).is_err());
    assert!(ok(&["a", ""]).is_err());
    assert!(ok(&["a", "  "]).is_err());
    assert!(ok(&["a", " b"]).is_err());
    assert!(ok(&["a", "b "]).is_err());
    assert!(ok(&["a", "b\nc"]).is_err());
    assert!(ok(&["a", "a"]).is_err());
    assert!(ok(&["a", "A"]).is_ok(), "distinctness is exact, not case-folded");
    let long = "x".repeat(OperatorAnswerType::MAX_CHOICE_CHARS + 1);
    assert!(ok(&["a", &long]).is_err());
    let limit = "é".repeat(OperatorAnswerType::MAX_CHOICE_CHARS);
    assert!(ok(&["a", &limit]).is_ok(), "the limit counts characters, not bytes");
}

#[test]
fn answers_must_fit_the_question_type() {
    let pick = OperatorAnswerType::multiple_choice(vec![
        OperatorChoiceOption::resume("Ship now"),
        OperatorChoiceOption::resume("Wait a week"),
    ]);
    let choose = |value: &str| OperatorAnswer::MultipleChoice { value: value.into() };
    let yes = OperatorAnswer::YesNo { value: true };
    assert!(pick.check_answer(&choose("Wait a week")).is_ok());
    assert!(pick.check_answer(&choose("wait a week")).is_err());
    assert!(pick.check_answer(&choose("Something else")).is_err());
    assert!(pick.check_answer(&yes).is_err());
    assert!(OperatorAnswerType::YesNo.check_answer(&yes).is_ok());
    assert!(OperatorAnswerType::YesNo.check_answer(&choose("Ship now")).is_err());
    let prerequisite = OperatorAnswerType::CreatePrerequisiteTask {
        name: "n".into(),
        brief: "b".into(),
        file_count_bypass: None,
        option_labels: None,
        existing_id: None,
        existing_pr: None,
    };
    assert!(prerequisite.check_answer(&yes).is_ok());
    assert!(prerequisite.check_answer(&choose("n")).is_err());
    let spec = super::FileCountBypassSpec::new(48, 30);
    assert!(spec.validate().is_ok());
    assert!(super::FileCountBypassSpec::new(0, 30).validate().is_err());
    assert!(super::FileCountBypassSpec::new(48, 0).validate().is_err());
    assert!(super::FileCountBypassSpec::new(30, 30).validate().is_err());
    assert!(super::FileCountBypassSpec::new(29, 30).validate().is_err());
    assert_eq!(super::FileCountBypassSpec::near_limit_max_files(30), 36);
    assert!(super::FileCountBypassSpec::new(36, 30).is_near_limit());
    assert!(!super::FileCountBypassSpec::new(37, 30).is_near_limit());
    assert!(
        super::FileCountBypassSpec::new(37, 30)
            .with_clunky_reason("generated types")
            .validate()
            .is_err(),
        "far-over clunky reasons are rejected so they never produce a bypass"
    );
    let near = super::FileCountBypassSpec::new(33, 30).with_clunky_reason("shared generated types");
    assert!(near.validate().is_ok());
    assert!(near.asks_bypass());
    assert_eq!(near.overage(), (3, 10));
    let text = OperatorAnswerType::file_count_bypass_question_text("Extract the first PR", &near);
    assert!(text.contains("33-file"));
    assert!(text.contains("3 files (10%)"));
    assert!(text.contains("limit of 30"));
    assert!(text.contains("Extract the first PR"));
    assert!(text.contains("shared generated types"));
    assert!(text.chars().count() <= 500);
    assert_eq!(
        OperatorAnswerType::no_coherent_split_question_text(&super::FileCountBypassSpec::new(48, 30)),
        "This 48-file change (limit 30) has no coherent split. Keep it in one PR?"
    );
    let split_type = OperatorAnswerType::CreatePrerequisiteTask {
        name: "Extract the first PR".into(),
        brief: "Land the first capability.".into(),
        file_count_bypass: Some(super::FileCountBypassSpec::new(48, 30)),
        option_labels: None,
        existing_id: None,
        existing_pr: None,
    };
    assert!(split_type.over_limit_split().is_some());
    assert!(split_type.near_limit_clunky_bypass().is_none());
    assert!(!split_type.no_authorizes_file_count_bypass());
    let clunky_type = OperatorAnswerType::CreatePrerequisiteTask {
        name: "Extract the first PR".into(),
        brief: "Land the first capability.".into(),
        file_count_bypass: Some(near),
        option_labels: None,
        existing_id: None,
        existing_pr: None,
    };
    assert!(clunky_type.over_limit_split().is_none());
    assert!(clunky_type.near_limit_clunky_bypass().is_some());
    assert!(clunky_type.no_authorizes_file_count_bypass());
    let no_split = OperatorAnswerType::CreatePrerequisiteTask {
        name: String::new(),
        brief: String::new(),
        file_count_bypass: Some(super::FileCountBypassSpec::new(48, 30)),
        option_labels: None,
        existing_id: None,
        existing_pr: None,
    };
    assert!(no_split.no_coherent_split().is_some());
    assert!(no_split.over_limit_split().is_none());
    assert!(!no_split.no_authorizes_file_count_bypass());
}

#[test]
fn remove_dependency_and_archive_revision_require_a_target() {
    let missing = OperatorAnswerType::multiple_choice(vec![
        OperatorChoiceOption::new("Remove the wait", ChoiceDisposition::RemoveDependency),
        OperatorChoiceOption::resume("Keep waiting"),
    ]);
    assert!(missing.validate_for_creation().is_err());
    let ok = OperatorAnswerType::multiple_choice(vec![
        OperatorChoiceOption::remove_dependency("Remove the wait", "task_abc"),
        OperatorChoiceOption::archive("Archive this follow-up"),
    ]);
    assert!(ok.validate_for_creation().is_ok());
    assert_eq!(
        ok.choice_option("Remove the wait")
            .and_then(|option| option.target.as_deref()),
        Some("task_abc")
    );
}

#[test]
fn operator_questions_must_not_instruct_the_owner_to_run_cli_commands() {
    assert_eq!(
        super::contains_boss_cli_instruction("Run 'boss task depend rm' on it now, or archive?"),
        Some("boss task")
    );
    assert_eq!(
        super::contains_boss_cli_instruction("then run `bossctl work start` to resume"),
        Some("bossctl")
    );
    assert_eq!(
        super::contains_boss_cli_instruction("Boss's progression agent has stopped trying on its own."),
        None
    );
    assert_eq!(
        super::contains_boss_cli_instruction("the Boss engine parked the card"),
        None
    );
    let question = OperatorQuestion {
        text: "The wait is still on this card. Run 'boss task depend rm' on it now, or archive?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Edge now removed, start the worker"),
            OperatorChoiceOption::archive("Archive this follow-up"),
        ]),
        explanation: "Context:\nThe wait is still on this card.\nRecommendation:\nRemove the edge by hand and resume."
            .into(),
    };
    assert!(question.validate_no_cli_instructions().is_err());
    let allowed = OperatorQuestion {
        text: "Remove the wait on Land the wiring and start the worker, or archive?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::remove_dependency("Remove the wait and start the worker", "task_abc"),
            OperatorChoiceOption::archive("Archive this follow-up"),
        ]),
        explanation: "Context:\nThe prerequisite is done.\nRecommendation:\nRemove the wait and resume.\nDetails:\nA prior refusal quoted `boss task depend rm`.".into(),
    };
    assert!(allowed.validate_no_cli_instructions().is_ok());
}

#[test]
fn operator_questions_must_not_leak_engine_jargon_or_execution_ids() {
    assert_eq!(
        super::contains_engine_jargon("the engine still reports exec_18e72f29bd2a5a10_26f as waiting_dependency"),
        Some("execution id")
    );
    assert_eq!(
        super::contains_engine_jargon("You said you stopped the occupancy execution"),
        Some("occupancy execution")
    );
    assert_eq!(
        super::contains_engine_jargon("the item is human_driven so a worker will not start"),
        Some("human_driven")
    );
    assert_eq!(
        super::contains_engine_jargon("Roll out the feature-gated change, or park it?"),
        None
    );
    assert_eq!(
        super::contains_engine_jargon("waiting_dependency is why start is refused"),
        Some("waiting_dependency")
    );
    assert_eq!(
        super::contains_engine_jargon("Remove the wait on Land the wiring for PR 3568, or park it?"),
        None
    );
    assert_eq!(
        super::contains_engine_jargon("Boss's progression agent has stopped trying on its own."),
        None
    );
    let leaked = OperatorQuestion {
        text: "You said you stopped the occupancy execution, but exec_18e72f29bd2a5a10_26f is still waiting_dependency. Cancel it and unlock PR 3568, or park it?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Execution cancelled and card unlocked, retry"),
            OperatorChoiceOption::park("Park PR 3568"),
        ]),
        explanation: "Context:\nThe leftover run is still waiting_dependency.\nRecommendation:\nCancel it.".into(),
    };
    assert!(leaked.validate_no_cli_instructions().is_err());
    let allowed = OperatorQuestion {
        text: "Land the wiring for PR 3568 is still waiting on a review of the same pull request. Park it, or keep waiting?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Keep waiting"),
            OperatorChoiceOption::park("Park this follow-up"),
        ]),
        explanation: "Context:\nThe follow-up is waiting on a review of the same pull request.\nRecommendation:\nKeep waiting.\nDetails:\nA prior log quoted exec_18e72f29bd2a5a10_26f waiting_dependency.".into(),
    };
    assert!(allowed.validate_no_cli_instructions().is_ok());
}

#[test]
fn small_overage_allowance_math_and_formatting() {
    assert_eq!(super::FileCountBypassSpec::SMALL_OVERAGE_NUMERATOR, 11);
    assert_eq!(super::FileCountBypassSpec::SMALL_OVERAGE_DENOMINATOR, 10);

    assert_eq!(super::FileCountBypassSpec::small_overage_max_files(30), 33);
    assert!(!super::FileCountBypassSpec::new(30, 30).is_within_small_overage());
    assert!(super::FileCountBypassSpec::new(31, 30).is_within_small_overage());
    assert!(super::FileCountBypassSpec::new(33, 30).is_within_small_overage());
    assert!(!super::FileCountBypassSpec::new(34, 30).is_within_small_overage());
    let limit = crate::MONO_PR_FILE_LIMIT;
    assert!(!super::FileCountBypassSpec::new(45, limit).is_within_small_overage());
    assert!(super::FileCountBypassSpec::new(46, limit).is_within_small_overage());
    assert!(super::FileCountBypassSpec::new(50, limit).is_within_small_overage());
    assert!(!super::FileCountBypassSpec::new(51, limit).is_within_small_overage());

    assert_eq!(super::FileCountBypassSpec::small_overage_max_files(25), 28);
    assert!(super::FileCountBypassSpec::new(28, 25).is_within_small_overage());
    assert!(!super::FileCountBypassSpec::new(29, 25).is_within_small_overage());

    assert_eq!(super::FileCountBypassSpec::small_overage_max_files(0), 0);
    assert!(!super::FileCountBypassSpec::new(0, 0).is_within_small_overage());
    assert!(!super::FileCountBypassSpec::new(1, 0).is_within_small_overage());

    let spec = super::FileCountBypassSpec::new(33, 30);
    assert_eq!(
        spec.small_overage_summary(),
        "33 / 30 files: within small-overage allowance"
    );
    assert_eq!(
        spec.small_overage_bypass_directive(),
        "BYPASS_CHANGE_FILE_COUNT=Small-overage allowance: 33 / 30 files (within 33-file allowance)"
    );
}

#[test]
fn no_section_stops_before_details() {
    assert_eq!(
        explanation_no_section(
            "Context:\nContext\nYes:\nYes\nNo:\n  Ship the smaller change.\n\n Keep the rest.\nRecommendation:\nYes\nDetails:\nNo:\nStay blocked."
        ),
        Some("Ship the smaller change. Keep the rest.".into())
    );
    assert_eq!(explanation_no_section("Context:\nNo answer section"), None);
    assert_eq!(
        explanation_section(
            "Context:\nC\nSplit:\nLand the first PR.\nBypass limit:\n Keep one PR.\nRecommendation:\nBypass limit",
            "Bypass limit:"
        ),
        Some("Keep one PR.".into())
    );
    assert_eq!(
        explanation_section(
            "Context:\nDesign plan awaits review.\nYes:\nApprove.\nNo:\nRevise the plan.\nDetails:\nExtra detail.",
            "Context:"
        ),
        Some("Design plan awaits review.".into())
    );
    assert_eq!(
        explanation_section("No:\nRevise the plan.\nDetails:\nExtra detail.", "No:"),
        Some("Revise the plan.".into())
    );
}


    #[test]
    fn ambiguous_operator_question_error_round_trips_and_lists_every_open_question() {
        let err = OperatorQuestionError::Ambiguous {
            work_item_id: "task_alpha".into(),
            questions: vec![
                OpenOperatorQuestionSummary {
                    id: "oq_first".into(),
                    execution_id: "exec_1".into(),
                    text: "Retry or park?".into(),
                },
                OpenOperatorQuestionSummary {
                    id: "oq_second".into(),
                    execution_id: String::new(),
                    text: "Approve shared change?".into(),
                },
            ],
        };
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["code"], "ambiguous");
        assert_eq!(json["work_item_id"], "task_alpha");
        assert_eq!(json["questions"][0]["id"], "oq_first");
        assert_eq!(json["questions"][0]["execution_id"], "exec_1");
        assert!(json["questions"][1].get("execution_id").is_none());
        assert_eq!(serde_json::from_value::<OperatorQuestionError>(json).unwrap(), err);

        let rendered = err.to_string();
        assert!(
            rendered.contains("work item task_alpha has 2 open operator questions; pass a specific question id:"),
            "{rendered}"
        );
        assert!(
            rendered.contains("oq_first [exec_1] (\"Retry or park?\")"),
            "{rendered}"
        );
        assert!(
            rendered.contains("oq_second (\"Approve shared change?\")"),
            "{rendered}"
        );
    }
