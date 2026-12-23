//! Antigravity reviewer coverage at two layers:
//!
//! * Handler-level: `call_with_peer` drives `SubmitProposal` against a fake
//!   app runtime so attribution, engine-assigned `agy-1` ids, and a
//!   supervisor verdict citing that id are covered without starting `serve`.
//! * Isolated-engine: `serve_with_overrides` binds a test-fixture frontend
//!   socket. A fixture agy worker (the test process registered in the
//!   engine's worker registry) submits a non-empty review report over that
//!   socket; the supervisor consolidation prompt is rendered from the
//!   persisted reports; the verdict citing the extracted `agy-1` id is
//!   delivered back over the same socket.
//!
//! Neither path launches a live Antigravity CLI.
use super::{
    call_with_peer, new_execution, review_classification, submit_request, submitted, test_server_state_with_fakes, *,
};
use boss_engine_app::app::test_api::{ServeOverrides, serve_with_overrides};
use boss_engine_runtime::config::{RuntimeConfig, WorkConfig};
use boss_engine_runtime::worker_registry::WorkerRegistry;
use boss_protocol::{
    FrontendEvent, FrontendEventEnvelope, FrontendRequest, FrontendRequestEnvelope, ProposalKind, ProposalState,
    ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchStatus, ReviewDrivers, WorkerProposal,
};
use boss_tmux::{CommandOutput, CommandRunner, Tmux};
use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

/// Fake tmux runner for the isolated engine: every command reports "no tmux
/// server", so the engine can never reach a real tmux socket from this test.
struct NoTmuxRunner;

#[async_trait::async_trait]
impl CommandRunner for NoTmuxRunner {
    async fn run(&self, _program: &Path, _args: &[OsString], _cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        Ok(CommandOutput {
            success: false,
            code: Some(1),
            stdout: String::new(),
            stderr: "no server running (test fake)".to_owned(),
        })
    }
}

fn finding(title: &str) -> Value {
    json!({
        "severity": "high", "category": "correctness", "confidence": "high",
        "file": "src/lib.rs", "title": title, "problem": "p", "impact": "i",
        "suggested_fix": "f", "static_evidence": "e", "needs_runtime_verification": false
    })
}

fn report_with(batch_id: &str, findings: Vec<Value>) -> Value {
    json!({
        "batch_id": batch_id,
        "target_sha": "head-sha",
        "report": {
            "batch_id": batch_id,
            "pr_url": "https://github.com/example/repo/pull/42",
            "target_sha": "head-sha",
            "phase": "pre_merge",
            "summary": "Reported.",
            "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []},
            "findings": findings
        }
    })
}

async fn submit_as(state: &Arc<ServerState>, execution_id: &str, kind: ProposalKind, payload: Value) -> WorkerProposal {
    state
        .worker_registry
        .register(std::process::id() as libc::pid_t, execution_id.to_owned());
    submitted(
        call_with_peer(
            state,
            Some(std::process::id() as libc::pid_t),
            submit_request(execution_id, kind, payload),
        )
        .await,
    )
    .0
}

