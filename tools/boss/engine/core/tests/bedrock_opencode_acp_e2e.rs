//! Isolated-engine acceptance for the default-off 5% Bedrock OpenCode route
//! trial and the packaged ACP worker against a local mock ConverseStream peer.
//!
//! Routing (including trial-arm snapshots and ordinary-split Bedrock overflow),
//! credential holds, live `bedrock_opencode_acp` rollback, and 4-class USD
//! pricing run on every host. The ACP worker path (real `boss-agent-host` +
//! packaged opencode 1.19.6) is macOS-only, matching the signed runtime.
//!
//! Cube-leased `PaneSpawnRunner` dispatch cannot run under the Bazel macOS
//! seatbelt (`process-exec` of `tmux` is denied). Packaged tests spawn the
//! same `boss-agent-host -- opencode acp` plan `PaneSpawnRunner` execs after
//! provisioning, against an in-process Rust ConverseStream peer.
//!
//! Live Bash / `task` subagent guard denial and shell-env token scrubbing are
//! owned by `//tools/boss/opencode-acp:acp_contract_test`. This suite asserts
//! the engine spawn plan unsets inherited AWS vars, exports the bearer token
//! from a `0600` file, and points opencode at `OPENCODE_BOSS_GUARDS`.

use std::fs;
#[cfg(target_os = "macos")]
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow};
use boss_client::BossClient;
use boss_engine::cost_pricing::RateTableUsdEstimator;
use boss_engine::work::{
    BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, DriverDecision, REASON_ALLOCATION_OVERFLOW, REASON_TRIAL, WorkDb,
    experiment_bucket,
};
use boss_engine_driver::{HARNESS_CODEX, HARNESS_OPENCODE};
use boss_feature_flags::route_trial_spec;
use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, CreateProductInput, DriverTrafficSplit, ExecutionKind, ExecutionStatus,
    FrontendEvent, FrontendRequest, Task, WorkItem,
};
use boss_usage_report::{PricedTokens, UsdEstimator};

mod common;
use common::{TestEngine, TestEngineOptions};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn lock_env() -> tokio::sync::MutexGuard<'static, ()> {
    ENV_LOCK.blocking_lock()
}

#[cfg(target_os = "macos")]
async fn lock_env_async() -> tokio::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().await
}

fn trial_treatment_buckets() -> u8 {
    route_trial_spec(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
        .expect("production trial is collected")
        .treatment_buckets
}

fn enroll_trial_chore(db: &WorkDb, product_id: &str, prefix: &str, treatment: bool) -> Task {
    let buckets = trial_treatment_buckets();
    for i in 0..400 {
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name(format!("{prefix} {i}"))
                    .autostart(false)
                    .build(),
            )
            .expect("create chore");
        let bucket = experiment_bucket(&chore.id, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG);
        if (bucket < buckets) == treatment {
            return chore;
        }
    }
    panic!(
        "could not enroll a {} family in 400 draws",
        if treatment { "treatment" } else { "control" }
    );
}

fn decision_snapshot(db: &WorkDb, execution_id: &str) -> serde_json::Value {
    let raw: Option<String> = db
        .connect()
        .expect("connect")
        .query_row(
            "SELECT split_at_decision FROM execution_driver_decisions WHERE execution_id=?1",
            [execution_id],
            |row| row.get(0),
        )
        .expect("snapshot");
    raw.map(|value| serde_json::from_str(&value).expect("snapshot json"))
        .unwrap_or(serde_json::Value::Null)
}

fn ready_chore(db: &WorkDb, work_item_id: &str) -> boss_protocol::WorkExecution {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .expect("create ready execution")
}

fn decide_again(db: &WorkDb, execution_id: &str) -> Result<DriverDecision> {
    db.refresh_execution_driver_decision(execution_id)?
        .context("refreshed driver decision")
}

async fn set_flag(client: &mut BossClient, name: &str, enabled: bool) -> Result<()> {
    match client
        .send_request(&FrontendRequest::SetFeatureFlag {
            name: name.to_owned(),
            enabled,
            source: None,
        })
        .await?
    {
        FrontendEvent::FeatureFlagSet { .. } => Ok(()),
        other => Err(anyhow!("unexpected SetFeatureFlag response: {other:?}")),
    }
}

