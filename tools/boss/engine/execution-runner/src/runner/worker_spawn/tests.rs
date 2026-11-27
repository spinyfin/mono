//! Private spawn-composition tests, including controlled first-prompt measurements.

use super::*;
use crate::work::Task;
use crate::worker_setup::{WorkerSetupInput, render_claude_md, worker_kind_for_execution};
use boss_protocol::{ExecutionStatus, TaskStatus};

#[tokio::test]
async fn first_prompt_sizes_by_driver_and_kind() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    for driver_name in ["claude", "codex"] {
        for kind in [
            ExecutionKind::ChoreImplementation,
            ExecutionKind::RevisionImplementation,
            ExecutionKind::PrReview,
        ] {
            let execution = WorkExecution::builder()
                .id("exec_measure_01")
                .work_item_id("task-measure")
                .kind(kind.clone())
                .status(ExecutionStatus::Running)
                .repo_remote_url("git@github.com:org/repo.git")
                .workspace_path(workspace.path().to_string_lossy())
                .created_at("2026-05-15T00:00:00Z")
                .build();
            let task = Task::builder()
                .id("task-measure")
                .product_id("prod-measure")
                .kind(TaskKind::Chore)
                .name("Widget import")
                .description("Implement widget import. Preserve existing imports and test malformed input.")
                .status(TaskStatus::Todo)
                .created_at("2026-05-15T00:00:00Z")
                .updated_at("2026-05-15T00:00:00Z")
                .driver(driver_name)
                .effort_level(EffortLevel::Large)
                .maybe_pr_url(
                    (kind != ExecutionKind::ChoreImplementation)
                        .then(|| "https://github.com/org/repo/pull/42".to_owned()),
                )
                .build();
            let composed = compose_worker_spawn(
                &db,
                "worker-measure",
                &execution,
                &WorkItem::Chore(task),
                workspace.path(),
                None,
                WorkerSpawnOpts::builder()
                    .review_signal_checks(|_| &[])
                    .run_done_proposals_seam_enabled(true)
                    .build(),
            )
            .await
            .unwrap();
            assert_eq!(composed.spawn_config.driver, driver_name);
            let registry = crate::driver::DriverRegistry::default();
            let driver = registry.require(driver_name).unwrap();
            let input = WorkerSetupInput::builder()
                .run_id(execution.id.clone())
                .lease_id("lease-measure")
                .workspace_path(std::path::PathBuf::from("/tmp/prompt-measure"))
                .events_socket_path(std::path::PathBuf::from("/tmp/events.sock"))
                .boss_event_path(std::path::PathBuf::from("/tmp/boss-event"))
                .execution_kind(kind.as_str())
                .worker_kind(worker_kind_for_execution(&kind))
                .run_done_proposals_seam_enabled(true)
                .build();
            let preamble = driver.agent_rules_preamble(true);
            let rules = render_claude_md(&input, &preamble, driver.descriptor().config_dir);
            let prompt = composed
                .prompt_text
                .replace(workspace.path().to_str().unwrap(), "/tmp/prompt-measure");
            let prompt = match composed.embedded_output_path {
                Some(path) => prompt.replace(&path, "/tmp/prompt-measure/output.json"),
                None => prompt,
            };
            assert!(prompt.contains("Workspace state"));
            assert!(!prompt.contains("boss-recovery/"));
            assert!(!prompt.contains("advance the execution recovery"));
            if kind == ExecutionKind::PrReview {
                assert!(prompt.starts_with("# PR review"));
            }
            println!(
                "PROMPT_BYTES {} {driver_name} {} RULES_BYTES {}",
                kind.as_str(),
                prompt.len(),
                rules.len()
            );
        }
    }
}

#[test]
fn resolve_review_guide_spawn_config_pins_codex_astra_high() {
    let config = resolve_review_guide_spawn_config(&crate::driver::DriverRegistry::default()).unwrap();
    assert_eq!(config.driver, REVIEW_GUIDE_DRIVER);
    assert_eq!(config.model, "gpt-6-astra");
    assert_eq!(config.effort_value, Some("high"));
}

#[test]
fn ensure_review_guide_profile_refuses_fallback_driver_model_or_effort() {
    let ok = resolve_review_guide_spawn_config(&crate::driver::DriverRegistry::default()).unwrap();
    ensure_review_guide_profile(&ok).unwrap();

    let mut wrong_driver = ok.clone();
    wrong_driver.driver = "claude".into();
    let error = ensure_review_guide_profile(&wrong_driver).unwrap_err().to_string();
    assert!(error.contains("resolved driver"), "{error}");
    assert!(error.contains("claude"), "{error}");

    let mut wrong_model = ok.clone();
    wrong_model.model = "gpt-5.1".into();
    let error = ensure_review_guide_profile(&wrong_model).unwrap_err().to_string();
    assert!(error.contains("resolved model"), "{error}");
    assert!(error.contains("gpt-5.1"), "{error}");

    let mut wrong_effort = ok.clone();
    wrong_effort.effort_value = Some("medium");
    let error = ensure_review_guide_profile(&wrong_effort).unwrap_err().to_string();
    assert!(error.contains("effort value"), "{error}");
}

#[tokio::test]
async fn review_guide_prompt_falls_back_when_comparison_is_missing() {
    let workspace = tempfile::tempdir().unwrap();
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let execution = WorkExecution::builder()
        .id("exec_rg_missing")
        .work_item_id("missing-comparison")
        .kind(ExecutionKind::PrReviewGuide)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:acme/widget.git")
        .workspace_path(workspace.path().to_string_lossy())
        .created_at("2026-05-15T00:00:00Z")
        .build();
    let task = Task::builder()
        .id("task-rg")
        .product_id("prod-rg")
        .kind(TaskKind::Chore)
        .name("Review guide")
        .description("Generate a review guide.")
        .status(TaskStatus::Todo)
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build();
    let composed = compose_worker_spawn(
        &db,
        "worker-rg",
        &execution,
        &WorkItem::Chore(task),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
    )
    .await
    .unwrap();
    assert!(
        composed.prompt_text.contains("essential context could not be obtained"),
        "{}",
        composed.prompt_text
    );
    assert!(
        composed.prompt_text.contains("do not invent content"),
        "{}",
        composed.prompt_text
    );
    assert_eq!(composed.spawn_config.driver, REVIEW_GUIDE_DRIVER);
    assert_eq!(composed.spawn_config.model, "gpt-6-astra");
    assert_eq!(composed.spawn_config.effort_value, Some("high"));
    assert_eq!(
        worker_kind_for_execution(&ExecutionKind::PrReviewGuide),
        crate::worker_setup::WorkerKind::ReviewGuide
    );
}

#[cfg(test)]
mod reviewer_pool_policy_tests {
    //! Verifies review/automation dispatch policy is decoupled from the
    //! reviewed/automated row's own `driver` column — the single resolution
    //! point is `boss_engine_storage_values::pool_policy::pool_dispatch_policy_for_worker_id`,
    //! and `SpawnResolutionInput::pool_policy_driver` applies it ahead of
    //! row and product driver sources.
    #[test]
    fn reviewer_policy_is_a_distinct_driver_source() {
        let policy = boss_engine_storage_values::pool_policy::pool_dispatch_policy_for_worker_id("review-1")
            .expect("review worker has a policy");
        for row_driver in [Some("codex"), Some("grok"), Some("claude"), None] {
            let input = crate::effort::SpawnResolutionInput::builder()
                .maybe_task_driver(row_driver)
                .pool_policy_driver(policy.driver)
                .build();
            let cfg = crate::effort::resolve_spawn_config(&input).unwrap();
            assert_eq!(cfg.driver, "claude");
            assert_eq!(cfg.driver_source, crate::effort::DriverResolutionSource::PoolPolicy);
        }
    }

    /// Resolves a review-pool spawn end to end (policy → effective driver →
    /// `resolve_spawn_config`) for a row whose own `driver` column is
    /// `row_driver`, mirroring exactly what `compose_worker_spawn` does.
    fn resolve_reviewer_spawn(
        row_driver: Option<&str>,
        kind: Option<&boss_protocol::TaskKind>,
        reasoning: Option<boss_protocol::ReasoningMode>,
        effort: Option<boss_protocol::EffortLevel>,
        design_reasoning_effort_xhigh: bool,
    ) -> crate::effort::SpawnConfig {
        let pool_policy =
            boss_engine_storage_values::pool_policy::pool_dispatch_policy_for_worker_id("review-1").unwrap();
        let registry = crate::driver::DriverRegistry::default();
        let input = crate::effort::SpawnResolutionInput::builder()
            .maybe_task_driver(row_driver)
            .pool_policy_driver(pool_policy.driver)
            .maybe_pool_model_override(Some(pool_policy.model_tier))
            .maybe_kind(kind)
            .maybe_reasoning(reasoning)
            .maybe_effort_level(effort)
            .design_reasoning_effort_xhigh(design_reasoning_effort_xhigh)
            .build();
        crate::effort::resolve_spawn_config_in(&registry, &input).unwrap()
    }

    #[test]
    fn codex_authored_row_gets_a_claude_reviewer_on_opus_not_a_codex_reviewer() {
        let cfg = resolve_reviewer_spawn(Some("codex"), None, None, None, false);
        assert_eq!(
            cfg.driver, "claude",
            "reviewer must dispatch on Claude, not the authored row's codex driver"
        );
        assert_eq!(cfg.model, "opus");
    }

    #[test]
    fn claude_authored_row_under_review_is_unchanged_claude_reviewer_on_opus() {
        let cfg = resolve_reviewer_spawn(Some("claude"), None, None, None, false);
        assert_eq!(cfg.driver, "claude");
        assert_eq!(cfg.model, "opus");
    }

    #[test]
    fn untagged_row_under_review_still_gets_a_claude_reviewer_on_opus() {
        let cfg = resolve_reviewer_spawn(None, None, None, None, false);
        assert_eq!(cfg.driver, "claude");
        assert_eq!(cfg.model, "opus");
    }

    #[test]
    fn design_and_investigation_reviews_keep_the_pool_strong_tier_and_row_effort() {
        use boss_protocol::{EffortLevel, ReasoningMode, TaskKind};

        let design = resolve_reviewer_spawn(None, Some(&TaskKind::Design), None, Some(EffortLevel::Medium), true);
        assert_eq!(design.model, "opus");
        assert_eq!(
            design.model_source,
            crate::effort::ModelResolutionSource::PoolStrongTier
        );
        assert_eq!(design.effort_value, Some("high"));

        let investigation = resolve_reviewer_spawn(
            None,
            Some(&TaskKind::Chore),
            Some(ReasoningMode::Investigation),
            Some(EffortLevel::Large),
            false,
        );
        assert_eq!(investigation.model, "opus");
        assert_eq!(
            investigation.model_source,
            crate::effort::ModelResolutionSource::PoolStrongTier
        );
        assert_eq!(investigation.effort_value, Some("xhigh"));
    }

    #[test]
    fn persisted_batch_member_overrides_the_legacy_claude_review_pool() {
        let registry = crate::driver::DriverRegistry::default();
        let member = boss_protocol::ReviewBatchMember::builder()
            .id("member")
            .batch_id("batch")
            .attempt(1)
            .created_at("1")
            .provider_effort("medium")
            .requested_driver("codex")
            .resolved_model("gpt-5.6-terra")
            .role(boss_protocol::ReviewBatchMemberRole::CodexReviewer)
            .status(boss_protocol::ReviewBatchMemberStatus::Pending)
            .updated_at("1")
            .execution_id("execution")
            .build();

        let config = super::resolve_batch_reviewer_spawn(&registry, &member, None, false).unwrap();
        assert_eq!(config.driver, "codex");
        assert_eq!(config.model, "gpt-5.6-terra");
        assert_eq!(config.effort_level, Some(boss_protocol::EffortLevel::Medium));
        // Effort resolution still produces the medium addendum; the prepend
        // gate (not the resolver) is what keeps it off a reviewer prompt.
        assert!(
            config
                .prompt_addendum
                .unwrap()
                .starts_with("Sketch a brief plan before you start editing."),
            "batch reviewer spawn must still resolve the medium addendum",
        );
        assert_eq!(
            super::prompt_addendum_to_prepend(&boss_protocol::ExecutionKind::PrReview, config.prompt_addendum),
            None,
        );
    }
}

