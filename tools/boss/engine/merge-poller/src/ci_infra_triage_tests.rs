use boss_work_db::WorkDbTestCreators;
mod ci_infra_retry_policy_tests;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use boss_execution_contracts::ExecutionPublisher;
use boss_protocol::FrontendEvent;
use tempfile::tempdir;

use super::*;
use crate::ci_log_reader::{JobOutcome, JobRetry, TestPassEvidence};
use crate::ci_watch::on_ci_failure_detected;
use crate::test_support::{create_test_chore_manual, create_test_product_with_repo};
use crate::work::{
    CiRemediationInsertInput, CreateRevisionInput, PrOpenState, StaticPrStateChecker, WorkDb, WorkItem, WorkItemPatch,
};
use crate::{OpenPrCiStatus, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState};

struct FlagPublisher {
    infra_flag_enabled: bool,
    early_failure_lines_enabled: bool,
    test_history_enabled: bool,
    remote_executor_connect_failure_enabled: bool,
}

impl FlagPublisher {
    fn infra(on: bool) -> Self {
        Self {
            infra_flag_enabled: on,
            early_failure_lines_enabled: false,
            test_history_enabled: false,
            remote_executor_connect_failure_enabled: true,
        }
    }

    fn with_early_failure_lines(mut self) -> Self {
        self.early_failure_lines_enabled = true;
        self
    }
}

#[async_trait]
impl ExecutionPublisher for FlagPublisher {
    async fn publish(&self, _: &str, _: &str, _: &str, _: &str) {}
    async fn publish_work_item_changed(&self, _: &str, _: &str, _: &str) {}
    async fn publish_frontend_event_on_product(&self, _: &str, _: FrontendEvent) {}
    fn feature_flag_enabled(&self, flag_name: &str) -> bool {
        match flag_name {
            CI_INFRA_FAILURE_RETRY_FLAG => self.infra_flag_enabled,
            name if name == boss_ci_log_reader::flags::CI_REMOTE_EXECUTOR_CONNECT_FAILURE.name() => {
                self.remote_executor_connect_failure_enabled
            }
            CI_CLASSIFIER_EARLY_FAILURE_LINES_FLAG => self.early_failure_lines_enabled,
            boss_feature_flags::CI_FLAKY_TEST_HISTORY_FLAG => self.test_history_enabled,
            _ => false,
        }
    }
}

#[derive(Default, bon::Builder)]
#[builder(on(String, into), finish_fn(name = finish))]
struct MockBuildkiteState {
    build: Option<BuildkiteBuild>,
    logs: HashMap<String, String>,
    retried_jobs: Vec<String>,
    retry_response: Option<Result<String, String>>,
    build_reads: usize,
    log_reads: usize,
    retry_hangs: bool,
    passing_test_evidence: Option<TestPassEvidence>,
}

thread_local! {
    static MOCK_BK: std::cell::RefCell<Arc<Mutex<MockBuildkiteState>>> =
        std::cell::RefCell::new(Arc::new(Mutex::new(MockBuildkiteState::default())));
}

struct MockBuildkiteReader {
    state: Arc<Mutex<MockBuildkiteState>>,
}

#[async_trait]
impl CiLogReader for MockBuildkiteReader {
    async fn read_log_tail(&self, job_id: &str, n_lines: usize) -> anyhow::Result<String> {
        let mut guard = self.state.lock().unwrap();
        guard.log_reads += 1;
        let full = guard
            .logs
            .get(job_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("missing mock log for {job_id}"))?;
        Ok(crate::ci_log_reader::tail_lines(&full, n_lines))
    }
    async fn read_log_full(&self, job_id: &str) -> anyhow::Result<String> {
        let mut guard = self.state.lock().unwrap();
        guard.log_reads += 1;
        guard
            .logs
            .get(job_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("missing mock log for {job_id}"))
    }
    async fn test_pass_evidence(&self, _: &str, _: &[String]) -> anyhow::Result<Option<TestPassEvidence>> {
        Ok(self.state.lock().unwrap().passing_test_evidence.clone())
    }
    async fn read_build_record(&self) -> anyhow::Result<Option<BuildkiteBuild>> {
        let mut guard = self.state.lock().unwrap();
        guard.build_reads += 1;
        Ok(guard.build.clone())
    }
    async fn retry_job(&self, job_id: &str) -> anyhow::Result<String> {
        let (hangs, response) = {
            let mut guard = self.state.lock().unwrap();
            if guard.retry_hangs {
                (true, None)
            } else {
                guard.retried_jobs.push(job_id.to_owned());
                let result = match &guard.retry_response {
                    Some(Ok(resp)) => Ok(resp.clone()),
                    Some(Err(err)) => Err(anyhow::anyhow!("{err}")),
                    None => Ok(format!(
                        "Retried job {job_id} -> https://buildkite.com/spinyfin/mono/builds/32156#retry-of-{job_id}"
                    )),
                };
                (false, Some(result))
            }
        };
        if hangs {
            std::future::pending::<()>().await;
        }
        response.expect("retry_hangs returns via pending")
    }
    async fn retrigger(&self, id: &str) -> anyhow::Result<String> {
        Ok(id.to_owned())
    }
    fn worker_cli_invocation_hint(&self, job_id: &str) -> String {
        format!("bk job log {job_id}")
    }
}

fn mock_factory(_provider: CiProvider, _url: &str) -> Box<dyn CiLogReader> {
    let state = MOCK_BK.with(|cell| cell.borrow().clone());
    Box::new(MockBuildkiteReader { state })
}

fn install_mock(state: MockBuildkiteState) -> Arc<Mutex<MockBuildkiteState>> {
    let arc = Arc::new(Mutex::new(state));
    MOCK_BK.with(|cell| *cell.borrow_mut() = arc.clone());
    crate::ci_watch::ci_log_reader_hooks::set_factory(Some(mock_factory));
    arc
}

/// The background coordinator is closed, so ambiguous CI failures take the
/// deterministic fallback instead of waiting for a judgement.
fn open_temp_db() -> (tempfile::TempDir, WorkDb) {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    db.set_bg_coordinator_available(false).unwrap();
    (dir, db)
}

fn setup_in_review_chore(db: &WorkDb, pr_url: &str, head_sha: &str) -> PendingMergeCheck {
    let prod = create_test_product_with_repo(db, "mono", Some("git@github.com:spinyfin/mono.git"));
    let chore = create_test_chore_manual(db, prod.id.clone(), "PR chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
        rusqlite::params![chore.id, head_sha],
    )
    .unwrap();
    PendingMergeCheck {
        work_item_id: chore.id,
        product_id: prod.id,
        pr_url: pr_url.to_owned(),
    }
}

fn failing_probe(
    pr_url: &str,
    head_sha: &str,
    failure: RequiredCheckFailure,
) -> (PrLifecycleProbe, Vec<RequiredCheckFailure>) {
    failing_probe_many(pr_url, head_sha, vec![failure])
}