async fn create_product(client: &mut BossClient) -> Result<String> {
    match client
        .send_request(&FrontendRequest::CreateProduct {
            input: CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("git@example.com:boss.git")
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated {
            item: WorkItem::Product(product),
        } => Ok(product.id),
        other => Err(anyhow!("unexpected CreateProduct response: {other:?}")),
    }
}

#[tokio::test]
async fn isolated_engine_trial_routes_overflows_and_stays_inert_by_default() -> Result<()> {
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        ..Default::default()
    })
    .await?;
    let db = WorkDb::open(engine.db_path.clone())?;
    let mirrored = db.get_metadata(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)?;
    assert_ne!(mirrored.as_deref(), Some("true"), "the trial ships inert");

    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    // Isolated engine tests run without host driver binaries on PATH; disable
    // the background host-capability filter so it cannot drop Bedrock or Claude
    // mid-test.
    set_flag(&mut client, "traffic_split_host_capability", false).await?;
    let product_id = create_product(&mut client).await?;
    let off = enroll_trial_chore(&db, &product_id, "e2e off", true);
    let off_exec = ready_chore(&db, &off.id);
    let off_decision = db
        .get_execution_driver_decision(&off_exec.id)?
        .context("off-path decision")?;
    assert_ne!(off_decision.reason, REASON_TRIAL);
    assert_ne!(off_decision.driver.as_deref(), Some("bedrock"));

    set_flag(&mut client, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, true).await?;
    let treatment = enroll_trial_chore(&db, &product_id, "e2e on", true);
    let treatment_exec = ready_chore(&db, &treatment.id);
    let treatment_decision = db
        .get_execution_driver_decision(&treatment_exec.id)?
        .context("treatment decision")?;
    assert_eq!(treatment_decision.reason, REASON_TRIAL);
    assert_eq!(treatment_decision.driver.as_deref(), Some("bedrock"));
    let treatment_snapshot = decision_snapshot(&db, &treatment_exec.id);
    assert_eq!(
        treatment_snapshot["trial_key"],
        serde_json::json!(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
    );
    assert_eq!(treatment_snapshot["trial_arm"], serde_json::json!("treatment"));

    let control = enroll_trial_chore(&db, &product_id, "e2e control", false);
    let control_exec = ready_chore(&db, &control.id);
    let control_decision = db
        .get_execution_driver_decision(&control_exec.id)?
        .context("control decision")?;
    assert_ne!(control_decision.reason, REASON_TRIAL);
    assert_ne!(control_decision.driver.as_deref(), Some("bedrock"));
    let control_snapshot = decision_snapshot(&db, &control_exec.id);
    assert_eq!(
        control_snapshot["trial_key"],
        serde_json::json!(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
    );
    assert_eq!(control_snapshot["trial_arm"], serde_json::json!("control"));

    db.connect()?.execute(
        "UPDATE tasks SET reasoning='investigation' WHERE id=?1",
        [&treatment.id],
    )?;
    let ineligible = decide_again(&db, &treatment_exec.id)?;
    assert_ne!(ineligible.reason, REASON_TRIAL);

    db.connect()?
        .execute("UPDATE tasks SET reasoning=NULL WHERE id=?1", [&treatment.id])?;
    set_flag(&mut client, "bedrock_traffic_allocation", false).await?;
    let still_trial = decide_again(&db, &treatment_exec.id)?;
    assert_eq!(still_trial.reason, REASON_TRIAL);
    assert_eq!(still_trial.driver.as_deref(), Some("bedrock"));

    db.connect()?.execute(
        "UPDATE work_executions SET status='running', driver='bedrock' WHERE id=?1",
        [&treatment_exec.id],
    )?;
    let overflow_item = enroll_trial_chore(&db, &product_id, "e2e overflow", true);
    let overflow_exec = ready_chore(&db, &overflow_item.id);
    let overflow = db
        .get_execution_driver_decision(&overflow_exec.id)?
        .context("overflow decision")?;
    assert_eq!(overflow.reason, REASON_ALLOCATION_OVERFLOW);
    assert_ne!(overflow.driver.as_deref(), Some("bedrock"));
    let overflow_snapshot = decision_snapshot(&db, &overflow_exec.id);
    assert_eq!(overflow_snapshot["trial_arm"], serde_json::json!("treatment"));
    Ok(())
}

#[tokio::test]
async fn isolated_engine_ordinary_split_overflows_capped_bedrock() -> Result<()> {
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        ..Default::default()
    })
    .await?;
    let db = WorkDb::open(engine.db_path.clone())?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    // Isolated engine tests run without host driver binaries on PATH; disable
    // the background host-capability filter so it cannot drop Bedrock or Claude
    // mid-test.
    set_flag(&mut client, "traffic_split_host_capability", false).await?;
    let product_id = create_product(&mut client).await?;
    db.set_driver_traffic_split(DriverTrafficSplit {
        bedrock: 50,
        claude: 50,
        ..DriverTrafficSplit::new(0, 50, 0, 0)
    })?;

    let mut live = None;
    for i in 0..40 {
        let chore = db.create_chore(
            CreateChoreInput::builder()
                .product_id(&product_id)
                .name(format!("ordinary live {i}"))
                .autostart(false)
                .build(),
        )?;
        let execution = ready_chore(&db, &chore.id);
        if db
            .get_execution_driver_decision(&execution.id)?
            .is_some_and(|decision| decision.driver.as_deref() == Some("bedrock"))
        {
            db.connect()?.execute(
                "UPDATE work_executions SET status='running', driver='bedrock' WHERE id=?1",
                [&execution.id],
            )?;
            live = Some(execution.id);
            break;
        }
    }
    live.context("ordinary split must place at least one family on Bedrock")?;

    let mut overflowed = None;
    for i in 0..40 {
        let chore = db.create_chore(
            CreateChoreInput::builder()
                .product_id(&product_id)
                .name(format!("ordinary overflow {i}"))
                .autostart(false)
                .build(),
        )?;
        let execution = ready_chore(&db, &chore.id);
        let decision = db
            .get_execution_driver_decision(&execution.id)?
            .context("ordinary overflow decision")?;
        assert_ne!(decision.driver.as_deref(), Some("bedrock"));
        if decision.reason == REASON_ALLOCATION_OVERFLOW {
            overflowed = Some(execution.id);
            break;
        }
    }
    let overflow_id = overflowed.context("ordinary-split Bedrock work must overflow the 1-worker cap")?;
    let snapshot = decision_snapshot(&db, &overflow_id);
    assert_eq!(snapshot["bedrock_overflow"], serde_json::json!(true));
    assert_eq!(snapshot["overflow_from"], serde_json::json!("bedrock"));
    Ok(())
}

