pub(super) use super::test_api::{engine_request_envelope, make_session_sink};
use super::*;
use boss_engine_runtime::test_support::request_manual_execution;

/// Build a `ServerState` backed by a throwaway on-disk DB. The returned
/// `TempDir` must be kept alive for as long as the `ServerState` is used —
/// dropping it deletes the backing `state.db`.
pub(super) fn test_server_state() -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = super::test_api::proposal_server::test_server_state();
    (state.inner.clone(), dir)
}

pub(super) fn test_server_state_with_overrides(
    overrides: ServerStateOverrides,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = super::test_api::proposal_server::test_server_state_with_overrides(overrides);
    (state.inner.clone(), dir)
}

/// Like [`test_server_state`], but wires
/// [`boss_engine_runtime::test_support::AlwaysSucceedsCube`] /
/// [`boss_engine_runtime::test_support::AlwaysSucceedsRunner`] in place of the
/// production `CommandCubeClient` / `PaneSpawnRunner`. Use this for any
/// app-level test that drives a dispatch far enough to reach a real
/// `drain_ready_queue` claim — the production collaborators shell out to
/// the real `cube` binary and spawn a real pane, which makes such a test
/// both side-effecting and dependent on host state (pool/capability/
/// scheduling) rather than deterministic.
pub(super) fn test_server_state_with_fakes() -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = super::test_api::proposal_server::test_server_state_with_fakes();
    (state.inner.clone(), dir)
}

/// Build a server with deterministic PR state for comment submission.
pub(super) fn test_server_state_with_pr_state_checker(
    checker: Arc<dyn boss_work_db::PrStateChecker>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = super::test_api::proposal_server::test_server_state_with_pr_state_checker(checker);
    (state.inner.clone(), dir)
}

/// Like [`test_server_state_with_fakes`], but also swaps in a fake
/// [`boss_engine_completion::BranchVerifier`] so a test that drives a real
/// `ServerState` through the production events-socket dispatch path (rather
/// than calling a completion-handler method directly) can make the GitHub
/// head-fetch fail deterministically. This reproduces an unreachable
/// completion seam without a live network call and without relying on the
/// test sandbox's `gh` process-exec denial to fail the call for us.
pub(super) fn test_server_state_with_source_collector(
    collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) =
        super::test_api::proposal_server::test_server_state_with_source_collector(collector, branch_verifier);
    (state.inner.clone(), dir)
}

/// Like [`test_server_state_with_fakes`], but also swaps in a fake
/// [`boss_engine_completion::PrDetector`] so a test that drives the `run_done`
/// delivery path through the real RPC handler gets a deterministic
/// branch-keyed detection result instead of the sandbox's denied `gh`
/// process-exec (which the engine correctly reads as "GitHub unreachable",
/// not as "no PR"). `workspace_diff_verifier` likewise replaces the
/// jj-subprocess workspace check when a test supplies explicit evidence.
pub(super) fn test_server_state_with_fakes_and_pr_detector(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = super::test_api::proposal_server::test_server_state_with_fakes_and_pr_detector(
        pr_detector,
        workspace_diff_verifier,
    );
    (state.inner.clone(), dir)
}

pub(super) use super::test_api::proposal_server::SettableHeadRefVerifier;

pub(super) fn test_server_state_with_fakes_branch_verifier_and_pr_state(
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
    pr_state_checker: Option<Arc<dyn boss_work_db::PrStateChecker>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = super::test_api::proposal_server::test_server_state_with_fakes_branch_verifier_and_pr_state(
        branch_verifier,
        pr_state_checker,
    );
    (state.inner.clone(), dir)
}

pub(super) use boss_engine_app_test_support::tmux_stub;
pub(super) use boss_engine_app_test_support::worker_helpers::*;
mod capture;
mod coordinator_thread_followup;
mod coordinator_threads;

