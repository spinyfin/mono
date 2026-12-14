//! Main-red CI wait polling and duplicate-spawn suppression for `merge-poller`.
//!
//! - [`check_main_red_waits`] runs at the top of each merge-poller pass when
//!   active `ci_main_red_waits` exist (zero GitHub calls when nothing is
//!   waiting). When a later `main` build passes a waited-on check, waiting
//!   CI-fix revisions are automatically redispatched (clean workspace so they
//!   rebase onto the new green `main`), and parent PRs held without a spawned
//!   revision return to `in_review` for immediate re-evaluation in the same pass.
//! - [`try_defer_for_active_main_red`] runs in `ci_watch::on_ci_failure_detected`
//!   before budget/spawn: when every failing check on a PR is currently known-red
//!   on `main`, no new CI-fix revision is spawned and the PR is recorded as
//!   waiting the same way.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use boss_execution_contracts::ExecutionPublisher;
use boss_github::RequiredCheckFailure;
use boss_github::check_runs::{MainCheckStatus, MainCiProbe};

use crate::work::{PendingMergeCheck, WorkDb};

/// Poll `main`'s CI status for repositories that currently have waiting
/// main-red items, auto-redispatching waiting revisions and unblocking held
/// parent PRs as soon as a later `main` build passes the waited-on check.
pub async fn check_main_red_waits(work_db: &WorkDb, main_probe: &dyn MainCiProbe, publisher: &dyn ExecutionPublisher) {
    if !publisher.feature_flag_enabled(boss_feature_flags::CI_FIX_MAIN_RED_WAIT_FLAG) {
        return;
    }
    let active = match work_db.list_active_main_red_waits() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(?err, "merge poller: failed to list active main-red waits");
            return;
        }
    };
    if active.is_empty() {
        return;
    }

    let mut checks_by_repo: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for wait in &active {
        checks_by_repo
            .entry(wait.repo_slug.to_ascii_lowercase())
            .or_default()
            .insert(wait.check_name.clone());
    }

    let mut any_revision_redispatched = false;
    for (repo_slug, checks) in checks_by_repo {
        let snapshot =
            match tokio::time::timeout(Duration::from_secs(20), main_probe.fetch_main_checks(&repo_slug)).await {
                Ok(Ok(snapshot)) => snapshot,
                Ok(Err(err)) => {
                    tracing::warn!(
                        repo_slug = %repo_slug,
                        ?err,
                        "merge poller: failed to read main CI status; keeping main-red waits untouched",
                    );
                    continue;
                }
                Err(_) => {
                    tracing::warn!(
                        repo_slug = %repo_slug,
                        "merge poller: timed out reading main CI status; keeping main-red waits untouched",
                    );
                    continue;
                }
            };

        for check_name in checks {
            match snapshot.status_for_check(&check_name) {
                MainCheckStatus::Passing { commit_sha, build_url } => {
                    match work_db.resolve_main_red_waits_for_check(
                        &repo_slug,
                        &check_name,
                        &commit_sha,
                        build_url.as_deref(),
                    ) {
                        Ok(wakes) => {
                            for wake in wakes {
                                if let Some(ref rev_id) = wake.redispatched_revision_id {
                                    any_revision_redispatched = true;
                                    if !wake.product_id.is_empty() {
                                        publisher
                                            .publish_work_item_changed(
                                                &wake.product_id,
                                                rev_id,
                                                "main_ci_green_redispatch",
                                            )
                                            .await;
                                    }
                                }
                                if let Some(ref parent_id) = wake.unblocked_parent_id
                                    && !wake.product_id.is_empty()
                                {
                                    publisher
                                        .publish_work_item_changed(
                                            &wake.product_id,
                                            parent_id,
                                            "main_ci_green_unblocked",
                                        )
                                        .await;
                                }
                                if wake.redispatched_revision_id.is_some()
                                    && wake.wait.parent_work_item_id != wake.wait.work_item_id
                                    && !wake.product_id.is_empty()
                                {
                                    publisher
                                        .publish_work_item_changed(
                                            &wake.product_id,
                                            &wake.wait.parent_work_item_id,
                                            "main_ci_green_redispatch",
                                        )
                                        .await;
                                }
                            }
                            tracing::info!(
                                repo_slug = %repo_slug,
                                check = %check_name,
                                green_main_sha = %commit_sha,
                                "merge poller: main passed check; resumed waiting main-red items",
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                repo_slug = %repo_slug,
                                check = %check_name,
                                ?err,
                                "merge poller: failed to resolve main-red waits after main went green",
                            );
                        }
                    }
                }
                MainCheckStatus::Failing {
                    commit_sha, build_url, ..
                } => {
                    if let Err(err) = work_db.refresh_main_red_failing_build(
                        &repo_slug,
                        &check_name,
                        &commit_sha,
                        build_url.as_deref(),
                    ) {
                        tracing::debug!(
                            repo_slug = %repo_slug,
                            check = %check_name,
                            ?err,
                            "merge poller: failed to refresh failing main build url",
                        );
                    }
                }
                MainCheckStatus::Unobserved => {}
            }
        }
    }

    if any_revision_redispatched {
        publisher.kick_scheduler();
    }
}