fn failing_probe_many(
    pr_url: &str,
    head_sha: &str,
    failures: Vec<RequiredCheckFailure>,
) -> (PrLifecycleProbe, Vec<RequiredCheckFailure>) {
    let probe = PrLifecycleProbe::builder()
        .url(pr_url.to_owned())
        .state(PrLifecycleState::Open(OpenPrStatus {
            ci: OpenPrCiStatus::Failing {
                failures: failures.clone(),
            },
            ..OpenPrStatus::clean()
        }))
        .base_ref_oid("base-1")
        .head_ref_oid(head_sha.to_owned())
        .head_ref_name("feature/test")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();
    (probe, failures)
}

fn bk_failure(build_num: u64, job_id: &str) -> RequiredCheckFailure {
    RequiredCheckFailure {
        name: "buildkite/mono/bazel-build-test".into(),
        conclusion: "FAILURE".into(),
        target_url: format!("https://buildkite.com/spinyfin/mono/builds/{build_num}#{job_id}"),
        provider: CiProvider::Buildkite,
        provider_job_id: Some(job_id.into()),
        job_key: Some("bazel-build-test".into()),
    }
}

fn bk_failure_named(name: &str, build_num: u64, job_id: &str) -> RequiredCheckFailure {
    RequiredCheckFailure {
        name: name.into(),
        conclusion: "FAILURE".into(),
        target_url: format!("https://buildkite.com/spinyfin/mono/builds/{build_num}#{job_id}"),
        provider: CiProvider::Buildkite,
        provider_job_id: Some(job_id.into()),
        job_key: Some(name.rsplit('/').next().unwrap_or(name).into()),
    }
}

fn bk_check_without_job(build_num: u64, job_key: &str) -> RequiredCheckFailure {
    RequiredCheckFailure {
        name: format!("buildkite/mono/{job_key}"),
        conclusion: "FAILURE".into(),
        target_url: format!("https://buildkite.com/spinyfin/mono/builds/{build_num}"),
        provider: CiProvider::Buildkite,
        provider_job_id: None,
        job_key: Some(job_key.into()),
    }
}

fn failed_job(id: &str, step_key: &str, host: &str) -> BuildkiteJob {
    BuildkiteJob {
        id: id.into(),
        name: Some(step_key.into()),
        step_key: Some(step_key.into()),
        agent_name: Some(host.into()),
        outcome: JobOutcome {
            state: "failed".into(),
            exit_status: Some(1),
            signal_reason: None,
        },
        retry: JobRetry::default(),
        ..Default::default()
    }
}

const DISK_FULL_LOG: &str = "\
ERROR: /Volumes/ssd/buildkite/builds/rascal-1/spinyfin/mono/tools/boss/BUILD.bazel:6:13: Compiling Rust rlib failed: java.io.IOException: /Volumes/ssd/bazel/disk_cache/cas/aa/bb (No space left on device)
FAILED: Build did NOT complete successfully
";

const EXIT_34_LOG: &str = "\
ERROR: /Volumes/ssd/buildkite/builds/rascal-1/spinyfin/mono/tools/boss/BUILD.bazel:14:13: Clippy boss_engine failed: (Exit 34): process_wrapper failed
FAILED: Build did NOT complete successfully
";

const ARG_TOO_LONG_LOG: &str = "\
thread 'tests::launch' panicked: Os { code: 7, kind: ArgumentListTooLong }
FAIL: //tools/boss/engine/core:engine_lib_test (shard 2 of 11) (Exit 101)
FAILED: Build did NOT complete successfully
";

#[tokio::test]
async fn infra_match_retries_job_without_consuming_attempt_and_records_decision() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-1");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 32156,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/32156".into(),
            created_at: None,
            jobs: vec![BuildkiteJob {
                id: "job-1".into(),
                name: Some("bazel-build-test".into()),
                step_key: Some("bazel-build-test".into()),
                agent_name: Some("rascal".into()),
                outcome: JobOutcome {
                    state: "failed".into(),
                    exit_status: Some(1),
                    signal_reason: None,
                },
                retry: JobRetry::default(),
                ..Default::default()
            }],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-1", bk_failure(32156, "job-1"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);

    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(!flagged, "infra retry must not block or spawn a CI-fix revision");
    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-1"]);
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 0);
    assert!(
        db.list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
            .unwrap()
            .is_empty()
    );

    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].decision, "retried");
    assert_eq!(records[0].matched_signature.as_deref(), Some("disk_full"));
    assert_eq!(records[0].host.as_deref(), Some("rascal"));
    assert_eq!(records[0].build_id.as_deref(), Some("32156"));
    assert_eq!(records[0].job_id, "job-1");
    assert_eq!(
        records[0].summary_line(),
        "Infrastructure failure on rascal (disk full): retried, no attempt used"
    );

    // Attached onto Task/Chore for the CI popover and CLI, and onto CiBudgetSnapshot.
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("expected task or chore");
    };
    assert_eq!(task.ci_failure_classifications.len(), 1);
    assert_eq!(task.ci_failure_classifications[0].id, records[0].id);

    let budget = db.ci_budget_snapshot(&candidate.work_item_id).unwrap().unwrap();
    assert_eq!(budget.used, 0);
    assert_eq!(budget.recent_classifications.len(), 1);
    assert_eq!(budget.recent_classifications[0].id, records[0].id);
}

#[tokio::test]
async fn a_card_waiting_on_ci_gets_its_infra_rebuild_before_any_fix_run() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4300";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-1");
    crate::test_support::hold_for_ci(&db, &candidate.work_item_id, pr_url, "sha-1");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 32157,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/32157".into(),
            created_at: None,
            jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-1", bk_failure(32157, "job-1"));
    let flagged = on_ci_failure_detected(
        &db,
        &FlagPublisher::infra(true),
        &StaticPrStateChecker(PrOpenState::Open),
        &candidate,
        &probe,
        &failures,
    )
    .await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(!flagged, "infra retry must not spawn a CI-fix revision");
    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-1"]);
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 0);
}

#[tokio::test]
async fn one_retry_bound_falls_back_and_flags_same_host_retry() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-1");
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);

    // First failure on rascal -> auto-retried.
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 32156,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/32156".into(),
            created_at: None,
            jobs: vec![BuildkiteJob {
                id: "job-1".into(),
                name: Some("bazel-build-test".into()),
                step_key: Some("bazel-build-test".into()),
                agent_name: Some("rascal".into()),
                outcome: JobOutcome {
                    state: "failed".into(),
                    exit_status: Some(1),
                    signal_reason: None,
                },
                retry: JobRetry::default(),
                ..Default::default()
            }],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        retry_response: Some(Ok(
            "Retried job job-1 -> https://buildkite.com/spinyfin/mono/builds/32156#job-2".into(),
        )),
        ..Default::default()
    });
    let (probe1, failures1) = failing_probe(pr_url, "sha-1", bk_failure(32156, "job-1"));
    assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe1, &failures1).await);
    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-1"]);

    // Second failure: retry job-2 ALSO lands on rascal and fails with disk full.
    {
        let mut guard = mock.lock().unwrap();
        guard.build = Some(BuildkiteBuild {
            commit: String::new(),
            number: 32156,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/32156".into(),
            created_at: None,
            jobs: vec![
                BuildkiteJob {
                    id: "job-1".into(),
                    step_key: Some("bazel-build-test".into()),
                    agent_name: Some("rascal".into()),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(1),
                        signal_reason: None,
                    },
                    retry: JobRetry {
                        superseded: true,
                        source_job_id: None,
                    },
                    ..Default::default()
                },
                BuildkiteJob {
                    id: "job-2".into(),
                    step_key: Some("bazel-build-test".into()),
                    agent_name: Some("rascal".into()),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(1),
                        signal_reason: None,
                    },
                    retry: JobRetry {
                        superseded: false,
                        source_job_id: Some("job-1".into()),
                    },
                    ..Default::default()
                },
            ],
        });
        guard.logs.insert("job-2".into(), DISK_FULL_LOG.into());
    }

    let (probe2, failures2) = failing_probe(pr_url, "sha-1", bk_failure(32156, "job-2"));
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe2, &failures2).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(
        flagged,
        "second failure after 1 auto-retry must fall back to CI-fix path"
    );
    assert_eq!(
        mock.lock().unwrap().retried_jobs,
        vec!["job-1"],
        "must never retry a job more than once"
    );
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);

    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    let fallback = records.iter().find(|r| r.job_id == "job-2").expect("job-2 record");
    assert_eq!(fallback.decision, "fallback_retry_limit");
    assert_eq!(fallback.prior_host.as_deref(), Some("rascal"));
    assert_eq!(fallback.host.as_deref(), Some("rascal"));
    assert!(fallback.same_host_retry, "same-host retry must be flagged");
    assert_eq!(fallback.retry_source_job_id.as_deref(), Some("job-1"));
}