mod driver_traffic_levels;
mod wait_resume;
mod zero_share_spawn_streak;
mod finding_decision_loop {
    use super::*;
    use boss_engine_utility_model::{UtilityCall, UtilityModel, UtilityModelError, UtilityTask};
    use boss_feature_flags::FINDING_DECISION_PROPOSE_AGENT_FLAG;
    use boss_protocol::{
        CreateChoreInput, CreateExecutionInput, CreateProductInput, ExecutionKind, OperatorAnswerType,
        OperatorChoiceOption, OperatorQuestion,
    };
    use boss_work_db::WorkDbTestCreators;
    use rusqlite::params;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Debug)]
    struct FailingModel {
        finding_decision_resolves: AtomicUsize,
    }

    impl FailingModel {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                finding_decision_resolves: AtomicUsize::new(0),
            })
        }
    }

    impl UtilityModel for FailingModel {
        fn provider_id(&self) -> &str {
            "test"
        }

        fn resolve(&self, task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
            if task == UtilityTask::FindingDecision {
                self.finding_decision_resolves.fetch_add(1, Ordering::SeqCst);
            }
            Err(UtilityModelError::NoCredentials {
                task,
                provider: "test".into(),
                tried: vec!["BOSS_UTILITY_MODEL_FINDING_DECISION".into()],
            })
        }
    }

    pub(super) struct EphemeralFrontendSocket {
        path: std::path::PathBuf,
        _dir: tempfile::TempDir,
        accept_task: tokio::task::JoinHandle<()>,
    }

    impl EphemeralFrontendSocket {
        fn bind(state: Arc<ServerState>) -> Self {
            let env_tmp = std::env::temp_dir();
            let base = if env_tmp.join("bfd-00000000").join("f.sock").as_os_str().len() < 96 {
                env_tmp
            } else {
                std::path::PathBuf::from("/tmp")
            };
            let dir = tempfile::Builder::new().prefix("bfd-").tempdir_in(base).unwrap();
            let path = dir.path().join("f.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let accept_task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let verified_pid = super::super::peer_pid(&stream).ok();
                    let proc_name = super::super::session_end::peer_process_name(verified_pid);
                    let state = Arc::clone(&state);
                    tokio::spawn(async move {
                        let _ = super::super::frontend_connection::handle_frontend_connection_named(
                            stream,
                            state,
                            verified_pid,
                            proc_name,
                        )
                        .await;
                    });
                }
            });
            Self {
                path,
                _dir: dir,
                accept_task,
            }
        }
    }

    impl Drop for EphemeralFrontendSocket {
        fn drop(&mut self) {
            self.accept_task.abort();
        }
    }

    pub(super) fn server_state_with_socket(
        overrides: ServerStateOverrides,
    ) -> (Arc<ServerState>, tempfile::TempDir, EphemeralFrontendSocket) {
        let (state, dir) = test_server_state_with_overrides(overrides);
        let socket = EphemeralFrontendSocket::bind(Arc::clone(&state));
        *state
            .frontend_socket_path
            .lock()
            .expect("frontend_socket_path mutex poisoned") = Some(socket.path.clone());
        (state, dir, socket)
    }

    fn seed_confirmation_with_task(db: &WorkDb, with_pr_snapshot: bool) -> (String, OperatorQuestion) {
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Decisions")
                    .repo_remote_url("https://github.com/example/repo")
                    .build(),
            )
            .unwrap();
        let task = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("Change queue ordering")
                    .description("Finding: repair old links. Rationale: production data would change.")
                    .build(),
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&task.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .build(),
            )
            .unwrap();
        let question = OperatorQuestion {
            text: "Accept leaving old queue links alone?".into(),
            explanation: "Original evidence: old links expire when the conflict fix finishes.".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume(boss_work_db::CONFIRM_REJECTIONS),
                OperatorChoiceOption::resume(boss_work_db::OVERTURN_REJECTIONS),
            ]),
        };
        let conn = db.connect().unwrap();
        if with_pr_snapshot {
            conn.execute(
                "UPDATE work_executions SET pr_title_before = 'First come, first served', pr_body_before = 'Stop new conflict fixes jumping the queue' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO operator_questions(id, work_item_id, execution_id, proposal_id, question_json, original_question_json, status, created_at) VALUES ('oq_example', ?1, ?2, 'example', ?3, ?3, 'open', '1')",
            params![task.id, execution.id, serde_json::to_string(&question).unwrap()],
        )
        .unwrap();
        (task.id, question)
    }

    fn seed_confirmation(db: &WorkDb, with_pr_snapshot: bool) -> OperatorQuestion {
        seed_confirmation_with_task(db, with_pr_snapshot).1
    }

    fn write_agent_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn valid_decisions_json(title: &str) -> String {
        serde_json::json!({
            "decisions": [{
                "id": "confirmation",
                "title": title,
                "asking": "PR #4253 makes queued fixes run first come, first served.",
                "wants": "Apply the new order to fixes already queued at upgrade time.",
                "increase": "A one-time cleanup of saved wait links plus an upgrade test.",
                "drop": "Only PRs mid-queue during upgrade keep the old order temporarily.",
                "choice": boss_work_db::CONFIRM_REJECTIONS,
                "reason": "A temporary ordering difference does not justify rewriting live data."
            }]
        })
        .to_string()
    }

    fn stored_question(db: &WorkDb) -> OperatorQuestion {
        let stored: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = 'oq_example'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&stored).unwrap()
    }

    fn finished(db: &WorkDb) -> i64 {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT finished FROM finding_decision_explanations WHERE question_id = 'oq_example'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn valid_submission_rewrites_question_and_records_resolved_model_usage_for_owner() {
        let script_dir = tempfile::tempdir().unwrap();
        let payload = valid_decisions_json("Leave queued revision links untouched on upgrade?");
        let agent = write_agent_script(
            script_dir.path(),
            "valid-agent.sh",
            &format!(
                "test -f input.json\n\
                 cat > scratch/decisions.json <<'JSON'\n{payload}\nJSON\n\
                 \"$BOSS_BIN\" propose finding-decision --question-id oq_example --file scratch/decisions.json >/dev/null\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"msg_valid_1\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":310,\"output_tokens\":145,\"cache_creation_input_tokens\":1200,\"cache_read_input_tokens\":0,\"cache_creation\":{{\"ephemeral_5m_input_tokens\":1200,\"ephemeral_1h_input_tokens\":0}}}}}}}}'"
            ),
        );
        let model = FailingModel::new();
        let (state, _dir, _socket) = server_state_with_socket(ServerStateOverrides {
            utility_model: Some(model.clone()),
            propose_agent_program: Some(agent),
            ..Default::default()
        });
        let (task_id, original) = seed_confirmation_with_task(&state.work_db, true);

        super::super::finding_decision::prepare(&state, true).await.unwrap();

        assert_eq!(
            model.finding_decision_resolves.load(Ordering::SeqCst),
            0,
            "default-on agent flag must not call the legacy direct API"
        );
        let rewritten = stored_question(&state.work_db);
        assert_eq!(rewritten.text, "Leave queued revision links untouched on upgrade?");
        assert_eq!(rewritten.answer_type, original.answer_type);
        assert!(rewritten.explanation.contains("What this question is asking:"));
        assert!(rewritten.explanation.ends_with(&original.explanation));
        assert_eq!(finished(&state.work_db), 1);

        let recorded: (String, String, i64, i64, i64, Option<String>) = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT utility_task, model, input_tokens, output_tokens, cache_creation_5m_tokens, owner_task_id
                 FROM utility_call_usage WHERE call_id = 'msg_valid_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(
            recorded,
            (
                "finding_decision".into(),
                "claude-sonnet-5-5".into(),
                310,
                145,
                1200,
                Some(task_id),
            )
        );
    }

    #[tokio::test]
    async fn invalid_submission_returns_field_errors_and_succeeds_after_in_run_correction() {
        let script_dir = tempfile::tempdir().unwrap();
        let invalid_payload = serde_json::json!({
            "decisions": [{
                "id": "confirmation",
                "title": "Keep it out?",
                "asking": "PR changes order.",
                "wants": "Apply to queued items.",
                "increase": "Small cleanup.",
                "drop": "Temporary difference.",
                "choice": "Decide for yourself",
                "reason": "The worker recorded a scope_disposition."
            }]
        })
        .to_string();
        let valid_payload = valid_decisions_json("Fixed after field-level feedback?");
        let agent = write_agent_script(
            script_dir.path(),
            "retry-agent.sh",
            &format!(
                "cat > scratch/decisions.json <<'JSON'\n{invalid_payload}\nJSON\n\
                 if \"$BOSS_BIN\" propose finding-decision --question-id oq_example --file scratch/decisions.json >scratch/out1 2>scratch/err1; then\n\
                   echo 'expected invalid submission to fail' >&2\n\
                   exit 1\n\
                 fi\n\
                 grep -q 'decisions\\[0\\]\\.choice' scratch/err1\n\
                 grep -q 'decisions\\[0\\]\\.reason' scratch/err1\n\
                 cat > scratch/decisions.json <<'JSON'\n{valid_payload}\nJSON\n\
                 \"$BOSS_BIN\" propose finding-decision --question-id oq_example --file scratch/decisions.json >/dev/null\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"msg_retry_1\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":200,\"output_tokens\":90,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}}}}'\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"msg_retry_2\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":40,\"output_tokens\":85,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":290}}}}}}'"
            ),
        );
        let (state, _dir, _socket) = server_state_with_socket(ServerStateOverrides {
            propose_agent_program: Some(agent),
            ..Default::default()
        });
        let (task_id, _) = seed_confirmation_with_task(&state.work_db, true);

        super::super::finding_decision::prepare(&state, true).await.unwrap();

        assert_eq!(
            stored_question(&state.work_db).text,
            "Fixed after field-level feedback?"
        );
        let count: i64 = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM utility_call_usage WHERE owner_task_id = ?1 AND model = 'claude-sonnet-5-5'",
                [&task_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2, "both the rejected and corrected model turns must be recorded");
    }

    #[tokio::test]
    async fn duplicate_submission_is_rejected_and_preserves_first_accepted_decision() {
        let script_dir = tempfile::tempdir().unwrap();
        let first = valid_decisions_json("First accepted headline?");
        let second = valid_decisions_json("Second duplicate headline?");
        let agent = write_agent_script(
            script_dir.path(),
            "dup-agent.sh",
            &format!(
                "cat > scratch/decisions.json <<'JSON'\n{first}\nJSON\n\
                 \"$BOSS_BIN\" propose finding-decision --question-id oq_example --file scratch/decisions.json >/dev/null\n\
                 cat > scratch/decisions.json <<'JSON'\n{second}\nJSON\n\
                 if \"$BOSS_BIN\" propose finding-decision --question-id oq_example --file scratch/decisions.json >scratch/dup.out 2>scratch/dup.err; then\n\
                   echo 'expected duplicate submission to be rejected' >&2\n\
                   exit 1\n\
                 fi\n\
                 grep -q 'already submitted in this run' scratch/dup.err"
            ),
        );
        let (state, _dir, _socket) = server_state_with_socket(ServerStateOverrides {
            propose_agent_program: Some(agent),
            ..Default::default()
        });
        seed_confirmation(&state.work_db, true);

        super::super::finding_decision::prepare(&state, true).await.unwrap();

        assert_eq!(stored_question(&state.work_db).text, "First accepted headline?");
        assert_eq!(finished(&state.work_db), 1);
    }

    #[tokio::test]
    async fn wrong_run_and_wrong_batch_submissions_and_other_verbs_are_rejected() {
        let script_dir = tempfile::tempdir().unwrap();
        let valid_payload = valid_decisions_json("Legitimate run headline?");
        let intruder_payload = valid_decisions_json("Intruder headline?");
        let agent = write_agent_script(
            script_dir.path(),
            "scope-agent.sh",
            &format!(
                "cat > scratch/decisions.json <<'JSON'\n{intruder_payload}\nJSON\n\
                 # 1. Submitting for another finding batch id from this run is refused.\n\
                 if \"$BOSS_BIN\" propose finding-decision --question-id oq_other_batch --file scratch/decisions.json >scratch/w1.out 2>scratch/w1.err; then\n\
                   exit 10\n\
                 fi\n\
                 grep -q 'started for finding batch' scratch/w1.err\n\
                 # 2. Claiming another BOSS_RUN_ID fails peer-pid cross-check.\n\
                 if BOSS_RUN_ID=spr_wrong \"$BOSS_BIN\" propose finding-decision --question-id oq_example --file scratch/decisions.json >scratch/w2.out 2>scratch/w2.err; then\n\
                   exit 11\n\
                 fi\n\
                 # 3. Other RPCs / propose verbs from this short run are blocked at the socket gate.\n\
                 if \"$BOSS_BIN\" propose blocked --reason 'not allowed' >scratch/w3.out 2>scratch/w3.err; then\n\
                   exit 12\n\
                 fi\n\
                 if \"$BOSS_BIN\" product list >scratch/w4.out 2>scratch/w4.err; then\n\
                   exit 13\n\
                 fi\n\
                 # 4. Submitting for the batch this run was started for still succeeds.\n\
                 cat > scratch/decisions.json <<'JSON'\n{valid_payload}\nJSON\n\
                 \"$BOSS_BIN\" propose finding-decision --question-id oq_example --file scratch/decisions.json >/dev/null"
            ),
        );
        let (state, _dir, _socket) = server_state_with_socket(ServerStateOverrides {
            propose_agent_program: Some(agent),
            ..Default::default()
        });
        let (task_id, _) = seed_confirmation_with_task(&state.work_db, true);

        // Also verify an unrelated registered run (another finding-decision run
        // for `oq_second`) cannot submit for `oq_example` over the engine handler.
        let other_ticket = state
            .propose_runs
            .register(boss_protocol::ProposalKind::FindingDecision, &task_id, |raw| {
                let p: boss_protocol::FindingDecisionProposalPayload = serde_json::from_str(raw).unwrap();
                if p.question_id != "oq_second" {
                    return Err(boss_protocol::ProposalSubmissionError::new(
                        boss_protocol::ProposalErrorCode::NotAccepted,
                        "wrong batch",
                    ));
                }
                Ok(())
            });
        let self_pid = std::process::id() as libc::pid_t;
        state.worker_registry.register(self_pid, other_ticket.run_id());
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("session-test")
            .request_id("req-1")
            .peer_pid(self_pid)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        crate::app::proposals::handle_submit_proposal(
            ctx,
            boss_protocol::rpc::SubmitProposal {
                run_id: other_ticket.run_id().to_owned(),
                kind: boss_protocol::ProposalKind::FindingDecision,
                payload: serde_json::json!({
                    "question_id": "oq_example",
                    "decisions": serde_json::from_str::<serde_json::Value>(&intruder_payload).unwrap()["decisions"],
                }),
                idempotency_key: None,
            },
        )
        .await;
        sink.close();
        let reply = sink.next().await.unwrap().payload;
        assert!(
            matches!(reply, FrontendEvent::ProposalRejected { .. }),
            "other run submitting for oq_example must be rejected: {reply:?}"
        );
        state.worker_registry.forget_run_pids(other_ticket.run_id());
        drop(other_ticket);

        super::super::finding_decision::prepare(&state, true).await.unwrap();
        assert_eq!(stored_question(&state.work_db).text, "Legitimate run headline?");
    }

    /// Deadline for agent scripts that do their work and then hang. It always
    /// expires, so it must be long enough for a loaded host to reach the hang;
    /// a sub-second value can kill the script before it has printed its usage.
    const STALLED_AGENT_DEADLINE: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn timeout_and_prose_without_proposal_restore_original_and_never_parse_prose() {
        let script_dir = tempfile::tempdir().unwrap();
        let pid_file = script_dir.path().join("hung-child.pid");
        let slow_agent = write_agent_script(
            script_dir.path(),
            "slow-agent.sh",
            &format!(
                "printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"msg_hung_1\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":140,\"output_tokens\":22,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}}}}'\n\
                 sleep 60 & echo $! > '{}'\n\
                 wait",
                pid_file.display()
            ),
        );
        let (state, _dir, _socket) = server_state_with_socket(ServerStateOverrides {
            propose_agent_program: Some(slow_agent),
            ..Default::default()
        });
        let (task_id, original) = seed_confirmation_with_task(&state.work_db, true);

        super::super::finding_decision::prepare_with_deadline(&state, true, STALLED_AGENT_DEADLINE)
            .await
            .unwrap();

        assert_eq!(stored_question(&state.work_db), original);
        assert_eq!(finished(&state.work_db), 1);
        assert!(
            !state.work_db.list_operator_questions("oq_example").unwrap()[0]
                .question
                .preparing
        );

        let recorded: (String, String, i64, i64, Option<String>) = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT utility_task, model, input_tokens, output_tokens, owner_task_id
                 FROM utility_call_usage WHERE call_id = 'msg_hung_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            recorded,
            (
                "finding_decision".into(),
                "claude-sonnet-5-5".into(),
                140,
                22,
                Some(task_id),
            )
        );

        let grandchild: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let kill_deadline = std::time::Instant::now() + Duration::from_secs(3);
        while unsafe { libc::kill(grandchild, 0) == 0 } && std::time::Instant::now() < kill_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            unsafe { libc::kill(grandchild, 0) != 0 },
            "hung grandchild {grandchild} survived deadline timeout"
        );

        // Prose-only exit (even printing valid JSON to stdout) is never parsed as a fallback.
        let prose_payload = valid_decisions_json("Unvalidated prose headline?");
        let prose_agent = write_agent_script(
            script_dir.path(),
            "prose-only.sh",
            &format!("printf '%s\\n' '{prose_payload}'"),
        );
        let (state2, _dir2, _socket2) = server_state_with_socket(ServerStateOverrides {
            propose_agent_program: Some(prose_agent),
            ..Default::default()
        });
        let original2 = seed_confirmation(&state2.work_db, false);
        super::super::finding_decision::prepare(&state2, true).await.unwrap();
        assert_eq!(stored_question(&state2.work_db), original2);
        assert_eq!(finished(&state2.work_db), 1);
    }

    #[tokio::test]
    async fn accepted_proposal_survives_post_submit_stall_and_records_usage_and_kills_grandchild() {
        use rusqlite::OptionalExtension;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct PostSubmitStallDiag {
            waiting_on: &'static str,
            step_start: std::time::Instant,
            steps_ms: Vec<(&'static str, u128)>,
            usage_seen_ms: Option<u128>,
            proposal_accepted_ms: Option<u128>,
            pid_file_seen_ms: Option<u128>,
            grandchild_pid: Option<i32>,
            prepare_early_result: Option<String>,
            work_db: Option<Arc<WorkDb>>,
            printed: bool,
            passed: bool,
        }

        impl PostSubmitStallDiag {
            fn new() -> Self {
                Self {
                    waiting_on: "setup",
                    step_start: std::time::Instant::now(),
                    steps_ms: Vec::new(),
                    usage_seen_ms: None,
                    proposal_accepted_ms: None,
                    pid_file_seen_ms: None,
                    grandchild_pid: None,
                    prepare_early_result: None,
                    work_db: None,
                    printed: false,
                    passed: false,
                }
            }

            fn enter(&mut self, step: &'static str) {
                let elapsed = self.step_start.elapsed().as_millis();
                self.steps_ms.push((self.waiting_on, elapsed));
                self.waiting_on = step;
                self.step_start = std::time::Instant::now();
            }

            fn query_usage_recorded(&self) -> String {
                let Some(db) = &self.work_db else {
                    return "uninitialized".to_owned();
                };
                match db.connect().and_then(|conn| {
                    conn.query_row(
                        "SELECT 1 FROM utility_call_usage WHERE call_id = 'msg_stall_1'",
                        [],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(Into::into)
                }) {
                    Ok(Some(())) => "true".to_owned(),
                    Ok(None) => "false".to_owned(),
                    Err(err) => format!("err({err})"),
                }
            }

            fn format_line(&self) -> String {
                let mut steps: Vec<String> = self
                    .steps_ms
                    .iter()
                    .map(|(name, ms)| format!("{name}={ms}ms"))
                    .collect();
                steps.push(format!(
                    "{}={}ms",
                    self.waiting_on,
                    self.step_start.elapsed().as_millis()
                ));
                let grandchild_alive = self.grandchild_pid.map(|pid| unsafe { libc::kill(pid, 0) == 0 });
                format!(
                    "POST_SUBMIT_STALL_DIAG waiting_on={} steps=[{}] usage_seen_ms={:?} proposal_accepted_ms={:?} pid_file_seen_ms={:?} usage_recorded={} grandchild_pid={:?} grandchild_alive={:?} prepare_early_result={:?}",
                    self.waiting_on,
                    steps.join(","),
                    self.usage_seen_ms,
                    self.proposal_accepted_ms,
                    self.pid_file_seen_ms,
                    self.query_usage_recorded(),
                    self.grandchild_pid,
                    grandchild_alive,
                    self.prepare_early_result,
                )
            }

            fn fail_line(&mut self) -> String {
                self.printed = true;
                self.format_line()
            }
        }

        impl Drop for PostSubmitStallDiag {
            fn drop(&mut self) {
                if !self.passed && !self.printed {
                    eprintln!("{}", self.format_line());
                }
            }
        }

        let mut diag = PostSubmitStallDiag::new();
        let script_dir = tempfile::tempdir().unwrap();
        let pid_file = script_dir.path().join("stalled-after-submit.pid");
        let pid_tmp = script_dir.path().join("stalled-after-submit.pid.tmp");
        let proposal_marker = script_dir.path().join("proposal-accepted");
        let payload = valid_decisions_json("Accepted before stalling?");
        let agent = write_agent_script(
            script_dir.path(),
            "stall-after-submit.sh",
            &format!(
                "sleep 60 & echo $! > '{}'\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"msg_stall_1\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":210,\"output_tokens\":88,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}}}}'\n\
                 cat > scratch/decisions.json <<'JSON'\n{payload}\nJSON\n\
                 \"$BOSS_BIN\" propose finding-decision --question-id oq_example --file scratch/decisions.json >/dev/null && printf '1\\n' > '{}'\n\
                 mv '{}' '{}'\n\
                 wait",
                pid_tmp.display(),
                proposal_marker.display(),
                pid_tmp.display(),
                pid_file.display()
            ),
        );
        let (state, _dir, _socket) = server_state_with_socket(ServerStateOverrides {
            propose_agent_program: Some(agent),
            ..Default::default()
        });
        diag.work_db = Some(Arc::clone(&state.work_db));
        let (task_id, _) = seed_confirmation_with_task(&state.work_db, true);

        let hang_guard = Duration::from_secs(60);
        let deadline_expire = Arc::new(AtomicBool::new(false));
        let observed_stdout = Arc::new(Mutex::new(Vec::new()));
        let prepare_state = Arc::clone(&state);
        let prepare_expire = Arc::clone(&deadline_expire);
        let prepare_stdout = Arc::clone(&observed_stdout);
        let prepare_task = tokio::spawn(async move {
            super::super::finding_decision::prepare_with_trigger(
                &prepare_state,
                true,
                hang_guard,
                prepare_expire,
                prepare_stdout,
            )
            .await
        });

        // Wait deterministically until the agent has:
        // 1. emitted its usage frame into stdout (observed_stdout),
        // 2. completed `boss propose finding-decision` (proposal_marker exists), and
        // 3. spawned the grandchild and atomically written its PID file.
        diag.enter("usage_and_proposal_and_grandchild_start");
        let wait_started = std::time::Instant::now();
        let wait_deadline = wait_started + hang_guard;
        let grandchild: i32 = loop {
            let elapsed_ms = wait_started.elapsed().as_millis();
            if diag.usage_seen_ms.is_none() {
                let has_usage = {
                    let captured = observed_stdout.lock().unwrap_or_else(|e| e.into_inner());
                    String::from_utf8_lossy(&captured).contains("msg_stall_1")
                };
                if has_usage {
                    diag.usage_seen_ms = Some(elapsed_ms);
                }
            }
            if diag.proposal_accepted_ms.is_none() && proposal_marker.exists() {
                diag.proposal_accepted_ms = Some(elapsed_ms);
            }
            if diag.grandchild_pid.is_none()
                && let Ok(raw) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = raw.trim().parse::<i32>()
            {
                diag.pid_file_seen_ms = Some(elapsed_ms);
                diag.grandchild_pid = Some(pid);
            }
            if diag.usage_seen_ms.is_some()
                && diag.proposal_accepted_ms.is_some()
                && let Some(pid) = diag.grandchild_pid
            {
                break pid;
            }
            if prepare_task.is_finished() {
                let early = prepare_task.await;
                diag.prepare_early_result = Some(format!("{early:?}"));
                panic!(
                    "prepare finished before post-submit stall setup completed: {}",
                    diag.fail_line()
                );
            }
            if std::time::Instant::now() >= wait_deadline {
                panic!(
                    "timed out waiting for usage, accepted proposal, and grandchild pid: {}",
                    diag.fail_line()
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        // Expire the subprocess runner's own deadline now that the stall is established.
        diag.enter("post_submit_deadline_trigger");
        deadline_expire.store(true, Ordering::Release);
        prepare_task.await.unwrap().unwrap();

        diag.enter("assert_proposal_accepted");
        let question_text = stored_question(&state.work_db).text;
        if question_text != "Accepted before stalling?" {
            panic!(
                "assertion failed: question_text left={question_text:?} right={:?}: {}",
                "Accepted before stalling?",
                diag.fail_line()
            );
        }
        let finished_count = finished(&state.work_db);
        if finished_count != 1 {
            panic!(
                "assertion failed: finished left={finished_count} right=1: {}",
                diag.fail_line()
            );
        }

        diag.enter("assert_usage_recorded");
        let recorded: Option<(String, String, i64, i64, Option<String>)> = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT utility_task, model, input_tokens, output_tokens, owner_task_id
                 FROM utility_call_usage WHERE call_id = 'msg_stall_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .unwrap();
        let expected = Some((
            "finding_decision".into(),
            "claude-sonnet-5-5".into(),
            210,
            88,
            Some(task_id),
        ));
        if recorded != expected {
            panic!(
                "assertion failed: usage left={recorded:?} right={expected:?}: {}",
                diag.fail_line()
            );
        }

        diag.enter("assert_grandchild_killed");
        let kill_deadline = std::time::Instant::now() + Duration::from_secs(3);
        while unsafe { libc::kill(grandchild, 0) == 0 } && std::time::Instant::now() < kill_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if unsafe { libc::kill(grandchild, 0) == 0 } {
            panic!(
                "grandchild {grandchild} survived post-submit deadline timeout: {}",
                diag.fail_line()
            );
        }
        diag.passed = true;
    }

    #[tokio::test]
    async fn model_failure_restores_original_and_flag_off_restores_previous_utility_model_call() {
        let script_dir = tempfile::tempdir().unwrap();
        let marker = script_dir.path().join("agent-ran");
        let agent = write_agent_script(
            script_dir.path(),
            "should-not-run.sh",
            &format!("touch '{}'\nexit 1", marker.display()),
        );
        let model = FailingModel::new();
        let (state, _dir, _socket) = server_state_with_socket(ServerStateOverrides {
            utility_model: Some(model.clone()),
            propose_agent_program: Some(agent),
            ..Default::default()
        });
        state
            .feature_flags
            .set(FINDING_DECISION_PROPOSE_AGENT_FLAG, false)
            .unwrap();
        let original = seed_confirmation(&state.work_db, true);
        super::super::finding_decision::prepare(&state, true).await.unwrap();
        assert_eq!(model.finding_decision_resolves.load(Ordering::SeqCst), 1);
        assert!(
            !marker.exists(),
            "flag off must not invoke the propose-agent subprocess"
        );
        assert_eq!(stored_question(&state.work_db), original);
        assert_eq!(finished(&state.work_db), 1);
        assert!(
            !state.work_db.list_operator_questions("oq_example").unwrap()[0]
                .question
                .preparing
        );
    }

    #[tokio::test]
    async fn missing_pr_snapshot_still_calls_the_model() {
        let script_dir = tempfile::tempdir().unwrap();
        let marker = script_dir.path().join("called-without-snapshot");
        let agent = write_agent_script(
            script_dir.path(),
            "failing-agent.sh",
            &format!("touch '{}'\nexit 1", marker.display()),
        );
        let (state, _dir, _socket) = server_state_with_socket(ServerStateOverrides {
            propose_agent_program: Some(agent),
            ..Default::default()
        });
        let original = seed_confirmation(&state.work_db, false);
        super::super::finding_decision::prepare(&state, true).await.unwrap();
        assert!(
            marker.exists(),
            "missing PR title/description must not skip the short agent run"
        );
        assert_eq!(stored_question(&state.work_db), original);
        assert_eq!(finished(&state.work_db), 1);
    }
}
mod interleaved_frames;
mod merge_intent_review_loop;
mod parked_delivery;
mod pause_bypass_recheck;
mod proposals;
mod selected_product;

use std::sync::atomic::{AtomicUsize, Ordering};

use boss_engine_runtime::test_support::{
    counting_source_collector, create_test_chore_manual, create_test_product, finish_run_worker_pane_alive,
    source_capture_packet, wait_for_source_capture,
};
use boss_protocol::WorkerEvent;
use boss_work_db::PrSourceCaptureTrigger;

const SOURCE_CAPTURE_SLOT: u8 = 1;
const SOURCE_CAPTURE_PR_URL: &str = "https://github.com/spinyfin/mono/pull/25";

fn spawned_source_capture_worker(server_state: &ServerState) -> (String, String) {
    let db = server_state.work_db.as_ref();
    let product = create_test_product(db);
    let chore = create_test_chore_manual(db, product.id.clone(), "source capture");
    let execution = request_manual_execution(db, chore.id.clone());
    let (_exec, run) = db
        .start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    finish_run_worker_pane_alive(db, &execution.id, &run.id, Some("Spawned worker pane in slot 1."));
    server_state.live_worker_states.register_spawn(
        SOURCE_CAPTURE_SLOT,
        execution.id.clone(),
        "claude-opus-4-7",
        4242,
        None,
    );
    server_state
        .worker_registry
        .register_run_slot(&execution.id, SOURCE_CAPTURE_SLOT);
    (execution.id, chore.id)
}

/// Capture-time source collection runs only for a PR URL whose head branch
/// is this execution's own branch: the dispatcher stages the URL, the
/// background branch check confirms it, and only then is the review-guide
/// source captured on the canonical root. Collecting for an unverified URL
/// would log "canonical PR … is already associated with root task …" for a
/// PR the execution did not open.
#[tokio::test]
async fn finalization_armed_observation_captures_on_the_canonical_root() {
    let calls = Arc::new(AtomicUsize::new(0));
    let verifier = Arc::new(SettableHeadRefVerifier::default());
    let (server_state, _dir) = test_server_state_with_source_collector(
        counting_source_collector(
            calls.clone(),
            source_capture_packet(SOURCE_CAPTURE_PR_URL, "base", "head"),
        ),
        verifier.clone(),
    );
    let (execution_id, chore_id) = spawned_source_capture_worker(&server_state);
    verifier.set_head_ref(&boss_engine_completion::expected_branch_name(
        &execution_id,
        &boss_protocol::BranchNaming::BossExecPrefix,
        None,
    ));
    let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PostToolUse {
            session_id: "claude-sess-1".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "gh pr create --title t --body b" }),
            tool_response: serde_json::json!({ "stdout": format!("{SOURCE_CAPTURE_PR_URL}\n") }),
        },
        Some(execution_id.clone()),
        None,
    );
    dispatch_worker_event_fanout(&server_state, &event).await;
    wait_for_source_capture(&server_state.work_db, &chore_id).await;
    let capture = server_state
        .work_db
        .get_latest_pr_review_guide_source_capture(&chore_id)
        .unwrap()
        .unwrap();
    assert_eq!(capture.trigger, PrSourceCaptureTrigger::Creation.as_str());
    assert_eq!(capture.packet.head_sha, "head");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

use super::test_api::proposal_server::PerPrHeadRefVerifier;

/// The incident path end to end through the hook dispatcher: a publish
/// command whose output cites the origin PR BEFORE the new PR's URL must
/// stage both, and the capture-time branch check must pick the new PR (the
/// one whose head is this execution's branch) and evict the origin PR.
#[tokio::test]
async fn publish_output_citing_the_origin_pr_first_binds_the_pr_on_the_executions_branch() {
    const ORIGIN_URL: &str = "https://github.com/spinyfin/mono/pull/9";
    // The execution id is only known after spawn, so the verifier reads it
    // from a shared cell filled in below.
    let heads = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<u64, String>::new()));
    let (server_state, _dir) = test_server_state_with_fakes_branch_verifier_and_pr_state(
        Arc::new(PerPrHeadRefVerifier(heads.clone())),
        Some(Arc::new(PerPrHeadRefVerifier(heads.clone()))),
    );
    let (execution_id, chore_id) = spawned_source_capture_worker(&server_state);
    server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'followup', origin_pr_number = 9 WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    {
        let mut heads = heads.lock().unwrap();
        heads.insert(9, "boss/exec_some_other_execution".into());
        heads.insert(
            25,
            boss_engine_completion::expected_branch_name(
                &execution_id,
                &boss_protocol::BranchNaming::BossExecPrefix,
                None,
            ),
        );
    }
    let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PostToolUse {
            session_id: "claude-sess-1".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "cube pr create --branch b --title t --body-file f" }),
            tool_response: serde_json::json!({
                "stdout": format!("checkleft: Found in post-merge review of {ORIGIN_URL}\n{SOURCE_CAPTURE_PR_URL}\n")
            }),
        },
        Some(execution_id.clone()),
        None,
    );
    dispatch_worker_event_fanout(&server_state, &event).await;
    for _ in 0..200 {
        if matches!(server_state.work_db.get_work_item(&chore_id).unwrap(),
            boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) if t.pr_url.as_deref() == Some(SOURCE_CAPTURE_PR_URL))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let entry = server_state.background.staged_pr_urls.get_entry(&execution_id).unwrap();
    assert!(entry.branch_verified, "capture-time verification must complete");
    assert_eq!(entry.pr_url, SOURCE_CAPTURE_PR_URL);
    assert!(
        !entry.candidates().contains(&ORIGIN_URL.to_owned()),
        "the origin PR must be evicted: {:?}",
        entry.candidates()
    );

    let published = server_state.work_db.get_work_item(&chore_id).unwrap();
    let (boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task)) = published else {
        panic!("expected follow-up")
    };
    assert_eq!(task.kind, boss_protocol::TaskKind::Followup);
    assert_eq!(
        task.pr_url.as_deref(),
        Some(SOURCE_CAPTURE_PR_URL),
        "publish binds before review outcomes or run_done"
    );
    assert_eq!(
        task.status,
        boss_protocol::TaskStatus::Active,
        "binding must not finish the worker"
    );
    assert!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .status
            .is_live()
    );

    // The worker reports the published PR before declaring delivery, never
    // the origin PR the output printed first.
    boss_engine_completion::tests::report_pr_created(&server_state.work_db, &execution_id, SOURCE_CAPTURE_PR_URL);
    let outcome = server_state
        .completion_handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(&outcome, boss_engine_completion::StopOutcome::ReviewerEnqueued { pr_url } | boss_engine_completion::StopOutcome::PrDetected { pr_url } if pr_url == SOURCE_CAPTURE_PR_URL),
        "got {outcome:?}"
    );
    let task = match server_state.work_db.get_work_item(&chore_id).unwrap() {
        boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t,
        other => panic!("expected a task row, got {other:?}"),
    };
    assert_eq!(task.pr_url.as_deref(), Some(SOURCE_CAPTURE_PR_URL));
    assert_ne!(
        task.status,
        boss_protocol::TaskStatus::Todo,
        "the task moves on to review"
    );
    assert_eq!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .pr_url
            .as_deref(),
        Some(SOURCE_CAPTURE_PR_URL)
    );
}

