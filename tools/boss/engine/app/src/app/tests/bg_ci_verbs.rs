//! Integration tests for background coordinator CI job log read and
//! infrastructure-classified job retry verbs (`ReadCiJobLog`, `RetryCiJob`).

use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use boss_ci_log_reader::{BuildkiteBuild, BuildkiteJob, CiLogReader, JobOutcome, JobRetry, TestPassEvidence};
use boss_engine_merge_poller::{
    OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};
use boss_github::{CiProvider, RequiredCheckFailure};
use boss_protocol::{GatekeeperActionKind, Task};
use boss_work_db::gatekeeper_guard::GatekeeperBinding;
use rusqlite::params;
use serde_json::{Value, json};

use super::background_confinement::child_requests;
use super::*;

struct StubMergeProbe {
    probes: Arc<StdMutex<std::collections::HashMap<String, PrLifecycleProbe>>>,
}

#[async_trait]
impl MergeProbe for StubMergeProbe {
    async fn probe(&self, pr_url: &str) -> anyhow::Result<PrLifecycleProbe> {
        self.probes
            .lock()
            .unwrap()
            .get(pr_url)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown PR in stub probe: {pr_url}"))
    }
}

struct StubCiLogReader {
    behavior: Arc<ReaderBehavior>,
    log: String,
    build: Option<BuildkiteBuild>,
    retry_calls: Arc<AtomicUsize>,
    retried_job_ids: Arc<StdMutex<Vec<String>>>,
}

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct ReaderBehavior {
    metadata_missing: std::sync::atomic::AtomicBool,
    retry_delay: bool,
    retry_error: bool,
    retry_not_allowed: bool,
    ci_clean: bool,
    ci_in_flight: bool,
    #[builder(default)]
    per_job_logs: std::collections::HashMap<String, String>,
    #[builder(default)]
    fail_retry_job_ids: std::collections::HashSet<String>,
    test_pass_evidence: Option<TestPassEvidence>,
    #[builder(default)]
    forbid_history: bool,
    on_retry: StdMutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

#[async_trait]
impl CiLogReader for StubCiLogReader {
    async fn read_log_tail(&self, job_id: &str, n_lines: usize) -> anyhow::Result<String> {
        let log = self
            .behavior
            .per_job_logs
            .get(job_id)
            .map(String::as_str)
            .unwrap_or(&self.log);
        Ok(boss_ci_log_reader::tail_lines(log, n_lines))
    }

    async fn read_log_full(&self, job_id: &str) -> anyhow::Result<String> {
        Ok(self
            .behavior
            .per_job_logs
            .get(job_id)
            .cloned()
            .unwrap_or_else(|| self.log.clone()))
    }

    async fn read_build_record(&self) -> anyhow::Result<Option<BuildkiteBuild>> {
        anyhow::ensure!(
            !self.behavior.metadata_missing.load(Ordering::SeqCst),
            "metadata unavailable"
        );
        Ok(self.build.clone())
    }

    async fn test_pass_evidence(&self, _job_id: &str, _targets: &[String]) -> anyhow::Result<Option<TestPassEvidence>> {
        assert!(!self.behavior.forbid_history, "refusal must not query provider history");
        Ok(self.behavior.test_pass_evidence.clone())
    }

    async fn retry_job(&self, job_id: &str) -> anyhow::Result<String> {
        self.retry_calls.fetch_add(1, Ordering::SeqCst);
        self.retried_job_ids.lock().unwrap().push(job_id.to_owned());
        if let Some(hook) = &*self.behavior.on_retry.lock().unwrap() {
            hook();
        }
        if self.behavior.retry_delay {
            // Never completes; the handler's provider-call timeout is what
            // settles this case. Paired with `start_paused` so virtual time
            // advances instead of waiting out the real 20s bound.
            std::future::pending::<()>().await;
        }
        anyhow::ensure!(!self.behavior.retry_error, "provider refused retry");
        anyhow::ensure!(
            !self.behavior.fail_retry_job_ids.contains(job_id),
            "provider refused retry for {job_id}"
        );
        anyhow::ensure!(!self.behavior.retry_not_allowed, "job is not retryable");
        Ok(format!("https://buildkite.com/spinyfin/mono/builds/500#{job_id}-retry"))
    }

    async fn retrigger(&self, _id: &str) -> anyhow::Result<String> {
        self.retry_calls.fetch_add(1, Ordering::SeqCst);
        self.retried_job_ids.lock().unwrap().push("rebuild".into());
        Ok("https://buildkite.com/spinyfin/mono/builds/501".into())
    }

    fn worker_cli_invocation_hint(&self, job_id: &str) -> String {
        format!("bk job log {job_id}")
    }
}

fn placeholder_outcome(decision: &str) -> Value {
    json!({
        "situation": "A worker requested help.",
        "decision": decision,
        "reason": "The recorded evidence supports this resolution.",
        "actions": ["Applied the resolution."]
    })
}

fn failing_probe(pr_url: &str, head_sha: &str, failures: Vec<RequiredCheckFailure>) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr_url)
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::Failing { failures },
        }))
        .head_ref_oid(head_sha)
        .labels(vec![])
        .review(PrReviewState::Unknown)
        .build()
}

fn bk_failure(name: &str, job_id: &str) -> RequiredCheckFailure {
    RequiredCheckFailure::builder()
        .name(name)
        .conclusion("FAILURE")
        .target_url(format!("https://buildkite.com/spinyfin/mono/builds/500#{job_id}"))
        .provider(CiProvider::Buildkite)
        .provider_job_id(job_id)
        .build()
}

fn bk_build(jobs: Vec<BuildkiteJob>) -> BuildkiteBuild {
    BuildkiteBuild {
        commit: "fixture-head".into(),
        number: 500,
        branch: "boss/exec_test".into(),
        state: "failed".into(),
        web_url: "https://buildkite.com/spinyfin/mono/builds/500".into(),
        jobs,
    }
}

fn bk_job(id: &str, step_key: &str, agent: &str, exit_status: i64) -> BuildkiteJob {
    BuildkiteJob::builder()
        .id(id)
        .name(format!(":bazel: {step_key}"))
        .step_key(step_key)
        .agent_name(agent)
        .outcome(JobOutcome {
            state: "failed".into(),
            exit_status: Some(exit_status),
            signal_reason: None,
        })
        .retry(JobRetry::default())
        .build()
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct BgCiFixture {
    state: Arc<ServerState>,
    _dir: tempfile::TempDir,
    item: Task,
    pr_url: String,
    probes: Arc<StdMutex<std::collections::HashMap<String, PrLifecycleProbe>>>,
    retry_calls: Arc<AtomicUsize>,
    retried_job_ids: Arc<StdMutex<Vec<String>>>,
    /// Head branch GitHub reports for any inspected PR.
    pr_head: Arc<StdMutex<String>>,
}

impl BgCiFixture {
    fn new(log: &str, failures: Vec<RequiredCheckFailure>, jobs: Vec<BuildkiteJob>) -> Self {
        Self::with_behavior(log, failures, jobs, Arc::new(ReaderBehavior::default()))
    }

    fn with_behavior(
        log: &str,
        failures: Vec<RequiredCheckFailure>,
        jobs: Vec<BuildkiteJob>,
        behavior: Arc<ReaderBehavior>,
    ) -> Self {
        let pr_url = "https://github.com/spinyfin/mono/pull/42".to_owned();
        let other_pr_url = "https://github.com/spinyfin/mono/pull/99".to_owned();
        let mut probes = std::collections::HashMap::new();
        probes.insert(pr_url.clone(), failing_probe(&pr_url, "sha-head-42", failures.clone()));
        probes.insert(
            other_pr_url.clone(),
            failing_probe(&other_pr_url, "sha-head-99", failures),
        );

        if behavior.ci_clean || behavior.ci_in_flight {
            let ci = if behavior.ci_clean {
                OpenPrCiStatus::Clean
            } else {
                OpenPrCiStatus::InFlight
            };
            for probe in probes.values_mut() {
                probe.state = PrLifecycleState::Open(OpenPrStatus {
                    mergeability: OpenPrMergeability::Clean,
                    ci: ci.clone(),
                });
            }
        }

        let retry_calls = Arc::new(AtomicUsize::new(0));
        let retried_job_ids = Arc::new(StdMutex::new(Vec::new()));
        let log_owned = log.to_owned();
        let build = Some(bk_build(jobs));
        let calls_for_factory = retry_calls.clone();
        let ids_for_factory = retried_job_ids.clone();

        let probes = Arc::new(StdMutex::new(probes));
        let pr_head = Arc::new(StdMutex::new("feature".to_owned()));
        let (state, dir) = test_server_state_with_overrides(ServerStateOverrides {
            merge_probe: Some(Arc::new(StubMergeProbe { probes: probes.clone() })),
            pr_state_checker: Some(Arc::new(worker_reads::HeadBranchChecker(pr_head.clone()))),
            ci_log_reader: Some(Arc::new(move |_provider, _url| {
                Box::new(StubCiLogReader {
                    behavior: behavior.clone(),
                    log: log_owned.clone(),
                    build: build.clone(),
                    retry_calls: calls_for_factory.clone(),
                    retried_job_ids: ids_for_factory.clone(),
                })
            })),
            ..Default::default()
        });

        let product = boss_engine_runtime::test_support::create_test_product_with_repo(
            &state.work_db,
            "mono",
            Some("git@github.com:spinyfin/mono.git"),
        );
        let parent = boss_engine_runtime::test_support::create_test_chore_manual(
            &state.work_db,
            product.id.clone(),
            "Parent chore with PR",
        );
        {
            let conn = state.work_db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'sha-head-42' WHERE id = ?1",
                params![parent.id, pr_url],
            )
            .unwrap();
        }
        // Seed a CI-fix revision under `parent`, mirroring the real blocker scenario
        // where `event.work_item_id` is the revision while the PR lives on the parent.
        let revision = state
            .work_db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&parent.id)
                    .description("Fix failing CI check")
                    .ci_fix(true)
                    .build(),
                &boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open),
            )
            .unwrap();
        let execution = state
            .work_db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                    .status(boss_protocol::ExecutionStatus::Completed)
                    .build(),
            )
            .unwrap();
        {
            let conn = state.work_db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_gatekeeper' WHERE id = ?1",
                [&revision.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, \
                 original_payload_json, task_snapshot_updated_at, task_description_sha256, state, \
                 coordinator_spawn_token, created_at, started_at)
                 VALUES ('gk_ci', ?1, ?2, ?3, 'declared_blocked', '{}', ?4, ?5, 'evaluating', \
                 'spawn-ci', strftime('%s', 'now'), strftime('%s', 'now'))",
                params![
                    revision.id,
                    revision.product_id,
                    execution.id,
                    revision.updated_at,
                    boss_work_db::gatekeeper::task_description_sha256(&revision.description)
                ],
            )
            .unwrap();
        }
        state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
        state.bind_gatekeeper_event(Some(GatekeeperBinding {
            event_id: "gk_ci".into(),
            spawn_token: "spawn-ci".into(),
        }));
        Self {
            state,
            _dir: dir,
            item: revision,
            pr_url,
            probes,
            retry_calls,
            retried_job_ids,
            pr_head,
        }
    }

    async fn send(&self, payload: Value) -> Value {
        child_requests(self.state.clone(), &[payload]).await.remove(0)["payload"].clone()
    }
}

const DISK_FULL_LOG: &str = "\
Runner name: rascal
Runner OS: macOS
ERROR: java.io.IOException: Failed to write to disk_cache (No space left on device)
FAILED: Build did NOT complete successfully
";

const DETERMINISTIC_TEST_LOG: &str = "\
Runner name: empiricist
Runner OS: macOS
FAIL: //tools/boss/engine/app:app_test (Exit 1)
thread 'bg_test' panicked at src/lib.rs:42:5:
assertion `left == right` failed
FAILED: Build did NOT complete successfully
";