#[tokio::test]
async fn infra_failure_following_ci_fix_attempt_refunds_attempt_even_at_budget_limit() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-after-fix");
    let checker = StaticPrStateChecker(PrOpenState::Open);

    // Simulate 3 prior attempts used (budget = 3), where attempt 3 pushed `sha-after-fix`.
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: candidate.product_id.clone(),
            work_item_id: candidate.work_item_id.clone(),
            pr_url: candidate.pr_url.clone(),
            pr_number: 4299,
            head_branch: "feature/test".into(),
            head_sha_at_trigger: "sha-before-fix".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    let rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(candidate.work_item_id.clone())
                .description("Fix CI")
                .created_via(format!("ci-fix:{}", attempt.id))
                .ci_fix(true)
                .build(),
            &checker,
        )
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &rev.id).unwrap();
    // Close the revision and mark the attempt superseded by `sha-after-fix`,
    // and bump ci_attempts_used to 3 (at full budget!).
    {
        let conn = db.connect().unwrap();
        conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&rev.id])
            .unwrap();
        conn.execute(
            "UPDATE tasks SET ci_attempts_used = 3 WHERE id = ?1",
            [&candidate.work_item_id],
        )
        .unwrap();
    }
    db.record_ci_repair_push(
        crate::work::CiRepairPush::builder()
            .attempt_id(attempt.id.clone())
            .work_item_id(candidate.work_item_id.clone())
            .revision_task_id(rev.id.clone())
            .attempt_kind("fix")
            .original_head("sha-before-fix")
            .repair_head("sha-after-fix")
            .build(),
    )
    .unwrap();
    db.mark_ci_remediation_abandoned_with_head(&attempt.id, "new_head_sha_inflight", Some("sha-after-fix"))
        .unwrap();
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 3);

    // Follow-up build 32196 on rascal hits Exit 34.
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 32196,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/32196".into(),
            created_at: None,
            jobs: vec![BuildkiteJob {
                id: "job-32196".into(),
                step_key: Some("bazel-build-test".into()),
                agent_name: Some("rascal".into()),
                outcome: JobOutcome {
                    state: "failed".into(),
                    exit_status: Some(1),
                    signal_reason: None,
                },
                ..Default::default()
            }],
        }),
        logs: HashMap::from([("job-32196".into(), EXIT_34_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-after-fix", bk_failure(32196, "job-32196"));
    let pub_on = FlagPublisher::infra(true);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(!flagged, "must retry and refund rather than exhausting");
    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-32196"]);
    assert_eq!(
        db.get_ci_attempts_used(&candidate.work_item_id).unwrap(),
        2,
        "preceding CI-fix attempt must be refunded from 3 to 2"
    );
    let refreshed_attempt = db.get_ci_remediation(&attempt.id).unwrap().unwrap();
    assert_eq!(refreshed_attempt.consumes_budget, 0);

    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert_eq!(records[0].decision, "retried_and_refunded");
    assert_eq!(records[0].refunded_attempt_id.as_deref(), Some(attempt.id.as_str()));
}

#[tokio::test]
async fn infra_retry_off_dispatches_a_fix_without_retrying() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-flag-off");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 32156,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/32156".into(),
            created_at: None,
            jobs: vec![BuildkiteJob {
                id: "job-1".into(),
                agent_name: Some("rascal".into()),
                outcome: JobOutcome {
                    state: "failed".into(),
                    exit_status: Some(1),
                    signal_reason: None,
                },
                ..Default::default()
            }],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-flag-off", bk_failure(32156, "job-1"));
    let pub_off = FlagPublisher::infra(false);
    let checker = StaticPrStateChecker(PrOpenState::Open);

    let flagged = on_ci_failure_detected(&db, &pub_off, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(flagged, "flag-off must dispatch normal CI-fix revision");
    assert!(mock.lock().unwrap().retried_jobs.is_empty());
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert!(
        !records.is_empty() && records.iter().all(|r| r.decision == "dispatch_fix"),
        "flag-off must record no retry or refund: {records:?}"
    );
}

#[tokio::test]
async fn non_infra_argument_list_too_long_dispatches_fix_and_records_classification() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-real-bug");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 32182,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/32182".into(),
            created_at: None,
            jobs: vec![BuildkiteJob {
                id: "job-32182".into(),
                agent_name: Some("empiricist".into()),
                outcome: JobOutcome {
                    state: "failed".into(),
                    exit_status: Some(3),
                    signal_reason: None,
                },
                ..Default::default()
            }],
        }),
        logs: HashMap::from([("job-32182".into(), ARG_TOO_LONG_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-real-bug", bk_failure(32182, "job-32182"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);

    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(flagged, "real test failure must dispatch a CI-fix revision");
    assert!(mock.lock().unwrap().retried_jobs.is_empty());
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);

    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].verdict, "deterministic");
    assert_eq!(records[0].decision, "dispatch_fix");
    assert_eq!(records[0].host.as_deref(), Some("empiricist"));
    assert!(records[0].matched_signature.is_none());
}

#[tokio::test]
async fn mixed_infra_then_real_failure_assigns_only_the_real_check() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-mixed");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40001,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40001".into(),
            created_at: None,
            jobs: vec![
                failed_job("job-infra", "bazel-build-test", "rascal"),
                failed_job("job-real", "checks", "rascal"),
            ],
        }),
        logs: HashMap::from([
            ("job-infra".into(), DISK_FULL_LOG.into()),
            ("job-real".into(), ARG_TOO_LONG_LOG.into()),
        ]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe_many(
        pr_url,
        "sha-mixed",
        vec![
            bk_failure_named("buildkite/mono/bazel-build-test", 40001, "job-infra"),
            bk_failure_named("buildkite/mono/checks", 40001, "job-real"),
        ],
    );
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(flagged, "real failure must still dispatch a CI-fix revision");
    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-infra"]);
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
    let remediations = db
        .list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
        .unwrap();
    assert_eq!(remediations.len(), 1);
    assert_eq!(remediations[0].consumes_budget, 1);
    assert!(
        remediations[0].failed_checks.contains("job-real"),
        "failed_checks must name the real failure: {}",
        remediations[0].failed_checks
    );
    assert!(
        !remediations[0].failed_checks.contains("job-infra"),
        "retried infra job must not be encoded as the CI-fix target: {}",
        remediations[0].failed_checks
    );
}

