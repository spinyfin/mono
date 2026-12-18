//! Worker (`boss ci log`) reads of `ReadCiJobLog`: confined to the caller's
//! own PR, and switchable off with `worker_ci_log`.

use super::*;
use crate::app::ci_jobs::handle_read_ci_job_log;

pub(super) struct HeadBranchChecker(pub(super) Arc<StdMutex<String>>);

impl boss_work_db::PrStateChecker for HeadBranchChecker {
    fn check(&self, _: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
        Ok(boss_work_db::PrOpenState::Open)
    }

    fn inspect(&self, _: &str) -> anyhow::Result<boss_work_db::PrInspect> {
        Ok(boss_work_db::PrInspect {
            open_state: boss_work_db::PrOpenState::Open,
            head_sha: None,
            head_ref_name: Some(self.0.lock().unwrap().clone()),
        })
    }
}

fn self_pid() -> libc::pid_t {
    std::process::id() as libc::pid_t
}

fn fixture() -> BgCiFixture {
    BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/bazel-build-test", "job-test")],
        vec![bk_job("job-test", "bazel-build-test", "empiricist", 1)],
    )
}

/// Register this process as the live worker of a new execution on `work_item_id`.
fn register_worker(fx: &BgCiFixture, work_item_id: &str, kind: boss_protocol::ExecutionKind) -> String {
    let execution = fx
        .state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(kind)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    // The fixture names this process the background coordinator; drop that so
    // the engine sees it only as a worker.
    fx.state.set_bg_coordinator_pid(None);
    fx.state.worker_registry.register(self_pid(), execution.id.clone());
    execution.id
}

async fn read(fx: &BgCiFixture, run_id: Option<&str>, pr: &str) -> FrontendEvent {
    let sink = crate::app::tests::make_session_sink();
    let ctx = Dispatch::builder()
        .server_state(fx.state.clone())
        .work_db(fx.state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-test")
        .request_id("req-1")
        .peer_pid(self_pid())
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    handle_read_ci_job_log(
        ctx,
        FrontendRequest::ReadCiJobLog {
            run_id: run_id.map(str::to_owned),
            pr: pr.to_owned(),
            job: None,
        },
    )
    .await;
    sink.close();
    sink.next().await.expect("handler must send a response").payload
}

fn assert_log_for(event: FrontendEvent, pr_url: &str) {
    match event {
        FrontendEvent::CiJobLog { log } => {
            assert_eq!(log.pr_url, pr_url);
            assert_eq!(log.job_id.as_deref(), Some("job-test"));
        }
        other => panic!("expected a CI log, got {other:?}"),
    }
}

fn assert_refused(event: FrontendEvent, needle: &str) {
    match event {
        FrontendEvent::WorkError { message } => assert!(message.contains(needle), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn revision_worker_reads_the_parent_pr_by_number_or_url() {
    let fx = fixture();
    let run_id = register_worker(&fx, &fx.item.id, boss_protocol::ExecutionKind::RevisionImplementation);

    for pr in ["42", "mono#42", fx.pr_url.as_str()] {
        assert_log_for(read(&fx, Some(&run_id), pr).await, &fx.pr_url);
    }
}

#[tokio::test]
async fn review_worker_reads_the_pr_under_review() {
    let fx = fixture();
    let parent = fx.state.work_db.get_revision_chain_root_task_id(&fx.item.id).unwrap();
    let run_id = register_worker(&fx, &parent, boss_protocol::ExecutionKind::PrReview);

    assert_log_for(read(&fx, Some(&run_id), "42").await, &fx.pr_url);
}

#[tokio::test]
async fn worker_is_refused_an_unrelated_pr() {
    let fx = fixture();
    let run_id = register_worker(&fx, &fx.item.id, boss_protocol::ExecutionKind::RevisionImplementation);

    for pr in ["99", "mono#99", "https://github.com/spinyfin/mono/pull/99"] {
        assert_refused(read(&fx, Some(&run_id), pr).await, "only for their own PR");
        // Omitting the run id does not lift the confinement.
        assert_refused(read(&fx, None, pr).await, "only for their own PR");
    }
}

#[tokio::test]
async fn worker_reads_a_pr_it_opened_before_the_engine_binds_it() {
    let fx = fixture();
    let product_id = fx.item.product_id.clone();
    let chore = boss_engine_runtime::test_support::create_test_chore_manual(&fx.state.work_db, product_id, "New work");
    let run_id = register_worker(&fx, &chore.id, boss_protocol::ExecutionKind::ChoreImplementation);

    // Someone else's branch: not this worker's PR.
    assert_refused(read(&fx, Some(&run_id), "99").await, "not verifiably yours");

    *fx.pr_head.lock().unwrap() = format!("boss/{run_id}");
    assert_log_for(
        read(&fx, Some(&run_id), "99").await,
        "https://github.com/spinyfin/mono/pull/99",
    );
}

#[tokio::test]
async fn worker_cannot_claim_another_run() {
    let fx = fixture();
    register_worker(&fx, &fx.item.id, boss_protocol::ExecutionKind::RevisionImplementation);

    assert_refused(read(&fx, Some("exec_someone_else"), "42").await, "BOSS_RUN_ID");
}

#[tokio::test]
async fn worker_reads_are_refused_when_the_kill_switch_is_off() {
    let fx = fixture();
    let run_id = register_worker(&fx, &fx.item.id, boss_protocol::ExecutionKind::RevisionImplementation);
    fx.state
        .feature_flags
        .set(boss_feature_flags::WORKER_CI_LOG_FLAG, false)
        .unwrap();

    assert_refused(read(&fx, Some(&run_id), "42").await, "worker_ci_log");
}
