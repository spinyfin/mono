use boss_engine_router::*;
use boss_protocol::{EffortLevel, ExecutionKind, ReasoningMode, ReviewProfile, TaskKind};

fn request() -> RouteRequest {
    RouteRequest::builder()
        .work_item_id("work")
        .decided_at("2026-12-14T00:00:00Z")
        .mode(DecisionMode::Shadow)
        .work(
            WorkContext::builder()
                .execution_kind(ExecutionKind::TaskImplementation)
                .task_kind(TaskKind::Task)
                .build(),
        )
        .signals(
            Signals::builder()
                .effort_level(EffortLevel::Medium)
                .reasoning(ReasoningMode::Standard)
                .build(),
        )
        .build()
}

fn fleet() -> FleetSnapshot {
    FleetSnapshot {
        drivers: DRIVERS
            .iter()
            .map(|d| {
                (
                    (*d).into(),
                    DriverState {
                        enabled: true,
                        holds: vec![],
                        concurrency: None,
                        ..DriverState::default()
                    },
                )
            })
            .collect(),
        ..FleetSnapshot::default()
    }
}

fn pin(driver: &str) -> Pin {
    Pin {
        source: PinSource::Owner,
        target: PinTarget::Driver(driver.into()),
    }
}

fn chosen(decision: &RouteDecision) -> &Choice {
    match &decision.outcome {
        RouteOutcome::Route { route } => route,
        wait => panic!("expected route, got {wait:?}"),
    }
}

fn hold(fleet: &mut FleetSnapshot, driver: &str, until: Option<i64>) {
    fleet.drivers.get_mut(driver).unwrap().holds.push(Hold {
        reason: "provider hold".into(),
        next_eligible_at: until,
    });
}

#[test]
fn revision_provenance_and_review_roles_determine_class_and_band() {
    let mut request = request();
    request.work.task_kind = TaskKind::Revision;
    for (via, class) in [
        ("ci-fix:job", WorkClass::RevisionCi),
        ("merge-conflict:head", WorkClass::RevisionConflict),
        ("pr_review:findings", WorkClass::RevisionReview),
        ("human", WorkClass::RevisionOther),
    ] {
        request.work.created_via = via.into();
        assert_eq!(request.work.class(), class);
        assert_eq!(request.work.band(), Band::Finish);
    }
    request.work.execution_kind = ExecutionKind::PrReview;
    for (role, class, band) in [
        (ReviewRole::Member, WorkClass::ReviewMember, Band::Finish),
        (ReviewRole::Solo, WorkClass::ReviewSolo, Band::Finish),
        (ReviewRole::Supervisor, WorkClass::ReviewSupervisor, Band::Finish),
        (ReviewRole::PostMerge, WorkClass::ReviewPostMerge, Band::Background),
    ] {
        request.work.review_role = Some(role);
        assert_eq!(request.work.class(), class);
        assert_eq!(request.work.band(), band);
    }
    request.work.critical = true;
    assert_eq!(request.work.band(), Band::Finish);
    assert_eq!(request.work.class(), WorkClass::ReviewPostMerge);
}

#[test]
fn document_executions_and_critical_background_work_keep_their_class() {
    let mut request = request();
    for (kind, class) in [
        (ExecutionKind::ProductDesign, WorkClass::Design),
        (ExecutionKind::ProjectDesign, WorkClass::Design),
        (ExecutionKind::InvestigationImplementation, WorkClass::Investigation),
    ] {
        request.work.execution_kind = kind;
        let decision = route(&request, &fleet(), &Policy::default());
        assert_eq!(decision.work_class, class);
        assert_eq!(decision.band, Band::Start);
        assert_eq!(
            decision
                .candidates
                .iter()
                .find(|c| c.driver == "kiro")
                .unwrap()
                .rejection,
            Some(Rejection::MissingCapability)
        );
    }
    request.work.execution_kind = ExecutionKind::AutomationTriage;
    assert_eq!(request.work.band(), Band::Background);
    request.work.critical = true;
    assert_eq!(request.work.band(), Band::Finish);
}

