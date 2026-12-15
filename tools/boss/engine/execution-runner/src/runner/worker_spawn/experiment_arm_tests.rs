//! The experiment arms a caller hands `compose_worker_spawn` reach both the
//! prompt (as a plain option) and `SpawnConfig` (as the set the dispatch
//! site records), and the default is "nothing was running".

use super::*;
use crate::feature_flags::{
    BATCHED_SEARCH_EXPERIMENT, BLOCKING_WAITS_EXPERIMENT, ExperimentArm, ExperimentArmSet, SLIM_WORKER_BRIEF_EXPERIMENT,
};
use crate::work::Task;
use boss_protocol::{ExecutionStatus, TaskStatus};

const RULE: &str = "**Batch independent tool calls.**";
const LONG_COMMAND_RULE: &str = "**Long commands.**";
const SLIM_REBASE_POINTER: &str = "\"Before every PR branch push\" section in the worker rules";

async fn compose_with(arms: Option<ExperimentArmSet>, workspace: &Path) -> ComposedWorkerSpawn {
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let execution = WorkExecution::builder()
        .id("exec_arms_01")
        .work_item_id("task-arms")
        .kind(ExecutionKind::ChoreImplementation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:org/repo.git")
        .workspace_path(workspace.to_string_lossy())
        .created_at("2026-05-15T00:00:00Z")
        .build();
    let task = Task::builder()
        .id("task-arms")
        .product_id("prod-arms")
        .kind(TaskKind::Chore)
        .name("Widget import")
        .description("Implement widget import.")
        .status(TaskStatus::Todo)
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build();
    let opts = WorkerSpawnOpts::builder()
        .review_signal_checks(|_| &[])
        .run_done_proposals_seam_enabled(true);
    let opts = match arms {
        Some(arms) => opts.experiment_arms(arms).build(),
        None => opts.build(),
    };
    compose_worker_spawn(
        &db,
        "worker-arms",
        &execution,
        &WorkItem::Chore(task),
        workspace,
        None,
        opts,
    )
    .await
    .unwrap()
}

fn set(arm: ExperimentArm) -> ExperimentArmSet {
    let mut arms = ExperimentArmSet::new();
    arms.insert(BATCHED_SEARCH_EXPERIMENT, arm);
    arms
}

fn slim_set(arm: ExperimentArm) -> ExperimentArmSet {
    let mut arms = ExperimentArmSet::new();
    arms.insert(SLIM_WORKER_BRIEF_EXPERIMENT, arm);
    arms
}

/// Compose a design or investigation task at `effort` under `arm` of the
/// `investigation_routing` experiment, and return what it launches with.
async fn compose_tiered(
    kind: TaskKind,
    reasoning: Option<boss_protocol::ReasoningMode>,
    effort: boss_protocol::EffortLevel,
    arm: Option<ExperimentArm>,
    workspace: &Path,
) -> crate::effort::SpawnConfig {
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let execution = WorkExecution::builder()
        .id("exec_route_01")
        .work_item_id("task-route")
        .kind(ExecutionKind::ChoreImplementation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:org/repo.git")
        .workspace_path(workspace.to_string_lossy())
        .created_at("2026-05-15T00:00:00Z")
        .build();
    let task = Task::builder()
        .id("task-route")
        .product_id("prod-route")
        .kind(kind)
        .name("Investigate")
        .description("Investigate the thing.")
        .status(TaskStatus::Todo)
        .effort_level(effort)
        .maybe_reasoning(reasoning)
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build();
    let mut arms = ExperimentArmSet::new();
    if let Some(arm) = arm {
        arms.insert(crate::feature_flags::INVESTIGATION_ROUTING_EXPERIMENT, arm);
    }
    compose_worker_spawn(
        &db,
        "worker-route",
        &execution,
        &WorkItem::Chore(task),
        workspace,
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(arms)
            .build(),
    )
    .await
    .unwrap()
    .spawn_config
}

#[tokio::test]
async fn investigation_routing_reaches_the_launch_only_for_a_treated_family_at_each_level() {
    use boss_protocol::{EffortLevel, ReasoningMode};
    let workspace = tempfile::tempdir().unwrap();
    // (level, treated model, treated effort, control model, control effort)
    let cases = [
        (EffortLevel::Small, "opus", "medium", "opus", "medium"),
        (EffortLevel::Medium, "opus", "high", "opus", "high"),
        (EffortLevel::Large, "fable", "high", "fable", "xhigh"),
    ];
    for (level, treated_model, treated_effort, control_model, control_effort) in cases {
        let treated = compose_tiered(
            TaskKind::Chore,
            Some(ReasoningMode::Investigation),
            level,
            Some(ExperimentArm::Treatment),
            workspace.path(),
        )
        .await;
        assert_eq!(treated.model, treated_model, "{level:?}");
        assert_eq!(treated.effort_value, Some(treated_effort), "{level:?}");

        for arm in [None, Some(ExperimentArm::Control), Some(ExperimentArm::Stopped)] {
            let untreated = compose_tiered(
                TaskKind::Chore,
                Some(ReasoningMode::Investigation),
                level,
                arm,
                workspace.path(),
            )
            .await;
            assert_eq!(untreated.model, control_model, "{level:?} {arm:?}");
            assert_eq!(untreated.effort_value, Some(control_effort), "{level:?} {arm:?}");
        }
    }
}

#[tokio::test]
async fn investigation_routing_does_not_touch_an_ordinary_task() {
    use boss_protocol::{EffortLevel, ReasoningMode};
    let workspace = tempfile::tempdir().unwrap();
    let treated = compose_tiered(
        TaskKind::Chore,
        Some(ReasoningMode::Standard),
        EffortLevel::Large,
        Some(ExperimentArm::Treatment),
        workspace.path(),
    )
    .await;
    assert_eq!(treated.model, "sonnet");
    assert_eq!(treated.effort_value, Some("xhigh"));
}

#[tokio::test]
async fn a_caller_that_resolves_no_arms_records_an_empty_set_and_is_never_treated() {
    // The remote spawn path builds its options without arms.
    let workspace = tempfile::tempdir().unwrap();
    let composed = compose_with(None, workspace.path()).await;
    assert_eq!(composed.spawn_config.experiment_arms.as_deref(), Some("{}"));
    assert!(!composed.prompt_text.contains(RULE));
    assert!(!composed.prompt_text.contains(LONG_COMMAND_RULE));
    assert!(!composed.prompt_text.contains(SLIM_REBASE_POINTER));
}

#[tokio::test]
async fn a_recorded_batched_search_arm_does_not_change_the_brief() {
    let workspace = tempfile::tempdir().unwrap();
    let untreated = compose_with(None, workspace.path()).await;
    assert!(!untreated.prompt_text.contains(RULE));
    for (arm, recorded) in [
        (ExperimentArm::Treatment, r#"{"batched_search":"treatment"}"#),
        (ExperimentArm::Control, r#"{"batched_search":"control"}"#),
        (ExperimentArm::Stopped, r#"{"batched_search":"stopped"}"#),
    ] {
        let composed = compose_with(Some(set(arm)), workspace.path()).await;
        assert_eq!(composed.prompt_text, untreated.prompt_text, "{arm:?}");
        assert!(
            !composed.prompt_text.contains(RULE),
            "{arm:?} must not revive the dropped batching rule"
        );
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(recorded),
            "{arm:?}"
        );
    }
}

#[tokio::test]
async fn slim_worker_brief_treatment_shrinks_the_brief_and_is_recorded() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
    let untreated = compose_with(None, workspace.path()).await;
    let treated = compose_with(Some(slim_set(ExperimentArm::Treatment)), workspace.path()).await;
    assert!(
        treated.prompt_text.contains(SLIM_REBASE_POINTER),
        "treated prompt should carry the slim rebase pointer"
    );
    assert!(
        !treated.prompt_text.contains("### Before every PR branch push"),
        "treated prompt should not duplicate the long-form pre-push rebase block"
    );
    assert!(
        treated.prompt_text.len() < untreated.prompt_text.len(),
        "treated brief ({}) must be smaller than control ({})",
        treated.prompt_text.len(),
        untreated.prompt_text.len(),
    );
    assert_eq!(
        treated.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"slim_worker_brief":"treatment"}"#)
    );
    for (arm, recorded) in [
        (ExperimentArm::Control, r#"{"slim_worker_brief":"control"}"#),
        (ExperimentArm::Stopped, r#"{"slim_worker_brief":"stopped"}"#),
    ] {
        let composed = compose_with(Some(slim_set(arm)), workspace.path()).await;
        assert_eq!(composed.prompt_text, untreated.prompt_text, "{arm:?}");
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(recorded),
            "{arm:?}"
        );
    }
}

async fn compose_ci_fix_revision_full(
    created_via: &str,
    reasoning: boss_protocol::ReasoningMode,
    effort: boss_protocol::EffortLevel,
    arms: ExperimentArmSet,
    workspace: &Path,
) -> ComposedWorkerSpawn {
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let execution = WorkExecution::builder()
        .id("exec_cifix_01")
        .work_item_id("rev-cifix")
        .kind(ExecutionKind::RevisionImplementation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:org/repo.git")
        .workspace_path(workspace.to_string_lossy())
        .created_at("2026-05-15T00:00:00Z")
        .build();
    let task = Task::builder()
        .id("rev-cifix")
        .product_id("prod-cifix")
        .kind(TaskKind::Revision)
        .name("CI fix revision")
        .description("Diagnose queue eviction.")
        .status(TaskStatus::Todo)
        .created_via(created_via)
        .effort_level(effort)
        .reasoning(reasoning)
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build();
    compose_worker_spawn(
        &db,
        "worker-cifix",
        &execution,
        &WorkItem::Task(task),
        workspace,
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(arms)
            .build(),
    )
    .await
    .unwrap()
}

async fn compose_ci_fix_revision(
    created_via: &str,
    reasoning: boss_protocol::ReasoningMode,
    effort: boss_protocol::EffortLevel,
    arms: ExperimentArmSet,
    workspace: &Path,
) -> crate::effort::SpawnConfig {
    compose_ci_fix_revision_full(created_via, reasoning, effort, arms, workspace)
        .await
        .spawn_config
}

/// `investigation_routing` must never reroute no-evidence CI-fix revisions,
/// and retired `ci_fix_standard_tier` arms no longer step them down while
/// ordinary design/investigation work is still routed.
#[tokio::test]
async fn investigation_routing_does_not_reroute_no_evidence_ci_fix_revisions() {
    use crate::feature_flags::{CI_FIX_STANDARD_TIER_EXPERIMENT, INVESTIGATION_ROUTING_EXPERIMENT};
    use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, EffortLevel, ReasoningMode};

    let workspace = tempfile::tempdir().unwrap();
    let created_via = format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1");
    for level in [EffortLevel::Small, EffortLevel::Medium, EffortLevel::Large] {
        for ci_arm in [
            None,
            Some(ExperimentArm::Control),
            Some(ExperimentArm::Treatment),
            Some(ExperimentArm::Stopped),
        ] {
            let mut treated_arms = ExperimentArmSet::new();
            let mut control_arms = ExperimentArmSet::new();
            if let Some(arm) = ci_arm {
                treated_arms.insert(CI_FIX_STANDARD_TIER_EXPERIMENT, arm);
                control_arms.insert(CI_FIX_STANDARD_TIER_EXPERIMENT, arm);
            }
            treated_arms.insert(INVESTIGATION_ROUTING_EXPERIMENT, ExperimentArm::Treatment);
            control_arms.insert(INVESTIGATION_ROUTING_EXPERIMENT, ExperimentArm::Control);

            let under_treated = compose_ci_fix_revision(
                &created_via,
                ReasoningMode::Investigation,
                level,
                treated_arms,
                workspace.path(),
            )
            .await;
            let under_control = compose_ci_fix_revision(
                &created_via,
                ReasoningMode::Investigation,
                level,
                control_arms,
                workspace.path(),
            )
            .await;

            assert_eq!(under_treated.model, under_control.model, "{level:?} {ci_arm:?}");
            assert_eq!(
                under_treated.effort_value, under_control.effort_value,
                "{level:?} {ci_arm:?}"
            );
            assert_eq!(
                under_treated.model_source, under_control.model_source,
                "{level:?} {ci_arm:?}"
            );
            assert_eq!(
                under_treated.model,
                if level == EffortLevel::Large { "fable" } else { "opus" },
                "{level:?} {ci_arm:?}"
            );
            assert_eq!(
                under_treated.model_source,
                crate::effort::ModelResolutionSource::DesignInvestigationTier,
                "{level:?} {ci_arm:?}"
            );
        }
    }
    // Ordinary design/investigation work is still routed.
    let design = compose_tiered(
        TaskKind::Design,
        Some(ReasoningMode::Investigation),
        EffortLevel::Small,
        Some(ExperimentArm::Treatment),
        workspace.path(),
    )
    .await;
    assert_eq!(design.model, "opus");
}

fn mint_evidence_ci_fix(db: &WorkDb, workspace: &Path, effort: boss_protocol::EffortLevel) -> (Task, WorkExecution) {
    use crate::test_support::{create_product, create_test_chore};
    use crate::work::CreateExecutionInput;
    use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, CreateRevisionInput, ReasoningMode};

    let product_id = create_product(db);
    let parent = create_test_chore(db, product_id, "parent pr");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/org/repo/pull/9' WHERE id = ?1",
            [&parent.id],
        )
        .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description("Fix failing unit test.")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}att-1"))
                .effort_level(effort)
                .reasoning(ReasoningMode::Standard)
                .build(),
            &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .workspace_path(workspace.to_string_lossy().into_owned())
                .build(),
        )
        .unwrap();
    (revision, execution)
}

