//! Integration tests for background coordinator CI job log read and
//! infrastructure-classified job retry verbs (`ReadCiJobLog`, `RetryCiJob`).

use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use boss_ci_log_reader::{BuildkiteBuild, BuildkiteJob, CiLogReader, JobOutcome, JobRetry};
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
    probes: std::collections::HashMap<String, PrLifecycleProbe>,
}

#[async_trait]
impl MergeProbe for StubMergeProbe {
    async fn probe(&self, pr_url: &str) -> anyhow::Result<PrLifecycleProbe> {
        self.probes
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
    on_retry: StdMutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

#[async_trait]
impl CiLogReader for StubCiLogReader {
    async fn read_log_tail(&self, _job_id: &str, n_lines: usize) -> anyhow::Result<String> {
        Ok(boss_ci_log_reader::tail_lines(&self.log, n_lines))
    }

    async fn read_log_full(&self, _job_id: &str) -> anyhow::Result<String> {
        Ok(self.log.clone())
    }

    async fn read_build_record(&self) -> anyhow::Result<Option<BuildkiteBuild>> {
        anyhow::ensure!(
            !self.behavior.metadata_missing.load(Ordering::SeqCst),
            "metadata unavailable"
        );
        Ok(self.build.clone())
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
    retry_calls: Arc<AtomicUsize>,
    retried_job_ids: Arc<StdMutex<Vec<String>>>,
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

        let (state, dir) = test_server_state_with_overrides(ServerStateOverrides {
            merge_probe: Some(Arc::new(StubMergeProbe { probes })),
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
            retry_calls,
            retried_job_ids,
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
        .check_bg_ci_retry_allowed(&binding, &fx.pr_url, successor, successor_scope)
        .unwrap_err();
    assert!(error.to_string().contains("Rate limit"), "{error}");
    let conn = fx.state.work_db.connect().unwrap();
    conn.execute("UPDATE gatekeeper_actions SET created_at = CAST(strftime('%s','now') AS INTEGER) - 3601 WHERE action_kind = 'retry_ci_job'", []).unwrap();
    drop(conn);
    fx.state
        .work_db
        .check_bg_ci_retry_allowed(&binding, &fx.pr_url, successor, successor_scope)
        .unwrap();
    let again = fx
        .send(json!({"type": "retry_ci_job", "pr": "mono#42", "reason": "hour elapsed"}))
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