/// Default `cube pr create` output (URL plus `head <sha>`, no `--json`)
/// must announce the published SHA through the PostToolUse hook path.
#[tokio::test]
async fn default_cube_pr_create_output_announces_the_published_head() {
    let (server_state, _dir) = test_server_state();
    let (execution_id, _chore_id) = spawned_source_capture_worker(&server_state);
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PostToolUse {
            session_id: "claude-sess-1".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "cube pr create --branch b --title t --body-file f" }),
            tool_response: serde_json::json!({
                "stdout": format!("{SOURCE_CAPTURE_PR_URL}\nhead {head}\n")
            }),
        },
        Some(execution_id.clone()),
        None,
    );
    dispatch_worker_event_fanout(&server_state, &event).await;
    assert_eq!(
        server_state
            .ci_observations
            .announced_head(SOURCE_CAPTURE_PR_URL)
            .as_deref(),
        Some(head)
    );
}

struct CompletionHeadVerifier {
    head_ref: std::sync::Mutex<Option<String>>,
    oid: std::sync::Mutex<String>,
}

impl CompletionHeadVerifier {
    fn new(oid: &str) -> Self {
        Self {
            head_ref: std::sync::Mutex::new(None),
            oid: std::sync::Mutex::new(oid.to_owned()),
        }
    }
}