#[test]
fn missing_bearer_token_fails_closed() {
    let _guard = lock_env();
    let tmp = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var(
            boss_engine_driver::BOSS_BEDROCK_TOKEN_FILE_ENV,
            tmp.path().join("missing-token"),
        );
        std::env::set_var(
            boss_engine_driver::opencode::home::HOMES_ROOT_ENV,
            tmp.path().join("homes"),
        );
    }
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let err = boss_engine_driver::opencode::home::provision(&workspace, "cred-hold").unwrap_err();
    assert!(
        err.downcast_ref::<boss_engine_driver::DriverCredentialsUnavailable>()
            .is_some(),
        "{err:#}"
    );
    unsafe {
        std::env::remove_var(boss_engine_driver::BOSS_BEDROCK_TOKEN_FILE_ENV);
        std::env::remove_var(boss_engine_driver::opencode::home::HOMES_ROOT_ENV);
    }
}

#[test]
fn live_bedrock_opencode_acp_rollback_keeps_recorded_harness() {
    let previous = boss_engine_driver::bedrock_opencode_acp_enabled();
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            boss_engine_driver::set_bedrock_opencode_acp_enabled(self.0);
        }
    }
    let _restore = Restore(previous);
    let registry = boss_engine_driver::DriverRegistry::default();
    boss_engine_driver::set_bedrock_opencode_acp_enabled(true);
    assert_eq!(
        registry.require("bedrock").unwrap().descriptor().harness,
        HARNESS_OPENCODE
    );
    let in_flight = boss_engine_driver::DriverRuntimeState::new(serde_json::json!({"harness": HARNESS_OPENCODE}));
    boss_engine_driver::set_bedrock_opencode_acp_enabled(false);
    assert_eq!(registry.require("bedrock").unwrap().descriptor().harness, HARNESS_CODEX);
    assert_eq!(
        registry
            .require_for_runtime_state("bedrock", Some(&in_flight))
            .unwrap()
            .descriptor()
            .harness,
        HARNESS_OPENCODE
    );
}

#[test]
fn mock_four_class_usage_prices_in_usd() {
    let tokens = PricedTokens::builder()
        .input(11)
        .output(7)
        .cache_creation(17)
        .cache_read(13)
        .build();
    let usd = RateTableUsdEstimator
        .estimate_usd("global.amazon.ergo-1.0", tokens)
        .expect("Ergo prices all four classes");
    assert!(usd > 0.0, "list-price USD must be positive, got {usd}");
    let expected = 11.0 * 1.0 + 7.0 * 3.0 + 17.0 * 1.25 + 13.0 * 0.03;
    assert!(
        (usd * 1_000_000.0 - expected).abs() < 1e-9,
        "got {usd}, expected micros {expected}"
    );
}

