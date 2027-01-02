//! The model an ACP worker's live state reports, across a fresh launch (where
//! the execution row is stamped only after the spawn returns) and across the
//! adoption path an engine restart takes.

use super::*;
use crate::driver::{DriverRegistry, ProgressSessionConfig, ProgressSessionNormalizer};
use crate::tmux_adoption_live_state::register_adopted_live_state;
use crate::work::{LaunchEvidenceInput, WorkDb, WorkExecution};
use serde_json::{Value, json};

const OPENROUTER_MODEL: &str = "deepseek/deepseek-v4.1-flash-1214";
const BEDROCK_MODEL: &str = "global.amazon.ergo-1.0";

struct AcpSpawner {
    inner: StubSpawner,
    db: WorkDb,
    live_states: LiveWorkerStateRegistry,
    driver: Arc<dyn AgentDriver>,
}

#[async_trait::async_trait]
impl WorkerSpawner for AcpSpawner {
    async fn send_to_app_request(
        &self,
        request: EngineToAppRequest,
        timeout: Duration,
    ) -> Result<EngineToAppResponse, SendToAppError> {
        self.inner.send_to_app_request(request, timeout).await
    }

    fn worker_registry(&self) -> &WorkerRegistry {
        self.inner.worker_registry()
    }

    fn work_db(&self) -> Option<&WorkDb> {
        Some(&self.db)
    }

    fn live_worker_state_registry(&self) -> Option<&LiveWorkerStateRegistry> {
        Some(&self.live_states)
    }

    fn prepare_progress_ingress(
        &self,
        _run_id: &str,
        _driver: Arc<dyn AgentDriver>,
        _ingress: ProgressIngress,
    ) -> Result<(), String> {
        Ok(())
    }

    /// The handshake is consumed as soon as ingress starts, before the spawn
    /// returns to whoever records the launch.
    fn activate_progress_ingress(&self, run_id: &str) {
        let mut session = progress_session(self.driver.as_ref(), run_id);
        handshake(session.as_mut(), &self.live_states);
    }
}

fn progress_session(driver: &dyn AgentDriver, run_id: &str) -> Box<dyn ProgressSessionNormalizer> {
    driver
        .progress_session(&ProgressSessionConfig {
            run_id: Some(run_id.to_owned()),
            ..ProgressSessionConfig::default()
        })
        .expect("ACP drivers decode their journal")
}

fn feed(
    session: &mut dyn ProgressSessionNormalizer,
    live_states: &LiveWorkerStateRegistry,
    seq: u64,
    dir: &str,
    frame: Value,
) {
    // The journal record shape the ACP host appends.
    let record = json!({"seq": seq, "ts_ms": seq, "dir": dir, "line": frame.to_string()});
    for event in session.normalize_progress_events(&record).unwrap() {
        live_states.apply_event(SLOT, &event);
    }
}

fn handshake(session: &mut dyn ProgressSessionNormalizer, live_states: &LiveWorkerStateRegistry) {
    let new = json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}});
    feed(session, live_states, 1, "to_agent", new);
    let created = json!({"id": 1, "result": {"sessionId": "root"}});
    feed(session, live_states, 2, "from_agent", created);
}

const SLOT: u8 = 3;

fn driver(slug: &str) -> Arc<dyn AgentDriver> {
    DriverRegistry::default()
        .require(slug)
        .expect("ACP driver is registered")
}

fn running_execution(db: &WorkDb) -> WorkExecution {
    let product = crate::test_support::create_test_product(db);
    let chore = crate::test_support::create_test_chore_manual(db, product.id.clone(), "acp");
    let execution = crate::test_support::request_manual_execution(db, chore.id.clone());
    let (execution, _run) = db
        .start_execution_run_on_host_with_tmux_hosting(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "ws-1",
            "/tmp/ws-1",
            "local",
            true,
        )
        .unwrap();
    assert_eq!(execution.model, None);
    execution
}