/// Toggling `ci_fix_standard_tier_v2` or its split between minting the revision
/// and its first launch cannot split the recorded arm from the effort that runs.
#[tokio::test]
async fn ci_fix_standard_tier_v2_matches_recorded_arm_when_flags_toggle_before_first_launch() {
    use crate::feature_flags::{
        CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG, CI_FIX_STANDARD_TIER_V2_EXPERIMENT, FeatureFlagsStore,
        TREATMENT_BUCKET_LIMIT,
    };
    use crate::runner::experiment_arms::resolve_launch_experiment_arms;
    use boss_protocol::{EffortLevel, ReasoningMode};

    let workspace = tempfile::tempdir().unwrap();
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml"));
    flags.load().unwrap();

    // Case 1: minted with key off, then key turned on (split off) before first launch.
    let (revision, execution) = mint_evidence_ci_fix(&db, workspace.path(), EffortLevel::Medium);
    flags.set(CI_FIX_STANDARD_TIER_V2_EXPERIMENT, true).unwrap();
    flags.set(CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG, false).unwrap();
    let arms = resolve_launch_experiment_arms(&flags, &db, &execution, "claude");
    assert_eq!(
        arms.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
        Some(ExperimentArm::Treatment)
    );
    let composed = compose_worker_spawn(
        &db,
        "worker-1",
        &execution,
        &WorkItem::Task(revision),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(arms)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(composed.spawn_config.model, "sonnet");
    assert_eq!(composed.spawn_config.reasoning, Some(ReasoningMode::Standard));
    assert_eq!(composed.spawn_config.effort_level, Some(EffortLevel::Small));
    assert_eq!(composed.spawn_config.effort_value, Some("medium"));
    assert_eq!(
        composed.spawn_config.matched_experiments,
        Some(vec![CI_FIX_STANDARD_TIER_V2_EXPERIMENT.to_owned()])
    );
    assert_eq!(
        composed.applications.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
        Some(&crate::work::TreatmentApplication::applied(Some("model")))
    );

    // Case 2: minted with split off (all treated), then split turned on before first launch
    // for a family that hashes into control.
    let (control_rev, control_exec) = loop {
        let (rev, exec) = mint_evidence_ci_fix(&db, workspace.path(), EffortLevel::Medium);
        let family = db.experiment_family_root(&exec).unwrap();
        if crate::work::experiment_bucket(&family, CI_FIX_STANDARD_TIER_V2_EXPERIMENT) >= TREATMENT_BUCKET_LIMIT {
            break (rev, exec);
        }
    };
    flags.set(CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG, true).unwrap();
    let arms = resolve_launch_experiment_arms(&flags, &db, &control_exec, "claude");
    assert_eq!(
        arms.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
        Some(ExperimentArm::Control)
    );
    let composed = compose_worker_spawn(
        &db,
        "worker-1",
        &control_exec,
        &WorkItem::Task(control_rev),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(arms)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(composed.spawn_config.model, "sonnet");
    assert_eq!(composed.spawn_config.reasoning, Some(ReasoningMode::Standard));
    assert_eq!(composed.spawn_config.effort_level, Some(EffortLevel::Medium));
    assert_eq!(composed.spawn_config.effort_value, Some("high"));
    assert_eq!(
        composed.spawn_config.matched_experiments,
        Some(vec![CI_FIX_STANDARD_TIER_V2_EXPERIMENT.to_owned()])
    );
}

/// A retry after turning off the key or master switch records `stopped` and
/// reverts to the revision's original effort level.
#[tokio::test]
async fn ci_fix_standard_tier_v2_retry_after_stop_reverts_to_control_effort() {
    use crate::feature_flags::{
        CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG, CI_FIX_STANDARD_TIER_V2_EXPERIMENT, FeatureFlagsStore,
        TOKEN_EXPERIMENTS_FLAG,
    };
    use crate::runner::experiment_arms::resolve_launch_experiment_arms;
    use crate::work::ExecutionLaunchRecord;
    use boss_protocol::{EffortLevel, ReasoningMode};

    let workspace = tempfile::tempdir().unwrap();
    for stop_flag in [CI_FIX_STANDARD_TIER_V2_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG] {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let flags_dir = tempfile::tempdir().unwrap();
        let flags = FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml"));
        flags.load().unwrap();
        flags.set(CI_FIX_STANDARD_TIER_V2_EXPERIMENT, true).unwrap();
        flags.set(CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG, false).unwrap();

        let (revision, execution) = mint_evidence_ci_fix(&db, workspace.path(), EffortLevel::Large);
        let first_arms = resolve_launch_experiment_arms(&flags, &db, &execution, "claude");
        assert_eq!(
            first_arms.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        let first = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &WorkItem::Task(revision.clone()),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .experiment_arms(first_arms)
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(first.spawn_config.model, "sonnet");
        assert_eq!(first.spawn_config.effort_level, Some(EffortLevel::Medium));
        assert_eq!(first.spawn_config.effort_value, Some("high"));
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&execution.id)
                .driver(&first.spawn_config.driver)
                .model(&first.spawn_config.model)
                .maybe_effort_level(first.spawn_config.effort_level)
                .maybe_effort_value(first.spawn_config.persisted_effort_value())
                .effort_source(first.spawn_config.effort_source.as_str())
                .maybe_experiment_arms(first.spawn_config.experiment_arms.as_deref())
                .build(),
        )
        .unwrap();

        flags.set(stop_flag, false).unwrap();
        let retry_arms = resolve_launch_experiment_arms(&flags, &db, &execution, "claude");
        assert_eq!(
            retry_arms.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
            Some(ExperimentArm::Stopped),
            "stop_flag={stop_flag}"
        );
        let retry = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &WorkItem::Task(revision),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .experiment_arms(retry_arms)
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(retry.spawn_config.model, "sonnet", "stop_flag={stop_flag}");
        assert_eq!(
            retry.spawn_config.reasoning,
            Some(ReasoningMode::Standard),
            "stop_flag={stop_flag}"
        );
        assert_eq!(
            retry.spawn_config.effort_level,
            Some(EffortLevel::Large),
            "stop_flag={stop_flag}"
        );
        assert_eq!(retry.spawn_config.effort_value, Some("xhigh"), "stop_flag={stop_flag}");
        assert_eq!(
            retry.spawn_config.experiment_arms.as_deref(),
            Some(r#"{"ci_fix_standard_tier_v2":"stopped"}"#),
            "stop_flag={stop_flag}"
        );
    }
}

/// `ci_fix_standard_tier_v2` lowers effort by exactly one level (floored at
/// `small`) on the same model tier and reasoning for Standard CI-fix revisions,
/// leaves control unchanged, and records matches only for qualifying runs.
#[tokio::test]
async fn ci_fix_standard_tier_v2_lowers_effort_floored_at_small_and_filters_predicate() {
    use crate::feature_flags::{CI_FIX_STANDARD_TIER_EXPERIMENT, CI_FIX_STANDARD_TIER_V2_EXPERIMENT};
    use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, EffortLevel, ReasoningMode};

    let workspace = tempfile::tempdir().unwrap();
    let mut treated = ExperimentArmSet::new();
    treated.insert(CI_FIX_STANDARD_TIER_V2_EXPERIMENT, ExperimentArm::Treatment);
    let mut control = ExperimentArmSet::new();
    control.insert(CI_FIX_STANDARD_TIER_V2_EXPERIMENT, ExperimentArm::Control);

    // 1. Treatment steps down by one level, floored at Small, keeping model & reasoning unchanged.
    for (input_effort, expected_effort, expected_value, expected_app) in [
        (
            EffortLevel::Max,
            EffortLevel::Large,
            Some("xhigh"),
            crate::work::TreatmentApplication::applied(Some("model")),
        ),
        (
            EffortLevel::Large,
            EffortLevel::Medium,
            Some("high"),
            crate::work::TreatmentApplication::applied(Some("model")),
        ),
        (
            EffortLevel::Medium,
            EffortLevel::Small,
            Some("medium"),
            crate::work::TreatmentApplication::applied(Some("model")),
        ),
        (
            EffortLevel::Small,
            EffortLevel::Small,
            Some("medium"),
            crate::work::TreatmentApplication::not_applied("effort_at_floor"),
        ),
        (
            EffortLevel::Trivial,
            EffortLevel::Trivial,
            Some("low"),
            crate::work::TreatmentApplication::not_applied("effort_at_floor"),
        ),
    ] {
        let treated_composed = compose_ci_fix_revision_full(
            &format!("{CREATED_VIA_CI_FIX_PREFIX}att-v2"),
            ReasoningMode::Standard,
            input_effort,
            treated.clone(),
            workspace.path(),
        )
        .await;
        let treated_cfg = &treated_composed.spawn_config;
        let control_cfg = compose_ci_fix_revision(
            &format!("{CREATED_VIA_CI_FIX_PREFIX}att-v2"),
            ReasoningMode::Standard,
            input_effort,
            control.clone(),
            workspace.path(),
        )
        .await;

        assert_eq!(
            treated_cfg.effort_level,
            Some(expected_effort),
            "input={input_effort:?}"
        );
        assert_eq!(treated_cfg.effort_value, expected_value, "input={input_effort:?}");
        assert_eq!(treated_cfg.model, control_cfg.model, "model must stay unchanged");
        assert_eq!(treated_cfg.reasoning, Some(ReasoningMode::Standard));
        assert_eq!(control_cfg.effort_level, Some(input_effort), "control unchanged");
        assert_eq!(
            treated_composed.applications.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
            Some(&expected_app),
            "input={input_effort:?}"
        );
        assert_eq!(
            treated_cfg.matched_experiments,
            Some(vec![CI_FIX_STANDARD_TIER_V2_EXPERIMENT.to_owned()]),
            "treatment qualifying run must record match"
        );
        assert_eq!(
            control_cfg.matched_experiments,
            Some(vec![CI_FIX_STANDARD_TIER_V2_EXPERIMENT.to_owned()]),
            "control qualifying run must record match"
        );
    }

    // 2. Investigation-reasoning CI-fix revision is rejected by the predicate and untouched.
    let no_evidence = compose_ci_fix_revision(
        &format!("{CREATED_VIA_CI_FIX_PREFIX}no-evidence"),
        ReasoningMode::Investigation,
        EffortLevel::Large,
        treated.clone(),
        workspace.path(),
    )
    .await;
    assert_eq!(no_evidence.model, "fable");
    assert_eq!(no_evidence.reasoning, Some(ReasoningMode::Investigation));
    assert_eq!(no_evidence.effort_level, Some(EffortLevel::Large));
    assert_eq!(no_evidence.matched_experiments, Some(vec![]));

    // 3. Non-CI-fix revisions at Standard reasoning are rejected and untouched.
    for created_via in ["pr-review:batch-1", "merge-conflict:crz-1", "human"] {
        let non_ci = compose_ci_fix_revision(
            created_via,
            ReasoningMode::Standard,
            EffortLevel::Large,
            treated.clone(),
            workspace.path(),
        )
        .await;
        assert_eq!(non_ci.effort_level, Some(EffortLevel::Large), "{created_via}");
        assert_eq!(non_ci.matched_experiments, Some(vec![]), "{created_via}");
    }

    // 4. `ci_remediation` retrigger executions are rejected even with ci-fix provenance & Standard reasoning.
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let retrigger_exec = WorkExecution::builder()
        .id("exec_retrigger_01")
        .work_item_id("task-retrigger")
        .kind(ExecutionKind::CiRemediation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:org/repo.git")
        .workspace_path(workspace.path().to_string_lossy())
        .created_at("2026-05-15T00:00:00Z")
        .build();
    let retrigger_task = Task::builder()
        .id("task-retrigger")
        .product_id("prod-cifix")
        .kind(TaskKind::Revision)
        .name("CI remediation retrigger")
        .description("Retrigger flaky CI.")
        .status(TaskStatus::Todo)
        .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}retrigger-1"))
        .effort_level(EffortLevel::Large)
        .reasoning(ReasoningMode::Standard)
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build();
    let retrigger_composed = compose_worker_spawn(
        &db,
        "worker-cifix",
        &retrigger_exec,
        &WorkItem::Task(retrigger_task),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(treated.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(retrigger_composed.spawn_config.effort_level, Some(EffortLevel::Large));
    assert_eq!(retrigger_composed.spawn_config.matched_experiments, Some(vec![]));
    assert_eq!(
        retrigger_composed.applications.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
        Some(&crate::work::TreatmentApplication::not_applied("not_evidence_ci_fix"))
    );

    // 5. Unclassified (reasoning = None) CI-fix revision is rejected and untouched.
    let unclassified_exec = WorkExecution::builder()
        .id("exec_unclassified_01")
        .work_item_id("rev-unclassified")
        .kind(ExecutionKind::RevisionImplementation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:org/repo.git")
        .workspace_path(workspace.path().to_string_lossy())
        .created_at("2026-05-15T00:00:00Z")
        .build();
    let unclassified_task = Task::builder()
        .id("rev-unclassified")
        .product_id("prod-cifix")
        .kind(TaskKind::Revision)
        .name("Unclassified CI fix")
        .description("Legacy revision.")
        .status(TaskStatus::Todo)
        .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}legacy-1"))
        .effort_level(EffortLevel::Large)
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build();
    let unclassified_composed = compose_worker_spawn(
        &db,
        "worker-cifix",
        &unclassified_exec,
        &WorkItem::Task(unclassified_task),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(treated)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(
        unclassified_composed.spawn_config.effort_level,
        Some(EffortLevel::Large)
    );
    assert_eq!(unclassified_composed.spawn_config.matched_experiments, Some(vec![]));

    // 6. A retired `ci_fix_standard_tier` arm no longer modifies launches and records `retired_restarted`.
    let mut retired_v1 = ExperimentArmSet::new();
    retired_v1.insert(CI_FIX_STANDARD_TIER_EXPERIMENT, ExperimentArm::Treatment);
    let retired_exec = WorkExecution::builder()
        .id("exec_retired_v1")
        .work_item_id("rev-retired-v1")
        .kind(ExecutionKind::RevisionImplementation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:org/repo.git")
        .workspace_path(workspace.path().to_string_lossy())
        .created_at("2026-05-15T00:00:00Z")
        .build();
    let retired_task = Task::builder()
        .id("rev-retired-v1")
        .product_id("prod-cifix")
        .kind(TaskKind::Revision)
        .name("No-evidence CI fix")
        .description("Diagnose queue eviction.")
        .status(TaskStatus::Todo)
        .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}retired-1"))
        .effort_level(EffortLevel::Large)
        .reasoning(ReasoningMode::Investigation)
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build();
    let retired_composed = compose_worker_spawn(
        &db,
        "worker-cifix",
        &retired_exec,
        &WorkItem::Task(retired_task),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(retired_v1)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(retired_composed.spawn_config.model, "fable");
    assert_eq!(
        retired_composed.spawn_config.reasoning,
        Some(ReasoningMode::Investigation)
    );
    assert_eq!(
        retired_composed.applications.get(CI_FIX_STANDARD_TIER_EXPERIMENT),
        Some(&crate::work::TreatmentApplication::not_applied("retired_restarted"))
    );
}

/// Supervisors use the Balanced tier even with no experiment arms.
#[tokio::test]
async fn balanced_tier_reaches_batch_supervisor_launch_without_experiments() {
    use boss_protocol::{
        ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewClassification, ReviewProfile,
    };

    let workspace = tempfile::tempdir().unwrap();
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product(&db);
    let task = crate::test_support::create_test_chore_manual(&db, product.id, "Review target");
    let execution = db
        .create_execution(
            crate::work::CreateExecutionInput::builder()
                .work_item_id(task.id.clone())
                .kind(ExecutionKind::PrReview)
                .repo_remote_url("git@github.com:org/repo.git")
                .workspace_path(workspace.path().to_string_lossy().into_owned())
                .build(),
        )
        .unwrap();
    db.create_review_batch(
        crate::work::ReviewBatchCreateInput::builder()
            .cycle_root_id(&task.id)
            .base_sha("base")
            .classification(
                ReviewClassification::builder()
                    .changed_files(vec![])
                    .complexity_flags(vec![])
                    .has_production_code(true)
                    .metadata_missing(vec![])
                    .production_languages(vec![])
                    .profile(ReviewProfile::Deep)
                    .subsystem_buckets(vec![])
                    .additions(100)
                    .deletions(10)
                    .build(),
            )
            .phase(ReviewBatchPhase::PreMerge)
            .pr_number(42)
            .pr_url("https://github.com/example/repo/pull/42")
            .target_sha("head")
            .build(),
        &[crate::work::ReviewBatchMemberCreateInput::builder()
            .attempt(1)
            .provider_effort("medium")
            .requested_driver("claude")
            .resolved_model("opus")
            .role(ReviewBatchMemberRole::Supervisor)
            .status(ReviewBatchMemberStatus::Pending)
            .execution_id(execution.id.clone())
            .build()],
    )
    .unwrap();
    let work_item = db.get_work_item(&task.id).unwrap();

    let config = compose_worker_spawn(
        &db,
        "review-worker-1",
        &execution,
        &work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(ExperimentArmSet::new())
            .build(),
    )
    .await
    .unwrap()
    .spawn_config;
    assert_eq!(config.driver, "claude");
    assert_eq!(config.model, "sonnet");
    assert_eq!(config.experiment_arms.as_deref(), Some("{}"));
}

fn blocking_waits_set(arm: ExperimentArm) -> ExperimentArmSet {
    let mut arms = ExperimentArmSet::new();
    arms.insert(BLOCKING_WAITS_EXPERIMENT, arm);
    arms
}

#[tokio::test]
async fn blocking_waits_adds_the_long_command_rule_to_a_treated_claude_launch_and_is_recorded() {
    let workspace = tempfile::tempdir().unwrap();
    let composed = compose_with(Some(blocking_waits_set(ExperimentArm::Treatment)), workspace.path()).await;
    assert_eq!(
        composed.spawn_config.driver, "claude",
        "the default launch is a Claude one"
    );
    assert_eq!(composed.prompt_text.matches(LONG_COMMAND_RULE).count(), 1);
    assert_eq!(
        composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"blocking_waits":"treatment"}"#)
    );
}

#[tokio::test]
async fn blocking_waits_control_and_stopped_keep_todays_brief_and_are_recorded() {
    let workspace = tempfile::tempdir().unwrap();
    let untreated = compose_with(None, workspace.path()).await;
    assert_eq!(untreated.prompt_text.matches(LONG_COMMAND_RULE).count(), 0);
    for (arm, recorded) in [
        (ExperimentArm::Control, r#"{"blocking_waits":"control"}"#),
        (ExperimentArm::Stopped, r#"{"blocking_waits":"stopped"}"#),
    ] {
        let composed = compose_with(Some(blocking_waits_set(arm)), workspace.path()).await;
        assert_eq!(composed.prompt_text, untreated.prompt_text, "{arm:?}");
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(recorded),
            "{arm:?}"
        );
    }
}

const TERSE_RULE: &str = "**Do not narrate between tool calls.**";

async fn compose_terse_for_driver(
    driver: &str,
    arms: Option<ExperimentArmSet>,
    workspace: &Path,
) -> ComposedWorkerSpawn {
    compose_terse_kind(driver, arms, workspace, ExecutionKind::ChoreImplementation).await
}

async fn compose_terse_kind(
    driver: &str,
    arms: Option<ExperimentArmSet>,
    workspace: &Path,
    kind: ExecutionKind,
) -> ComposedWorkerSpawn {
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let execution = WorkExecution::builder()
        .id(format!("exec_terse_{driver}"))
        .work_item_id(format!("task-terse-{driver}"))
        .kind(kind)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:org/repo.git")
        .workspace_path(workspace.to_string_lossy())
        .created_at("2026-05-15T00:00:00Z")
        .build();
    let task = Task::builder()
        .id(format!("task-terse-{driver}"))
        .product_id("prod-terse")
        .kind(TaskKind::Chore)
        .name("Terse output task")
        .description("Implement feature.")
        .driver(driver)
        .status(TaskStatus::Todo)
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build();
    let opts = WorkerSpawnOpts::builder().review_signal_checks(|_| &[]);
    let opts = match arms {
        Some(arms) => opts.experiment_arms(arms).build(),
        None => opts.build(),
    };
    compose_worker_spawn(
        &db,
        "worker-terse",
        &execution,
        &WorkItem::Chore(task),
        workspace,
        None,
        opts,
    )
    .await
    .unwrap()
}

/// Stale arms under either retired key cannot change any driver's prompt.
#[tokio::test]
async fn retired_terse_arms_leave_every_driver_prompt_unchanged() {
    use crate::feature_flags::{TERSE_WORKER_OUTPUT_EXPERIMENT, TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT};
    let workspace = tempfile::tempdir().unwrap();
    let registry = crate::driver::DriverRegistry::default();
    for slug in registry.slugs() {
        let untreated = compose_terse_for_driver(slug, None, workspace.path()).await;
        assert!(!untreated.prompt_text.contains(TERSE_RULE));
        for (key, reason) in [
            (TERSE_WORKER_OUTPUT_EXPERIMENT, "retired_restarted"),
            (TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, "retired_dropped"),
        ] {
            for arm in [ExperimentArm::Treatment, ExperimentArm::Control, ExperimentArm::Stopped] {
                let arms: ExperimentArmSet = [(key, arm)].into_iter().collect();
                let composed = compose_terse_for_driver(slug, Some(arms.clone()), workspace.path()).await;
                assert_eq!(composed.prompt_text, untreated.prompt_text, "{slug} {key} {arm:?}");
                assert_eq!(
                    composed.applications.get(key),
                    Some(&crate::work::TreatmentApplication::not_applied(reason))
                );
                assert_eq!(
                    composed.spawn_config.experiment_arms.as_deref(),
                    Some(arms.encode().as_str())
                );
            }
        }
    }
}

#[tokio::test]
async fn retired_terse_instructions_stop_old_arms_on_subsequent_launches() {
    use crate::feature_flags::{FeatureFlagsStore, TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT};
    use crate::runner::experiment_arms::resolve_launch_experiment_arms;
    use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
    use crate::work::ExecutionLaunchRecord;
    let (_db_dir, db) = open_db();
    let workspace = tempfile::tempdir().unwrap();
    let flags_dir = tempfile::tempdir().unwrap();
    let path = flags_dir.path().join("feature-flags.toml");
    std::fs::write(
        &path,
        "terse_worker_output_instructions = true\nterse_worker_output_instructions_ab_split = false\n",
    )
    .unwrap();
    let flags = FeatureFlagsStore::new(path);
    flags.load().unwrap();
    let task = create_test_chore(&db, create_product(&db), "retired terse launch");
    let execution = create_ready_chore_execution(&db, &task.id);
    let work_item = db.get_work_item(&task.id).unwrap();
    assert_eq!(
        resolve_launch_experiment_arms(&flags, &db, &execution, "claude")
            .get(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
        None
    );
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&execution.id)
            .driver("claude")
            .model("opus")
            .experiment_arms(r#"{"terse_worker_output_instructions":"treatment"}"#)
            .build(),
    )
    .unwrap();
    let execution = db.get_execution(&execution.id).unwrap();
    // A subsequent launch stops the old arm.
    let retry_arms = resolve_launch_experiment_arms(&flags, &db, &execution, "claude");
    assert_eq!(
        retry_arms.get(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
        Some(ExperimentArm::Stopped)
    );
    let retry = compose_worker_spawn(
        &db,
        "worker-terse-1",
        &execution,
        &work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(retry_arms)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(retry.prompt_text.matches(TERSE_RULE).count(), 0);
    assert_eq!(
        retry.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"terse_worker_output_instructions":"stopped"}"#)
    );
}

#[tokio::test]
async fn compose_worker_spawn_records_not_applicable_for_driver_scoped_experiment_on_other_driver() {
    use crate::feature_flags::{
        CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, FeatureFlagsStore,
    };
    use boss_protocol::{CreateChoreInput, CreateExecutionInput, ExecutionKind};

    let workspace = tempfile::tempdir().unwrap();
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml")));
    flags.load().unwrap();
    flags.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
    flags.set(CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG, false).unwrap();

    let product = crate::test_support::create_test_product(&db);

    let grok_task = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Grok work")
                .driver("grok")
                .build(),
        )
        .unwrap();
    let grok_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&grok_task.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let grok_composed = compose_worker_spawn(
        &db,
        "worker-1",
        &grok_exec,
        &WorkItem::Chore(grok_task),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(grok_composed.spawn_config.driver, "grok");
    assert_eq!(
        grok_composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"claude_lean_environment_v2":"not_applicable"}"#)
    );

    let claude_task = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Claude work")
                .driver("claude")
                .build(),
        )
        .unwrap();
    let claude_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&claude_task.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let claude_composed = compose_worker_spawn(
        &db,
        "worker-1",
        &claude_exec,
        &WorkItem::Chore(claude_task),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(claude_composed.spawn_config.driver, "claude");
    assert_eq!(
        claude_composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"claude_lean_environment_v2":"treatment"}"#)
    );
}

#[tokio::test]
async fn ci_fix_standard_tier_v2_applicability_driver_matches_launched_driver() {
    use crate::feature_flags::{
        CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG, CI_FIX_STANDARD_TIER_V2_EXPERIMENT,
        CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, FeatureFlagsStore,
    };
    use boss_protocol::{
        CREATED_VIA_CI_FIX_PREFIX, CreateExecutionInput, CreateProjectInput, CreateTaskInput, EffortLevel,
        ExecutionKind, ReasoningMode,
    };

    let workspace = tempfile::tempdir().unwrap();
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product(&db);
    db.update_product(
        &product.id,
        crate::work::WorkItemPatch::builder().default_driver("grok").build(),
        "human",
    )
    .unwrap();
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("CI fix project")
                .build(),
        )
        .unwrap();

    // Case 1: Investigation CI-fix revision on a `grok` product yields to `claude`
    // (grok does not support investigation tier) even when `ci_fix_standard_tier_v2`
    // is enabled, because v2 does not touch Investigation runs.
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml")));
    flags.load().unwrap();
    flags.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
    flags.set(CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG, false).unwrap();
    flags.set(CI_FIX_STANDARD_TIER_V2_EXPERIMENT, true).unwrap();
    flags.set(CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG, false).unwrap();

    let task_yielded = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name("No-evidence CI fix")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"))
                .effort_level(EffortLevel::Large)
                .reasoning(ReasoningMode::Investigation)
                .build(),
        )
        .unwrap();
    let exec_yielded = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task_yielded.id)
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let composed_yielded = compose_worker_spawn(
        &db,
        "worker-1",
        &exec_yielded,
        &WorkItem::Task(task_yielded),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(composed_yielded.spawn_config.driver, "claude");
    assert_eq!(composed_yielded.spawn_config.effort_level, Some(EffortLevel::Large));
    assert_eq!(composed_yielded.spawn_config.matched_experiments, Some(vec![]));
    assert_eq!(
        composed_yielded.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"ci_fix_standard_tier_v2":"treatment","claude_lean_environment_v2":"treatment"}"#)
    );

    // Case 2: Standard CI-fix revision keeps the `grok` driver, steps effort down
    // from `Medium` to `Small`, and records `claude_lean_environment_v2` as `not_applicable`.
    let task_standard = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name("Evidence-bearing CI fix")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-2"))
                .effort_level(EffortLevel::Medium)
                .reasoning(ReasoningMode::Standard)
                .build(),
        )
        .unwrap();
    let exec_standard = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task_standard.id)
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let composed_standard = compose_worker_spawn(
        &db,
        "worker-1",
        &exec_standard,
        &WorkItem::Task(task_standard),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(composed_standard.spawn_config.driver, "grok");
    assert_eq!(composed_standard.spawn_config.effort_level, Some(EffortLevel::Small));
    assert_eq!(composed_standard.spawn_config.effort_value, Some("medium"));
    assert_eq!(
        composed_standard.spawn_config.matched_experiments,
        Some(vec![CI_FIX_STANDARD_TIER_V2_EXPERIMENT.to_owned()])
    );
    assert_eq!(
        composed_standard.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"ci_fix_standard_tier_v2":"treatment","claude_lean_environment_v2":"not_applicable"}"#)
    );
}