#[tokio::test]
async fn sibling_jobs_under_one_check_classify_mixed_real_and_infra() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-siblings");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40002,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40002".into(),
            created_at: None,
            jobs: vec![
                failed_job("job-infra", "bazel-build-test", "rascal"),
                failed_job("job-real", "bazel-build-test", "rascal"),
            ],
        }),
        logs: HashMap::from([
            ("job-infra".into(), DISK_FULL_LOG.into()),
            ("job-real".into(), ARG_TOO_LONG_LOG.into()),
        ]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-siblings", bk_check_without_job(40002, "bazel-build-test"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(flagged, "sibling real failure must dispatch a CI-fix revision");
    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-infra"]);
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert!(records.iter().any(|r| r.job_id == "job-infra" && r.is_auto_retry()));
    assert!(
        records
            .iter()
            .any(|r| r.job_id == "job-real" && r.decision == "dispatch_fix")
    );
    assert!(records.iter().all(|r| r.refunded_attempt_id.is_none()));
}

#[tokio::test]
async fn two_independent_infra_jobs_each_get_a_retry() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-two-infra");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40003,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40003".into(),
            created_at: None,
            jobs: vec![
                failed_job("job-a", "bazel-build-test", "rascal"),
                failed_job("job-b", "bazel-build-test", "empiricist"),
            ],
        }),
        logs: HashMap::from([
            ("job-a".into(), DISK_FULL_LOG.into()),
            ("job-b".into(), EXIT_34_LOG.into()),
        ]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-two-infra", bk_check_without_job(40003, "bazel-build-test"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(!flagged, "pure infra siblings must not dispatch a CI-fix");
    let mut retried = mock.lock().unwrap().retried_jobs.clone();
    retried.sort();
    assert_eq!(retried, vec!["job-a", "job-b"]);
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 0);
}

async fn seed_follow_up_at_budget_limit(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    checker: &StaticPrStateChecker,
    follow_up_sha: &str,
) -> String {
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: candidate.product_id.clone(),
            work_item_id: candidate.work_item_id.clone(),
            pr_url: candidate.pr_url.clone(),
            pr_number: 4299,
            head_branch: "feature/test".into(),
            head_sha_at_trigger: "sha-before-fix".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    let rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(candidate.work_item_id.clone())
                .description("Fix CI")
                .created_via(format!("ci-fix:{}", attempt.id))
                .ci_fix(true)
                .build(),
            checker,
        )
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &rev.id).unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&rev.id])
            .unwrap();
        conn.execute(
            "UPDATE tasks SET ci_attempts_used = 3 WHERE id = ?1",
            [&candidate.work_item_id],
        )
        .unwrap();
    }
    db.record_ci_repair_push(
        crate::work::CiRepairPush::builder()
            .attempt_id(attempt.id.clone())
            .work_item_id(candidate.work_item_id.clone())
            .revision_task_id(rev.id.clone())
            .attempt_kind("fix")
            .original_head("sha-before-fix")
            .repair_head(follow_up_sha)
            .build(),
    )
    .unwrap();
    db.mark_ci_remediation_abandoned_with_head(&attempt.id, "new_head_sha_inflight", Some(follow_up_sha))
        .unwrap();
    attempt.id
}

#[tokio::test]
async fn infra_retry_api_error_still_refunds_at_budget_limit() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-after-fix-err");
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let attempt_id = seed_follow_up_at_budget_limit(&db, &candidate, &checker, "sha-after-fix-err").await;
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40004,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40004".into(),
            created_at: None,
            jobs: vec![failed_job("job-err", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-err".into(), EXIT_34_LOG.into())]),
        retry_response: Some(Err("buildkite 503".into())),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-after-fix-err", bk_failure(40004, "job-err"));
    let pub_on = FlagPublisher::infra(true);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-err"]);
    assert!(
        flagged,
        "retry API error must fall back and dispatch CI-fix immediately after refunding"
    );
    let prior = db.get_ci_remediation(&attempt_id).unwrap().unwrap();
    assert_eq!(prior.consumes_budget, 0, "prior attempt must be refunded");
    let remediations = db
        .list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
        .unwrap();
    let new_fix = remediations
        .iter()
        .find(|r| r.id != attempt_id)
        .expect("CI-fix remediation must be minted on retry API error");
    assert!(
        new_fix.failed_checks.contains("job-err"),
        "failed_checks must name the job whose retry failed: {}",
        new_fix.failed_checks
    );
    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert_eq!(records[0].decision, "fallback_retry_failed");
    assert_eq!(records[0].refunded_attempt_id.as_deref(), Some(attempt_id.as_str()));
}

#[tokio::test]
async fn infra_retry_timeout_still_refunds_at_budget_limit() {
    tokio::time::pause();
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-after-fix-to");
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let attempt_id = seed_follow_up_at_budget_limit(&db, &candidate, &checker, "sha-after-fix-to").await;
    let _mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40005,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40005".into(),
            created_at: None,
            jobs: vec![failed_job("job-to", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-to".into(), EXIT_34_LOG.into())]),
        retry_hangs: true,
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-after-fix-to", bk_failure(40005, "job-to"));
    let pub_on = FlagPublisher::infra(true);
    let detect = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures);
    tokio::pin!(detect);
    tokio::select! {
        biased;
        _ = &mut detect => panic!("retry timeout path completed before the clock advanced"),
        _ = tokio::task::yield_now() => {}
    }
    tokio::time::advance(std::time::Duration::from_secs(21)).await;
    let flagged = detect.await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(
        flagged,
        "retry timeout must fall back and dispatch CI-fix immediately after refunding"
    );
    let prior = db.get_ci_remediation(&attempt_id).unwrap().unwrap();
    assert_eq!(prior.consumes_budget, 0, "prior attempt must be refunded");
    let remediations = db
        .list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
        .unwrap();
    let new_fix = remediations
        .iter()
        .find(|r| r.id != attempt_id)
        .expect("CI-fix remediation must be minted on retry timeout");
    assert!(
        new_fix.failed_checks.contains("job-to"),
        "failed_checks must name the job whose retry timed out: {}",
        new_fix.failed_checks
    );
    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert_eq!(records[0].decision, "fallback_retry_failed");
    assert_eq!(records[0].refunded_attempt_id.as_deref(), Some(attempt_id.as_str()));
}

#[tokio::test]
async fn ledger_lookup_error_fails_closed_without_retrying() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-ledger");
    {
        let conn = db.connect().unwrap();
        conn.execute_batch("DROP TABLE ci_failure_classifications;").unwrap();
    }
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40006,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40006".into(),
            created_at: None,
            jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-ledger", bk_failure(40006, "job-1"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(flagged, "ledger errors must fall back to the CI-fix path");
    assert!(
        mock.lock().unwrap().retried_jobs.is_empty(),
        "must not call Buildkite retry when the ledger cannot be read"
    );
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
}

#[tokio::test]
async fn reserved_retry_is_not_issued_twice() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-pending");
    db.record_ci_failure_classification(
        CiFailureClassificationInsertInput::builder()
            .product_id(candidate.product_id.clone())
            .work_item_id(candidate.work_item_id.clone())
            .pr_url(pr_url)
            .head_sha("sha-pending")
            .check_name("buildkite/mono/bazel-build-test")
            .job_id("job-1")
            .verdict("infra")
            .decision("pending_retry")
            .build(),
    )
    .unwrap();
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40007,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40007".into(),
            created_at: None,
            jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-pending", bk_failure(40007, "job-1"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let _ = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(
        mock.lock().unwrap().retried_jobs.is_empty(),
        "a reserved pending_retry occupies the one-retry bound"
    );
}

