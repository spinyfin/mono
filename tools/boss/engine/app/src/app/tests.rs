use super::*;
use boss_engine_runtime::test_support::request_manual_execution;
mod blocking_dialog;
mod credentials;
mod frontend_metrics;
mod guardrail_events;
mod mismatch_answer_dispatch;
mod read_freshness;
mod server_fixture;
mod work_tree_delta;
use boss_protocol::TopicEventPayload;

fn topic_envelope(topic: &str, revision: u64) -> FrontendEventEnvelope {
    FrontendEventEnvelope::push_with_revision(
        revision,
        FrontendEvent::TopicEvent {
            topic: topic.to_owned(),
            revision,
            origin_session_id: "test".to_owned(),
            origin_request_id: None,
            event: TopicEventPayload::WorkInvalidated {
                reason: "test".to_owned(),
                product_id: None,
                item_ids: vec![],
                class: boss_protocol::InvalidationClass::Structural,
            },
        },
    )
}

fn response_envelope(request_id: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::response(request_id.to_owned(), FrontendEvent::ProductsList { products: vec![] })
}

/// A priority-lane envelope: the small engine→app control push
/// (`EngineRequest`) that `send_to_app` issues and blocks on. Used to
/// exercise the priority lane independently of the bulk lane.
fn engine_request_envelope(request_id: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::push(FrontendEvent::EngineRequest {
        request_id: request_id.to_owned(),
        request: EngineToAppRequest::DetachWorkerPane(boss_protocol::DetachWorkerPaneInput {
            run_id: "run-test".into(),
            slot_id: 1,
        }),
    })
}

/// Build a `ServerState` backed by a throwaway on-disk DB. The returned
/// `TempDir` must be kept alive for as long as the `ServerState` is used —
/// dropping it deletes the backing `state.db`.
pub(super) fn test_server_state() -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides::default())
}

pub(super) fn test_server_state_with_flag_registries(
    flags: Vec<boss_feature_flags::FeatureFlagSpec>,
    experiments: Vec<boss_feature_flags::ExperimentSpec>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        feature_flag_registries: Some((flags, experiments)),
        ..Default::default()
    })
}

pub(super) fn test_server_state_with_overrides(
    overrides: ServerStateOverrides,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_credentials(overrides, test_credentials())
}

fn test_server_state_with_credentials(
    mut overrides: ServerStateOverrides,
    credentials: Credentials,
) -> (Arc<ServerState>, tempfile::TempDir) {
    overrides
        .run_cost_capture
        .get_or_insert_with(|| Arc::new(boss_engine_runtime::run_cost::RunCostCapture::new()));
    // Copy the storage fixture's immutable, fully migrated schema instead of
    // replaying every migration for every server (480 times in the question
    // matrix alone). Each fixture still owns its own on-disk WAL database.
    // An injected `work_db` is kept so a restart can rebuild ServerState over
    // the same file.
    let temp = if overrides.work_db.is_none() {
        let (temp, db) = boss_work_db::test_support::open_db();
        overrides.work_db = Some(db);
        temp
    } else {
        tempfile::tempdir().unwrap()
    };
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state = ServerState::new_arc_with_credentials(cfg, None, None, overrides, credentials).unwrap();
    (state, temp)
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
    test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        ..Default::default()
    })
}

/// Build a server with deterministic PR state for comment submission.
pub(super) fn test_server_state_with_pr_state_checker(
    checker: Arc<dyn boss_work_db::PrStateChecker>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        pr_state_checker: Some(checker),
        ..Default::default()
    })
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
    test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        source_packet_collector: Some(collector),
        branch_verifier: Some(branch_verifier),
        ..Default::default()
    })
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
    test_server_state_with_fakes_pr_detector_and_verifier(pr_detector, workspace_diff_verifier, None)
}

pub(super) fn test_server_state_with_fakes_pr_detector_and_verifier(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
    branch_verifier: Option<Arc<dyn boss_engine_completion::BranchVerifier>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        pr_detector: Some(pr_detector),
        branch_verifier,
        pr_state_checker: Some(Arc::new(
            boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
                .with_base(boss_work_db::PrBaseVerdict::DefaultBranch),
        )),
        workspace_diff_verifier,
        ..Default::default()
    })
}

