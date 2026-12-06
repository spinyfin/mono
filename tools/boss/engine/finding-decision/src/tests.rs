use super::*;
use boss_protocol::OperatorChoiceItem;
use std::cell::Cell;

fn question() -> OperatorQuestion {
    OperatorQuestion {
        text: "What should happen to this finding?".into(),
        explanation: "Choose what belongs in the PR.".into(),
        answer_type: OperatorAnswerType::PerItemChoice {
            items: vec![OperatorChoiceItem {
                id: "old-links".into(),
                label: "Persisted priority edges".into(),
                file: Some("revision_helpers.rs".into()),
                detail: Some("Reconcile old database links on upgrade.".into()),
            }],
            choices: vec![
                "In scope: add to a revision".into(),
                "Out of scope: drop".into(),
                "Separate work: propose a follow-up".into(),
            ],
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
            let result = validated(&question(), |feedback| {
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
    let result = validated(&original, |_| {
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
    let result = apply(&original, value).unwrap();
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
            "leaf",
            "C1",
        ] {
            let mut value = output();
            value["decisions"][0][field] = json!(jargon);
            assert!(apply(&question(), value).is_err(), "{field}: {jargon}");
        }
    }
}
