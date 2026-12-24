use boss_engine_driver::DriverRegistry;
use boss_engine_effort::{
    EffortResolutionSource, PoolModelTier, SpawnResolutionError, SpawnResolutionInput, resolve_spawn_config_in,
};
use boss_engine_router::*;
use boss_protocol::{EffortLevel, ExecutionKind, ReasoningMode, ReviewModelTier, ReviewProfile, TaskKind};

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

fn request(execution_kind: ExecutionKind, task_kind: TaskKind) -> RouteRequest {
    RouteRequest::builder()
        .work_item_id("work")
        .decided_at("2026-12-14T00:00:00Z")
        .mode(DecisionMode::Shadow)
        .work(
            WorkContext::builder()
                .execution_kind(execution_kind)
                .task_kind(task_kind)
                .build(),
        )
        .build()
}

fn candidate<'a>(decision: &'a RouteDecision, driver: &str) -> &'a Candidate {
    decision.candidates.iter().find(|c| c.driver == driver).unwrap()
}

#[test]
fn ordinary_work_matches_the_same_driver_resolver_including_refusals() {
    let registry = DriverRegistry::default();
    let mut cases = Vec::new();
    for execution in ExecutionKind::ALL {
        let kind = match execution {
            ExecutionKind::TaskImplementation => TaskKind::Task,
            ExecutionKind::ChoreImplementation => TaskKind::Chore,
            ExecutionKind::RevisionImplementation => TaskKind::Revision,
            ExecutionKind::InvestigationImplementation => TaskKind::Investigation,
            ExecutionKind::ProductDesign | ExecutionKind::ProjectDesign => TaskKind::Design,
            ExecutionKind::ConflictResolution | ExecutionKind::CiRemediation | ExecutionKind::Progression => {
                TaskKind::Task
            }
            ExecutionKind::PrReview
            | ExecutionKind::PrReviewGuide
            | ExecutionKind::AnswerAgent
            | ExecutionKind::AutomationTriage => continue,
        };
        cases.push(request(execution.clone(), kind));
    }
    for provenance in ["ci-fix:check", "merge-conflict:head", "pr_review:findings", "human"] {
        let mut revision = request(ExecutionKind::RevisionImplementation, TaskKind::Revision);
        revision.work.created_via = provenance.into();
        cases.push(revision);
    }
    cases.push(request(ExecutionKind::ProjectDesign, TaskKind::DesignPostmortem));
    for mut request in cases {
        for effort in [
            None,
            Some(EffortLevel::Trivial),
            Some(EffortLevel::Small),
            Some(EffortLevel::Medium),
            Some(EffortLevel::Large),
            Some(EffortLevel::Max),
        ] {
            for reasoning in [None, Some(ReasoningMode::Standard), Some(ReasoningMode::Investigation)] {
                request.signals.effort_level = effort;
                request.signals.reasoning = reasoning;
                let decision = route(&request, &fleet(), &Policy::default());
                for driver in DRIVERS {
                    let actual = candidate(&decision, driver);
                    let capability = registry
                        .resolver(driver)
                        .unwrap()
                        .check_dispatch(&request.work.task_kind, Some(&request.work.execution_kind));
                    if capability.is_err() {
                        assert_eq!(
                            actual.rejection,
                            Some(Rejection::MissingCapability),
                            "{request:?}/{driver}"
                        );
                        continue;
                    }
                    if matches!(request.work.class(), WorkClass::Design | WorkClass::Investigation)
                        && request.work.task_kind != TaskKind::DesignPostmortem
                        && registry
                            .get(driver)
                            .unwrap()
                            .descriptor()
                            .model_menu
                            .design_investigation_model
                            .is_none()
                    {
                        assert_eq!(
                            actual.rejection,
                            Some(Rejection::PendingTierQualification),
                            "{request:?}/{driver}"
                        );
                        continue;
                    }
                    let input = SpawnResolutionInput::builder()
                        .task_driver(driver)
                        .execution_kind(&request.work.execution_kind)
                        .created_via(&request.work.created_via)
                        .kind(&request.work.task_kind)
                        .maybe_effort_level(effort)
                        .maybe_reasoning(reasoning)
                        .maybe_pool_model_override(
                            (request.work.execution_kind == ExecutionKind::Progression)
                                .then_some(PoolModelTier::Standard),
                        )
                        .build();
                    match resolve_spawn_config_in(&registry, &input) {
                        Ok(expected) => {
                            assert_eq!(actual.rejection, None, "{request:?}/{driver}");
                            assert_eq!(
                                actual.model.as_deref(),
                                Some(expected.model.as_str()),
                                "{request:?}/{driver}"
                            );
                            assert_eq!(actual.effort.as_deref(), expected.effort_value, "{request:?}/{driver}");
                            assert_eq!(actual.model_source.as_deref(), Some(expected.model_source.as_str()));
                            assert_eq!(actual.effort_source.as_deref(), Some(expected.effort_source.as_str()));
                            assert_eq!(actual.weight, BOUNDED_ADMISSION_WEIGHT_MILLI);
                        }
                        Err(SpawnResolutionError::IneligibleDesignInvestigationDriver { .. }) => {
                            assert_eq!(
                                actual.rejection,
                                Some(Rejection::PendingTierQualification),
                                "{request:?}/{driver}"
                            );
                        }
                        Err(error) => panic!("unexpected legacy refusal: {request:?}/{driver}: {error}"),
                    }
                }
            }
        }
    }
}