#[tokio::test]
async fn same_host_flag_is_recorded_for_running_and_successful_retries() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-host");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40008,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40008".into(),
            created_at: None,
            jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        retry_response: Some(Ok(
            "Retried job job-1 -> https://buildkite.com/spinyfin/mono/builds/40008#job-2".into(),
        )),
        ..Default::default()
    });
    let (probe, failures) = failing_probe(pr_url, "sha-host", bk_failure(40008, "job-1"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);

    {
        let mut guard = mock.lock().unwrap();
        guard.build = Some(BuildkiteBuild {
            commit: String::new(),
            number: 40008,
            branch: "feature/test".into(),
            state: "running".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40008".into(),
            created_at: None,
            jobs: vec![
                BuildkiteJob {
                    id: "job-1".into(),
                    agent_name: Some("rascal".into()),
                    retry: JobRetry {
                        superseded: true,
                        source_job_id: None,
                    },
                    ..failed_job("job-1", "bazel-build-test", "rascal")
                },
                BuildkiteJob {
                    id: "job-2".into(),
                    agent_name: Some("rascal".into()),
                    outcome: JobOutcome {
                        state: "running".into(),
                        exit_status: None,
                        signal_reason: None,
                    },
                    retry: JobRetry {
                        superseded: false,
                        source_job_id: Some("job-1".into()),
                    },
                    ..Default::default()
                },
            ],
        });
    }

    reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-host", mock_factory).await;
    let running = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap()
        .into_iter()
        .find(|r| r.job_id == "job-1")
        .unwrap();
    assert!(
        running.same_host_retry,
        "running retry on the same host must be flagged"
    );
    assert_eq!(running.retry_host.as_deref(), Some("rascal"));
    assert_eq!(
        running.summary_line(),
        "Infrastructure failure on rascal (disk full): retried on same host (rascal), no attempt used"
    );

    // Once retry_host is persisted, subsequent sweeps must not re-read the build.
    mock.lock().unwrap().build_reads = 0;
    {
        let mut guard = mock.lock().unwrap();
        if let Some(build) = guard.build.as_mut() {
            build.jobs[1].outcome.state = "passed".into();
        }
    }
    reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-host", mock_factory).await;
    crate::ci_watch::ci_log_reader_hooks::reset();
    assert_eq!(
        mock.lock().unwrap().build_reads,
        0,
        "reconcile must stop reading the build once retry_host is recorded"
    );
    let passed = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap()
        .into_iter()
        .find(|r| r.job_id == "job-1")
        .unwrap();
    assert!(
        passed.same_host_retry,
        "successful retry on the same host must stay flagged"
    );
    assert_eq!(passed.retry_host.as_deref(), Some("rascal"));
}

#[tokio::test]
async fn different_host_retry_persists_retry_host_and_stops_reconcile_reads() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-diff-host");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40010,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40010".into(),
            created_at: None,
            jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        retry_response: Some(Ok(
            "Retried job job-1 -> https://buildkite.com/spinyfin/mono/builds/40010#job-2".into(),
        )),
        ..Default::default()
    });
    let (probe, failures) = failing_probe(pr_url, "sha-diff-host", bk_failure(40010, "job-1"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);

    {
        let mut guard = mock.lock().unwrap();
        guard.build = Some(BuildkiteBuild {
            commit: String::new(),
            number: 40010,
            branch: "feature/test".into(),
            state: "running".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40010".into(),
            created_at: None,
            jobs: vec![
                BuildkiteJob {
                    retry: JobRetry {
                        superseded: true,
                        source_job_id: None,
                    },
                    ..failed_job("job-1", "bazel-build-test", "rascal")
                },
                BuildkiteJob {
                    id: "job-2".into(),
                    agent_name: Some("empiricist".into()),
                    outcome: JobOutcome {
                        state: "running".into(),
                        exit_status: None,
                        signal_reason: None,
                    },
                    retry: JobRetry {
                        superseded: false,
                        source_job_id: Some("job-1".into()),
                    },
                    ..Default::default()
                },
            ],
        });
        guard.build_reads = 0;
    }

    reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-diff-host", mock_factory).await;
    assert_eq!(mock.lock().unwrap().build_reads, 1);
    let rec = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap()
        .into_iter()
        .find(|r| r.job_id == "job-1")
        .unwrap();
    assert!(!rec.same_host_retry);
    assert_eq!(rec.retry_host.as_deref(), Some("empiricist"));

    // Subsequent non-failing sweep makes zero build reads because retry_host is persisted.
    mock.lock().unwrap().build_reads = 0;
    reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-diff-host", mock_factory).await;
    crate::ci_watch::ci_log_reader_hooks::reset();
    assert_eq!(mock.lock().unwrap().build_reads, 0);
}

#[tokio::test]
async fn already_classified_job_skips_provider_calls() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-dedup");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40009,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40009".into(),
            created_at: None,
            jobs: vec![failed_job("job-real", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-real".into(), ARG_TOO_LONG_LOG.into())]),
        ..Default::default()
    });
    let (probe, failures) = failing_probe(pr_url, "sha-dedup", bk_failure(40009, "job-real"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    assert!(on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);
    assert!(mock.lock().unwrap().build_reads > 0);
    mock.lock().unwrap().build_reads = 0;
    mock.lock().unwrap().log_reads = 0;

    // Second sweep on a terminal classification (dispatch_fix) skips provider calls entirely.
    let outcome =
        triage_infra_failures_before_dispatch(&db, &pub_on, &candidate, "sha-dedup", &failures, mock_factory).await;
    crate::ci_watch::ci_log_reader_hooks::reset();
    assert!(matches!(outcome, InfraTriageOutcome::FallbackToFix { .. }));
    assert_eq!(
        mock.lock().unwrap().build_reads,
        0,
        "second sweep must not re-read the build for a terminal classification"
    );
    assert_eq!(mock.lock().unwrap().log_reads, 0);
}

#[tokio::test]
async fn early_dedup_follows_retry_chain_and_dispatches_on_failed_child() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-chain");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40011,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40011".into(),
            created_at: None,
            jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        retry_response: Some(Ok(
            "Retried job job-1 -> https://buildkite.com/spinyfin/mono/builds/40011#job-2".into(),
        )),
        ..Default::default()
    });
    let (probe, failures) = failing_probe(pr_url, "sha-chain", bk_failure(40011, "job-1"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);
    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-1"]);

    // Second probe STILL carries the original #job-1 fragment, while job-2 has already failed on rascal.
    {
        let mut guard = mock.lock().unwrap();
        guard.build = Some(BuildkiteBuild {
            commit: String::new(),
            number: 40011,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40011".into(),
            created_at: None,
            jobs: vec![
                BuildkiteJob {
                    retry: JobRetry {
                        superseded: true,
                        source_job_id: None,
                    },
                    ..failed_job("job-1", "bazel-build-test", "rascal")
                },
                BuildkiteJob {
                    retry: JobRetry {
                        superseded: false,
                        source_job_id: Some("job-1".into()),
                    },
                    ..failed_job("job-2", "bazel-build-test", "rascal")
                },
            ],
        });
        guard.logs.insert("job-2".into(), DISK_FULL_LOG.into());
    }

    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(
        flagged,
        "failed retry child must dispatch CI-fix immediately even when check URL still has original job fragment"
    );
    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-1"]);
    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    let child = records.iter().find(|r| r.job_id == "job-2").expect("job-2 record");
    assert_eq!(child.decision, "fallback_retry_limit");
    assert!(child.same_host_retry);
    assert_eq!(child.prior_host.as_deref(), Some("rascal"));
}