#[cfg(test)]
mod supervisor_tier_tests {
    //! The `supervisor_standard_tier` treatment moves only a review supervisor,
    //! only onto the driver's Balanced review tier, and only when treated.

    use boss_protocol::{ReviewBatchMember, ReviewBatchMemberRole, ReviewBatchMemberStatus};

    fn member(role: ReviewBatchMemberRole, driver: &str, model: &str) -> ReviewBatchMember {
        ReviewBatchMember::builder()
            .id("member")
            .batch_id("batch")
            .attempt(1)
            .created_at("1")
            .provider_effort("medium")
            .requested_driver(driver)
            .resolved_model(model)
            .role(role)
            .status(ReviewBatchMemberStatus::Pending)
            .updated_at("1")
            .execution_id("execution")
            .build()
    }

    fn resolve(member: &ReviewBatchMember, treated: bool) -> crate::effort::SpawnConfig {
        let registry = crate::driver::DriverRegistry::default();
        super::super::resolve_batch_reviewer_spawn(&registry, member, None, treated).unwrap()
    }

    #[test]
    fn a_treated_supervisor_created_on_the_strong_tier_runs_on_sonnet() {
        let supervisor = member(ReviewBatchMemberRole::Supervisor, "claude", "opus");
        let treated = resolve(&supervisor, true);
        assert_eq!(treated.model, "sonnet");
        assert_eq!(treated.driver, "claude");
        assert_eq!(treated.effort_value, resolve(&supervisor, false).effort_value);
    }

    #[test]
    fn control_and_inert_supervisors_keep_the_model_their_profile_chose() {
        let strong = member(ReviewBatchMemberRole::Supervisor, "claude", "opus");
        assert_eq!(resolve(&strong, false).model, "opus");
        let light = member(ReviewBatchMemberRole::Supervisor, "claude", "sonnet");
        assert_eq!(resolve(&light, false).model, "sonnet");
        assert_eq!(resolve(&light, true).model, "sonnet", "already on the Balanced tier");
    }

    #[test]
    fn leaf_and_post_merge_reviewers_are_never_moved() {
        for role in [
            ReviewBatchMemberRole::ClaudeReviewer,
            ReviewBatchMemberRole::PostMergeReviewer,
        ] {
            let reviewer = member(role, "claude", "opus");
            assert_eq!(resolve(&reviewer, true), resolve(&reviewer, false), "{role:?}");
            assert_eq!(resolve(&reviewer, true).model, "opus", "{role:?}");
        }
        let codex = member(ReviewBatchMemberRole::CodexReviewer, "codex", "gpt-5.6-terra");
        assert_eq!(resolve(&codex, true), resolve(&codex, false));
    }
}

#[cfg(test)]
mod model_driver_gate_tests {
    //! Targeted tests for [`check_model_driver_compatibility`] — the
    //! spawn-time gate that fails closed when the resolved model does not
    //! belong to the resolved driver's `ModelMenu`. Exercises the same
    //! `DriverRegistry::default()` the production spawn path builds, so a
    //! driver's real vocabulary (not a stub) is what gets checked.
    use super::*;

    #[test]
    fn rejects_a_claude_alias_dispatched_on_the_codex_driver() {
        // The exact bug this gate exists to catch: the review/automation
        // pool override used to hand "opus" straight to whatever driver the
        // row resolved to, so a codex-driver reviewer 400'd before emitting
        // a token. The gate must refuse to dispatch that pair.
        let registry = crate::driver::DriverRegistry::default();
        let codex = registry.get("codex").expect("codex is registered");
        let err = check_model_driver_compatibility(codex.descriptor(), "opus").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("opus"), "error must name the model, got: {msg:?}");
        assert!(msg.contains("codex"), "error must name the driver, got: {msg:?}");
    }

    #[test]
    fn rejects_a_codex_model_dispatched_on_the_claude_driver() {
        let registry = crate::driver::DriverRegistry::default();
        let claude = registry.get("claude").expect("claude is registered");
        let err = check_model_driver_compatibility(claude.descriptor(), "gpt-6-astra").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("gpt-6-astra"));
        assert!(msg.contains("claude"));
    }

    #[test]
    fn accepts_every_registered_drivers_own_engine_default() {
        let registry = crate::driver::DriverRegistry::default();
        for slug in registry.slugs() {
            let driver = registry.get(slug).expect("slug came from registry.slugs()");
            let default_model = driver.descriptor().model_menu.engine_default;
            check_model_driver_compatibility(driver.descriptor(), default_model).unwrap_or_else(|e| {
                panic!("driver {slug:?}'s own engine_default {default_model:?} must pass its own gate: {e}")
            });
        }
    }

    #[test]
    fn accepts_the_reviewer_pools_strong_tier_for_every_registered_driver() {
        // Mirrors what `compose_worker_spawn` actually resolves for a
        // review/automation-pool row: `PoolModelTier::Strong` through each
        // driver's own `model_for_reasoning(Investigation)`.
        let registry = crate::driver::DriverRegistry::default();
        for slug in registry.slugs() {
            let driver = registry.get(slug).expect("slug came from registry.slugs()");
            let strong_model =
                (driver.descriptor().model_menu.model_for_reasoning)(boss_protocol::ReasoningMode::Investigation);
            check_model_driver_compatibility(driver.descriptor(), strong_model).unwrap_or_else(|e| {
                panic!("driver {slug:?}'s own strong-tier model {strong_model:?} must pass its own gate: {e}")
            });
        }
    }
}

#[cfg(test)]
mod compose_worker_spawn_tests {
    //! Targeted tests for `compose_worker_spawn` covering the `pr_review`
    //! branch: branch selection (PrReview vs. other kinds), the no-pr-url
    //! fallback to the generic implementer prompt, and the URL-only reviewer
    //! prompt rendered when the PR metadata fetch fails.

    fn assert_bazel_caching_rule(prompt: &str) {
        assert_eq!(prompt.matches("Trust Bazel's caching").count(), 1);
        assert!(prompt.contains("--remote_accept_cached=false"));
    }

    use super::*;
    use crate::work::Task;
    use boss_protocol::{EffortLevel, ExecutionKind, ExecutionStatus, TaskKind, TaskStatus};
    use tempfile::TempDir;

    const MEDIUM_ADDENDUM: &str = "Sketch a brief plan before you start editing.";