#[tokio::test]
async fn agy_leaf_findings_flow_through_the_rpc_seam_to_a_supervisor_verdict() {
    let (state, dir) = test_server_state_with_fakes();
    state
        .work_db
        .set_review_drivers(ReviewDrivers::new("claude", "agy"))
        .unwrap();
    let (_ordinary_execution_id, root_id) = new_execution(&state, "Review target");
    let boss_work_db::ReviewBatchDispatch::Created { batch, executions } = state
        .work_db
        .create_pre_merge_review_batch(
            boss_work_db::ReviewBatchCreateInput::builder()
                .cycle_root_id(root_id.clone())
                .base_sha("base-sha")
                .classification(review_classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head-sha")
                .build(),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected a fresh review batch")
    };
    let members = state.work_db.review_batch_members(&batch.id).unwrap();
    let agy_member = members
        .iter()
        .find(|member| member.role == ReviewBatchMemberRole::AgyReviewer)
        .expect("the configured pair must mint an agy leaf");
    let agy_execution = agy_member.execution_id.clone().unwrap();
    let claude_execution = members
        .iter()
        .find(|member| member.role == ReviewBatchMemberRole::ClaudeReviewer)
        .and_then(|member| member.execution_id.clone())
        .unwrap();
    assert!(executions.iter().any(|execution| execution.id == agy_execution));
    for (execution_id, run_id) in [(&agy_execution, "review-1"), (&claude_execution, "review-2")] {
        state
            .work_db
            .start_execution_run(
                execution_id,
                run_id,
                "repo",
                &format!("lease-{run_id}"),
                &format!("workspace-{run_id}"),
                dir.path().to_str().unwrap(),
            )
            .unwrap();
    }
    assert_eq!(
        boss_engine_completion::driver_transcript::resolve_execution_driver_slug(&state.work_db, &agy_execution)
            .as_deref(),
        Some("agy"),
        "the agy leaf's transcript must be read with the agy driver, not the review-pool Claude override",
    );

    let agy_report = submit_as(
        &state,
        &agy_execution,
        ProposalKind::ReviewReport,
        report_with(&batch.id, vec![finding("agy-found defect")]),
    )
    .await;
    assert_eq!(agy_report.state, ProposalState::Applied);
    let stored: Value = serde_json::from_str(&agy_report.payload_json).unwrap();
    assert_eq!(stored["report"]["findings"][0]["id"], "agy-1");
    assert_eq!(
        state.work_db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Collecting
    );

    let claude_report = submit_as(
        &state,
        &claude_execution,
        ProposalKind::ReviewReport,
        report_with(&batch.id, vec![]),
    )
    .await;
    assert_eq!(claude_report.state, ProposalState::Applied);
    assert_eq!(
        state.work_db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Supervising
    );

    let supervisor = state
        .work_db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::Supervisor)
        .unwrap();
    let supervisor_execution = supervisor.execution_id.unwrap();
    state
        .work_db
        .start_execution_run(
            &supervisor_execution,
            "review-3",
            "repo",
            "lease-review-3",
            "workspace-review-3",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    let verdict = submit_as(
        &state,
        &supervisor_execution,
        ProposalKind::ReviewVerdict,
        json!({
            "batch_id": batch.id,
            "verdict": {
                "batch_id": batch.id,
                "pr_url": "https://github.com/example/repo/pull/42",
                "target_sha": "head-sha",
                "phase": "pre_merge",
                "summary": "One confirmed defect.",
                "revision_warranted": true,
                "findings": [{
                    "id": "C1", "severity": "high", "category": "correctness", "confidence": "high",
                    "file": "src/lib.rs", "title": "Consolidated defect", "detail": "Merged.",
                    "sources": ["agy-1"]
                }],
                "rejected": [],
                "contradictions": []
            }
        }),
    )
    .await;
    assert_eq!(verdict.state, ProposalState::Proposed, "{verdict:?}");
    assert_eq!(
        state.work_db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Applying
    );
    let members = state.work_db.review_batch_members(&batch.id).unwrap();
    assert!(
        members
            .iter()
            .filter(|member| member.role.leaf_driver_slug().is_some())
            .all(|member| member.status == ReviewBatchMemberStatus::Reported)
    );
}

async fn rpc_over_socket(socket_path: &std::path::Path, request_id: &str, payload: FrontendRequest) -> FrontendEvent {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let stream = UnixStream::connect(socket_path).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let request = FrontendRequestEnvelope {
        request_id: request_id.to_owned(),
        payload,
    };
    write
        .write_all(format!("{}\n", serde_json::to_string(&request).unwrap()).as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            let env: FrontendEventEnvelope = serde_json::from_str(&line).unwrap();
            if env.request_id.as_deref() == Some(request_id) {
                return env.payload;
            }
        }
        panic!("socket closed before replying to {request_id}")
    })
    .await
    .expect("socket RPC timed out")
}

async fn submit_over_socket(
    worker_registry: &WorkerRegistry,
    socket_path: &std::path::Path,
    request_id: &str,
    execution_id: &str,
    kind: ProposalKind,
    payload: Value,
) -> WorkerProposal {
    worker_registry.register(std::process::id() as libc::pid_t, execution_id.to_owned());
    match rpc_over_socket(socket_path, request_id, submit_request(execution_id, kind, payload)).await {
        FrontendEvent::ProposalSubmitted { proposal, .. } => proposal,
        other => panic!("expected ProposalSubmitted over socket, got {other:?}"),
    }
}

fn extract_agy_finding_id_from_supervisor_prompt(prompt: &str) -> String {
    let agy_section = prompt
        .split("### agy reviewer")
        .nth(1)
        .expect("supervisor consolidation prompt must include the agy reviewer section");
    let after_id_key = agy_section
        .split("\"id\": \"")
        .nth(1)
        .expect("agy reviewer findings block must carry an engine-assigned id");
    after_id_key
        .split('"')
        .next()
        .expect("finding id must be terminated by a quote")
        .to_owned()
}