/// [`boss_engine_completion::PrDetector`] stub returning one canned status for
/// every branch.
pub(super) struct FixedPrDetector(pub(super) boss_engine_completion::PrStatus);

#[async_trait::async_trait]
impl boss_engine_completion::PrDetector for FixedPrDetector {
    async fn detect_pr(
        &self,
        _repo_remote_url: &str,
        _expected_branch: &str,
    ) -> anyhow::Result<boss_engine_completion::PrStatus> {
        Ok(self.0.clone())
    }
}

/// [`boss_engine_completion::BranchVerifier`] stub whose `fetch_pr_head_ref`
/// answers a branch the test sets after it knows the execution id (the
/// server state — and so the verifier — exists before the execution does).
#[derive(Default)]
pub(super) struct SettableHeadRefVerifier {
    head_ref: std::sync::Mutex<Option<String>>,
}

impl SettableHeadRefVerifier {
    pub(super) fn set_head_ref(&self, branch: &str) {
        *self.head_ref.lock().unwrap() = Some(branch.to_owned());
    }
}

#[async_trait::async_trait]
impl boss_engine_completion::BranchVerifier for SettableHeadRefVerifier {
    async fn fetch_pr_head_ref(&self, _repo_slug: &str, _pr_number: u64) -> anyhow::Result<String> {
        self.head_ref
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("head ref not configured"))
    }
    async fn fetch_pr_head_oid(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_pr_head_oid_fresh(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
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

pub(super) fn test_server_state_with_fakes_and_branch_verifier(
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_fakes_branch_verifier_and_pr_state(branch_verifier, None)
}

pub(super) fn test_server_state_with_fakes_branch_verifier_and_pr_state(
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
    pr_state_checker: Option<Arc<dyn boss_work_db::PrStateChecker>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state = ServerState::new_arc_with_app_pid_and_merge_probe(
        cfg,
        None,
        None,
        ServerStateOverrides {
            cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
            execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
            branch_verifier: Some(branch_verifier),
            pr_state_checker,
            ..Default::default()
        },
    )
    .unwrap();
    (state, temp)
}

pub(super) fn make_session_sink() -> Arc<SessionSink> {
    let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
    Arc::new(SessionSink::new(
        shutdown_tx,
        crate::app::frontend_metrics::test_registry(),
    ))
}

/// Register `run_id` → `slot_id` and seed live state at
/// [`boss_protocol::WorkerActivity::Idle`] so
/// [`ServerState::inject_pane_text_verified`] / `send_input_to_worker`
/// accept typed input. Production spawn leaves activity at `Spawning`
/// until the first SessionStart/Stop; tests that only exercise the
/// pane-write path skip that lifecycle and park the worker at Idle.
pub(super) fn register_idle_worker(server_state: &ServerState, run_id: &str, slot_id: u8) {
    use boss_protocol::WorkerActivity;
    server_state.worker_registry.register_run_slot(run_id, slot_id);
    server_state
        .live_worker_states
        .register_spawn(slot_id, run_id.to_owned(), "claude-opus-4-7", 0, None);
    server_state
        .live_worker_states
        .set_activity_for_test(slot_id, WorkerActivity::Idle);
    assert_eq!(
        server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Idle,
        "register_idle_worker precondition: slot must be Idle",
    );
}

/// Like [`register_idle_worker`], but also creates the production-shaped
/// execution row the pane-input liveness check resolves to find the driver's
/// foreground executable.
pub(super) fn register_idle_worker_with_driver(
    server_state: &ServerState,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    let execution_id = execution_id_with_driver(server_state, driver);
    register_idle_worker(server_state, &execution_id, slot_id);
    execution_id
}

/// Give an execution the durable tmux identity (`work_runs.tmux_spawn_token`)
/// that [`crate::app::pane_delivery::ServerState::send_pane_text_checked`]'s
/// tmux boundary now requires to validate a session before writing to it —
/// mirroring what `spawn_flow` records in production before any pane input
/// is possible. `session_name` must match what the test's mocked
/// [`tmux_stub::RecordingPaneRunner`] reports for `list-sessions`/
/// `show-environment` so the spawn-token comparison passes.
pub(super) fn register_tmux_identity_for_test(
    server_state: &ServerState,
    execution_id: &str,
    session_name: &str,
    spawn_token: &str,
) {
    let db = server_state.work_db.as_ref();
    if db.list_runs(execution_id).unwrap().is_empty() {
        db.start_execution_run(execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .expect("start_execution_run for tmux identity fixture");
    }
    assert!(
        db.record_tmux_spawn_intent_for_execution(execution_id, boss_tmux::SERVER_LABEL, session_name, spawn_token)
            .expect("record_tmux_spawn_intent_for_execution"),
    );
    assert!(
        db.record_tmux_session_created_for_execution(execution_id, spawn_token, 4242)
            .expect("record_tmux_session_created_for_execution"),
    );
}

/// Point pane delivery at a live recording tmux session for `run_id` and
/// persist the matching spawn-token identity. Capture-pane is empty, so
/// parked writes settle unconfirmed unless the test confirms via a hook.
pub(super) fn install_live_tmux_delivery(
    server_state: &ServerState,
    run_id: &str,
    slot_id: u8,
    session_name: &str,
) -> std::sync::Arc<tmux_stub::RecordingPaneRunner> {
    server_state
        .worker_registry
        .register_tmux_run_slot(run_id, slot_id, session_name);
    register_tmux_identity_for_test(server_state, run_id, session_name, tmux_stub::TEST_SPAWN_TOKEN);
    let runner = std::sync::Arc::new(tmux_stub::RecordingPaneRunner::new(session_name));
    *server_state.pane.delivery_tmux_override.write().unwrap() = Some(tmux_stub::tmux_with_runner(runner.clone()));
    runner
}

/// Like [`register_idle_worker`], but leaves activity at
/// [`boss_protocol::WorkerActivity::Working`] (a PreToolUse with no
/// balancing Stop). Used to assert the typed-input guard refuses
/// mid-turn injection.
pub(super) fn register_working_worker(server_state: &ServerState, run_id: &str, slot_id: u8) {
    use boss_protocol::{WorkerActivity, WorkerEvent};
    server_state.worker_registry.register_run_slot(run_id, slot_id);
    server_state
        .live_worker_states
        .register_spawn(slot_id, run_id.to_owned(), "claude-opus-4-7", 0, None);
    server_state.live_worker_states.apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "test-sess".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
    );
    assert_eq!(
        server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Working,
        "register_working_worker precondition: slot must be Working",
    );
}

/// Seed a product → chore → execution chain so
/// `WorkDb::get_execution_driver_slug` resolves for the returned execution id,
/// and register that execution against `slot_id` as a **mid-turn** worker.
///
/// `driver` sets `tasks.driver`; `None` leaves it unset so the engine default
/// (`claude`) applies. This is the fixture the mid-turn pane-input decision
/// needs, because that decision reads the run's driver — a bare `run_id` with
/// no execution row resolves to no driver and fails closed, which is correct
/// behaviour but tests nothing about either driver.
pub(super) fn register_working_worker_with_driver(
    server_state: &ServerState,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    let execution_id = execution_id_with_driver(server_state, driver);
    register_working_worker(server_state, &execution_id, slot_id);
    execution_id
}

/// Like [`register_working_worker_with_driver`], but leaves the slot at
/// [`boss_protocol::WorkerActivity::Spawning`] — a worker whose pane exists
/// but which has not reached a tool boundary yet. Used to pin which delivery
/// boundary the engine promises before a worker's first turn starts.
pub(super) fn register_spawning_worker_with_driver(
    server_state: &ServerState,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    use boss_protocol::WorkerActivity;

    let execution_id = execution_id_with_driver(server_state, driver);
    server_state.worker_registry.register_run_slot(&execution_id, slot_id);
    server_state
        .live_worker_states
        .register_spawn(slot_id, execution_id.clone(), "claude-opus-4-7", 0, None);
    assert_eq!(
        server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Spawning,
        "register_spawning_worker_with_driver precondition: slot must be Spawning",
    );
    execution_id
}

/// Seed a product → chore → execution chain whose `tasks.driver` is `driver`
/// (`None` leaves it unset so the engine default, `claude`, applies), and
/// return the execution id.
pub(super) fn execution_id_with_driver(server_state: &ServerState, driver: Option<&str>) -> String {
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(
        &server_state.work_db,
        "probe-posture-product",
        Some("git@example.com:p.git"),
    );
    let chore =
        boss_engine_runtime::test_support::create_test_chore_manual(&server_state.work_db, product.id.clone(), "c");
    if let Some(driver) = driver {
        server_state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET driver = ?2 WHERE id = ?1",
                rusqlite::params![chore.id, driver],
            )
            .unwrap();
    }
    let execution = request_manual_execution(&server_state.work_db, chore.id.clone());
    // The pane-input boundary reads the *launched* driver
    // (`work_executions.driver`), which production freezes via
    // `record_execution_launch_config` right after the worker's pane
    // spawns — before any pane write can reach it. Mirror that here so
    // fixtures built before a pane exists behave like a real run.
    server_state
        .work_db
        .record_execution_launch_config(
            &execution.id,
            driver.unwrap_or(boss_engine_effort::ENGINE_DEFAULT_DRIVER),
            "test-model",
            None,
        )
        .unwrap();
    execution.id
}

mod answer_agent_lifecycle;
mod app_channel;
mod approval_prompt;
mod attachments;
mod automation_payloads;
mod awaiting_input_status;
mod board_drag_gated_revision;
mod board_drag_launch;
mod board_drag_refusal;
mod context;
mod coordinator_chat;
mod coordinator_chat_stream;
mod coordinator_guidance;
mod coordinator_handoff;
mod coordinator_history;
mod coordinator_reset;
mod coordinator_threads;
mod create_revision_actor;
mod dispatch_focus;
mod dispatch_pause;
mod driver_start_signal;
mod driver_traffic_levels;
mod driver_traffic_split;
mod engine_health_report;
mod engine_pool_config;
mod experiment_eligibility;
mod feature_flags;
mod wait_resume;
mod finding_decision_loop {
    use super::*;
    use boss_engine_utility_model::{UtilityCall, UtilityModel, UtilityModelError, UtilityTask};
    use boss_protocol::{
        CreateChoreInput, CreateExecutionInput, CreateProductInput, ExecutionKind, OperatorAnswerType,
        OperatorChoiceOption, OperatorQuestion,
    };
    use rusqlite::params;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct FailingModel {
        resolves: AtomicUsize,
    }

    impl FailingModel {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                resolves: AtomicUsize::new(0),
            })
        }
    }

    impl UtilityModel for FailingModel {
        fn provider_id(&self) -> &str {
            "test"
        }

        fn resolve(&self, task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
            self.resolves.fetch_add(1, Ordering::SeqCst);
            Err(UtilityModelError::NoCredentials {
                task,
                provider: "test".into(),
                tried: vec!["BOSS_UTILITY_MODEL_FINDING_DECISION".into()],
            })
        }
    }

    fn seed_confirmation(db: &WorkDb, with_pr_snapshot: bool) -> OperatorQuestion {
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
        question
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
    async fn model_failure_restores_original_and_marks_finished() {
        let model = FailingModel::new();
        let (state, _dir) = test_server_state_with_overrides(ServerStateOverrides {
            utility_model: Some(model.clone()),
            ..Default::default()
        });
        let original = seed_confirmation(&state.work_db, true);
        super::super::finding_decision::prepare(&state, true).await.unwrap();
        assert!(model.resolves.load(Ordering::SeqCst) >= 1);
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
        let model = FailingModel::new();
        let (state, _dir) = test_server_state_with_overrides(ServerStateOverrides {
            utility_model: Some(model.clone()),
            ..Default::default()
        });
        let original = seed_confirmation(&state.work_db, false);
        super::super::finding_decision::prepare(&state, true).await.unwrap();
        assert!(
            model.resolves.load(Ordering::SeqCst) >= 1,
            "missing PR title/description must not skip the model"
        );
        assert_eq!(stored_question(&state.work_db), original);
        assert_eq!(finished(&state.work_db), 1);
    }
}
mod interleaved_frames;
mod invalidation_routing;
mod metadata_persistence;
mod open_document;
mod parked_delivery;
mod pause_broadcast;
mod pause_bypass_held_ready;
mod pause_bypass_recheck;
mod peer_disconnect;
mod pr_status;
mod probe_delivery;
mod probe_delivery_deadline;
mod probe_interrupt;
mod probe_nudge_displacement;
mod project_archive_cascade;
mod proposals;
mod resumed_turn_activity;
mod reveal_deadline;
mod review_drivers;
mod review_guide;
mod review_guide_viewer;
mod revision_no_op_live_seam_reproduction;
mod selected_product;
mod semantic_progress_ingress;
mod session_write_progress;
mod shutdown_workers;
mod t02;
mod t03;
mod t04;
mod t05;
mod t06;
mod t07;
mod task_flag_audit;
mod task_update_notice;
mod tmux_stub;
mod tmux_teardown;
mod tmux_worker_statuses;
mod transient_recovery_slot_release;
mod transition_dispatch_gap;
mod trust_authorization;
mod unpark_reconcile;
mod viewer_reconcile;
mod worker_pane_interaction;
mod worker_pane_lifecycle;
mod worker_pane_reattach;
mod worker_probe_dispatch;
mod worker_process_reaping;
mod worker_readoption;
mod worker_readoption_confinement;
mod worker_tier;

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