#[async_trait::async_trait]
impl boss_engine_completion::BranchVerifier for CompletionHeadVerifier {
    async fn fetch_pr_head_ref(&self, _repo_slug: &str, _pr_number: u64) -> anyhow::Result<String> {
        self.head_ref
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("head ref not configured"))
    }
    async fn fetch_pr_head_oid(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok(self.oid.lock().unwrap().clone())
    }
    async fn fetch_pr_head_oid_fresh(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok(self.oid.lock().unwrap().clone())
    }
    async fn fetch_diff_line_count(&self, _: &str, _: &str, _: &str) -> anyhow::Result<u64> {
        Ok(999)
    }
    async fn fetch_pr_base_ref(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("main".into())
    }
    async fn fetch_diff_signature(&self, _: &str, _: &str, _: &str) -> anyhow::Result<String> {
        Ok("sig".into())
    }
    async fn fetch_pr_title_and_body(&self, _: &str, _: u64) -> anyhow::Result<(String, String)> {
        Ok((String::new(), String::new()))
    }
}

fn published_draft_head(db: &boss_work_db::WorkDb, execution_id: &str) -> Option<String> {
    use rusqlite::OptionalExtension;
    db.connect()
        .unwrap()
        .query_row(
            "SELECT head FROM pr_draft_published_heads WHERE execution_id = ?1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

async fn primary_run_after_unreadable_command(
    command: &str,
    stdout: &str,
    github_head: &str,
) -> (String, Option<String>, Option<String>) {
    let first = "a".repeat(40);
    let verifier = Arc::new(CompletionHeadVerifier::new(github_head));
    let (server_state, _dir) = test_server_state_with_fakes_branch_verifier_and_pr_state(
        verifier.clone(),
        Some(Arc::new(
            boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
                .with_base(boss_work_db::PrBaseVerdict::DefaultBranch),
        )),
    );
    let (execution_id, chore_id) = spawned_source_capture_worker(&server_state);
    *verifier.head_ref.lock().unwrap() = Some(boss_engine_completion::expected_branch_name(
        &execution_id,
        &boss_protocol::BranchNaming::BossExecPrefix,
        None,
    ));
    let push = |command: &str, stdout: String| {
        boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::PostToolUse {
                session_id: "claude-sess-1".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({ "command": command }),
                tool_response: serde_json::json!({ "stdout": stdout }),
            },
            Some(execution_id.clone()),
            None,
        )
    };
    dispatch_worker_event_fanout(
        &server_state,
        &push(
            "cube pr create --branch b --title t --body-file f",
            format!("{SOURCE_CAPTURE_PR_URL}\nhead {first}\n"),
        ),
    )
    .await;
    dispatch_worker_event_fanout(&server_state, &push(command, stdout.to_owned())).await;
    let after_command = published_draft_head(&server_state.work_db, &execution_id);
    boss_engine_completion::tests::report_pr_created(&server_state.work_db, &execution_id, SOURCE_CAPTURE_PR_URL);
    boss_engine_completion::test_support::declare_delivered(&server_state.work_db, &execution_id);
    let outcome = server_state
        .completion_handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(
            &outcome,
            boss_engine_completion::StopOutcome::ReviewerEnqueued { pr_url }
                | boss_engine_completion::StopOutcome::PrDetected { pr_url } if pr_url == SOURCE_CAPTURE_PR_URL
        ),
        "got {outcome:?}"
    );
    let execution = server_state.work_db.get_execution(&execution_id).unwrap();
    assert_eq!(
        execution.pr_head_after.as_deref(),
        Some(github_head),
        "declared delivery must record the GitHub head; kind={:?} repo={} outcome={outcome:?}",
        execution.kind,
        execution.repo_remote_url
    );
    let producers = server_state
        .work_db
        .draft_pr_producers(SOURCE_CAPTURE_PR_URL, &chore_id, true)
        .unwrap();
    assert_eq!(
        producers.delivered_by.as_deref(),
        Some(execution_id.as_str()),
        "declared delivery must mark the chore run as the producer; status={:?} outcome={:?}",
        execution.status,
        server_state.work_db.execution_run_done_outcome(&execution_id).unwrap()
    );
    (first, after_command, producers.delivered_head)
}