#[test]
fn review_profiles_use_driver_menus_and_role_qualification() {
    let registry = DriverRegistry::default();
    for role in [
        ReviewRole::Member,
        ReviewRole::Solo,
        ReviewRole::Supervisor,
        ReviewRole::PostMerge,
    ] {
        for profile in [ReviewProfile::Light, ReviewProfile::Standard, ReviewProfile::Deep] {
            for (task_kind, xhigh) in [(TaskKind::Task, false), (TaskKind::Design, true)] {
                let mut request = request(ExecutionKind::PrReview, task_kind.clone());
                request.work.review_role = Some(role);
                request.review_profile = Some(profile);
                request.review_effort = Some(EffortLevel::Large);
                request.design_reasoning_effort_xhigh = xhigh;
                let decision = route(&request, &fleet(), &Policy::default());
                for driver in DRIVERS {
                    let actual = candidate(&decision, driver);
                    let qualified = if role == ReviewRole::Member {
                        ["claude", "codex", "agy"].contains(driver)
                    } else {
                        *driver == "claude"
                    };
                    if !qualified {
                        // A driver that cannot launch a review run at all is
                        // refused on capability before role qualification.
                        let capable = !registry
                            .eligible_drivers_for_kind(&task_kind, Some(&ExecutionKind::PrReview), &[*driver])
                            .is_empty();
                        let expected = if capable {
                            Rejection::PendingRoleQualification
                        } else {
                            Rejection::MissingCapability
                        };
                        assert_eq!(
                            actual.rejection,
                            Some(expected),
                            "{role:?}/{profile:?}/{task_kind:?}/{driver}"
                        );
                        continue;
                    }
                    let tier = match role {
                        ReviewRole::Member => profile.model_tier(),
                        ReviewRole::Solo => ReviewModelTier::Fast,
                        ReviewRole::Supervisor => ReviewModelTier::Balanced,
                        ReviewRole::PostMerge => ReviewModelTier::Balanced,
                    };
                    let effort = match role {
                        ReviewRole::Solo | ReviewRole::PostMerge => EffortLevel::Medium,
                        _ => EffortLevel::Large,
                    };
                    let model = if *driver == "codex"
                        && role == ReviewRole::Member
                        && matches!(profile, ReviewProfile::Light | ReviewProfile::Standard)
                    {
                        boss_engine_driver::codex::SOL_MODEL
                    } else {
                        (registry
                            .get(driver)
                            .unwrap()
                            .descriptor()
                            .model_menu
                            .review_model_for_tier)(tier)
                    };
                    let expected = resolve_spawn_config_in(
                        &registry,
                        &SpawnResolutionInput::builder()
                            .task_driver(driver)
                            .kind(&task_kind)
                            .model_override(model)
                            .effort_level(effort)
                            .build(),
                    )
                    .unwrap();
                    assert_eq!(
                        actual.model.as_deref(),
                        Some(expected.model.as_str()),
                        "{role:?}/{profile:?}/{task_kind:?}/{driver}"
                    );
                    assert_eq!(
                        actual.effort.as_deref(),
                        expected.effort_value,
                        "{role:?}/{profile:?}/{task_kind:?}/{driver}"
                    );
                    let expected_effort_source = if expected.effort_source == EffortResolutionSource::NoEffortKnob {
                        EffortResolutionSource::NoEffortKnob
                    } else {
                        match role {
                            ReviewRole::Member | ReviewRole::Solo => EffortResolutionSource::ReviewProfile,
                            ReviewRole::Supervisor => EffortResolutionSource::ReviewSupervisorProfile,
                            ReviewRole::PostMerge => EffortResolutionSource::PostMergeReviewProfile,
                        }
                    };
                    assert_eq!(
                        actual.effort_source.as_deref(),
                        Some(expected_effort_source.as_str()),
                        "{role:?}/{profile:?}/{task_kind:?}/{driver}"
                    );
                }
            }
        }
    }
}