async fn assert_fresh_launch_shows(slug: &str, model: &str) {
    let (_dir, db) = crate::test_support::open_db();
    let execution = running_execution(&db);
    let workspace = TempDir::new().unwrap();
    let runner = Arc::new(RecordingTmuxRunner::new(Arc::default()));
    let mut input = sample_input(&workspace, runner.clone());
    input.run_id = execution.id.clone();
    input.slot_id = SLOT;
    input.model = model.to_owned();
    input.driver = driver(slug);
    let spawner = AcpSpawner {
        inner: StubSpawner {
            registry: WorkerRegistry::new(),
            tmux_runner: runner,
            spawn_calls: Arc::new(AtomicUsize::new(0)),
            canned_response: Ok(EngineToAppResponse::AttachWorkerPane {
                result: Ok(AttachWorkerPaneResult {}),
            }),
            last_request: Default::default(),
        },
        db,
        live_states: LiveWorkerStateRegistry::default(),
        driver: input.driver.clone(),
    };

    start_worker(&spawner, input, Duration::from_secs(5)).await.unwrap();

    assert_eq!(spawner.db.get_execution(&execution.id).unwrap().model, None);
    let live = spawner.live_states.get(SLOT).unwrap();
    assert_eq!(live.model, model);
    assert_eq!(live.driver.as_deref(), Some(slug));
    assert_eq!(
        live.observed_model, None,
        "a non-empty launch model stays unconfirmed until the harness reports one"
    );

    spawner
        .db
        .record_execution_launch_config(&execution.id, slug, model, None)
        .unwrap();
    assert_eq!(spawner.live_states.get(SLOT).unwrap().model, model);
    assert_eq!(spawner.live_states.get(SLOT).unwrap().observed_model, None);
}

#[tokio::test]
async fn fresh_openrouter_launch_shows_the_resolved_model() {
    assert_fresh_launch_shows("openrouter", OPENROUTER_MODEL).await;
}

#[tokio::test]
async fn fresh_bedrock_launch_shows_the_resolved_model() {
    assert_fresh_launch_shows("bedrock", BEDROCK_MODEL).await;
}

/// Rebuild the live state the way boot adoption does, from durable rows only.
async fn adopt(db: &WorkDb, execution_id: &str) -> LiveWorkerStateRegistry {
    let execution = db.get_execution(execution_id).unwrap();
    let spawner = AcpSpawner {
        inner: StubSpawner {
            registry: WorkerRegistry::new(),
            tmux_runner: Arc::new(RecordingTmuxRunner::new(Arc::default())),
            spawn_calls: Arc::new(AtomicUsize::new(0)),
            canned_response: Err(SendToAppError::NotRegistered),
            last_request: Default::default(),
        },
        db: db.clone(),
        live_states: LiveWorkerStateRegistry::default(),
        driver: driver("openrouter"),
    };
    register_adopted_live_state(
        db,
        &spawner,
        &execution,
        execution_id,
        SLOT,
        4321,
        Some(spawner.driver.clone()),
    )
    .await;
    spawner.live_states
}

#[tokio::test]
async fn restart_past_the_handshake_keeps_the_openrouter_model() {
    let (_dir, db) = crate::test_support::open_db();
    let execution = running_execution(&db);
    db.record_execution_launch_config(&execution.id, "openrouter", OPENROUTER_MODEL, None)
        .unwrap();
    let driver = driver("openrouter");
    let mut before = progress_session(driver.as_ref(), &execution.id);
    handshake(before.as_mut(), &LiveWorkerStateRegistry::default());
    let checkpoint = before.resume_state().expect("journal state is checkpointed");

    let live_states = adopt(&db, &execution.id).await;
    let mut resumed = progress_session(driver.as_ref(), &execution.id);
    resumed.restore_resume_state(&checkpoint).unwrap();
    let prompt = json!({"id": 2, "method": "session/prompt",
        "params": {"sessionId": "root", "prompt": [{"type": "text", "text": "continue"}]}});
    feed(resumed.as_mut(), &live_states, 3, "to_agent", prompt);

    assert_eq!(live_states.get(SLOT).unwrap().model, OPENROUTER_MODEL);
}

#[tokio::test]
async fn restart_during_spawn_confirmation_shows_the_model_from_launch_evidence() {
    let (_dir, db) = crate::test_support::open_db();
    let execution = running_execution(&db);
    db.record_launch_evidence(
        &LaunchEvidenceInput::builder()
            .execution_id(&execution.id)
            .driver("openrouter")
            .model(OPENROUTER_MODEL)
            .prompt("test brief")
            .applications(&Default::default())
            .transport("local")
            .build(),
    )
    .unwrap();

    let live_states = adopt(&db, &execution.id).await;

    assert_eq!(live_states.get(SLOT).unwrap().model, OPENROUTER_MODEL);
    assert_eq!(
        live_states.get(SLOT).unwrap().observed_model,
        None,
        "adoption must not promote a launch fallback to confirmed"
    );
}

