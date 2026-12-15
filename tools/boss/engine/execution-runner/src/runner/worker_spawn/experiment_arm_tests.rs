//! The experiment arms a caller hands `compose_worker_spawn` reach both the
//! prompt (as a plain option) and `SpawnConfig` (as the set the dispatch
//! site records), and the default is "nothing was running".

use super::*;
use crate::feature_flags::{
    BATCHED_SEARCH_EXPERIMENT, BLOCKING_WAITS_EXPERIMENT, ExperimentArm, ExperimentArmSet, SLIM_WORKER_BRIEF_EXPERIMENT,
};
use crate::work::Task;
use boss_protocol::{ExecutionStatus, TaskStatus};
use boss_work_db_test_support::WorkDbFixtures as _;

const RULE: &str = "**Batch independent tool calls.**";
const LONG_COMMAND_RULE: &str = "**Long commands.**";
const SLIM_REBASE_POINTER: &str = "\"Before every PR branch push\" section in the worker rules";

async fn compose_with(arms: Option<ExperimentArmSet>, workspace: &Path) -> ComposedWorkerSpawn {
    let (_db_dir, db) = crate::test_support::open_db();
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

/// Compose a task of `kind` and `reasoning` at `effort`, and return what it
/// launches with.
async fn compose_tiered(
    kind: TaskKind,
    reasoning: Option<boss_protocol::ReasoningMode>,
    effort: boss_protocol::EffortLevel,
    workspace: &Path,
) -> crate::effort::SpawnConfig {
    let (_db_dir, db) = crate::test_support::open_db();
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
    compose_worker_spawn(
        &db,
        "worker-route",
        &execution,
        &WorkItem::Chore(task),
        workspace,
        None,
        WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
    )
    .await
    .unwrap()
    .spawn_config
}

#[tokio::test]
async fn investigation_routing_reaches_every_launch_at_each_level() {
    use boss_protocol::{EffortLevel, ReasoningMode};
    let workspace = tempfile::tempdir().unwrap();
    // (kind, level, model, effort)
    let cases = [
        (TaskKind::Chore, EffortLevel::Small, "opus", "medium"),
        (TaskKind::Chore, EffortLevel::Medium, "opus", "high"),
        (TaskKind::Chore, EffortLevel::Large, "fable", "high"),
        (TaskKind::Design, EffortLevel::Small, "opus", "medium"),
        (TaskKind::Design, EffortLevel::Medium, "opus", "high"),
        (TaskKind::Design, EffortLevel::Large, "fable", "high"),
    ];
    for (kind, level, model, effort) in cases {
        let config = compose_tiered(
            kind.clone(),
            Some(ReasoningMode::Investigation),
            level,
            workspace.path(),
        )
        .await;
        assert_eq!(config.model, model, "{kind:?} {level:?}");
        assert_eq!(config.effort_value, Some(effort), "{kind:?} {level:?}");
    }
}

#[tokio::test]
async fn investigation_routing_does_not_touch_an_ordinary_task() {
    use boss_protocol::{EffortLevel, ReasoningMode};
    let workspace = tempfile::tempdir().unwrap();
    let config = compose_tiered(
        TaskKind::Chore,
        Some(ReasoningMode::Standard),
        EffortLevel::Large,
        workspace.path(),
    )
    .await;
    assert_eq!(config.model, "sonnet");
    assert_eq!(config.effort_value, Some("xhigh"));
}

#[tokio::test]
async fn a_caller_that_resolves_no_arms_records_an_empty_set_and_is_never_treated() {
    // The remote spawn path builds its options without arms.
    let workspace = tempfile::tempdir().unwrap();
    let composed = compose_with(None, workspace.path()).await;
    assert_eq!(composed.spawn_config.experiment_arms.as_deref(), Some("{}"));
    assert!(!composed.prompt_text.contains(RULE));
    assert!(!composed.prompt_text.contains(LONG_COMMAND_RULE));
    assert!(composed.prompt_text.contains(SLIM_REBASE_POINTER));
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
async fn slim_brief_is_permanent_and_historical_arms_are_preserved() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
    let default = compose_with(None, workspace.path()).await;
    assert!(default.prompt_text.contains(SLIM_REBASE_POINTER));
    assert!(!default.prompt_text.contains("### Before every PR branch push"));
    for arm in ExperimentArm::ALL {
        let recorded = slim_set(*arm);
        let composed = compose_with(Some(recorded.clone()), workspace.path()).await;
        assert_eq!(composed.prompt_text, default.prompt_text, "{arm:?}");
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(recorded.encode().as_str())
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
    let (_db_dir, db) = crate::test_support::open_db();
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

/// Investigation routing never reroutes no-evidence CI-fix revisions, and
/// retired `ci_fix_standard_tier` arms no longer step them down.
#[tokio::test]
async fn investigation_routing_does_not_reroute_no_evidence_ci_fix_revisions() {
    use crate::feature_flags::CI_FIX_STANDARD_TIER_EXPERIMENT;
    use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, EffortLevel, ReasoningMode};

    let workspace = tempfile::tempdir().unwrap();
    let created_via = format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1");
    // (level, model, effort)
    let cases = [
        (EffortLevel::Small, "opus", "medium"),
        (EffortLevel::Medium, "opus", "high"),
        (EffortLevel::Large, "fable", "xhigh"),
    ];
    for (level, model, effort) in cases {
        for ci_arm in [
            None,
            Some(ExperimentArm::Control),
            Some(ExperimentArm::Treatment),
            Some(ExperimentArm::Stopped),
        ] {
            let mut arms = ExperimentArmSet::new();
            if let Some(arm) = ci_arm {
                arms.insert(CI_FIX_STANDARD_TIER_EXPERIMENT, arm);
            }
            let config = compose_ci_fix_revision(
                &created_via,
                ReasoningMode::Investigation,
                level,
                arms,
                workspace.path(),
            )
            .await;

            assert_eq!(config.model, model, "{level:?} {ci_arm:?}");
            assert_eq!(config.effort_value, Some(effort), "{level:?} {ci_arm:?}");
            assert_eq!(
                config.model_source,
                crate::effort::ModelResolutionSource::DesignInvestigationTier,
                "{level:?} {ci_arm:?}"
            );
        }
    }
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
        .fixture_revision(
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
    let (_db_dir, db) = crate::test_support::open_db();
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
        let (_db_dir, db) = crate::test_support::open_db();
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
    let (_db_dir, db) = crate::test_support::open_db();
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
    let (_db_dir, db) = crate::test_support::open_db();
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
    db: &WorkDb,
    driver: &str,
    arms: Option<ExperimentArmSet>,
    workspace: &Path,
) -> ComposedWorkerSpawn {
    compose_terse_kind(db, driver, arms, workspace, ExecutionKind::ChoreImplementation).await
}

async fn compose_terse_kind(
    db: &WorkDb,
    driver: &str,
    arms: Option<ExperimentArmSet>,
    workspace: &Path,
    kind: ExecutionKind,
) -> ComposedWorkerSpawn {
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
        db,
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
    let (_db_dir, db) = crate::test_support::open_db();
    let workspace = tempfile::tempdir().unwrap();
    let registry = crate::driver::DriverRegistry::default();
    for slug in registry.slugs() {
        let untreated = compose_terse_for_driver(&db, slug, None, workspace.path()).await;
        assert!(!untreated.prompt_text.contains(TERSE_RULE));
        for (key, reason) in [
            (TERSE_WORKER_OUTPUT_EXPERIMENT, "retired_restarted"),
            (TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, "retired_dropped"),
        ] {
            for arm in [ExperimentArm::Treatment, ExperimentArm::Control, ExperimentArm::Stopped] {
                let arms: ExperimentArmSet = [(key, arm)].into_iter().collect();
                let composed = compose_terse_for_driver(&db, slug, Some(arms.clone()), workspace.path()).await;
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
    use crate::feature_flags::{BLOCKING_WAITS_AB_SPLIT_FLAG, FeatureFlagsStore};
    use boss_protocol::{CreateChoreInput, CreateExecutionInput, ExecutionKind};

    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db) = crate::test_support::open_db();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml")));
    flags.load().unwrap();
    flags.set(BLOCKING_WAITS_EXPERIMENT, true).unwrap();
    flags.set(BLOCKING_WAITS_AB_SPLIT_FLAG, false).unwrap();

    let product = crate::test_support::create_test_product(&db);

    let grok_task = db
        .fixture_chore(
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
        Some(r#"{"blocking_waits":"not_applicable"}"#)
    );

    let claude_task = db
        .fixture_chore(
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
        Some(r#"{"blocking_waits":"treatment"}"#)
    );
}

#[tokio::test]
async fn ci_fix_standard_tier_v2_applicability_driver_matches_launched_driver() {
    use crate::feature_flags::{
        CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG, CI_FIX_STANDARD_TIER_V2_EXPERIMENT, FeatureFlagsStore,
    };
    use boss_protocol::{
        CREATED_VIA_CI_FIX_PREFIX, CreateExecutionInput, CreateProjectInput, CreateTaskInput, EffortLevel,
        ExecutionKind, ReasoningMode,
    };

    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product(&db);
    db.update_product(
        &product.id,
        crate::work::WorkItemPatch::builder().default_driver("grok").build(),
        "human",
    )
    .unwrap();
    let project = db
        .fixture_project(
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
    flags.set(CI_FIX_STANDARD_TIER_V2_EXPERIMENT, true).unwrap();
    flags.set(CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG, false).unwrap();

    let task_yielded = db
        .fixture_task(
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
        Some(r#"{"ci_fix_standard_tier_v2":"treatment"}"#)
    );

    // Case 2: Standard CI-fix revision keeps the `grok` driver and steps effort
    // down from `Medium` to `Small`.
    let task_standard = db
        .fixture_task(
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
        Some(r#"{"ci_fix_standard_tier_v2":"treatment"}"#)
    );
}

#[tokio::test]
async fn compose_worker_spawn_with_feature_flags_fails_closed_on_unknown_driver() {
    use crate::feature_flags::FeatureFlagsStore;
    use boss_protocol::{CreateChoreInput, CreateExecutionInput, ExecutionKind};

    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db) = crate::test_support::open_db();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml")));
    flags.load().unwrap();
    flags.set(BLOCKING_WAITS_EXPERIMENT, true).unwrap();

    let product = crate::test_support::create_test_product(&db);
    let task = db
        .fixture_chore(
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
    let (_db_dir, db) = crate::test_support::open_db();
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
    let (_db_dir, db) = crate::test_support::open_db();
    let reviewer = compose_terse_kind(&db, "codex", None, eligible.path(), ExecutionKind::PrReview).await;
    assert!(!reviewer.ci_build);
    assert_eq!(reviewer.prompt_text.matches(CI_AS_BUILD_HEADING).count(), 0);
}
#[tokio::test]
async fn retired_terse_reviewer_records_retirement_exclusion() {
    let (_db_dir, db) = crate::test_support::open_db();
    let workspace = tempfile::tempdir().unwrap();
    let mut arms = ExperimentArmSet::new();
    arms.insert(
        crate::feature_flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
        ExperimentArm::Treatment,
    );
    let composed = compose_terse_kind(&db, "codex", Some(arms), workspace.path(), ExecutionKind::PrReview).await;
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
            let (_db_dir, db) = crate::test_support::open_db();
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
                .fixture_revision(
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
            let (_db_dir, db) = crate::test_support::open_db();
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
async fn codex_reasoning_effort_applies_across_family_stages_records_arm_and_effort_and_respects_kill_switch() {
    use crate::driver::{AgentDriver, CodexDriver, LaunchOptions, SpawnRequest};
    use crate::effort::EffortResolutionSource;
    use crate::feature_flags::{
        CODEX_REASONING_EFFORT_AB_SPLIT_FLAG, CODEX_REASONING_EFFORT_EXPERIMENT, FeatureFlagsStore,
        TOKEN_EXPERIMENTS_FLAG,
    };
    use crate::work::{
        ExecutionLaunchRecord, FakePrStateChecker, PrOpenState, StoredExperimentArms, TreatmentApplication,
    };
    use boss_protocol::{
        CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, CreateChoreInput,
        CreateExecutionInput, CreateRevisionInput, EffortLevel, ExecutionKind, ReasoningMode,
    };

    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product(&db);
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml")));
    flags.load().unwrap();

    // Flag defaults off (ships inert).
    assert!(!flags.is_enabled(CODEX_REASONING_EFFORT_EXPERIMENT));
    assert!(flags.is_enabled(CODEX_REASONING_EFFORT_AB_SPLIT_FLAG));

    // Turn on treatment for all eligible Codex standard-reasoning families.
    flags.set(CODEX_REASONING_EFFORT_EXPERIMENT, true).unwrap();
    flags.set(CODEX_REASONING_EFFORT_AB_SPLIT_FLAG, false).unwrap();

    // 1. Filed work (TaskImplementation, Medium, Standard, Codex) -> effort_value "medium" (down from "high"),
    //    model unchanged ("gpt-6-astra"), arm + effort recorded, CLI passes `-c model_reasoning_effort=medium`.
    let root_task = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Codex standard implementation")
                .driver("codex")
                .effort_level(EffortLevel::Medium)
                .reasoning(ReasoningMode::Standard)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/org/repo/pull/1' WHERE id = ?1",
            [&root_task.id],
        )
        .unwrap();
    let filed_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root_task.id)
                .kind(ExecutionKind::TaskImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let filed = compose_worker_spawn(
        &db,
        "worker-codex-1",
        &filed_exec,
        &WorkItem::Task(root_task.clone()),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(filed.spawn_config.driver, "codex");
    assert_eq!(filed.spawn_config.model, "gpt-6-astra");
    assert_eq!(filed.spawn_config.effort_level, Some(EffortLevel::Medium));
    assert_eq!(filed.spawn_config.effort_value, Some("medium"));
    assert_eq!(
        filed.spawn_config.effort_source,
        EffortResolutionSource::CodexReasoningEffort
    );
    assert_eq!(
        filed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"codex_reasoning_effort":"treatment"}"#)
    );
    assert_eq!(
        filed.spawn_config.matched_experiments,
        Some(vec![CODEX_REASONING_EFFORT_EXPERIMENT.to_owned()])
    );
    assert_eq!(
        filed.applications.get(CODEX_REASONING_EFFORT_EXPERIMENT),
        Some(&TreatmentApplication::applied(Some("model")))
    );

    // Verify CodexDriver::spawn_plan receives the lowered effort value.
    let spawn_plan = CodexDriver::default().spawn_invocation_with_options(
        SpawnRequest {
            model: &filed.spawn_config.model,
            effort: filed.spawn_config.effort_value,
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: Some("run-codex-1"),
        },
        &LaunchOptions::default(),
    );
    assert!(
        spawn_plan.command.contains("model_reasoning_effort='medium'"),
        "expected lowered reasoning effort in command: {}",
        spawn_plan.command
    );

    // Persist launch record and verify stored arm + effort_value + effort_source.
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
    let (stored_effort, stored_source): (Option<String>, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT effort_value, effort_source FROM work_executions WHERE id = ?1",
            [&filed_exec.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored_effort.as_deref(), Some("medium"));
    assert_eq!(stored_source.as_deref(), Some("codex_reasoning_effort"));
    assert_eq!(
        db.stored_experiment_arms(&filed_exec.id).unwrap(),
        StoredExperimentArms::Recorded(r#"{"codex_reasoning_effort":"treatment"}"#.into())
    );

    // 2. Every Codex standard-reasoning stage in the SAME PR family receives the same treatment:
    //    review-finding revision, CI-fix revision, conflict-resolution revision, CiRemediation, ConflictResolution.
    let family_stages = [
        (
            "review-finding",
            ExecutionKind::RevisionImplementation,
            format!("{CREATED_VIA_PR_REVIEW_PREFIX}batch-1"),
            EffortLevel::Small,
            "low",
        ),
        (
            "ci-fix-revision",
            ExecutionKind::RevisionImplementation,
            format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"),
            EffortLevel::Large,
            "high",
        ),
        (
            "conflict-revision",
            ExecutionKind::RevisionImplementation,
            format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}crz-1"),
            EffortLevel::Medium,
            "medium",
        ),
    ];
    for (label, exec_kind, created_via, level, expected_effort) in family_stages {
        let rev = db
            .fixture_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root_task.id)
                    .description(format!("Revision {label}"))
                    .name(format!("Revision {label}"))
                    .driver("codex")
                    .created_via(created_via)
                    .effort_level(level)
                    .reasoning(ReasoningMode::Standard)
                    .autostart(false)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let rev_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&rev.id)
                    .kind(exec_kind)
                    .repo_remote_url("git@github.com:org/repo.git")
                    .build(),
            )
            .unwrap();
        let composed = compose_worker_spawn(
            &db,
            "worker-codex-rev",
            &rev_exec,
            &WorkItem::Task(rev),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .feature_flags(flags.clone())
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(composed.spawn_config.effort_value, Some(expected_effort), "{label}");
        assert_eq!(
            composed.spawn_config.effort_source,
            EffortResolutionSource::CodexReasoningEffort,
            "{label}"
        );
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(r#"{"codex_reasoning_effort":"treatment"}"#),
            "{label}"
        );
        assert_eq!(
            composed.applications.get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(&TreatmentApplication::applied(Some("model"))),
            "{label}"
        );
        assert!(
            composed
                .spawn_config
                .matched_experiments
                .as_ref()
                .is_some_and(|m| m.iter().any(|k| k == CODEX_REASONING_EFFORT_EXPERIMENT)),
            "{label}: matched_experiments={:?}",
            composed.spawn_config.matched_experiments
        );
    }

    // These two execution kinds currently route to Claude (they require
    // CommandOutcomeObservation), so they inherit the Codex-first family's arm
    // without being treated. The revision forms above are the Codex conflict /
    // CI-fix paths.
    for (label, exec_kind, created_via) in [
        (
            "ci-remediation",
            ExecutionKind::CiRemediation,
            format!("{CREATED_VIA_CI_FIX_PREFIX}retrigger-1"),
        ),
        (
            "conflict-resolution",
            ExecutionKind::ConflictResolution,
            format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}crz-2"),
        ),
    ] {
        let rev = db
            .fixture_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root_task.id)
                    .description(format!("Revision {label}"))
                    .name(format!("Revision {label}"))
                    .driver("codex")
                    .created_via(created_via)
                    .effort_level(EffortLevel::Medium)
                    .reasoning(ReasoningMode::Standard)
                    .autostart(false)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let rev_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&rev.id)
                    .kind(exec_kind)
                    .repo_remote_url("git@github.com:org/repo.git")
                    .build(),
            )
            .unwrap();
        let composed = compose_worker_spawn(
            &db,
            "worker-codex-noncodex-stage",
            &rev_exec,
            &WorkItem::Task(rev),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .feature_flags(flags.clone())
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(composed.spawn_config.driver, "claude", "{label}");
        assert_eq!(composed.spawn_config.effort_value, Some("high"), "{label}");
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(r#"{"codex_reasoning_effort":"treatment"}"#),
            "{label}"
        );
        assert_eq!(composed.spawn_config.matched_experiments, Some(vec![]), "{label}");
        assert_eq!(
            composed.applications.get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(&TreatmentApplication::not_applied("driver")),
            "{label}"
        );
    }

    // 3. An investigation-reasoning revision in that same Standard PR family records the family's arm
    //    (never mixing the family) but is NOT treated and does not match the run predicate.
    let inv_rev = db
        .fixture_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&root_task.id)
                .description("No-evidence CI fix")
                .name("No-evidence CI fix")
                .driver("codex")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}no-evidence"))
                .effort_level(EffortLevel::Large)
                .reasoning(ReasoningMode::Investigation)
                .autostart(false)
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let inv_rev_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&inv_rev.id)
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let inv_rev_composed = compose_worker_spawn(
        &db,
        "worker-codex-inv-rev",
        &inv_rev_exec,
        &WorkItem::Task(inv_rev),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(inv_rev_composed.spawn_config.effort_value, Some("xhigh"));
    assert_eq!(
        inv_rev_composed.spawn_config.effort_source,
        EffortResolutionSource::EffortLevel
    );
    assert_eq!(
        inv_rev_composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"codex_reasoning_effort":"treatment"}"#)
    );
    assert_eq!(inv_rev_composed.spawn_config.matched_experiments, Some(vec![]));
    assert_eq!(
        inv_rev_composed.applications.get(CODEX_REASONING_EFFORT_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("not_standard_reasoning"))
    );

    // 4. An investigation-reasoning Codex root family records not_applicable and is never treated.
    let inv_root = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Codex investigation root")
                .driver("codex")
                .effort_level(EffortLevel::Large)
                .reasoning(ReasoningMode::Investigation)
                .build(),
        )
        .unwrap();
    let inv_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&inv_root.id)
                .kind(ExecutionKind::TaskImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let inv_composed = compose_worker_spawn(
        &db,
        "worker-codex-inv",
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
    assert_eq!(inv_composed.spawn_config.effort_value, Some("xhigh"));
    assert_eq!(
        inv_composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"codex_reasoning_effort":"not_applicable"}"#)
    );
    assert_eq!(inv_composed.spawn_config.matched_experiments, Some(vec![]));

    // 5. A Claude standard-reasoning root family records not_applicable and is never treated.
    let claude_root = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Claude standard root")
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
                .kind(ExecutionKind::TaskImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let claude_composed = compose_worker_spawn(
        &db,
        "worker-claude",
        &claude_exec,
        &WorkItem::Task(claude_root),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(claude_composed.spawn_config.effort_value, Some("high"));
    assert_eq!(
        claude_composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"codex_reasoning_effort":"not_applicable"}"#)
    );
    assert_eq!(claude_composed.spawn_config.matched_experiments, Some(vec![]));

    // 6. Kill switch (experiment flag or master switch) marks retry stopped and restores control effort.
    for stop_flag in [CODEX_REASONING_EFFORT_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG] {
        flags.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
        flags.set(CODEX_REASONING_EFFORT_EXPERIMENT, true).unwrap();
        flags.set(stop_flag, false).unwrap();

        let retry = compose_worker_spawn(
            &db,
            "worker-codex-retry",
            &filed_exec,
            &WorkItem::Task(root_task.clone()),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .feature_flags(flags.clone())
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(retry.spawn_config.effort_value, Some("high"), "{stop_flag}");
        assert_eq!(
            retry.spawn_config.effort_source,
            EffortResolutionSource::EffortLevel,
            "{stop_flag}"
        );
        assert_eq!(
            retry.spawn_config.experiment_arms.as_deref(),
            Some(r#"{"codex_reasoning_effort":"stopped"}"#),
            "{stop_flag}"
        );
    }
}

#[tokio::test]
async fn review_fix_evidence_v1_treats_only_review_finding_revisions_and_preserves_control_parity() {
    use crate::feature_flags::{
        FeatureFlagsStore, REVIEW_FIX_EVIDENCE_V1_AB_SPLIT_FLAG, REVIEW_FIX_EVIDENCE_V1_EXPERIMENT,
        TOKEN_EXPERIMENTS_FLAG,
    };
    use crate::work::{
        FakePrStateChecker, PrOpenState, PrSourceCaptureTrigger, ReviewBatchCreateInput, ReviewBatchMemberCreateInput,
        SubmitWorkerProposalInput, TreatmentApplication,
    };
    use boss_pr_review::{
        ConsolidatedFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingSeverity, ReviewOrigin,
        SupervisorVerdict, render_revision_instructions,
    };
    use boss_pr_review_sources::{ChangeKind, SourceFile, SourceOmission, SourcePacket};
    use boss_protocol::{
        CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX,
        CreateExecutionInput, CreateRevisionInput, ProposalKind, ReviewBatchMemberRole, ReviewBatchMemberStatus,
        ReviewBatchPhase, ReviewClassification, ReviewProfile, ReviewVerdictProposalPayload,
    };
    use boss_work_db_test_support::WorkDbFixtures;

    const BASE_SHA: &str = "1111111111111111111111111111111111111111";
    const REVIEWED_SHA: &str = "2222222222222222222222222222222222222222";
    const PR_URL: &str = "https://github.com/org/repo/pull/88";

    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db) = crate::test_support::open_db();
    let product_id = crate::test_support::create_product(&db);
    let parent = crate::test_support::create_test_chore(&db, product_id.clone(), "parent task");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = ?3 WHERE id = ?1",
            rusqlite::params![parent.id, PR_URL, REVIEWED_SHA],
        )
        .unwrap();

    let reviewer_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(parent.id.clone())
                .kind(ExecutionKind::PrReview)
                .repo_remote_url("git@github.com:org/repo.git")
                .build(),
        )
        .unwrap();
    let (batch, _members) = db
        .create_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(parent.id.clone())
                .pr_url(PR_URL)
                .pr_number(88)
                .phase(ReviewBatchPhase::PreMerge)
                .target_sha(REVIEWED_SHA)
                .base_sha(BASE_SHA)
                .classification(
                    ReviewClassification::builder()
                        .changed_files(Vec::new())
                        .complexity_flags(Vec::new())
                        .has_production_code(true)
                        .metadata_missing(Vec::new())
                        .production_languages(Vec::new())
                        .profile(ReviewProfile::Standard)
                        .subsystem_buckets(Vec::new())
                        .build(),
                )
                .build(),
            &[ReviewBatchMemberCreateInput::builder()
                .attempt(1)
                .provider_effort("high")
                .requested_driver("claude")
                .resolved_model("claude-sonnet-4-6")
                .role(ReviewBatchMemberRole::Supervisor)
                .status(ReviewBatchMemberStatus::Reported)
                .execution_id(reviewer_exec.id.clone())
                .build()],
        )
        .unwrap();
    let verdict = SupervisorVerdict::builder()
        .batch_id(batch.id.clone())
        .pr_url(PR_URL)
        .target_sha(REVIEWED_SHA)
        .phase(ReviewBatchPhase::PreMerge)
        .summary("Fix boundary check.")
        .revision_warranted(true)
        .findings(vec![
            ConsolidatedFinding::builder()
                .id("C1")
                .severity(ReviewFindingSeverity::High)
                .category(ReviewFindingCategory::Correctness)
                .confidence(ReviewFindingConfidence::High)
                .file("src/lib.rs")
                .location("L2")
                .title("Off-by-one boundary check")
                .detail("UNIQUE_SPAWN_DETAIL_BODY")
                .sources(vec!["claude-1".into()])
                .build(),
        ])
        .contradictions(Vec::new())
        .build();
    let proposal_json = serde_json::to_string(&ReviewVerdictProposalPayload {
        batch_id: batch.id.clone(),
        verdict: serde_json::to_value(&verdict).unwrap(),
    })
    .unwrap();
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &reviewer_exec.id,
            work_item_id: &parent.id,
            idempotency_key: "verdict-88",
            kind: ProposalKind::ReviewVerdict,
            payload_json: &proposal_json,
        })
        .unwrap()
        .unwrap();

    let instructions = render_revision_instructions(&verdict.to_review_result(), ReviewOrigin { pr_number: Some(88) });
    let revision = db
        .fixture_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description(instructions.clone())
                .created_via(format!("{CREATED_VIA_PR_REVIEW_PREFIX}{}", submitted.proposal.id))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_verdicts (
                id, execution_id, work_item_id, head_sha, findings_count,
                revision_warranted, gate_outcome, revision_task_id, created_at,
                batch_id, proposal_id
             ) VALUES ('rvv_spawn_88', ?1, ?2, ?3, 1, 1, 'completed_with_findings', ?4, '100', ?5, ?6)",
            rusqlite::params![
                reviewer_exec.id,
                parent.id,
                REVIEWED_SHA,
                revision.id,
                batch.id,
                submitted.proposal.id,
            ],
        )
        .unwrap();
    let packet = SourcePacket::builder()
        .schema_version(4)
        .canonical_pr_url(PR_URL)
        .pr_number(88)
        .title("Widget bounds")
        .base_repository("org/repo")
        .head_repository("org/repo")
        .observed_base_sha(BASE_SHA)
        .merge_base_sha(BASE_SHA)
        .head_sha(REVIEWED_SHA)
        .files(vec![SourceFile {
            path: "src/lib.rs".into(),
            previous_path: None,
            change_kind: ChangeKind::Modified,
            additions: 1,
            deletions: 1,
            patch: Some("@@ -1,3 +1,3 @@\n fn ok(n: usize) -> bool {\n-    n < 10\n+    n <= 10\n }".into()),
            before: None,
            after: None,
        }])
        .omissions(Vec::<SourceOmission>::new())
        .build();
    db.persist_pr_review_guide_source_capture(&parent.id, 1, PrSourceCaptureTrigger::Poller, &packet)
        .unwrap();

    let rev_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .pr_url(PR_URL)
                .build(),
        )
        .unwrap();

    // 1. Flag OFF baseline vs Control arm -> byte-for-byte identical prompt.
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("flags.toml")));
    flags.load().unwrap();

    let disabled = compose_worker_spawn(
        &db,
        "worker-rev-off",
        &rev_exec,
        &WorkItem::Task(revision.clone()),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert!(!disabled.prompt_text.contains("## Pinned review-fix evidence"));

    let mut control_arms = ExperimentArmSet::new();
    control_arms.insert(REVIEW_FIX_EVIDENCE_V1_EXPERIMENT, ExperimentArm::Control);
    let control = compose_worker_spawn(
        &db,
        "worker-rev-ctl",
        &rev_exec,
        &WorkItem::Task(revision.clone()),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(control_arms)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(
        disabled.prompt_text, control.prompt_text,
        "control arm must be byte-for-byte identical to flag-off baseline"
    );
    assert_eq!(
        control.applications.get(REVIEW_FIX_EVIDENCE_V1_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("control"))
    );

    // 2. Treatment arm on review-finding revision -> renders pinned evidence and records Applied.
    flags.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
    flags.set(REVIEW_FIX_EVIDENCE_V1_EXPERIMENT, true).unwrap();
    flags.set(REVIEW_FIX_EVIDENCE_V1_AB_SPLIT_FLAG, false).unwrap();
    let treated = compose_worker_spawn(
        &db,
        "worker-rev-trt",
        &rev_exec,
        &WorkItem::Task(revision.clone()),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert!(treated.prompt_text.contains("## Pinned review-fix evidence"));
    assert!(treated.prompt_text.contains("`src/lib.rs` (findings: `C1`)"));
    assert_eq!(treated.prompt_text.matches("UNIQUE_SPAWN_DETAIL_BODY").count(), 1);
    assert_eq!(
        treated.applications.get(REVIEW_FIX_EVIDENCE_V1_EXPERIMENT),
        Some(&TreatmentApplication::applied(Some("prompt")))
    );

    // 3. Non-review-finding revisions (CI-fix, post-merge) record `not_review_finding_revision` and keep baseline prompt.
    for other_via in [
        format!("{CREATED_VIA_CI_FIX_PREFIX}crm_none"),
        format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}prp_post"),
    ] {
        let other_rev = db
            .fixture_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(parent.id.clone())
                    .description("Other revision work.")
                    .created_via(other_via.clone())
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let other_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(other_rev.id.clone())
                    .kind(ExecutionKind::RevisionImplementation)
                    .repo_remote_url("git@github.com:org/repo.git")
                    .pr_url(PR_URL)
                    .build(),
            )
            .unwrap();
        let other_composed = compose_worker_spawn(
            &db,
            "worker-rev-other",
            &other_exec,
            &WorkItem::Task(other_rev),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .feature_flags(flags.clone())
                .build(),
        )
        .await
        .unwrap();
        assert!(
            !other_composed.prompt_text.contains("## Pinned review-fix evidence"),
            "{other_via}"
        );
        assert_eq!(
            other_composed.applications.get(REVIEW_FIX_EVIDENCE_V1_EXPERIMENT),
            Some(&TreatmentApplication::not_applied("not_review_finding_revision")),
            "{other_via}"
        );
    }

    // 4. Missing verdict falls back cleanly to baseline prompt and records `missing_review_verdict`.
    let unlinked_rev = db
        .fixture_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description(instructions)
                .created_via(format!("{CREATED_VIA_PR_REVIEW_PREFIX}prp_nonexistent"))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let unlinked_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(unlinked_rev.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .pr_url(PR_URL)
                .build(),
        )
        .unwrap();
    let fallback = compose_worker_spawn(
        &db,
        "worker-rev-fallback",
        &unlinked_exec,
        &WorkItem::Task(unlinked_rev),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags)
            .build(),
    )
    .await
    .unwrap();
    assert!(!fallback.prompt_text.contains("## Pinned review-fix evidence"));
    assert_eq!(
        fallback.applications.get(REVIEW_FIX_EVIDENCE_V1_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("missing_review_verdict"))
    );
}