#[test]
fn kiro_ergo_and_claude_ladder_keep_effective_effort() {
    let mut request = request(ExecutionKind::RevisionImplementation, TaskKind::Revision);
    request.signals = Signals::builder()
        .reasoning(ReasoningMode::Standard)
        .effort_level(EffortLevel::Max)
        .build();
    let decision = route(&request, &fleet(), &Policy::default());
    let kiro = candidate(&decision, "kiro");
    assert_eq!(kiro.model.as_deref(), Some("amazon-ergo"));
    assert_eq!(kiro.effort, None);
    assert_eq!(kiro.effort_source.as_deref(), Some("no_effort_knob"));
    request.signals.reasoning = Some(ReasoningMode::Investigation);
    let strong = route(&request, &fleet(), &Policy::default());
    let kiro = candidate(&strong, "kiro");
    assert!(kiro.model.as_ref().unwrap().contains("opus"));
    assert_eq!(kiro.effort.as_deref(), Some("max"));
    assert_eq!(kiro.rejection, None);
}

#[test]
fn gemini_work_type_overrides_and_ceilings_are_preserved() {
    let mut request = request(ExecutionKind::RevisionImplementation, TaskKind::Revision);
    request.work.created_via = "ci-fix:check".into();
    request.signals = Signals::builder()
        .reasoning(ReasoningMode::Investigation)
        .effort_level(EffortLevel::Max)
        .build();
    let decision = route(&request, &fleet(), &Policy::default());
    let agy = candidate(&decision, "agy");
    assert_eq!(agy.model.as_deref(), Some("gemini-helium-xhigh"));
    assert_eq!(agy.model_source.as_deref(), Some("execution_kind"));
    {
        let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
        let legacy_decision = route(&request, &fleet(), &Policy::default());
        let legacy_agy = candidate(&legacy_decision, "agy");
        assert_eq!(legacy_agy.model.as_deref(), Some("gemini-4-hydrogen-xhigh"));
        assert_eq!(legacy_agy.model_source.as_deref(), Some("execution_kind"));
    }
    request.work.execution_kind = ExecutionKind::ProjectDesign;
    request.work.task_kind = TaskKind::Design;
    request.work.created_via.clear();
    let design = route(&request, &fleet(), &Policy::default());
    let agy = candidate(&design, "agy");
    assert_eq!(agy.model.as_deref(), Some("gemini-4-carbon-high"));
    assert_eq!(agy.effort.as_deref(), Some("high"));
    assert_eq!(candidate(&design, "kiro").rejection, Some(Rejection::MissingCapability));
    for driver in ["grok", "agy-3p"] {
        assert_eq!(
            candidate(&design, driver).rejection,
            Some(Rejection::PendingTierQualification)
        );
    }
}

#[test]
fn antigravity_third_party_clamps_only_to_qualified_claude_ids() {
    let mut request = request(ExecutionKind::TaskImplementation, TaskKind::Task);
    request.signals = Signals::builder()
        .reasoning(ReasoningMode::Standard)
        .effort_level(EffortLevel::Max)
        .build();
    let standard = route(&request, &fleet(), &Policy::default());
    let agy = candidate(&standard, "agy-3p");
    assert_eq!(agy.model.as_deref(), Some("claude-sonnet-5-5-high"));
    assert_eq!(agy.effort.as_deref(), Some("high"));
    request.pins.push(Pin {
        source: PinSource::Owner,
        target: PinTarget::Model("claude-opus-5-5".into()),
    });
    let pinned = route(&request, &fleet(), &Policy::default());
    assert_eq!(
        candidate(&pinned, "agy-3p").model.as_deref(),
        Some("claude-opus-5-5-high")
    );
    request.pins[0].target = PinTarget::Model("gpt-6-astra".into());
    let gpt = route(&request, &fleet(), &Policy::default());
    assert_eq!(candidate(&gpt, "agy-3p").rejection, Some(Rejection::ModelResolution));
}

