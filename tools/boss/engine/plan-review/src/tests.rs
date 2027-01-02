use super::*;
use boss_protocol::{ProjectPlanConvergenceSummary, ProjectPlanSimplerApproach};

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
        summary: Some(ProjectPlanConvergenceSummary {
            cause: "Proving every guarded path ran keeps adding counters and rules.".into(),
            approach: Some("Existing enabled-duration records already show when a flag is safe to remove.".into()),
            gives_up: Some("Proof that every guarded path ran.".into()),
            no_simpler_approach: None,
        }),
    }
}

/// The same assessment when the reviewer found nothing better.
fn without_approach(mut assessment: ProjectPlanConvergence, reason: &str, short: &str) -> ProjectPlanConvergence {
    assessment.simpler_approach = None;
    assessment.no_simpler_approach = Some(reason.into());
    if let Some(summary) = &mut assessment.summary {
        summary.approach = None;
        summary.gives_up = None;
        summary.no_simpler_approach = Some(short.into());
    }
    assessment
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
    let mut assessment = without_approach(
        assessment(),
        "No better approach preserves the required audit guarantee.",
        "Nothing smaller keeps the audit guarantee.",
    );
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

/// Reviewer text at the length real escalations reach: about 100 words a passage.
fn full_length_assessment() -> ProjectPlanConvergence {
    ProjectPlanConvergence {
        trend: "The first review asked for rollback coverage on the two new tables and a named owner for the backfill. The author added both, and the plan grew from nineteen to twenty one changes. The second review then found that the new coverage could not observe code paths guarded by switches that are almost never turned on. The author answered by adding a counter per guarded path and a rule that a switch may only be removed once its counter has moved. The third review found three further gaps in that counting rule, each needing its own change, so findings have stayed open while the plan kept growing.".into(),
        cause: "The design requires proof that every guarded code path has actually executed before a switch may be removed. Some of those paths only run when a rarely used switch is turned on, or when a host loses its network connection halfway through a write. Proving they ran needs a counter at each path, a durable place to keep the counts, a rule for counters that reset when the service restarts, and a way to tell a path that never ran from a path whose count was lost. Each review round finds another case the counting rule does not cover, and each fix adds another moving part to review.".into(),
        cost_assessment: "Not at its current price. The requirement accounts for seven of the twenty one planned changes and all three findings that are still open. What it buys is certainty that a removed switch guarded code which had run at least once, which would catch a path that was broken from the day it shipped. That is a real but narrow risk. The service already records how long each switch has been enabled in production and whether errors rose during that time, and those records answer the question the owner actually asks before removing a switch, which is whether it has been safely on for long enough.".into(),
        simpler_approach: Some(ProjectPlanSimplerApproach {
            description: "Use the enabled-duration records the service already keeps to decide when a switch can be removed. A switch becomes removable once it has been on in production for two weeks with no rise in errors attributed to it, and the person removing it confirms that in the pull request. No new counters, tables or reset rules are needed, so the seven changes that exist only to prove execution drop out of the plan, together with the three open findings about how counts are kept. The remaining fourteen changes deliver the cleanup workflow, the reminder and the audit entry unchanged, and the plan can start as soon as it is reviewed.".into(),
            gives_up: "The workflow will no longer prove that a guarded path ran before its switch is removed. A path that only executes in a rare failure, such as a lost connection during a write, could have been broken since it shipped and nobody would learn that from the cleanup step. It would surface the first time the failure happens in production, with the switch already gone and no quick way to turn the old behaviour back on. The two week window reduces that risk for common paths but does nothing for rare ones, so the owner would be accepting it knowingly for every switch the workflow removes.".into(),
            dropped_requirement: "Proof that every guarded code path executed, recorded per path, before any switch is removed.".into(),
        }),
        no_simpler_approach: None,
        summary: Some(ProjectPlanConvergenceSummary {
            cause: "Proving that every guarded code path ran needs counting machinery, and each review finds another case it misses.".into(),
            approach: Some("Records the service already keeps show how long each switch has been safely on, so seven changes and all three open findings drop out.".into()),
            gives_up: Some("A rarely run path that was broken from the start would only be discovered after its switch is gone.".into()),
            no_simpler_approach: None,
        }),
    }
}

fn full_length_findings() -> Vec<String> {
    vec![
        "The counting rule loses every count when the service restarts, so a switch that was exercised last week looks unexercised and can never be removed.".into(),
        "Two of the guarded paths run on the host agent, which has no way to write to the table the plan keeps its counts in.".into(),
        "The plan removes a switch once its counter has moved, but a path that moved the counter and then failed would count as proven.".into(),
    ]
}

#[test]
fn full_length_cards_keep_every_passage() {
    let assessment = full_length_assessment();
    let findings = full_length_findings();
    let card = convergence_card(&assessment, &findings, false);
    boss_protocol::validate_gatekeeper_card(&card).unwrap();
    capture("full-length", &card);
    let closed = convergence_card(&assessment, &findings, true);
    boss_protocol::validate_gatekeeper_card(&closed).unwrap();
    capture("full-length-closed", &closed);
    let alone = without_approach(
        assessment.clone(),
        "No smaller design keeps the guarantee that a removed switch guarded code which had run. Sampling executions would still need the same counters and the same reset rules, and dropping the guarantee altogether changes what the owner asked for rather than how it is built.",
        "Every smaller design drops the proof you asked for; sampling would still need the same counters.",
    );
    let none = convergence_card(&alone, &findings, false);
    boss_protocol::validate_gatekeeper_card(&none).unwrap();
    capture("full-length-no-alternative", &none);
    for passage in [&assessment.trend, &assessment.cause, &assessment.cost_assessment] {
        assert!(card.explanation.contains(passage.as_str()));
    }
}

#[test]
fn card_leads_with_the_short_versions_and_never_cuts_text() {
    let assessment = full_length_assessment();
    let summary = assessment.summary.clone().unwrap();
    let card = convergence_card(&assessment, &[], false);
    assert_eq!(
        card.text,
        format!("The plan is stuck. {} How should it proceed?", summary.cause)
    );
    let reasons = format!(
        "I recommend {SIMPLIFY}.\nWhy: {}\nWhat you give up: {}",
        summary.approach.unwrap(),
        summary.gives_up.unwrap()
    );
    assert!(card.explanation.contains(&reasons), "{}", card.explanation);
}

#[test]
fn over_long_or_incomplete_short_versions_are_refused() {
    validate_summary(&assessment()).unwrap();
    let edited = |edit: fn(&mut ProjectPlanConvergenceSummary)| {
        let mut assessment = assessment();
        edit(assessment.summary.as_mut().unwrap());
        validate_summary(&assessment).unwrap_err()
    };
    let long = edited(|summary| summary.cause = format!("{}.", "x".repeat(200)));
    assert!(
        long.contains("summary.cause is 201 characters; the limit is 200"),
        "{long}"
    );
    let long = edited(|summary| summary.approach = Some(format!("{}.", "x".repeat(240))));
    assert!(long.contains("summary.approach is 241"), "{long}");
    let long = edited(|summary| summary.gives_up = Some(format!("{}.", "é".repeat(200))));
    assert!(long.contains("summary.gives_up is 201"), "{long}");
    assert!(edited(|summary| summary.cause = "The plan keeps".into()).contains("complete sentences"));
    assert!(edited(|summary| summary.cause = "The plan keeps...".into()).contains("complete sentences"));
    assert!(edited(|summary| summary.cause = "One.\nTwo.".into()).contains("one line"));
    assert!(edited(|summary| summary.gives_up = None).contains("summary.gives_up is required"));
    assert!(edited(|summary| summary.no_simpler_approach = Some("None.".into())).contains("omit it"));
    let mut missing = assessment();
    missing.summary = None;
    assert!(validate_summary(&missing).unwrap_err().contains("Add `summary`"));
}

#[test]
fn unusable_short_versions_are_left_out_of_the_card() {
    let mut assessment = assessment();
    assessment.summary.as_mut().unwrap().cause = format!("{}.", "x".repeat(600));
    let card = convergence_card(&assessment, &[], false);
    boss_protocol::validate_gatekeeper_card(&card).unwrap();
    assert_eq!(card.text, "The plan is stuck. How should it proceed?");
    assert!(!card.explanation.contains("What you give up:"));
    assert!(card.explanation.contains(&assessment.cause));
}

#[test]
fn plan_size_excludes_human_steps_and_guidance_checks_both_mistakes() {
    let plan = ProjectPlan {
        entries: vec![
            boss_protocol::ProjectPlanEntry {
                target_repo_remote_url: None,
                id: None,
                handle: None,
                title: "Add pipeline config".into(),
                kind: boss_protocol::TaskKind::ProjectTask,
                deliverables: vec!["Add workflow".into()],
                likely_changed_files: vec!["ci/testflight.yml".into()],
                estimated_changed_files: 3,
                estimated_changed_lines: 120,
                generated_deletions: None,
                effort: boss_protocol::EffortLevel::Small,
                reasoning: "Core change.".into(),
                description: "Add workflow.".into(),
                ordinal: None,
                deferred: false,
                human_step: None,
            },
            boss_protocol::ProjectPlanEntry {
                target_repo_remote_url: None,
                id: None,
                handle: None,
                title: "Set up TestFlight".into(),
                kind: boss_protocol::TaskKind::ProjectTask,
                deliverables: vec![],
                likely_changed_files: vec![],
                estimated_changed_files: 99,
                estimated_changed_lines: 9999,
                generated_deletions: None,
                effort: boss_protocol::EffortLevel::Small,
                reasoning: "Manual setup.".into(),
                description: "Checklist.".into(),
                ordinal: None,
                deferred: false,
                human_step: Some(boss_protocol::ProjectPlanHumanStep {
                    action: "Create app record and secrets.".into(),
                    why_required: "Uploads fail without them.".into(),
                    why_human: "Apple sign-in required.".into(),
                    done_when: "All secrets exist.".into(),
                }),
            },
        ],
        edges: vec![],
        merge_order_hints: vec![],
        confidence: boss_protocol::Confidence::High,
        notes: "Test.".into(),
    };
    let size = plan_size(&plan);
    assert_eq!(size.rows, 1);
    assert_eq!(size.estimated_changed_files, 3);
    assert_eq!(size.estimated_changed_lines, 120);

    let g = guidance::editorial_review_guidance_with_flags(true, true, true, true);
    assert!(g.contains("Missing entry:"));
    assert!(g.contains("TestFlight release pipeline"));
    assert!(g.contains("Entry misses the bar:"));
    assert!(g.contains("verify, test, review, try it out, watch results, measure, take screenshots"));
    assert!(g.contains("Every code row's deliverable"));
    assert!(g.contains("human_step` entries are exempt"));
    assert!(g.contains("must use `--verdict merge-signoff`"));

    let human_steps_off = guidance::editorial_review_guidance_with_flags(true, true, true, false);
    assert!(!human_steps_off.contains("Human steps (`human_step` entries)"));
    assert!(!human_steps_off.contains("Missing entry:"));
    assert!(!human_steps_off.contains("must use `--verdict merge-signoff`"));

    // Human steps alone still offer the merge-signoff verdict the
    // human-step check requires.
    let human_steps_only = guidance::editorial_review_guidance_with_flags(true, false, false, true);
    assert!(human_steps_only.contains(guidance::EDITORIAL_REVIEW_MERGE_SIGNOFF_VERDICT_CLAUSE));
    assert!(human_steps_only.contains(guidance::EDITORIAL_REVIEW_HUMAN_STEP_SIGNOFF_CLAUSE));

    let merge_approval_off = guidance::editorial_review_guidance_with_flags(false, true, true, true);
    assert!(merge_approval_off.contains("must not use `--verdict approve`"));
    assert!(merge_approval_off.contains("use `--verdict escalate`"));
    assert!(!merge_approval_off.contains("must use `--verdict merge-signoff`"));
}

#[test]
fn convergence_card_lists_human_steps_before_approve_as_is() {
    let card = convergence_card_with_human_steps(
        &assessment(),
        &["The manual setup is required.".into()],
        false,
        &[boss_protocol::DesignPlanHumanStep {
            title: "Create App Store Connect record".into(),
            action: "Create the app record and accept the agreements.".into(),
            why_required: "Uploads fail without it.".into(),
            why_human: "Requires Apple sign-in.".into(),
            done_when: "The app record exists.".into(),
        }],
    );
    boss_protocol::validate_gatekeeper_card(&card).unwrap();
    assert!(card.explanation.contains("Approve as-is:"));
    assert!(
        card.explanation
            .contains("[Owner action — human task] Create App Store Connect record")
    );
    assert!(card.explanation.contains("Why required: Uploads fail without it."));
    assert!(card.explanation.contains("Why human: Requires Apple sign-in."));
    assert!(card.explanation.contains("Done when: The app record exists."));
}
