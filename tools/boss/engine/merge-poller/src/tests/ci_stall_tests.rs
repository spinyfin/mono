use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use boss_execution_contracts::ExecutionPublisher;
use boss_feature_flags::CI_STALL_DETECTION_FLAG;
use boss_github::LeafVerdict;
use boss_observation_contracts::ci_observations::{CheckRole, CiCheck, CiChecks, CiCompleteness};
use boss_protocol::{CiFailureClassification, FrontendEvent};

use super::*;
use crate::ci_stall::{
    CI_STALL_ENGINE_ALONE_AFTER, CI_STALL_ESCALATION_ALLOWED_AFTER, CI_STALL_MIN_WAITING_PRS, CI_STALL_THRESHOLD,
    CiStallConfig, CiStallDetector, CiStallTransition,
};

fn ci_check(
    name: &str,
    verdict: LeafVerdict,
    status: &str,
    required: bool,
    role: CheckRole,
    details_url: Option<&str>,
) -> CiCheck {
    CiCheck::builder()
        .name(name)
        .verdict(verdict)
        .required(required)
        .role(role)
        .status(status)
        .maybe_details_url(details_url.map(str::to_owned))
        .build()
}

fn open_probe(url: &str, head_sha: &str, checks: Vec<CiCheck>, ci_status: OpenPrCiStatus) -> PrLifecycleProbe {
    let completeness = if checks.is_empty() {
        CiCompleteness::Missing
    } else {
        CiCompleteness::Complete
    };
    PrLifecycleProbe::builder()
        .url(url)
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: ci_status.clone(),
        }))
        .head_ref_oid(head_sha)
        .base_ref_oid("base-1")
        .head_ref_name("feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .ci_checks(CiChecks {
            checks,
            completeness,
            required_status: ci_status,
        })
        .build()
}

fn waiting_pr(url: &str, status: &str, details_url: &str) -> PrLifecycleProbe {
    open_probe(
        url,
        "sha-1",
        vec![ci_check(
            "buildkite/mono/bazel-build-test",
            LeafVerdict::InFlight,
            status,
            true,
            CheckRole::Ci,
            Some(details_url),
        )],
        OpenPrCiStatus::InFlight,
    )
}

fn clean_pr(url: &str) -> PrLifecycleProbe {
    open_probe(
        url,
        "sha-1",
        vec![ci_check(
            "buildkite/mono/bazel-build-test",
            LeafVerdict::Pass,
            "COMPLETED",
            true,
            CheckRole::Ci,
            Some("https://buildkite.com/spinyfin/mono/builds/1#job-1"),
        )],
        OpenPrCiStatus::Clean,
    )
}

fn merged_probe(url: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(url)
        .state(PrLifecycleState::Merged)
        .head_ref_oid("sha-1")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build()
}

fn closed_probe(url: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(url)
        .state(PrLifecycleState::ClosedUnmerged)
        .head_ref_oid("sha-1")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build()
}

fn pr_map(probes: impl IntoIterator<Item = PrLifecycleProbe>) -> HashMap<String, Result<PrLifecycleProbe, String>> {
    probes.into_iter().map(|p| (p.url.clone(), Ok(p))).collect()
}

fn auto_retry_row(
    pr_url: &str,
    decision: &str,
    retry_job_id: Option<&str>,
    created_at: i64,
) -> CiFailureClassification {
    CiFailureClassification::builder()
        .id(format!("cls_{pr_url}_{decision}"))
        .work_item_id("wi_1")
        .pr_url(pr_url)
        .head_sha("sha-1")
        .check_name("buildkite/mono/bazel-build-test")
        .job_id("job-orig")
        .verdict("infra")
        .decision(decision)
        .maybe_retry_job_id(retry_job_id.map(str::to_owned))
        .created_at(created_at.to_string())
        .build()
}

#[test]
fn default_config_holds_named_section_13_thresholds_in_one_place() {
    let cfg = CiStallConfig::default();
    assert_eq!(cfg.min_waiting_prs, CI_STALL_MIN_WAITING_PRS);
    assert_eq!(cfg.min_waiting_prs, 3);
    assert_eq!(cfg.stall_threshold, CI_STALL_THRESHOLD);
    assert_eq!(cfg.stall_threshold, Duration::from_secs(30 * 60));
    assert_eq!(cfg.escalation_allowed_after, CI_STALL_ESCALATION_ALLOWED_AFTER);
    assert_eq!(cfg.escalation_allowed_after, Duration::from_secs(45 * 60));
    assert_eq!(cfg.engine_alone_escalation_after, CI_STALL_ENGINE_ALONE_AFTER);
    assert_eq!(cfg.engine_alone_escalation_after, Duration::from_secs(90 * 60));
}