/// A push whose output loses the head must not leave the run's earlier
/// published head standing as what it delivered. Declared delivery of a
/// primary run records the head GitHub showed, which is what publication
/// then accepts.
#[tokio::test]
async fn a_push_with_no_readable_head_delivers_the_head_verified_at_completion() {
    let verified = "b".repeat(40);
    let (first, after_command, delivered) =
        primary_run_after_unreadable_command("cube pr update --branch b | tail -1", "done\n", &verified).await;
    assert_ne!(after_command.as_deref(), Some(first.as_str()));
    assert_eq!(delivered.as_deref(), Some(verified.as_str()));
}

/// The same unreadable push, when GitHub still shows the create-time head,
/// delivers that head rather than leaving the draft with none.
#[tokio::test]
async fn an_unreadable_push_that_did_not_move_the_head_delivers_that_head() {
    let first_expected = "a".repeat(40);
    let (first, after_command, delivered) =
        primary_run_after_unreadable_command("cube pr update --branch b | tail -1", "done\n", &first_expected).await;
    assert_eq!(first, first_expected);
    assert!(after_command.is_none());
    assert_eq!(delivered.as_deref(), Some(first.as_str()));
}

/// A command that only names a push must not drop the head Cube already
/// confirmed this run published.
#[tokio::test]
async fn a_command_that_only_names_a_push_keeps_the_published_head() {
    let first_expected = "a".repeat(40);
    let (first, after_command, delivered) = primary_run_after_unreadable_command(
        r#"rg "cube pr update" docs/"#,
        "tools/boss/docs/worker.md\n",
        &first_expected,
    )
    .await;
    assert_eq!(after_command.as_deref(), Some(first.as_str()));
    assert_eq!(delivered.as_deref(), Some(first.as_str()));
}