const EXPLORATION_SUBAGENT_RULE: &str = "**Codebase exploration.**";

fn exploration_subagent_set(arm: ExperimentArm) -> ExperimentArmSet {
    let mut arms = ExperimentArmSet::new();
    arms.insert(crate::feature_flags::EXPLORATION_SUBAGENT_EXPERIMENT, arm);
    arms
}

#[tokio::test]
async fn exploration_subagent_adds_routing_rule_to_treated_claude_standard_launch_and_is_recorded() {
    let workspace = tempfile::tempdir().unwrap();
    let composed = compose_with(
        Some(exploration_subagent_set(ExperimentArm::Treatment)),
        workspace.path(),
    )
    .await;
    assert_eq!(composed.spawn_config.driver, "claude");
    assert_eq!(composed.prompt_text.matches(EXPLORATION_SUBAGENT_RULE).count(), 1);
    assert!(
        composed
            .prompt_text
            .contains(crate::driver::claude::EXPLORATION_SUBAGENT_NAME)
    );
    assert_eq!(
        composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"exploration_subagent":"treatment"}"#)
    );
    assert_eq!(
        composed
            .applications
            .get(crate::feature_flags::EXPLORATION_SUBAGENT_EXPERIMENT),
        Some(&crate::work::TreatmentApplication::applied(Some(
            "prompt_and_launch_option"
        )))
    );
}