#[tokio::test]
async fn timed_out_retry_accepted_by_provider_never_triggers_second_retry() {
    tokio::time::pause();
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-to-accept");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40012,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40012".into(),
            created_at: None,
            jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        retry_hangs: true,
        ..Default::default()
    });
    let (probe1, failures1) = failing_probe(pr_url, "sha-to-accept", bk_failure(40012, "job-1"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);

    let triage1 =
        triage_infra_failures_before_dispatch(&db, &pub_on, &candidate, "sha-to-accept", &failures1, mock_factory);
    tokio::pin!(triage1);
    tokio::select! {
        biased;
        _ = &mut triage1 => panic!("timeout path completed before clock advanced"),
        _ = tokio::task::yield_now() => {}
    }
    tokio::time::advance(std::time::Duration::from_secs(21)).await;
    let outcome1 = triage1.await;
    assert!(matches!(outcome1, InfraTriageOutcome::FallbackToFix { .. }));

    // Buildkite actually accepted the retry before our response timed out, and job-2 later fails with infra.
    {
        let mut guard = mock.lock().unwrap();
        guard.retry_hangs = false;
        guard.build = Some(BuildkiteBuild {
            commit: String::new(),
            number: 40012,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40012".into(),
            created_at: None,
            jobs: vec![
                BuildkiteJob {
                    retry: JobRetry {
                        superseded: true,
                        source_job_id: None,
                    },
                    ..failed_job("job-1", "bazel-build-test", "rascal")
                },
                BuildkiteJob {
                    retry: JobRetry {
                        superseded: false,
                        source_job_id: Some("job-1".into()),
                    },
                    ..failed_job("job-2", "bazel-build-test", "empiricist")
                },
            ],
        });
        guard.logs.insert("job-2".into(), DISK_FULL_LOG.into());
    }

    let (probe2, failures2) = failing_probe(pr_url, "sha-to-accept", bk_failure(40012, "job-2"));
    let _ = probe1;
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe2, &failures2).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(flagged, "child of timed-out retry must fall back to CI-fix");
    assert!(
        mock.lock().unwrap().retried_jobs.is_empty(),
        "must never send a second automatic retry after a timed-out retry"
    );
    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    let child = records.iter().find(|r| r.job_id == "job-2").expect("job-2 record");
    assert_eq!(child.decision, "fallback_retry_limit");
    assert_eq!(child.retry_source_job_id.as_deref(), Some("job-1"));
}

#[tokio::test]
async fn reservation_insert_failure_dispatches_ci_fix_instead_of_stranding_check() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-ins-err");
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_cfc_insert BEFORE INSERT ON ci_failure_classifications
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated insert failure');
                 END;",
        )
        .unwrap();
    }
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40013,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40013".into(),
            created_at: None,
            jobs: vec![failed_job("job-ins-err", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-ins-err".into(), DISK_FULL_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-ins-err", bk_failure(40013, "job-ins-err"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(flagged, "reservation insert failure must not strand the check");
    assert!(mock.lock().unwrap().retried_jobs.is_empty());
    let remediations = db
        .list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
        .unwrap();
    assert_eq!(remediations.len(), 1);
    assert!(remediations[0].failed_checks.contains("job-ins-err"));
}

#[tokio::test]
async fn reconcile_resolves_retry_via_chain_when_retry_stdout_has_no_url() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-no-url");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40014,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40014".into(),
            created_at: None,
            jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
        retry_response: Some(Ok(String::new())),
        ..Default::default()
    });
    let (probe, failures) = failing_probe(pr_url, "sha-no-url", bk_failure(40014, "job-1"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);

    let before = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert!(before[0].retry_job_id.is_none());

    {
        let mut guard = mock.lock().unwrap();
        guard.build = Some(BuildkiteBuild {
            commit: String::new(),
            number: 40014,
            branch: "feature/test".into(),
            state: "running".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40014".into(),
            created_at: None,
            jobs: vec![
                BuildkiteJob {
                    retry: JobRetry {
                        superseded: true,
                        source_job_id: None,
                    },
                    ..failed_job("job-1", "bazel-build-test", "rascal")
                },
                BuildkiteJob {
                    id: "job-2".into(),
                    agent_name: Some("rascal".into()),
                    outcome: JobOutcome {
                        state: "running".into(),
                        exit_status: None,
                        signal_reason: None,
                    },
                    retry: JobRetry {
                        superseded: false,
                        source_job_id: Some("job-1".into()),
                    },
                    ..Default::default()
                },
            ],
        });
    }

    reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-no-url", mock_factory).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    let after = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert_eq!(after[0].retry_job_id.as_deref(), Some("job-2"));
    assert_eq!(after[0].retry_host.as_deref(), Some("rascal"));
    assert!(after[0].same_host_retry);
}

#[tokio::test]
async fn build_level_check_with_only_passed_steps_falls_back_to_ci_fix() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-build-level");
    let _mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40015,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40015".into(),
            created_at: None,
            jobs: vec![BuildkiteJob {
                id: "job-passed".into(),
                step_key: Some("bazel-build-test".into()),
                agent_name: Some("rascal".into()),
                outcome: JobOutcome {
                    state: "passed".into(),
                    exit_status: Some(0),
                    signal_reason: None,
                },
                retry: JobRetry::default(),
                ..Default::default()
            }],
        }),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(
        pr_url,
        "sha-build-level",
        bk_check_without_job(40015, "bazel-build-test"),
    );
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(
        flagged,
        "build-level check with no failed jobs and no active auto-retry must not stall as in-flight"
    );
    let classifications = db.list_active_ci_infra_classifications().unwrap();
    assert_eq!(classifications.len(), 1);
    assert_eq!(
        classifications[0].matched_signature.as_deref(),
        Some("build_without_failed_job")
    );
    assert!(
        classifications[0]
            .log_excerpt
            .as_deref()
            .unwrap()
            .contains("state=passed")
    );
}

