use super::*;
use boss_protocol::OperatorChoiceItem;
use std::cell::Cell;

fn question() -> OperatorQuestion {
    OperatorQuestion {
        text: "What should happen to this finding?".into(),
        explanation: "Choose what belongs in the PR.".into(),
        answer_type: OperatorAnswerType::PerItemChoice {
            items: vec![
                OperatorChoiceItem::builder()
                    .id("old-links")
                    .label("Persisted priority edges")
                    .file("revision_helpers.rs")
                    .detail("Reconcile old database links on upgrade.")
                    .build(),
            ],
            choices: vec![
                "In scope: add to a revision".into(),
                "Out of scope: drop".into(),
                "Separate work: propose a follow-up".into(),
            ],
            bulk_labels: vec![],
            subject: None,
        },
    }
}

fn output() -> Value {
    json!({"decisions":[{
        "id":"old-links", "title":"Clean up the old revision order?",
        "asking":"PR #4253 makes queued fixes run first come, first served instead of letting conflict fixes jump the queue.",
        "wants":"The reviewer wants the new order to apply to fixes already queued when Boss upgrades.",
        "increase":"A one-time cleanup of saved wait links, plus an upgrade test. It is a small migration that rewrites live data.",
        "drop":"Only PRs mid-queue during upgrade keep the old order. Nothing gets stuck; the difference ends when their conflict fix finishes.",
        "choice":"Out of scope: drop", "reason":"A temporary ordering difference does not justify a migration of live data."
    }]})
}

#[tokio::test]
async fn missing_or_empty_parts_retry_before_success() {
    for field in ["asking", "wants", "increase", "drop", "choice", "reason"] {
        for missing in [true, false] {
            let attempts = Cell::new(0);
            let result = validated(&question(), &json!({}), |feedback| {
                let attempt = attempts.get();
                attempts.set(attempt + 1);
                let mut value = output();
                if attempt == 0 {
                    if missing {
                        value["decisions"][0].as_object_mut().unwrap().remove(field);
                    } else {
                        value["decisions"][0][field] = json!("   ");
                    }
                } else {
                    assert!(feedback.contains("Previous attempt was invalid"));
                }
                async { Ok(value) }
            })
            .await
            .unwrap();
            assert_eq!(attempts.get(), 2, "{field}");
            let OperatorAnswerType::PerItemChoice { items, choices, .. } = result.answer_type else {
                panic!()
            };
            let detail = items[0].detail.as_ref().unwrap();
            for heading in [
                "What this question is asking:",
                "What the finding wants:",
                "What the scope increase would be:",
                "What happens if you drop it:",
                "Recommendation:",
            ] {
                assert!(detail.contains(heading));
            }
            assert!(detail.contains("Recommendation:\nOut of scope: drop\nA temporary"));
            assert!(detail.contains("Details:\nPersisted priority edges\nrevision_helpers.rs"));
            assert_eq!(items[0].file, None);
            assert_eq!(choices.len(), 3);
        }
    }
}

#[tokio::test]
async fn invalid_recommendation_exhausts_retries_without_mutating_original() {
    let original = question();
    let attempts = Cell::new(0);
    let result = validated(&original, &json!({}), |_| {
        attempts.set(attempts.get() + 1);
        let mut value = output();
        value["decisions"][0]["choice"] = json!("Decide for yourself");
        async { Ok(value) }
    })
    .await;
    assert!(result.is_err());
    assert_eq!(attempts.get(), ATTEMPTS);
    assert_eq!(original, question());
}

#[test]
fn confirmation_preserves_options_and_keeps_evidence_in_details() {
    let mut original = question();
    original.answer_type = OperatorAnswerType::multiple_choice(vec![
        boss_protocol::OperatorChoiceOption::resume("Leave the code as it is"),
        boss_protocol::OperatorChoiceOption::resume("Make the requested changes in this PR"),
    ]);
    let mut value = output();
    value["decisions"][0]["id"] = json!("confirmation");
    value["decisions"][0]["choice"] = json!("Make the requested changes in this PR");
    let result = apply(&original, value, &json!({})).unwrap();
    assert_eq!(result.answer_type, original.answer_type);
    assert!(result.explanation.ends_with(&original.explanation));
    assert!(result.explanation.contains("What happens if you drop it:"));
}

