use super::*;
use boss_protocol::{CreateChoreInput, CreateExecutionInput, DriverTrafficSplit, ExecutionStatus, ReasoningMode};
use boss_work_db_test_support::WorkDbFixtures as _;

#[tokio::test]
async fn launch_rechecks_shares_changed_after_claim_for_implementations_revisions_and_reviews() {
    for opencode in [false, true] {
        let _switch = boss_engine_driver::test_support::bedrock_opencode_override(opencode);
        let workspace = tempfile::tempdir().unwrap();
        let (_db_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        for kind in [
            ExecutionKind::TaskImplementation,
            ExecutionKind::ChoreImplementation,
            ExecutionKind::RevisionImplementation,
            ExecutionKind::ConflictResolution,
            ExecutionKind::CiRemediation,
            ExecutionKind::PrReview,
        ] {
            for old_split in [
                DriverTrafficSplit {
                    bedrock: 100,
                    ..DriverTrafficSplit::new(0, 0, 0, 0)
                },
                DriverTrafficSplit::new(100, 0, 0, 0),
                DriverTrafficSplit::new(0, 100, 0, 0),
                DriverTrafficSplit::new(0, 0, 100, 0),
                DriverTrafficSplit {
                    kiro: 100,
                    ..DriverTrafficSplit::new(0, 0, 0, 0)
                },
            ] {
                db.set_driver_traffic_split(old_split).unwrap();
                let chore = db
                    .fixture_chore(
                        CreateChoreInput::builder()
                            .product_id(&product.id)
                            .name(format!("queued large worker {kind} {old_split:?}"))
                            .effort_level(EffortLevel::Large)
                            .reasoning(ReasoningMode::Standard)
                            .autostart(false)
                            .build(),
                    )
                    .unwrap();
                let execution = db
                    .create_execution(
                        CreateExecutionInput::builder()
                            .work_item_id(&chore.id)
                            .kind(kind.clone())
                            .status(ExecutionStatus::Ready)
                            .build(),
                    )
                    .unwrap();
                let needs_outcomes = matches!(kind, ExecutionKind::ConflictResolution | ExecutionKind::CiRemediation);
                db.claim_execution_for_dispatch(&execution.id).unwrap();
                // The selected driver's share becomes zero after the claim but
                // before launch composition, as can happen while cube prepares a
                // workspace.
                let (split, expected) = if old_split.codex == 100 {
                    (DriverTrafficSplit::new(0, 100, 0, 0), "claude")
                } else {
                    (DriverTrafficSplit::new(0, 0, 100, 0), "codex")
                };
                db.set_driver_traffic_split(split).unwrap();
                let worker = if kind == ExecutionKind::PrReview {
                    "review-1"
                } else {
                    "worker-1"
                };
                let item = db.get_work_item(&chore.id).unwrap();
                let composed = compose_worker_spawn(
                    &db,
                    worker,
                    &execution,
                    &item,
                    workspace.path(),
                    None,
                    WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
                )
                .await;
                let composed = composed.unwrap();
                if kind == ExecutionKind::PrReview {
                    assert_eq!(composed.spawn_config.driver, "claude");
                    assert_eq!(composed.spawn_config.driver_source.as_str(), "pool_policy");
                } else {
                    let expected = if needs_outcomes {
                        let expected_reason = if opencode && split.claude == 100 {
                            REASON_ALLOCATION
                        } else {
                            REASON_CAPABILITY
                        };
                        assert_eq!(
                            db.get_execution_driver_decision(&execution.id).unwrap().unwrap().reason,
                            expected_reason,
                        );
                        "claude"
                    } else {
                        expected
                    };
                    assert_eq!(composed.spawn_config.driver, expected);
                    assert_eq!(composed.spawn_config.driver_source.as_str(), "traffic_allocation");
                    assert_eq!(
                        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
                        Some(expected)
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn launch_surfaces_allocation_errors_instead_of_using_engine_default() {
    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product(&db);
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("no launchable share")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    db.update_work_item(
        &chore.id,
        crate::work::WorkItemPatch {
            model_override: Some("opus".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let item = db.get_work_item(&chore.id).unwrap();
    let result = compose_worker_spawn(
        &db,
        "worker-1",
        &execution,
        &item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
    )
    .await;
    let err = result
        .err()
        .expect("launch must fail when no eligible driver has a share");
    assert!(err.to_string().contains("0 share"), "{err}");
    assert!(err.to_string().contains("claude excluded: 0% share"), "{err}");
}

/// A product default that lacks the design/investigation tier model yields to
/// the recorded allocation, so the spawned driver, the spawn-config source,
/// the saved decision and the hook lookup all name the same driver, and a
/// driver at 0% share is never launched.
#[tokio::test]
async fn tier_row_with_grok_product_default_spawns_on_the_allocated_driver() {
    for design in [true, false] {
        let workspace = tempfile::tempdir().unwrap();
        let (_db_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        db.update_product(
            &product.id,
            crate::work::WorkItemPatch::builder().default_driver("grok").build(),
            "human",
        )
        .unwrap();
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
            .unwrap();
        let reasoning = if design {
            ReasoningMode::Standard
        } else {
            ReasoningMode::Investigation
        };
        let chore = db
            .fixture_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("tier row under a grok product default")
                    .autostart(false)
                    .reasoning(reasoning)
                    .build(),
            )
            .unwrap();
        if design {
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET kind = 'design' WHERE id = ?1", [&chore.id])
                .unwrap();
        }
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let item = db.get_work_item(&chore.id).unwrap();
        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        let saved = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(composed.spawn_config.driver, "codex", "design={design}");
        assert_eq!(composed.spawn_config.driver_source.as_str(), "traffic_allocation");
        assert_eq!(saved.driver.as_deref(), Some("codex"));
        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
            Some("codex")
        );
    }
}

#[tokio::test]
async fn agy_uses_row_effort_and_execution_role_at_composition() {
    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product(&db);
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    for (kind, effort, reasoning, created_via, expected, expected_legacy) in [
        (
            ExecutionKind::ChoreImplementation,
            EffortLevel::Small,
            ReasoningMode::Standard,
            "human",
            "gemini-helium-medium",
            "gemini-4-hydrogen-medium",
        ),
        (
            ExecutionKind::ChoreImplementation,
            EffortLevel::Large,
            ReasoningMode::Standard,
            "human",
            "gemini-helium-xhigh",
            "gemini-4-neon-xhigh",
        ),
        (
            ExecutionKind::ChoreImplementation,
            EffortLevel::Large,
            ReasoningMode::Investigation,
            "human",
            "gemini-4-carbon-high",
            "gemini-4-carbon-high",
        ),
        (
            ExecutionKind::RevisionImplementation,
            EffortLevel::Large,
            ReasoningMode::Standard,
            boss_protocol::CREATED_VIA_CI_FIX_PREFIX,
            "gemini-helium-xhigh",
            "gemini-4-hydrogen-xhigh",
        ),
        (
            ExecutionKind::RevisionImplementation,
            EffortLevel::Large,
            ReasoningMode::Standard,
            boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
            "gemini-helium-xhigh",
            "gemini-4-neon-xhigh",
        ),
    ] {
        let chore = db
            .fixture_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!(
                        "Gemini launch policy {kind} {effort:?} {reasoning:?} {created_via}"
                    ))
                    .effort_level(effort)
                    .reasoning(reasoning)
                    // Investigation auto-allocation remains Claude/Codex-only;
                    // an explicit agy driver choice uses its Carbon tier.
                    .maybe_driver((reasoning == ReasoningMode::Investigation).then_some("agy"))
                    .created_via(created_via)
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(kind)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &db.get_work_item(&chore.id).unwrap(),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_eq!(composed.spawn_config.driver, "agy");
        assert_eq!(composed.spawn_config.model, expected);

        let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
        let composed_legacy = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &db.get_work_item(&chore.id).unwrap(),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_eq!(composed_legacy.spawn_config.driver, "agy");
        assert_eq!(composed_legacy.spawn_config.model, expected_legacy);
    }
}

#[tokio::test]
async fn kiro_composition_uses_qualified_models_and_follows_experiment_scope() {
    use crate::feature_flags::{
        EXPERIMENT_REGISTRY, ExperimentArm, ExperimentArmSet, ExperimentLane, FeatureFlagsStore,
    };
    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product(&db);
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(workspace.path().join("flags.toml")));
    flags.load().unwrap();
    flags.set(crate::feature_flags::TOKEN_EXPERIMENTS_FLAG, true).unwrap();
    for spec in EXPERIMENT_REGISTRY.iter() {
        flags.set(spec.key, true).unwrap();
        for required in spec.requires {
            flags.set(required, true).unwrap();
        }
        if spec.splits {
            flags
                .set(&crate::feature_flags::ab_split_flag_name(spec.key), false)
                .unwrap();
        }
    }
    for (reasoning, model_override, model, effort) in [
        (ReasoningMode::Standard, None, "amazon-ergo", None),
        (ReasoningMode::Investigation, None, "claude-opus-5.5", Some("xhigh")),
        (
            ReasoningMode::Standard,
            Some("claude-sonnet-5.5"),
            "claude-sonnet-5.5",
            Some("xhigh"),
        ),
    ] {
        let chore = db
            .fixture_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!("Kiro pinned at zero share: {model}"))
                    .driver("kiro")
                    .effort_level(EffortLevel::Large)
                    .reasoning(reasoning)
                    .maybe_model_override(model_override)
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &db.get_work_item(&chore.id).unwrap(),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .feature_flags(flags.clone())
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(db.get_driver_traffic_split().unwrap().kiro, 0);
        assert_eq!(composed.spawn_config.driver, "kiro");
        assert_eq!(composed.spawn_config.model, model);
        assert_eq!(composed.spawn_config.effort_value, effort);
        let arms = ExperimentArmSet::decode(composed.spawn_config.experiment_arms.as_deref().unwrap()).unwrap();
        for spec in EXPERIMENT_REGISTRY.iter() {
            if spec.lane == Some(ExperimentLane::CoordinatorContext) {
                assert_eq!(
                    arms.get(spec.key),
                    None,
                    "{} must be omitted from worker arm sets",
                    spec.key
                );
            } else if spec.focus.applicable_drivers.includes("kiro") {
                assert!(
                    matches!(
                        arms.get(spec.key),
                        Some(ExperimentArm::Treatment | ExperimentArm::Control)
                    ),
                    "{} should enrol Kiro when the flag is on",
                    spec.key
                );
            } else {
                assert_eq!(arms.get(spec.key), Some(ExperimentArm::NotApplicable), "{}", spec.key);
            }
        }
    }

    flags
        .set(crate::feature_flags::KIRO_EXPERIMENT_ENROLMENT_FLAG, false)
        .unwrap();
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Kiro enrolment off")
                .driver("kiro")
                .effort_level(EffortLevel::Large)
                .reasoning(ReasoningMode::Standard)
                .autostart(false)
                .build(),
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let composed = compose_worker_spawn(
        &db,
        "worker-1",
        &execution,
        &db.get_work_item(&chore.id).unwrap(),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    let arms = ExperimentArmSet::decode(composed.spawn_config.experiment_arms.as_deref().unwrap()).unwrap();
    for spec in EXPERIMENT_REGISTRY.iter() {
        if spec.lane == Some(ExperimentLane::CoordinatorContext) {
            continue;
        }
        assert_eq!(
            arms.get(spec.key),
            Some(ExperimentArm::NotApplicable),
            "{} with enrolment off",
            spec.key
        );
    }
}