async fn wait_for_engine_socket(path: &Path, server: &tokio::task::JoinHandle<anyhow::Result<()>>) {
    let start = Instant::now();
    loop {
        // Connect rather than test for the file: `bind` creates it before
        // `listen`, and a connect in between is refused.
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            return;
        }
        if server.is_finished() {
            panic!("isolated engine exited before binding {}", path.display());
        }
        if start.elapsed() > Duration::from_secs(30) {
            panic!("isolated engine never bound {}", path.display());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Isolated-engine agy review: `serve_with_overrides` on a test-fixture
/// `--socket-path`, a fixture agy worker submitting a non-empty report over
/// that socket, the supervisor consolidation prompt rendered from the
/// persisted reports, and the verdict delivered over the same socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn isolated_engine_agy_review_flow_renders_supervisor_input_and_applies_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("boss-test-agy-review.sock");
    let events_path = dir.path().join("boss-test-agy-review.events.sock");
    let db_path = dir.path().join("state.db");
    let worker_registry = WorkerRegistry::new();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(db_path.clone())
            .tmux_socket_path(dir.path().join("tmux.sock"))
            .build(),
        None,
    ));
    let socket_for_serve = socket_path.clone();
    let events_for_serve = events_path.clone();
    let registry_for_serve = worker_registry.clone();
    let fake_tmux = Tmux::with_runner_and_socket(
        std::path::PathBuf::from("/nonexistent/tmux"),
        Arc::new(NoTmuxRunner),
        dir.path().join("tmux.sock"),
    )
    .unwrap();
    let server_task = tokio::spawn(async move {
        serve_with_overrides(
            cfg,
            socket_for_serve,
            None,
            Some(events_for_serve),
            None,
            None,
            ServeDependencies {
                overrides: ServeOverrides {
                    worker_registry: Some(registry_for_serve),
                    tmux: Some(fake_tmux),
                    ..Default::default()
                },
                credentials: test_credentials(),
            },
        )
        .await
    });
    wait_for_engine_socket(&socket_path, &server_task).await;

    // Configure the reviewer pair over the real Unix socket and verify readback.
    match rpc_over_socket(
        &socket_path,
        "set-drivers",
        FrontendRequest::SetReviewDrivers {
            drivers: ReviewDrivers::new("claude", "agy"),
        },
    )
    .await
    {
        FrontendEvent::ReviewDriversResult { current, .. } => {
            assert_eq!(current, ReviewDrivers::new("claude", "agy"));
        }
        other => panic!("expected ReviewDriversResult reply, got {other:?}"),
    }
    match rpc_over_socket(&socket_path, "get-drivers", FrontendRequest::GetReviewDrivers).await {
        FrontendEvent::ReviewDriversResult { current, .. } => {
            assert_eq!(current, ReviewDrivers::new("claude", "agy"));
        }
        other => panic!("expected ReviewDriversResult reply, got {other:?}"),
    }

    let work_db = boss_work_db::test_support::open_with_cached_schema(db_path).unwrap();
    let product = boss_engine_runtime::test_support::create_test_product(&work_db);
    let root =
        boss_engine_runtime::test_support::create_test_chore_manual(&work_db, product.id, "Isolated agy review target");
    work_db
        .update_work_item(
            &root.id,
            boss_protocol::WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    let boss_work_db::ReviewBatchDispatch::Created { batch, .. } = work_db
        .create_pre_merge_review_batch(
            boss_work_db::ReviewBatchCreateInput::builder()
                .cycle_root_id(root.id.clone())
                .base_sha("base-sha")
                .classification(review_classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head-sha")
                .build(),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected a fresh review batch")
    };

    let members = work_db.review_batch_members(&batch.id).unwrap();
    let agy_member = members
        .iter()
        .find(|member| member.role == ReviewBatchMemberRole::AgyReviewer)
        .unwrap_or_else(|| panic!("the configured pair must mint an agy leaf: {members:?}"));
    assert_eq!(agy_member.requested_driver, "agy");
    assert_eq!(agy_member.resolved_model, "gemini-helium");
    assert_eq!(agy_member.provider_effort, "medium");
    let agy_execution = agy_member.execution_id.clone().unwrap();
    let claude_execution = members
        .iter()
        .find(|member| member.role == ReviewBatchMemberRole::ClaudeReviewer)
        .and_then(|member| member.execution_id.clone())
        .unwrap();

    for (execution_id, run_id) in [(&agy_execution, "review-1"), (&claude_execution, "review-2")] {
        work_db
            .start_execution_run(
                execution_id,
                run_id,
                "repo",
                &format!("lease-{run_id}"),
                &format!("workspace-{run_id}"),
                dir.path().to_str().unwrap(),
            )
            .unwrap();
    }
    assert_eq!(
        boss_engine_completion::driver_transcript::resolve_execution_driver_slug(&work_db, &agy_execution).as_deref(),
        Some("agy"),
    );

    // Hold every pool (reviews included) so the engine's own coordinator never
    // claims or launches the review executions this test drives by hand.
    if let FrontendEvent::Error { message, .. } = rpc_over_socket(
        &socket_path,
        "pause-dispatch",
        FrontendRequest::SetDispatchPaused {
            paused: true,
            reason: Some("isolated agy review test drives executions itself".to_owned()),
            scope: Some(boss_protocol::DispatchPauseScope::AllSpawns),
        },
    )
    .await
    {
        panic!("pausing dispatch failed: {message}");
    }

    // Fixture agy worker submits a non-empty review report over the real socket.
    let agy_report = submit_over_socket(
        &worker_registry,
        &socket_path,
        "agy-report",
        &agy_execution,
        ProposalKind::ReviewReport,
        report_with(&batch.id, vec![finding("agy-found defect")]),
    )
    .await;
    assert_eq!(agy_report.state, ProposalState::Applied);

    // Fixture claude worker submits an empty-findings report over the real socket.
    let claude_report = submit_over_socket(
        &worker_registry,
        &socket_path,
        "claude-report",
        &claude_execution,
        ProposalKind::ReviewReport,
        report_with(&batch.id, vec![]),
    )
    .await;
    assert_eq!(claude_report.state, ProposalState::Applied);
    assert_eq!(
        work_db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Supervising
    );

    // Render the real supervisor consolidation prompt from the persisted DB
    // reports and verify the agy finding appears with its engine-assigned id.
    let brief = boss_engine_runtime::pr_review::ReviewBriefPacket::builder()
        .task_name("Isolated agy review target")
        .work_item_brief("Verify agy leaf output flows into supervisor consolidation.")
        .build();
    let destination = boss_engine_runtime::pr_review::ReviewerReportDestination::builder()
        .batch_id(batch.id.clone())
        .pr_url("https://github.com/example/repo/pull/42")
        .target_sha("head-sha")
        .phase(ReviewBatchPhase::PreMerge)
        .body_path(dir.path().join("verdict.json").to_str().unwrap())
        .build();
    let supervisor_prompt =
        boss_execution_runner::render_batch_supervisor_prompt(&work_db, &root.id, &brief, &destination, "example/repo")
            .unwrap();
    assert!(supervisor_prompt.contains("### agy reviewer"), "{supervisor_prompt}");
    assert!(supervisor_prompt.contains("agy-found defect"), "{supervisor_prompt}");
    let extracted_agy_id = extract_agy_finding_id_from_supervisor_prompt(&supervisor_prompt);
    assert_eq!(extracted_agy_id, "agy-1");

    // Fixture supervisor worker reads the extracted id from the rendered
    // consolidation input and submits its verdict over the real socket.
    let supervisor_execution = work_db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::Supervisor)
        .and_then(|member| member.execution_id)
        .unwrap();
    work_db
        .start_execution_run(
            &supervisor_execution,
            "review-3",
            "repo",
            "lease-review-3",
            "workspace-review-3",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    let verdict = submit_over_socket(
        &worker_registry,
        &socket_path,
        "supervisor-verdict",
        &supervisor_execution,
        ProposalKind::ReviewVerdict,
        json!({
            "batch_id": batch.id,
            "verdict": {
                "batch_id": batch.id,
                "pr_url": "https://github.com/example/repo/pull/42",
                "target_sha": "head-sha",
                "phase": "pre_merge",
                "summary": "Consolidated agy finding.",
                "revision_warranted": true,
                "findings": [{
                    "id": "C1", "severity": "high", "category": "correctness", "confidence": "high",
                    "file": "src/lib.rs", "title": "Consolidated defect", "detail": "From agy leaf.",
                    "sources": [extracted_agy_id]
                }],
                "rejected": [],
                "contradictions": []
            }
        }),
    )
    .await;
    assert_eq!(verdict.state, ProposalState::Proposed, "{verdict:?}");
    assert_eq!(
        work_db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Applying
    );
    let members = work_db.review_batch_members(&batch.id).unwrap();
    assert!(
        members
            .iter()
            .filter(|member| member.role.leaf_driver_slug().is_some())
            .all(|member| member.status == ReviewBatchMemberStatus::Reported)
    );
    // The engine must not have launched or failed any of these executions on
    // its own: each is either still Running (as this test left it) or
    // Completed by an accepted report, never Claimed, Failed or Orphaned.
    for member in &members {
        if let Some(execution_id) = member.execution_id.as_deref() {
            let status = work_db.get_execution(execution_id).unwrap().status;
            assert!(
                matches!(
                    status,
                    boss_protocol::ExecutionStatus::Running | boss_protocol::ExecutionStatus::Completed
                ),
                "engine moved {execution_id} to {status:?} on its own",
            );
        }
    }
    server_task.abort();
}