#[tokio::test]
async fn job_fragment_canceled_job_without_exit_classifies_incomplete_build_even_after_indeterminate_row() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-job-fragment-canceled");

    // Seed a prior settled indeterminate row for the same job id to verify
    // the early existing-verdict shortcut cannot permanently hide this case.
    db.record_ci_failure_classification(
        CiFailureClassificationInsertInput::builder()
            .product_id(&candidate.product_id)
            .work_item_id(&candidate.work_item_id)
            .pr_url(pr_url)
            .head_sha("sha-job-fragment-canceled")
            .check_name("buildkite/mono/bazel-build-test")
            .build_id("40016")
            .job_id("job-canceled")
            .verdict("indeterminate")
            .decision("dispatch_fix")
            .signal_label("no infrastructure signal")
            .build(),
    )
    .unwrap();

    let _mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40016,
            branch: "feature/test".into(),
            state: "canceled".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40016".into(),
            created_at: None,
            jobs: vec![BuildkiteJob {
                id: "job-canceled".into(),
                step_key: Some("bazel-build-test".into()),
                outcome: JobOutcome {
                    state: "canceled".into(),
                    exit_status: None,
                    signal_reason: None,
                },
                retry: JobRetry::default(),
                ..Default::default()
            }],
        }),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-job-fragment-canceled", bk_failure(40016, "job-canceled"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(flagged);
    let classifications = db.list_active_ci_infra_classifications().unwrap();
    assert_eq!(classifications.len(), 1);
    assert_eq!(
        classifications[0].matched_signature.as_deref(),
        Some(boss_ci_log_reader::incomplete_build::SIGNATURE)
    );
    assert_eq!(
        classifications[0].job_id,
        "build:https://buildkite.com/spinyfin/mono/builds/40016"
    );
    let excerpt = classifications[0].log_excerpt.as_deref().unwrap();
    assert!(excerpt.contains("Build 40016 state=canceled"), "{excerpt}");
    assert!(excerpt.contains("state=canceled"), "{excerpt}");
}

#[tokio::test]
async fn job_fragment_with_genuinely_failed_command_is_not_classified_as_incomplete_build() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-job-fragment-failed");
    let _mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40017,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40017".into(),
            created_at: None,
            jobs: vec![failed_job("job-failed", "bazel-build-test", "rascal")],
        }),
        logs: HashMap::from([("job-failed".into(), ARG_TOO_LONG_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(pr_url, "sha-job-fragment-failed", bk_failure(40017, "job-failed"));
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(flagged);
    assert!(
        db.list_active_ci_infra_classifications().unwrap().is_empty(),
        "genuinely failed command behind a job-fragment URL must not be classified as incomplete build"
    );
}

#[tokio::test]
async fn failed_trigger_beside_failing_script_is_not_retried() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "sha-trigger-script");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            commit: String::new(),
            number: 40018,
            branch: "feature/test".into(),
            state: "failed".into(),
            web_url: "https://buildkite.com/spinyfin/mono/builds/40018".into(),
            created_at: None,
            jobs: vec![
                failed_job("job-script", "bazel-build-test", "rascal"),
                BuildkiteJob {
                    id: "job-trigger".into(),
                    job_type: "trigger".into(),
                    name: Some("trigger-downstream".into()),
                    step_key: Some("trigger-downstream".into()),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: None,
                        signal_reason: None,
                    },
                    retry: JobRetry::default(),
                    ..Default::default()
                },
            ],
        }),
        logs: HashMap::from([("job-script".into(), DISK_FULL_LOG.into())]),
        ..Default::default()
    });

    let (probe, failures) = failing_probe(
        pr_url,
        "sha-trigger-script",
        RequiredCheckFailure {
            name: "buildkite/mono".into(),
            conclusion: "FAILURE".into(),
            target_url: "https://buildkite.com/spinyfin/mono/builds/40018".into(),
            provider: CiProvider::Buildkite,
            provider_job_id: None,
            job_key: None,
        },
    );
    let pub_on = FlagPublisher::infra(true);
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
    crate::ci_watch::ci_log_reader_hooks::reset();

    assert!(
        !flagged,
        "infra retry of the script job must not spawn a CI-fix revision"
    );
    assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-script"]);
    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    assert!(records.iter().any(|r| r.job_id == "job-script" && r.is_auto_retry()));
    assert!(
        records.iter().all(|r| r.job_id != "job-trigger"),
        "a failed trigger must not be classified or retried as a script job: {records:?}"
    );
}

fn exit_34_log_with_prefix_pushed_out_of_the_tail() -> String {
    let progress: String = (0..LOG_TAIL_LINES)
        .map(|n| format!("[{n} / 20,000] Compiling Rust rlib //pkg{n}:lib; 3s remote\n"))
        .collect();
    format!("{EXIT_34_LOG}{progress}ERROR: Build did NOT complete successfully\n")
}

#[tokio::test]
async fn early_exit_34_before_the_tail_retries_only_when_early_failure_lines_is_on() {
    let log = exit_34_log_with_prefix_pushed_out_of_the_tail();
    assert!(
        !crate::ci_log_reader::tail_lines(&log, LOG_TAIL_LINES).contains("(Exit 34)"),
        "the tail-only window must not contain the (Exit 34) line this test relies on"
    );

    async fn run(log: &str, early_on: bool) -> (InfraTriageOutcome, Vec<String>, Vec<Option<String>>) {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let sha = if early_on { "sha-early-on" } else { "sha-early-off" };
        let candidate = setup_in_review_chore(&db, pr_url, sha);
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40034,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40034".into(),
                created_at: None,
                jobs: vec![failed_job("job-34", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-34".into(), log.to_owned())]),
            ..Default::default()
        });
        let publisher = if early_on {
            FlagPublisher::infra(true).with_early_failure_lines()
        } else {
            FlagPublisher::infra(true)
        };
        let failures = vec![bk_failure(40034, "job-34")];
        let outcome =
            triage_infra_failures_before_dispatch(&db, &publisher, &candidate, sha, &failures, mock_factory).await;
        crate::ci_watch::ci_log_reader_hooks::reset();
        let retried = mock.lock().unwrap().retried_jobs.clone();
        let signatures = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.matched_signature)
            .collect();
        (outcome, retried, signatures)
    }

    let (on_outcome, on_retried, on_sigs) = run(&log, true).await;
    assert_eq!(on_outcome, InfraTriageOutcome::HandledByInfraRetry);
    assert_eq!(on_retried, vec!["job-34".to_owned()]);
    assert_eq!(
        on_sigs.first().and_then(|s| s.as_deref()),
        Some("bazel_exit_34"),
        "flag-on path must classify from the full log: {on_sigs:?}"
    );

    let (off_outcome, off_retried, off_sigs) = run(&log, false).await;
    assert!(
        matches!(off_outcome, InfraTriageOutcome::FallbackToFix { .. }),
        "flag-off tail must not retry an (Exit 34) that sits above the tail: {off_outcome:?}"
    );
    assert!(off_retried.is_empty(), "flag-off must not retry: {off_retried:?}");
    assert!(
        off_sigs.iter().all(|s| s.as_deref() != Some("bazel_exit_34")),
        "flag-off tail must not see bazel_exit_34: {off_sigs:?}"
    );
}