#[test]
fn searches_are_not_superseding_pushes() {
    assert!(!super::pr_status::is_superseding_push_command(
        r#"rg "cube pr update" docs/"#
    ));
    assert!(!super::pr_status::is_superseding_push_command(
        r#"grep -c 'cube pr update' file"#
    ));
    assert!(!super::pr_status::is_superseding_push_command(
        r#"jj describe -m "cube pr update fix""#
    ));
    assert!(super::pr_status::is_superseding_push_command(
        "cube pr update --branch b | tail -1"
    ));
    assert!(super::pr_status::is_superseding_push_command(
        r#""$CUBE_BIN" pr update --branch b"#
    ));
    assert!(super::pr_status::is_superseding_push_command(
        "bash -lc 'cube pr update --branch b'"
    ));
    assert!(super::pr_status::is_superseding_push_command(
        "bash -lc 'git push origin branch'"
    ));
    assert!(super::pr_status::is_superseding_push_command(
        r#"OUT="$(cube pr update --branch b)""#
    ));
    assert!(super::pr_status::is_superseding_push_command(
        "cd x && bash -lc 'cube pr update'"
    ));
    assert!(super::pr_status::is_superseding_push_command(
        r#"eval "cube pr update""#
    ));
    // CI-observation invalidation stays conservative where the strict
    // published-head classifier rejects a command.
    assert!(super::pr_status::may_be_push_command(
        r#"sh -c "echo running && cube pr update""#
    ));
    assert!(!super::pr_status::is_superseding_push_command(
        r#"echo cube pr update --branch b"#
    ));
    assert!(super::pr_status::may_be_push_command(
        r#"echo cube pr update --branch b"#
    ));
}

