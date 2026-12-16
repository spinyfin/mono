use super::*;

fn question() -> OperatorQuestion {
    OperatorQuestion {
        text: "Use the smaller deployment?".into(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nThe larger deployment needs more machines.\nWhy:\nproduct_choice\nLook at:\n{\"kind\":\"nothing_to_inspect\",\"reason\":\"The alternatives are described here.\"}\nYes:\nDeploy to two machines.\nNo:\nDeploy to four machines.\nRecommendation:\nI recommend Yes because two machines cover current demand.\nDetails:\nThe background reviewer forwarded the changes above.".into(),
    }
}

fn admit(question: &OperatorQuestion, rules: RequestAdmissionRules<'_>) -> Result<AdmittedRequest, String> {
    admit_request(
        question,
        Some(RequestSubject::WorkItem {
            work_item_id: "subject".into(),
            pr_url: None,
        }),
        RequestProducer::Worker,
        rules,
    )
}

#[test]
fn derives_fields_and_excludes_details_from_lints() {
    let admitted = admit(&question(), RequestAdmissionRules::Shadow).unwrap();
    let fields = admitted.fields();
    assert!(!fields.verdict.would_refuse(), "{:?}", fields.verdict);
    assert_eq!(fields.choices[0].consequence, "Deploy to two machines.");
    assert_eq!(fields.reason.class, Some(RequestReasonClass::ProductChoice));
    assert!(matches!(fields.recommendation, Some(RequestRecommendation::Choice { ref label, .. }) if label == "Yes"));
    assert!(fields.details.contains("forwarded"));
    let json = serde_json::to_string(fields).unwrap();
    assert_eq!(serde_json::from_str::<RequestFields>(&json).unwrap(), *fields);
}

#[test]
fn new_lints_are_shadow_even_for_gatekeeper_cards() {
    let mut q = question();
    q.text = "Use the changes forwarded by the background reviewer?".into();
    let admitted = admit(&q, RequestAdmissionRules::Gatekeeper { wiring: None }).unwrap();
    for rule in [RequestRule::MissingContentReference, RequestRule::ProcessVocabulary] {
        assert!(admitted.fields().verdict.findings.iter().any(|f| f.rule == rule));
    }
}

#[test]
fn existing_gatekeeper_refusals_and_wired_effects_remain_hard() {
    let mut q = question();
    q.explanation = q.explanation.replace("No:\nDeploy to four machines.\n", "");
    assert!(admit(&q, RequestAdmissionRules::Gatekeeper { wiring: None }).is_err());
    assert!(
        admit(&q, RequestAdmissionRules::Shadow)
            .unwrap()
            .fields()
            .verdict
            .would_refuse()
    );
    let mut q = question();
    q.explanation = q.explanation.replace(
        "Deploy to two machines.",
        "Close this item without starting another worker.",
    );
    assert!(
        admit(
            &q,
            RequestAdmissionRules::Gatekeeper {
                wiring: Some(GatekeeperCardWiring {
                    bound_actions: &[],
                    complete_item_on_yes: false,
                    is_raise_card: true,
                })
            }
        )
        .is_err()
    );
    assert!(
        admit(
            &q,
            RequestAdmissionRules::Gatekeeper {
                wiring: Some(GatekeeperCardWiring {
                    bound_actions: &[],
                    complete_item_on_yes: true,
                    is_raise_card: true,
                })
            }
        )
        .is_ok()
    );
}

#[test]
fn malformed_legacy_content_stays_admitted_and_retains_findings() {
    let mut q = question();
    q.explanation = "Choose a deployment.".into();
    let admitted = admit(&q, RequestAdmissionRules::Shadow).unwrap();
    assert!(
        admitted
            .fields()
            .verdict
            .findings
            .iter()
            .any(|f| f.rule == RequestRule::ExplanationSections)
    );
    assert!(
        admitted
            .fields()
            .verdict
            .findings
            .iter()
            .any(|f| f.rule == RequestRule::Recommendation)
    );
    assert!(
        admitted
            .fields()
            .verdict
            .findings
            .iter()
            .any(|f| f.rule == RequestRule::LookAt)
    );
}

#[test]
fn bare_pr_links_and_invalid_line_ranges_do_not_satisfy_pointer_contract() {
    assert!(parse_look_at("https://github.com/example/repo/pull/1").is_none());
    let pointer = RequestPointer::PrFile {
        pr_url: "https://github.com/example/repo/pull/1".into(),
        path: "config.toml".into(),
        start_line: 8,
        end_line: 2,
    };
    assert!(!valid_pointer(&pointer));
    let pointer = RequestPointer::PrFile {
        pr_url: "https://github.com/example/repo/pull/1".into(),
        path: "config.toml".into(),
        start_line: 2,
        end_line: 8,
    };
    assert!(valid_pointer(&pointer));
}

#[test]
fn old_views_deserialize_and_build_without_request_fields() {
    let old = serde_json::json!({ "id": "question", "text": "Proceed?", "answer_type": {"kind":"yes_no"}, "explanation":"A choice", "asked_at":"0" });
    assert!(
        serde_json::from_value::<OperatorQuestionView>(old)
            .unwrap()
            .request
            .is_none()
    );
    let view = OperatorQuestionView::builder()
        .id("question")
        .text("Proceed?")
        .answer_type(OperatorAnswerType::YesNo)
        .explanation("A choice")
        .asked_at("0")
        .execution_id("")
        .build();
    assert!(serde_json::to_value(view).unwrap().get("request").is_none());
}

#[test]
fn admission_keeps_the_action_bound_to_each_answer() {
    let actions = vec![AnswerAction {
        answer: "yes".into(),
        action: OwnerAction::Start { item: "subject".into() },
    }];
    let admitted = admit(
        &question(),
        RequestAdmissionRules::ShadowWithWiring(GatekeeperCardWiring {
            bound_actions: &actions,
            complete_item_on_yes: true,
            is_raise_card: false,
        }),
    )
    .unwrap();
    assert_eq!(admitted.fields().choices[0].actions, vec![actions[0].action.clone()]);
    assert!(admitted.fields().choices[1].actions.is_empty());
    assert!(admitted.fields().complete_item_on_yes);
}

#[test]
fn per_item_cards_retain_choices_without_inventing_a_bulk_answer() {
    let mut q = question();
    q.answer_type = OperatorAnswerType::PerItemChoice {
        items: vec![OperatorChoiceItem::plain("finding", "A finding")],
        choices: vec!["Accept".into(), "Fix".into()],
        bulk_labels: Vec::new(),
        subject: None,
    };
    let admitted = admit(&q, RequestAdmissionRules::Shadow).unwrap();
    assert_eq!(admitted.fields().choices[0].label, "Accept");
    assert_eq!(admitted.fields().choices[1].label, "Fix");
    assert!(admitted.fields().choices.iter().all(|choice| choice.answer.is_none()));
    assert_eq!(admitted.fields().answer_type, q.answer_type);
}