#[tokio::test]
async fn confinement_allows_bg_read_and_infra_retry_records_audit_and_allows_resolve() {
    let fx = BgCiFixture::new(
        DISK_FULL_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-disk")],
        vec![bk_job("job-disk", "bazel-build-test", "rascal", 36)],
    );

    // 1. Read using `<repo#n>` shorthand works for background coordinator.
    let read_reply = fx.send(json!({"type": "read_ci_job_log", "pr": "mono#42"})).await;
    assert_eq!(read_reply["type"], "ci_job_log", "{read_reply}");
    assert_eq!(read_reply["log"]["pr_url"], fx.pr_url);
    assert_eq!(read_reply["log"]["job_id"], "job-disk");
    assert_eq!(read_reply["log"]["agent"], "rascal");
    assert_eq!(read_reply["log"]["classification"]["verdict"], "infra");
    assert_eq!(read_reply["log"]["classification"]["matched_signature"], "disk_full");

    // 2. Infra-classified retry succeeds, triggers provider retry, and audits in gatekeeper digest.
    let retry_reply = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "Host rascal hit ENOSPC"
        }))
        .await;
    assert_eq!(retry_reply["type"], "ci_job_retried", "{retry_reply}");
    assert_eq!(retry_reply["receipt"]["job_id"], "job-disk");
    assert_eq!(retry_reply["receipt"]["retry_job_id"], "job-disk-retry");
    assert_eq!(retry_reply["receipt"]["classification_verdict"], "infra");
    assert_eq!(retry_reply["receipt"]["matched_signature"], "disk_full");
    assert!(retry_reply["receipt"]["gatekeeper_action_id"].as_str().is_some());
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["job-disk".to_owned()]);

    // 3. Audit entry appears in gatekeeper digest with reason and evidence.
    let digest = fx.state.work_db.gatekeeper_digest(None, 10).unwrap();
    let actions = &digest
        .events
        .iter()
        .find(|e| e.event.id == "gk_ci")
        .expect("gk_ci in digest")
        .actions;
    let retry_action = actions
        .iter()
        .find(|a| a.action_kind == GatekeeperActionKind::RetryCiJob)
        .expect("retry_ci_job action audited in gatekeeper digest");
    let detail: Value = serde_json::from_str(&retry_action.detail_json).unwrap();
    assert_eq!(detail["reason"], "Host rascal hit ENOSPC");
    assert!(detail["evidence"].as_str().unwrap().contains("No space left on device"));
    let summary = retry_action.detail_summary().unwrap();
    assert!(summary.contains("Host rascal hit ENOSPC"), "{summary}");
    assert!(summary.contains("No space left on device"), "{summary}");

    // 4. Background coordinator can resolve the blocker event without escalating.
    let resolve_reply = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Retried disk-full Buildkite job"),
            "resolution": {"outcome": "answer"}
        }))
        .await;
    assert_eq!(resolve_reply["type"], "gatekeeper_event", "{resolve_reply}");
    let updated = fx.state.work_db.get_work_item(&fx.item.id).unwrap();
    let (boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task)) = updated else {
        panic!("expected task");
    };
    assert_eq!(task.status, boss_protocol::TaskStatus::InReview);
    assert_eq!(task.blocked_reason, None);
}

#[tokio::test]
async fn confinement_refuses_non_infra_retry_for_background_coordinator() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-det")],
        vec![bk_job("job-det", "bazel-build-test", "empiricist", 1)],
    );

    // Read still works and returns the failing Bazel target + deterministic verdict.
    let read_reply = fx
        .send(json!({"type": "read_ci_job_log", "pr": "mono#42", "job": "bazel-build-test"}))
        .await;
    assert_eq!(read_reply["type"], "ci_job_log", "{read_reply}");
    assert_eq!(read_reply["log"]["classification"]["verdict"], "deterministic");
    assert_eq!(
        read_reply["log"]["targets"][0]["label"],
        "//tools/boss/engine/app:app_test"
    );

    // Retry is refused for background coordinator and never invokes Buildkite.
    let retry_reply = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "trying anyway"
        }))
        .await;
    assert_eq!(retry_reply["type"], "gatekeeper_rejected", "{retry_reply}");
    assert_eq!(retry_reply["reason"], "non_infra_failure", "{retry_reply}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // No retry audit row was written.
    let actions = fx.state.work_db.list_gatekeeper_actions_for_event("gk_ci").unwrap();
    assert!(
        !actions
            .iter()
            .any(|a| a.action_kind == GatekeeperActionKind::RetryCiJob)
    );
}

/// A long `--keep_going` build log (shape of mono#4686's linux
/// `bazel-build-test` job) whose only failed actions ended in Bazel exit 34,
/// printed more than the classifier's trailing window before the generic
/// `ERROR: Build did NOT complete successfully` summary.
fn early_exit_34_log() -> String {
    let mut log = String::from(
        "--- [bazel-build] building and checking Clippy\n\
ERROR: /var/lib/buildkite-agent/builds/zoologist-2/spinyfin/mono/tools/boss/engine/driver/BUILD.bazel:5:13: Compiling Rust rlib //tools/boss/engine/driver:driver (Rustc) failed: (Exit 34): Multiple errors during bulk transfer: io.grpc.StatusRuntimeException: DEADLINE_EXCEEDED: CallOptions deadline exceeded after 59.999926149s.\n\
ERROR: /var/lib/buildkite-agent/builds/zoologist-2/spinyfin/mono/tools/boss/engine/driver/BUILD.bazel:40:10: Compiling Rust bin //tools/boss/engine/driver:driver_test (Rustc) failed: (Exit 34): Multiple errors during bulk transfer: Missing digest: 2e5308e375ddf1fc139c646e0826b73a92fcd65c9e5037e171f46dc622a3f8f8/4793476\n",
    );
    for n in 0..boss_ci_log_reader::transient::LOG_TAIL_LINES {
        log.push_str(&format!("[{n} / 20,000] Compiling Rust rlib //pkg{n}:lib; 3s remote\n"));
    }
    log.push_str("INFO: Elapsed time: 912.114s\nERROR: Build did NOT complete successfully\n^^^ +++\n[bazel-build] build/Clippy FAILED\n");
    log
}

#[tokio::test]
async fn exit_34_targets_far_above_the_build_summary_are_retried_as_infra() {
    let fx = BgCiFixture::new(
        &early_exit_34_log(),
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-34")],
        vec![bk_job("job-34", "bazel-build-test", "zoologist-2", 1)],
    );

    let read_reply = fx
        .send(json!({"type": "read_ci_job_log", "pr": "mono#42", "job": "bazel-build-test"}))
        .await;
    assert_eq!(read_reply["type"], "ci_job_log", "{read_reply}");
    assert_eq!(read_reply["log"]["classification"]["verdict"], "infra", "{read_reply}");
    assert_eq!(
        read_reply["log"]["classification"]["matched_signature"],
        "bazel_exit_34"
    );

    let retry_reply = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "every failed target hit Bazel exit 34 remote transfer errors"
        }))
        .await;
    assert_eq!(retry_reply["type"], "ci_job_retried", "{retry_reply}");
    assert_eq!(retry_reply["receipt"]["matched_signature"], "bazel_exit_34");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn bg_retry_enforces_per_pr_job_hourly_rate_limit() {
    let fx = BgCiFixture::new(
        DISK_FULL_LOG,
        vec![
            bk_failure("buildkite/mono/bazel-build-test", "job-a"),
            bk_failure("buildkite/mono/checks", "job-b"),
        ],
        vec![
            bk_job("job-a", "bazel-build-test", "rascal", 36),
            bk_job("job-b", "checks", "rascal", 36),
        ],
    );

    // First retry of job-a succeeds.
    let first = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "disk full"
        }))
        .await;
    assert_eq!(first["type"], "ci_job_retried", "{first}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);

    // Second retry of the same PR/job within the hour is rate-limited.
    let second = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "disk full again"
        }))
        .await;
    assert_eq!(second["type"], "gatekeeper_rejected", "{second}");
    assert_eq!(second["reason"], "rate_limited", "{second}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);

    // Different job on the same PR is allowed independently.
    let other_job = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "checks",
            "reason": "disk full on checks job"
        }))
        .await;
    assert_eq!(other_job["type"], "ci_job_retried", "{other_job}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn kill_switch_blocks_bg_ci_verbs_and_scope_blocks_unrelated_pr() {
    let fx = BgCiFixture::new(
        DISK_FULL_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-disk")],
        vec![bk_job("job-disk", "bazel-build-test", "rascal", 36)],
    );

    // Unrelated PR #99 is outside active event scope.
    let wrong_pr = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#99",
            "job": "bazel-build-test",
            "reason": "unrelated PR"
        }))
        .await;
    assert_eq!(wrong_pr["type"], "gatekeeper_rejected", "{wrong_pr}");
    assert_eq!(wrong_pr["reason"], "scope", "{wrong_pr}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // Flipping kill-switch off blocks both read and retry for background coordinator.
    fx.state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_CI_VERBS_FLAG, false)
        .unwrap();
    let denied_read = fx.send(json!({"type": "read_ci_job_log", "pr": "mono#42"})).await;
    assert_eq!(denied_read["type"], "worker_tier_denied", "{denied_read}");
    let denied_retry = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "kill switch off"
        }))
        .await;
    assert_eq!(denied_retry["type"], "worker_tier_denied", "{denied_retry}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // Non-background caller can still read & retry even with the bg kill-switch off.
    fx.state.set_bg_coordinator_pid(None);
    let caller_read = fx.send(json!({"type": "read_ci_job_log", "pr": "mono#42"})).await;
    assert_eq!(caller_read["type"], "ci_job_log", "{caller_read}");
    let caller_retry = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "non-background retry"
        }))
        .await;
    assert_eq!(caller_retry["type"], "ci_job_retried", "{caller_retry}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn bg_retry_without_active_event_is_denied() {
    let fx = BgCiFixture::new(
        DISK_FULL_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-disk")],
        vec![bk_job("job-disk", "bazel-build-test", "rascal", 36)],
    );
    fx.state.bind_gatekeeper_event(None);
    let reply = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "no event"
        }))
        .await;
    assert_eq!(reply["type"], "worker_tier_denied", "{reply}");
    assert_eq!(reply["denial"]["reason"], "background_event_required", "{reply}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn bg_retry_reuses_stored_ci_failure_classification_verdict() {
    // Log has no inline signature, but `ci_failure_classifications` already recorded
    // an `infra` verdict for `(parent, head_sha, job-stored)`.
    let fx = BgCiFixture::new(
        "build exited without specific text\n",
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-stored")],
        vec![bk_job("job-stored", "bazel-build-test", "rascal", 1)],
    );
    let parent_id = fx.item.parent_task_id.clone().expect("parent task");
    fx.state
        .work_db
        .record_ci_failure_classification(
            boss_work_db::CiFailureClassificationInsertInput::builder()
                .product_id(fx.item.product_id.clone())
                .work_item_id(parent_id)
                .pr_url(fx.pr_url.clone())
                .head_sha("sha-head-42")
                .check_name("buildkite/mono/bazel-build-test")
                .build_id("500")
                .job_id("job-stored")
                .host("rascal")
                .verdict("infra")
                .decision("fallback_retry_limit")
                .matched_signature("disk_full")
                .signal_label("disk full")
                .log_excerpt("No space left on device")
                .build(),
        )
        .unwrap();

    let read_reply = fx
        .send(json!({"type": "read_ci_job_log", "pr": "mono#42", "job": "bazel-build-test"}))
        .await;
    assert_eq!(read_reply["type"], "ci_job_log", "{read_reply}");
    assert_eq!(read_reply["log"]["classification"]["verdict"], "infra");
    assert_eq!(read_reply["log"]["classification"]["source"], "stored");
    assert_eq!(read_reply["log"]["classification"]["matched_signature"], "disk_full");

    let retry_reply = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "stored infra classification after same-host retry"
        }))
        .await;
    assert_eq!(retry_reply["type"], "ci_job_retried", "{retry_reply}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
}

mod retry_safety {
    use super::*;

    fn fixture(behavior: Arc<ReaderBehavior>) -> BgCiFixture {
        BgCiFixture::with_behavior(
            DISK_FULL_LOG,
            vec![bk_failure("buildkite/mono/bazel-build-test", "job-disk")],
            vec![bk_job("job-disk", "bazel-build-test", "rascal", 36)],
            behavior,
        )
    }

    async fn retry(fx: &BgCiFixture) -> Value {
        fx.send(json!({"type": "retry_ci_job", "pr": "mono#42", "job": "bazel-build-test", "reason": "Disk full"}))
            .await
    }

    async fn resolve(fx: &BgCiFixture) -> Value {
        fx.send(json!({"type": "resolve_gatekeeper_event", "event_id": "gk_ci", "outcome": placeholder_outcome("Retry handled CI"), "resolution": {"outcome": "answer"}})).await
    }