#[test]
fn decisions_are_repeatable_serializable_and_independent_of_observational_signals() {
    let mut request = request();
    let mut fleet = fleet();
    let expected = route(&request, &fleet, &Policy::default());
    for _ in 0..50 {
        assert_eq!(route(&request, &fleet, &Policy::default()), expected);
    }
    let bytes = serde_json::to_vec(&expected).unwrap();
    let decoded: RouteDecision = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(expected, decoded);
    let json = serde_json::to_value(&expected).unwrap();
    assert_eq!(json["work_class"], "implementation");
    assert_eq!(json["band"], "start");
    assert_eq!(json["basis"], "weighted");
    assert!(
        json["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["verdict"] == "chosen")
    );
    assert!(
        json["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["weight"] == BOUNDED_ADMISSION_WEIGHT_MILLI)
    );
    request.signals.family_ci_fix_loops = 100;
    request.signals.family_revisions = 200;
    request.signals.family_first_driver = Some("grok".into());
    request.legacy_driver = Some("kiro".into());
    // BTreeMap construction order and observational history do not affect picks.
    fleet.drivers = fleet.drivers.into_iter().rev().collect();
    let changed = route(&request, &fleet, &Policy::default());
    assert_eq!(changed.outcome, expected.outcome);
    assert_eq!(changed.candidates, expected.candidates);
    assert_eq!(changed.pick, expected.pick);
}

#[test]
fn equal_weight_pick_can_reach_every_qualified_driver() {
    let mut request = request();
    let mut seen = std::collections::BTreeSet::new();
    let fleet = fleet();
    for index in 0..200 {
        request.work_item_id = format!("work-{index}");
        seen.insert(chosen(&route(&request, &fleet, &Policy::default())).driver.clone());
    }
    for driver in fleet.drivers.keys() {
        assert!(seen.contains(driver), "{driver} never chosen");
    }
}

#[test]
fn pins_wait_and_multiple_holds_combine_without_silent_driver_changes() {
    let mut request = request();
    request.pins.push(pin("kiro"));
    let mut fleet = fleet();
    let routed = route(&request, &fleet, &Policy::default());
    assert_eq!(chosen(&routed).driver, "kiro");
    assert_eq!(routed.basis, Basis::Pin);
    hold(&mut fleet, "kiro", Some(100));
    hold(&mut fleet, "kiro", Some(200));
    let waiting = route(&request, &fleet, &Policy::default());
    assert!(matches!(
        waiting.outcome,
        RouteOutcome::Wait {
            next_eligible_at: Some(200),
            ..
        }
    ));
    hold(&mut fleet, "kiro", None);
    assert!(matches!(
        route(&request, &fleet, &Policy::default()).outcome,
        RouteOutcome::Wait {
            next_eligible_at: None,
            ..
        }
    ));
    let json = serde_json::to_vec(&waiting).unwrap();
    assert_eq!(serde_json::from_slice::<RouteDecision>(&json).unwrap(), waiting);
    request.pins[0] = pin("unknown");
    let unknown = route(&request, &fleet, &Policy::default());
    assert!(matches!(unknown.outcome, RouteOutcome::Wait { .. }));
    assert_eq!(
        unknown
            .candidates
            .iter()
            .find(|c| c.driver == "unknown")
            .unwrap()
            .rejection,
        Some(Rejection::UnknownDriver)
    );
}

#[test]
fn owner_pin_reaches_a_switched_off_driver_and_a_hold_still_waits() {
    let mut request = request();
    let mut fleet = fleet();
    fleet.drivers.get_mut("agy-3p").unwrap().enabled = false;
    let unpinned = route(&request, &fleet, &Policy::default());
    assert_eq!(
        unpinned
            .candidates
            .iter()
            .find(|c| c.driver == "agy-3p")
            .unwrap()
            .rejection,
        Some(Rejection::SwitchedOff)
    );
    assert_ne!(chosen(&unpinned).driver, "agy-3p");
    request.pins.push(pin("agy-3p"));
    let pinned = route(&request, &fleet, &Policy::default());
    assert_eq!(chosen(&pinned).driver, "agy-3p");
    assert_eq!(pinned.basis, Basis::Pin);
    hold(&mut fleet, "agy-3p", Some(300));
    let waiting = route(&request, &fleet, &Policy::default());
    assert!(matches!(
        waiting.outcome,
        RouteOutcome::Wait {
            next_eligible_at: Some(300),
            ..
        }
    ));
    assert_eq!(
        waiting
            .candidates
            .iter()
            .find(|c| c.driver == "agy-3p")
            .unwrap()
            .rejection,
        Some(Rejection::Held)
    );
}

#[test]
fn switches_and_missing_fleet_entries_fail_closed() {
    let request = request();
    let mut fleet = fleet();
    for state in fleet.drivers.values_mut() {
        state.enabled = false;
    }
    let disabled = route(&request, &fleet, &Policy::default());
    assert!(
        disabled
            .candidates
            .iter()
            .all(|c| c.rejection == Some(Rejection::SwitchedOff))
    );
    assert!(matches!(disabled.outcome, RouteOutcome::Wait { .. }));
    let absent = route(&request, &FleetSnapshot::default(), &Policy::default());
    assert!(
        absent
            .candidates
            .iter()
            .all(|c| c.rejection == Some(Rejection::Unavailable))
    );
    let mut policy = Policy::default();
    policy.fit.clear();
    assert!(matches!(
        route(&request, &self::fleet(), &policy).outcome,
        RouteOutcome::Wait { .. }
    ));
}

#[test]
fn review_pair_overflows_to_third_qualified_member_but_fixed_roles_wait() {
    let mut request = request();
    request.work.execution_kind = ExecutionKind::PrReview;
    request.work.review_role = Some(ReviewRole::Member);
    request.review_profile = Some(ReviewProfile::Deep);
    request.review_effort = Some(EffortLevel::Medium);
    let mut fleet = fleet();
    let policy = Policy::initial(["claude", "agy"], "claude");
    assert_ne!(chosen(&route(&request, &fleet, &policy)).driver, "codex");
    hold(&mut fleet, "claude", Some(500));
    hold(&mut fleet, "agy", Some(400));
    let overflow = route(&request, &fleet, &policy);
    assert_eq!(chosen(&overflow).driver, "codex");
    assert_eq!(overflow.basis, Basis::NextGroup);
    request.work.review_role = Some(ReviewRole::Supervisor);
    let waiting = route(&request, &fleet, &policy);
    assert!(matches!(
        waiting.outcome,
        RouteOutcome::Wait {
            next_eligible_at: Some(500),
            ..
        }
    ));
}

#[test]
fn capability_refusal_is_distinct_from_role_and_tier_qualification() {
    let mut request = request();
    request.work.execution_kind = ExecutionKind::CiRemediation;
    let decision = route(&request, &fleet(), &Policy::default());
    // Both claude and bedrock provide CommandOutcomeObservation.
    assert!(matches!(chosen(&decision).driver.as_str(), "claude" | "bedrock"));
    assert_eq!(decision.basis, Basis::Weighted);
    assert!(
        decision
            .candidates
            .iter()
            .filter(|c| !matches!(c.driver.as_str(), "claude" | "bedrock"))
            .all(|c| c.rejection == Some(Rejection::MissingCapability))
    );
    request.work.execution_kind = ExecutionKind::RevisionImplementation;
    request.work.created_via = "ci-fix:job".into();
    let ordinary = route(&request, &fleet(), &Policy::default());
    assert!(ordinary.candidates.iter().all(|c| c.rejection.is_none()));
    request.work.execution_kind = ExecutionKind::PrReview;
    request.work.review_role = Some(ReviewRole::Member);
    let missing_profile = route(&request, &fleet(), &Policy::default());
    assert!(matches!(missing_profile.outcome, RouteOutcome::Wait { .. }));
    assert_eq!(
        missing_profile
            .candidates
            .iter()
            .find(|c| c.driver == "claude")
            .unwrap()
            .rejection,
        Some(Rejection::MissingReviewProfile)
    );
    assert_eq!(
        missing_profile
            .candidates
            .iter()
            .find(|c| c.driver == "kiro")
            .unwrap()
            .rejection,
        Some(Rejection::PendingRoleQualification)
    );
}

fn overlay(effect: Option<RouteEffect>, arm: Arm) -> DeclaredOverlay {
    DeclaredOverlay {
        key: "declared_experiment".into(),
        arm,
        effect,
        eligible_drivers: vec!["claude".into()],
    }
}

#[test]
fn declared_overlays_preserve_control_and_non_route_experiments() {
    let mut request = request();
    request.work.execution_kind = ExecutionKind::RevisionImplementation;
    request.work.task_kind = TaskKind::Revision;
    request.work.created_via = "ci-fix:job".into();
    request.pins.push(pin("claude"));
    let baseline = route(&request, &fleet(), &Policy::default());
    for declaration in [
        overlay(None, Arm::Treatment),
        overlay(Some(RouteEffect::CiFixEffortStepDown), Arm::Control),
    ] {
        request.overlays = vec![declaration];
        let control = route(&request, &fleet(), &Policy::default());
        assert_eq!(baseline.candidates, control.candidates);
        assert_eq!(baseline.outcome, control.outcome);
        assert!(control.overlays[0].effective.is_empty());
    }
    request.overlays = vec![overlay(Some(RouteEffect::CiFixEffortStepDown), Arm::Treatment)];
    let treated = route(&request, &fleet(), &Policy::default());
    assert_eq!(chosen(&treated).model, chosen(&baseline).model);
    assert_eq!(chosen(&treated).effort.as_deref(), Some("medium"));
    assert_eq!(treated.overlays[0].effective, vec![chosen(&treated).clone()]);
    request.overlays[0].eligible_drivers.clear();
    assert_eq!(route(&request, &fleet(), &Policy::default()).outcome, baseline.outcome);
}

#[test]
fn investigation_effect_respects_owner_models() {
    let mut request = request();
    request.work.execution_kind = ExecutionKind::InvestigationImplementation;
    request.work.task_kind = TaskKind::Investigation;
    request.signals.reasoning = Some(ReasoningMode::Investigation);
    request.signals.effort_level = Some(EffortLevel::Large);
    request.pins.push(pin("claude"));
    let baseline = route(&request, &fleet(), &Policy::default());
    request
        .overlays
        .push(overlay(Some(RouteEffect::InvestigationRouting), Arm::Treatment));
    let treated = route(&request, &fleet(), &Policy::default());
    assert_ne!(chosen(&treated), chosen(&baseline));
    assert!(!treated.overlays[0].effective.is_empty());
    request.pins.push(Pin {
        source: PinSource::Owner,
        target: PinTarget::Model("opus".into()),
    });
    let pinned = route(&request, &fleet(), &Policy::default());
    assert_eq!(chosen(&pinned).model, "opus");
    assert!(pinned.overlays[0].effective.is_empty());
}

#[test]
fn post_merge_policy_uses_sonnet_and_respects_owner_models() {
    let mut request = request();
    request.work.execution_kind = ExecutionKind::PrReview;
    request.work.review_role = Some(ReviewRole::PostMerge);
    let post_merge = route(&request, &fleet(), &Policy::default());
    assert_eq!(post_merge.tier, Tier::ReviewBalanced);
    assert_eq!(chosen(&post_merge).model, "sonnet");
    // The shared Claude menu maps EffortLevel::Medium to high.
    assert_eq!(chosen(&post_merge).effort.as_deref(), Some("high"));
    assert!(post_merge.overlays.is_empty());
    request.pins.push(Pin {
        source: PinSource::ProductDefault,
        target: PinTarget::Model("opus".into()),
    });
    let product_default = route(&request, &fleet(), &Policy::default());
    assert_eq!(chosen(&product_default).model, "sonnet");
    request.pins[0].source = PinSource::Owner;
    assert_eq!(chosen(&route(&request, &fleet(), &Policy::default())).model, "opus");
}

#[test]
fn post_merge_policy_keeps_strong_models_for_other_drivers() {
    let mut request = request();
    request.work.execution_kind = ExecutionKind::PrReview;
    request.work.review_role = Some(ReviewRole::PostMerge);
    let mut policy = Policy::default();
    policy.fit.get_mut(&WorkClass::ReviewPostMerge).unwrap().groups = vec![vec!["codex".into()]];
    let decision = route(&request, &fleet(), &policy);
    assert_eq!(chosen(&decision).driver, "codex");
    assert_eq!(chosen(&decision).model, boss_engine_driver::codex::ASTRA_MODEL);
}

#[test]
fn codex_reasoning_effort_overlay_steps_down_standard_codex_effort_without_changing_model() {
    let mut request = request();
    request.signals.effort_level = Some(EffortLevel::Medium);
    request.signals.reasoning = Some(ReasoningMode::Standard);
    request.pins.push(pin("codex"));
    let baseline = route(&request, &fleet(), &Policy::default());
    assert_eq!(chosen(&baseline).driver, "codex");
    assert_eq!(chosen(&baseline).effort.as_deref(), Some("high"));

    let mut codex_overlay = DeclaredOverlay {
        key: "codex_reasoning_effort".into(),
        arm: Arm::Treatment,
        effect: Some(RouteEffect::CodexReasoningEffortStepDown),
        eligible_drivers: vec!["codex".into()],
    };
    request.overlays = vec![codex_overlay.clone()];
    let treated = route(&request, &fleet(), &Policy::default());
    assert_eq!(chosen(&treated).model, chosen(&baseline).model);
    assert_eq!(chosen(&treated).effort.as_deref(), Some("medium"));
    assert_eq!(treated.overlays[0].effective, vec![chosen(&treated).clone()]);

    // Investigation reasoning is never lowered by the Codex reasoning effort overlay.
    request.signals.reasoning = Some(ReasoningMode::Investigation);
    let inv_treated = route(&request, &fleet(), &Policy::default());
    assert_eq!(chosen(&inv_treated).effort.as_deref(), Some("high"));
    assert!(inv_treated.overlays[0].effective.is_empty());

    // Control arm leaves effort unchanged.
    request.signals.reasoning = Some(ReasoningMode::Standard);
    codex_overlay.arm = Arm::Control;
    request.overlays = vec![codex_overlay];
    let control = route(&request, &fleet(), &Policy::default());
    assert_eq!(control.outcome, baseline.outcome);
    assert!(control.overlays[0].effective.is_empty());
}

#[test]
fn product_default_model_pins_yield_to_the_document_tier() {
    let mut request = request();
    request.work.execution_kind = ExecutionKind::InvestigationImplementation;
    request.work.task_kind = TaskKind::Investigation;
    request.signals.reasoning = Some(ReasoningMode::Investigation);
    request.signals.effort_level = Some(EffortLevel::Large);
    request.pins.push(pin("claude"));
    request.pins.push(Pin {
        source: PinSource::ProductDefault,
        target: PinTarget::Model("sonnet".into()),
    });
    let product_default = route(&request, &fleet(), &Policy::default());
    assert_eq!(chosen(&product_default).driver, "claude");
    assert_eq!(chosen(&product_default).model, "fable");
    request.pins[1].source = PinSource::Owner;
    let owner = route(&request, &fleet(), &Policy::default());
    assert_eq!(chosen(&owner).model, "sonnet");
}

#[test]
fn fit_changes_change_identity_and_have_explicit_behavior() {
    let mut request = request();
    request.work.execution_kind = ExecutionKind::PrReview;
    request.work.review_role = Some(ReviewRole::Solo);
    let mut policy = Policy::default();
    let old_digest = policy.digest();
    // A hypothetical graduated role is a policy edit, never inferred from
    // capacity. The real fit table keeps this combination unqualified.
    policy
        .fit
        .get_mut(&WorkClass::ReviewSolo)
        .unwrap()
        .groups
        .push(vec!["agy".into()]);
    assert_ne!(policy.digest(), old_digest);
    let mut fleet = fleet();
    hold(&mut fleet, "claude", None);
    assert!(matches!(
        route(&request, &fleet, &Policy::default()).outcome,
        RouteOutcome::Wait { .. }
    ));
    let graduated = route(&request, &fleet, &policy);
    assert_eq!(chosen(&graduated).driver, "agy");
    assert_eq!(chosen(&graduated).model, "gemini-helium-high");
    assert_eq!(graduated.basis, Basis::NextGroup);
}

#[test]
fn invalid_model_pins_and_unqualified_legacy_document_tiers_wait() {
    let mut request = request();
    request.pins.push(Pin {
        source: PinSource::Owner,
        target: PinTarget::Model("  ".into()),
    });
    assert!(matches!(
        route(&request, &fleet(), &Policy::default()).outcome,
        RouteOutcome::Wait { .. }
    ));
    request.pins = vec![
        pin("codex"),
        Pin {
            source: PinSource::Owner,
            target: PinTarget::Model("gpt-6.1-sol".into()),
        },
    ];
    request.work.execution_kind = ExecutionKind::PrReviewGuide;
    assert!(matches!(
        route(&request, &fleet(), &Policy::default()).outcome,
        RouteOutcome::Wait { .. }
    ));
    request.pins.clear();
    request.work.execution_kind = ExecutionKind::InvestigationImplementation;
    request.work.task_kind = TaskKind::Investigation;
    request.signals.reasoning = None;
    let legacy = route(&request, &fleet(), &Policy::default());
    for driver in ["grok", "agy-3p"] {
        assert_eq!(
            legacy.candidates.iter().find(|c| c.driver == driver).unwrap().rejection,
            Some(Rejection::PendingTierQualification)
        );
    }
}

#[test]
fn product_default_model_field_and_pin_produce_identical_decisions_and_pin_basis_is_accurate() {
    let mut field_request = request();
    field_request.signals.reasoning = None;
    field_request.signals.effort_level = None;
    field_request.product_default_model = Some("sonnet".into());

    let mut pin_request = request();
    pin_request.signals.reasoning = None;
    pin_request.signals.effort_level = None;
    pin_request.pins.push(Pin {
        source: PinSource::ProductDefault,
        target: PinTarget::Model("sonnet".into()),
    });

    let field_decision = route(&field_request, &fleet(), &Policy::default());
    let pin_decision = route(&pin_request, &fleet(), &Policy::default());
    assert_eq!(field_decision, pin_decision);
    assert_eq!(
        serde_json::to_vec(&field_decision).unwrap(),
        serde_json::to_vec(&pin_decision).unwrap()
    );
    assert_eq!(field_decision.basis, Basis::Weighted);
    assert!(field_decision.pins.is_empty());

    // Owner model pin that narrows the multi-driver pool sets Basis::Pin.
    let mut narrowing_owner_model = request();
    narrowing_owner_model.pins.push(Pin {
        source: PinSource::Owner,
        target: PinTarget::Model("sonnet".into()),
    });
    let narrowed = route(&narrowing_owner_model, &fleet(), &Policy::default());
    assert_eq!(chosen(&narrowed).driver, "claude");
    assert_eq!(narrowed.basis, Basis::Pin);

    // Owner model pin on a single-driver role that removes no candidates does not set Basis::Pin.
    let mut non_narrowing_owner_model = request();
    non_narrowing_owner_model.work.execution_kind = ExecutionKind::PrReview;
    non_narrowing_owner_model.work.review_role = Some(ReviewRole::Solo);
    non_narrowing_owner_model.pins.push(Pin {
        source: PinSource::Owner,
        target: PinTarget::Model("sonnet".into()),
    });
    let solo_model_pin = route(&non_narrowing_owner_model, &fleet(), &Policy::default());
    assert_eq!(chosen(&solo_model_pin).driver, "claude");
    assert_eq!(solo_model_pin.basis, Basis::OnlyCandidate);

    // Driver pin always sets Basis::Pin even on a single-driver role.
    non_narrowing_owner_model.pins.push(pin("claude"));
    let solo_driver_pin = route(&non_narrowing_owner_model, &fleet(), &Policy::default());
    assert_eq!(solo_driver_pin.basis, Basis::Pin);
}

#[test]
fn decisions_round_trip_through_json_exactly_across_many_work_ids() {
    let fleet = fleet();
    let policy = Policy::default();
    let mut request = request();
    for index in 0..500 {
        request.work_item_id = format!("work-roundtrip-{index}");
        let decision = route(&request, &fleet, &policy);
        let pick = decision.pick.as_ref().expect("routed decision has a pick");
        assert!(pick.point < (1_u64 << 53));
        assert!((0.0..1.0).contains(&pick.unit_point()));
        let bytes = serde_json::to_vec(&decision).unwrap();
        let decoded: RouteDecision = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, decision, "work-roundtrip-{index}");
    }
}

#[test]
fn fleet_concurrency_cap_overflows_unpinned_work_and_holds_explicit_pins() {
    let mut fleet = fleet();
    fleet.drivers.insert(
        "bedrock".into(),
        DriverState {
            enabled: true,
            holds: vec![],
            concurrency: Some(ConcurrencyCap {
                limit: 1,
                occupancy: 0,
                next_eligible_at: Some(600),
                reason: Some("Waiting for Bedrock concurrency headroom".into()),
            }),
            ..DriverState::default()
        },
    );
    let mut policy = Policy::default();
    policy.fit.get_mut(&WorkClass::Implementation).unwrap().groups =
        vec![vec!["bedrock".into()], vec!["claude".into()]];

    // With headroom (0/1), Bedrock is admissible and chosen from the primary group.
    let request = request();
    let admitted = route(&request, &fleet, &policy);
    assert_eq!(chosen(&admitted).driver, "bedrock");
    let bedrock_admitted = admitted.candidates.iter().find(|c| c.driver == "bedrock").unwrap();
    assert_eq!(bedrock_admitted.band, CapacityBand::Open);
    assert_eq!(bedrock_admitted.verdict, Verdict::Chosen);

    // At cap (1/1), unpinned work overflows to the remaining eligible driver.
    fleet
        .drivers
        .get_mut("bedrock")
        .unwrap()
        .concurrency
        .as_mut()
        .unwrap()
        .occupancy = 1;
    let overflow = route(&request, &fleet, &policy);
    assert_eq!(chosen(&overflow).driver, "claude");
    assert_eq!(overflow.basis, Basis::NextGroup);
    let bedrock_held = overflow.candidates.iter().find(|c| c.driver == "bedrock").unwrap();
    assert_eq!(bedrock_held.band, CapacityBand::Held);
    assert_eq!(bedrock_held.rejection, Some(Rejection::Held));
    assert_eq!(bedrock_held.next_eligible_at, Some(600));
    assert_eq!(
        bedrock_held.reason.as_deref(),
        Some("Waiting for Bedrock concurrency headroom")
    );

    // Explicit --driver bedrock pin holds cleanly instead of overflowing.
    let mut pinned = request.clone();
    pinned.pins.push(pin("bedrock"));
    let waiting = route(&pinned, &fleet, &policy);
    assert_eq!(waiting.basis, Basis::Wait);
    assert!(matches!(
        waiting.outcome,
        RouteOutcome::Wait {
            next_eligible_at: Some(600),
            ..
        }
    ));

    // Combining a longer provider hold with a concurrency cap requires both to clear.
    hold(&mut fleet, "bedrock", Some(900));
    let combined = route(&pinned, &fleet, &policy);
    assert!(matches!(
        combined.outcome,
        RouteOutcome::Wait {
            next_eligible_at: Some(900),
            ..
        }
    ));
    let bedrock_combined = combined.candidates.iter().find(|c| c.driver == "bedrock").unwrap();
    assert!(bedrock_combined.reason.as_deref().unwrap().contains("provider hold"));
    assert!(
        bedrock_combined
            .reason
            .as_deref()
            .unwrap()
            .contains("Waiting for Bedrock concurrency headroom")
    );

    // FleetSnapshot JSON omits `concurrency` when None and round-trips when Some.
    let encoded = serde_json::to_vec(&fleet).unwrap();
    let decoded: FleetSnapshot = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded, fleet);
}