#[test]
fn fixed_roles_preserve_current_profiles() {
    let registry = DriverRegistry::default();
    for kind in [ExecutionKind::PrReviewGuide, ExecutionKind::AnswerAgent] {
        let mut request = request(
            kind.clone(),
            if kind == ExecutionKind::PrReviewGuide {
                TaskKind::Design
            } else {
                TaskKind::Task
            },
        );
        request.design_reasoning_effort_xhigh = kind == ExecutionKind::PrReviewGuide;
        request.signals = Signals::builder()
            .effort_level(EffortLevel::Large)
            .reasoning(ReasoningMode::Standard)
            .build();
        let (driver, input) = match kind {
            ExecutionKind::PrReviewGuide => (
                "codex",
                SpawnResolutionInput::builder()
                    .task_driver("codex")
                    .model_override(boss_engine_driver::codex::ASTRA_MODEL)
                    .effort_level(EffortLevel::Small)
                    .build(),
            ),
            _ => (
                "claude",
                SpawnResolutionInput::builder()
                    .task_driver("claude")
                    .reasoning(ReasoningMode::Standard)
                    .effort_level(EffortLevel::Large)
                    .build(),
            ),
        };
        let expected = resolve_spawn_config_in(&registry, &input).unwrap();
        let decision = route(&request, &fleet(), &Policy::default());
        let actual = candidate(&decision, driver);
        assert_eq!(actual.model.as_deref(), Some(expected.model.as_str()));
        assert_eq!(actual.effort.as_deref(), expected.effort_value);
        let expected_effort_source = if kind == ExecutionKind::PrReviewGuide {
            EffortResolutionSource::ReviewGuideProfile
        } else {
            expected.effort_source
        };
        assert_eq!(actual.effort_source.as_deref(), Some(expected_effort_source.as_str()));
        assert_eq!(actual.verdict, Verdict::Chosen);
    }
}

#[test]
fn automation_triage_uses_the_cheap_tier_across_ordinary_drivers() {
    let registry = DriverRegistry::default();
    let (effort, reasoning) = boss_engine_effort::automation_triage_model_defaults();
    let mut request = request(ExecutionKind::AutomationTriage, TaskKind::Chore);
    request.signals = Signals::builder()
        .effort_level(EffortLevel::Large)
        .reasoning(ReasoningMode::Investigation)
        .build();
    request.product_default_model = Some("gpt-6-terra".into());
    let decision = route(&request, &fleet(), &Policy::default());
    assert_eq!(decision.work_class, WorkClass::AutomationTriage);
    assert_eq!(
        decision.tier,
        Tier::Standard,
        "triage records Standard even when the request carries investigation reasoning"
    );
    assert_ne!(
        decision.basis,
        Basis::OnlyCandidate,
        "triage must not be a single-driver pin"
    );
    let mut admissible = 0;
    for driver in DRIVERS {
        let actual = candidate(&decision, driver);
        let capability = registry
            .resolver(driver)
            .unwrap()
            .check_dispatch(&TaskKind::Chore, Some(&ExecutionKind::AutomationTriage));
        if capability.is_err() {
            assert_eq!(actual.rejection, Some(Rejection::MissingCapability), "{driver}");
            continue;
        }
        let input = SpawnResolutionInput::builder()
            .task_driver(driver)
            .execution_kind(&ExecutionKind::AutomationTriage)
            .effort_level(effort)
            .reasoning(reasoning)
            .build();
        let expected = resolve_spawn_config_in(&registry, &input).unwrap();
        assert_eq!(actual.rejection, None, "{driver}");
        assert_eq!(actual.model.as_deref(), Some(expected.model.as_str()), "{driver}");
        assert_ne!(
            actual.model.as_deref(),
            Some("gpt-6-terra"),
            "{driver}: product default model must not leak onto triage"
        );
        assert_eq!(actual.effort.as_deref(), expected.effort_value, "{driver}");
        admissible += 1;
    }
    assert!(
        admissible > 1,
        "triage must be allocated among ordinary drivers, got {admissible} admissible"
    );
    match decision.outcome {
        RouteOutcome::Route { route } => {
            assert!(
                DRIVERS.contains(&route.driver.as_str()),
                "chosen driver {} must be in the ordinary roster",
                route.driver
            );
        }
        other => panic!("triage must route, got {other:?}"),
    }
}