    fn retry_status(fx: &BgCiFixture) -> String {
        fx.state.work_db.connect().unwrap().query_row(
        "SELECT json_extract(detail_json, '$.status') FROM gatekeeper_actions WHERE action_kind = 'retry_ci_job' AND gatekeeper_event_id = 'gk_ci'",
        [], |row| row.get(0)).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_after_acceptance_keeps_pending_reservation_and_blocks_resolution() {
        let fx = fixture(Arc::new(ReaderBehavior {
            retry_delay: true,
            ..Default::default()
        }));
        let reply = retry(&fx).await;
        assert_eq!(reply["type"], "work_error", "{reply}");
        assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
        assert_eq!(retry_status(&fx), "pending");
        assert_ne!(resolve(&fx).await["type"], "gatekeeper_event");
        let again = retry(&fx).await;
        assert!(again.to_string().contains("rate_limited"), "{again}");
        assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn definite_provider_failure_records_failed_and_blocks_resolution() {
        let fx = fixture(Arc::new(ReaderBehavior {
            retry_error: true,
            ..Default::default()
        }));
        assert_eq!(retry(&fx).await["type"], "work_error");
        assert_eq!(retry_status(&fx), "failed");
        assert_ne!(resolve(&fx).await["type"], "gatekeeper_event");
    }

    #[tokio::test]
    async fn superseded_event_still_records_provider_success() {
        let behavior = Arc::new(ReaderBehavior::default());
        let fx = fixture(behavior.clone());
        let db_path = fx.state.work_db.connect().unwrap().path().unwrap().to_owned();
        *behavior.on_retry.lock().unwrap() = Some(Box::new(move || {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let status: String = conn.query_row("SELECT json_extract(detail_json, '$.status') FROM gatekeeper_actions WHERE gatekeeper_event_id = 'gk_ci' AND action_kind = 'retry_ci_job'", [], |row| row.get(0)).unwrap();
            assert_eq!(status, "pending", "reservation must precede provider side effects");
            conn.execute("UPDATE gatekeeper_events SET state = 'resolved', disposition = 'superseded_by_operator' WHERE id = 'gk_ci'", []).unwrap();
        }));
        let reply = retry(&fx).await;
        assert_eq!(reply["type"], "ci_job_retried", "{reply}");
        assert_eq!(retry_status(&fx), "succeeded");
        assert_ne!(resolve(&fx).await["type"], "gatekeeper_event");
    }

    #[tokio::test]
    async fn metadata_failure_cannot_change_rate_limit_identity() {
        let behavior = Arc::new(ReaderBehavior::default());
        let fx = fixture(behavior.clone());
        behavior.metadata_missing.store(true, Ordering::SeqCst);
        assert_ne!(retry(&fx).await["type"], "ci_job_retried");
        behavior.metadata_missing.store(false, Ordering::SeqCst);
        assert_eq!(retry(&fx).await["type"], "ci_job_retried");
        behavior.metadata_missing.store(true, Ordering::SeqCst);
        assert_ne!(retry(&fx).await["type"], "ci_job_retried");
        behavior.metadata_missing.store(false, Ordering::SeqCst);
        let again = retry(&fx).await;
        assert!(again.to_string().contains("rate_limited"), "{again}");
        assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn build_only_check_selects_second_job_and_rejects_unknown_key() {
        let failure = RequiredCheckFailure::builder()
            .name("buildkite/mono/second")
            .conclusion("FAILURE")
            .target_url("https://buildkite.com/spinyfin/mono/builds/500")
            .provider(CiProvider::Buildkite)
            .build();
        let fx = BgCiFixture::new(
            DISK_FULL_LOG,
            vec![failure],
            vec![
                bk_job("first-id", "first", "rascal", 36),
                bk_job("second-id", "second", "rascal", 36),
            ],
        );
        let reply = fx
            .send(json!({"type": "retry_ci_job", "pr": "mono#42", "job": "second", "reason": "Disk full"}))
            .await;
        assert_eq!(reply["receipt"]["job_id"], "second-id", "{reply}");
        assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["second-id"]);
        let ambiguous = RequiredCheckFailure::builder()
            .name("buildkite/mono/shared")
            .conclusion("FAILURE")
            .target_url("https://buildkite.com/spinyfin/mono/builds/500")
            .provider(CiProvider::Buildkite)
            .build();
        let ambiguous_fx = BgCiFixture::new(
            DISK_FULL_LOG,
            vec![ambiguous],
            vec![bk_job("a", "shared", "rascal", 36), bk_job("b", "shared", "rascal", 36)],
        );
        let reply = ambiguous_fx
            .send(json!({"type": "retry_ci_job", "pr": "mono#42", "job": "shared", "reason": "Disk full"}))
            .await;
        assert!(reply.to_string().contains("matched 2"), "{reply}");
        assert_eq!(ambiguous_fx.retry_calls.load(Ordering::SeqCst), 0);
        let unknown = RequiredCheckFailure::builder()
            .name("buildkite/mono/missing")
            .job_key("missing")
            .conclusion("FAILURE")
            .target_url("https://buildkite.com/spinyfin/mono/builds/500")
            .provider(CiProvider::Buildkite)
            .build();
        let fx = BgCiFixture::new(
            DISK_FULL_LOG,
            vec![unknown],
            vec![bk_job("first-id", "first", "rascal", 36)],
        );
        assert_ne!(
            fx.send(json!({"type": "retry_ci_job", "pr": "mono#42", "job": "missing", "reason": "Disk full"}))
                .await["type"],
            "ci_job_retried"
        );
        assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn execution_only_pr_cannot_resolve_blocker_without_card() {
        let fx = fixture(Arc::new(ReaderBehavior::default()));
        {
            let conn = fx.state.work_db.connect().unwrap();
            conn.execute("UPDATE work_executions SET pr_url = ?1 WHERE id = (SELECT execution_id FROM gatekeeper_events WHERE id = 'gk_ci')", [&fx.pr_url]).unwrap();
            conn.execute(
                "UPDATE tasks SET pr_url = NULL WHERE product_id = ?1",
                [&fx.item.product_id],
            )
            .unwrap();
            conn.execute("UPDATE tasks SET kind = 'chore' WHERE id = ?1", [&fx.item.id])
                .unwrap();
        }
        assert_eq!(retry(&fx).await["type"], "ci_job_retried");
        assert_ne!(resolve(&fx).await["type"], "gatekeeper_event");
        let detail = fx.state.work_db.gatekeeper_event_detail("gk_ci").unwrap();
        assert_eq!(detail.event.state, boss_protocol::GatekeeperEventState::Evaluating);
    }
}

fn build_failure() -> RequiredCheckFailure {
    RequiredCheckFailure::builder()
        .name("buildkite/mono")
        .conclusion("FAILURE")
        .target_url("https://buildkite.com/spinyfin/mono/builds/500")
        .provider(CiProvider::Buildkite)
        .build()
}

#[tokio::test]
async fn no_failed_job_build_returns_metadata_rebuilds_and_limits_aliases() {
    let mut passed = bk_job("job-passed", "test", "host", 0);
    passed.outcome.state = "passed".into();
    let fx = BgCiFixture::new("", vec![build_failure()], vec![passed]);
    let log = fx.send(json!({"type": "read_ci_job_log", "pr": "mono#42"})).await;
    assert_eq!(log["type"], "ci_job_log", "{log}");
    assert_eq!(log["log"]["classification"]["verdict"], "infra");
    let evidence = log["log"]["classification"]["evidence"].as_str().unwrap();
    assert!(
        evidence.contains("state=failed") && evidence.contains("job-passed") && evidence.contains("state=passed"),
        "{evidence}"
    );
    let conditions = fx.state.work_db.list_active_ci_infra_classifications().unwrap();
    assert_eq!(conditions.len(), 1);
    assert_eq!(
        conditions[0].matched_signature.as_deref(),
        Some("build_without_failed_job")
    );
    let retry = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "No failed command"}))
        .await;
    assert_eq!(retry["type"], "ci_job_retried", "{retry}");
    assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["rebuild"]);
    let duplicate = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "job": "job-passed", "reason": "alias"}))
        .await;
    assert_eq!(duplicate["reason"], "rate_limited", "{duplicate}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
    let actions = fx.state.work_db.list_gatekeeper_actions_for_event("gk_ci").unwrap();
    let action = actions
        .iter()
        .find(|a| a.action_kind == GatekeeperActionKind::RetryCiJob)
        .unwrap();
    assert!(action.detail_json.contains("build_without_failed_job"));
    assert!(action.detail_json.contains("501"));
    let binding = GatekeeperBinding {
        event_id: "gk_ci".into(),
        spawn_token: "spawn-ci".into(),
    };
    let successor = "build:https://buildkite.com/spinyfin/mono/builds/501";
    let successor_scope = boss_ci_log_reader::incomplete_build::scope_from_key(successor);
    let error = fx
        .state
        .work_db
        .check_bg_ci_retry_allowed_for_head(&binding, &fx.pr_url, Some("sha-head-42"), successor, successor_scope)
        .unwrap_err();
    assert!(error.to_string().contains("Rate limit"), "{error}");
    let conn = fx.state.work_db.connect().unwrap();
    conn.execute("UPDATE gatekeeper_actions SET created_at = CAST(strftime('%s','now') AS INTEGER) - 3601 WHERE action_kind = 'retry_ci_job'", []).unwrap();
    drop(conn);
    // Per-head-SHA bound still blocks a repeat rebuild on the same head commit even after an hour.
    let same_head_err = fx
        .state
        .work_db
        .check_bg_ci_retry_allowed_for_head(&binding, &fx.pr_url, Some("sha-head-42"), successor, successor_scope)
        .unwrap_err();
    assert!(same_head_err.to_string().contains("sha-head-42"), "{same_head_err}");
    let same_head_again = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "hour elapsed on same head"}))
        .await;
    assert_eq!(same_head_again["reason"], "rate_limited", "{same_head_again}");
    // Advancing the PR to a new head commit resets the per-head bound.
    fx.probes.lock().unwrap().get_mut(&fx.pr_url).unwrap().head_ref_oid = Some("sha-head-43".into());
    fx.state
        .work_db
        .check_bg_ci_retry_allowed_for_head(&binding, &fx.pr_url, Some("sha-head-43"), successor, successor_scope)
        .unwrap();
    let again = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "new commit pushed"}))
        .await;
    assert_eq!(again["type"], "ci_job_retried", "{again}");
}

#[tokio::test]
async fn no_job_selector_accepts_build_and_step_checks_on_the_same_incomplete_build() {
    let mut canceled = bk_job("job-canceled", "bazel-build-test", "host", 0);
    canceled.outcome.state = "canceled".into();
    canceled.outcome.exit_status = None;
    let fx = BgCiFixture::new(
        "",
        vec![
            build_failure(),
            bk_failure("buildkite/mono/bazel-build-test", "job-canceled"),
        ],
        vec![canceled],
    );
    let reply = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "same build"}))
        .await;
    assert_eq!(reply["type"], "ci_job_retried", "{reply}");
    assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["job-canceled"]);
}

#[tokio::test]
async fn no_failed_job_retries_interrupted_job_and_rebuilds_on_provider_rejection() {
    for reject_job in [false, true] {
        let mut job = bk_job("job-expired", "test", "host", 0);
        job.outcome.state = "expired".into();
        job.outcome.exit_status = None;
        let fx = BgCiFixture::with_behavior(
            "",
            vec![build_failure()],
            vec![job],
            Arc::new(ReaderBehavior {
                retry_not_allowed: reject_job,
                ..Default::default()
            }),
        );
        let reply = fx
            .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "expired"}))
            .await;
        assert_eq!(reply["type"], "ci_job_retried", "{reply}");
        let expected = if reject_job {
            vec!["job-expired", "rebuild"]
        } else {
            vec!["job-expired"]
        };
        assert_eq!(*fx.retried_job_ids.lock().unwrap(), expected);
    }
}