/// Follow-up create output cites the origin PR before the new URL. The
/// deployed two-line `{url}\nhead {sha}` form must still announce the new
/// PR's SHA before `boss propose pr-created` binds the work item.
#[tokio::test]
async fn cube_pr_create_output_citing_origin_announces_the_published_head_before_bind() {
    const ORIGIN_URL: &str = "https://github.com/spinyfin/mono/pull/9";
    let (server_state, _dir) = test_server_state();
    let (execution_id, chore_id) = spawned_source_capture_worker(&server_state);
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PostToolUse {
            session_id: "claude-sess-1".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "cube pr create --branch b --title t --body-file f" }),
            tool_response: serde_json::json!({
                "stdout": format!(
                    "checkleft: Found in post-merge review of {ORIGIN_URL}\n{SOURCE_CAPTURE_PR_URL}\nhead {head}\n"
                )
            }),
        },
        Some(execution_id.clone()),
        None,
    );
    dispatch_worker_event_fanout(&server_state, &event).await;
    assert!(
        server_state.ci_observations.announced_head(ORIGIN_URL).is_none(),
        "origin PR must not receive the published SHA"
    );
    assert_eq!(
        server_state
            .ci_observations
            .announced_head(SOURCE_CAPTURE_PR_URL)
            .as_deref(),
        Some(head)
    );
    let published = server_state.work_db.get_work_item(&chore_id).unwrap();
    let (boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task)) = published else {
        panic!("expected a task row")
    };
    assert!(
        task.pr_url.is_none(),
        "announcement must not depend on the work item already being bound"
    );
}

/// Grok's Bash `tool_response` carries combined stdout+stderr in
/// `output_for_prompt` (`exit: N\n` prefix), not Claude's `stdout`. The
/// launched-driver feed must still announce the two-line `{url}\nhead {sha}`
/// form when that text also cites an origin PR.
#[tokio::test]
async fn grok_cube_pr_create_output_citing_origin_announces_the_published_head() {
    const ORIGIN_URL: &str = "https://github.com/spinyfin/mono/pull/9";
    let (server_state, _dir) = test_server_state();
    let (execution_id, chore_id) = spawned_source_capture_worker(&server_state);
    server_state
        .work_db
        .record_execution_launch_config(&execution_id, "grok", "grok-4.6", None)
        .unwrap();
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PostToolUse {
            session_id: "grok-sess-1".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({
                "command": r#""$CUBE_BIN" pr create --branch b --title t --body-file f"#
            }),
            tool_response: serde_json::json!({
                "type": "Bash",
                "output_for_prompt": format!(
                    "exit: 0\ncheckleft: Found in post-merge review of {ORIGIN_URL}\n\
                     {SOURCE_CAPTURE_PR_URL}\nhead {head}\n\
                     github: head confirmed, mergeable (merge state clean), waited 0.4s\n"
                )
            }),
        },
        Some(execution_id.clone()),
        None,
    );
    dispatch_worker_event_fanout(&server_state, &event).await;
    assert!(
        server_state.ci_observations.announced_head(ORIGIN_URL).is_none(),
        "origin PR must not receive the published SHA"
    );
    assert_eq!(
        server_state
            .ci_observations
            .announced_head(SOURCE_CAPTURE_PR_URL)
            .as_deref(),
        Some(head)
    );
    let published = server_state.work_db.get_work_item(&chore_id).unwrap();
    let (boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task)) = published else {
        panic!("expected a task row")
    };
    assert!(
        task.pr_url.is_none(),
        "announcement must not depend on the work item already being bound"
    );
}

/// Read-only `gh pr view` output must not become an authoritative head,
/// even when it contains a SHA-shaped `head` field.
#[tokio::test]
async fn gh_pr_view_output_does_not_announce_a_head() {
    let (server_state, _dir) = test_server_state();
    let (execution_id, _chore_id) = spawned_source_capture_worker(&server_state);
    let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PostToolUse {
            session_id: "claude-sess-1".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "gh pr view 25" }),
            tool_response: serde_json::json!({
                "stdout": format!(
                    "{SOURCE_CAPTURE_PR_URL}\n{{\"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}}\n"
                )
            }),
        },
        Some(execution_id.clone()),
        None,
    );
    dispatch_worker_event_fanout(&server_state, &event).await;
    assert!(
        server_state
            .ci_observations
            .announced_head(SOURCE_CAPTURE_PR_URL)
            .is_none()
    );
}