#[tokio::test]
async fn exploration_subagent_control_and_stopped_keep_todays_brief_and_are_recorded() {
    let workspace = tempfile::tempdir().unwrap();
    let untreated = compose_with(None, workspace.path()).await;
    assert_eq!(untreated.prompt_text.matches(EXPLORATION_SUBAGENT_RULE).count(), 0);
    for (arm, recorded) in [
        (ExperimentArm::Control, r#"{"exploration_subagent":"control"}"#),
        (ExperimentArm::Stopped, r#"{"exploration_subagent":"stopped"}"#),
    ] {
        let composed = compose_with(Some(exploration_subagent_set(arm)), workspace.path()).await;
        assert_eq!(composed.prompt_text, untreated.prompt_text, "{arm:?}");
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(recorded),
            "{arm:?}"
        );
    }
}

#[tokio::test]
async fn exploration_subagent_never_treats_non_claude_drivers_or_reviewers() {
    let (_db_dir, db) = crate::test_support::open_db();
    let workspace = tempfile::tempdir().unwrap();
    let codex_treated = compose_terse_for_driver(
        &db,
        "codex",
        Some(exploration_subagent_set(ExperimentArm::Treatment)),
        workspace.path(),
    )
    .await;
    let codex_untreated = compose_terse_for_driver(&db, "codex", None, workspace.path()).await;
    assert_eq!(codex_treated.prompt_text, codex_untreated.prompt_text);
    assert_eq!(codex_treated.prompt_text.matches(EXPLORATION_SUBAGENT_RULE).count(), 0);

    let review_treated = compose_terse_kind(
        &db,
        "claude",
        Some(exploration_subagent_set(ExperimentArm::Treatment)),
        workspace.path(),
        ExecutionKind::PrReview,
    )
    .await;
    assert_eq!(review_treated.prompt_text.matches(EXPLORATION_SUBAGENT_RULE).count(), 0);
    assert_eq!(
        review_treated
            .applications
            .get(crate::feature_flags::EXPLORATION_SUBAGENT_EXPERIMENT),
        Some(&crate::work::TreatmentApplication::not_applied("worker_kind"))
    );
}