/// While `main` is known-red for a check, suppress spawning new CI-fix
/// revisions for PRs whose only failing check(s) are currently known-red on
/// `main`, recording them as waiting the same way.
///
/// Returns `Some(changed)` when the PR was deferred as waiting on `main` (so
/// `on_ci_failure_detected` must not spawn a CI-fix revision), or `None` when
/// at least one failing check is NOT known-red on `main` (normal CI-fix flow
/// proceeds).
pub async fn try_defer_for_active_main_red(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    failures: &[RequiredCheckFailure],
) -> Option<bool> {
    if !publisher.feature_flag_enabled(boss_feature_flags::CI_FIX_MAIN_RED_WAIT_FLAG) || failures.is_empty() {
        return None;
    }
    let repo_slug = boss_github::pr_url::repo_from_pr_url(&candidate.pr_url)?.to_ascii_lowercase();

    let mut matched = None;
    for failure in failures {
        match work_db.active_main_red_for_check(&repo_slug, &failure.name) {
            Ok(Some(wait)) => {
                if matched.is_none() {
                    matched = Some(wait);
                }
            }
            Ok(None) => {
                // At least one failing check is not known-red on main: clear
                // any stale parent wait and allow normal CI-fix spawn.
                let _ = work_db.clear_main_red_waits_for_parent(&candidate.work_item_id, true);
                return None;
            }
            Err(err) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    repo_slug = %repo_slug,
                    check = %failure.name,
                    ?err,
                    "ci_watch: failed to look up active main-red wait; proceeding normally",
                );
                return None;
            }
        }
    }

    let wait = matched?;
    match work_db.record_parent_main_red_wait(
        &candidate.work_item_id,
        &repo_slug,
        &wait.check_name,
        &wait.failing_main_sha,
        wait.failing_main_build_url.as_deref(),
    ) {
        Ok(changed) => {
            if changed {
                publisher
                    .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "waiting_main_ci")
                    .await;
            }
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                check = %wait.check_name,
                failing_main_sha = %wait.failing_main_sha,
                "ci_watch: suppressed duplicate CI-fix spawn while main is red for check; recorded waiting state",
            );
            Some(changed)
        }
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "ci_watch: failed to record parent main-red wait; proceeding normally",
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use boss_github::check_runs::{LeafVerdict, MainCheckSnapshot, MainCiProbe, MainCommitCheckLeaf, MainCommitChecks};
    use boss_protocol::{
        BLOCKED_REASON_WAITING_MAIN_CI, CREATED_VIA_CI_FIX_PREFIX, CreateChoreInput, CreateExecutionInput,
        CreateProductInput, CreateRevisionInput, ExecutionKind, ExecutionStatus, MainRedClaim, TaskStatus,
    };

    use super::*;
    use crate::test_support::RecordingPublisher;
    use crate::work::{CiRemediationInsertInput, FakePrStateChecker, PrOpenState};
    use boss_github::CiProvider;
    use boss_observation_contracts::{
        OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState,
    };

    struct StubMainCiProbe {
        snapshot: std::sync::Mutex<Option<anyhow::Result<MainCheckSnapshot>>>,
    }

    impl StubMainCiProbe {
        fn ok(snapshot: MainCheckSnapshot) -> Self {
            Self {
                snapshot: std::sync::Mutex::new(Some(Ok(snapshot))),
            }
        }
        fn err(msg: &str) -> Self {
            Self {
                snapshot: std::sync::Mutex::new(Some(Err(anyhow::anyhow!("{msg}")))),
            }
        }
    }

    #[async_trait]
    impl MainCiProbe for StubMainCiProbe {
        async fn fetch_main_checks(&self, _repo_slug: &str) -> anyhow::Result<MainCheckSnapshot> {
            self.snapshot
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(anyhow::anyhow!("stub probe exhausted")))
        }
    }

    struct FlagAwarePublisher {
        inner: RecordingPublisher,
        enabled: AtomicBool,
        kicks: AtomicUsize,
    }

    impl FlagAwarePublisher {
        fn new(enabled: bool) -> Self {
            Self {
                inner: RecordingPublisher::default(),
                enabled: AtomicBool::new(enabled),
                kicks: AtomicUsize::new(0),
            }
        }
        fn scheduler_kicks(&self) -> usize {
            self.kicks.load(Ordering::Relaxed)
        }
    }

    fn task_row(db: &WorkDb, id: &str) -> boss_protocol::Task {
        match db.get_work_item(id).unwrap() {
            crate::work::WorkItem::Task(t) | crate::work::WorkItem::Chore(t) => t,
            other => panic!("expected task/chore, got {other:?}"),
        }
    }

    #[async_trait]
    impl ExecutionPublisher for FlagAwarePublisher {
        async fn publish(&self, execution_id: &str, work_item_id: &str, status: &str, reason: &str) {
            self.inner.publish(execution_id, work_item_id, status, reason).await;
        }
        async fn publish_work_item_changed(&self, product_id: &str, work_item_id: &str, reason: &str) {
            self.inner
                .publish_work_item_changed(product_id, work_item_id, reason)
                .await;
        }
        async fn publish_frontend_event_on_product(&self, product_id: &str, event: boss_protocol::FrontendEvent) {
            self.inner.publish_frontend_event_on_product(product_id, event).await;
        }
        fn kick_scheduler(&self) {
            self.kicks.fetch_add(1, Ordering::Relaxed);
            self.inner.kick_scheduler();
        }
        fn feature_flag_enabled(&self, flag: &str) -> bool {
            if flag == boss_feature_flags::CI_FIX_MAIN_RED_WAIT_FLAG {
                self.enabled.load(Ordering::Relaxed)
            } else {
                false
            }
        }
    }

    fn seed_waiting_revision(db: &WorkDb) -> (String, String, String) {
        let product = db
            .create_product(CreateProductInput {
                name: "Mono".into(),
                repo_remote_url: Some("https://github.com/spinyfin/mono.git".into()),
                ..Default::default()
            })
            .unwrap();
        let parent = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("PR 1")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/spinyfin/mono/pull/101";
        db.update_work_item(
            &parent.id,
            boss_protocol::WorkItemPatch {
                status: Some(TaskStatus::InReview.as_str().to_owned()),
                pr_url: Some(pr_url.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let attempt = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id.clone(),
                work_item_id: parent.id.clone(),
                pr_url: pr_url.to_owned(),
                pr_number: 101,
                head_branch: "boss/pr-101".to_owned(),
                head_sha_at_trigger: "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111".to_owned(),
                attempt_kind: "fix".to_owned(),
                consumes_budget: 1,
                failed_checks: r#"[{"name":"bazel-build-test","conclusion":"FAILURE"}]"#.to_owned(),
                failure_kind: "pr_branch_ci".to_owned(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let rev = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&parent.id)
                    .description("Fix bazel-build-test")
                    .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id))
                    .ci_fix(true)
                    .build(),
                &checker,
            )
            .unwrap();
        db.set_ci_remediation_revision_task_id(&attempt.id, &rev.id).unwrap();
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&rev.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .repo_remote_url("https://github.com/spinyfin/mono.git")
                    .pr_url(pr_url)
                    .build(),
            )
            .unwrap();
        db.record_main_red_wait(
            &exec.id,
            &MainRedClaim {
                main_commit: "98d12bff94ab1234567890abcdef1234567890ab".to_owned(),
                check_name: "bazel-build-test".to_owned(),
            },
            "spinyfin/mono",
            "98d12bff94ab1234567890abcdef1234567890ab",
            Some("https://buildkite.com/spinyfin/mono/builds/36089"),
            "Reproduces on unmodified main",
        )
        .unwrap();
        (product.id, parent.id, rev.id)
    }

    #[tokio::test]
    async fn main_green_auto_redispatches_waiting_revision_and_kicks_scheduler() {
        let db = WorkDb::open_in_memory().unwrap();
        let (_product_id, _parent_id, rev_id) = seed_waiting_revision(&db);
        let publisher = FlagAwarePublisher::new(true);
        let probe = StubMainCiProbe::ok(MainCheckSnapshot {
            default_branch: "main".to_owned(),
            commits: vec![MainCommitChecks {
                oid: "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222".to_owned(),
                checks: vec![MainCommitCheckLeaf {
                    name: "bazel-build-test".to_owned(),
                    verdict: LeafVerdict::Pass,
                    timestamp: Some("2026-12-14T02:00:00Z".to_owned()),
                    url: Some("https://buildkite.com/spinyfin/mono/builds/36120".to_owned()),
                }],
            }],
        });

        check_main_red_waits(&db, &probe, &publisher).await;

        let rev = task_row(&db, &rev_id);
        assert_eq!(rev.status, TaskStatus::Todo);
        assert_eq!(rev.blocked_reason, None);
        assert!(rev.autostart);
        let latest = db.latest_execution_for_work_item(&rev_id).unwrap().unwrap();
        assert_eq!(latest.status, ExecutionStatus::Ready);
        assert_eq!(publisher.scheduler_kicks(), 1);
    }

    #[tokio::test]
    async fn unreadable_main_ci_does_not_falsely_redispatch() {
        let db = WorkDb::open_in_memory().unwrap();
        let (_product_id, _parent_id, rev_id) = seed_waiting_revision(&db);
        let publisher = FlagAwarePublisher::new(true);
        let probe = StubMainCiProbe::err("GitHub 503");

        check_main_red_waits(&db, &probe, &publisher).await;

        let rev = task_row(&db, &rev_id);
        assert_eq!(rev.status, TaskStatus::Blocked);
        assert_eq!(rev.blocked_reason.as_deref(), Some(BLOCKED_REASON_WAITING_MAIN_CI));
        assert_eq!(publisher.scheduler_kicks(), 0);
    }

    #[tokio::test]
    async fn new_failure_on_same_red_check_does_not_spawn_ci_fix_and_records_waiting() {
        let db = WorkDb::open_in_memory().unwrap();
        let (product_id, _parent1_id, _rev1_id) = seed_waiting_revision(&db);

        // Second unrelated PR fails the same red check.
        let pr2_task = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product_id)
                    .name("PR 2")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr2_url = "https://github.com/spinyfin/mono/pull/202";
        db.update_work_item(
            &pr2_task.id,
            boss_protocol::WorkItemPatch {
                status: Some(TaskStatus::InReview.as_str().to_owned()),
                pr_url: Some(pr2_url.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let candidate = PendingMergeCheck {
            work_item_id: pr2_task.id.clone(),
            product_id: product_id.clone(),
            pr_url: pr2_url.to_owned(),
        };
        let failures = vec![
            RequiredCheckFailure::builder()
                .name("bazel-build-test")
                .conclusion("FAILURE")
                .target_url("https://buildkite.com/spinyfin/mono/builds/36095")
                .provider(CiProvider::Buildkite)
                .build(),
        ];
        let probe = PrLifecycleProbe::builder()
            .url(pr2_url)
            .state(PrLifecycleState::Open(OpenPrStatus {
                mergeability: OpenPrMergeability::Clean,
                ci: OpenPrCiStatus::Failing {
                    failures: failures.clone(),
                },
            }))
            .head_ref_name("boss/pr-202")
            .head_ref_oid("cccc3333cccc3333cccc3333cccc3333cccc3333")
            .base_ref_name("main")
            .base_ref_oid("98d12bff94ab1234567890abcdef1234567890ab")
            .labels(vec![])
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .raw_merge_state_status("UNSTABLE")
            .build();
        let publisher = FlagAwarePublisher::new(true);
        let checker = FakePrStateChecker::always(PrOpenState::Open);

        let changed =
            crate::ci_watch::on_ci_failure_detected(&db, &publisher, &checker, &candidate, &probe, &failures).await;
        assert!(changed);

        // No CI-fix revision spawned, zero budget spent, recorded as waiting on main.
        assert!(db.in_flight_ci_fix_revision(&pr2_task.id).unwrap().is_none());
        assert_eq!(db.get_ci_attempts_used(&pr2_task.id).unwrap(), 0);
        let pr2_after = task_row(&db, &pr2_task.id);
        assert_eq!(pr2_after.status, TaskStatus::Blocked);
        assert_eq!(
            pr2_after.blocked_reason.as_deref(),
            Some(BLOCKED_REASON_WAITING_MAIN_CI)
        );
        assert_eq!(pr2_after.blocked_detail.as_deref(), Some("main red: bazel-build-test"));
    }

    #[tokio::test]
    async fn pr_with_additional_non_main_red_failure_still_spawns_ci_fix() {
        let db = WorkDb::open_in_memory().unwrap();
        let (product_id, _parent1_id, _rev1_id) = seed_waiting_revision(&db);
        let pr2_task = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product_id)
                    .name("PR with real failure")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr2_url = "https://github.com/spinyfin/mono/pull/203";
        db.update_work_item(
            &pr2_task.id,
            boss_protocol::WorkItemPatch {
                status: Some(TaskStatus::InReview.as_str().to_owned()),
                pr_url: Some(pr2_url.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let candidate = PendingMergeCheck {
            work_item_id: pr2_task.id.clone(),
            product_id: product_id.clone(),
            pr_url: pr2_url.to_owned(),
        };
        let failures = vec![
            RequiredCheckFailure::builder()
                .name("bazel-build-test")
                .conclusion("FAILURE")
                .target_url("")
                .provider(CiProvider::Buildkite)
                .build(),
            RequiredCheckFailure::builder()
                .name("clippy")
                .conclusion("FAILURE")
                .target_url("")
                .provider(CiProvider::Buildkite)
                .build(),
        ];
        let publisher = FlagAwarePublisher::new(true);
        assert!(
            try_defer_for_active_main_red(&db, &publisher, &candidate, &failures)
                .await
                .is_none()
        );
    }
}