/// Head ref per PR number, so one test can tell the origin PR from the new PR.
struct PerPrHeadRefVerifier(Arc<std::sync::Mutex<std::collections::HashMap<u64, String>>>);

#[async_trait::async_trait]
impl boss_engine_completion::BranchVerifier for PerPrHeadRefVerifier {
    async fn fetch_pr_head_ref(&self, _repo_slug: &str, pr_number: u64) -> anyhow::Result<String> {
        self.0
            .lock()
            .unwrap()
            .get(&pr_number)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no head ref for PR {pr_number}"))
    }
    async fn fetch_pr_head_oid(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_pr_head_oid_fresh(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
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

impl boss_work_db::PrStateChecker for PerPrHeadRefVerifier {
    fn check(&self, _: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
        Ok(boss_work_db::PrOpenState::Open)
    }
    fn inspect(&self, url: &str) -> anyhow::Result<boss_work_db::PrInspect> {
        let number = boss_github::pr_url::pr_number_from_url(url).unwrap();
        Ok(boss_work_db::PrInspect {
            open_state: boss_work_db::PrOpenState::Open,
            head_sha: None,
            head_ref_name: self.0.lock().unwrap().get(&number).cloned(),
        })
    }
}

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

mod background_confinement;
mod bg_ci_verbs;
mod bg_coordinator_handoff_sync;
mod gatekeeper_adversarial;

/// Every app unit test owns fresh storage; no native backend is in this crate.
#[derive(Default)]
pub(crate) struct MemoryCredentialStore(std::sync::Mutex<Option<String>>);

impl boss_credential_store::CredentialStore for MemoryCredentialStore {
    fn get_raw(&self) -> Result<Option<String>, boss_credential_store::CredentialStoreError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn set_raw(&self, value: &str) -> Result<(), boss_credential_store::CredentialStoreError> {
        *self.0.lock().unwrap() = Some(value.to_owned());
        Ok(())
    }
    fn delete_raw(&self) -> Result<(), boss_credential_store::CredentialStoreError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

pub(crate) fn test_credentials() -> Credentials {
    Credentials {
        github: Arc::new(MemoryCredentialStore::default()),
        trunk: Arc::new(MemoryCredentialStore::default()),
    }
}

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