#[tokio::test]
async fn failed_command_cannot_use_build_recovery() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![build_failure()],
        vec![bk_job("bad", "test", "host", 1)],
    );
    let reply = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "no selector"}))
        .await;
    assert_ne!(reply["type"], "ci_job_retried", "{reply}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn incomplete_build_ambiguous_retry_failure_never_rebuilds_or_repeats() {
    for hangs in [false, true] {
        let mut job = bk_job("interrupted", "test", "host", 0);
        job.outcome.state = "canceled".into();
        job.outcome.exit_status = None;
        let fx = BgCiFixture::with_behavior(
            "",
            vec![build_failure()],
            vec![job],
            Arc::new(ReaderBehavior {
                retry_delay: hangs,
                retry_error: !hangs,
                ..Default::default()
            }),
        );
        let request = json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "interrupted"});
        let reply = fx.send(request.clone()).await;
        assert_eq!(reply["type"], "work_error", "{reply}");
        assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["interrupted"]);
        let again = fx.send(request).await;
        assert_eq!(again["reason"], "rate_limited", "{again}");
        assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
        let actions = fx.state.work_db.list_gatekeeper_actions_for_event("gk_ci").unwrap();
        let action = actions
            .iter()
            .find(|a| a.action_kind == GatekeeperActionKind::RetryCiJob)
            .unwrap();
        let detail: Value = serde_json::from_str(&action.detail_json).unwrap();
        assert_eq!(detail["status"], if hangs { "pending" } else { "failed" });
        let binding = GatekeeperBinding {
            event_id: "gk_ci".into(),
            spawn_token: "spawn-ci".into(),
        };
        let successor = "build:https://buildkite.com/spinyfin/mono/builds/501";
        let error = fx
            .state
            .work_db
            .check_bg_ci_retry_allowed(
                &binding,
                &fx.pr_url,
                successor,
                boss_ci_log_reader::incomplete_build::scope_from_key(successor),
            )
            .unwrap_err();
        assert!(error.to_string().contains("Rate limit"), "{error}");
    }
}

#[tokio::test]
async fn green_pr_cannot_rebuild_from_stored_failure_history() {
    let failure = build_failure();
    let fx = BgCiFixture::with_behavior(
        "",
        vec![failure.clone()],
        vec![],
        Arc::new(ReaderBehavior {
            ci_clean: true,
            ..Default::default()
        }),
    );
    fx.state
        .work_db
        .insert_ci_remediation(boss_work_db::CiRemediationInsertInput {
            product_id: fx.item.product_id.clone(),
            work_item_id: fx.item.parent_task_id.clone().unwrap(),
            pr_url: fx.pr_url.clone(),
            pr_number: 42,
            head_branch: "feature".into(),
            head_sha_at_trigger: "sha-head-42".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks:
                json!([{ "name": failure.name, "conclusion": failure.conclusion, "target_url": failure.target_url }])
                    .to_string(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .expect("stored failure");
    let log = fx.send(json!({"type": "read_ci_job_log", "pr": "mono#42"})).await;
    assert_eq!(log["type"], "ci_job_log", "stored log remains readable: {log}");
    assert!(
        fx.state
            .work_db
            .list_active_ci_infra_classifications()
            .unwrap()
            .is_empty(),
        "ci log on a clean PR must not record an awaiting_infra_retry row"
    );
    let reply = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "old failed build"}))
        .await;
    assert!(reply.to_string().contains("not currently failing"), "{reply}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn in_flight_probe_allows_explicit_job_retry_and_skips_incomplete_build_recording() {
    // 1. An InFlight PR with stored failure history for an incomplete build:
    //    `ci log` must not persist an `awaiting_infra_retry` row, and no-`--job`
    //    build recovery must be refused.
    let failure = build_failure();
    let fx_incomplete = BgCiFixture::with_behavior(
        "",
        vec![failure.clone()],
        vec![],
        Arc::new(ReaderBehavior {
            ci_in_flight: true,
            ..Default::default()
        }),
    );
    fx_incomplete
        .state
        .work_db
        .insert_ci_remediation(boss_work_db::CiRemediationInsertInput {
            product_id: fx_incomplete.item.product_id.clone(),
            work_item_id: fx_incomplete.item.parent_task_id.clone().unwrap(),
            pr_url: fx_incomplete.pr_url.clone(),
            pr_number: 42,
            head_branch: "feature".into(),
            head_sha_at_trigger: "sha-head-42".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks:
                json!([{ "name": failure.name, "conclusion": failure.conclusion, "target_url": failure.target_url }])
                    .to_string(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .expect("stored failure");
    let log = fx_incomplete
        .send(json!({"type": "read_ci_job_log", "pr": "mono#42"}))
        .await;
    assert_eq!(log["type"], "ci_job_log", "{log}");
    assert!(
        fx_incomplete
            .state
            .work_db
            .list_active_ci_infra_classifications()
            .unwrap()
            .is_empty(),
        "ci log on an InFlight PR must not insert awaiting_infra_retry"
    );
    let refused = fx_incomplete
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "in flight rebuild"}))
        .await;
    assert!(refused.to_string().contains("not currently failing"), "{refused}");
    assert_eq!(fx_incomplete.retry_calls.load(Ordering::SeqCst), 0);

    // 2. An InFlight PR where one job is already running and another job from
    //    stored failures is still failed with an infra error: explicit `--job`
    //    retry must still succeed.
    let job_failure = bk_failure("buildkite/mono/bazel-build-test", "job-still-failed");
    let mut running_job = bk_job("job-retrying", "checks", "host", 0);
    running_job.outcome.state = "running".into();
    running_job.outcome.exit_status = None;
    let fx_job = BgCiFixture::with_behavior(
        DISK_FULL_LOG,
        vec![job_failure.clone()],
        vec![running_job, bk_job("job-still-failed", "bazel-build-test", "host", 1)],
        Arc::new(ReaderBehavior {
            ci_in_flight: true,
            ..Default::default()
        }),
    );
    fx_job
        .state
        .work_db
        .insert_ci_remediation(boss_work_db::CiRemediationInsertInput {
            product_id: fx_job.item.product_id.clone(),
            work_item_id: fx_job.item.parent_task_id.clone().unwrap(),
            pr_url: fx_job.pr_url.clone(),
            pr_number: 42,
            head_branch: "feature".into(),
            head_sha_at_trigger: "sha-head-42".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: json!([{
                "name": job_failure.name,
                "conclusion": job_failure.conclusion,
                "target_url": job_failure.target_url,
                "provider_job_id": "job-still-failed",
            }])
            .to_string(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .expect("stored job failure");
    let retried = fx_job
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "job-still-failed",
            "reason": "disk full while sibling job is in flight"
        }))
        .await;
    assert_eq!(retried["type"], "ci_job_retried", "{retried}");
    assert_eq!(*fx_job.retried_job_ids.lock().unwrap(), vec!["job-still-failed"]);
}

#[tokio::test]
async fn failed_trigger_beside_failing_script_is_not_selected_or_retried() {
    let mut trigger = bk_job("trig-id", "trigger-downstream", "host", 1);
    trigger.job_type = "trigger".into();
    trigger.outcome.exit_status = None;
    let script = bk_job("script-id", "bazel-build-test", "rascal", 36);
    let failure = RequiredCheckFailure::builder()
        .name("buildkite/mono")
        .conclusion("FAILURE")
        .target_url("https://buildkite.com/spinyfin/mono/builds/500")
        .provider(CiProvider::Buildkite)
        .build();
    let fx = BgCiFixture::new(DISK_FULL_LOG, vec![failure], vec![script, trigger]);
    let script_reply = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "job": "bazel-build-test", "reason": "Disk full"}))
        .await;
    assert_eq!(script_reply["type"], "ci_job_retried", "{script_reply}");
    assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["script-id"]);
    let trigger_reply = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "job": "trigger-downstream", "reason": "Disk full"}))
        .await;
    assert_ne!(trigger_reply["type"], "ci_job_retried", "{trigger_reply}");
    assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["script-id"]);
}

const REMOTE_CACHE_TRANSFER_LOG: &str = "\
Runner name: builder-mac-3
Runner OS: macOS
WARNING: Remote Cache: Connection timed out talking to remote cache
ERROR: java.io.IOException: RemoteCacheClient failed missing CAS blob during remote_cache transfer
FAILED: Build did NOT complete successfully
";

fn seed_progression_rerun_question(fx: &BgCiFixture, event_id: &str, question_id: &str, spawn_token: &str) -> String {
    let parent_id = fx.item.parent_task_id.clone().expect("PR owner parent");
    let prog_exec = fx
        .state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&parent_id)
                .kind(boss_protocol::ExecutionKind::Progression)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    let question = boss_protocol::OperatorQuestion {
        text: "Restart the last failed check on PR 42 now, or park it?".into(),
        explanation: "Context:\nPR 42 failed during the remote build cache outage while main is green.\nStart the checks again now:\nRe-runs bazel-build-test after the remote build cache rollback.\nPark it:\nStops automatic PR upkeep until unparked.\nRecommendation:\nStart the checks again now because the failure came from the resolved remote build cache outage.\nDetails:\nTwo sibling checks are already running again; bazel-build-test still needs a restart.".into(),
        answer_type: boss_protocol::OperatorAnswerType::multiple_choice(vec![
            boss_protocol::OperatorChoiceOption::retry_ci("Start the checks again now"),
            boss_protocol::OperatorChoiceOption::park("Park it"),
        ]),
    };
    let question_json = serde_json::to_string(&question).unwrap();
    {
        let conn = fx.state.work_db.connect().unwrap();
        // Retire the fixture's revision event so the PR owner itself holds the active question event.
        conn.execute(
            "UPDATE gatekeeper_events SET state = 'resolved', disposition = 'answered' WHERE id = 'gk_ci'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO progression_question_prior_state (execution_id, state_json)
             VALUES (?1, '{\"status\":\"blocked\",\"blocked_reason\":\"ci_failure_exhausted\",\"blocked_detail\":null,\"blocked_attempt_id\":null,\"autostart\":true,\"dispatch_failed_reason\":null,\"dispatch_failed_error\":null,\"dispatch_failed_at\":null,\"last_status_actor\":\"engine\",\"basis\":null}')",
            [&prog_exec.id],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO task_blocked_signals (work_item_id, reason, created_at, cleared_at)
             VALUES (?1, 'ci_failure_exhausted', '1', NULL)",
            [&parent_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks
                SET status = 'blocked',
                    blocked_reason = 'awaiting_gatekeeper',
                    blocked_detail = ?2,
                    autostart = 0,
                    ci_attempts_used = 3
              WHERE id = ?1",
            params![parent_id, question.text],
        )
        .unwrap();
        let (parent_updated_at, parent_description): (String, String) = conn
            .query_row(
                "SELECT updated_at, description FROM tasks WHERE id = ?1",
                [&parent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let parent_desc_sha = boss_work_db::gatekeeper::task_description_sha256(&parent_description);
        conn.execute(
            "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, operator_question_id,
             trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state,
             coordinator_spawn_token, created_at, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'operator_question', ?6, ?7, ?8, 'evaluating',
             ?9, strftime('%s', 'now'), strftime('%s', 'now'))",
            params![
                event_id,
                parent_id,
                fx.item.product_id,
                prog_exec.id,
                question_id,
                question_json,
                parent_updated_at,
                parent_desc_sha,
                spawn_token,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status,
             created_at, gatekeeper_event_id, complete_item_on_yes)
             VALUES (?1, ?2, ?3, 'prp_prog_ci', ?4, 'pending_gatekeeper', strftime('%s', 'now'), ?5, 0)",
            params![question_id, parent_id, prog_exec.id, question_json, event_id],
        )
        .unwrap();
    }
    fx.state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event_id.into(),
        spawn_token: spawn_token.into(),
    }));
    parent_id
}