#[test]
fn three_pr_floor_blocks_stall_until_three_prs_have_waited_full_threshold() {
    let mut detector = CiStallDetector::default();
    let pr1 = "https://github.com/spinyfin/mono/pull/101";
    let pr2 = "https://github.com/spinyfin/mono/pull/102";
    let pr3 = "https://github.com/spinyfin/mono/pull/103";

    let t0 = 1_796_590_000;
    // Two waiting PRs never stall, even after an hour.
    let two = pr_map([
        waiting_pr(pr1, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/1#j1"),
        waiting_pr(pr2, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/2#j2"),
    ]);
    assert!(detector.observe(&two, &[], t0).active.is_none());
    assert!(detector.observe(&two, &[], t0 + 3600).active.is_none());

    // A third PR joins at t0 + 3600: floor is reached now, so the 30-min clock starts here.
    let t_join = t0 + 3600;
    let three = pr_map([
        waiting_pr(pr1, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/1#j1"),
        waiting_pr(pr2, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/2#j2"),
        waiting_pr(pr3, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/3#j3"),
    ]);
    assert!(detector.observe(&three, &[], t_join).active.is_none());
    assert!(detector.observe(&three, &[], t_join + 1799).active.is_none());

    let step = detector.observe(&three, &[], t_join + 1800);
    let stall = step.active.expect("stall opens at 30 minutes");
    assert_eq!(stall.waiting_prs, 3);
    assert_eq!(stall.since_epoch_s, t_join);
    assert_eq!(stall.last_seen_epoch_s, t_join + 1800);
    assert_eq!(
        step.transition,
        Some(CiStallTransition::Opened {
            waiting_prs: 3,
            since_epoch_s: t_join,
        })
    );

    // Subsequent unchanged pass keeps the stall active without emitting another Opened transition.
    let next = detector.observe(&three, &[], t_join + 1860);
    assert_eq!(next.transition, None);
    let still = next.active.expect("stall stays active");
    assert_eq!(still.since_epoch_s, t_join);
    assert_eq!(still.last_seen_epoch_s, t_join + 1860);
}

#[test]
fn new_pr_joining_during_outage_does_not_suppress_stall_for_existing_prs() {
    let mut detector = CiStallDetector::default();
    let pr1 = "https://github.com/spinyfin/mono/pull/201";
    let pr2 = "https://github.com/spinyfin/mono/pull/202";
    let pr3 = "https://github.com/spinyfin/mono/pull/203";
    let pr4 = "https://github.com/spinyfin/mono/pull/204";

    let t0 = 1_796_590_000;
    let three = pr_map([
        waiting_pr(pr1, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/1#j1"),
        waiting_pr(pr2, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/2#j2"),
        waiting_pr(pr3, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/3#j3"),
    ]);
    assert!(detector.observe(&three, &[], t0).active.is_none());

    // A 4th PR opens and queues at t0 + 15m while the first three have not moved.
    let four = pr_map([
        waiting_pr(pr1, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/1#j1"),
        waiting_pr(pr2, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/2#j2"),
        waiting_pr(pr3, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/3#j3"),
        waiting_pr(pr4, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/4#j4"),
    ]);
    assert!(detector.observe(&four, &[], t0 + 900).active.is_none());

    // At t0 + 30m, three PRs have still not moved for 30m so the stall fires and reports all 4 waiting PRs.
    let step = detector.observe(&four, &[], t0 + 1800);
    let stall = step.active.expect("stall must not be masked by newly queued PRs");
    assert_eq!(stall.waiting_prs, 4);
    assert_eq!(stall.since_epoch_s, t0);
}

#[test]
fn person_gated_optional_and_queue_checks_are_excluded_from_waiting_and_movement() {
    let mut detector = CiStallDetector::default();
    let pr1 = "https://github.com/linkedin-eng/app/pull/1";
    let pr2 = "https://github.com/linkedin-eng/app/pull/2";
    let pr3 = "https://github.com/linkedin-eng/app/pull/3";
    let pr4 = "https://github.com/linkedin-eng/app/pull/4";
    let pr5 = "https://github.com/linkedin-eng/app/pull/5";

    let t0 = 1_796_590_000;
    // Only pr1 and pr2 have required CI checks pending.
    // pr3 waits only on `Owner Approval` (person-gated Review role).
    // pr4 waits only on an optional CI check.
    // pr5 waits only on Trunk's MergeQueue bookkeeping check.
    let probes = pr_map([
        waiting_pr(pr1, "IN_PROGRESS", "https://ci.example/1"),
        waiting_pr(pr2, "IN_PROGRESS", "https://ci.example/2"),
        open_probe(
            pr3,
            "sha-1",
            vec![
                ci_check(
                    "Owner Approval",
                    LeafVerdict::InFlight,
                    "PENDING",
                    true,
                    CheckRole::Review,
                    None,
                ),
                ci_check("ci/build", LeafVerdict::Pass, "COMPLETED", true, CheckRole::Ci, None),
            ],
            OpenPrCiStatus::Clean,
        ),
        open_probe(
            pr4,
            "sha-1",
            vec![
                ci_check(
                    "ci/optional-docs",
                    LeafVerdict::InFlight,
                    "QUEUED",
                    false,
                    CheckRole::Ci,
                    None,
                ),
                ci_check("ci/build", LeafVerdict::Pass, "COMPLETED", true, CheckRole::Ci, None),
            ],
            OpenPrCiStatus::Clean,
        ),
        open_probe(
            pr5,
            "sha-1",
            vec![
                ci_check(
                    "Trunk Merge Queue (main)",
                    LeafVerdict::InFlight,
                    "IN_PROGRESS",
                    true,
                    CheckRole::MergeQueue,
                    None,
                ),
                ci_check("ci/build", LeafVerdict::Pass, "COMPLETED", true, CheckRole::Ci, None),
            ],
            OpenPrCiStatus::Clean,
        ),
    ]);
    let s1 = detector.observe(&probes, &[], t0);
    assert_eq!(s1.waiting_prs, 2);
    assert!(s1.active.is_none());
    let s2 = detector.observe(&probes, &[], t0 + 3600);
    assert_eq!(s2.waiting_prs, 2);
    assert!(
        s2.active.is_none(),
        "person-gated/optional/queue checks must never trigger CI stall"
    );

    // Even when a PR has BOTH `Owner Approval` and a stuck required CI check,
    // a human approving `Owner Approval` must NOT reset the CI stall clock.
    let mut detector2 = CiStallDetector::default();
    let pr3_before = open_probe(
        pr3,
        "sha-1",
        vec![
            ci_check(
                "Owner Approval",
                LeafVerdict::InFlight,
                "PENDING",
                true,
                CheckRole::Review,
                None,
            ),
            ci_check(
                "ci/build",
                LeafVerdict::InFlight,
                "QUEUED",
                true,
                CheckRole::Ci,
                Some("https://ci.example/3"),
            ),
        ],
        OpenPrCiStatus::InFlight,
    );
    let pr3_after_human_approval = open_probe(
        pr3,
        "sha-1",
        vec![
            ci_check(
                "Owner Approval",
                LeafVerdict::Pass,
                "COMPLETED",
                true,
                CheckRole::Review,
                None,
            ),
            ci_check(
                "ci/build",
                LeafVerdict::InFlight,
                "QUEUED",
                true,
                CheckRole::Ci,
                Some("https://ci.example/3"),
            ),
        ],
        OpenPrCiStatus::InFlight,
    );
    let before = pr_map([
        waiting_pr(pr1, "QUEUED", "https://ci.example/1"),
        waiting_pr(pr2, "QUEUED", "https://ci.example/2"),
        pr3_before,
    ]);
    assert!(detector2.observe(&before, &[], t0).active.is_none());
    let after = pr_map([
        waiting_pr(pr1, "QUEUED", "https://ci.example/1"),
        waiting_pr(pr2, "QUEUED", "https://ci.example/2"),
        pr3_after_human_approval,
    ]);
    let stalled = detector2.observe(&after, &[], t0 + 1800);
    assert!(
        stalled.active.is_some(),
        "approving person-gated Owner Approval must not mask a stalled CI check"
    );
}

#[test]
fn any_check_or_job_movement_resets_clock_and_clears_stall() {
    let pr1 = "https://github.com/spinyfin/mono/pull/301";
    let pr2 = "https://github.com/spinyfin/mono/pull/302";
    let pr3 = "https://github.com/spinyfin/mono/pull/303";
    let pr4 = "https://github.com/spinyfin/mono/pull/304";
    let t0 = 1_796_590_000;

    // 1. Status transition QUEUED -> IN_PROGRESS clears active stall and resets clock.
    let mut detector = CiStallDetector::default();
    let queued = pr_map([
        waiting_pr(pr1, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/1#j1"),
        waiting_pr(pr2, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/2#j2"),
        waiting_pr(pr3, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/3#j3"),
    ]);
    detector.observe(&queued, &[], t0);
    assert!(detector.observe(&queued, &[], t0 + 1800).active.is_some());

    let progressed = pr_map([
        waiting_pr(pr1, "IN_PROGRESS", "https://buildkite.com/spinyfin/mono/builds/1#j1"),
        waiting_pr(pr2, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/2#j2"),
        waiting_pr(pr3, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/3#j3"),
    ]);
    let cleared = detector.observe(&progressed, &[], t0 + 1860);
    assert!(cleared.active.is_none());
    assert_eq!(
        cleared.transition,
        Some(CiStallTransition::Cleared {
            waiting_prs: 3,
            since_epoch_s: t0,
            cleared_at_epoch_s: t0 + 1860,
        })
    );
    // Must wait another full 30 minutes from t0 + 1860 before re-opening.
    assert!(detector.observe(&progressed, &[], t0 + 1860 + 1799).active.is_none());
    let reopened = detector.observe(&progressed, &[], t0 + 1860 + 1800);
    assert_eq!(reopened.active.as_ref().unwrap().since_epoch_s, t0 + 1860);

    // 2. Job URL change (new job id while status stays PENDING) clears stall.
    let new_job_url = pr_map([
        waiting_pr(
            pr1,
            "IN_PROGRESS",
            "https://buildkite.com/spinyfin/mono/builds/1#j1-retry",
        ),
        waiting_pr(pr2, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/2#j2"),
        waiting_pr(pr3, "QUEUED", "https://buildkite.com/spinyfin/mono/builds/3#j3"),
    ]);
    assert!(detector.observe(&new_job_url, &[], t0 + 3720).active.is_none());

    // 3. One of four waiting PRs completing all checks clears stall, whereas closing one unmerged does not.
    let mut detector4 = CiStallDetector::default();
    let four = pr_map([
        waiting_pr(pr1, "QUEUED", "https://ci.example/1"),
        waiting_pr(pr2, "QUEUED", "https://ci.example/2"),
        waiting_pr(pr3, "QUEUED", "https://ci.example/3"),
        waiting_pr(pr4, "QUEUED", "https://ci.example/4"),
    ]);
    detector4.observe(&four, &[], t0);
    assert!(detector4.observe(&four, &[], t0 + 1800).active.is_some());

    // Human closes pr4 unmerged: 3 stuck PRs remain -> stall stays active.
    let after_close = pr_map([
        waiting_pr(pr1, "QUEUED", "https://ci.example/1"),
        waiting_pr(pr2, "QUEUED", "https://ci.example/2"),
        waiting_pr(pr3, "QUEUED", "https://ci.example/3"),
        closed_probe(pr4),
    ]);
    let still_stalled = detector4.observe(&after_close, &[], t0 + 1860);
    assert_eq!(still_stalled.active.as_ref().map(|s| s.waiting_prs), Some(3));

    // pr3 finishes its check -> CI moved -> clears stall.
    let after_pass = pr_map([
        waiting_pr(pr1, "QUEUED", "https://ci.example/1"),
        waiting_pr(pr2, "QUEUED", "https://ci.example/2"),
        clean_pr(pr3),
    ]);
    assert!(detector4.observe(&after_pass, &[], t0 + 1920).active.is_none());

    // 4. A waiting PR merging clears an active stall (checks passed to permit merge).
    let mut detector_merge = CiStallDetector::default();
    detector_merge.observe(&four, &[], t0);
    assert!(detector_merge.observe(&four, &[], t0 + 1800).active.is_some());
    let after_merge = pr_map([
        waiting_pr(pr1, "QUEUED", "https://ci.example/1"),
        waiting_pr(pr2, "QUEUED", "https://ci.example/2"),
        waiting_pr(pr3, "QUEUED", "https://ci.example/3"),
        merged_probe(pr4),
    ]);
    assert!(detector_merge.observe(&after_merge, &[], t0 + 1860).active.is_none());
}

#[test]
fn automatic_retries_defer_and_reset_stall_until_post_retry_threshold_elapses() {
    let mut detector = CiStallDetector::default();
    let pr1 = "https://github.com/spinyfin/mono/pull/401";
    let pr2 = "https://github.com/spinyfin/mono/pull/402";
    let pr3 = "https://github.com/spinyfin/mono/pull/403";
    let t0 = 1_796_590_000;

    let three = pr_map([
        waiting_pr(pr1, "PENDING", "https://buildkite.com/spinyfin/mono/builds/1#j1"),
        waiting_pr(pr2, "PENDING", "https://buildkite.com/spinyfin/mono/builds/2#j2"),
        waiting_pr(pr3, "PENDING", "https://buildkite.com/spinyfin/mono/builds/3#j3"),
    ]);
    detector.observe(&three, &[], t0);

    // At t0 + 25m, an automatic infra retry is in flight (`pending_retry`) on pr1 -> resets clock.
    let pending_retry = [auto_retry_row(pr1, "pending_retry", None, t0 + 1500)];
    assert!(detector.observe(&three, &pending_retry, t0 + 1500).active.is_none());
    assert!(detector.observe(&three, &pending_retry, t0 + 3600).active.is_none());

    // At t0 + 3660, the automatic retry finishes triggering (`retried` with `retry_job_id`).
    let retried_at = t0 + 3660;
    let retried = [auto_retry_row(pr1, "retried", Some("job-retry-1"), retried_at)];
    assert!(detector.observe(&three, &retried, retried_at).active.is_none());
    assert!(detector.observe(&three, &retried, retried_at + 1799).active.is_none());

    // After 30 minutes with no movement AFTER the automatic retry, the stall fires.
    let stalled = detector.observe(&three, &retried, retried_at + 1800);
    let state = stalled.active.expect("stall fires after post-retry threshold");
    assert_eq!(state.waiting_prs, 3);
    assert_eq!(state.since_epoch_s, retried_at);
    assert_eq!(state.auto_retried_prs, 1);
}

struct ToggleableCiStallPublisher {
    enabled: AtomicBool,
}

impl ToggleableCiStallPublisher {
    fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
        }
    }

    fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
    }
}

#[async_trait]
impl ExecutionPublisher for ToggleableCiStallPublisher {
    async fn publish(&self, _: &str, _: &str, _: &str, _: &str) {}
    async fn publish_work_item_changed(&self, _: &str, _: &str, _: &str) {}
    async fn publish_frontend_event_on_product(&self, _: &str, _: FrontendEvent) {}
    fn feature_flag_enabled(&self, flag: &str) -> bool {
        flag == CI_STALL_DETECTION_FLAG && self.enabled.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn run_one_pass_tracked_gates_on_flag_and_records_open_clear_in_pass_trace() {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product_id = create_test_product(&db).id;
    let prs = [
        "https://github.com/spinyfin/mono/pull/501",
        "https://github.com/spinyfin/mono/pull/502",
        "https://github.com/spinyfin/mono/pull/503",
    ];
    let probe = StubProbe::new();
    for (idx, pr_url) in prs.iter().enumerate() {
        let chore = create_test_chore_manual(&db, product_id.clone(), format!("PR {idx}")).id;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2, pr_head_sha = 'sha-1', status = 'in_review' WHERE id = ?1",
                rusqlite::params![chore, pr_url],
            )
            .unwrap();
        probe.set_probe(
            pr_url,
            waiting_pr(
                pr_url,
                "QUEUED",
                &format!("https://buildkite.com/spinyfin/mono/builds/{idx}#j{idx}"),
            ),
        );
    }

    let state = PassState::default();
    let signal = state.ci_stall_signal().clone();
    let publisher = ToggleableCiStallPublisher::new(false);
    let metrics = Registry::new();
    crate::poll_metrics::init(&metrics);

    let empty_handlers = || SweepHandlers {
        cube_client: None,
        completion_handler: None,
        host: None,
        parked_ids: None,
    };

    let t0 = 1_796_590_000;
    // Flag OFF: no stall raised, no pass-trace transition.
    state.set_epoch_now(t0);
    run_one_pass_tracked(&db, probe.as_ref(), &publisher, empty_handlers(), &state, Duration::MAX).await;
    state.set_epoch_now(t0 + 3600);
    run_one_pass_tracked(&db, probe.as_ref(), &publisher, empty_handlers(), &state, Duration::MAX).await;
    assert!(signal.borrow().is_none());
    assert!(state.trace().timings().ci_stall.transition.is_none());

    // Flag ON: first pass starts clock at t1; 30m later pass opens stall and records Opened in PassTrace.
    publisher.set_enabled(true);
    let t1 = t0 + 3660;
    state.set_epoch_now(t1);
    run_one_pass_tracked(&db, probe.as_ref(), &publisher, empty_handlers(), &state, Duration::MAX).await;
    assert!(signal.borrow().is_none());

    state.set_epoch_now(t1 + 1800);
    run_one_pass_tracked(&db, probe.as_ref(), &publisher, empty_handlers(), &state, Duration::MAX).await;
    let active = signal.borrow().clone().expect("stall must be raised");
    assert_eq!(active.waiting_prs, 3);
    assert_eq!(active.since_epoch_s, t1);
    let opened_timings = state.trace().timings();
    assert_eq!(
        opened_timings.ci_stall.transition,
        Some(CiStallTransition::Opened {
            waiting_prs: 3,
            since_epoch_s: t1,
        })
    );
    assert!(opened_timings.ci_stall.active);
    assert!(opened_timings.breakdown().contains("ci_stall=opened(waiting_prs=3"));
    opened_timings.publish(&metrics, Duration::from_millis(50));
    assert_eq!(metrics.counter_value("merge_poller.ci_stall_opened"), Some(1));
    assert_eq!(metrics.gauge_value("merge_poller.ci_stall_active"), Some(1));
    assert_eq!(metrics.gauge_value("merge_poller.ci_stall_waiting_prs"), Some(3));

    // A check moves on PR 501 -> clears stall and records Cleared in PassTrace.
    probe.set_probe(
        prs[0],
        waiting_pr(prs[0], "IN_PROGRESS", "https://buildkite.com/spinyfin/mono/builds/0#j0"),
    );
    state.set_epoch_now(t1 + 1860);
    run_one_pass_tracked(&db, probe.as_ref(), &publisher, empty_handlers(), &state, Duration::MAX).await;
    assert!(signal.borrow().is_none());
    let cleared_timings = state.trace().timings();
    assert_eq!(
        cleared_timings.ci_stall.transition,
        Some(CiStallTransition::Cleared {
            waiting_prs: 3,
            since_epoch_s: t1,
            cleared_at_epoch_s: t1 + 1860,
        })
    );
    assert!(!cleared_timings.ci_stall.active);
    assert!(cleared_timings.breakdown().contains("ci_stall=cleared(waiting_prs=3"));
    cleared_timings.publish(&metrics, Duration::from_millis(50));
    assert_eq!(metrics.counter_value("merge_poller.ci_stall_cleared"), Some(1));
    assert_eq!(metrics.gauge_value("merge_poller.ci_stall_active"), Some(0));

    // Re-open stall, then toggle flag OFF -> clears cleanly and records Cleared.
    state.set_epoch_now(t1 + 1860 + 1800);
    run_one_pass_tracked(&db, probe.as_ref(), &publisher, empty_handlers(), &state, Duration::MAX).await;
    assert!(signal.borrow().is_some());

    publisher.set_enabled(false);
    state.set_epoch_now(t1 + 1860 + 1860);
    run_one_pass_tracked(&db, probe.as_ref(), &publisher, empty_handlers(), &state, Duration::MAX).await;
    assert!(signal.borrow().is_none());
    assert!(matches!(
        state.trace().timings().ci_stall.transition,
        Some(CiStallTransition::Cleared { .. })
    ));
}
