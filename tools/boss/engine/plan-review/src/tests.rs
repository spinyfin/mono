use super::*;
use boss_protocol::ProjectPlanSimplerApproach;

fn capture(name: &str, card: &OperatorQuestion) {
    let output = std::path::PathBuf::from(std::env::var("TEST_UNDECLARED_OUTPUTS_DIR").unwrap());
    std::fs::write(
        output.join(format!("plan-review-{name}.json")),
        serde_json::to_string_pretty(card).unwrap(),
    )
    .unwrap();
}

fn assessment() -> ProjectPlanConvergence {
    ProjectPlanConvergence {
        trend: "The plan grew from 19 to 21 changes while findings stayed open.".into(),
        cause: "Proving that every guarded code path ran requires counters and rules for rare switches.".into(),
        cost_assessment:
            "That proof costs more than it adds to safe flag cleanup; enabled-duration records already exist.".into(),
        simpler_approach: Some(ProjectPlanSimplerApproach {
            description: "Use the existing enabled-duration records to decide when a flag can be removed.".into(),
            gives_up: "This does not prove that every guarded code path executed.".into(),
            dropped_requirement: "Proof of code execution for every flag before removal.".into(),
        }),
        no_simpler_approach: None,
    }
}

#[test]
fn choices_preserve_the_proposed_tradeoff_and_do_not_authorize_it() {
    let assessment = assessment();
    validate_assessment(&assessment).unwrap();
    let card = convergence_card(&assessment, &["A rollback test is still missing.".into()], false);
    boss_protocol::validate_gatekeeper_card(&card).unwrap();
    assert!(card.explanation.contains(&assessment.cause));
    let option = card.answer_type.choice_option(SIMPLIFY).unwrap();
    let direction = option.addendum.as_deref().unwrap();
    assert!(direction.contains("Earlier findings about the dropped requirement no longer apply"));
    assert!(direction.contains("address unrelated findings"));
    assert!(direction.contains("does not approve the current plan"));
    assert!(card.answer_type.choice_option(APPROVE).unwrap().addendum.is_none());
    assert!(card.answer_type.choice_option(SEND_BACK).unwrap().addendum.is_none());
    capture("after", &card);
}

#[test]
fn no_better_approach_is_explicit_and_has_no_false_choice() {
    let mut assessment = assessment();
    assessment.simpler_approach = None;
    assessment.no_simpler_approach = Some("No better approach preserves the required audit guarantee.".into());
    validate_assessment(&assessment).unwrap();
    let card = convergence_card(&assessment, &[], false);
    boss_protocol::validate_gatekeeper_card(&card).unwrap();
    assert!(card.explanation.contains("No better approach preserves"));
    assert!(card.answer_type.choice_option(SIMPLIFY).is_none());
    capture("no-alternative", &card);
    assessment.simpler_approach = self::assessment().simpler_approach;
    assert!(validate_assessment(&assessment).is_err());
}

#[test]
fn finished_design_card_does_not_promise_to_resume_a_merged_design() {
    let card = convergence_card(&assessment(), &["Rollback test missing.".into()], true);
    boss_protocol::validate_gatekeeper_card(&card).unwrap();
    assert!(card.answer_type.choice_option(SIMPLIFY).is_none());
    assert!(card.text.contains("Approve as-is or send back?"));
    assert!(!card.text.contains("Simpler approach:"));
    let assessment = assessment();
    let approach = assessment.simpler_approach.unwrap();
    assert!(card.explanation.contains(&approach.description));
    assert!(card.explanation.contains(&approach.gives_up));
    assert!(card.explanation.contains(&approach.dropped_requirement));
    assert!(
        card.explanation
            .contains("cannot be applied from this card because the design is finished")
    );
    assert!(card.explanation.contains("merged design cannot be resumed"));
    capture("closed", &card);
}

#[test]
fn guidance_starts_on_second_review_even_after_owner_reset() {
    let first = serde_json::json!({"review_round":1,"prior_rounds":[]});
    assert!(guidance::convergence_guidance(&first, true).is_empty());
    let reset = serde_json::json!({"review_round":1,"prior_rounds":[
        {"event_id":"review-before-reset","round":3},
        {"round":3,"reviewed_by":"human"}
    ]});
    let guidance = guidance::convergence_guidance(&reset, true);
    assert!(guidance.starts_with("Before detailed checks"));
    assert!(guidance.contains("including reviews before an owner's send-back reset"));
    assert!(guidance.contains("their existence does not prevent escalation"));
    assert!(guidance::convergence_guidance(&reset, false).is_empty());
}