#[tokio::test]
async fn infra_rerun_recommendation_question_triggers_rerun_records_on_card_and_publishes_no_owner_question() {
    // Reproduces the PR #4686 state: two sibling checks are already running
    // again (`OpenPrCiStatus::InFlight`), `bazel-build-test` is still failed
    // on `probe.pr_checks` with a remote cache error (exit 34), no
    // `ci_remediations` row exists, and progression asked "Restart the last
    // failed check … now, or park it?" recommending "Start the checks again now".
    let mut running_lint = bk_job("job-lint", "lint", "builder-mac-1", 0);
    running_lint.outcome.state = "running".into();
    running_lint.outcome.exit_status = None;
    let mut running_checks = bk_job("job-checks", "checks", "builder-mac-2", 0);
    running_checks.outcome.state = "running".into();
    running_checks.outcome.exit_status = None;
    let failed_bazel = bk_job("job-bazel-34", "bazel-build-test", "builder-mac-3", 34);

    let fx = BgCiFixture::with_behavior(
        REMOTE_CACHE_TRANSFER_LOG,
        vec![],
        vec![running_lint, running_checks, failed_bazel],
        Arc::new(ReaderBehavior {
            ci_in_flight: true,
            ..Default::default()
        }),
    );
    {
        let mut map = fx.probes.lock().unwrap();
        let probe = map.get_mut(&fx.pr_url).unwrap();
        probe.pr_checks = vec![
            boss_observation_contracts::PrHeadCheck::builder()
                .name("buildkite/mono/lint")
                .state("pending")
                .status_label("running")
                .target_url("https://buildkite.com/spinyfin/mono/builds/500#job-lint")
                .build(),
            boss_observation_contracts::PrHeadCheck::builder()
                .name("buildkite/mono/checks")
                .state("pending")
                .status_label("running")
                .target_url("https://buildkite.com/spinyfin/mono/builds/500#job-checks")
                .build(),
            boss_observation_contracts::PrHeadCheck::builder()
                .name("buildkite/mono/bazel-build-test")
                .state("failed")
                .status_label("failed")
                .conclusion("FAILURE")
                .target_url("https://buildkite.com/spinyfin/mono/builds/500#job-bazel-34")
                .build(),
        ];
    }
    let parent_id = seed_progression_rerun_question(&fx, "gk_prog_1", "oq_prog_1", "spawn-prog-1");

    // 1. Answering/dismissing the question WITHOUT performing the CI re-run is refused
    //    and instructs the coordinator to run `bossctl ci log` + `bossctl ci retry` first.
    let premature = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_prog_1",
            "outcome": placeholder_outcome("Try answering without retrying Buildkite"),
            "resolution": {
                "outcome": "answer",
                "answer": {"kind": "multiple_choice", "value": "Start the checks again now"}
            }
        }))
        .await;
    assert_eq!(premature["type"], "gatekeeper_rejected", "{premature}");
    assert_eq!(premature["reason"], "human_only", "{premature}");
    assert!(
        premature["message"].as_str().unwrap().contains("bossctl ci retry"),
        "{premature}"
    );
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 2. `read_ci_job_log` discovers the live failed check from `probe.pr_checks`
    //    even while sibling checks are InFlight, and classifies it as `infra`.
    let log_reply = fx.send(json!({"type": "read_ci_job_log", "pr": "mono#42"})).await;
    assert_eq!(log_reply["type"], "ci_job_log", "{log_reply}");
    assert_eq!(log_reply["log"]["job_id"], "job-bazel-34");
    assert_eq!(log_reply["log"]["classification"]["verdict"], "infra");

    // 3. `retry_ci_job` without `--job` skips the two running checks and re-runs
    //    only the still-failed infrastructure check on the current head.
    let retry_reply = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "reason": "Remote build cache outage resolved; re-running bazel-build-test on current head"
        }))
        .await;
    assert_eq!(retry_reply["type"], "ci_job_retried", "{retry_reply}");
    assert_eq!(retry_reply["receipt"]["job_id"], "job-bazel-34");
    assert_eq!(retry_reply["receipt"]["head_sha"], "sha-head-42");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["job-bazel-34"]);

    // 4. Resolving the event withdraws the pending multiple-choice card (never
    //    publishing a question to the owner), restores the PR owner to `in_review`
    //    with `autostart = true`, and records the action on both the card and timeline.
    let resolve_reply = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_prog_1",
            "outcome": placeholder_outcome("Re-ran bazel-build-test after remote cache rollback"),
            "resolution": {"outcome": "answer"}
        }))
        .await;
    assert_eq!(resolve_reply["type"], "gatekeeper_event", "{resolve_reply}");
    assert_eq!(resolve_reply["detail"]["event"]["disposition"], "answered");

    let questions = fx.state.work_db.list_operator_questions(&parent_id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Withdrawn);
    assert!(
        !questions
            .iter()
            .any(|q| q.status == boss_protocol::OperatorQuestionStatus::Open),
        "no question card may reach the owner: {questions:?}"
    );

    let digest = fx
        .state
        .work_db
        .gatekeeper_digest_filtered(None, Some(&parent_id), 10)
        .unwrap();
    assert_eq!(digest.owner_pending_count, 0, "owner_pending_count must be 0");
    let event_detail = digest
        .events
        .iter()
        .find(|e| e.event.id == "gk_prog_1")
        .expect("gk_prog_1 in timeline digest");
    assert!(
        event_detail
            .actions
            .iter()
            .any(|a| a.action_kind == GatekeeperActionKind::RetryCiJob),
        "timeline digest must carry retry_ci_job audit action"
    );

    let boss_protocol::WorkItem::Chore(updated_parent) = fx.state.work_db.get_work_item(&parent_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(updated_parent.status, boss_protocol::TaskStatus::InReview);
    assert_eq!(updated_parent.blocked_reason, None);
    assert!(
        updated_parent.autostart,
        "pre-progression autostart must be restored on the PR owner"
    );
    assert_eq!(
        updated_parent.ci_attempts_used, 3,
        "infra check re-run must not silently reset spent coding-worker budget"
    );
    assert!(
        updated_parent
            .ci_failure_classifications
            .iter()
            .any(|c| c.job_id == "job-bazel-34"
                && c.verdict == "infra"
                && c.decision == "retried"
                && c.retry_job_id.as_deref() == Some("job-bazel-34-retry")),
        "card must carry the recorded infra retry classification: {:?}",
        updated_parent.ci_failure_classifications
    );
    let open_exhausted_signals: i64 = fx
        .state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM task_blocked_signals
              WHERE work_item_id = ?1 AND reason = 'ci_failure_exhausted' AND cleared_at IS NULL",
            [&parent_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(open_exhausted_signals, 0);
}

#[tokio::test]
async fn repeat_infra_failure_after_per_head_bound_escalates_to_owner_and_new_head_resets_bound() {
    let fx = BgCiFixture::new(
        REMOTE_CACHE_TRANSFER_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-attempt-1")],
        vec![bk_job("job-attempt-1", "bazel-build-test", "builder-mac-3", 34)],
    );
    let parent_id = seed_progression_rerun_question(&fx, "gk_head_1", "oq_head_1", "spawn-head-1");

    // First infra failure on `sha-head-42`: retried automatically, no owner question.
    let first_retry = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "First infra retry on sha-head-42"
        }))
        .await;
    assert_eq!(first_retry["type"], "ci_job_retried", "{first_retry}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);

    // Passing `--answer "Start the checks again now"` after an audited `retry_ci_job`
    // also withdraws the card cleanly without `bg_coordinator_resume_answers`.
    let first_resolve = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_head_1",
            "outcome": placeholder_outcome("Retried bazel-build-test once on sha-head-42"),
            "resolution": {
                "outcome": "answer",
                "answer": {"kind": "multiple_choice", "value": "Start the checks again now"}
            }
        }))
        .await;
    assert_eq!(first_resolve["type"], "gatekeeper_event", "{first_resolve}");
    assert!(
        !fx.state
            .work_db
            .list_operator_questions(&parent_id)
            .unwrap()
            .iter()
            .any(|q| q.status == boss_protocol::OperatorQuestionStatus::Open)
    );

    // Backdate the first retry by 2 hours so only the per-head-SHA bound (not the
    // 1-hour fallback) stands between the repeat failure and a second retry.
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_actions
                SET created_at = CAST(strftime('%s', 'now') AS INTEGER) - 7200
              WHERE action_kind = 'retry_ci_job'",
            [],
        )
        .unwrap();

    // Repeat failure on the SAME `sha-head-42` with the same infra signature.
    seed_progression_rerun_question(&fx, "gk_head_2", "oq_head_2", "spawn-head-2");
    let second_retry = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "Repeat infra failure on sha-head-42"
        }))
        .await;
    assert_eq!(second_retry["type"], "gatekeeper_rejected", "{second_retry}");
    assert_eq!(second_retry["reason"], "rate_limited", "{second_retry}");
    assert!(
        second_retry["message"].as_str().unwrap().contains("sha-head-42"),
        "{second_retry}"
    );
    assert_eq!(
        fx.retry_calls.load(Ordering::SeqCst),
        1,
        "repeat failure past per-head bound must not call Buildkite again"
    );

    // Because `retry_ci_job` was refused on `gk_head_2`, `--outcome answer` cannot
    // withdraw the card without a retry; forwarding escalates the card to the owner.
    let refused_answer = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_head_2",
            "outcome": placeholder_outcome("Attempt un-retried resolution"),
            "resolution": {"outcome": "answer"}
        }))
        .await;
    assert_eq!(refused_answer["type"], "gatekeeper_rejected", "{refused_answer}");

    let escalated = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_head_2",
            "outcome": placeholder_outcome("Escalated repeat remote cache failure after bounded retry"),
            "resolution": {
                "outcome": "forward",
                "text": "Restart bazel-build-test again on PR 42, or park it?",
                "explanation": "Context:\nPR 42 hit the same remote cache error again after one automatic re-run.\nStart the checks again now:\nTriggers another check run after the automatic re-run failed with the same cache error.\nPark it:\nPauses automatic upkeep on PR 42.\nRecommendation:\nPark it until the remote cache issue is confirmed resolved.\nDetails:\nPR 42 failed twice on commit sha-head-42 with RemoteCacheClient errors."
            }
        }))
        .await;
    assert_eq!(escalated["type"], "gatekeeper_event", "{escalated}");
    assert_eq!(escalated["detail"]["event"]["disposition"], "forwarded");
    let open_questions: Vec<_> = fx
        .state
        .work_db
        .list_operator_questions(&parent_id)
        .unwrap()
        .into_iter()
        .filter(|q| q.status == boss_protocol::OperatorQuestionStatus::Open)
        .collect();
    assert_eq!(open_questions.len(), 1, "repeat failure must escalate to owner");
    assert_eq!(
        fx.state
            .work_db
            .gatekeeper_digest_filtered(None, Some(&parent_id), 10)
            .unwrap()
            .owner_pending_count,
        1
    );

    // Once a new commit (`sha-head-43`) is pushed, the per-head bound resets.
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'new_push' WHERE id = 'oq_head_2'",
            [],
        )
        .unwrap();
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'sha-head-43' WHERE id = ?1",
            [&parent_id],
        )
        .unwrap();
    fx.probes.lock().unwrap().get_mut(&fx.pr_url).unwrap().head_ref_oid = Some("sha-head-43".into());
    seed_progression_rerun_question(&fx, "gk_head_3", "oq_head_3", "spawn-head-3");
    let new_head_retry = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "Fresh commit sha-head-43 hit transient cache error"
        }))
        .await;
    assert_eq!(new_head_retry["type"], "ci_job_retried", "{new_head_retry}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn non_infra_failure_and_mixed_failures_refuse_blanket_retry_and_follow_escalation_path() {
    // 1. Pure non-infrastructure failure on a progression re-run question:
    //    `retry_ci_job` is refused with `non_infra_failure`, un-retried `--outcome answer`
    //    is refused, and forwarding publishes the owner decision card.
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-det-q")],
        vec![bk_job("job-det-q", "bazel-build-test", "empiricist", 1)],
    );
    let parent_id = seed_progression_rerun_question(&fx, "gk_det_1", "oq_det_1", "spawn-det-1");

    let refused = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "reason": "Attempt automatic retry on deterministic test failure"
        }))
        .await;
    assert_eq!(refused["type"], "gatekeeper_rejected", "{refused}");
    assert_eq!(refused["reason"], "non_infra_failure", "{refused}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    let forwarded = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_det_1",
            "outcome": placeholder_outcome("Deterministic test failure; forwarded decision to owner"),
            "resolution": {
                "outcome": "forward",
                "text": "Give PR 42 a fresh repair budget, or park it?",
                "explanation": "Context:\nPR 42 exhausted its repair budget on a deterministic test assertion failure.\nStart the checks again now:\nResets the repair budget for app_test.\nPark it:\nHolds PR 42 for manual inspection.\nRecommendation:\nPark it while inspecting the failing assertion in app_test.\nDetails:\n//tools/boss/engine/app:app_test failed deterministically on PR 42."
            }
        }))
        .await;
    assert_eq!(forwarded["type"], "gatekeeper_event", "{forwarded}");
    assert_eq!(forwarded["detail"]["event"]["disposition"], "forwarded");
    assert!(
        fx.state
            .work_db
            .list_operator_questions(&parent_id)
            .unwrap()
            .iter()
            .any(|q| q.status == boss_protocol::OperatorQuestionStatus::Open)
    );

    // 2. Multiple infrastructure-failed checks on the current head: omitting `--job`
    //    retries all of them and records an audit entry for each check.
    let fx_multi = BgCiFixture::new(
        DISK_FULL_LOG,
        vec![
            bk_failure("buildkite/mono/bazel-build-test", "job-m1"),
            bk_failure("buildkite/mono/checks", "job-m2"),
        ],
        vec![
            bk_job("job-m1", "bazel-build-test", "rascal", 36),
            bk_job("job-m2", "checks", "rascal", 36),
        ],
    );
    let multi_reply = fx_multi
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "reason": "Re-run all disk-full checks on current head"
        }))
        .await;
    assert_eq!(multi_reply["type"], "ci_job_retried", "{multi_reply}");
    assert_eq!(fx_multi.retry_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *fx_multi.retried_job_ids.lock().unwrap(),
        vec!["job-m1".to_owned(), "job-m2".to_owned()]
    );
    let multi_actions = fx_multi
        .state
        .work_db
        .list_gatekeeper_actions_for_event("gk_ci")
        .unwrap();
    assert_eq!(
        multi_actions
            .iter()
            .filter(|a| a.action_kind == GatekeeperActionKind::RetryCiJob)
            .count(),
        2
    );

    // 2b. Mixed infra + deterministic failures on the current head: omitting `--job`
    //     refuses with `non_infra_failure` BEFORE retrying any check (no partial or
    //     blanket retry), while explicit `--job bazel-build-test` retries only the infra check.
    let mut mixed_logs = std::collections::HashMap::new();
    mixed_logs.insert("job-mix-infra".into(), DISK_FULL_LOG.into());
    mixed_logs.insert("job-mix-det".into(), DETERMINISTIC_TEST_LOG.into());
    let fx_mixed = BgCiFixture::with_behavior(
        DISK_FULL_LOG,
        vec![
            bk_failure("buildkite/mono/bazel-build-test", "job-mix-infra"),
            bk_failure("buildkite/mono/checks", "job-mix-det"),
        ],
        vec![
            bk_job("job-mix-infra", "bazel-build-test", "rascal", 36),
            bk_job("job-mix-det", "checks", "empiricist", 1),
        ],
        Arc::new(ReaderBehavior {
            per_job_logs: mixed_logs,
            ..Default::default()
        }),
    );
    let mixed_no_job = fx_mixed
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "reason": "Must not blanket-retry when checks is deterministic"
        }))
        .await;
    assert_eq!(mixed_no_job["type"], "gatekeeper_rejected", "{mixed_no_job}");
    assert_eq!(mixed_no_job["reason"], "non_infra_failure", "{mixed_no_job}");
    assert_eq!(
        fx_mixed.retry_calls.load(Ordering::SeqCst),
        0,
        "mixed build without --job must not partially retry the infra job before checking the deterministic job"
    );
    let mixed_explicit_infra = fx_mixed
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "Retry only the disk-full job"
        }))
        .await;
    assert_eq!(mixed_explicit_infra["type"], "ci_job_retried", "{mixed_explicit_infra}");
    assert_eq!(
        *fx_mixed.retried_job_ids.lock().unwrap(),
        vec!["job-mix-infra".to_owned()]
    );

    // 3. Kill switch `bg_coordinator_infra_ci_rerun` turned off restores the
    //    single-job selector requirement and `YesNo`-only question withdrawal.
    let fx_off = BgCiFixture::new(
        DISK_FULL_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-off")],
        vec![bk_job("job-off", "bazel-build-test", "rascal", 36)],
    );
    fx_off
        .state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_INFRA_CI_RERUN_FLAG, false)
        .unwrap();
    fx_off.state.work_db.set_bg_coordinator_infra_ci_rerun(false).unwrap();
    seed_progression_rerun_question(&fx_off, "gk_off_1", "oq_off_1", "spawn-off-1");
    let no_job_off = fx_off
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "flag off"}))
        .await;
    assert_eq!(no_job_off["type"], "gatekeeper_rejected", "{no_job_off}");
    let explicit_off = fx_off
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "explicit job with kill switch off"
        }))
        .await;
    assert_eq!(explicit_off["type"], "ci_job_retried", "{explicit_off}");
    let withdraw_off = fx_off
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_off_1",
            "outcome": placeholder_outcome("Kill switch off restores human_only refusal on multiple-choice"),
            "resolution": {"outcome": "answer"}
        }))
        .await;
    assert_eq!(withdraw_off["type"], "gatekeeper_rejected", "{withdraw_off}");
    assert_eq!(withdraw_off["reason"], "human_only", "{withdraw_off}");
}