#[tokio::test]
async fn compose_worker_spawn_with_feature_flags_fails_closed_on_unknown_driver() {
    use crate::feature_flags::{CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, FeatureFlagsStore};
    use boss_protocol::{CreateChoreInput, CreateExecutionInput, ExecutionKind};

    let workspace = tempfile::tempdir().unwrap();
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml")));
    flags.load().unwrap();
    flags.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();

    let product = crate::test_support::create_test_product(&db);
    let task = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Unknown driver")
                .driver("nonexistent-driver")
                .build(),
        )
        .unwrap();
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let err = compose_worker_spawn(
        &db,
        "worker-1",
        &exec,
        &WorkItem::Chore(task),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags)
            .build(),
    )
    .await
    .err()
    .expect("expected unknown driver to fail closed");
    assert!(
        err.to_string().contains("effort/model resolution:"),
        "expected effort/model resolution error, got: {err:#}"
    );
}

const CI_AS_BUILD_HEADING: &str = "## CI is your build";

async fn compose_ci_as_build(arms: Option<ExperimentArmSet>, workspace: &Path) -> ComposedWorkerSpawn {
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let execution = WorkExecution::builder()
        .id("exec_ci_as_build")
        .work_item_id("task-ci-as-build")
        .kind(ExecutionKind::ChoreImplementation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:org/repo.git")
        .workspace_path(workspace.to_string_lossy())
        .created_at("2026-05-15T00:00:00Z")
        .build();
    let task = Task::builder()
        .id("task-ci-as-build")
        .product_id("prod-ci-as-build")
        .kind(TaskKind::Chore)
        .name("CI as build task")
        .description("Implement feature.")
        .driver("claude")
        .status(TaskStatus::Todo)
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build();
    let opts = WorkerSpawnOpts::builder().review_signal_checks(|_| &[]);
    let opts = match arms {
        Some(arms) => opts.experiment_arms(arms).build(),
        None => opts.build(),
    };
    compose_worker_spawn(
        &db,
        "worker-ci-as-build",
        &execution,
        &WorkItem::Chore(task),
        workspace,
        None,
        opts,
    )
    .await
    .unwrap()
}

/// Eligibility alone selects the CI build workflow, without an experiment assignment.
#[tokio::test]
async fn ci_build_is_default_only_in_an_eligible_repo() {
    let eligible = tempfile::tempdir().unwrap();
    std::fs::write(eligible.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(eligible.path().join(".buildkite")).unwrap();
    let no_buildkite = tempfile::tempdir().unwrap();
    std::fs::write(no_buildkite.path().join("MODULE.bazel"), "").unwrap();
    let composed = compose_ci_as_build(None, eligible.path()).await;
    assert_eq!(composed.prompt_text.matches(CI_AS_BUILD_HEADING).count(), 1);
    assert!(composed.ci_build);
    assert_eq!(composed.spawn_config.experiment_arms.as_deref(), Some("{}"));
    assert!(!composed.applications.contains_key("ci_as_build"));
    let ineligible = compose_ci_as_build(None, no_buildkite.path()).await;
    assert!(!ineligible.ci_build);
    assert_eq!(ineligible.prompt_text.matches(CI_AS_BUILD_HEADING).count(), 0);
    assert!(
        ineligible
            .prompt_text
            .contains("## Pre-push build gate (Bazel workspace)")
    );
    let reviewer = compose_terse_kind("codex", None, eligible.path(), ExecutionKind::PrReview).await;
    assert!(!reviewer.ci_build);
    assert_eq!(reviewer.prompt_text.matches(CI_AS_BUILD_HEADING).count(), 0);
}
#[tokio::test]
async fn retired_terse_reviewer_records_retirement_exclusion() {
    let workspace = tempfile::tempdir().unwrap();
    let mut arms = ExperimentArmSet::new();
    arms.insert(
        crate::feature_flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
        ExperimentArm::Treatment,
    );
    let composed = compose_terse_kind("codex", Some(arms), workspace.path(), ExecutionKind::PrReview).await;
    assert!(!composed.prompt_text.contains(TERSE_RULE));
    assert_eq!(
        composed
            .applications
            .get(crate::feature_flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
        Some(&crate::work::TreatmentApplication::not_applied("retired_dropped"))
    );
}

#[tokio::test]
async fn ci_fix_detailed_brief_records_applied_and_specific_exclusions() {
    use crate::feature_flags::CI_FIX_DETAILED_BRIEF_EXPERIMENT;
    use crate::work::{CiRemediationInsertInput, TreatmentApplication};
    use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, CreateExecutionInput, CreateRevisionInput};

    let workspace = tempfile::tempdir().unwrap();
    let detail_json = crate::ci_log_reader::FailureDetail {
        ok: true,
        reason: None,
        jobs: vec![crate::ci_log_reader::JobDetail {
            name: "buildkite/mono-ci".into(),
            conclusion: "FAILURE".into(),
            url: "https://buildkite.com/spinyfin/mono/builds/42".into(),
            job_id: Some("job-1".into()),
            provider: "buildkite".into(),
            agent: Some("bk-agent-7".into()),
            os: Some("macos".into()),
            targets: vec![crate::ci_log_reader::TargetDetail {
                label: "//tools/boss/engine/core:unit_test".into(),
                status: "FAIL".into(),
                error: Some("assertion failed".into()),
            }],
            log_tail: None,
            context: Default::default(),
        }],
        recent_same_target: vec![],
        target_history: Some(crate::ci_log_reader::TargetHistoryStatus::Found),
    }
    .to_json();

    let compose_for_attempt = |failure_kind: &str, failure_detail: Option<&str>, arm: ExperimentArm| {
        let workspace_path = workspace.path().to_path_buf();
        let failure_kind = failure_kind.to_owned();
        let failure_detail = failure_detail.map(str::to_owned);
        async move {
            let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
            let product_id = crate::test_support::create_product(&db);
            let parent = crate::test_support::create_test_chore(&db, product_id.clone(), "parent pr");
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/org/repo/pull/77' WHERE id = ?1",
                    [&parent.id],
                )
                .unwrap();
            let attempt = db
                .insert_ci_remediation(CiRemediationInsertInput {
                    product_id,
                    work_item_id: parent.id.clone(),
                    pr_url: "https://github.com/org/repo/pull/77".into(),
                    pr_number: 77,
                    head_branch: "boss/test".into(),
                    head_sha_at_trigger: "deadbeef".into(),
                    attempt_kind: "fix".into(),
                    consumes_budget: 1,
                    failed_checks: r#"[{"name":"buildkite/mono-ci","conclusion":"FAILURE","url":"https://buildkite.com/spinyfin/mono/builds/42"}]"#.into(),
                    failure_kind,
                    before_commit_sha: None,
                })
                .unwrap()
                .unwrap();
            if let Some(detail) = failure_detail.as_deref() {
                db.set_ci_remediation_failure_detail(&attempt.id, detail).unwrap();
            }
            let revision = db
                .create_revision(
                    CreateRevisionInput::builder()
                        .parent_task_id(parent.id.clone())
                        .description("Fix CI failure.")
                        .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id))
                        .build(),
                    &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
                )
                .unwrap();
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(revision.id.clone())
                        .kind(ExecutionKind::RevisionImplementation)
                        .repo_remote_url("git@github.com:org/repo.git")
                        .build(),
                )
                .unwrap();
            let mut arms = ExperimentArmSet::new();
            arms.insert(CI_FIX_DETAILED_BRIEF_EXPERIMENT, arm);
            compose_worker_spawn(
                &db,
                "worker-ci-detail",
                &execution,
                &WorkItem::Task(revision),
                &workspace_path,
                None,
                WorkerSpawnOpts::builder()
                    .review_signal_checks(|_| &[])
                    .experiment_arms(arms)
                    .build(),
            )
            .await
            .unwrap()
        }
    };

    // 1. Treated CI-fix revision with detailed failure snapshot -> Applied.
    let applied = compose_for_attempt("pr_branch_ci", Some(&detail_json), ExperimentArm::Treatment).await;
    assert!(
        applied.prompt_text.contains("### Detailed failure"),
        "expected detailed failure section in treated prompt"
    );
    assert_eq!(
        applied.applications.get(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
        Some(&TreatmentApplication::applied(Some("prompt")))
    );

    // 2. A newly inserted attempt carries an explicit not-gathered snapshot.
    let missing_detail = compose_for_attempt("pr_branch_ci", None, ExperimentArm::Treatment).await;
    assert!(missing_detail.prompt_text.contains("### Detailed failure"));
    assert!(
        missing_detail
            .prompt_text
            .contains("CI log collection incomplete: not_gathered_on_path")
    );
    assert_eq!(
        missing_detail.applications.get(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
        Some(&TreatmentApplication::applied(Some("prompt")))
    );

    // An unparseable snapshot still cannot apply the detailed prompt.
    let invalid_detail = compose_for_attempt("pr_branch_ci", Some("null"), ExperimentArm::Treatment).await;
    assert!(!invalid_detail.prompt_text.contains("### Detailed failure"));
    assert_eq!(
        invalid_detail.applications.get(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("failure_detail_unavailable"))
    );

    // 3. Queue-CI revisions include the same captured failure evidence.
    let queue_path = compose_for_attempt("merge_queue_rebounce", Some(&detail_json), ExperimentArm::Treatment).await;
    assert!(queue_path.prompt_text.contains("### Detailed failure"));
    assert_eq!(
        queue_path.applications.get(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
        Some(&TreatmentApplication::applied(Some("prompt")))
    );

    // 4. Control / stopped CI-fix revision -> preserves assignment reason.
    for (arm, expected_reason) in [(ExperimentArm::Control, "control"), (ExperimentArm::Stopped, "stopped")] {
        let untreated = compose_for_attempt("pr_branch_ci", Some(&detail_json), arm).await;
        assert!(!untreated.prompt_text.contains("### Detailed failure"));
        assert_eq!(
            untreated.applications.get(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
            Some(&TreatmentApplication::not_applied(expected_reason))
        );
    }

    // 5. Treated non-CI-fix worker -> worker_kind.
    let mut treated_arms = ExperimentArmSet::new();
    treated_arms.insert(CI_FIX_DETAILED_BRIEF_EXPERIMENT, ExperimentArm::Treatment);
    let non_ci_fix = compose_with(Some(treated_arms), workspace.path()).await;
    assert_eq!(
        non_ci_fix.applications.get(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("worker_kind"))
    );
}

#[tokio::test]
async fn retired_delta_key_records_retirement_for_every_review_role() {
    use crate::feature_flags::DELTA_REREVIEW_EXPERIMENT;
    use crate::work::{
        CreateExecutionInput, ReviewBatchCreateInput, ReviewBatchMemberCreateInput, TreatmentApplication,
    };
    use boss_protocol::{ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase};

    let workspace = tempfile::tempdir().unwrap();
    let mut treated_arms = ExperimentArmSet::new();
    treated_arms.insert(DELTA_REREVIEW_EXPERIMENT, ExperimentArm::Treatment);

    // Non-reviewer worker retains the retired attribution.
    let implementer = compose_with(Some(treated_arms.clone()), workspace.path()).await;
    assert_eq!(
        implementer.applications.get(DELTA_REREVIEW_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("retired_adopted_unconditionally"))
    );

    // Helper for batch-backed PrReview executions with different phases/roles.
    let compose_batch_review = |phase: ReviewBatchPhase, role: ReviewBatchMemberRole| {
        let workspace_path = workspace.path().to_path_buf();
        let arms = treated_arms.clone();
        async move {
            let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
            let product_id = crate::test_support::create_product(&db);
            let task = crate::test_support::create_test_chore(&db, product_id, "review target");
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/org/repo/pull/88' WHERE id = ?1",
                    [&task.id],
                )
                .unwrap();
            let work_item = db.get_work_item(&task.id).unwrap();
            let exec = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(task.id.clone())
                        .kind(ExecutionKind::PrReview)
                        .repo_remote_url("git@github.com:org/repo.git")
                        .build(),
                )
                .unwrap();
            let batch_input = ReviewBatchCreateInput::builder()
                .cycle_root_id(task.id.clone())
                .base_sha("base-0")
                .classification(
                    boss_protocol::ReviewClassification::builder()
                        .changed_files(vec!["tools/boss/engine/pr-review/src/brief.rs".to_owned()])
                        .complexity_flags(vec![])
                        .has_production_code(true)
                        .metadata_missing(vec![])
                        .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                        .profile(boss_protocol::ReviewProfile::Light)
                        .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                        .additions(12)
                        .deletions(3)
                        .build(),
                )
                .phase(phase)
                .pr_number(88)
                .pr_url("https://github.com/org/repo/pull/88")
                .target_sha("abcdef123456")
                .maybe_merge_sha((phase == ReviewBatchPhase::PostMerge).then(|| "abcdef123456".to_owned()))
                .build();
            let members = [ReviewBatchMemberCreateInput {
                attempt: 1,
                provider_effort: "medium".into(),
                requested_driver: "codex".into(),
                resolved_model: "gpt-5.4".into(),
                role,
                status: ReviewBatchMemberStatus::Running,
                execution_id: Some(exec.id.clone()),
            }];
            db.create_review_batch(batch_input, &members).unwrap();
            compose_worker_spawn(
                &db,
                "review-1",
                &exec,
                &work_item,
                &workspace_path,
                None,
                WorkerSpawnOpts::builder()
                    .review_signal_checks(|_| &[])
                    .max_embed_diff_lines(0)
                    .experiment_arms(arms)
                    .build(),
            )
            .await
            .unwrap()
        }
    };

    // Multi-reviewer batch member.
    let multi_leaf = compose_batch_review(ReviewBatchPhase::PreMerge, ReviewBatchMemberRole::CodexReviewer).await;
    assert_eq!(
        multi_leaf.applications.get(DELTA_REREVIEW_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("retired_adopted_unconditionally"))
    );

    // Post-merge reviewer.
    let post_merge = compose_batch_review(ReviewBatchPhase::PostMerge, ReviewBatchMemberRole::PostMergeReviewer).await;
    assert_eq!(
        post_merge.applications.get(DELTA_REREVIEW_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("retired_adopted_unconditionally"))
    );

    // Supervisor.
    let supervisor = compose_batch_review(ReviewBatchPhase::PreMerge, ReviewBatchMemberRole::Supervisor).await;
    assert_eq!(
        supervisor.applications.get(DELTA_REREVIEW_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("retired_adopted_unconditionally"))
    );
}

#[tokio::test]
async fn retired_standard_worker_prompt_view_omits_directive_and_records_retirement() {
    use crate::feature_flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT;
    use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
    use crate::work::LaunchEvidenceInput;

    let (_db_dir, db) = open_db();
    let workspace = tempfile::tempdir().unwrap();
    let product = create_product(&db);
    let task = create_test_chore(&db, product, "Standard prompt view");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver = 'agy' WHERE id = ?1", [&task.id])
        .unwrap();
    let work_item = db.get_work_item(&task.id).unwrap();

    // Stale treatment arms remain readable but cannot apply the retired rule.
    let treated_exec = create_ready_chore_execution(&db, &task.id);
    let mut treated_arms = ExperimentArmSet::new();
    treated_arms.insert(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, ExperimentArm::Treatment);
    let treated = compose_worker_spawn(
        &db,
        "worker-treated",
        &treated_exec,
        &work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(treated_arms)
            .build(),
    )
    .await
    .unwrap();
    let launch_id = db
        .record_launch_evidence(
            &LaunchEvidenceInput::builder()
                .execution_id(&treated_exec.id)
                .driver(&treated.spawn_config.driver)
                .model(&treated.spawn_config.model)
                .prompt(&treated.prompt_text)
                .maybe_arms(treated.spawn_config.experiment_arms.as_deref())
                .applications(&treated.applications)
                .transport("local")
                .build(),
        )
        .unwrap();

    let view = db.launch_prompt_view(&treated_exec.id, None, 1 << 20).unwrap();
    assert_eq!(view.state, boss_protocol::LaunchPromptState::Recorded);
    let prompt = view.prompt.as_deref().expect("persisted prompt");
    assert!(
        !prompt.contains("**Do not narrate between tool calls.**"),
        "retired treatment must not insert a directive"
    );
    let summary = view.launch.expect("launch summary");
    assert_eq!(summary.launch_id, launch_id);
    assert_eq!(
        summary
            .arms
            .as_ref()
            .and_then(|a| a.get(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT))
            .map(String::as_str),
        Some("treatment")
    );
    let outcome = &summary.applications[TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT];
    assert!(!outcome.applied);
    assert_eq!(outcome.reason.as_deref(), Some("retired_dropped"));

    // Control Standard worker through the same path omits the directive and
    // records retirement rather than a live control assignment.
    let control_exec = create_ready_chore_execution(&db, &task.id);
    let mut control_arms = ExperimentArmSet::new();
    control_arms.insert(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, ExperimentArm::Control);
    let control = compose_worker_spawn(
        &db,
        "worker-control",
        &control_exec,
        &work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(control_arms)
            .build(),
    )
    .await
    .unwrap();
    db.record_launch_evidence(
        &LaunchEvidenceInput::builder()
            .execution_id(&control_exec.id)
            .driver(&control.spawn_config.driver)
            .model(&control.spawn_config.model)
            .prompt(&control.prompt_text)
            .maybe_arms(control.spawn_config.experiment_arms.as_deref())
            .applications(&control.applications)
            .transport("local")
            .build(),
    )
    .unwrap();

    let control_view = db.launch_prompt_view(&control_exec.id, None, 1 << 20).unwrap();
    assert_eq!(control_view.state, boss_protocol::LaunchPromptState::Recorded);
    assert!(
        !control_view
            .prompt
            .as_deref()
            .expect("control prompt")
            .contains("**Do not narrate between tool calls.**")
    );
    let control_outcome =
        &control_view.launch.expect("control summary").applications[TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT];
    assert!(!control_outcome.applied);
    assert_eq!(control_outcome.reason.as_deref(), Some("retired_dropped"));
}

const CI_AS_CHECKLEFT_HEADING: &str = "## CI is your checkleft gate";

#[tokio::test]
async fn ci_as_checkleft_reaches_the_prompt_only_when_treated_in_an_eligible_repo() {
    let key = crate::feature_flags::flags::ci_as_checkleft::KEY;

    let eligible = tempfile::tempdir().unwrap();
    std::fs::write(eligible.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(eligible.path().join(".buildkite")).unwrap();
    std::fs::write(eligible.path().join("CHECKS.yaml"), "checks: []\n").unwrap();

    let no_checks = tempfile::tempdir().unwrap();
    std::fs::write(no_checks.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(no_checks.path().join(".buildkite")).unwrap();

    let untreated = compose_ci_as_build(None, eligible.path()).await;
    assert_eq!(untreated.prompt_text.matches(CI_AS_CHECKLEFT_HEADING).count(), 0);

    let mut treated_arms = ExperimentArmSet::new();
    treated_arms.insert(key, ExperimentArm::Treatment);
    let treated = compose_ci_as_build(Some(treated_arms.clone()), eligible.path()).await;
    assert_eq!(
        treated
            .prompt_text
            .matches("## CI is your build and checkleft gate")
            .count(),
        1
    );
    assert_eq!(
        treated.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"ci_as_checkleft":"treatment"}"#)
    );
    assert_eq!(
        treated.applications.get(key),
        Some(&crate::work::TreatmentApplication::applied(Some(
            "prompt_and_launch_option"
        )))
    );

    // Treated, but repo has no CHECKS.yaml/CHECKS.toml: prompt is control.
    let ineligible = compose_ci_as_build(Some(treated_arms), no_checks.path()).await;
    assert_eq!(ineligible.prompt_text.matches(CI_AS_CHECKLEFT_HEADING).count(), 0);
    assert_eq!(
        ineligible.applications.get(key),
        Some(&crate::work::TreatmentApplication::not_applied(
            "worker_kind_or_repository"
        ))
    );

    for (arm, recorded) in [
        (ExperimentArm::Control, r#"{"ci_as_checkleft":"control"}"#),
        (ExperimentArm::Stopped, r#"{"ci_as_checkleft":"stopped"}"#),
    ] {
        let mut arms = ExperimentArmSet::new();
        arms.insert(key, arm);
        let composed = compose_ci_as_build(Some(arms), eligible.path()).await;
        assert_eq!(composed.prompt_text, untreated.prompt_text, "{arm:?}");
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(recorded),
            "{arm:?}"
        );
    }
}

#[tokio::test]
async fn ci_as_checkleft_ships_off_and_is_held_behind_other_worker_prompt_experiments() {
    use crate::feature_flags::{
        BLOCKING_WAITS_EXPERIMENT, CI_FIX_DETAILED_BRIEF_EXPERIMENT, FeatureFlagsStore, TOKEN_EXPERIMENTS_FLAG,
    };
    use crate::runner::experiment_arms::resolve_launch_experiment_arms;
    use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
    use crate::work::experiment_bucket;

    let key = crate::feature_flags::flags::ci_as_checkleft::KEY;
    let split_flag = crate::feature_flags::flags::ci_as_checkleft::AB_SPLIT_FLAG;

    let (_db_dir, db) = open_db();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml"));
    flags.load().unwrap();
    let product = create_product(&db);
    let task = create_test_chore(&db, product, "ci as checkleft split");
    let execution = create_ready_chore_execution(&db, &task.id);

    flags.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
    assert!(resolve_launch_experiment_arms(&flags, &db, &execution, "claude").is_empty());

    // Cannot run at the same time as any earlier worker-prompt experiment,
    // Earlier active experiments hold the lane.
    for holder in [BLOCKING_WAITS_EXPERIMENT, CI_FIX_DETAILED_BRIEF_EXPERIMENT] {
        flags.set(holder, true).unwrap();
        flags.set(key, true).unwrap();
        let held = resolve_launch_experiment_arms(&flags, &db, &execution, "claude");
        assert_eq!(held.get(key), None, "{holder} must hold {key}");
        flags.set(holder, false).unwrap();
    }

    let split = resolve_launch_experiment_arms(&flags, &db, &execution, "claude");
    let expected = if experiment_bucket(&task.id, key) < 50 {
        ExperimentArm::Treatment
    } else {
        ExperimentArm::Control
    };
    assert_eq!(split.get(key), Some(expected));

    flags.set(split_flag, false).unwrap();
    let all = resolve_launch_experiment_arms(&flags, &db, &execution, "claude");
    assert_eq!(all.get(key), Some(ExperimentArm::Treatment));
}

#[tokio::test]
async fn codex_reasoning_effort_lowers_effort_one_notch_across_codex_standard_family_and_scopes_enrollment() {
    use crate::effort::EffortResolutionSource;
    use crate::feature_flags::{
        CODEX_REASONING_EFFORT_AB_SPLIT_FLAG, CODEX_REASONING_EFFORT_EXPERIMENT, FeatureFlagsStore,
        TOKEN_EXPERIMENTS_FLAG,
    };
    use crate::test_support::{create_product, open_db};
    use crate::work::ExecutionLaunchRecord;
    use boss_protocol::{
        CREATED_VIA_CI_FIX_PREFIX, CreateChoreInput, CreateExecutionInput, EffortLevel, ExecutionKind, ReasoningMode,
        TaskKind,
    };

    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db) = open_db();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml")));
    flags.load().unwrap();
    flags.set(CODEX_REASONING_EFFORT_EXPERIMENT, true).unwrap();
    flags.set(CODEX_REASONING_EFFORT_AB_SPLIT_FLAG, false).unwrap();

    let product = create_product(&db);

    // 1. Effort mapping on a treated Codex standard task across every EffortLevel.
    let cases = [
        (
            EffortLevel::Max,
            "max",
            "xhigh",
            EffortResolutionSource::CodexReasoningEffort,
            crate::work::TreatmentApplication::applied(Some("model")),
        ),
        (
            EffortLevel::Large,
            "xhigh",
            "high",
            EffortResolutionSource::CodexReasoningEffort,
            crate::work::TreatmentApplication::applied(Some("model")),
        ),
        (
            EffortLevel::Medium,
            "high",
            "medium",
            EffortResolutionSource::CodexReasoningEffort,
            crate::work::TreatmentApplication::applied(Some("model")),
        ),
        (
            EffortLevel::Small,
            "medium",
            "low",
            EffortResolutionSource::CodexReasoningEffort,
            crate::work::TreatmentApplication::applied(Some("model")),
        ),
        (
            EffortLevel::Trivial,
            "low",
            "low",
            EffortResolutionSource::EffortLevel,
            crate::work::TreatmentApplication::not_applied("effort_at_floor"),
        ),
    ];

    let mut control_arms = ExperimentArmSet::new();
    control_arms.insert(CODEX_REASONING_EFFORT_EXPERIMENT, ExperimentArm::Control);

    for (level, control_effort, treated_effort, expected_source, expected_app) in cases {
        let task = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product)
                    .name(format!("Codex standard {level:?}"))
                    .description("Implement change.")
                    .driver("codex")
                    .effort_level(level)
                    .reasoning(ReasoningMode::Standard)
                    .build(),
            )
            .unwrap();
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&task.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .repo_remote_url("git@github.com:org/repo.git")
                    .build(),
            )
            .unwrap();
        let treated = compose_worker_spawn(
            &db,
            "worker-1",
            &exec,
            &WorkItem::Chore(task.clone()),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .feature_flags(flags.clone())
                .build(),
        )
        .await
        .unwrap();
        let control = compose_worker_spawn(
            &db,
            "worker-1",
            &exec,
            &WorkItem::Chore(task),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .experiment_arms(control_arms.clone())
                .build(),
        )
        .await
        .unwrap();

        assert_eq!(treated.spawn_config.driver, "codex");
        assert_eq!(treated.spawn_config.model, control.spawn_config.model);
        assert_eq!(treated.spawn_config.effort_level, Some(level));
        assert_eq!(treated.spawn_config.effort_value, Some(treated_effort), "{level:?}");
        assert_eq!(treated.spawn_config.effort_source, expected_source, "{level:?}");
        assert_eq!(
            treated.spawn_config.persisted_effort_value(),
            Some(treated_effort),
            "{level:?}"
        );
        assert_eq!(
            treated.spawn_config.prompt_addendum, control.spawn_config.prompt_addendum,
            "{level:?}"
        );
        assert_eq!(control.spawn_config.effort_value, Some(control_effort), "{level:?}");
        assert_eq!(
            treated.spawn_config.experiment_arms.as_deref(),
            Some(r#"{"codex_reasoning_effort":"treatment"}"#)
        );
        assert_eq!(
            treated.applications.get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(&expected_app),
            "{level:?}"
        );
        assert_eq!(
            treated.spawn_config.matched_experiments,
            Some(vec![CODEX_REASONING_EFFORT_EXPERIMENT.to_owned()]),
            "{level:?}"
        );
        assert_eq!(
            control.spawn_config.matched_experiments,
            Some(vec![CODEX_REASONING_EFFORT_EXPERIMENT.to_owned()]),
            "{level:?}"
        );
    }

    // 2. Family consistency across filed work, review-finding revision, CI fix, and conflict resolution,
    //    plus persistence of arm and actual effort_value / effort_source in the launch record.
    let root = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product)
                .name("Codex standard PR family")
                .description("Implement feature.")
                .driver("codex")
                .effort_level(EffortLevel::Large)
                .reasoning(ReasoningMode::Standard)
                .build(),
        )
        .unwrap();
    let filed_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let filed = compose_worker_spawn(
        &db,
        "worker-1",
        &filed_exec,
        &WorkItem::Chore(root.clone()),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(filed.spawn_config.effort_value, Some("high"));
    assert_eq!(
        filed.spawn_config.effort_source,
        EffortResolutionSource::CodexReasoningEffort
    );
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&filed_exec.id)
            .driver(&filed.spawn_config.driver)
            .model(&filed.spawn_config.model)
            .maybe_effort_level(filed.spawn_config.effort_level)
            .maybe_effort_value(filed.spawn_config.persisted_effort_value())
            .effort_source(filed.spawn_config.effort_source.as_str())
            .maybe_experiment_arms(filed.spawn_config.experiment_arms.as_deref())
            .build(),
    )
    .unwrap();
    let (stored_effort_value, stored_effort_source, stored_arms): (Option<String>, Option<String>, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT effort_value, effort_source, experiment_arms FROM work_executions WHERE id = ?1",
            [&filed_exec.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(stored_effort_value.as_deref(), Some("high"));
    assert_eq!(stored_effort_source.as_deref(), Some("codex_reasoning_effort"));
    assert_eq!(
        stored_arms.as_deref(),
        Some(r#"{"codex_reasoning_effort":"treatment"}"#)
    );

    // Move root to in_review with a PR so we can create child revisions in the same PR family.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/org/repo/pull/99' WHERE id = ?1",
            [&root.id],
        )
        .unwrap();

    for (label, created_via, expected_matches) in [
        (
            "review finding revision",
            "pr_review:rev-1",
            vec![CODEX_REASONING_EFFORT_EXPERIMENT.to_owned()],
        ),
        (
            "ci fix revision",
            &format!("{CREATED_VIA_CI_FIX_PREFIX}att-1"),
            vec![
                crate::feature_flags::CI_FIX_STANDARD_TIER_V2_EXPERIMENT.to_owned(),
                CODEX_REASONING_EFFORT_EXPERIMENT.to_owned(),
            ],
        ),
        (
            "conflict resolution revision",
            "merge-conflict:crz-1",
            vec![CODEX_REASONING_EFFORT_EXPERIMENT.to_owned()],
        ),
    ] {
        let rev_id = format!("task_rev_{}", label.replace(' ', "_"));
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO tasks (id, product_id, kind, name, description, status, ordinal, parent_task_id, driver, effort_level, reasoning, created_via, created_at, updated_at)
                 VALUES (?1, ?2, 'revision', ?3, 'Fix issue', 'todo', 1, ?4, 'codex', 'medium', 'standard', ?5, '2026-12-15T00:00:00Z', '2026-12-15T00:00:00Z')",
                rusqlite::params![rev_id, product, label, root.id, created_via],
            )
            .unwrap();
        let rev_item = db.get_work_item(&rev_id).unwrap();
        let rev_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&rev_id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .repo_remote_url("git@github.com:org/repo.git")
                    .build(),
            )
            .unwrap();
        let rev = compose_worker_spawn(
            &db,
            "worker-1",
            &rev_exec,
            &rev_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .feature_flags(flags.clone())
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(rev.spawn_config.driver, "codex", "{label}");
        assert_eq!(
            rev.spawn_config.effort_value,
            Some("medium"),
            "{label}: medium->medium (from high)"
        );
        assert_eq!(
            rev.spawn_config.effort_source,
            EffortResolutionSource::CodexReasoningEffort,
            "{label}"
        );
        assert_eq!(
            rev.spawn_config.experiment_arms.as_deref(),
            Some(r#"{"codex_reasoning_effort":"treatment"}"#),
            "{label}"
        );
        assert_eq!(rev.spawn_config.matched_experiments, Some(expected_matches), "{label}");
    }

    // 3. An investigation revision inside a treated standard family keeps the family's arm (never mixed)
    //    but is NEVER treated.
    let inv_rev_id = "task_rev_investigation";
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, kind, name, description, status, ordinal, parent_task_id, driver, effort_level, reasoning, created_via, created_at, updated_at)
             VALUES (?1, ?2, 'revision', 'Investigation rev', 'Investigate flake', 'todo', 2, ?3, 'codex', 'medium', 'investigation', 'manual', '2026-12-15T00:00:00Z', '2026-12-15T00:00:00Z')",
            rusqlite::params![inv_rev_id, product, root.id],
        )
        .unwrap();
    let inv_rev_item = db.get_work_item(inv_rev_id).unwrap();
    let inv_rev_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(inv_rev_id)
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let inv_rev = compose_worker_spawn(
        &db,
        "worker-1",
        &inv_rev_exec,
        &inv_rev_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(inv_rev.spawn_config.effort_value, Some("high"));
    assert_eq!(inv_rev.spawn_config.effort_source, EffortResolutionSource::EffortLevel);
    assert_eq!(
        inv_rev.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"codex_reasoning_effort":"treatment"}"#)
    );
    assert_eq!(inv_rev.spawn_config.matched_experiments, Some(vec![]));
    assert_eq!(
        inv_rev.applications.get(CODEX_REASONING_EFFORT_EXPERIMENT),
        Some(&crate::work::TreatmentApplication::not_applied(
            "not_standard_reasoning"
        ))
    );

    // 4. Investigation-reasoning Codex family records not_applicable and is never treated.
    let inv_root = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product)
                .name("Codex investigation root")
                .description("Diagnose bug.")
                .driver("codex")
                .effort_level(EffortLevel::Large)
                .reasoning(ReasoningMode::Investigation)
                .kind_override(TaskKind::Investigation)
                .build(),
        )
        .unwrap();
    let inv_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&inv_root.id)
                .kind(ExecutionKind::InvestigationImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let inv_composed = compose_worker_spawn(
        &db,
        "worker-1",
        &inv_exec,
        &WorkItem::Task(inv_root),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(inv_composed.spawn_config.driver, "codex");
    assert_eq!(inv_composed.spawn_config.effort_value, Some("xhigh"));
    assert_eq!(
        inv_composed.spawn_config.effort_source,
        EffortResolutionSource::EffortLevel
    );
    assert_eq!(
        inv_composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"codex_reasoning_effort":"not_applicable"}"#)
    );
    assert_eq!(inv_composed.spawn_config.matched_experiments, Some(vec![]));

    // 5. Non-Codex (Claude) standard family records not_applicable and is never treated.
    let claude_root = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product)
                .name("Claude standard root")
                .description("Implement feature.")
                .driver("claude")
                .effort_level(EffortLevel::Medium)
                .reasoning(ReasoningMode::Standard)
                .build(),
        )
        .unwrap();
    let claude_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&claude_root.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let claude_composed = compose_worker_spawn(
        &db,
        "worker-1",
        &claude_exec,
        &WorkItem::Chore(claude_root),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(claude_composed.spawn_config.driver, "claude");
    assert_eq!(
        claude_composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"codex_reasoning_effort":"not_applicable"}"#)
    );
    assert_eq!(claude_composed.spawn_config.matched_experiments, Some(vec![]));

    // 6. Kill switch: turning the experiment off before retrying `filed_exec` marks it stopped
    //    and restores control reasoning effort ("xhigh" for Large).
    flags.set(CODEX_REASONING_EFFORT_EXPERIMENT, false).unwrap();
    let retry = compose_worker_spawn(
        &db,
        "worker-1",
        &filed_exec,
        &WorkItem::Chore(root.clone()),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(retry.spawn_config.effort_value, Some("xhigh"));
    assert_eq!(retry.spawn_config.effort_source, EffortResolutionSource::EffortLevel);
    assert_eq!(
        retry.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"codex_reasoning_effort":"stopped"}"#)
    );

    // Master switch off also stops a fresh launch.
    flags.set(CODEX_REASONING_EFFORT_EXPERIMENT, true).unwrap();
    flags.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
    let fresh_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let master_off = compose_worker_spawn(
        &db,
        "worker-1",
        &fresh_exec,
        &WorkItem::Chore(root),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(master_off.spawn_config.effort_value, Some("xhigh"));
    assert_eq!(master_off.spawn_config.experiment_arms.as_deref(), Some("{}"));
}