    #[tokio::test]
    async fn live_batch_still_refuses_a_memberless_reviewer_at_spawn() {
        use boss_protocol::{ReviewBatchPhase, ReviewClassification, ReviewProfile};
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let product = crate::test_support::create_test_product(&db);
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Review target");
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
                        .profile(ReviewProfile::Light)
                        .subsystem_buckets(vec![])
                        .additions(1)
                        .deletions(0)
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
                .resolved_model("test-model")
                .role(boss_protocol::ReviewBatchMemberRole::ClaudeReviewer)
                .status(boss_protocol::ReviewBatchMemberStatus::Pending)
                .build()],
        )
        .unwrap();
        let mut execution = pr_review_execution();
        execution.work_item_id = task.id.clone();
        // No PR URL on the execution/task: compose needs no external metadata
        // to enforce this persisted ownership invariant.
        execution.pr_url = None;
        let result = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &db.get_work_item(&task.id).unwrap(),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .review_batch_fanout_enabled(true)
                .build(),
        )
        .await;
        let error = match result {
            Err(error) => error.to_string(),
            Ok(_) => panic!("memberless review must never fall back to the legacy pool"),
        };
        assert!(
            error.contains("has no review batch member row; refusing to spawn"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn revision_spawn_places_advisory_notice_after_opening_and_recovery_instructions() {
        use crate::test_support::{create_test_chore_manual, create_test_product_named};
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let product = create_test_product_named(&db, "revision notice");
        let task = create_test_chore_manual(&db, product.id, "Revision notice");
        db.connect().unwrap().execute(
            "UPDATE tasks SET pr_mergeable_state = 'CONFLICTING', pr_url = 'https://github.com/org/repo/pull/77' WHERE id = ?1",
            [&task.id],
        ).unwrap();
        let mut execution = chore_execution();
        execution.kind = ExecutionKind::RevisionImplementation;
        execution.work_item_id = task.id.clone();
        execution.pr_url = Some("https://github.com/org/repo/pull/77".into());
        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &db.get_work_item(&task.id).unwrap(),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        let prompt = composed.prompt_text;
        let opening = prompt.find("You are a reusable worker").unwrap();
        let recovery = prompt.find("## Workspace state").unwrap();
        let notice = prompt.find("Conflict known at dispatch").unwrap();
        assert!(opening < recovery && recovery < notice, "{prompt}");
    }
    const LARGE_ADDENDUM_PREFIX: &str = "Begin with a written plan";

    fn pr_review_execution() -> WorkExecution {
        WorkExecution::builder()
            .id("exec_rev123_01")
            .work_item_id("task-pr-1")
            .kind(ExecutionKind::PrReview)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/repo.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build()
    }

    fn chore_execution() -> WorkExecution {
        WorkExecution::builder()
            .id("exec_chore123_01")
            .work_item_id("task-chore-1")
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/repo.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build()
    }

    fn task_without_pr(task_id: &str) -> WorkItem {
        WorkItem::Chore(
            Task::builder()
                .id(task_id)
                .product_id("prod-1")
                .kind(TaskKind::Chore)
                .name("Add a new feature")
                .description("Feature description.")
                .status(TaskStatus::Todo)
                .created_at("2026-05-15T00:00:00Z")
                .updated_at("2026-05-15T00:00:00Z")
                .autostart(false)
                .build(),
        )
    }

    fn task_with_pr(task_id: &str, pr_url: &str) -> WorkItem {
        match task_without_pr(task_id) {
            WorkItem::Chore(mut task) => {
                task.pr_url = Some(pr_url.into());
                WorkItem::Chore(task)
            }
            other => other,
        }
    }

    fn task_with_pr_and_effort(task_id: &str, pr_url: &str, effort: EffortLevel) -> WorkItem {
        match task_with_pr(task_id, pr_url) {
            WorkItem::Chore(mut task) => {
                task.effort_level = Some(effort);
                WorkItem::Chore(task)
            }
            other => other,
        }
    }

    fn chore_with_effort(task_id: &str, effort: EffortLevel) -> WorkItem {
        match task_without_pr(task_id) {
            WorkItem::Chore(mut task) => {
                task.effort_level = Some(effort);
                WorkItem::Chore(task)
            }
            other => other,
        }
    }

    fn prompt_carries_implementation_addendum(prompt: &str) -> bool {
        prompt.starts_with(MEDIUM_ADDENDUM) || prompt.starts_with(LARGE_ADDENDUM_PREFIX)
    }

    fn open_memory_db() -> WorkDb {
        WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap()
    }

    #[tokio::test]
    async fn derived_worker_receives_origin_backlink_and_body_composition_instruction() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = chore_execution();
        for origin in [None, Some(2685)] {
            let WorkItem::Chore(mut task) = task_without_pr("task-chore-1") else {
                unreachable!();
            };
            if origin.is_some() {
                task.kind = TaskKind::Followup;
                task.created_via = "pr_review:exec_source".into();
                task.origin_pr_number = origin;
            }
            let composed = compose_worker_spawn(
                &db,
                "worker-1",
                &execution,
                &WorkItem::Chore(task),
                workspace.path(),
                None,
                WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
            )
            .await
            .unwrap();
            assert_bazel_caching_rule(&composed.prompt_text);
            let prompt = composed.prompt_text;
            assert_eq!(prompt.contains("## Origin PR backlink"), origin.is_some(), "{prompt}");
            if origin.is_some() {
                assert!(
                    prompt.contains("When writing this run's PR body, include the following backlink"),
                    "{prompt}"
                );
                assert!(prompt.contains("body file you pass to cube"), "{prompt}");
                assert!(prompt.contains("This `review findings` follow-up derives from [the origin PR](https://github.com/org/repo/pull/2685)."), "{prompt}");
            }
        }
    }

    /// A follow-up minted from a `PostMerge` review batch carries a durable
    /// `pr_review:post_merge:` created_via sub-prefix (see
    /// `review_verdict_apply.rs`), which must reach the worker-facing
    /// `## Origin PR backlink` block the worker is told to paste verbatim
    /// into its PR body — not just the separate free-text provenance
    /// paragraph in the task description.
    #[tokio::test]
    async fn post_merge_followup_gets_a_post_merge_specific_origin_backlink() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = chore_execution();
        let WorkItem::Chore(mut task) = task_without_pr("task-chore-1") else {
            unreachable!();
        };
        task.kind = TaskKind::Followup;
        task.created_via = "pr_review:post_merge:exec_source".into();
        task.origin_pr_number = Some(2685);

        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &WorkItem::Chore(task),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);
        let prompt = composed.prompt_text;
        assert!(
            prompt.contains("This `post-merge review findings` follow-up derives from [the origin PR](https://github.com/org/repo/pull/2685)."),
            "{prompt}"
        );
    }

    /// A restricted-kind execution (here `PrReview`) never writes a PR body,
    /// so the origin-PR backlink instruction must not be appended even when
    /// the work item's static provenance (a `Followup` task with
    /// `origin_pr_number` set) would otherwise produce one for a Standard
    /// worker. This guards the `worker_kind_for_execution` gate on
    /// `origin_pr_backlink` in `compose_worker_spawn`.
    #[tokio::test]
    async fn restricted_kind_execution_never_receives_origin_backlink() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let mut execution = pr_review_execution();
        execution.repo_remote_url = "git@github.com:org/repo.git".into();
        let WorkItem::Chore(mut task) = task_with_pr("task-pr-1", "https://github.com/org/repo/pull/99") else {
            unreachable!();
        };
        task.kind = TaskKind::Followup;
        task.created_via = "pr_review:exec_source".into();
        task.origin_pr_number = Some(2685);

        let composed = compose_worker_spawn(
            &db,
            "review-1",
            &execution,
            &WorkItem::Chore(task),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);

        assert!(
            !composed.prompt_text.contains("## Origin PR backlink"),
            "restricted-kind execution must not receive the origin PR backlink instruction:\n{}",
            composed.prompt_text,
        );
    }

    #[tokio::test]
    async fn derived_worker_still_refuses_missing_or_invalid_origin_provenance() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        for (origin, remote, expected) in [
            (None, "git@github.com:org/repo.git", "has no origin PR number"),
            (Some(0), "git@github.com:org/repo.git", "invalid origin PR number"),
            (
                Some(42),
                "git@example.com:org/repo.git",
                "could not resolve origin PR URL",
            ),
        ] {
            let mut execution = chore_execution();
            execution.repo_remote_url = remote.into();
            let WorkItem::Chore(mut task) = task_without_pr("task-chore-1") else {
                unreachable!();
            };
            task.kind = TaskKind::Followup;
            task.origin_pr_number = origin;
            let error = compose_worker_spawn(
                &db,
                "worker-1",
                &execution,
                &WorkItem::Chore(task),
                workspace.path(),
                None,
                WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
            )
            .await
            .err()
            .expect("invalid provenance must refuse dispatch");
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    /// The provenance hard-fail in `followup_pr_backlink_for_work_item` must
    /// run for every execution kind, not just `WorkerKind::Standard`: a
    /// `Followup` work item with missing or invalid origin provenance is a
    /// dispatch error regardless of which kind of worker it is dispatched
    /// as. This guards against re-introducing the regression where gating
    /// the whole `followup_pr_backlink_for_work_item` call on worker kind
    /// (rather than gating only whether its result is appended to the
    /// prompt) let a restricted-kind execution (`PrReview` here) dispatch
    /// successfully against a `Followup` work item with no origin PR number.
    #[tokio::test]
    async fn restricted_kind_execution_still_refuses_missing_or_invalid_origin_provenance() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        for (origin, remote, expected) in [
            (None, "git@github.com:org/repo.git", "has no origin PR number"),
            (Some(0), "git@github.com:org/repo.git", "invalid origin PR number"),
            (
                Some(42),
                "git@example.com:org/repo.git",
                "could not resolve origin PR URL",
            ),
        ] {
            let mut execution = pr_review_execution();
            execution.repo_remote_url = remote.into();
            let WorkItem::Chore(mut task) = task_with_pr("task-pr-1", "https://github.com/org/repo/pull/99") else {
                unreachable!();
            };
            task.kind = TaskKind::Followup;
            task.origin_pr_number = origin;
            let error = compose_worker_spawn(
                &db,
                "review-1",
                &execution,
                &WorkItem::Chore(task),
                workspace.path(),
                None,
                WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
            )
            .await
            .err()
            .expect("invalid provenance must refuse dispatch even for a restricted-kind execution");
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    /// When a `pr_review` execution's producing task has no `pr_url`, the
    /// branch falls back to the generic implementer prompt rather than
    /// rendering a reviewer prompt with no target PR.
    #[tokio::test]
    async fn pr_review_no_pr_url_falls_back_to_generic_prompt() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = pr_review_execution();
        let work_item = task_without_pr("task-pr-1");

        let composed = compose_worker_spawn(
            &db,
            "review-1",
            &execution,
            &work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts {
                run_done_proposals_seam_enabled: true,
                ..WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build()
            },
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);

        assert!(
            !composed.prompt_text.contains("# PR review"),
            "pr_review with no pr_url must not render the reviewer prompt:\n{}",
            composed.prompt_text,
        );
        assert!(
            composed.prompt_text.contains("exec_rev123_01"),
            "fallback generic prompt must contain the execution id:\n{}",
            composed.prompt_text,
        );
        assert_eq!(composed.embedded_output_path, None);
        assert!(
            !composed
                .prompt_text
                .contains("Follow the question-writing contract in the generated worker rules."),
            "pr_review fallback must not point at a Standard-only rules section:\n{}",
            composed.prompt_text,
        );
        assert!(
            !composed.prompt_text.contains("--question"),
            "pr_review fallback must not teach question flags it cannot file:\n{}",
            composed.prompt_text,
        );
        let input = crate::worker_setup::WorkerSetupInput::builder()
            .run_id("review-1")
            .execution_kind(execution.kind.as_str())
            .lease_id("lease-1")
            .workspace_path(workspace.path().to_path_buf())
            .events_socket_path(workspace.path().join("events.sock"))
            .boss_event_path(workspace.path().join("boss-event"))
            .worker_kind(crate::worker_setup::worker_kind_for_execution(&execution.kind))
            .run_done_proposals_seam_enabled(true)
            .build();
        let rules = crate::worker_setup::render_claude_md(&input, "", ".claude");
        assert!(!rules.contains("## Write questions for someone arriving cold"));
    }

    /// A missing automation row degrades an automation-triage execution to
    /// the generic prompt, which must not advertise the triage artifact path.
    #[tokio::test]
    async fn automation_triage_without_automation_row_omits_embedded_output_path() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = WorkExecution::builder()
            .id("exec_triage123_01")
            .work_item_id("automation-missing")
            .kind(ExecutionKind::AutomationTriage)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/repo.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build();

        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &task_without_pr("task-triage-1"),
            workspace.path(),
            None,
            WorkerSpawnOpts {
                run_done_proposals_seam_enabled: true,
                ..WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build()
            },
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);

        let triage_path =
            crate::structured_output::default_path_string(&execution.id, StructuredOutputKind::TriageDecision);
        assert_eq!(composed.embedded_output_path, None);
        assert!(!composed.prompt_text.contains(&triage_path));
        assert!(
            !composed
                .prompt_text
                .contains("Follow the question-writing contract in the generated worker rules."),
            "triage fallback must not point at a Standard-only rules section:\n{}",
            composed.prompt_text,
        );
        let input = crate::worker_setup::WorkerSetupInput::builder()
            .run_id("worker-1")
            .execution_kind(execution.kind.as_str())
            .lease_id("lease-1")
            .workspace_path(workspace.path().to_path_buf())
            .events_socket_path(workspace.path().join("events.sock"))
            .boss_event_path(workspace.path().join("boss-event"))
            .worker_kind(crate::worker_setup::worker_kind_for_execution(&execution.kind))
            .run_done_proposals_seam_enabled(true)
            .build();
        let rules = crate::worker_setup::render_claude_md(&input, "", ".claude");
        assert!(!rules.contains("## Write questions for someone arriving cold"));
    }

    /// When a `pr_review` execution has a `pr_url`, `compose_worker_spawn`
    /// calls `render_reviewer_initial_prompt` even when the upstream
    /// `fetch_pr_review_context` fails (no real `gh` in tests) — the
    /// URL-only reviewer prompt is still correctly formatted.
    #[tokio::test]
    async fn pr_review_with_pr_url_renders_reviewer_prompt() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = pr_review_execution();
        let pr_url = "https://github.com/org/repo/pull/42";
        let work_item = task_with_pr("task-pr-1", pr_url);

        let composed = compose_worker_spawn(
            &db,
            "review-1",
            &execution,
            &work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);

        assert!(
            composed.prompt_text.contains("# PR review"),
            "pr_review with pr_url must render the reviewer prompt header:\n{}",
            composed.prompt_text,
        );
        assert!(
            composed.prompt_text.contains("independent PR reviewer"),
            "reviewer prompt must identify the agent role:\n{}",
            composed.prompt_text,
        );
        assert!(
            composed.prompt_text.contains(pr_url),
            "reviewer prompt must include the PR URL:\n{}",
            composed.prompt_text,
        );
        let path = composed
            .embedded_output_path
            .expect("reviewer prompt must embed its output path");
        assert!(composed.prompt_text.contains(&path));
        assert!(
            composed.prompt_text.contains("Feature description."),
            "reviewer prompt must embed the work-item brief:\n{}",
            composed.prompt_text,
        );
        assert!(
            composed.prompt_text.contains("Brief conformance — CRITICAL"),
            "reviewer prompt must require the brief-conformance check:\n{}",
            composed.prompt_text,
        );
    }

    fn batch_classification() -> boss_protocol::ReviewClassification {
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
            .build()
    }

    /// The pre-merge batch path creates reviewer executions on the batch's
    /// `cycle_root_id` (the chain root a revision's review-cycle accounting
    /// collapses to — see `pr_transition::review_batch_input_from_metadata`),
    /// not on the revision itself. `compose_worker_spawn` resolves the
    /// packet from the batch's persisted `producing_work_item_id`, so a
    /// batch created from a completed revision still renders the revision
    /// ask and the chain-root brief.
    #[tokio::test]
    async fn batch_reviewer_prompt_for_a_revision_includes_revision_ask_and_chain_root_brief() {
        use crate::test_support::{create_test_product, insert_host_capability};
        use crate::work::{FakePrStateChecker, PrOpenState};
        use boss_protocol::{CreateChoreInput, CreateRevisionInput, ReviewBatchPhase, WorkItemPatch};

        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        insert_host_capability(&db, "local", "driver=claude", "auto");
        let product = create_test_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name("Run durable Astra-high guide jobs")
                    .description("Implement a revision-aware broker.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/spinyfin/mono/pull/3010";
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(chore.id.clone())
                    .description("Restore the broker the first pass inlined away.")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();

        let input = crate::work::ReviewBatchCreateInput::builder()
            .cycle_root_id(chore.id.clone())
            .base_sha("base-sha")
            .classification(batch_classification())
            .phase(ReviewBatchPhase::PreMerge)
            .pr_number(3010)
            .pr_url(pr_url)
            .target_sha("target-sha")
            .legacy_task_id(revision.id.clone())
            .build();
        let dispatch = db
            .create_pre_merge_review_batch(input, "git@github.com:spinyfin/mono.git")
            .unwrap();
        let executions = match dispatch {
            crate::work::ReviewBatchDispatch::Created { executions, .. } => executions,
            other => panic!("expected a freshly created batch, got {other:?}"),
        };
        let leaf_execution = &executions[0];
        assert_eq!(
            leaf_execution.work_item_id, chore.id,
            "leaf executions run on the cycle root"
        );

        let root_work_item = db.get_work_item(&chore.id).unwrap();
        let composed = compose_worker_spawn(
            &db,
            "review-1",
            leaf_execution,
            &root_work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);

        assert!(
            composed
                .prompt_text
                .contains("Restore the broker the first pass inlined away."),
            "batch leaf reviewer prompt must include the revision ask, not just the chain root's \
             own description:\n{}",
            composed.prompt_text,
        );
        assert!(
            composed.prompt_text.contains("Implement a revision-aware broker."),
            "batch leaf reviewer prompt must still include the chain-root brief:\n{}",
            composed.prompt_text,
        );
        assert!(composed.prompt_text.contains("Revision ask"));
        assert!(composed.prompt_text.contains("Chain-root brief"));

        // The other two leaves, and the consolidating supervisor once it is
        // dispatched, are members of the same batch and go through the same
        // `member_and_batch` → `producing_work_item_id` resolution in
        // `compose_worker_spawn` before rendering diverges by role.
        for other_leaf in &executions[1..] {
            let composed_other = compose_worker_spawn(
                &db,
                "review-1",
                other_leaf,
                &root_work_item,
                workspace.path(),
                None,
                WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
            )
            .await
            .unwrap();
            assert!(
                composed_other
                    .prompt_text
                    .contains("Restore the broker the first pass inlined away."),
                "every leaf in the batch must resolve the same revision brief:\n{}",
                composed_other.prompt_text,
            );
        }
    }

    /// When the batch's persisted `producing_work_item_id` cannot be loaded,
    /// the cycle-root brief is still assembled as partial context and the
    /// missing revision ask is recorded as an unresolved brief input.
    #[tokio::test]
    async fn batch_reviewer_prompt_records_unresolved_when_producing_item_cannot_be_loaded() {
        use crate::test_support::{create_test_product, insert_host_capability};
        use crate::work::{FakePrStateChecker, PrOpenState};
        use boss_protocol::{CreateChoreInput, CreateRevisionInput, ReviewBatchPhase, WorkItemPatch};

        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        insert_host_capability(&db, "local", "driver=claude", "auto");
        let product = create_test_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name("Run durable Astra-high guide jobs")
                    .description("Implement a revision-aware broker.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/spinyfin/mono/pull/3013";
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(chore.id.clone())
                    .description("Restore the broker the first pass inlined away.")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();

        let input = crate::work::ReviewBatchCreateInput::builder()
            .cycle_root_id(chore.id.clone())
            .base_sha("base-sha")
            .classification(batch_classification())
            .phase(ReviewBatchPhase::PreMerge)
            .pr_number(3013)
            .pr_url(pr_url)
            .target_sha("target-sha")
            .legacy_task_id(revision.id.clone())
            .build();
        let dispatch = db
            .create_pre_merge_review_batch(input, "git@github.com:spinyfin/mono.git")
            .unwrap();
        let executions = match dispatch {
            crate::work::ReviewBatchDispatch::Created { executions, .. } => executions,
            other => panic!("expected a freshly created batch, got {other:?}"),
        };
        let leaf_execution = &executions[0];
        assert_eq!(
            leaf_execution.work_item_id, chore.id,
            "leaf executions run on the cycle root"
        );

        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
                rusqlite::params![revision.id],
            )
            .unwrap();

        let root_work_item = db.get_work_item(&chore.id).unwrap();
        let composed = compose_worker_spawn(
            &db,
            "review-1",
            leaf_execution,
            &root_work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);

        assert!(
            composed.prompt_text.contains("Implement a revision-aware broker."),
            "cycle-root brief must still be present as partial context:\n{}",
            composed.prompt_text,
        );
        assert!(
            composed.prompt_text.contains("Unresolved review inputs"),
            "missing producing item must render as an unresolved-input requirement:\n{}",
            composed.prompt_text,
        );
        assert!(
            composed.prompt_text.contains(&format!(
                "revision ask for producing work item {} could not be loaded",
                revision.id
            )),
            "unresolved reason must name the producing work item:\n{}",
            composed.prompt_text,
        );
        assert!(
            !composed
                .prompt_text
                .contains("Restore the broker the first pass inlined away."),
            "deleted producing item must not silently supply a revision ask:\n{}",
            composed.prompt_text,
        );
    }

    /// A non-`pr_review` execution kind (e.g. `ChoreImplementation`) must not
    /// enter the `pr_review` branch at all and must produce the generic
    /// implementer prompt.
    #[tokio::test]
    async fn non_pr_review_execution_routes_to_generic_prompt() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = chore_execution();
        let work_item = task_without_pr("task-chore-1");

        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);

        assert!(
            !composed.prompt_text.contains("# PR review"),
            "non-pr_review execution must not render the reviewer prompt:\n{}",
            composed.prompt_text,
        );
        assert!(
            !composed.prompt_text.contains("independent PR reviewer"),
            "non-pr_review execution must not contain reviewer role text:\n{}",
            composed.prompt_text,
        );
        assert!(
            composed.prompt_text.contains("exec_chore123_01"),
            "generic prompt must contain the execution id:\n{}",
            composed.prompt_text,
        );
    }

    /// The reviewer prompt must not include implementer-only directives like
    /// "expected branch name" — reviewers must not commit or push anything.
    #[tokio::test]
    async fn pr_review_prompt_omits_branch_push_directives() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = pr_review_execution();
        let pr_url = "https://github.com/org/repo/pull/99";
        let work_item = task_with_pr("task-pr-1", pr_url);

        let composed = compose_worker_spawn(
            &db,
            "review-1",
            &execution,
            &work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);

        assert!(
            !composed.prompt_text.contains("expected branch name"),
            "reviewer prompt must not include the expected branch name directive:\n{}",
            composed.prompt_text,
        );
    }

    /// The effort addendum is implementation-only. Restricted kinds
    /// (reviewer / triage / answer-agent) must never receive it, even
    /// when spawn-config resolution still populates the field from the
    /// effort level. Exhaustive over WorkerKind via
    /// `worker_kind_for_execution`.
    #[test]
    fn prompt_addendum_is_prepended_only_for_implementing_kinds() {
        let addendum = Some(MEDIUM_ADDENDUM);
        for kind in [
            ExecutionKind::PrReview,
            ExecutionKind::AutomationTriage,
            ExecutionKind::AnswerAgent,
            ExecutionKind::Progression,
            ExecutionKind::PrReviewGuide,
        ] {
            assert_eq!(
                prompt_addendum_to_prepend(&kind, addendum),
                None,
                "{kind:?} must not receive the implementation addendum",
            );
        }
        for kind in [
            ExecutionKind::ChoreImplementation,
            ExecutionKind::CiRemediation,
            ExecutionKind::ConflictResolution,
            ExecutionKind::InvestigationImplementation,
            ExecutionKind::ProductDesign,
            ExecutionKind::ProjectDesign,
            ExecutionKind::RevisionImplementation,
            ExecutionKind::TaskImplementation,
        ] {
            assert_eq!(
                prompt_addendum_to_prepend(&kind, addendum),
                addendum,
                "{kind:?} is an implementing kind and must keep the addendum",
            );
        }
        assert_eq!(
            prompt_addendum_to_prepend(&ExecutionKind::PrReview, None),
            None,
            "None stays None even for restricted kinds",
        );
    }

    /// A reviewer-kind spawn must not receive the effort addendum at any
    /// effort level. Medium/Large/Max still *resolve* an addendum (effort
    /// mapping is unchanged); it just must not be prepended. After the
    /// gate, the rendered prompt starts with the reviewer header.
    #[tokio::test]
    async fn pr_review_spawn_omits_effort_addendum_at_every_level() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = pr_review_execution();
        let pr_url = "https://github.com/org/repo/pull/42";

        for level in EffortLevel::ALL {
            let work_item = task_with_pr_and_effort("task-pr-1", pr_url, *level);
            let composed = compose_worker_spawn(
                &db,
                "review-1",
                &execution,
                &work_item,
                workspace.path(),
                None,
                WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
            )
            .await
            .unwrap();
            assert_bazel_caching_rule(&composed.prompt_text);

            match level {
                EffortLevel::Trivial | EffortLevel::Small => {
                    assert_eq!(
                        composed.spawn_config.prompt_addendum, None,
                        "{level:?}: trivial/small resolve no addendum",
                    );
                }
                EffortLevel::Medium | EffortLevel::Large | EffortLevel::Max => {
                    assert!(
                        composed.spawn_config.prompt_addendum.is_some(),
                        "{level:?}: effort resolution must still populate prompt_addendum",
                    );
                }
            }
            assert!(
                composed.prompt_text.starts_with("# PR review"),
                "{level:?}: reviewer prompt must start with the review header, got first line: {:?}",
                composed.prompt_text.lines().next(),
            );
            assert!(
                !prompt_carries_implementation_addendum(&composed.prompt_text),
                "{level:?}: reviewer prompt must not prepend the implementation addendum:\n{}",
                composed.prompt_text,
            );
            assert!(
                !composed.prompt_text.contains(MEDIUM_ADDENDUM),
                "{level:?}: reviewer prompt must not contain the medium addendum",
            );
            assert!(
                !composed.prompt_text.contains(LARGE_ADDENDUM_PREFIX),
                "{level:?}: reviewer prompt must not contain the large addendum",
            );
        }
    }

    /// An implementation worker at the same effort levels still receives
    /// the addendum — the gate is kind-keyed, not a deletion of the
    /// addendum itself.
    #[tokio::test]
    async fn implementation_spawn_still_prepends_effort_addendum() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = chore_execution();

        for (level, expected_prefix) in [
            (EffortLevel::Medium, MEDIUM_ADDENDUM),
            (EffortLevel::Large, LARGE_ADDENDUM_PREFIX),
            (EffortLevel::Max, LARGE_ADDENDUM_PREFIX),
        ] {
            let work_item = chore_with_effort("task-chore-1", level);
            let composed = compose_worker_spawn(
                &db,
                "worker-1",
                &execution,
                &work_item,
                workspace.path(),
                None,
                WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
            )
            .await
            .unwrap();
            assert_bazel_caching_rule(&composed.prompt_text);

            assert!(
                composed.spawn_config.prompt_addendum.is_some(),
                "{level:?}: implementation spawn must still resolve an addendum",
            );
            assert!(
                composed.prompt_text.starts_with(expected_prefix),
                "{level:?}: implementation prompt must start with the effort addendum, got first line: {:?}",
                composed.prompt_text.lines().next(),
            );
        }
    }

    /// Triage and answer-agent sit in the same non-editing bucket as
    /// reviewers. Even when the work-item row carries a medium/large
    /// effort (so resolution populates `prompt_addendum`), the prepend
    /// must not land.
    #[tokio::test]
    async fn triage_and_answer_agent_spawns_omit_effort_addendum() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let work_item = chore_with_effort("task-restricted-1", EffortLevel::Large);

        for (kind, worker_id, exec_id, work_item_id) in [
            (
                ExecutionKind::AutomationTriage,
                "worker-1",
                "exec_triage_addendum_01",
                "automation-missing",
            ),
            (
                ExecutionKind::AnswerAgent,
                "worker-1",
                "exec_answer_addendum_01",
                "comment-missing",
            ),
        ] {
            let execution = WorkExecution::builder()
                .id(exec_id)
                .work_item_id(work_item_id)
                .kind(kind.clone())
                .status(ExecutionStatus::Running)
                .repo_remote_url("git@github.com:org/repo.git")
                .workspace_path("/tmp/workspace")
                .created_at("2026-05-15T00:00:00Z")
                .build();
            let composed = compose_worker_spawn(
                &db,
                worker_id,
                &execution,
                &work_item,
                workspace.path(),
                None,
                WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
            )
            .await
            .unwrap();
            assert_bazel_caching_rule(&composed.prompt_text);

            assert!(
                composed.spawn_config.prompt_addendum.is_some(),
                "{kind:?}: resolution still populates the addendum from the row's large effort",
            );
            assert!(
                !prompt_carries_implementation_addendum(&composed.prompt_text),
                "{kind:?}: must not prepend the implementation addendum; first line: {:?}",
                composed.prompt_text.lines().next(),
            );
        }
    }

    /// A progression spawn renders the diagnosis packet and skips the
    /// bookmark-recovery block: the worker holds no checkout.
    #[tokio::test]
    async fn progression_spawn_uses_diagnosis_packet_and_skips_bookmark_instructions() {
        use crate::test_support::{create_test_chore_manual, create_test_product_named};
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let product = create_test_product_named(&db, "Progression prompt");
        let chore = create_test_chore_manual(&db, &product.id, "Lease failed");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&chore.id])
            .unwrap();
        assert!(
            db.bounce_dispatch_failed_to_backlog(&chore.id, "cube_workspace_lease_failed", "cube refused the lease")
                .unwrap()
        );
        let execution = WorkExecution::builder()
            .id("exec_prog_01")
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::Progression)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/repo.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build();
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
        assert_bazel_caching_rule(&composed.prompt_text);
        assert!(
            composed.prompt_text.contains("# Progression diagnosis"),
            "{}",
            composed.prompt_text
        );
        assert!(
            composed.prompt_text.contains("stuck: S1_dispatch_failure"),
            "{}",
            composed.prompt_text
        );
        assert!(composed.prompt_text.contains("## Verb catalogue"));
        assert!(
            !composed.prompt_text.contains("## Workspace state"),
            "progression holds no checkout, so bookmark-recovery instructions must not be prepended:\n{}",
            composed.prompt_text
        );
    }

    /// A `Product`-scoped execution picks up the product's
    /// `dispatch_preamble` but not its `default_model` / `default_driver` /
    /// `editorial_rules`, which stay scoped to Task/Chore executions.
    #[tokio::test]
    async fn product_scoped_execution_gets_preamble_but_not_default_model_or_driver() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let product = db
            .create_product(
                crate::work::CreateProductInput::builder()
                    .name("Widget Co")
                    .repo_remote_url("git@github.com:org/widget.git")
                    .build(),
            )
            .unwrap();
        let patch = crate::work::WorkItemPatch::builder()
            .default_model("sonnet")
            .default_driver("codex")
            .dispatch_preamble("house style: terse commit messages")
            .build();
        db.update_product(&product.id, patch, "human").unwrap();
        let product = db.get_product(&product.id).unwrap().expect("product exists");
        assert_eq!(product.default_model.as_deref(), Some("sonnet"));

        let execution = WorkExecution::builder()
            .id("exec_prod123_01")
            .work_item_id(product.id.clone())
            .kind(ExecutionKind::ProductDesign)
            .status(boss_protocol::ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/widget.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build();
        let work_item = WorkItem::Product(product);

        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert_bazel_caching_rule(&composed.prompt_text);

        assert!(
            composed.prompt_text.contains("house style: terse commit messages"),
            "product-scoped execution must still receive dispatch_preamble:\n{}",
            composed.prompt_text,
        );
        assert_ne!(
            composed.spawn_config.model, "sonnet",
            "product's default_model must not apply to a Product-scoped execution"
        );
        assert_ne!(
            composed.spawn_config.driver, "codex",
            "product's default_driver must not apply to a Product-scoped execution"
        );
    }

    fn conflict_resolution_execution(work_item_id: &str) -> WorkExecution {
        WorkExecution::builder()
            .id("exec_conflict_01")
            .work_item_id(work_item_id)
            .kind(ExecutionKind::ConflictResolution)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/repo.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build()
    }

    fn chore_with_driver(task_id: &str, driver: Option<&str>, product_id: &str) -> WorkItem {
        let mut task = Task::builder()
            .id(task_id)
            .product_id(product_id)
            .kind(TaskKind::Chore)
            .name("Resolve merge conflict")
            .description("Conflict-resolution chore.")
            .status(TaskStatus::Todo)
            .created_at("2026-05-15T00:00:00Z")
            .updated_at("2026-05-15T00:00:00Z")
            .autostart(false)
            .build();
        task.driver = driver.map(str::to_owned);
        WorkItem::Chore(task)
    }

    fn design_with_product(task_id: &str, product_id: &str) -> WorkItem {
        WorkItem::Task(
            Task::builder()
                .id(task_id)
                .product_id(product_id)
                .kind(TaskKind::Design)
                .name("Design a new feature")
                .description("Design task.")
                .status(TaskStatus::Todo)
                .created_at("2026-05-15T00:00:00Z")
                .updated_at("2026-05-15T00:00:00Z")
                .autostart(false)
                .build(),
        )
    }

    #[tokio::test]
    async fn design_with_grok_product_default_spawns_on_engine_default() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let product = db
            .create_product(
                crate::work::CreateProductInput::builder()
                    .name("Grok Product")
                    .repo_remote_url("git@github.com:org/grok-product.git")
                    .build(),
            )
            .unwrap();
        db.update_product(
            &product.id,
            crate::work::WorkItemPatch::builder().default_driver("grok").build(),
            "human",
        )
        .unwrap();
        let execution = WorkExecution::builder()
            .id("exec_design_grok_01")
            .work_item_id("task-design-grok")
            .kind(ExecutionKind::TaskImplementation)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/grok-product.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build();

        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &design_with_product("task-design-grok", &product.id),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .expect("grok product default must yield rather than wedge a design spawn");

        assert_eq!(composed.spawn_config.driver, crate::effort::ENGINE_DEFAULT_DRIVER);
    }

    /// A codex task pin must not hard-fail ConflictResolution spawn: the pin
    /// yields to the engine default (claude), which clears the capability gate.
    #[tokio::test]
    async fn conflict_resolution_with_codex_task_pin_spawns_on_claude() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = conflict_resolution_execution("task-conflict-1");
        let work_item = chore_with_driver("task-conflict-1", Some("codex"), "prod-1");

        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .expect("codex pin must yield, not fail the capability gate");

        assert_eq!(
            composed.spawn_config.driver, "claude",
            "ConflictResolution must spawn on claude when the codex pin fails the gate",
        );
    }

    /// Same yield via `products.default_driver = codex` — the documented way
    /// to run a whole product on a non-default driver.
    #[tokio::test]
    async fn conflict_resolution_with_codex_product_pin_spawns_on_claude() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let product = db
            .create_product(
                crate::work::CreateProductInput::builder()
                    .name("Codex Product")
                    .repo_remote_url("git@github.com:org/codex-product.git")
                    .build(),
            )
            .unwrap();
        db.update_product(
            &product.id,
            crate::work::WorkItemPatch::builder().default_driver("codex").build(),
            "human",
        )
        .unwrap();

        let execution = conflict_resolution_execution("task-conflict-prod");
        let work_item = chore_with_driver("task-conflict-prod", None, &product.id);

        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .expect("product codex pin must yield, not fail the capability gate");

        assert_eq!(
            composed.spawn_config.driver, "claude",
            "ConflictResolution must spawn on claude when the product codex pin fails the gate",
        );
    }

    /// CiRemediation shares the CommandOutcomeObservation gate with
    /// ConflictResolution — a codex pin must yield there too.
    #[tokio::test]
    async fn ci_remediation_with_codex_task_pin_spawns_on_claude() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let execution = WorkExecution::builder()
            .id("exec_ci_01")
            .work_item_id("task-ci-1")
            .kind(ExecutionKind::CiRemediation)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/repo.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build();
        let work_item = chore_with_driver("task-ci-1", Some("codex"), "prod-1");

        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .expect("codex pin must yield for CiRemediation");

        assert_eq!(composed.spawn_config.driver, "claude");
    }

    #[tokio::test]
    async fn review_guide_prompt_omits_jj_recovery_bookmark_instructions() {
        let workspace = TempDir::new().unwrap();
        let (_db_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_product(&db);
        let root = crate::test_support::create_active_chore(&db, &product, "Review changes");
        let packet = boss_pr_review_sources::SourcePacket {
            schema_version: 3,
            canonical_pr_url: "https://github.com/org/repo/pull/42".into(),
            pr_number: 42,
            title: "Review changes".into(),
            body: None,
            base_repository: "org/repo".into(),
            head_repository: "org/repo".into(),
            observed_base_sha: "base".into(),
            probe_base_sha: None,
            merge_base_sha: "merge-base".into(),
            head_sha: "head".into(),
            files: vec![],
            omissions: vec![],
        };
        let crate::work::PrSourceCapturePersistOutcome::Stored(capture) = db
            .persist_pr_review_guide_source_capture(&root, 1, crate::work::PrSourceCaptureTrigger::Creation, &packet)
            .unwrap()
        else {
            panic!("capture must persist")
        };
        let git_dir = workspace.path().join(".git").display().to_string();
        let metadata = boss_review_guide::PromptMetadata::builder()
            .pr_url(&packet.canonical_pr_url)
            .repository(&packet.base_repository)
            .pr_title(&packet.title)
            .base_sha(&packet.merge_base_sha)
            .head_sha(&packet.head_sha)
            .git_dir(&git_dir)
            .build();
        let template = boss_review_guide::render_prompt(&metadata);
        let execution = WorkExecution::builder()
            .id("exec_guide_01")
            .work_item_id(&capture.comparison_id)
            .kind(ExecutionKind::PrReviewGuide)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/repo.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build();
        let work_item = task_without_pr("cmp_missing");
        let composed = compose_worker_spawn(
            &db,
            "worker-1",
            &execution,
            &work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .expect("review-guide spawn must compose");
        assert_bazel_caching_rule(&composed.prompt_text);
        assert!(composed.prompt_text.starts_with(&template));
        // Review guides currently resolve to Codex; exercise the same final
        // normalization with Grok without changing the production model policy.
        let grok_prompt =
            super::prompt_with_boss_invocation(composed.prompt_text.clone(), "grok", &ExecutionKind::PrReviewGuide);
        assert!(!grok_prompt.contains(boss_engine_worker_bin::WORKER_BOSS_INVOCATION));
        assert!(grok_prompt.contains("boss propose"));
        assert!(
            composed
                .prompt_text
                .contains(boss_engine_worker_bin::WORKER_BOSS_INVOCATION)
        );
        assert!(
            !composed.prompt_text.contains("jj bookmark set"),
            "review-guide workers cannot run jj bookmark commands: {}",
            composed.prompt_text
        );
        assert!(
            !composed.prompt_text.contains("## Workspace state"),
            "{}",
            composed.prompt_text
        );
    }

    /// Unit coverage for the yield helper itself: a pin that clears the gate
    /// is preserved; one that does not is dropped.
    #[test]
    fn yield_pins_helper_drops_codex_for_conflict_resolution_keeps_it_for_chore() {
        let (task, product) = yield_pins_that_fail_capability_gate(
            "exec_x",
            &ExecutionKind::ConflictResolution,
            Some(&TaskKind::Chore),
            Some("codex"),
            Some("codex"),
            false,
        );
        assert_eq!(task, None);
        assert_eq!(product, None);

        let (task, product) = yield_pins_that_fail_capability_gate(
            "exec_y",
            &ExecutionKind::ChoreImplementation,
            Some(&TaskKind::Chore),
            Some("codex"),
            Some("grok"),
            false,
        );
        assert_eq!(task, Some("codex"));
        // Task pin is present, so product pin is left as-is for the resolver
        // (which will not consult it).
        assert_eq!(product, Some("grok"));
    }

    #[tokio::test]
    async fn restore_report_reaches_the_initial_prompt_only_when_recorded() {
        use boss_engine_recovery::execution_bookmark::RestoreReport;
        let workspace = TempDir::new().unwrap();
        let db = WorkDb::open(workspace.path().join("boss.db")).unwrap();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore_manual(&db, product.id, "Resume me");
        let execution = db
            .create_execution(
                crate::work::CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:org/repo.git")
                    .build(),
            )
            .unwrap();
        let item = WorkItem::Chore(chore);
        let compose = || async {
            compose_worker_spawn(
                &db,
                "worker-1",
                &execution,
                &item,
                workspace.path(),
                None,
                WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
            )
            .await
            .unwrap()
            .prompt_text
        };

        let without = compose().await;
        assert!(!without.contains("## EXECUTION BOOKMARK RECOVERY"), "{without}");

        db.record_execution_bookmark(&boss_engine_recovery::execution_bookmark::ExecutionBookmark {
            execution_id: execution.id.clone(),
            repo_path: workspace.path().to_path_buf(),
            host_id: "local".into(),
            base_commit: None,
            pr_head_before: None,
        })
        .unwrap();
        db.record_bookmark_recovery(&execution.id, "exec_prior", false).unwrap();

        for (conflicts, first_task) in [("", false), ("Commit abc:\nbase.txt\n", true)] {
            db.record_execution_restore_report(
                &execution.id,
                &RestoreReport::builder()
                    .pointer("boss-recovery/exec_prior + pr/99")
                    .commits("abc1234 Preserved work\n")
                    .base_sha("0123456789abcdef")
                    .conflicts(conflicts)
                    .pr_bound(true)
                    .build(),
            )
            .unwrap();
            let prompt = compose().await;
            assert_eq!(prompt.matches("## EXECUTION BOOKMARK RECOVERY").count(), 1, "{prompt}");
            assert!(!prompt.contains("positioned this lease normally"));
            assert!(prompt.contains("boss-recovery/exec_prior + pr/99"), "{prompt}");
            assert!(prompt.contains("0123456789abcdef"), "{prompt}");
            assert!(prompt.contains("abc1234 Preserved work"), "{prompt}");
            assert_eq!(prompt.contains("FIRST TASK"), first_task, "{prompt}");
        }
    }
}

mod repo_guidance_prompt_tests {
    //! The repo `BOSS.md` block as it appears in the composed worker prompt:
    //! which executions get it, where it sits relative to the product dispatch
    //! preamble, and that a source that has nothing to say changes nothing.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::repo_guidance::RepoGuidanceSource;
    use crate::test_support::{create_test_chore_manual, create_test_product_named};
    use async_trait::async_trait;
    use boss_protocol::{CoordinatorGuidanceState, CoordinatorGuidanceView, ExecutionKind, ExecutionStatus, Product};

    const SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";

    /// Always answers with one fixed state, counting how often it is asked.
    #[derive(Debug)]
    struct FixedSource {
        state: CoordinatorGuidanceState,
        reads: AtomicUsize,
    }

    impl FixedSource {
        fn new(state: CoordinatorGuidanceState) -> Arc<Self> {
            Arc::new(Self {
                state,
                reads: AtomicUsize::new(0),
            })
        }

        fn loaded(markdown: &str) -> Arc<Self> {
            Self::new(CoordinatorGuidanceState::Loaded {
                git_ref: SHA.to_owned(),
                bytes: markdown.len() as u64,
                markdown: markdown.to_owned(),
            })
        }
    }

    #[async_trait]
    impl RepoGuidanceSource for FixedSource {
        async fn read(&self, product: &Product) -> CoordinatorGuidanceView {
            self.reads.fetch_add(1, Ordering::SeqCst);
            CoordinatorGuidanceView::builder()
                .product_id(product.id.clone())
                .fetched_at("2026-11-10T00:00:00Z")
                .path(boss_protocol::REPO_BOSS_GUIDANCE_PATH)
                .product_name(product.name.clone())
                .state(self.state.clone())
                .owner_repo("acme/widget")
                .build()
        }
    }

    fn execution(kind: ExecutionKind, work_item_id: &str) -> WorkExecution {
        WorkExecution::builder()
            .id("exec_guidance_01")
            .work_item_id(work_item_id)
            .kind(kind)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:acme/widget.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-11-10T00:00:00Z")
            .build()
    }

    /// A chore under a product with the given dispatch preamble.
    fn chore_setup(db: &WorkDb, preamble: Option<&str>) -> (Product, WorkItem) {
        let product = create_test_product_named(db, "Widget");
        if let Some(preamble) = preamble {
            db.update_product(
                &product.id,
                crate::work::WorkItemPatch::builder()
                    .dispatch_preamble(preamble)
                    .build(),
                "human",
            )
            .unwrap();
        }
        let task = create_test_chore_manual(db, product.id.clone(), "Guidance chore");
        let item = db.get_work_item(&task.id).unwrap();
        (db.get_product(&product.id).unwrap().unwrap(), item)
    }

    async fn compose(
        db: &WorkDb,
        execution: &WorkExecution,
        item: &WorkItem,
        source: Option<Arc<FixedSource>>,
    ) -> String {
        // A fixed path: the workspace path is rendered into the prompt, and the
        // tests below compare whole prompts.
        compose_worker_spawn(
            db,
            "worker-1",
            execution,
            item,
            std::path::Path::new("/tmp/repo-guidance-workspace"),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .maybe_repo_guidance(source.map(|s| s as Arc<dyn RepoGuidanceSource>))
                .build(),
        )
        .await
        .unwrap()
        .prompt_text
    }

    #[tokio::test]
    async fn the_block_sits_between_the_dispatch_preamble_and_the_task_prompt() {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let (_product, item) = chore_setup(&db, Some("house style: terse commits"));
        let execution = execution(ExecutionKind::ChoreImplementation, item.primary_id());
        let source = FixedSource::loaded("- attach screenshots with `boss attach`\n");

        let prompt = compose(&db, &execution, &item, Some(source.clone())).await;

        let preamble_end = prompt.find("[/product-preamble]").expect("preamble kept");
        let open = prompt
            .find(&format!("[repo-boss-guidance repo=acme/widget sha={SHA}]"))
            .expect("block present");
        let rule = prompt.find("- attach screenshots with `boss attach`").unwrap();
        let close = prompt.find("[/repo-boss-guidance]").unwrap();
        let task = prompt.find("You are a reusable worker").expect("task prompt kept");
        assert!(prompt.starts_with("[product-preamble]\nhouse style: terse commits\n[/product-preamble]"));
        assert!(
            preamble_end < open && open < rule && rule < close && close < task,
            "order must be preamble, block, task:\n{prompt}"
        );
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn without_a_preamble_the_block_leads_the_prompt() {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let (_product, item) = chore_setup(&db, None);
        let execution = execution(ExecutionKind::ChoreImplementation, item.primary_id());
        let prompt = compose(&db, &execution, &item, Some(FixedSource::loaded("- a rule\n"))).await;
        assert!(prompt.starts_with("[repo-boss-guidance "), "{prompt}");
        assert!(!prompt.contains("[product-preamble]"));
    }

    #[tokio::test]
    async fn every_coding_kind_gets_the_block_and_the_others_never_read_the_file() {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let (_product, item) = chore_setup(&db, None);
        for (kind, expected) in [
            (ExecutionKind::ChoreImplementation, true),
            (ExecutionKind::TaskImplementation, true),
            (ExecutionKind::RevisionImplementation, true),
            (ExecutionKind::ConflictResolution, true),
            (ExecutionKind::CiRemediation, true),
            (ExecutionKind::InvestigationImplementation, false),
        ] {
            let source = FixedSource::loaded("- a rule\n");
            let prompt = compose(
                &db,
                &execution(kind.clone(), item.primary_id()),
                &item,
                Some(source.clone()),
            )
            .await;
            assert_eq!(prompt.contains("[repo-boss-guidance "), expected, "{kind}: {prompt}");
            assert_eq!(
                source.reads.load(Ordering::SeqCst),
                usize::from(expected),
                "{kind}: a kind that gets nothing must not cost a GitHub read"
            );
        }
    }

    #[tokio::test]
    async fn a_design_execution_does_not_get_the_block() {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let product = create_test_product_named(&db, "Widget");
        let item = WorkItem::Product(product.clone());
        let source = FixedSource::loaded("- a rule\n");
        let prompt = compose(
            &db,
            &execution(ExecutionKind::ProductDesign, &product.id),
            &item,
            Some(source.clone()),
        )
        .await;
        assert!(!prompt.contains("repo-boss-guidance"), "{prompt}");
        assert_eq!(source.reads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn no_source_composes_exactly_the_prompt_it_always_did() {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let (_product, item) = chore_setup(&db, Some("house style: terse commits"));
        let execution = execution(ExecutionKind::ChoreImplementation, item.primary_id());
        let with_none = compose(&db, &execution, &item, None).await;
        let missing_file = compose(
            &db,
            &execution,
            &item,
            Some(FixedSource::new(CoordinatorGuidanceState::Missing {
                git_ref: SHA.to_owned(),
            })),
        )
        .await;
        assert!(!with_none.contains("repo-boss-guidance"));
        assert_eq!(
            with_none, missing_file,
            "a repo without BOSS.md gets no block and no note"
        );
    }

    #[tokio::test]
    async fn a_failed_read_with_no_cache_still_composes_with_a_visible_note() {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let (_product, item) = chore_setup(&db, None);
        let execution = execution(ExecutionKind::ChoreImplementation, item.primary_id());
        let source = FixedSource::new(CoordinatorGuidanceState::Failed {
            reason: "could not reach GitHub".to_owned(),
        });
        let prompt = compose(&db, &execution, &item, Some(source)).await;
        assert!(prompt.contains("[repo-boss-guidance repo=acme/widget]"), "{prompt}");
        assert!(
            prompt.contains("could not be loaded (could not reach GitHub)"),
            "{prompt}"
        );
        assert!(
            prompt.contains("You are a reusable worker"),
            "dispatch must proceed: {prompt}"
        );
    }
}

#[cfg(test)]
mod progression_model_policy_tests {
    //! A progression run picks its model from its own policy (the driver's
    //! cheap standard tier), never from the stuck item's reasoning, kind,
    //! pin or effort.
    use super::super::{PoolModelTier, model_selection_inputs};
    use crate::effort::{ModelResolutionSource, SpawnConfig, SpawnResolutionInput, resolve_spawn_config_in};
    use boss_protocol::{EffortLevel, ExecutionKind, ReasoningMode, TaskKind};

    fn resolve(
        execution_kind: &ExecutionKind,
        driver: &str,
        kind: &TaskKind,
        reasoning: ReasoningMode,
        model_override: Option<&str>,
    ) -> SpawnConfig {
        let registry = crate::driver::DriverRegistry::default();
        let inputs = model_selection_inputs(execution_kind, None, model_override, Some(kind), Some(reasoning));
        let input = SpawnResolutionInput::builder()
            .effort_level(EffortLevel::Large)
            .task_driver(driver)
            .maybe_model_override(inputs.model_override)
            .maybe_pool_model_override(inputs.pool_model_tier)
            .maybe_kind(inputs.kind)
            .maybe_reasoning(inputs.reasoning)
            .build();
        resolve_spawn_config_in(&registry, &input).unwrap()
    }

    #[test]
    fn progression_on_an_investigation_item_resolves_to_the_cheap_tier_on_each_driver() {
        let registry = crate::driver::DriverRegistry::default();
        for slug in registry.slugs() {
            let menu = registry.get(slug).unwrap().descriptor().model_menu;
            let cheap = (menu.model_for_reasoning)(ReasoningMode::Standard);
            for kind in [TaskKind::Chore, TaskKind::Investigation, TaskKind::Design] {
                let cfg = resolve(
                    &ExecutionKind::Progression,
                    slug,
                    &kind,
                    ReasoningMode::Investigation,
                    None,
                );
                // Some drivers (agy) fold the effort level into the model slug as a
                // suffix of the same model; the tier is what must match.
                assert!(cfg.model.starts_with(cheap), "{slug} {kind:?}: {}", cfg.model);
                assert_eq!(cfg.model_source, ModelResolutionSource::PoolStandardTier);
                assert!(!boss_engine_effort::model_is_fable(&cfg.model));
            }
        }
        let claude = resolve(
            &ExecutionKind::Progression,
            "claude",
            &TaskKind::Chore,
            ReasoningMode::Investigation,
            None,
        );
        assert_eq!(claude.model, "sonnet");
    }

    #[test]
    fn progression_ignores_the_target_items_model_pin() {
        let cfg = resolve(
            &ExecutionKind::Progression,
            "claude",
            &TaskKind::Chore,
            ReasoningMode::Investigation,
            Some("fable"),
        );
        assert_eq!(cfg.model, "sonnet");
    }

    #[test]
    fn other_kinds_on_an_investigation_item_keep_their_model_policy() {
        for kind in [
            ExecutionKind::ChoreImplementation,
            ExecutionKind::RevisionImplementation,
        ] {
            let cfg = resolve(&kind, "claude", &TaskKind::Chore, ReasoningMode::Investigation, None);
            assert_eq!(cfg.model, "fable", "{kind:?}");
            let pinned = resolve(
                &kind,
                "claude",
                &TaskKind::Chore,
                ReasoningMode::Investigation,
                Some("opus"),
            );
            assert_eq!(pinned.model, "opus", "{kind:?}");
        }
        assert_eq!(
            model_selection_inputs(
                &ExecutionKind::ChoreImplementation,
                Some(PoolModelTier::Strong),
                None,
                None,
                None
            )
            .pool_model_tier,
            Some(PoolModelTier::Strong)
        );
    }
}

mod experiment_arm_tests {
    //! The experiment arms a caller hands `compose_worker_spawn` reach both the
    //! prompt (as a plain option) and `SpawnConfig` (as the set the dispatch
    //! site records), and the default is "nothing was running".

    use super::*;
    use crate::feature_flags::{BATCHED_SEARCH_EXPERIMENT, ExperimentArm, ExperimentArmSet};

    const RULE: &str = "**Batch independent tool calls.**";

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
        let opts = WorkerSpawnOpts::builder().review_signal_checks(|_| &[]);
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
            (EffortLevel::Small, "opus", "medium", "fable", "medium"),
            (EffortLevel::Medium, "opus", "high", "fable", "high"),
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
    }

    #[tokio::test]
    async fn treatment_changes_the_brief_and_is_recorded() {
        let workspace = tempfile::tempdir().unwrap();
        let composed = compose_with(Some(set(ExperimentArm::Treatment)), workspace.path()).await;
        assert_eq!(composed.prompt_text.matches(RULE).count(), 1);
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(r#"{"batched_search":"treatment"}"#)
        );
    }

    #[tokio::test]
    async fn control_and_stopped_keep_todays_brief_and_are_recorded() {
        let workspace = tempfile::tempdir().unwrap();
        let untreated = compose_with(None, workspace.path()).await;
        for (arm, recorded) in [
            (ExperimentArm::Control, r#"{"batched_search":"control"}"#),
            (ExperimentArm::Stopped, r#"{"batched_search":"stopped"}"#),
        ] {
            let composed = compose_with(Some(set(arm)), workspace.path()).await;
            assert_eq!(composed.prompt_text, untreated.prompt_text, "{arm:?}");
            assert_eq!(
                composed.spawn_config.experiment_arms.as_deref(),
                Some(recorded),
                "{arm:?}"
            );
        }
    }
}

mod delta_rereview_spawn_tests {
    //! Single-reviewer delta re-review spawn wiring: Light-tier Claude model
    //! resolution, experiment-arm recording, prior-round findings loaded from
    //! storage, delta-only scope + whole-PR duplication check, and direct
    //! `boss propose review-verdict` submission.

    use super::*;
    use crate::feature_flags::{DELTA_REREVIEW_EXPERIMENT, ExperimentArm, ExperimentArmSet};
    use crate::test_support::{create_test_product, insert_host_capability};
    use crate::work::{
        FakePrStateChecker, PrOpenState, PreMergeTargetFreshness, ReviewBatchCreateInput, ReviewBatchDispatch,
        ReviewVerdictObservation, SubmitWorkerProposalInput,
    };
    use boss_protocol::{
        CreateChoreInput, CreateRevisionInput, ProposalKind, ReviewBatchMemberRole, ReviewBatchPhase,
        ReviewClassification, ReviewLanguageBucket, ReviewProfile, ReviewReportProposalPayload,
        ReviewVerdictProposalPayload, WorkItemPatch,
    };
    use tempfile::TempDir;

    fn open_memory_db() -> WorkDb {
        WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap()
    }

    fn batch_classification() -> ReviewClassification {
        ReviewClassification::builder()
            .changed_files(vec!["tools/boss/engine/pr-review/src/brief.rs".to_owned()])
            .complexity_flags(vec![])
            .has_production_code(true)
            .metadata_missing(vec![])
            .production_languages(vec![ReviewLanguageBucket::Rust])
            .profile(ReviewProfile::Light)
            .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
            .additions(12)
            .deletions(3)
            .build()
    }

    #[tokio::test]
    async fn solo_delta_batch_renders_delta_brief_with_prior_findings_and_light_tier_config() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        insert_host_capability(&db, "local", "driver=claude", "auto");
        let product = create_test_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name("Delta re-review target")
                    .description("Implement feature X.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/spinyfin/mono/pull/3099";
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        // Seed round 1 (two-leaf + supervisor) so storage holds structured prior findings.
        let r1_input = ReviewBatchCreateInput::builder()
            .cycle_root_id(chore.id.clone())
            .base_sha("base-0")
            .classification(batch_classification())
            .phase(ReviewBatchPhase::PreMerge)
            .pr_number(3099)
            .pr_url(pr_url)
            .target_sha("sha-round-1")
            .build();
        let (r1_batch, r1_execs) = match db
            .create_pre_merge_review_batch(r1_input, "git@github.com:spinyfin/mono.git")
            .unwrap()
        {
            ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
            other => panic!("expected round 1 batch, got {other:?}"),
        };
        for exec in &r1_execs {
            let payload = ReviewReportProposalPayload {
                batch_id: r1_batch.id.clone(),
                target_sha: "sha-round-1".to_owned(),
                report: serde_json::json!({
                    "batch_id": r1_batch.id,
                    "pr_url": pr_url,
                    "target_sha": "sha-round-1",
                    "phase": "pre_merge",
                    "summary": "Found null deref.",
                    "coverage": {
                        "files_inspected": ["src/parser.rs"],
                        "files_omitted": [],
                        "limitations": [],
                    },
                    "findings": [{
                        "severity": "high",
                        "category": "correctness",
                        "confidence": "high",
                        "file": "src/parser.rs",
                        "location": "fn parse, ~L88",
                        "title": "Unchecked slice index on empty input",
                        "problem": "parse() indexes bytes[0] without checking len.",
                        "impact": "Panics on empty input.",
                        "suggested_fix": "Check bytes.is_empty() before indexing.",
                        "static_evidence": "Direct index bytes[0] in fn parse.",
                        "needs_runtime_verification": false,
                    }]
                }),
            };
            db.submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &exec.id,
                work_item_id: &chore.id,
                kind: ProposalKind::ReviewReport,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: &format!("r1-report-{}", exec.id),
            })
            .unwrap()
            .unwrap();
        }
        let sup_exec = db
            .review_batch_members(&r1_batch.id)
            .unwrap()
            .into_iter()
            .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
            .and_then(|m| m.execution_id)
            .expect("round 1 supervisor execution");
        let r1_verdict = ReviewVerdictProposalPayload {
            batch_id: r1_batch.id.clone(),
            verdict: serde_json::json!({
                "batch_id": r1_batch.id,
                "pr_url": pr_url,
                "target_sha": "sha-round-1",
                "phase": "pre_merge",
                "summary": "Round 1 flagged unchecked slice index.",
                "revision_warranted": true,
                "findings": [{
                    "id": "C1",
                    "severity": "high",
                    "category": "correctness",
                    "confidence": "high",
                    "file": "src/parser.rs",
                    "location": "fn parse, ~L88",
                    "title": "Unchecked slice index on empty input",
                    "detail": "parse() indexes bytes[0] without checking len.",
                    "sources": ["claude-1", "codex-1"]
                }],
                "rejected": [],
                "contradictions": []
            }),
        };
        let r1_prop = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &sup_exec,
                work_item_id: &chore.id,
                kind: ProposalKind::ReviewVerdict,
                payload_json: &serde_json::to_string(&r1_verdict).unwrap(),
                idempotency_key: "r1-verdict",
            })
            .unwrap()
            .unwrap();
        let inputs = db.review_verdict_comparison(&r1_prop.proposal.id).unwrap();
        let revision_id = db
            .apply_observed_review_verdict_proposal(
                &r1_prop.proposal.id,
                &FakePrStateChecker::always(PrOpenState::Open),
                ReviewVerdictObservation {
                    inputs,
                    freshness: Some(PreMergeTargetFreshness::Current),
                    deletions: Some(Vec::new()),
                },
            )
            .unwrap()
            .expect("round 1 minted revision");

        // Now create round 2 as a one-member delta batch.
        let r2_input = ReviewBatchCreateInput::builder()
            .cycle_root_id(chore.id.clone())
            .base_sha("base-0")
            .classification(batch_classification())
            .phase(ReviewBatchPhase::PreMerge)
            .pr_number(3099)
            .pr_url(pr_url)
            .target_sha("sha-round-2")
            .legacy_task_id(revision_id)
            .single_reviewer_light(true)
            .build();
        let (r2_batch, r2_execs) = match db
            .create_pre_merge_review_batch(r2_input, "git@github.com:spinyfin/mono.git")
            .unwrap()
        {
            ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
            other => panic!("expected round 2 solo batch, got {other:?}"),
        };
        assert!(r2_batch.single_reviewer);
        assert_eq!(r2_execs.len(), 1);

        let mut arms = ExperimentArmSet::new();
        arms.insert(DELTA_REREVIEW_EXPERIMENT, ExperimentArm::Treatment);
        let root_work_item = db.get_work_item(&chore.id).unwrap();
        let composed = compose_worker_spawn(
            &db,
            "review-1",
            &r2_execs[0],
            &root_work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .experiment_arms(arms)
                .delta_diff_source(ScriptedDeltaDiffSource::new("ahead\t0", None, None))
                .build(),
        )
        .await
        .unwrap();

        assert_eq!(composed.spawn_config.driver, "claude");
        assert_eq!(composed.spawn_config.model, "sonnet");
        assert_eq!(composed.spawn_config.effort_level, Some(EffortLevel::Medium));
        assert_eq!(composed.spawn_config.effort_value, Some("high"));
        assert_eq!(
            composed.spawn_config.experiment_arms.as_deref(),
            Some(r#"{"delta_rereview":"treatment"}"#)
        );

        let prompt = &composed.prompt_text;
        assert!(prompt.contains("**Trust Bazel's caching.**"));
        assert!(
            prompt.contains("# Delta PR re-review"),
            "must render delta brief:\n{prompt}"
        );
        assert!(
            prompt.contains("Unchecked slice index on empty input"),
            "must carry prior round finding from storage:\n{prompt}"
        );
        assert!(
            prompt.contains("sha-round-1") && prompt.contains("sha-round-2"),
            "must reference prior and target SHAs for delta diff:\n{prompt}"
        );
        assert!(
            prompt.contains("propose review-verdict"),
            "solo delta reviewer must submit via review-verdict:\n{prompt}"
        );
        assert!(
            !prompt.contains("propose review-report"),
            "solo delta reviewer must not instruct review-report:\n{prompt}"
        );
        assert!(
            !prompt.contains("Do not scope your review to a diff-only view"),
            "delta brief must replace the whole-PR re-review instruction:\n{prompt}"
        );
        assert!(
            prompt.contains("Whole-PR duplication check"),
            "delta brief must keep one explicit whole-PR duplication check:\n{prompt}"
        );
        assert!(
            !prompt.contains("delta_rereview"),
            "prompt must not leak internal experiment names:\n{prompt}"
        );
    }

    #[tokio::test]
    async fn standard_two_leaf_batch_still_renders_review_report_brief() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        insert_host_capability(&db, "local", "driver=claude", "auto");
        let product = create_test_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name("Control batch target")
                    .description("Implement feature Y.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/spinyfin/mono/pull/3100";
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(chore.id.clone())
                    .description("Address control review.")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let input = ReviewBatchCreateInput::builder()
            .cycle_root_id(chore.id.clone())
            .base_sha("base-0")
            .classification(batch_classification())
            .phase(ReviewBatchPhase::PreMerge)
            .pr_number(3100)
            .pr_url(pr_url)
            .target_sha("sha-control-r2")
            .legacy_task_id(revision.id)
            .build();
        let (_, execs) = match db
            .create_pre_merge_review_batch(input, "git@github.com:spinyfin/mono.git")
            .unwrap()
        {
            ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
            other => panic!("expected control batch, got {other:?}"),
        };
        let root_work_item = db.get_work_item(&chore.id).unwrap();
        let composed = compose_worker_spawn(
            &db,
            "review-1",
            &execs[0],
            &root_work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
        )
        .await
        .unwrap();
        assert!(composed.prompt_text.contains("propose review-report"));
        assert!(!composed.prompt_text.contains("# Delta PR re-review"));
    }

    #[derive(Debug)]
    struct ScriptedDeltaDiffSource {
        history_projection: &'static str,
        full_pr_diff: Option<String>,
        compare_diff: Option<String>,
        pr_diff_calls: std::sync::atomic::AtomicUsize,
        compare_diff_calls: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedDeltaDiffSource {
        fn new(
            history_projection: &'static str,
            full_pr_diff: Option<&str>,
            compare_diff: Option<&str>,
        ) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                history_projection,
                full_pr_diff: full_pr_diff.map(str::to_owned),
                compare_diff: compare_diff.map(str::to_owned),
                pr_diff_calls: std::sync::atomic::AtomicUsize::new(0),
                compare_diff_calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    #[async_trait::async_trait]
    impl DeltaDiffSource for ScriptedDeltaDiffSource {
        async fn fetch_delta_history(&self, _repo_slug: &str, _last_sha: &str, _target_sha: &str) -> DeltaHistory {
            classify_delta_history(self.history_projection)
        }

        async fn fetch_compare_diff(&self, _repo_slug: &str, _last_sha: &str, _target_sha: &str) -> Option<String> {
            self.compare_diff_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.compare_diff.clone()
        }

        async fn fetch_pr_diff(&self, _pr_url: &str) -> Option<String> {
            self.pr_diff_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.full_pr_diff.clone()
        }
    }

    /// Seed a solo round-2 delta review batch with `review_cycle = 1` and
    /// `last_reviewed_sha = "sha-round-1"`, ready for `compose_worker_spawn`.
    fn seed_solo_round2_execution(db: &WorkDb, pr_number: i64) -> (WorkItem, WorkExecution) {
        insert_host_capability(db, "local", "driver=claude", "auto");
        let product = create_test_product(db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name("Rebased delta target")
                    .description("Implement feature Z.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_number}");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.clone()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET review_cycle = 1, last_reviewed_sha = 'sha-round-1' WHERE id = ?1",
                [&chore.id],
            )
            .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(chore.id.clone())
                    .description("Address round 1 findings.")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let r2_input = ReviewBatchCreateInput::builder()
            .cycle_root_id(chore.id.clone())
            .base_sha("base-0")
            .classification(batch_classification())
            .phase(ReviewBatchPhase::PreMerge)
            .pr_number(pr_number)
            .pr_url(pr_url)
            .target_sha("sha-round-2")
            .legacy_task_id(revision.id)
            .single_reviewer_light(true)
            .build();
        let (_, mut execs) = match db
            .create_pre_merge_review_batch(r2_input, "git@github.com:spinyfin/mono.git")
            .unwrap()
        {
            ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
            other => panic!("expected solo batch, got {other:?}"),
        };
        (db.get_work_item(&chore.id).unwrap(), execs.remove(0))
    }

    #[tokio::test]
    async fn solo_delta_spawn_for_rebased_and_amended_heads_embeds_full_pr_diff_and_full_scope() {
        for (label, projection, pr_number) in [("rebased", "diverged\t0", 3101), ("amended", "behind\t0", 3102)] {
            let workspace = TempDir::new().unwrap();
            let db = open_memory_db();
            let (root_work_item, exec) = seed_solo_round2_execution(&db, pr_number);
            let source = ScriptedDeltaDiffSource::new(
                projection,
                Some("diff --git a/src/full.rs b/src/full.rs\n+full_pr_diff_marker();\n"),
                Some("diff --git a/src/old.rs b/src/old.rs\n+stale_compare_diff_marker();\n"),
            );
            let mut arms = ExperimentArmSet::new();
            arms.insert(DELTA_REREVIEW_EXPERIMENT, ExperimentArm::Treatment);
            let composed = compose_worker_spawn(
                &db,
                "review-1",
                &exec,
                &root_work_item,
                workspace.path(),
                None,
                WorkerSpawnOpts::builder()
                    .review_signal_checks(|_| &[])
                    .max_embed_diff_lines(500)
                    .experiment_arms(arms)
                    .delta_diff_source(source.clone())
                    .build(),
            )
            .await
            .unwrap();

            assert_eq!(
                source.pr_diff_calls.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{label}: must fetch full PR diff"
            );
            assert_eq!(
                source.compare_diff_calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{label}: must not fetch old-head compare diff"
            );
            let prompt = &composed.prompt_text;
            assert!(prompt.contains("+full_pr_diff_marker();"), "{label}:\n{prompt}");
            assert!(!prompt.contains("+stale_compare_diff_marker();"), "{label}:\n{prompt}");
            assert!(
                prompt.contains("## Full PR diff (history rewritten)"),
                "{label}:\n{prompt}"
            );
            assert!(
                prompt.contains("## Full-PR re-review scope (history rewritten)"),
                "{label}:\n{prompt}"
            );
            assert!(
                prompt.contains("out of scope: do not raise findings against upstream code"),
                "{label}:\n{prompt}"
            );
            for forbidden in [
                "review **only the delta**",
                "## Delta-only review scope",
                "Review only the delta",
                "scoped strictly to the delta",
                "## Delta review rubric",
            ] {
                assert!(
                    !prompt.contains(forbidden),
                    "{label}: rewritten prompt must not contain {forbidden:?}:\n{prompt}"
                );
            }
        }
    }

    #[tokio::test]
    async fn solo_delta_spawn_for_linear_head_embeds_compare_diff_and_delta_scope() {
        let workspace = TempDir::new().unwrap();
        let db = open_memory_db();
        let (root_work_item, exec) = seed_solo_round2_execution(&db, 3103);
        let source = ScriptedDeltaDiffSource::new(
            "ahead\t0",
            Some("diff --git a/src/full.rs b/src/full.rs\n+full_pr_diff_marker();\n"),
            Some("diff --git a/src/delta.rs b/src/delta.rs\n+linear_compare_diff_marker();\n"),
        );
        let composed = compose_worker_spawn(
            &db,
            "review-1",
            &exec,
            &root_work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .max_embed_diff_lines(500)
                .delta_diff_source(source.clone())
                .build(),
        )
        .await
        .unwrap();

        assert_eq!(source.compare_diff_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(source.pr_diff_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let prompt = &composed.prompt_text;
        assert!(prompt.contains("+linear_compare_diff_marker();"), "{prompt}");
        assert!(!prompt.contains("+full_pr_diff_marker();"), "{prompt}");
        assert!(prompt.contains("## Delta diff"), "{prompt}");
        assert!(prompt.contains("## Delta-only review scope"), "{prompt}");
    }

    #[tokio::test]
    async fn solo_delta_spawn_for_rewritten_head_handles_oversized_and_unfetchable_diffs() {
        for (label, diff, cap, pr_number) in [
            ("oversized", Some("line1\nline2\nline3\nline4\n"), 2u64, 3104),
            ("unfetchable", None, 500u64, 3105),
        ] {
            let workspace = TempDir::new().unwrap();
            let db = open_memory_db();
            let (root_work_item, exec) = seed_solo_round2_execution(&db, pr_number);
            let source = ScriptedDeltaDiffSource::new("diverged\t0", diff, Some("+never_used();\n"));
            let composed = compose_worker_spawn(
                &db,
                "review-1",
                &exec,
                &root_work_item,
                workspace.path(),
                None,
                WorkerSpawnOpts::builder()
                    .review_signal_checks(|_| &[])
                    .max_embed_diff_lines(cap)
                    .delta_diff_source(source.clone())
                    .build(),
            )
            .await
            .unwrap();

            let prompt = &composed.prompt_text;
            assert!(
                !prompt.contains("## Full PR diff (history rewritten)"),
                "{label}:\n{prompt}"
            );
            assert!(
                !prompt.contains("compare/sha-round-1...sha-round-2"),
                "{label}:\n{prompt}"
            );
            assert!(
                prompt.contains(&format!("gh pr diff {pr_number} --repo spinyfin/mono")),
                "{label}:\n{prompt}"
            );
            assert!(
                prompt.contains("## Full-PR re-review scope (history rewritten)"),
                "{label}:\n{prompt}"
            );
            assert!(!prompt.contains("## Delta-only review scope"), "{label}:\n{prompt}");
        }
    }
}

#[test]
fn delta_history_is_linear_only_for_an_ahead_range_with_no_base_merge() {
    assert_eq!(classify_delta_history("ahead\t0"), DeltaHistory::Linear);
    assert_eq!(classify_delta_history("identical\t0\n"), DeltaHistory::Linear);
}

#[test]
fn rebased_amended_merged_or_unreadable_history_is_rewritten() {
    // Rebase or amend: the last reviewed head is no longer an ancestor.
    assert_eq!(classify_delta_history("diverged\t0"), DeltaHistory::Rewritten);
    assert_eq!(classify_delta_history("behind\t0"), DeltaHistory::Rewritten);
    // Main merged into the branch: the range pulls in upstream changes.
    assert_eq!(classify_delta_history("ahead\t1"), DeltaHistory::Rewritten);
    // Anything that cannot be read fails closed.
    assert_eq!(classify_delta_history(""), DeltaHistory::Rewritten);
    assert_eq!(classify_delta_history("ahead"), DeltaHistory::Rewritten);
    assert_eq!(classify_delta_history("ahead\tmany"), DeltaHistory::Rewritten);
}