#[tokio::test]
async fn shared_step_key_jobs_are_all_classified_locked_once_and_retried_in_one_reservation() {
    // 1. Two distinct jobs sharing `step_key = "bazel-build-test"` where the
    //    second job is deterministic: omitting `--job` must NOT drop the
    //    second job by `job_key`; it must classify both and refuse with 0 retries.
    let mut logs = std::collections::HashMap::new();
    logs.insert("job-par-1".into(), DISK_FULL_LOG.into());
    logs.insert("job-par-2".into(), DETERMINISTIC_TEST_LOG.into());
    let fx_mixed_shared = BgCiFixture::with_behavior(
        DISK_FULL_LOG,
        vec![
            bk_failure("buildkite/mono/bazel-build-test (1)", "job-par-1"),
            bk_failure("buildkite/mono/bazel-build-test (2)", "job-par-2"),
        ],
        vec![
            bk_job("job-par-1", "bazel-build-test", "rascal", 36),
            bk_job("job-par-2", "bazel-build-test", "empiricist", 1),
        ],
        Arc::new(ReaderBehavior {
            per_job_logs: logs,
            ..Default::default()
        }),
    );
    let refused = fx_mixed_shared
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "reason": "Must classify both parallel jobs sharing a step key"
        }))
        .await;
    assert_eq!(refused["type"], "gatekeeper_rejected", "{refused}");
    assert_eq!(refused["reason"], "non_infra_failure", "{refused}");
    assert_eq!(
        fx_mixed_shared.retry_calls.load(Ordering::SeqCst),
        0,
        "deterministic sibling with shared step_key must block the whole batch"
    );

    // 2. Two distinct infra jobs sharing `step_key = "bazel-build-test"`:
    //    acquires the key lock once (no deadlock), reserves once for the batch,
    //    retries both provider job ids, and allows withdrawing the CI rerun card.
    let fx_shared_infra = BgCiFixture::new(
        DISK_FULL_LOG,
        vec![
            bk_failure("buildkite/mono/bazel-build-test (1)", "job-par-a"),
            bk_failure("buildkite/mono/bazel-build-test (2)", "job-par-b"),
        ],
        vec![
            bk_job("job-par-a", "bazel-build-test", "rascal", 36),
            bk_job("job-par-b", "bazel-build-test", "rascal", 36),
        ],
    );
    let parent_id = seed_progression_rerun_question(&fx_shared_infra, "gk_shared_1", "oq_shared_1", "spawn-shared-1");
    let retried = fx_shared_infra
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "reason": "Both parallel jobs hit ENOSPC"
        }))
        .await;
    assert_eq!(retried["type"], "ci_job_retried", "{retried}");
    assert_eq!(fx_shared_infra.retry_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *fx_shared_infra.retried_job_ids.lock().unwrap(),
        vec!["job-par-a".to_owned(), "job-par-b".to_owned()]
    );
    let actions = fx_shared_infra
        .state
        .work_db
        .list_gatekeeper_actions_for_event("gk_shared_1")
        .unwrap();
    let retry_actions: Vec<_> = actions
        .iter()
        .filter(|a| a.action_kind == GatekeeperActionKind::RetryCiJob)
        .collect();
    assert_eq!(
        retry_actions.len(),
        1,
        "shared step_key batch must reserve once per key"
    );
    let detail: Value = serde_json::from_str(&retry_actions[0].detail_json).unwrap();
    assert_eq!(detail["status"], "succeeded");
    assert_eq!(detail["job_ids"], json!(["job-par-a", "job-par-b"]));

    let resolved = fx_shared_infra
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_shared_1",
            "outcome": placeholder_outcome("Retried both parallel infra jobs"),
            "resolution": {"outcome": "answer"}
        }))
        .await;
    assert_eq!(resolved["type"], "gatekeeper_event", "{resolved}");
    let questions = fx_shared_infra
        .state
        .work_db
        .list_operator_questions(&parent_id)
        .unwrap();
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Withdrawn);
}

#[tokio::test]
async fn second_target_provider_failure_or_unretried_check_refuses_question_withdrawal() {
    // 1. Two infra targets: first succeeds, second fails at Buildkite.
    //    Resolving with `--outcome answer` must NOT withdraw the pending card.
    let mut fail_ids = std::collections::HashSet::new();
    fail_ids.insert("job-second-fail".to_owned());
    let fx = BgCiFixture::with_behavior(
        DISK_FULL_LOG,
        vec![
            bk_failure("buildkite/mono/bazel-build-test", "job-first-ok"),
            bk_failure("buildkite/mono/checks", "job-second-fail"),
        ],
        vec![
            bk_job("job-first-ok", "bazel-build-test", "rascal", 36),
            bk_job("job-second-fail", "checks", "rascal", 36),
        ],
        Arc::new(ReaderBehavior {
            fail_retry_job_ids: fail_ids,
            ..Default::default()
        }),
    );
    let parent_id = seed_progression_rerun_question(&fx, "gk_partial_1", "oq_partial_1", "spawn-partial-1");
    let retry_reply = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "reason": "Re-run both infra checks"
        }))
        .await;
    assert_eq!(retry_reply["type"], "work_error", "{retry_reply}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 2);

    let withdraw_attempt = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_partial_1",
            "outcome": placeholder_outcome("Attempt withdrawal after partial failure"),
            "resolution": {"outcome": "answer"}
        }))
        .await;
    assert_eq!(withdraw_attempt["type"], "gatekeeper_rejected", "{withdraw_attempt}");
    assert_eq!(withdraw_attempt["reason"], "invalid_resolution", "{withdraw_attempt}");
    let questions = fx.state.work_db.list_operator_questions(&parent_id).unwrap();
    assert_eq!(
        questions[0].status,
        boss_protocol::OperatorQuestionStatus::PendingGatekeeper,
        "partial retry failure must keep the pending question intact"
    );

    // 2. Two failed checks where the coordinator explicitly retries only ONE
    //    (`--job bazel-build-test`), leaving the second check failed with no retry:
    //    withdrawal must be refused.
    let mut mixed_logs = std::collections::HashMap::new();
    mixed_logs.insert("job-one-ok".into(), DISK_FULL_LOG.into());
    mixed_logs.insert("job-two-det".into(), DETERMINISTIC_TEST_LOG.into());
    let fx_unretried = BgCiFixture::with_behavior(
        DISK_FULL_LOG,
        vec![
            bk_failure("buildkite/mono/bazel-build-test", "job-one-ok"),
            bk_failure("buildkite/mono/checks", "job-two-det"),
        ],
        vec![
            bk_job("job-one-ok", "bazel-build-test", "rascal", 36),
            bk_job("job-two-det", "checks", "empiricist", 1),
        ],
        Arc::new(ReaderBehavior {
            per_job_logs: mixed_logs,
            ..Default::default()
        }),
    );
    let parent_id_2 = seed_progression_rerun_question(&fx_unretried, "gk_unretried_1", "oq_unretried_1", "spawn-u-1");
    let single_retry = fx_unretried
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "Retried only the infra check"
        }))
        .await;
    assert_eq!(single_retry["type"], "ci_job_retried", "{single_retry}");
    let withdraw_with_unretried = fx_unretried
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_unretried_1",
            "outcome": placeholder_outcome("Attempt withdrawal with second check still failed"),
            "resolution": {"outcome": "answer"}
        }))
        .await;
    assert_eq!(
        withdraw_with_unretried["type"], "gatekeeper_rejected",
        "{withdraw_with_unretried}"
    );
    assert_eq!(
        withdraw_with_unretried["reason"], "invalid_resolution",
        "{withdraw_with_unretried}"
    );
    assert!(
        withdraw_with_unretried["message"]
            .as_str()
            .unwrap()
            .contains("job-two-det"),
        "{withdraw_with_unretried}"
    );
    let questions_2 = fx_unretried
        .state
        .work_db
        .list_operator_questions(&parent_id_2)
        .unwrap();
    assert_eq!(
        questions_2[0].status,
        boss_protocol::OperatorQuestionStatus::PendingGatekeeper
    );
}