#[test]
fn infra_retry_flag_name_matches_the_registered_constant() {
    assert_eq!(CI_INFRA_FAILURE_RETRY_FLAG, "ci_infra_failure_retry");
    assert!(
        boss_feature_flags::REGISTRY
            .iter()
            .any(|spec| spec.name == CI_INFRA_FAILURE_RETRY_FLAG),
        "ci_infra_failure_retry must be a registered feature-flag name"
    );
    assert_eq!(
        CI_CLASSIFIER_EARLY_FAILURE_LINES_FLAG,
        "ci_classifier_early_failure_lines"
    );
    assert!(
        boss_feature_flags::REGISTRY
            .iter()
            .any(|spec| spec.name == CI_CLASSIFIER_EARLY_FAILURE_LINES_FLAG),
        "ci_classifier_early_failure_lines must be a registered feature-flag name"
    );
}

#[tokio::test]
async fn flaky_test_history_changes_the_label_without_granting_an_infra_retry() {
    for enabled in [false, true] {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "test-head");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                number: 32182,
                jobs: vec![BuildkiteJob {
                    id: "failed-test".into(),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(1),
                        signal_reason: None,
                    },
                    ..Default::default()
                }],
                ..Default::default()
            }),
            logs: HashMap::from([(
                "failed-test".into(),
                "FAIL: //pkg:test (Exit 1)\nassertion failed".into(),
            )]),
            passing_test_evidence: Some(TestPassEvidence::same_commit_only(
                "//pkg:test",
                "//pkg:test PASSED in build 32181, commit=same-head",
            )),
            ..Default::default()
        });
        let (probe, failures) = failing_probe(pr_url, "test-head", bk_failure(32182, "failed-test"));
        let mut publisher = FlagPublisher::infra(true);
        publisher.test_history_enabled = enabled;
        assert!(
            on_ci_failure_detected(
                &db,
                &publisher,
                &StaticPrStateChecker(PrOpenState::Open),
                &candidate,
                &probe,
                &failures,
            )
            .await
        );
        crate::ci_watch::ci_log_reader_hooks::reset();
        assert!(mock.lock().unwrap().retried_jobs.is_empty());
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        let record = records.iter().find(|r| r.job_id == "failed-test").unwrap();
        assert_eq!(record.verdict, if enabled { "flaky" } else { "deterministic" });
        assert_eq!(record.decision, "dispatch_fix");
        if enabled {
            assert!(
                record
                    .log_excerpt
                    .as_deref()
                    .unwrap()
                    .contains("build 32181, commit=same-head")
            );
        }
        let mut concrete = false;
        let mut unclear = Vec::new();
        record_settled_existing_verdict(record, &mut concrete, &mut unclear);
        assert!(concrete);
        assert!(unclear.is_empty());
        assert!(db.list_active_ci_infra_classifications().unwrap().is_empty());
    }
}

#[tokio::test]
async fn other_commit_pass_stays_deterministic_and_does_not_grant_an_infra_retry() {
    let (_dir, db) = open_temp_db();
    let pr_url = "https://github.com/spinyfin/mono/pull/4299";
    let candidate = setup_in_review_chore(&db, pr_url, "test-head");
    let mock = install_mock(MockBuildkiteState {
        build: Some(BuildkiteBuild {
            number: 32182,
            jobs: vec![BuildkiteJob {
                id: "failed-test".into(),
                outcome: JobOutcome {
                    state: "failed".into(),
                    exit_status: Some(1),
                    signal_reason: None,
                },
                ..Default::default()
            }],
            ..Default::default()
        }),
        logs: HashMap::from([(
            "failed-test".into(),
            "FAIL: //pkg:test (Exit 1)\nassertion failed".into(),
        )]),
        passing_test_evidence: Some(TestPassEvidence::other_commit_only(
            "//pkg:test",
            "//pkg:test PASSED in build 32181, commit=other-pr",
        )),
        ..Default::default()
    });
    let (probe, failures) = failing_probe(pr_url, "test-head", bk_failure(32182, "failed-test"));
    let mut publisher = FlagPublisher::infra(true);
    publisher.test_history_enabled = true;
    assert!(
        on_ci_failure_detected(
            &db,
            &publisher,
            &StaticPrStateChecker(PrOpenState::Open),
            &candidate,
            &probe,
            &failures,
        )
        .await
    );
    crate::ci_watch::ci_log_reader_hooks::reset();
    assert!(mock.lock().unwrap().retried_jobs.is_empty());
    assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
    let records = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap();
    let record = records.iter().find(|r| r.job_id == "failed-test").unwrap();
    assert_eq!(record.verdict, "deterministic");
    assert_eq!(record.decision, "dispatch_fix");
    let excerpt = record.log_excerpt.as_deref().unwrap();
    assert!(
        excerpt.contains("Baseline context from a different commit:"),
        "{excerpt}"
    );
    assert!(excerpt.contains("commit=other-pr"), "{excerpt}");
    assert!(!excerpt.contains("Contradicting passing results:"), "{excerpt}");
    let mut concrete = false;
    let mut unclear = Vec::new();
    record_settled_existing_verdict(record, &mut concrete, &mut unclear);
    assert!(concrete);
    assert!(unclear.is_empty());
    assert!(db.list_active_ci_infra_classifications().unwrap().is_empty());
}

#[tokio::test]
async fn ci_env_connect_failure_triage_retries_only_when_flag_is_on() {
    let log = "[ci-env] the remote executor at rbe.local port 50051 did not accept a connection within 5s; retrying in 19s (19s of the 180s retry window remaining)\n^^^ +++\n[ci-env] error: the remote executor at rbe.local port 50051 did not accept a connection within 5s after a 180s retry window\n^^^ +++\n🚨 Error: The command exited with status 1\n--- Running global post-command hook\n";
    for enabled in [true, false] {
        let (_dir, db) = open_temp_db();
        let candidate = setup_in_review_chore(&db, "https://github.com/spinyfin/mono/pull/4299", "connect-head");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                number: 43590,
                jobs: vec![failed_job("job-connect", "bazel-build-test", "rascal")],
                ..Default::default()
            }),
            logs: HashMap::from([("job-connect".into(), log.into())]),
            ..Default::default()
        });
        let mut publisher = FlagPublisher::infra(true);
        publisher.remote_executor_connect_failure_enabled = enabled;
        let outcome = triage_infra_failures_before_dispatch(
            &db,
            &publisher,
            &candidate,
            "connect-head",
            &[bk_failure(43590, "job-connect")],
            mock_factory,
        )
        .await;
        crate::ci_watch::ci_log_reader_hooks::reset();
        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        let record = records.iter().find(|r| r.job_id == "job-connect").unwrap();
        if enabled {
            assert_eq!(outcome, InfraTriageOutcome::HandledByInfraRetry);
            assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-connect"]);
            assert_eq!(record.verdict, "infra");
            assert_eq!(
                record.matched_signature.as_deref(),
                Some("remote_execution_unavailable")
            );
        } else {
            assert!(
                matches!(outcome, InfraTriageOutcome::FallbackToFix { .. }),
                "{outcome:?}"
            );
            assert!(mock.lock().unwrap().retried_jobs.is_empty());
            assert_eq!(record.verdict, "indeterminate");
        }
    }
}