/// Hook recovery discovery counts a new URL bind under recovery-only, not
/// every later observation of the same URL.
#[tokio::test]
async fn hook_discovery_counts_a_new_bind_only_when_recovery_only_is_on() {
    const METRIC: &str = "completion_recovery.hook.pr_discovered.attempted";
    let create = |run_id: String| {
        boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::PostToolUse {
                session_id: "claude-sess-1".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({ "command": "cube pr create --branch b --title t --body-file f" }),
                tool_response: serde_json::json!({ "stdout": format!("{SOURCE_CAPTURE_PR_URL}\n") }),
            },
            Some(run_id),
            None,
        )
    };
    let view = |run_id: String| {
        boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::PostToolUse {
                session_id: "claude-sess-1".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({ "command": "gh pr view 25" }),
                tool_response: serde_json::json!({ "stdout": format!("{SOURCE_CAPTURE_PR_URL}\n") }),
            },
            Some(run_id),
            None,
        )
    };

    let (server_state, _dir) = test_server_state();
    let (execution_id, _) = spawned_source_capture_worker(&server_state);
    dispatch_worker_event_fanout(&server_state, &create(execution_id.clone())).await;
    assert_eq!(server_state.metrics.counter_value(METRIC), Some(1));

    dispatch_worker_event_fanout(&server_state, &view(execution_id.clone())).await;
    dispatch_worker_event_fanout(&server_state, &create(execution_id)).await;
    assert_eq!(
        server_state.metrics.counter_value(METRIC),
        Some(1),
        "re-observations must not increment the recovery attempted counter"
    );

    let (off_state, _off_dir) = test_server_state();
    off_state
        .feature_flags
        .set("pr_inference_recovery_only", false)
        .unwrap();
    let (off_execution_id, _) = spawned_source_capture_worker(&off_state);
    dispatch_worker_event_fanout(&off_state, &create(off_execution_id)).await;
    assert_eq!(
        off_state.metrics.counter_value(METRIC),
        None,
        "flag-off runs must not count hook discovery as recovery attempts"
    );
}

pub(crate) use super::test_api::test_credentials;

impl ServerState {
    pub(super) fn new_arc_with_app_pid_and_merge_probe(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
    ) -> Result<Arc<Self>> {
        Self::new_arc_with_credentials(cfg, app_pid, control_token, overrides, test_credentials())
    }
}

mod codex_handoff_transport;
mod coordinator_handoff_delta;

use boss_engine_app_test_support::worker_shared as worker_probe_dispatch;

mod tmux_teardown_private;

#[tokio::test]
async fn url_less_revision_push_is_staged_from_post_tool_use() {
    let (server_state, _dir) = test_server_state_with_fakes();
    let (execution_id, _chore_id) = spawned_source_capture_worker(&server_state);
    server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'revision_implementation' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();
    let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PostToolUse {
            session_id: "claude-sess-1".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "jj git push" }),
            tool_response: serde_json::json!({ "stdout": "Changes pushed to origin\n" }),
        },
        Some(execution_id.clone()),
        None,
    );
    dispatch_worker_event_fanout(&server_state, &event).await;
    assert!(
        server_state.background.staged_revision_pushes.take(&execution_id),
        "a URL-less direct push must be recorded for the revision"
    );
}

#[tokio::test]
async fn url_printing_cube_pr_update_is_staged_when_retain_flag_is_off() {
    let (server_state, _dir) = test_server_state_with_fakes();
    server_state
        .feature_flags
        .set(boss_engine_completion::flags::RETAIN_REPAIR_PUSH_EVIDENCE.name, false)
        .unwrap();
    let (execution_id, _chore_id) = spawned_source_capture_worker(&server_state);
    server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'revision_implementation' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();
    let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PostToolUse {
            session_id: "claude-sess-1".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "cube pr update --branch fix" }),
            tool_response: serde_json::json!({
                "stdout": "https://github.com/example/repo/pull/42\n"
            }),
        },
        Some(execution_id.clone()),
        None,
    );
    dispatch_worker_event_fanout(&server_state, &event).await;
    assert!(
        server_state.background.staged_revision_pushes.take(&execution_id),
        "a URL-printing cube pr update must still be staged when retain_repair_push_evidence is off"
    );
}

#[tokio::test]
async fn revision_push_capture_records_the_pushed_commit_sha() {
    for (command, stdout, expected) in [
        (
            "cube pr update --branch fix",
            "https://github.com/example/repo/pull/42\nhead deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\n",
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        ),
        (
            "git push origin fix",
            "To github.com:example/repo.git\n   abcdef1..1234567  fix -> fix\n",
            "1234567",
        ),
        (
            "jj git push",
            "Changes to push to origin:\n  Move forward bookmark fix from abcdef1 to 1234567\n",
            "1234567",
        ),
        (
            "git push --force origin fix",
            " + abcdef1...1234567 fix -> fix (forced update)\n",
            "1234567",
        ),
        (
            "jj git push",
            "Changes to push to origin:\n  Move backward bookmark fix from abcdef1 to 1234567\n",
            "1234567",
        ),
    ] {
        let (server_state, _dir) = test_server_state_with_fakes();
        let (execution_id, _chore_id) = spawned_source_capture_worker(&server_state);
        server_state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET kind = 'revision_implementation' WHERE id = ?1",
                [&execution_id],
            )
            .unwrap();
        let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::PostToolUse {
                session_id: "claude-sess-1".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({ "command": command }),
                tool_response: serde_json::json!({ "stdout": stdout }),
            },
            Some(execution_id.clone()),
            None,
        );
        dispatch_worker_event_fanout(&server_state, &event).await;
        assert_eq!(
            server_state.background.staged_revision_pushes.heads(&execution_id),
            vec![expected.to_owned()],
            "{command}"
        );
    }
}

#[tokio::test]
async fn url_less_push_requires_positive_ref_update_output() {
    let (server_state, _dir) = test_server_state_with_fakes();
    let (execution_id, _chore_id) = spawned_source_capture_worker(&server_state);
    server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'revision_implementation' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();

    for (command, stdout, label) in [
        (
            "jj git push 2>&1 | tail",
            "Changes to push to origin:\n  Move forward bookmark fix from aaa to bbb\nError: Failed to push some refs to origin\n",
            "piped jj push with Error",
        ),
        (
            "git push origin fix 2>&1 | tail",
            "To github.com:example/repo.git\n ! [rejected] fix -> fix (non-fast-forward)\n",
            "piped git push rejected",
        ),
        ("jj git push", "Nothing changed.\n", "jj push nothing changed"),
        ("git push origin fix", "Everything up-to-date\n", "git push up to date"),
        ("jj git push", "nothing pushed\n", "nothing pushed"),
        ("jj git push", "", "missing output"),
        (
            "jj git push",
            "Warning: Ref refs/heads/fix was rejected\n",
            "jj ref was rejected",
        ),
    ] {
        let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::PostToolUse {
                session_id: "claude-sess-1".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({ "command": command }),
                tool_response: serde_json::json!({ "stdout": stdout }),
            },
            Some(execution_id.clone()),
            None,
        );
        dispatch_worker_event_fanout(&server_state, &event).await;
        assert!(
            !server_state.background.staged_revision_pushes.take(&execution_id),
            "{label} must not be staged as push evidence"
        );
    }

    for (command, stdout, label) in [
        (
            "jj git push",
            "Changes to push to origin:\n  Move forward bookmark fix from abcdef1 to 1234567\n",
            "jj move forward bookmark",
        ),
        (
            "git push origin fix",
            "To github.com:example/repo.git\n   abcdef1..1234567  fix -> fix\n",
            "git fast-forward push",
        ),
        (
            "git push origin fix",
            "To github.com:example/repo.git\n * [new branch]      fix -> fix\n",
            "git new branch push",
        ),
    ] {
        let event = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::PostToolUse {
                session_id: "claude-sess-1".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({ "command": command }),
                tool_response: serde_json::json!({ "stdout": stdout }),
            },
            Some(execution_id.clone()),
            None,
        );
        dispatch_worker_event_fanout(&server_state, &event).await;
        assert!(
            server_state.background.staged_revision_pushes.take(&execution_id),
            "{label} must be staged as push evidence"
        );
    }
}