#[tokio::test]
async fn non_ci_multiple_choice_resume_card_cannot_be_withdrawn_by_ci_retry() {
    let fx = BgCiFixture::new(
        DISK_FULL_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-non-ci")],
        vec![bk_job("job-non-ci", "bazel-build-test", "rascal", 36)],
    );
    let parent_id = seed_progression_rerun_question(&fx, "gk_non_ci_1", "oq_non_ci_1", "spawn-non-ci-1");
    // Replace the pending question with a non-CI product-choice MultipleChoice
    // card offering a `Resume` option and a `Park` option (no `RetryCi`).
    let product_question = boss_protocol::OperatorQuestion {
        text: "Which rollout strategy should the migration use?".into(),
        explanation: "Context:\nTwo rollout strategies exist for the schema migration.\nGradual:\nRolls out in phases.\nPark it:\nPauses the work item.\nRecommendation:\nGradual reduces risk.".into(),
        answer_type: boss_protocol::OperatorAnswerType::multiple_choice(vec![
            boss_protocol::OperatorChoiceOption::resume("Gradual"),
            boss_protocol::OperatorChoiceOption::park("Park it"),
        ]),
    };
    let product_question_json = serde_json::to_string(&product_question).unwrap();
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET question_json = ?2 WHERE id = 'oq_non_ci_1'",
            params![parent_id, product_question_json],
        )
        .unwrap();

    // Even after a succeeded CI retry in this event, neither `--outcome answer`
    // nor `--outcome answer --answer "Gradual"` may withdraw the non-CI card.
    let retry_reply = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "Retried unrelated disk-full CI job"
        }))
        .await;
    assert_eq!(retry_reply["type"], "ci_job_retried", "{retry_reply}");

    let bare_withdraw = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_non_ci_1",
            "outcome": placeholder_outcome("Attempt to withdraw non-CI product choice via CI retry"),
            "resolution": {"outcome": "answer"}
        }))
        .await;
    assert_eq!(bare_withdraw["type"], "gatekeeper_rejected", "{bare_withdraw}");
    assert_eq!(bare_withdraw["reason"], "human_only", "{bare_withdraw}");

    let answered_withdraw = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_non_ci_1",
            "outcome": placeholder_outcome("Attempt to answer non-CI product choice via CI retry"),
            "resolution": {
                "outcome": "answer",
                "answer": {"kind": "multiple_choice", "value": "Gradual"}
            }
        }))
        .await;
    assert_eq!(answered_withdraw["type"], "gatekeeper_rejected", "{answered_withdraw}");
    assert_eq!(answered_withdraw["reason"], "human_only", "{answered_withdraw}");

    let questions = fx.state.work_db.list_operator_questions(&parent_id).unwrap();
    assert_eq!(
        questions[0].status,
        boss_protocol::OperatorQuestionStatus::PendingGatekeeper,
        "non-CI MultipleChoice resume card must remain pending"
    );
}
#[tokio::test]
async fn bg_retry_refusal_skips_history_even_when_flag_enabled() {
    let citation = "//tools/boss/engine/app:app_test in https://buildkite.com/spinyfin/mono/builds/499#passed-job";
    let fx = BgCiFixture::with_behavior(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-flaky")],
        vec![bk_job("job-flaky", "bazel-build-test", "empiricist", 1)],
        Arc::new(ReaderBehavior {
            test_pass_evidence: Some(TestPassEvidence::same_commit_only(
                "//tools/boss/engine/app:app_test",
                citation.to_owned(),
            )),
            forbid_history: true,
            ..Default::default()
        }),
    );

    // Flag ON (default): refuse immediately without querying history.
    let retry_on = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "attempting retry on flaky test"
        }))
        .await;
    assert_eq!(retry_on["type"], "gatekeeper_rejected", "{retry_on}");
    assert_eq!(retry_on["reason"], "non_infra_failure", "{retry_on}");
    let msg_on = retry_on["message"].as_str().unwrap_or_default();
    assert!(msg_on.contains("classified as `deterministic`"), "{msg_on}");
    assert!(!msg_on.contains(citation), "{msg_on}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // Flag OFF: retry is still refused as non-infra, and the refusal message
    // reports the unrefined `deterministic` verdict.
    fx.state
        .feature_flags
        .set(boss_feature_flags::CI_FLAKY_TEST_HISTORY_FLAG, false)
        .unwrap();
    let retry_off = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "bazel-build-test",
            "reason": "attempting retry with flag off"
        }))
        .await;
    assert_eq!(retry_off["type"], "gatekeeper_rejected", "{retry_off}");
    assert_eq!(retry_off["reason"], "non_infra_failure", "{retry_off}");
    let msg_off = retry_off["message"].as_str().unwrap_or_default();
    assert!(msg_off.contains("classified as `deterministic`"), "{msg_off}");
    assert!(!msg_off.contains("classified as `flaky`"), "{msg_off}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn read_ci_job_log_keeps_deterministic_verdict_and_adds_other_commit_baseline() {
    let citation = "//tools/boss/engine/app:app_test in https://buildkite.com/spinyfin/mono/builds/499#passed-job (branch=trunk, commit=main-base)";
    let fx = BgCiFixture::with_behavior(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-det")],
        vec![bk_job("job-det", "bazel-build-test", "empiricist", 1)],
        Arc::new(ReaderBehavior {
            test_pass_evidence: Some(TestPassEvidence::other_commit_only(
                "//tools/boss/engine/app:app_test",
                citation.to_owned(),
            )),
            ..Default::default()
        }),
    );

    let read_reply = fx
        .send(json!({"type": "read_ci_job_log", "pr": "mono#42", "job": "bazel-build-test"}))
        .await;
    assert_eq!(read_reply["type"], "ci_job_log", "{read_reply}");
    assert_eq!(
        read_reply["log"]["classification"]["verdict"], "deterministic",
        "{read_reply}"
    );
    let evidence = read_reply["log"]["classification"]["evidence"]
        .as_str()
        .unwrap_or_default();
    assert!(
        evidence.contains("Baseline context from a different commit:"),
        "{evidence}"
    );
    assert!(evidence.contains(citation), "{evidence}");
}

mod worker_reads;

const OWNER_CI_RERUN_EXPLANATION: &str = "\
Context:\n\
The macOS app test check failed on pull request 42 with an unrelated test flake.\n\
Yes:\n\
Re-run the failed macOS app test check on this commit and return the pull request to review.\n\
No:\n\
Keep investigating and fix the failure in code.\n\
Recommendation:\n\
Choose Yes to re-run the failed check once on this commit.";

#[tokio::test]
async fn owner_approved_ci_rerun_executes_retry_directly_records_card_and_timeline_and_returns_pr_to_review_without_dispatching_worker()
 {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![
            bk_failure("buildkite/mono/mac-app-build", "job-mac-flake"),
            bk_failure("buildkite/mono/checks", "job-other"),
        ],
        vec![
            bk_job("job-mac-flake", "mac-app-build", "empiricist", 1),
            bk_job("job-other", "checks", "empiricist", 1),
        ],
    );
    // `create_revision` auto-mints an initial `ready` execution; retire it to
    // match a real `declared_blocked` CI-fix revision whose worker has ended.
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND status = 'ready'",
            [&fx.item.id],
        )
        .unwrap();
    let parent_id = fx.item.parent_task_id.clone().expect("PR owner parent");

    // 1. Without an owner approval, the background coordinator is still refused
    //    on deterministic test failures.
    let refused = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Suspected unrelated flake without owner approval"
        }))
        .await;
    assert_eq!(refused["type"], "gatekeeper_rejected", "{refused}");
    assert_eq!(refused["reason"], "non_infra_failure", "{refused}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 2. Gatekeeper raises a Yes/No owner card bound to that exact check and head commit.
    let raised = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Ask owner whether to re-run failed macOS app test"),
            "resolution": {
                "outcome": "raise_card",
                "on_item": fx.item.id,
                "question": {
                    "text": "Re-run the failed macOS app test on PR #42 as an unrelated flake?",
                    "explanation": OWNER_CI_RERUN_EXPLANATION,
                    "answer_type": {"kind": "yes_no"}
                },
                "complete_item_on_yes": false,
                "retry_ci_on_yes": {
                    "pr_url": "mono#42",
                    "head_sha": "sha-head-42",
                    "job": "buildkite/mono/mac-app-build",
                    "reason": "Owner-approved flake re-run"
                }
            }
        }))
        .await;
    assert_eq!(raised["type"], "gatekeeper_event", "{raised}");
    assert_eq!(raised["detail"]["event"]["disposition"], "raised_card");

    let questions = fx.state.work_db.list_operator_questions(&fx.item.id).unwrap();
    assert_eq!(questions.len(), 1);
    let card_id = questions[0].question.id.clone();
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
    assert_eq!(
        questions[0].ci_rerun_on_yes.as_ref().map(|s| s.pr_url.as_str()),
        Some(fx.pr_url.as_str())
    );
    assert_eq!(
        questions[0].ci_rerun_on_yes.as_ref().map(|s| s.head_sha.as_str()),
        Some("sha-head-42")
    );
    assert_eq!(
        questions[0].ci_rerun_on_yes.as_ref().map(|s| s.job.as_str()),
        Some("buildkite/mono/mac-app-build")
    );

    let execs_before = fx.state.work_db.list_executions(Some(&fx.item.id)).unwrap().len();
    let mut reconcile_sub = fx.state.event_bus.subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::PrReconcileRequested,
    ));

    // 3. Repo owner answers Yes on the card.
    fx.state.set_bg_coordinator_pid(None);
    let answered = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(answered["type"], "work_item_updated", "{answered}");

    // Engine executed the re-run itself for ONLY the approved check, without
    // retrying the sibling check or dispatching any worker.
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["job-mac-flake"]);
    let execs_after = fx.state.work_db.list_executions(Some(&fx.item.id)).unwrap().len();
    assert_eq!(
        execs_after, execs_before,
        "owner-approved CI re-run must not dispatch a credential-less worker"
    );

    // Revision returned to `in_review` and PR reconcile was triggered.
    let boss_protocol::WorkItem::Task(updated_rev) = fx.state.work_db.get_work_item(&fx.item.id).unwrap() else {
        panic!("expected task/revision");
    };
    assert_eq!(updated_rev.status, boss_protocol::TaskStatus::InReview);
    assert_eq!(updated_rev.blocked_reason, None);
    assert!(updated_rev.description.contains("## Repo owner approval"));

    let bus_event = tokio::time::timeout(std::time::Duration::from_secs(2), reconcile_sub.recv())
        .await
        .expect("PrReconcileRequested event")
        .expect("event bus open");
    assert!(
        matches!(bus_event, boss_event_bus::Event::PrReconcileRequested { ref pr_url } if pr_url == &fx.pr_url),
        "expected PrReconcileRequested for {}, got {bus_event:?}",
        fx.pr_url
    );

    // Card classification recorded on the PR owner card preserving true
    // `deterministic` verdict (never relabeled as infra or success).
    let boss_protocol::WorkItem::Chore(updated_parent) = fx.state.work_db.get_work_item(&parent_id).unwrap() else {
        panic!("expected chore");
    };
    assert!(
        updated_parent.ci_failure_classifications.iter().any(|c| {
            c.job_id == "job-mac-flake"
                && c.verdict == "deterministic"
                && c.decision == "retried"
                && c.matched_signature.as_deref() == Some(boss_protocol::OWNER_APPROVED_CI_RETRY_SIGNATURE)
                && c.retry_job_id.as_deref() == Some("job-mac-flake-retry")
                && c.summary_line().contains("Owner approved CI re-run")
        }),
        "PR card must carry the owner-approved retry classification: {:?}",
        updated_parent.ci_failure_classifications
    );

    // Gatekeeper audit timeline carries the succeeded `retry_ci_job` action.
    let digest = fx
        .state
        .work_db
        .gatekeeper_digest_filtered(None, Some(&fx.item.id), 10)
        .unwrap();
    let event_detail = digest
        .events
        .iter()
        .find(|e| e.event.id == "gk_ci")
        .expect("gk_ci in timeline digest");
    let retry_action = event_detail
        .actions
        .iter()
        .find(|a| a.action_kind == GatekeeperActionKind::RetryCiJob)
        .expect("retry_ci_job action in gatekeeper timeline");
    let detail: Value = serde_json::from_str(&retry_action.detail_json).unwrap();
    assert_eq!(detail["status"], "succeeded");
    assert_eq!(detail["approved_by"], "human");
    assert_eq!(detail["owner_question_id"], card_id);
    assert_eq!(detail["head_sha"], "sha-head-42");
    assert_eq!(detail["job_id"], "job-mac-flake");
    assert_eq!(detail["retry_job_id"], "job-mac-flake-retry");
    assert_eq!(detail["verdict"], "deterministic");
    assert!(
        retry_action
            .detail_summary()
            .as_deref()
            .is_some_and(|s| s.contains("owner-approved")),
        "timeline summary should note owner approval: {:?}",
        retry_action.detail_summary()
    );

    // 4. Idempotent repeat Yes must not trigger a second Buildkite retry.
    let repeat = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(repeat["type"], "work_item_updated", "{repeat}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn owner_approved_ci_rerun_enforces_head_sha_bound_no_answer_and_human_only_guard() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
    );
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND status = 'ready'",
            [&fx.item.id],
        )
        .unwrap();

    let raised = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Ask owner about re-running test check"),
            "resolution": {
                "outcome": "raise_card",
                "on_item": fx.item.id,
                "question": {
                    "text": "Re-run the failed macOS app test on PR #42 as an unrelated flake?",
                    "explanation": OWNER_CI_RERUN_EXPLANATION,
                    "answer_type": {"kind": "yes_no"}
                },
                "complete_item_on_yes": false,
                "retry_ci_on_yes": {
                    "pr_url": "mono#42",
                    "head_sha": "sha-head-42",
                    "job": "buildkite/mono/mac-app-build"
                }
            }
        }))
        .await;
    assert_eq!(raised["type"], "gatekeeper_event", "{raised}");
    let card_id = fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0]
        .question
        .id
        .clone();

    // Moving the PR head to a newer commit refuses owner Yes without retrying Buildkite.
    {
        let mut map = fx.probes.lock().unwrap();
        map.get_mut(&fx.pr_url).unwrap().head_ref_oid = Some("sha-head-43".into());
    }
    fx.state.set_bg_coordinator_pid(None);
    let moved_head = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(moved_head["type"], "operator_question_error", "{moved_head}");
    assert_eq!(moved_head["error"]["code"], "validation_failed", "{moved_head}");
    assert!(
        moved_head["error"]["message"].as_str().unwrap().contains("sha-head-43"),
        "{moved_head}"
    );
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Open,
        "question stays open when head moved and retry was not performed"
    );

    // Answering No does not call Buildkite and resumes the worker so it fixes the test.
    let execs_before = fx.state.work_db.list_executions(Some(&fx.item.id)).unwrap().len();
    let declined = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": false}
        }))
        .await;
    assert_eq!(declined["type"], "work_item_updated", "{declined}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
    let execs_after = fx.state.work_db.list_executions(Some(&fx.item.id)).unwrap().len();
    assert!(
        execs_after > execs_before,
        "declining flake re-run with No should resume worker investigation"
    );
}