#[tokio::test]
async fn adoption_with_no_recorded_model_leaves_model_empty() {
    let (_dir, db) = crate::test_support::open_db();
    let execution = running_execution(&db);

    let live_states = adopt(&db, &execution.id).await;

    let live = live_states.get(SLOT).unwrap();
    assert_eq!(live.model, "");
    assert_eq!(live.observed_model, None);
}

fn config_options(model: &str) -> Value {
    json!([{"id": "model", "currentValue": model}])
}

#[tokio::test]
async fn session_new_config_options_confirm_a_different_model() {
    let live_states = LiveWorkerStateRegistry::default();
    live_states.register_spawn_with_capabilities(
        SLOT,
        "run-confirm",
        OPENROUTER_MODEL,
        1,
        None,
        false,
        crate::live_worker_state::LiveSpawnRouting::none().with_driver(Some("openrouter")),
    );
    let mut session = progress_session(driver("openrouter").as_ref(), "run-confirm");
    let new = json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}});
    feed(&mut *session, &live_states, 1, "to_agent", new);
    let created = json!({
        "id": 1,
        "result": {"sessionId": "root", "configOptions": config_options("amazon/ergo-1.0")},
    });
    feed(&mut *session, &live_states, 2, "from_agent", created);
    let live = live_states.get(SLOT).unwrap();
    assert_eq!(live.model, "amazon/ergo-1.0");
    assert_eq!(live.observed_model.as_deref(), Some("amazon/ergo-1.0"));
}

#[tokio::test]
async fn usage_jsonl_updates_the_observed_model_mid_run() {
    let dir = TempDir::new().unwrap();
    let journal = dir.path().join("acp-journal.jsonl");
    let usage = dir.path().join("usage.jsonl");
    let live_states = LiveWorkerStateRegistry::default();
    live_states.register_spawn(SLOT, "run-usage", OPENROUTER_MODEL, 1, None);
    let mut session = driver("openrouter")
        .progress_session(&ProgressSessionConfig {
            run_id: Some("run-usage".to_owned()),
            transcript_path: Some(journal),
            ..ProgressSessionConfig::default()
        })
        .expect("ACP drivers decode their journal");
    handshake(&mut *session, &live_states);
    assert_eq!(live_states.get(SLOT).unwrap().observed_model, None);

    let mut usage_log = json!({
        "session_id": "root",
        "model": "amazon/ergo-1.0",
        "is_subagent": false,
        "is_compaction": false,
    })
    .to_string();
    usage_log.push('\n');
    std::fs::write(&usage, &usage_log).unwrap();
    feed(
        &mut *session,
        &live_states,
        3,
        "from_agent",
        json!({
            "method": "session/update",
            "params": {
                "sessionId": "root",
                "update": {"sessionUpdate": "agent_message_chunk"}
            }
        }),
    );
    assert_eq!(
        live_states.get(SLOT).unwrap().observed_model.as_deref(),
        Some("amazon/ergo-1.0")
    );
    assert_eq!(live_states.get(SLOT).unwrap().model, "amazon/ergo-1.0");

    usage_log.push_str(
        &json!({
            "session_id": "root",
            "model": "global.amazon.ergo-1.0",
            "is_subagent": false,
            "is_compaction": false,
        })
        .to_string(),
    );
    usage_log.push('\n');
    std::fs::write(&usage, &usage_log).unwrap();
    feed(
        &mut *session,
        &live_states,
        4,
        "from_agent",
        json!({
            "method": "session/update",
            "params": {
                "sessionId": "root",
                "update": {"sessionUpdate": "agent_thought_chunk"}
            }
        }),
    );
    assert_eq!(
        live_states.get(SLOT).unwrap().observed_model.as_deref(),
        Some("global.amazon.ergo-1.0")
    );

    usage_log.push_str(
        &json!({
            "session_id": "child",
            "model": "ignored-subagent",
            "is_subagent": true,
            "is_compaction": false,
        })
        .to_string(),
    );
    usage_log.push('\n');
    std::fs::write(&usage, &usage_log).unwrap();
    feed(
        &mut *session,
        &live_states,
        5,
        "from_agent",
        json!({
            "method": "session/update",
            "params": {
                "sessionId": "root",
                "update": {"sessionUpdate": "agent_message_chunk"}
            }
        }),
    );
    assert_eq!(
        live_states.get(SLOT).unwrap().observed_model.as_deref(),
        Some("global.amazon.ergo-1.0"),
        "subagent usage must not replace the root-session model"
    );
}