#[test]
fn prompt_supplies_structure_and_real_style_reference() {
    for expected in [
        "PR title and description",
        "disposition rationale",
        "PR #4253",
        "production data",
        "whether it heals itself",
        "exactly one",
    ] {
        assert!(PROMPT.contains(expected), "{expected}");
    }
}

#[test]
fn internal_review_vocabulary_is_rejected_in_every_prose_field() {
    for field in ["title", "asking", "wants", "increase", "drop", "reason"] {
        for jargon in [
            "scope disposition",
            "disposition",
            "finding id",
            "rejected_premise",
            "scope_disposition",
            "review leaf",
            "leaf finding",
        ] {
            let mut value = output();
            value["decisions"][0][field] = json!(jargon);
            assert!(apply(&question(), value, &json!({})).is_err(), "{field}: {jargon}");
        }
    }
}

#[test]
fn supplied_finding_ids_are_rejected_and_unrelated_codes_are_allowed() {
    let context = json!({"dispositions":[{"finding_id":"F1"}], "findings_and_rationale":"**Finding id:** `C9`"});
    for field in ["title", "asking"] {
        for id in ["F1", "C9"] {
            let mut value = output();
            value["decisions"][0][field] = json!(format!("Keep {id} out of the prose"));
            assert!(apply(&question(), value, &context).is_err(), "{field}: {id}");
        }
        let mut allowed = output();
        allowed["decisions"][0][field] = json!("C1 is not one of the supplied findings");
        assert!(apply(&question(), allowed, &context).is_ok(), "{field}: unrelated C1");
    }
}

#[test]
fn leaf_and_disposition_substrings_in_ordinary_prose_are_allowed() {
    for field in ["asking", "reason"] {
        for prose in [
            "Tree leaf nodes keep their existing order.",
            "A predisposition toward the smaller change.",
        ] {
            let mut value = output();
            value["decisions"][0][field] = json!(prose);
            assert!(apply(&question(), value, &json!({})).is_ok(), "{field}: {prose}");
        }
    }
}

#[test]
fn per_item_card_keeps_only_the_models_recommendation() {
    let mut original = question();
    let OperatorAnswerType::PerItemChoice { items, .. } = &mut original.answer_type else {
        unreachable!()
    };
    items[0].recommendation = Some("No recommendation.".into());
    items[0].recommended_choice = Some("In scope: add to a revision".into());
    let result = apply(&original, output(), &json!({})).unwrap();
    let OperatorAnswerType::PerItemChoice { items, .. } = result.answer_type else {
        unreachable!()
    };
    assert_eq!(items[0].recommended_choice.as_deref(), Some("Out of scope: drop"));
    assert_eq!(
        items[0].recommendation.as_deref(),
        Some("A temporary ordering difference does not justify a migration of live data.")
    );
    assert!(
        items[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("Recommendation:\nOut of scope: drop\nA temporary ordering difference")
    );
}

#[test]
fn validate_and_apply_returns_all_field_level_errors_for_agent_retry() {
    let context = json!({"dispositions":[{"finding_id":"F1"}]});
    let entry = FindingDecisionEntry::builder()
        .id("wrong-id")
        .title("Keep F1 out?")
        .asking("What this question is asking:\nRepeated heading")
        .wants("   ")
        .increase("Valid increase.")
        .drop("Valid drop.")
        .choice("Not an offered button")
        .reason("Uses scope_disposition jargon.")
        .build();
    let errors = validate_and_apply(&question(), &[entry], &context).unwrap_err();
    for expected in [
        "decisions[0].id",
        "decisions[0].choice",
        "decisions[0].title",
        "decisions[0].asking",
        "decisions[0].wants",
        "decisions[0].reason",
    ] {
        assert!(
            errors.iter().any(|e| e.field == expected),
            "missing {expected} in {errors:?}"
        );
    }
}

#[test]
fn agent_prompt_teaches_propose_verb_and_style_reference() {
    assert!(AGENT_SYSTEM_PROMPT.contains(r#""$BOSS_BIN" propose finding-decision"#));
    assert!(AGENT_SYSTEM_PROMPT.contains("scratch/decisions.json"));
    assert!(AGENT_SYSTEM_PROMPT.contains("PR #4253"));
    let input = agent_input("oq_42", &question(), &json!({"pr_title": "Queue order"}));
    let user_prompt = compose_agent_user_prompt("oq_42", &input);
    assert!(user_prompt.contains("--question-id oq_42 --file scratch/decisions.json"));
    assert!(user_prompt.contains("old-links"));
}