#[cfg(target_os = "macos")]
mod packaged_acp {
    use super::*;
    use boss_engine_acp_worker::{
        AcpControllerTuning, AcpHostEndpoint, AcpStopReason, AcpTakeoverConfig, AcpWorkerController,
    };
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar};
    use std::thread;
    use std::time::{Duration, Instant};

    use boss_engine_driver::opencode::OpencodeBedrockDriver;
    use boss_engine_driver::test_support::{home_override, opencode_homes_override, transcript_store_override};
    use boss_engine_driver::{AgentDriver, EnvDirective, SpawnRequest};

    const TOKEN: &str = "FAKE_CONTRACT_SECRET";
    const MODEL: &str = "global.amazon.ergo-1.0";

    #[derive(Clone, Copy)]
    enum Scenario {
        Brief,
        Cancel,
        MaxTokens,
        ThrottleStorm,
        Expired,
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 0 {
                    crc >> 1
                } else {
                    (crc >> 1) ^ 0xEDB8_8320
                };
            }
        }
        !crc
    }

    fn event_frame(event: &str, payload: &serde_json::Value) -> Vec<u8> {
        let mut headers = Vec::new();
        for (name, value) in [
            (":message-type", "event"),
            (":event-type", event),
            (":content-type", "application/json"),
        ] {
            headers.push(u8::try_from(name.len()).expect("header name"));
            headers.extend_from_slice(name.as_bytes());
            headers.push(0x07);
            let value_bytes = value.as_bytes();
            headers.extend_from_slice(&u16::try_from(value_bytes.len()).expect("header value").to_be_bytes());
            headers.extend_from_slice(value_bytes);
        }
        let body = serde_json::to_vec(payload).expect("event json");
        let total = 16 + headers.len() + body.len();
        let mut prelude = Vec::new();
        prelude.extend_from_slice(&u32::try_from(total).expect("frame size").to_be_bytes());
        prelude.extend_from_slice(&u32::try_from(headers.len()).expect("header size").to_be_bytes());
        let mut message = prelude.clone();
        message.extend_from_slice(&crc32(&prelude).to_be_bytes());
        message.extend_from_slice(&headers);
        message.extend_from_slice(&body);
        let trailer = crc32(&message);
        message.extend_from_slice(&trailer.to_be_bytes());
        message
    }

    fn converse_ok(stop_reason: &str, text: &str) -> Vec<u8> {
        let mut wire = Vec::new();
        wire.extend(event_frame("messageStart", &serde_json::json!({"role": "assistant"})));
        wire.extend(event_frame(
            "contentBlockDelta",
            &serde_json::json!({"contentBlockIndex": 0, "delta": {"text": text}}),
        ));
        wire.extend(event_frame(
            "contentBlockStop",
            &serde_json::json!({"contentBlockIndex": 0}),
        ));
        wire.extend(event_frame(
            "messageStop",
            &serde_json::json!({"stopReason": stop_reason}),
        ));
        wire.extend(event_frame(
            "metadata",
            &serde_json::json!({
                "usage": {
                    "inputTokens": 11,
                    "outputTokens": 7,
                    "cacheReadInputTokens": 13,
                    "cacheWriteInputTokens": 17
                },
                "metrics": {"latencyMs": 1}
            }),
        ));
        wire
    }

    struct MockControl {
        requests: AtomicUsize,
        shutdown: AtomicBool,
        release: (Mutex<bool>, Condvar),
        responded: AtomicBool,
    }

    struct CapturedRequest {
        path: Option<String>,
        body: Option<Vec<u8>>,
    }

    struct MockPeer {
        port: u16,
        control: Arc<MockControl>,
        captured: Arc<Mutex<CapturedRequest>>,
        join: Option<thread::JoinHandle<()>>,
    }

    impl MockPeer {
        fn start(scenario: Scenario) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock Bedrock");
            let port = listener.local_addr().expect("mock addr").port();
            listener.set_nonblocking(true).expect("nonblocking accept");
            let control = Arc::new(MockControl {
                requests: AtomicUsize::new(0),
                shutdown: AtomicBool::new(false),
                release: (Mutex::new(false), Condvar::new()),
                responded: AtomicBool::new(false),
            });
            let captured = Arc::new(Mutex::new(CapturedRequest { path: None, body: None }));
            let join = thread::spawn({
                let control = Arc::clone(&control);
                let captured = Arc::clone(&captured);
                move || serve_mock(listener, scenario, control, captured)
            });
            Self {
                port,
                control,
                captured,
                join: Some(join),
            }
        }

        fn endpoint(&self) -> String {
            format!("http://127.0.0.1:{}", self.port)
        }

        fn request_count(&self) -> usize {
            self.control.requests.load(Ordering::SeqCst)
        }

        fn last_path(&self) -> Option<String> {
            self.captured.lock().expect("capture lock").path.clone()
        }

        fn last_body(&self) -> Option<Vec<u8>> {
            self.captured.lock().expect("capture lock").body.clone()
        }

        fn responded(&self) -> bool {
            self.control.responded.load(Ordering::SeqCst)
        }

        fn release_held_turn(&self) {
            let (lock, cv) = &self.control.release;
            *lock.lock().expect("release lock") = true;
            cv.notify_all();
        }
    }

    impl Drop for MockPeer {
        fn drop(&mut self) {
            self.release_held_turn();
            self.control.shutdown.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn serve_mock(
        listener: TcpListener,
        scenario: Scenario,
        control: Arc<MockControl>,
        captured: Arc<Mutex<CapturedRequest>>,
    ) {
        while !control.shutdown.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => handle_mock(stream, scenario, &control, &captured),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    }

    fn handle_mock(
        mut stream: TcpStream,
        scenario: Scenario,
        control: &MockControl,
        captured: &Mutex<CapturedRequest>,
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => return,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(header_end) = find_header_end(&buf) {
                        let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                        let length = content_length(&headers).unwrap_or(0);
                        while buf.len() < header_end + length {
                            match stream.read(&mut tmp) {
                                Ok(0) => return,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                Err(_) => return,
                            }
                        }
                        let request_line = headers.lines().next().unwrap_or_default();
                        let path = request_line.split_whitespace().nth(1).unwrap_or_default().to_owned();
                        {
                            let mut seen = captured.lock().expect("capture lock");
                            seen.path = Some(path);
                            seen.body = Some(buf[header_end..header_end + length].to_vec());
                        }
                        if !headers.contains("Bearer FAKE_CONTRACT_SECRET") {
                            write_http_error(&mut stream, 403, "UnrecognizedClientException", "bad token");
                            return;
                        }
                        let number = control.requests.fetch_add(1, Ordering::SeqCst) + 1;
                        match scenario {
                            Scenario::Expired => {
                                write_http_error(&mut stream, 403, "ExpiredTokenException", "mock credential expired");
                            }
                            Scenario::ThrottleStorm if number <= 5 => {
                                write_http_error(&mut stream, 429, "ThrottlingException", "retry this mock request");
                            }
                            Scenario::MaxTokens if number == 1 => {
                                control.responded.store(true, Ordering::SeqCst);
                                write_event_stream(&mut stream, &converse_ok("max_tokens", "truncated"));
                            }
                            Scenario::Cancel => {
                                let (lock, cv) = &control.release;
                                let mut released = lock.lock().expect("cancel lock");
                                while !*released && !control.shutdown.load(Ordering::SeqCst) {
                                    let (guard, _) = cv
                                        .wait_timeout(released, Duration::from_millis(50))
                                        .expect("cancel wait");
                                    released = guard;
                                }
                                if control.shutdown.load(Ordering::SeqCst) && !*released {
                                    return;
                                }
                                control.responded.store(true, Ordering::SeqCst);
                                write_event_stream(&mut stream, &converse_ok("end_turn", "cancelled turn"));
                            }
                            _ => {
                                control.responded.store(true, Ordering::SeqCst);
                                write_event_stream(&mut stream, &converse_ok("end_turn", "brief delivered"));
                            }
                        }
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    }

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
    }

    fn content_length(headers: &str) -> Option<usize> {
        headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            (name.eq_ignore_ascii_case("content-length")).then(|| value.trim().parse().ok())?
        })
    }

    fn write_http_error(stream: &mut TcpStream, status: u16, errtype: &str, message: &str) {
        let body = serde_json::json!({"message": message}).to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 {status} ERR\r\nContent-Type: application/json\r\nx-amzn-errortype: {errtype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    fn write_event_stream(stream: &mut TcpStream, wire: &[u8]) {
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.amazon.eventstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            wire.len()
        );
        let _ = stream.write_all(wire);
    }

    fn runfile(key: &str) -> Result<PathBuf> {
        let raw = std::env::var(key).with_context(|| format!("{key} must be supplied by Bazel"))?;
        let path = PathBuf::from(&raw);
        if path.is_absolute() {
            return std::fs::canonicalize(&path).with_context(|| raw);
        }
        let mut candidates = Vec::new();
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join(&path));
        }
        if let Some(dir) = std::env::var_os("RUNFILES_DIR") {
            candidates.push(PathBuf::from(dir).join(&path));
        }
        if let Some(dir) = std::env::var_os("TEST_SRCDIR") {
            let dir = PathBuf::from(dir);
            candidates.push(dir.join("_main").join(&path));
            candidates.push(dir.join(&path));
        }
        for candidate in candidates {
            if candidate.exists() {
                return std::fs::canonicalize(candidate).with_context(|| raw);
            }
        }
        Err(anyhow!("{key}={raw} is not a readable runfile"))
    }

    fn wait_for_path(path: &Path, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if path.exists() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(anyhow!("timed out waiting for {}", path.display()))
    }

    fn write_permissive_guards(home: &Path) {
        fs::write(
            home.join("guards.json"),
            r#"[{"argv":["true"],"matcher":"*","timeout_sec":30}]"#,
        )
        .expect("guards.json");
    }

    fn run_id_for(scenario: Scenario) -> &'static str {
        match scenario {
            Scenario::Brief => "e2e-brief",
            Scenario::Cancel => "e2e-cancel",
            Scenario::MaxTokens => "e2e-max-tokens",
            Scenario::ThrottleStorm => "e2e-throttle",
            Scenario::Expired => "e2e-expired",
        }
    }

    struct PackagedSession {
        child: Child,
        controller: AcpWorkerController,
        usage_path: PathBuf,
        endpoint: AcpHostEndpoint,
        journal: PathBuf,
    }

    impl PackagedSession {
        async fn start(workspace: &Path, state: &boss_engine_driver::opencode::OpencodeRuntimeState) -> Result<Self> {
            let host = runfile("BOSS_AGENT_HOST_BIN")?;
            let runtime = runfile("BOSS_OPENCODE_BIN")?;
            write_permissive_guards(&state.opencode_home);
            let plan = OpencodeBedrockDriver.spawn_invocation(
                SpawnRequest::builder()
                    .model(MODEL)
                    .non_opus_auto_mode(false)
                    .run_id(
                        state
                            .opencode_home
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("e2e"),
                    )
                    .build(),
            );
            let mut command = Command::new(&host);
            command
                .arg("--socket")
                .arg(&state.socket_path)
                .arg("--journal")
                .arg(&state.journal_path)
                .arg("--")
                .arg(&runtime)
                .arg("acp")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .current_dir(workspace);
            for directive in &plan.env {
                directive.apply_to_command(&mut command);
            }
            let child = command.spawn().context("spawn boss-agent-host")?;
            wait_for_path(&state.socket_path, Duration::from_secs(30))?;
            let pid = libc::pid_t::try_from(child.id()).expect("host pid");
            let endpoint = AcpHostEndpoint::new(&state.socket_path, pid);
            let launch = OpencodeBedrockDriver
                .acp_worker_launch(Some(&state.to_driver_runtime_state()), "e2e", workspace)
                .context("acp launch")?;
            let tuning = AcpControllerTuning::builder()
                .connect_timeout(Duration::from_secs(20))
                .takeover_timeout(Duration::from_secs(20))
                .request_timeout(Duration::from_secs(90))
                .write_timeout(Duration::from_secs(10))
                .close_timeout(Duration::from_secs(15))
                .build();
            let controller = AcpWorkerController::connect_and_initialize(&endpoint, &launch.session_config, tuning)
                .await
                .map_err(|err| anyhow!("initialize ACP: {err}"))?;
            Ok(Self {
                child,
                controller,
                usage_path: launch.usage_jsonl_path.context("usage.jsonl path")?,
                endpoint,
                journal: state.journal_path.clone(),
            })
        }
    }

    impl Drop for PackagedSession {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn provision_for(
        scenario: Scenario,
        mock: &MockPeer,
    ) -> Result<(
        tempfile::TempDir,
        boss_engine_driver::opencode::OpencodeRuntimeState,
        PathBuf,
    )> {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let token_path = tmp.path().join("token");
        fs::write(&token_path, TOKEN)?;
        unsafe {
            std::env::set_var(boss_engine_driver::BOSS_BEDROCK_TOKEN_FILE_ENV, &token_path);
            std::env::set_var(
                boss_engine_driver::opencode::home::HOMES_ROOT_ENV,
                tmp.path().join("homes"),
            );
            std::env::set_var("BOSS_BEDROCK_ENDPOINT", mock.endpoint());
            std::env::set_var(
                boss_engine_driver::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV,
                tmp.path().join("transcripts"),
            );
        }
        let workspace = tmp.path().join("workspace");
        fs::create_dir_all(&workspace)?;
        let state = boss_engine_driver::opencode::home::provision(&workspace, run_id_for(scenario))?;
        Ok((tmp, state, workspace))
    }

    #[tokio::test]
    async fn spawn_plan_exports_token_from_file_and_points_at_guards() -> Result<()> {
        let _env = lock_env_async().await;
        let mock = MockPeer::start(Scenario::Brief);
        let host_home = tempfile::tempdir()?;
        let _home = home_override(host_home.path());
        let tmp_homes = tempfile::tempdir()?;
        let _homes = opencode_homes_override(&tmp_homes.path().join("homes"));
        let _store = transcript_store_override(&tmp_homes.path().join("transcripts"));
        unsafe {
            std::env::set_var("AWS_BEARER_TOKEN_BEDROCK", "LEAKED_INHERITED_TOKEN");
        }
        let (_tmp, state, _workspace) = provision_for(Scenario::Brief, &mock)?;
        write_permissive_guards(&state.opencode_home);
        let plan = OpencodeBedrockDriver.spawn_invocation(
            SpawnRequest::builder()
                .model(MODEL)
                .non_opus_auto_mode(false)
                .run_id(run_id_for(Scenario::Brief))
                .build(),
        );
        assert!(
            plan.env.iter().any(|directive| matches!(
                directive,
                EnvDirective::Unset(key) if key == "AWS_BEARER_TOKEN_BEDROCK"
            )),
            "inherited bearer tokens must be unset before the file export"
        );
        assert!(
            plan.env.iter().any(|directive| matches!(
                directive,
                EnvDirective::ExportFromFile(key, path)
                    if key == "AWS_BEARER_TOKEN_BEDROCK" && path.ends_with("bedrock-token")
            )),
            "the pane must cat the per-run token file, not embed the secret"
        );
        assert!(
            plan.env
                .iter()
                .any(|directive| matches!(directive, EnvDirective::Set(key, _) if key == "OPENCODE_BOSS_GUARDS")),
            "PreToolUse guards must be wired for root and task subagents"
        );
        assert!(plan.command.contains("boss-agent-host"), "{}", plan.command);
        assert!(plan.command.contains(" acp"), "{}", plan.command);
        unsafe {
            std::env::remove_var("AWS_BEARER_TOKEN_BEDROCK");
            std::env::remove_var(boss_engine_driver::BOSS_BEDROCK_TOKEN_FILE_ENV);
            std::env::remove_var(boss_engine_driver::opencode::home::HOMES_ROOT_ENV);
            std::env::remove_var("BOSS_BEDROCK_ENDPOINT");
            std::env::remove_var(boss_engine_driver::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV);
        }
        Ok(())
    }

    #[tokio::test]
    async fn packaged_opencode_delivers_brief_reports_usage_and_survives_takeover() -> Result<()> {
        let _env = lock_env_async().await;
        let mock = MockPeer::start(Scenario::Brief);
        let host_home = tempfile::tempdir()?;
        let _home = home_override(host_home.path());
        let tmp_homes = tempfile::tempdir()?;
        let _homes = opencode_homes_override(&tmp_homes.path().join("homes"));
        let _store = transcript_store_override(&tmp_homes.path().join("transcripts"));
        let (_tmp, state, workspace) = provision_for(Scenario::Brief, &mock)?;
        let session = PackagedSession::start(&workspace, &state).await?;
        let handle = session
            .controller
            .send_brief("Deliver the mock brief.")
            .await
            .map_err(|err| anyhow!("send brief: {err}"))?;
        let outcome = handle
            .wait_completed()
            .await
            .map_err(|err| anyhow!("brief completed: {err}"))?;
        assert!(
            matches!(outcome.stop_reason, AcpStopReason::EndTurn),
            "{:?}",
            outcome.stop_reason
        );
        let path = mock.last_path().context("mock recorded a path")?;
        assert!(path.contains("converse-stream"), "ConverseStream path, got {path}");
        assert!(path.contains(MODEL), "request must name {MODEL}, got {path}");
        let body = mock.last_body().context("mock recorded a body")?;
        let parsed: serde_json::Value = serde_json::from_slice(&body).context("converse body json")?;
        assert!(
            parsed.get("messages").is_some() || parsed.get("inferenceConfig").is_some() || parsed.is_object(),
            "converse body must be a JSON object, got {parsed}"
        );
        wait_for_path(&session.usage_path, Duration::from_secs(15))?;
        let usage = fs::read_to_string(&session.usage_path)?;
        let record: serde_json::Value = serde_json::from_str(usage.lines().next().context("usage.jsonl line")?)?;
        assert_eq!(record["input_tokens"], 11);
        assert_eq!(record["output_tokens"], 7);
        assert_eq!(record["cache_read_tokens"], 13);
        assert_eq!(record["cache_write_tokens"], 17);
        session.controller.disconnect().await;
        let last_seq = session.controller.last_seq();
        let takeover = AcpTakeoverConfig::builder()
            .replay_from(1)
            .journal_path(session.journal.clone())
            .build();
        let adopted = AcpWorkerController::takeover(
            &session.endpoint,
            &takeover,
            AcpControllerTuning::builder()
                .connect_timeout(Duration::from_secs(20))
                .takeover_timeout(Duration::from_secs(20))
                .request_timeout(Duration::from_secs(90))
                .build(),
        )
        .await
        .map_err(|err| anyhow!("takeover: {err}"))?;
        assert!(adopted.last_seq() >= last_seq);
        let follow = adopted
            .send_brief("A second turn after restart.")
            .await
            .map_err(|err| anyhow!("follow-up: {err}"))?;
        follow
            .wait_completed()
            .await
            .map_err(|err| anyhow!("follow-up completed: {err}"))?;
        unsafe {
            std::env::remove_var(boss_engine_driver::BOSS_BEDROCK_TOKEN_FILE_ENV);
            std::env::remove_var(boss_engine_driver::opencode::home::HOMES_ROOT_ENV);
            std::env::remove_var("BOSS_BEDROCK_ENDPOINT");
            std::env::remove_var(boss_engine_driver::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV);
        }
        Ok(())
    }

    #[tokio::test]
    async fn packaged_opencode_cancels_a_held_turn() -> Result<()> {
        let _env = lock_env_async().await;
        let mock = MockPeer::start(Scenario::Cancel);
        let host_home = tempfile::tempdir()?;
        let _home = home_override(host_home.path());
        let tmp_homes = tempfile::tempdir()?;
        let _homes = opencode_homes_override(&tmp_homes.path().join("homes"));
        let _store = transcript_store_override(&tmp_homes.path().join("transcripts"));
        let (_tmp, state, workspace) = provision_for(Scenario::Cancel, &mock)?;
        let session = PackagedSession::start(&workspace, &state).await?;
        let mut handle = session
            .controller
            .send_brief("Hold this turn for cancel.")
            .await
            .map_err(|err| anyhow!("send: {err}"))?;
        handle
            .wait_dispatched()
            .await
            .map_err(|err| anyhow!("dispatched: {err}"))?;
        let held = Instant::now();
        while mock.request_count() == 0 && held.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::ensure!(
            mock.request_count() >= 1,
            "mock never received the held ConverseStream request"
        );
        session
            .controller
            .cancel_active_turn()
            .await
            .map_err(|err| anyhow!("cancel: {err}"))?;
        let outcome = tokio::time::timeout(Duration::from_secs(20), handle.wait_completed())
            .await
            .context("cancel must complete while the mock still holds the response")?
            .map_err(|err| anyhow!("cancelled turn: {err}"))?;
        assert!(
            !mock.responded(),
            "the mock must still be holding when the cancelled turn completes"
        );
        assert!(
            matches!(outcome.stop_reason, AcpStopReason::Cancelled | AcpStopReason::EndTurn),
            "{:?}",
            outcome.stop_reason
        );
        unsafe {
            std::env::remove_var(boss_engine_driver::BOSS_BEDROCK_TOKEN_FILE_ENV);
            std::env::remove_var(boss_engine_driver::opencode::home::HOMES_ROOT_ENV);
            std::env::remove_var("BOSS_BEDROCK_ENDPOINT");
            std::env::remove_var(boss_engine_driver::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV);
        }
        Ok(())
    }

    #[tokio::test]
    async fn packaged_opencode_records_max_tokens_then_continues() -> Result<()> {
        let _env = lock_env_async().await;
        let mock = MockPeer::start(Scenario::MaxTokens);
        let host_home = tempfile::tempdir()?;
        let _home = home_override(host_home.path());
        let tmp_homes = tempfile::tempdir()?;
        let _homes = opencode_homes_override(&tmp_homes.path().join("homes"));
        let _store = transcript_store_override(&tmp_homes.path().join("transcripts"));
        let (_tmp, state, workspace) = provision_for(Scenario::MaxTokens, &mock)?;
        let session = PackagedSession::start(&workspace, &state).await?;
        let first = session
            .controller
            .send_brief("Truncate this turn.")
            .await
            .map_err(|err| anyhow!("first: {err}"))?;
        first
            .wait_completed()
            .await
            .map_err(|err| anyhow!("first completed: {err}"))?;
        wait_for_path(&session.usage_path, Duration::from_secs(15))?;
        let usage = fs::read_to_string(&session.usage_path)?;
        let first_record: serde_json::Value = serde_json::from_str(usage.lines().next().context("first usage line")?)?;
        assert_eq!(first_record["finish_reason"], "length");
        let second = session
            .controller
            .send_brief("Continue after max_tokens.")
            .await
            .map_err(|err| anyhow!("second: {err}"))?;
        let outcome = second
            .wait_completed()
            .await
            .map_err(|err| anyhow!("second completed: {err}"))?;
        assert!(
            matches!(outcome.stop_reason, AcpStopReason::EndTurn),
            "{:?}",
            outcome.stop_reason
        );
        unsafe {
            std::env::remove_var(boss_engine_driver::BOSS_BEDROCK_TOKEN_FILE_ENV);
            std::env::remove_var(boss_engine_driver::opencode::home::HOMES_ROOT_ENV);
            std::env::remove_var("BOSS_BEDROCK_ENDPOINT");
            std::env::remove_var(boss_engine_driver::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV);
        }
        Ok(())
    }

    #[tokio::test]
    async fn packaged_opencode_absorbs_a_429_storm_then_delivers() -> Result<()> {
        let _env = lock_env_async().await;
        let mock = MockPeer::start(Scenario::ThrottleStorm);
        let host_home = tempfile::tempdir()?;
        let _home = home_override(host_home.path());
        let tmp_homes = tempfile::tempdir()?;
        let _homes = opencode_homes_override(&tmp_homes.path().join("homes"));
        let _store = transcript_store_override(&tmp_homes.path().join("transcripts"));
        let (_tmp, state, workspace) = provision_for(Scenario::ThrottleStorm, &mock)?;
        let session = PackagedSession::start(&workspace, &state).await?;
        let handle = session
            .controller
            .send_brief("Retry through the mock 429 storm.")
            .await
            .map_err(|err| anyhow!("send: {err}"))?;
        let outcome = handle
            .wait_completed()
            .await
            .map_err(|err| anyhow!("storm completed: {err}"))?;
        assert!(
            matches!(outcome.stop_reason, AcpStopReason::EndTurn),
            "{:?}",
            outcome.stop_reason
        );
        assert!(
            mock.request_count() >= 6,
            "plugin retries should absorb five 429s, got {}",
            mock.request_count()
        );
        unsafe {
            std::env::remove_var(boss_engine_driver::BOSS_BEDROCK_TOKEN_FILE_ENV);
            std::env::remove_var(boss_engine_driver::opencode::home::HOMES_ROOT_ENV);
            std::env::remove_var("BOSS_BEDROCK_ENDPOINT");
            std::env::remove_var(boss_engine_driver::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV);
        }
        Ok(())
    }

    #[tokio::test]
    async fn packaged_opencode_maps_expired_token_to_an_error() -> Result<()> {
        let _env = lock_env_async().await;
        let mock = MockPeer::start(Scenario::Expired);
        let host_home = tempfile::tempdir()?;
        let _home = home_override(host_home.path());
        let tmp_homes = tempfile::tempdir()?;
        let _homes = opencode_homes_override(&tmp_homes.path().join("homes"));
        let _store = transcript_store_override(&tmp_homes.path().join("transcripts"));
        let (_tmp, state, workspace) = provision_for(Scenario::Expired, &mock)?;
        let session = PackagedSession::start(&workspace, &state).await?;
        let handle = session
            .controller
            .send_brief("This credential is expired.")
            .await
            .map_err(|err| anyhow!("send: {err}"))?;
        match handle.wait_completed().await {
            Err(_) => {}
            Ok(outcome) => assert!(
                !matches!(outcome.stop_reason, AcpStopReason::EndTurn),
                "expired token must not look like a clean end_turn: {:?}",
                outcome.stop_reason
            ),
        }
        unsafe {
            std::env::remove_var(boss_engine_driver::BOSS_BEDROCK_TOKEN_FILE_ENV);
            std::env::remove_var(boss_engine_driver::opencode::home::HOMES_ROOT_ENV);
            std::env::remove_var("BOSS_BEDROCK_ENDPOINT");
            std::env::remove_var(boss_engine_driver::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV);
        }
        Ok(())
    }
}