#[tokio::test]
async fn bg_coordinator_ci_retry_honors_unused_structured_owner_approval_once_and_refuses_prose_or_mismatched_scope() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![
            bk_failure("buildkite/mono/mac-app-build", "job-mac-flake"),
            bk_failure("buildkite/mono/checks", "job-other"),
        ],
        vec![
            bk_job("job-mac-flake", "mac-app-build", "empiricist", 1),
            bk_job("job-other", "checks", "empiricist", 1),
        ],
    );

    // 1. Prose approval in the task description without a structured human-answered
    //    `ci_rerun_on_yes` card must still be refused as NonInfraFailure.
    {
        let conn = fx.state.work_db.connect().unwrap();
        let new_desc = format!("{}\n\n## Repo owner approval\nAnswer: Yes", fx.item.description);
        let new_sha = boss_work_db::gatekeeper::task_description_sha256(&new_desc);
        conn.execute(
            "UPDATE tasks SET description = ?2 WHERE id = ?1",
            params![fx.item.id, new_desc],
        )
        .unwrap();
        conn.execute(
            "UPDATE gatekeeper_events SET task_description_sha256 = ?1 WHERE id = 'gk_ci'",
            params![new_sha],
        )
        .unwrap();
    }
    let prose_only = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Brief prose mentions approval"
        }))
        .await;
    assert_eq!(prose_only["type"], "gatekeeper_rejected", "{prose_only}");
    assert_eq!(prose_only["reason"], "non_infra_failure", "{prose_only}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 2. Seed an answered human `ci_rerun_on_yes` card whose retry has not yet
    //    executed (e.g. a recovery turn after an earlier failure).
    {
        let conn = fx.state.work_db.connect().unwrap();
        let q = boss_protocol::OperatorQuestion {
            text: "Re-run the failed macOS app test on PR #42 as an unrelated flake?".into(),
            explanation: OWNER_CI_RERUN_EXPLANATION.into(),
            answer_type: boss_protocol::OperatorAnswerType::YesNo,
        };
        let spec = boss_protocol::CiRerunOnYes {
            pr_url: fx.pr_url.clone(),
            head_sha: "sha-head-42".into(),
            job: "buildkite/mono/mac-app-build".into(),
            reason: Some("Owner-approved flake re-run".into()),
        };
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status,
             answer_json, answered_by, answered_at, created_at, gatekeeper_event_id, complete_item_on_yes, ci_rerun_json)
             VALUES ('oq_approved_1', ?1, NULL, NULL, ?2, 'answered', ?3, 'human', strftime('%s', 'now'),
             strftime('%s', 'now'), 'gk_ci', 0, ?4)",
            params![
                fx.item.id,
                serde_json::to_string(&q).unwrap(),
                serde_json::to_string(&boss_protocol::OperatorAnswer::YesNo { value: true }).unwrap(),
                serde_json::to_string(&spec).unwrap(),
            ],
        )
        .unwrap();
    }

    // 2a. Different check on the same head is still refused.
    let wrong_check = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/checks",
            "reason": "Different check than approved"
        }))
        .await;
    assert_eq!(wrong_check["type"], "gatekeeper_rejected", "{wrong_check}");
    assert_eq!(wrong_check["reason"], "non_infra_failure", "{wrong_check}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 2b. Different head commit for the same check is still refused.
    {
        let mut map = fx.probes.lock().unwrap();
        map.get_mut(&fx.pr_url).unwrap().head_ref_oid = Some("sha-head-99".into());
    }
    let wrong_head = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Head commit changed"
        }))
        .await;
    assert_eq!(wrong_head["type"], "gatekeeper_rejected", "{wrong_head}");
    assert_eq!(wrong_head["reason"], "non_infra_failure", "{wrong_head}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 2c. Exact check and exact head commit succeeds ONCE.
    {
        let mut map = fx.probes.lock().unwrap();
        map.get_mut(&fx.pr_url).unwrap().head_ref_oid = Some("sha-head-42".into());
    }
    let approved_retry = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Executing owner-approved re-run on sha-head-42"
        }))
        .await;
    assert_eq!(approved_retry["type"], "ci_job_retried", "{approved_retry}");
    assert_eq!(approved_retry["receipt"]["job_id"], "job-mac-flake");
    assert_eq!(approved_retry["receipt"]["classification_verdict"], "deterministic");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);

    // 2d. A second retry attempt is refused (the approval is single-use and the
    //     per-head retry bound is already spent).
    let second_try = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Trying to reuse consumed owner approval"
        }))
        .await;
    assert_eq!(second_try["type"], "gatekeeper_rejected", "{second_try}");
    assert_eq!(second_try["reason"], "rate_limited", "{second_try}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn owner_approved_ci_rerun_kill_switch_disables_card_binding_and_coordinator_override() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
    );
    fx.state
        .feature_flags
        .set(boss_feature_flags::OWNER_APPROVED_CI_RERUN_FLAG, false)
        .unwrap();

    let blocked_raise = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Try raising CI rerun card while kill switch is off"),
            "resolution": {
                "outcome": "raise_card",
                "on_item": fx.item.id,
                "question": {
                    "text": "Re-run the failed macOS app test on PR #42 as an unrelated flake?",
                    "explanation": OWNER_CI_RERUN_EXPLANATION,
                    "answer_type": {"kind": "yes_no"}
                },
                "complete_item_on_yes": false,
                "retry_ci_on_yes": {
                    "pr_url": "mono#42",
                    "head_sha": "sha-head-42",
                    "job": "buildkite/mono/mac-app-build"
                }
            }
        }))
        .await;
    assert_eq!(blocked_raise["type"], "gatekeeper_rejected", "{blocked_raise}");
    assert_eq!(blocked_raise["reason"], "human_only", "{blocked_raise}");
}

async fn raise_owner_rerun_card(fx: &BgCiFixture) -> String {
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND status = 'ready'",
            [&fx.item.id],
        )
        .unwrap();
    let raised = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Ask owner about re-running test check"),
            "resolution": {
                "outcome": "raise_card",
                "on_item": fx.item.id,
                "question": {
                    "text": "Re-run the failed macOS app test on PR #42 as an unrelated flake?",
                    "explanation": OWNER_CI_RERUN_EXPLANATION,
                    "answer_type": {"kind": "yes_no"}
                },
                "complete_item_on_yes": false,
                "retry_ci_on_yes": {
                    "pr_url": "mono#42",
                    "head_sha": "sha-head-42",
                    "job": "buildkite/mono/mac-app-build"
                }
            }
        }))
        .await;
    assert_eq!(raised["type"], "gatekeeper_event", "{raised}");
    fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0]
        .question
        .id
        .clone()
}

#[tokio::test(start_paused = true)]
async fn owner_approved_ci_rerun_provider_timeout_closes_reservation_so_the_owner_can_answer_yes_again() {
    let fx = BgCiFixture::with_behavior(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
        Arc::new(ReaderBehavior {
            retry_delay: true,
            ..Default::default()
        }),
    );
    let card_id = raise_owner_rerun_card(&fx).await;
    fx.state.set_bg_coordinator_pid(None);
    let yes = json!({
        "type": "answer_operator_question",
        "id": card_id,
        "answer": {"kind": "yes_no", "value": true}
    });
    let timed_out = fx.send(yes.clone()).await;
    assert_eq!(timed_out["type"], "work_error", "{timed_out}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Open
    );
    assert_eq!(
        fx.state.work_db.owner_question_ci_retry_action(&card_id).unwrap(),
        None,
        "a timed-out owner retry must not leave a pending reservation"
    );
    // A second Yes is not refused as "already used": it reaches the provider again.
    let again = fx.send(yes).await;
    assert_eq!(again["type"], "work_error", "{again}");
    assert!(!again.to_string().contains("already requested"), "{again}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn owner_approved_ci_rerun_resumes_open_card_whose_retry_already_succeeded_without_calling_the_provider() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
    );
    let card_id = raise_owner_rerun_card(&fx).await;
    let question = fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].clone();
    // The provider retry succeeded, but the answer transaction never landed.
    let action_id = fx
        .state
        .work_db
        .reserve_owner_approved_ci_retry(
            question.gatekeeper_event_id.as_deref(),
            &question.work_item_id,
            &card_id,
            &boss_work_db::OwnerCiRetryTarget {
                pr_url: &fx.pr_url,
                head_sha: "sha-head-42",
                job_key: "mac-app-build",
                build_scope: None,
            },
            json!({}),
        )
        .unwrap()
        .expect("action reserved");
    fx.state
        .work_db
        .complete_gatekeeper_ci_retry(
            &action_id,
            json!({"status": "succeeded", "retry_job_id": "job-mac-flake-retry"}),
        )
        .unwrap();

    fx.state.set_bg_coordinator_pid(None);
    let answered = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(answered["type"], "work_item_updated", "{answered}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Answered
    );
}
