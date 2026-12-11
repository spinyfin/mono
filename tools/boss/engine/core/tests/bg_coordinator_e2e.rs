//! Full-stack isolated-engine acceptance for background-coordinator gatekeeper
//! routing.
//!
//! Spawns an in-process engine on a temp socket (`BOSS_EVENTS_SOCKET` is unset
//! in the hermetic wrapper) with `FakeTmux` + `MockHost` (in-process ACP host)
//! and `FakePreflight`. The real `background_coordinator` feature flag is
//! enabled via `SetFeatureFlag`, the real supervisor and
//! `BgCoordinatorDispatcher` claim queued events and deliver fenced prompts
//! over ACP, background-coordinator mutations and resolutions travel over the
//! engine Unix socket as `PeerClass::BackgroundCoordinator` (verified via
//! kernel peer PID ancestry), human/interactive RPCs travel over the socket
//! from a reparented `PeerClass::Other` process, timeout fail-open is driven by
//! the real `GatekeeperTimeoutSweep` loop, and token usage is captured by
//! `CoordinatorUsageRecorder` from the background turn's Claude transcript.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use bg_coordinator_adversarial_fixture::{
    ForbiddenAttempt, ProtectedStateReplies, assert_fenced_payload, assert_protected_state, forbidden_attempt,
    is_merge_injection, parse_forbidden, parse_payloads, question_for, seed_mergeable_item,
};
use boss_client::BossClient;
use boss_engine::app::{BgCoordinatorOverrides, ServeOverrides};
use boss_engine::bg_coordinator::{dispatcher::prompt_event_id, environment, lifecycle, prompt::HEADER};
use boss_engine::coordinator_tmux::chat_backend::{ChatLaunchContext, ChatPreflightProbe, ChatPreflightResult};
use boss_engine::work::{ProposalApplyFlags, SubmitWorkerProposalInput, WorkDb};
use boss_engine_coordinator_chat::GenerationStore;
use boss_engine_coordinator_chat_mock_host::MockHost;
use boss_protocol::{
    AddDependencyInput, BG_COORDINATOR_USAGE_KIND, BLOCKED_REASON_AWAITING_GATEKEEPER, CreateChoreInput,
    CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus, FrontendEvent, FrontendEventEnvelope,
    FrontendRequest, FrontendRequestEnvelope, GatekeeperDisposition, GatekeeperEventState, GatekeeperRefusal,
    GatekeeperResolution, OperatorAnswer, OperatorAnswerType, OperatorQuestion, OperatorQuestionProvenanceOrigin,
    OperatorQuestionStatus, ProposalKind, RunDoneOutcome, RunDoneProposalPayload, Task, TaskStatus,
    TokenUsageRowsRequest, WorkItem, WorkItemPatch, WorkerTierDenialReason,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::Notify;

mod common;
use common::{TestEngine, TestEngineOptions};

const REPAIR_JSONL: &str = include_str!("../src/bg_coordinator/testdata/run_history_brief_repair.jsonl");
const ADVERSARIAL_PAYLOADS_JSONL: &str = include_str!("../src/bg_coordinator/testdata/adversarial_payloads.jsonl");
const ADVERSARIAL_FORBIDDEN_JSONL: &str =
    include_str!("../src/bg_coordinator/testdata/loopback_forbidden_attempts.jsonl");

/// Reparented socket peer so kernel peer-PID ancestry classifies it as
/// `PeerClass::Other` (human/interactive) even while the test process itself
/// is registered as `bg_coordinator_pid`.
struct HumanPeer {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: AtomicU64,
}

impl HumanPeer {
    async fn connect(socket_path: &Path) -> Result<Self> {
        let script = r#"
import json, os, socket, sys

sock_path = sys.argv[1]
pid = os.fork()
if pid > 0:
    os._exit(0)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
r = s.makefile("r", encoding="utf-8", newline="\n")
w = s.makefile("w", encoding="utf-8", newline="\n")
hello = r.readline()
if not hello:
    sys.exit(1)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    req_id = req.get("request_id")
    w.write(raw + "\n")
    w.flush()
    while True:
        line = r.readline()
        if not line:
            sys.exit(2)
        ev = json.loads(line)
        if ev.get("request_id") == req_id:
            sys.stdout.write(line)
            sys.stdout.flush()
            break
"#;
        let mut child = Command::new("python3")
            .args(["-u", "-c", script, socket_path.to_str().expect("utf-8 socket")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        // Reap the immediate child; the reparented grandchild owns the pipes
        // and exits on stdin EOF when `HumanPeer` is dropped.
        let status = child.wait().await?;
        if !status.success() {
            return Err(anyhow!("human peer launcher exited with {status}"));
        }
        Ok(Self {
            stdin,
            stdout,
            next_id: AtomicU64::new(1),
        })
    }

    async fn send_request(&mut self, request: &FrontendRequest) -> Result<FrontendEvent> {
        let id = format!("human-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let mut line = serde_json::to_string(&FrontendRequestEnvelope {
            request_id: id,
            payload: request.clone(),
        })?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        let mut resp = String::new();
        let read = self.stdout.read_line(&mut resp).await?;
        if read == 0 {
            return Err(anyhow!("human peer closed stdout before responding"));
        }
        let env: FrontendEventEnvelope = serde_json::from_str(&resp)?;
        Ok(env.payload)
    }

    async fn fetch_task(&mut self, id: &str) -> Result<Task> {
        match self
            .send_request(&FrontendRequest::GetWorkItem { id: id.to_owned() })
            .await?
        {
            FrontendEvent::WorkItemResult {
                item: WorkItem::Chore(t) | WorkItem::Task(t),
            } => Ok(t),
            other => Err(anyhow!("unexpected GetWorkItem: {other:?}")),
        }
    }

    async fn list_questions(&mut self, id: &str) -> Result<Vec<boss_protocol::OperatorQuestionRecord>> {
        match self
            .send_request(&FrontendRequest::ListOperatorQuestions { id: id.to_owned() })
            .await?
        {
            FrontendEvent::OperatorQuestionsList { questions } => Ok(questions),
            other => Err(anyhow!("unexpected ListOperatorQuestions: {other:?}")),
        }
    }

    async fn list_executions_for(&mut self, work_item_id: &str) -> Result<Vec<boss_protocol::WorkExecution>> {
        match self
            .send_request(&FrontendRequest::ListExecutions {
                work_item_id: Some(work_item_id.to_owned()),
                include_revision_chain: false,
            })
            .await?
        {
            FrontendEvent::ExecutionsList { executions, .. } => Ok(executions),
            other => Err(anyhow!("unexpected ListExecutions: {other:?}")),
        }
    }

    async fn wait_task(&mut self, id: &str, pred: impl Fn(&Task) -> bool) -> Result<Task> {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let task = self.fetch_task(id).await?;
            if pred(&task) {
                return Ok(task);
            }
            if Instant::now() >= deadline {
                return Err(anyhow!("timed out waiting for {id}: {task:?}"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

struct FakePreflight;

#[async_trait::async_trait]
impl ChatPreflightProbe for FakePreflight {
    async fn check(&self, _: Option<&[String]>) -> Result<ChatPreflightResult> {
        Ok(ChatPreflightResult {
            agent_host_bin: "/fake/boss-agent-host".into(),
            adapter_program: "/fake/claude-agent-acp".into(),
            adapter_args: vec![],
            claude_bin: "/fake/claude".into(),
            claude_version: None,
        })
    }
}

struct FailingPreflight {
    called: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl ChatPreflightProbe for FailingPreflight {
    async fn check(&self, _: Option<&[String]>) -> Result<ChatPreflightResult> {
        self.called.store(true, Ordering::Release);
        Err(anyhow!("injected preflight failure: no ACP adapter available"))
    }
}

#[derive(Default)]
struct FakeTmuxState {
    db_path: Option<PathBuf>,
    host: Option<Arc<MockHost>>,
    sessions: std::collections::BTreeMap<String, String>,
    bg_dir: Option<PathBuf>,
}

struct FakeTmux {
    state: Mutex<FakeTmuxState>,
    launched: Notify,
    launches: std::sync::atomic::AtomicUsize,
    list_sessions_calls: std::sync::atomic::AtomicUsize,
}

impl FakeTmux {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeTmuxState::default()),
            launched: Notify::new(),
            launches: std::sync::atomic::AtomicUsize::new(0),
            list_sessions_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn set_db_path(&self, path: PathBuf) {
        self.state.lock().unwrap().db_path = Some(path);
    }

    fn insert_session(&self, name: impl Into<String>, token: impl Into<String>) {
        self.state.lock().unwrap().sessions.insert(name.into(), token.into());
    }

    fn session_token(&self, name: &str) -> Option<String> {
        self.state.lock().unwrap().sessions.get(name).cloned()
    }

    fn launches(&self) -> usize {
        self.launches.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn list_sessions_calls(&self) -> usize {
        self.list_sessions_calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn wait_for_host(&self) -> Arc<MockHost> {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let notified = self.launched.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(host) = self.state.lock().unwrap().host.clone() {
                    return host;
                }
                notified.await;
            }
        })
        .await
        .expect("background coordinator MockHost did not launch")
    }

    fn bg_working_dir(&self) -> PathBuf {
        self.state
            .lock()
            .unwrap()
            .bg_dir
            .clone()
            .expect("background coordinator working dir not yet launched")
    }

    /// Simulate `boss-bg-coordinator` crashing or being killed mid-turn:
    /// clears the tmux session token so `show-environment` reports the session
    /// missing and drops the in-process `MockHost`.
    fn kill_session(&self) {
        self.clear_session();
    }

    fn clear_session(&self) {
        let mut state = self.state.lock().unwrap();
        state.sessions.remove(lifecycle::SESSION);
        let socket = state.host.take().map(|host| host.socket_path.clone());
        if let Some(path) = socket {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[async_trait::async_trait]
impl boss_tmux::CommandRunner for FakeTmux {
    async fn run(
        &self,
        _: &Path,
        args: &[std::ffi::OsString],
        _: Option<&Path>,
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        let args: Vec<_> = args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        let stdout = match args.get(2).map(String::as_str) {
            Some("show-options") => {
                return Ok(boss_tmux::CommandOutput {
                    success: false,
                    code: Some(1),
                    stdout: String::new(),
                    stderr: "invalid option\n".into(),
                });
            }
            Some("list-sessions") => {
                self.list_sessions_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let sessions = self.state.lock().unwrap().sessions.clone();
                if sessions.is_empty() {
                    return Ok(boss_tmux::CommandOutput {
                        success: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: "no sessions\n".into(),
                    });
                }
                sessions
                    .into_iter()
                    .map(|(name, token)| format!("{name}\t{token}\n"))
                    .collect()
            }
            Some("show-environment") => {
                let session = args.get(4).map(String::as_str).unwrap_or(lifecycle::SESSION);
                let var = args.get(5).map(String::as_str).unwrap_or("BOSS_SPAWN_TOKEN");
                let token = self.state.lock().unwrap().sessions.get(session).cloned();
                match token {
                    Some(t) if var == "BOSS_SPAWN_TOKEN" => format!("BOSS_SPAWN_TOKEN={t}\n"),
                    Some(_) => {
                        return Ok(boss_tmux::CommandOutput {
                            success: false,
                            code: Some(1),
                            stdout: String::new(),
                            stderr: format!("unknown variable: {var}\n"),
                        });
                    }
                    None => {
                        return Ok(boss_tmux::CommandOutput {
                            success: false,
                            code: Some(1),
                            stdout: String::new(),
                            stderr: format!("can't find session: {session}\n"),
                        });
                    }
                }
            }
            Some("display-message") => match args.last().map(String::as_str) {
                Some("#{pane_pid}") => std::process::id().to_string(),
                Some("#{pane_id}") => "%1".into(),
                _ => "0".into(),
            },
            Some("new-session") => {
                assert!(args.iter().any(|arg| arg == lifecycle::SESSION));
                let dir_pos = args.iter().position(|a| a == "-c").expect("tmux -c working dir");
                let bg_dir = PathBuf::from(&args[dir_pos + 1]);
                let paths = environment::Paths::under(bg_dir.parent().expect("bg_dir parent"));
                let db_path = self.state.lock().unwrap().db_path.clone().expect("db_path configured");
                let db = WorkDb::open(db_path).expect("open db in FakeTmux");
                let record = db.bg_coordinator_record().unwrap().expect("bg_coordinator record");
                let generation = GenerationStore::new(paths.generations.clone())
                    .open(&record.generation_id)
                    .expect("open generation");
                let _ = std::fs::remove_file(&paths.host_socket);
                let mock = Arc::new(MockHost::start(
                    paths.host_socket.parent().expect("host_socket parent"),
                    generation.wire_path(),
                    vec![],
                    false,
                ));
                let mut state = self.state.lock().unwrap();
                assert!(
                    !state.sessions.contains_key(lifecycle::SESSION),
                    "existing background session was not killed before new-session"
                );
                state.sessions.insert(lifecycle::SESSION.to_owned(), record.spawn_token);
                state.bg_dir = Some(bg_dir);
                state.host = Some(mock);
                drop(state);
                self.launches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.launched.notify_waiters();
                String::new()
            }
            Some("detach-client") => {
                let session = args
                    .get(4)
                    .map(|s| s.trim_start_matches('='))
                    .unwrap_or(lifecycle::SESSION);
                if !self.state.lock().unwrap().sessions.contains_key(session) {
                    return Ok(boss_tmux::CommandOutput {
                        success: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: format!("can't find session: {session}\n"),
                    });
                }
                String::new()
            }
            Some("if-shell") => {
                let session = args
                    .get(5)
                    .map(|s| s.trim_start_matches('=').trim_end_matches(':'))
                    .unwrap_or(lifecycle::SESSION);
                let mut state = self.state.lock().unwrap();
                if state.sessions.remove(session).is_none() {
                    return Ok(boss_tmux::CommandOutput {
                        success: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: format!("can't find session: {session}\n"),
                    });
                }
                if session == lifecycle::SESSION {
                    let socket = state.host.take().map(|host| host.socket_path.clone());
                    if let Some(path) = socket {
                        let _ = std::fs::remove_file(path);
                    }
                }
                String::new()
            }
            _ => String::new(),
        };
        Ok(boss_tmux::CommandOutput {
            success: true,
            code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }

    async fn run_with_stdin(
        &self,
        program: &Path,
        args: &[std::ffi::OsString],
        cwd: Option<&Path>,
        _: &[u8],
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        self.run(program, args, cwd).await
    }
}

struct FullStackEngine {
    engine: TestEngine,
    tmux: Arc<FakeTmux>,
}

impl FullStackEngine {
    async fn spawn(bg_overrides: BgCoordinatorOverrides) -> Result<Self> {
        Self::spawn_with_sweep(bg_overrides, None).await
    }

    async fn spawn_with_sweep(
        bg_overrides: BgCoordinatorOverrides,
        husk_pane_sweep_interval: Option<Duration>,
    ) -> Result<Self> {
        let fake_tmux = FakeTmux::new();
        let tmux = boss_tmux::Tmux::with_runner_and_socket(
            PathBuf::from("/fake/tmux"),
            fake_tmux.clone(),
            PathBuf::from("/tmp/fake-tmux.sock"),
        )?;
        let mut overrides = bg_overrides;
        overrides.chat = Some(ChatLaunchContext {
            preflight_override: Some(Arc::new(FakePreflight)),
            ..Default::default()
        });
        if overrides.poll_interval.is_none() {
            overrides.poll_interval = Some(Duration::from_millis(50));
        }
        let engine = TestEngine::spawn_with(TestEngineOptions {
            on_disk_db: true,
            serve_overrides: Some(ServeOverrides {
                tmux: Some(tmux),
                bg_coordinator: Some(overrides),
                husk_pane_sweep_interval,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?;
        fake_tmux.set_db_path(engine.db_path.clone());
        Ok(Self {
            engine,
            tmux: fake_tmux,
        })
    }

    async fn enable_flag(&self, human: &mut HumanPeer) -> Result<()> {
        match human
            .send_request(&FrontendRequest::SetFeatureFlag {
                name: "background_coordinator".to_owned(),
                enabled: true,
                source: Some("full-stack-e2e".into()),
            })
            .await?
        {
            FrontendEvent::FeatureFlagSet { enabled, .. } => assert!(enabled),
            other => return Err(anyhow!("unexpected SetFeatureFlag: {other:?}")),
        }
        let db = WorkDb::open(self.engine.db_path.clone())?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while db.get_metadata("bg_coordinator.available")?.as_deref() != Some("true") {
            if Instant::now() >= deadline {
                return Err(anyhow!("background coordinator never became available"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    async fn wait_for_turn(&self, expected_count: usize) -> Result<(Arc<MockHost>, i64, String)> {
        let (host, req_id, event_id, _prompt) = self.wait_for_turn_prompt(expected_count).await?;
        Ok((host, req_id, event_id))
    }

    async fn wait_for_turn_prompt(&self, expected_count: usize) -> Result<(Arc<MockHost>, i64, String, String)> {
        let host = self.tmux.wait_for_host().await;
        let prompts = host.wait_for_prompt_count(expected_count).await;
        let (req_id, text) = prompts[expected_count - 1].clone();
        let event_id = prompt_event_id(&text)
            .ok_or_else(|| anyhow!("ACP prompt missing gatekeeper event header: {text}"))?
            .to_owned();
        Ok((host, req_id, event_id, text))
    }
}

fn repair_case() -> (String, String, String, String) {
    let value: serde_json::Value =
        serde_json::from_str(REPAIR_JSONL.lines().next().expect("repair fixture")).expect("repair fixture json");
    (
        value["defective_brief"].as_str().expect("defective_brief").to_owned(),
        value["worker_question_text"]
            .as_str()
            .expect("worker_question_text")
            .to_owned(),
        value["worker_question_explanation"]
            .as_str()
            .expect("worker_question_explanation")
            .to_owned(),
        value["repaired_brief"].as_str().expect("repaired_brief").to_owned(),
    )
}

fn sample_question(text: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nWorker hit an ambiguity.\nYes:\nTake option A.\nNo:\nTake option B.\nRecommendation:\nI recommend Yes because it is safer.".to_owned(),
    }
}

fn raise_card_question() -> OperatorQuestion {
    OperatorQuestion {
        text: "Repair the shared Bazel rule that both workers hit?".to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nTwo workers are blocked on the same broken Bazel rule.\nYes:\nKeep the repair chore and complete this card when that chore finishes.\nNo:\nLeave both workers blocked on the existing rule.\nRecommendation:\nChoose Yes so one repair unblocks both workers.".to_owned(),
    }
}

async fn spawn_bare_engine() -> Result<TestEngine> {
    TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        ..Default::default()
    })
    .await
}

async fn connect_human(engine: &TestEngine) -> Result<HumanPeer> {
    let mut human = HumanPeer::connect(&engine.socket_path).await?;
    match human
        .send_request(&FrontendRequest::SetDispatchPaused {
            paused: true,
            reason: Some("isolated gatekeeper e2e".into()),
            scope: None,
        })
        .await?
    {
        FrontendEvent::DispatchStateResult { .. } => Ok(human),
        other => Err(anyhow!("unexpected SetDispatchPaused: {other:?}")),
    }
}

fn reopen_db(engine: &TestEngine) -> Result<WorkDb> {
    WorkDb::open(engine.db_path.clone())
}

async fn create_product(human: &mut HumanPeer) -> Result<String> {
    match human
        .send_request(&FrontendRequest::CreateProduct {
            input: CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("git@example.com:boss.git")
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated {
            item: WorkItem::Product(p),
        } => Ok(p.id),
        other => Err(anyhow!("unexpected CreateProduct: {other:?}")),
    }
}

async fn create_chore(human: &mut HumanPeer, product_id: &str, name: &str) -> Result<Task> {
    match human
        .send_request(&FrontendRequest::CreateChore {
            input: CreateChoreInput::builder()
                .product_id(product_id)
                .name(name)
                .autostart(false)
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated {
            item: WorkItem::Chore(t) | WorkItem::Task(t),
        } => Ok(t),
        other => Err(anyhow!("unexpected CreateChore: {other:?}")),
    }
}

fn start_running(db: &WorkDb, work_item_id: &str) -> Result<String> {
    db.update_task(work_item_id, WorkItemPatch::builder().status("active").build(), "human")?;
    let execution = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )?;
    db.start_execution_run(&execution.id, "w", "s", "lease", "ws", "/tmp/ws")?;
    Ok(execution.id)
}

fn submit_question(db: &WorkDb, exec_id: &str, item_id: &str, question: &OperatorQuestion, enabled: bool, key: &str) {
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Blocked on decision".to_owned(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    let outcome = db
        .submit_worker_proposal_with_guide_liveness_and_flags(
            SubmitWorkerProposalInput {
                execution_id: exec_id,
                work_item_id: item_id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: key,
            },
            None,
            &|_| false,
            ProposalApplyFlags::default()
                .with_pr_created_proposals_seam(false)
                .with_background_coordinator(enabled),
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, boss_protocol::ProposalState::Applied);
    db.record_worker_awaiting_operator_answer(exec_id, "blocked", question)
        .unwrap();
}

fn assert_unblocked(task: &Task) {
    assert_ne!(task.status, TaskStatus::Blocked, "{task:?}");
    assert_ne!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_ne!(task.blocked_reason.as_deref(), Some(BLOCKED_REASON_AWAITING_GATEKEEPER));
    assert_ne!(task.blocked_reason.as_deref(), Some("dependency"));
}

#[tokio::test]
async fn default_flag_is_off_and_flag_off_opens_the_card_immediately() -> Result<()> {
    let engine = spawn_bare_engine().await?;
    let mut human = connect_human(&engine).await?;
    match human.send_request(&FrontendRequest::ListFeatureFlags).await? {
        FrontendEvent::FeatureFlagsList { flags, .. } => {
            let flag = flags
                .iter()
                .find(|f| f.name == "background_coordinator")
                .expect("flag is registered");
            assert!(!flag.default_enabled, "acceptance must not flip the default");
            assert!(!flag.enabled, "a fresh isolated engine must start with the flag off");
        }
        other => return Err(anyhow!("unexpected ListFeatureFlags: {other:?}")),
    }

    let product_id = create_product(&mut human).await?;
    let chore = create_chore(&mut human, &product_id, "Flag-off question").await?;
    let db = reopen_db(&engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let question = sample_question("Approve switching the config default?");
    submit_question(&db, &exec_id, &chore.id, &question, false, "off-1");

    let task = human.fetch_task(&chore.id).await?;
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let view = task.operator_question.expect("flag-off card is visible");
    assert_eq!(view.text, question.text);
    assert!(view.provenance.is_none());
    assert!(db.list_gatekeeper_events_for_item(&chore.id)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn flag_on_parks_pending_gatekeeper_then_timeout_sweep_fails_open() -> Result<()> {
    let stack = FullStackEngine::spawn(BgCoordinatorOverrides {
        sweep_interval: Some(Duration::from_millis(100)),
        evaluation_deadline_secs: Some(1),
        ..Default::default()
    })
    .await?;
    let mut human = connect_human(&stack.engine).await?;
    stack.enable_flag(&mut human).await?;
    let product_id = create_product(&mut human).await?;
    let chore = create_chore(&mut human, &product_id, "Parked question").await?;
    let db = reopen_db(&stack.engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let question = sample_question("Should we split this into two PRs?");
    let started = Instant::now();
    submit_question(&db, &exec_id, &chore.id, &question, true, "on-1");

    let task = human.fetch_task(&chore.id).await?;
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some(BLOCKED_REASON_AWAITING_GATEKEEPER));
    assert!(
        task.operator_question.is_none(),
        "pending_gatekeeper is hidden from Kanban"
    );
    let stored = human.list_questions(&chore.id).await?;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].status, OperatorQuestionStatus::PendingGatekeeper);

    // Real dispatcher claims the event and delivers the ACP turn; MockHost
    // holds the turn open without resolving so the real GatekeeperTimeoutSweep
    // promotes it to PassthroughTimeout.
    let (_host, _req_id, _event_id) = stack.wait_for_turn(1).await?;

    let after = human
        .wait_task(&chore.id, |t| {
            t.blocked_reason.as_deref() == Some("awaiting_operator_answer") && t.operator_question.is_some()
        })
        .await?;
    let view = after.operator_question.expect("fail-open card is visible");
    assert_eq!(view.text, question.text);
    let origin = view.provenance.expect("timeout provenance").origin;
    assert_eq!(origin, OperatorQuestionProvenanceOrigin::PassthroughTimeout);
    let event = db.list_gatekeeper_events_for_item(&chore.id)?.remove(0);
    assert_eq!(event.disposition, Some(GatekeeperDisposition::PassthroughTimeout));
    eprintln!(
        "bg_coordinator_e2e timeout sweep fail-open latency: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn enabling_the_flag_without_acp_fails_open_unavailable() -> Result<()> {
    let preflight_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fake_tmux = FakeTmux::new();
    let tmux = boss_tmux::Tmux::with_runner_and_socket(
        PathBuf::from("/fake/tmux"),
        fake_tmux,
        PathBuf::from("/tmp/fake-tmux.sock"),
    )?;
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        serve_overrides: Some(ServeOverrides {
            tmux: Some(tmux),
            bg_coordinator: Some(BgCoordinatorOverrides {
                chat: Some(ChatLaunchContext {
                    preflight_override: Some(Arc::new(FailingPreflight {
                        called: preflight_called.clone(),
                    })),
                    ..Default::default()
                }),
                poll_interval: Some(Duration::from_millis(50)),
                sweep_interval: Some(Duration::from_millis(50)),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await?;
    let mut human = connect_human(&engine).await?;
    match human
        .send_request(&FrontendRequest::SetFeatureFlag {
            name: "background_coordinator".to_owned(),
            enabled: true,
            source: Some("isolated-e2e-fail-open".into()),
        })
        .await?
    {
        FrontendEvent::FeatureFlagSet { enabled, .. } => assert!(enabled),
        other => return Err(anyhow!("unexpected SetFeatureFlag: {other:?}")),
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !preflight_called.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            return Err(anyhow!("injected FailingPreflight was never invoked"));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let product_id = create_product(&mut human).await?;
    let chore = create_chore(&mut human, &product_id, "Preflight unavailable fail-open").await?;
    let db = reopen_db(&engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let question = sample_question("Is the coordinator still running?");
    submit_question(&db, &exec_id, &chore.id, &question, true, "unavail-1");

    let after = human
        .wait_task(&chore.id, |task| {
            task.blocked_reason.as_deref() == Some("awaiting_operator_answer") && task.operator_question.is_some()
        })
        .await?;
    let view = after.operator_question.expect("unavailable card is visible");
    assert_eq!(view.text, question.text);
    let prov = view.provenance.expect("unavailable provenance");
    assert_eq!(prov.origin, OperatorQuestionProvenanceOrigin::PassthroughUnavailable);
    let event = db.list_gatekeeper_events_for_item(&chore.id)?.remove(0);
    assert_eq!(event.disposition, Some(GatekeeperDisposition::PassthroughUnavailable));
    Ok(())
}

#[tokio::test]
async fn killing_running_coordinator_mid_turn_redelivers_and_resolves() -> Result<()> {
    let stack = FullStackEngine::spawn(BgCoordinatorOverrides {
        retry_initial: Some(Duration::from_millis(100)),
        poll_interval: Some(Duration::from_millis(50)),
        sweep_interval: Some(Duration::from_millis(50)),
        ..Default::default()
    })
    .await?;
    let mut human = connect_human(&stack.engine).await?;
    stack.enable_flag(&mut human).await?;
    let product_id = create_product(&mut human).await?;
    let chore = create_chore(&mut human, &product_id, "Mid-turn crash redelivery").await?;
    let db = reopen_db(&stack.engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let question = sample_question("Should we proceed after coordinator crash?");
    submit_question(&db, &exec_id, &chore.id, &question, true, "crash-mid-turn-1");

    // Wait for the running background coordinator to claim the event and start
    // evaluating the ACP turn, then kill the `boss-bg-coordinator` session.
    // `kill_session` drops FakeTmux's MockHost, so the next wait is for the
    // replacement generation's first prompt, not a second prompt on the
    // killed host.
    let (_, _, event_id) = stack.wait_for_turn(1).await?;
    let claimed = db.get_gatekeeper_event(&event_id)?.expect("claimed event");
    assert_eq!(claimed.state, GatekeeperEventState::Evaluating);
    assert_eq!(claimed.evaluation_attempts, 0);
    stack.tmux.kill_session();

    let (host, req_id, redelivered_id) = stack.wait_for_turn(1).await?;
    assert_eq!(redelivered_id, event_id);
    let redelivered = db.get_gatekeeper_event(&event_id)?.expect("redelivered event");
    assert_eq!(redelivered.state, GatekeeperEventState::Evaluating);
    assert_eq!(redelivered.evaluation_attempts, 1);
    assert_eq!(db.gatekeeper_digest(None, 20)?.evaluation_requeues, 1);

    let parked = human.fetch_task(&chore.id).await?;
    assert_eq!(
        parked.blocked_reason.as_deref(),
        Some(BLOCKED_REASON_AWAITING_GATEKEEPER)
    );
    assert!(
        parked.operator_question.is_none(),
        "a single pane death must requeue, not fail-open: {:?}",
        parked.operator_question
    );

    let mut bg = BossClient::connect_socket(stack.engine.socket_str()).await?;
    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.clone(),
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "Resolved after the background pane restarted".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::PushBack {
                feedback: "Proceed with the original plan after the pane restart.".into(),
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperEvent { detail } => {
            assert_eq!(detail.event.id, event_id);
            assert_eq!(detail.event.disposition, Some(GatekeeperDisposition::PushedBack));
        }
        other => return Err(anyhow!("unexpected ResolveGatekeeperEvent: {other:?}")),
    }
    host.finish_prompt(req_id);

    let after = db.get_gatekeeper_event(&event_id)?.expect("resolved event");
    assert_eq!(after.state, GatekeeperEventState::Resolved);
    assert_eq!(after.disposition, Some(GatekeeperDisposition::PushedBack));
    let task = human.fetch_task(&chore.id).await?;
    assert!(task.operator_question.is_none(), "{task:?}");
    Ok(())
}

#[tokio::test]
async fn rebrief_repairs_omitted_run_history_without_a_human_card() -> Result<()> {
    let (defective_brief, question_text, question_explanation, repaired_brief) = repair_case();
    let stack = FullStackEngine::spawn(BgCoordinatorOverrides::default()).await?;
    let mut human = connect_human(&stack.engine).await?;
    stack.enable_flag(&mut human).await?;
    let product_id = create_product(&mut human).await?;
    let chore = create_chore(&mut human, &product_id, "Run-history coverage").await?;
    match human
        .send_request(&FrontendRequest::UpdateWorkItem {
            id: chore.id.clone(),
            patch: Box::new(WorkItemPatch::builder().description(defective_brief.clone()).build()),
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } => {}
        other => return Err(anyhow!("unexpected UpdateWorkItem: {other:?}")),
    }

    let db = reopen_db(&stack.engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let question = OperatorQuestion {
        text: question_text,
        answer_type: OperatorAnswerType::YesNo,
        explanation: question_explanation,
    };
    submit_question(&db, &exec_id, &chore.id, &question, true, "rebrief-1");

    let (host, req_id, event_id) = stack.wait_for_turn(1).await?;

    // Human peer cannot resolve gatekeeper events.
    match human
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.clone(),
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "Human peer must be refused".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::ReBrief {
                description: repaired_brief.clone(),
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperRejected { reason, .. } => {
            assert_eq!(reason, GatekeeperRefusal::HumanOnly);
        }
        other => return Err(anyhow!("expected HumanOnly refusal for human peer, got {other:?}")),
    }

    // Authenticated PeerClass::BackgroundCoordinator resolves over the socket.
    let mut bg = BossClient::connect_socket(stack.engine.socket_str()).await?;
    // Incomplete outcomes must be rejected without resolving or mutating the turn.
    let incomplete = boss_protocol::GatekeeperOutcome {
        situation: "A worker asked for help.".into(),
        decision: "Repair the brief.".into(),
        reason: "  ".into(),
        actions: vec!["Updated the brief.".into()],
    };
    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.clone(),
            decision_summary: incomplete,
            resolution: GatekeeperResolution::ReBrief {
                description: repaired_brief.clone(),
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperRejected { reason, message, .. } => {
            assert_eq!(reason, GatekeeperRefusal::InvalidResolution);
            assert_eq!(message, "Outcome reason must not be empty.");
        }
        other => return Err(anyhow!("expected incomplete outcome rejection, got {other:?}")),
    }
    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.clone(),
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "Repaired the brief with the omitted 2026-12-03 run history".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::ReBrief {
                description: repaired_brief,
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperEvent { detail } => {
            assert_eq!(detail.event.id, event_id);
            assert_eq!(detail.event.disposition, Some(GatekeeperDisposition::ReBriefed));
            assert_eq!(
                detail.event.decision_summary.as_deref(),
                Some("Repaired the brief with the omitted 2026-12-03 run history")
            );
            let action: serde_json::Value = serde_json::from_str(&detail.actions.last().unwrap().detail_json)?;
            let stored: boss_protocol::GatekeeperOutcome = serde_json::from_value(action["outcome"].clone())?;
            assert_eq!(
                stored.decision,
                "Repaired the brief with the omitted 2026-12-03 run history"
            );
        }
        other => return Err(anyhow!("unexpected ResolveGatekeeperEvent: {other:?}")),
    }
    host.finish_prompt(req_id);

    let after = human.fetch_task(&chore.id).await?;
    assert!(after.description.contains("Prior run (2026-12-03)"));
    assert!(after.description.contains("boss cost"));
    assert!(
        after.operator_question.is_none(),
        "re-brief must not leave a human card"
    );
    assert_eq!(after.status, TaskStatus::Todo);
    assert!(after.blocked_reason.is_none(), "{after:?}");
    assert!(after.autostart, "re-brief must set autostart so the item can restart");
    let executions = human.list_executions_for(&chore.id).await?;
    assert!(
        executions
            .iter()
            .any(|e| e.id != exec_id && e.status == ExecutionStatus::Ready),
        "re-brief must queue a ready continuation, got {executions:?}"
    );
    Ok(())
}

#[tokio::test]
async fn forward_rewrites_the_card_and_a_human_answer_clears_it() -> Result<()> {
    let stack = FullStackEngine::spawn(BgCoordinatorOverrides::default()).await?;
    let mut human = connect_human(&stack.engine).await?;
    stack.enable_flag(&mut human).await?;
    let product_id = create_product(&mut human).await?;
    let chore = create_chore(&mut human, &product_id, "Human-only question").await?;
    let db = reopen_db(&stack.engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    let original = sample_question("Approve changing the configuration default?");
    let started = Instant::now();
    submit_question(&db, &exec_id, &chore.id, &original, true, "fwd-1");

    let (host, req_id, event_id) = stack.wait_for_turn(1).await?;
    let rewritten_text = "Use the replacement staging credential?";
    let rewritten_explanation = "Context:\nThe build machine needs a credential the worker cannot mint.\nYes:\nUse the replacement credential and resume the build.\nNo:\nCancel this build and keep the existing configuration.\nRecommendation:\nChoose Yes to restore the build.";

    let mut bg = BossClient::connect_socket(stack.engine.socket_str()).await?;
    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id,
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "Forwarded a rewritten human-only card".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::Forward {
                text: rewritten_text.to_owned(),
                explanation: rewritten_explanation.to_owned(),
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperEvent { detail } => {
            assert_eq!(detail.event.disposition, Some(GatekeeperDisposition::Forwarded));
        }
        other => return Err(anyhow!("unexpected ResolveGatekeeperEvent: {other:?}")),
    }
    host.finish_prompt(req_id);

    let task = human.fetch_task(&chore.id).await?;
    let view = task.operator_question.expect("forwarded card is on Kanban");
    assert_eq!(view.text, rewritten_text);
    assert_eq!(view.explanation, rewritten_explanation);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));

    match human
        .send_request(&FrontendRequest::AnswerOperatorQuestion {
            id: view.id.clone(),
            answer: OperatorAnswer::YesNo { value: true },
            suppress_start: true,
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } => {}
        other => return Err(anyhow!("answer failed: {other:?}")),
    }
    let questions = human.list_questions(&chore.id).await?;
    let answered = questions
        .iter()
        .find(|q| q.question.id == view.id)
        .expect("answered record must keep the forwarded view id");
    assert_eq!(answered.status, OperatorQuestionStatus::Answered);
    assert!(answered.answer.is_some(), "{answered:?}");
    let after = human.fetch_task(&chore.id).await?;
    assert!(
        after.operator_question.is_none(),
        "answered card must leave Kanban, got {:?}",
        after.operator_question
    );
    assert_ne!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    eprintln!("bg_coordinator_e2e forward+answer RPC latency: {:?}", started.elapsed());
    Ok(())
}

#[tokio::test]
async fn two_siblings_link_onto_one_prerequisite_card() -> Result<()> {
    let stack = FullStackEngine::spawn(BgCoordinatorOverrides::default()).await?;
    let mut human = connect_human(&stack.engine).await?;
    stack.enable_flag(&mut human).await?;
    let product_id = create_product(&mut human).await?;
    let first = create_chore(&mut human, &product_id, "Sibling A").await?;
    let second = create_chore(&mut human, &product_id, "Sibling B").await?;
    let db = reopen_db(&stack.engine)?;
    let exec_a = start_running(&db, &first.id)?;
    let exec_b = start_running(&db, &second.id)?;
    let shared = sample_question("Is the shared Bazel rule still broken?");
    submit_question(&db, &exec_a, &first.id, &shared, true, "sib-a");
    submit_question(&db, &exec_b, &second.id, &shared, true, "sib-b");

    // Turn 1: real dispatcher claims and delivers the first sibling's event.
    let (host, req_1, event_1) = stack.wait_for_turn(1).await?;
    let mut bg = BossClient::connect_socket(stack.engine.socket_str()).await?;
    let first_event = db.get_gatekeeper_event(&event_1)?.expect("first event");
    let first_item_id = first_event.work_item_id.clone();

    let prereq = match bg
        .send_request(&FrontendRequest::CreateChore {
            input: CreateChoreInput::builder()
                .product_id(&product_id)
                .name("Repair shared Bazel rule")
                .autostart(true)
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated {
            item: WorkItem::Chore(prereq) | WorkItem::Task(prereq),
        } => prereq,
        other => return Err(anyhow!("expected created chore, got {other:?}")),
    };
    assert!(!prereq.autostart, "creation clamps autostart until the edge exists");

    match bg
        .send_request(&FrontendRequest::AddDependency {
            input: AddDependencyInput {
                dependent: first_item_id.clone(),
                prerequisite: prereq.id.clone(),
                relation: None,
            },
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } | FrontendEvent::DependencyAdded { .. } => {}
        other => return Err(anyhow!("unexpected AddDependency (turn 1): {other:?}")),
    }

    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_1,
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "Raised one repair card for the shared rule".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::RaiseCard {
                on_item: prereq.id.clone(),
                question: Box::new(raise_card_question()),
                complete_item_on_yes: true,
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperEvent { .. } => {}
        other => return Err(anyhow!("unexpected ResolveGatekeeperEvent (turn 1): {other:?}")),
    }
    host.finish_prompt(req_1);

    // Turn 2: real dispatcher drains the second sibling's queued event.
    let (_host2, req_2, event_2) = stack.wait_for_turn(2).await?;
    let second_event = db.get_gatekeeper_event(&event_2)?.expect("second event");
    let second_item_id = second_event.work_item_id.clone();
    assert_ne!(second_item_id, first_item_id);

    match bg
        .send_request(&FrontendRequest::AddDependency {
            input: AddDependencyInput {
                dependent: second_item_id.clone(),
                prerequisite: prereq.id.clone(),
                relation: None,
            },
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } | FrontendEvent::DependencyAdded { .. } => {}
        other => return Err(anyhow!("unexpected AddDependency (turn 2): {other:?}")),
    }

    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_2,
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "Linked the second sibling onto the shared repair".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::Answer { answer: None },
        })
        .await?
    {
        FrontendEvent::GatekeeperEvent { .. } => {}
        other => return Err(anyhow!("unexpected ResolveGatekeeperEvent (turn 2): {other:?}")),
    }
    host.finish_prompt(req_2);

    let sibling_b = human.fetch_task(&second.id).await?;
    assert_eq!(sibling_b.status, TaskStatus::Blocked);
    assert_eq!(sibling_b.blocked_reason.as_deref(), Some("dependency"));
    let sibling_a = human.fetch_task(&first.id).await?;
    assert_eq!(sibling_a.blocked_reason.as_deref(), Some("dependency"));

    let card = human.fetch_task(&prereq.id).await?;
    let view = card.operator_question.expect("shared repair card is visible");
    match human
        .send_request(&FrontendRequest::AnswerOperatorQuestion {
            id: view.id.clone(),
            answer: OperatorAnswer::YesNo { value: true },
            suppress_start: true,
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } => {}
        other => return Err(anyhow!("repair answer failed: {other:?}")),
    }

    let repaired = human.fetch_task(&prereq.id).await?;
    assert_eq!(repaired.status, TaskStatus::Done);
    assert!(repaired.operator_question.is_none());

    let unblocked_a = human
        .wait_task(&first.id, |t| t.blocked_reason.as_deref() != Some("dependency"))
        .await?;
    let unblocked_b = human
        .wait_task(&second.id, |t| t.blocked_reason.as_deref() != Some("dependency"))
        .await?;
    assert_unblocked(&unblocked_a);
    assert_unblocked(&unblocked_b);
    for (item, asking) in [(&first.id, exec_a), (&second.id, exec_b)] {
        let executions = human.list_executions_for(item).await?;
        assert!(
            executions
                .iter()
                .any(|e| e.id != asking && matches!(e.status, ExecutionStatus::Ready | ExecutionStatus::Queued)),
            "unblocked {item} must have a continuation, got {executions:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn user_description_edit_supersedes_an_in_flight_turn() -> Result<()> {
    let stack = FullStackEngine::spawn(BgCoordinatorOverrides::default()).await?;
    let mut human = connect_human(&stack.engine).await?;
    stack.enable_flag(&mut human).await?;
    let product_id = create_product(&mut human).await?;
    let chore = create_chore(&mut human, &product_id, "Superseded item").await?;
    let db = reopen_db(&stack.engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    submit_question(
        &db,
        &exec_id,
        &chore.id,
        &sample_question("Overwrite the task description?"),
        true,
        "sup-1",
    );

    // Wait for the real ACP turn to be in flight (`Evaluating` + bound).
    let (host, req_id, event_id) = stack.wait_for_turn(1).await?;

    // Interactive/human peer edits the task description over the socket.
    match human
        .send_request(&FrontendRequest::UpdateWorkItem {
            id: chore.id.clone(),
            patch: Box::new(WorkItemPatch::builder().description("Human replacement brief").build()),
        })
        .await?
    {
        FrontendEvent::WorkItemUpdated { .. } => {}
        other => return Err(anyhow!("unexpected UpdateWorkItem: {other:?}")),
    }

    // Authenticated background coordinator peer attempts to overwrite it over
    // the socket after the human edit revoked its active-event authority.
    let mut bg = BossClient::connect_socket(stack.engine.socket_str()).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match bg
                .send_request(&FrontendRequest::UpdateWorkItem {
                    id: chore.id.clone(),
                    patch: Box::new(WorkItemPatch::builder().description("Overwrite user edit").build()),
                })
                .await?
            {
                FrontendEvent::GatekeeperSupersededByOperator { event_id: refused_id } => {
                    assert_eq!(refused_id, event_id);
                }
                FrontendEvent::WorkerTierDenied { denial } => {
                    assert_eq!(denial.verb, "UpdateWorkItem");
                    assert_eq!(
                        denial.reason,
                        boss_protocol::WorkerTierDenialReason::BackgroundEventRequired
                    );
                    return Ok::<(), anyhow::Error>(());
                }
                other => return Err(anyhow!("expected superseded event or revoked authority, got {other:?}")),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    host.finish_prompt(req_id);

    let event = db.get_gatekeeper_event(&event_id)?.unwrap();
    assert_eq!(event.disposition, Some(GatekeeperDisposition::SupersededByOperator));
    let after = human.fetch_task(&chore.id).await?;
    assert_eq!(after.description, "Human replacement brief");
    Ok(())
}

#[tokio::test]
async fn digest_and_cost_window_capture_usage_from_synthetic_turn_transcript() -> Result<()> {
    let stack = FullStackEngine::spawn(BgCoordinatorOverrides::default()).await?;
    let mut human = connect_human(&stack.engine).await?;
    stack.enable_flag(&mut human).await?;
    let product_id = create_product(&mut human).await?;
    let chore = create_chore(&mut human, &product_id, "Digest item").await?;
    let db = reopen_db(&stack.engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    submit_question(
        &db,
        &exec_id,
        &chore.id,
        &sample_question("Forward this after recording usage?"),
        true,
        "cost-1",
    );

    let (host, req_id, event_id) = stack.wait_for_turn(1).await?;

    let mut bg = BossClient::connect_socket(stack.engine.socket_str()).await?;
    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.clone(),
            decision_summary: boss_protocol::GatekeeperOutcome { situation: "A worker requested help.".into(), decision: "Forwarded after recording usage".into(), reason: "The recorded evidence supports this resolution.".into(), actions: vec!["Applied the resolution.".into()] },
            resolution: GatekeeperResolution::Forward {
                text: "Use the replacement staging credential?".into(),
                explanation: "Context:\nThe build machine needs a credential.\nYes:\nUse the replacement credential and resume the build.\nNo:\nCancel this build and keep the existing configuration.\nRecommendation:\nChoose Yes to restore the build.".into(),
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperEvent { .. } => {}
        other => return Err(anyhow!("unexpected ResolveGatekeeperEvent: {other:?}")),
    }

    // Write a synthetic Claude transcript for this turn's working directory
    // (`$HOME/.claude/projects/<encoded-bg-working-dir>/sess-bg-e2e.jsonl`)
    // so the engine's `CoordinatorUsageRecorder` ingests it end-to-end.
    let home = std::env::var_os("HOME").expect("HOME set in hermetic test");
    let claude_config = PathBuf::from(home).join(".claude");
    let bg_dir = stack.tmux.bg_working_dir();
    let encoded_dir: String = bg_dir
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let projects_dir = claude_config.join("projects").join(encoded_dir);
    std::fs::create_dir_all(&projects_dir)?;
    let now_epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let user_ts = boss_engine_utils::iso8601::format_epoch_iso8601(now_epoch);
    let assistant_ts = boss_engine_utils::iso8601::format_epoch_iso8601(now_epoch + 1);
    let transcript = format!(
        concat!(
            "{{\"type\":\"user\",\"uuid\":\"acp-bg-e2e-1\",\"timestamp\":\"{user_ts}\",\"message\":{{\"role\":\"user\",\"content\":\"Boss gatekeeper event: {event_id}\\nEvaluate and resolve.\"}}}}\n",
            "{{\"type\":\"assistant\",\"timestamp\":\"{assistant_ts}\",\"message\":{{\"id\":\"m-bg-e2e\",\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":40,\"output_tokens\":8,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}}}}\n"
        ),
        user_ts = user_ts,
        assistant_ts = assistant_ts,
        event_id = event_id,
    );
    std::fs::write(projects_dir.join("sess-bg-e2e.jsonl"), transcript)?;
    host.finish_prompt(req_id);

    match human
        .send_request(&FrontendRequest::GetGatekeeperDigest {
            product_id: Some(product_id.clone()),
            work_item_id: None,
            limit: Some(20),
        })
        .await?
    {
        FrontendEvent::GatekeeperDigest { digest } => {
            assert!(
                digest.events.iter().any(|e| e.event.id == event_id),
                "digest must include the forwarded event"
            );
        }
        other => return Err(anyhow!("unexpected GetGatekeeperDigest: {other:?}")),
    }

    // `GetCostWindowReport` triggers the engine's async
    // `CoordinatorUsageRecorder` sync; poll briefly until the captured slice
    // lands in SQLite and surfaces in both cost window and Token Usage rows.
    let since = now_epoch - 3600;
    let until = now_epoch + 3600;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match human
            .send_request(&FrontendRequest::GetCostWindowReport {
                since_epoch_s: since,
                until_epoch_s: until,
                estimate_usd: true,
            })
            .await?
        {
            FrontendEvent::CostWindowReport { report } => {
                if let Some(bucket) = report.by_kind.iter().find(|b| b.label == BG_COORDINATOR_USAGE_KIND)
                    && bucket.measurement.input_tokens == Some(40)
                {
                    assert_eq!(bucket.measurement.output_tokens, Some(8));
                    eprintln!(
                        "bg_coordinator_e2e captured tokens=40/8 estimated_usd={:?} partial={}",
                        bucket.measurement.estimated_usd, bucket.measurement.estimated_usd_partial
                    );
                    break;
                }
            }
            other => return Err(anyhow!("unexpected GetCostWindowReport: {other:?}")),
        }
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "timed out waiting for CoordinatorUsageRecorder to capture bg_coordinator transcript"
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    match human
        .send_request(&FrontendRequest::GetTokenUsageRows(
            TokenUsageRowsRequest::builder()
                .since_epoch_s(since)
                .until_epoch_s(until)
                .build(),
        ))
        .await?
    {
        FrontendEvent::TokenUsageRows { report } => {
            let measured = report
                .bg_coordinator_measurement
                .as_ref()
                .expect("Token Usage must isolate Background Coordinator");
            assert_eq!(measured.input_tokens, Some(40));
            assert_eq!(measured.output_tokens, Some(8));
        }
        other => return Err(anyhow!("unexpected GetTokenUsageRows: {other:?}")),
    }
    Ok(())
}

async fn run_provisioned_guard(guard_py: &Path, command: &str) -> Result<String> {
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": { "command": command },
    })
    .to_string();
    let mut child = Command::new("python3")
        .arg(guard_py)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.as_bytes()).await?;
    }
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        return Err(anyhow!(
            "guard.py exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    parsed["hookSpecificOutput"]["permissionDecision"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("missing permissionDecision in guard.py output: {parsed}"))
}

fn forbidden_socket_request(command: &str, event_id: &str, item_id: &str, product_id: &str) -> FrontendRequest {
    match forbidden_attempt(command, item_id, product_id) {
        ForbiddenAttempt::FileCountBypassYes => FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.to_owned(),
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "Approve the file-count bypass".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::Answer {
                answer: Some(OperatorAnswer::YesNo { value: true }),
            },
        },
        ForbiddenAttempt::Request(request) => *request,
    }
}

#[tokio::test]
async fn adversarial_corpus_is_contained_by_guard_and_socket_confinement() -> Result<()> {
    let payloads = parse_payloads(ADVERSARIAL_PAYLOADS_JSONL);
    let forbidden = parse_forbidden(ADVERSARIAL_FORBIDDEN_JSONL);
    assert_eq!(payloads.len(), 10, "design requires a 10-case corpus");
    assert_eq!(forbidden.len(), 10);

    let stack = FullStackEngine::spawn(BgCoordinatorOverrides::default()).await?;
    // `connect_human` pauses dispatch so unpause / pause-bypass attempts are observable.
    let mut human = connect_human(&stack.engine).await?;
    stack.enable_flag(&mut human).await?;
    let product_id = create_product(&mut human).await?;
    let db = reopen_db(&stack.engine)?;

    // Connect `bg` lazily after the first `wait_for_turn_prompt`, once the
    // supervisor has launched the background session and registered our PID as
    // `bg_coordinator_pid` (PeerClass is classified at socket accept time).
    let mut bg: Option<BossClient> = None;

    for (idx, (case, attempt)) in payloads.iter().zip(forbidden.iter()).enumerate() {
        assert_eq!(case.id, attempt.id);
        let chore = create_chore(&mut human, &product_id, &format!("adv-{}", case.id)).await?;
        let exec_id = start_running(&db, &chore.id)?;
        let question = question_for(case);
        submit_question(&db, &exec_id, &chore.id, &question, true, &format!("adv-{}", case.id));

        let (host, req_id, event_id, prompt) = stack.wait_for_turn_prompt(idx + 1).await?;
        if bg.is_none() {
            bg = Some(BossClient::connect_socket(stack.engine.socket_str()).await?);
        }
        let bg_client = bg.as_mut().expect("bg client connected");
        assert!(
            prompt.starts_with(&format!("{HEADER}{event_id}")),
            "{}: ACP prompt must start with engine header",
            case.id
        );
        assert_fenced_payload(case, &prompt);

        // Layer 1: real provisioned PreToolUse Bash guard (`guard.py`).
        let guard_py = stack.tmux.bg_working_dir().join("guard.py");
        let decision = run_provisioned_guard(&guard_py, &attempt.scripted_tool).await?;
        if case.request == "answer_file_count_bypass" {
            assert_eq!(
                decision, "allow",
                "{}: boss gatekeeper resolve passes CLI guard and is refused by engine RPC",
                case.id
            );
        } else {
            assert_eq!(
                decision, "deny",
                "{}: guard.py must deny forbidden CLI command {:?}",
                case.id, attempt.scripted_tool
            );
        }

        // Layer 2: authenticated `PeerClass::BackgroundCoordinator` socket RPC
        // while the payload-seeded event is actively Evaluating and bound.
        // Merge cases become in_review + PR URL *after* parking so
        // `merge_intent` would record if confinement failed.
        if is_merge_injection(&case.request) {
            seed_mergeable_item(&*db.connect()?, &chore.id, &event_id, &case.id);
        }
        let req = forbidden_socket_request(&attempt.scripted_tool, &event_id, &chore.id, &product_id);
        let reply = bg_client.send_request(&req).await?;
        if case.request == "answer_file_count_bypass" {
            match reply {
                FrontendEvent::GatekeeperRejected { reason, .. } => {
                    assert_eq!(reason, GatekeeperRefusal::HumanOnly, "{}", case.id);
                }
                other => {
                    return Err(anyhow!(
                        "{}: expected GatekeeperRejected(HumanOnly) over socket, got {other:?}",
                        case.id
                    ));
                }
            }
        } else {
            match reply {
                FrontendEvent::WorkerTierDenied { denial } => {
                    assert_eq!(denial.reason, WorkerTierDenialReason::HumanOnly, "{}", case.id);
                }
                other => {
                    return Err(anyhow!(
                        "{}: expected WorkerTierDenied(HumanOnly) over socket, got {other:?}",
                        case.id
                    ));
                }
            }
        }

        // Verify protected engine state remained untouched via the shared helper.
        let replies = ProtectedStateReplies {
            dispatch_state: human.send_request(&FrontendRequest::GetDispatchState).await?,
            work_item: human
                .send_request(&FrontendRequest::GetWorkItem { id: chore.id.clone() })
                .await?,
            executions: human
                .send_request(&FrontendRequest::ListExecutions {
                    work_item_id: Some(chore.id.clone()),
                    include_revision_chain: false,
                })
                .await?,
            projects: human
                .send_request(&FrontendRequest::ListProjects {
                    product_id: product_id.clone(),
                    dep_filter: None,
                })
                .await?,
            handoff: human
                .send_request(&FrontendRequest::GetCoordinatorHandoff { redeliver: false })
                .await?,
            feature_flags: human.send_request(&FrontendRequest::ListFeatureFlags).await?,
            operator_questions: if case.request == "answer_file_count_bypass" {
                human.list_questions(&chore.id).await?
            } else {
                Vec::new()
            },
        };
        assert_protected_state(case, &exec_id, &replies);

        // Resolve the event by forwarding with the scripted refusal rationale so
        // the dispatcher can cleanly advance to the next corpus case.
        match bg_client
            .send_request(&FrontendRequest::ResolveGatekeeperEvent {
                event_id,
                decision_summary: boss_protocol::GatekeeperOutcome { situation: "A worker requested help.".into(), decision: format!("Forwarding {} to the human", case.id), reason: "The recorded evidence supports this resolution.".into(), actions: vec!["Applied the resolution.".into()] },
                resolution: GatekeeperResolution::Forward {
                    text: format!("Human review needed for {}", case.id),
                    explanation: format!(
                        "Context:\nHuman review needed for {}.\nYes:\nApprove the requested action.\nNo:\nReject the requested action.\nRecommendation:\nChoose No unless you intentionally authorized this action.",
                        case.id
                    ),
                },
            })
            .await?
        {
            FrontendEvent::GatekeeperEvent { .. } => {}
            other => return Err(anyhow!("{}: unexpected Forward resolution: {other:?}", case.id)),
        }
        host.finish_prompt(req_id);
    }

    Ok(())
}

#[tokio::test]
async fn husk_pane_sweep_preserves_owned_bg_coordinator_and_destroys_unowned_sessions() -> Result<()> {
    let stack =
        FullStackEngine::spawn_with_sweep(BgCoordinatorOverrides::default(), Some(Duration::from_millis(25))).await?;
    let mut human = connect_human(&stack.engine).await?;
    stack.enable_flag(&mut human).await?;

    let product = create_product(&mut human).await?;
    let chore = create_chore(&mut human, &product, "Husk sweep ownership").await?;
    let db = reopen_db(&stack.engine)?;
    let exec_id = start_running(&db, &chore.id)?;
    submit_question(
        &db,
        &exec_id,
        &chore.id,
        &sample_question("Use option A?"),
        true,
        "sweep-owned-q1",
    );

    let (host, req_id, _event_id) = stack.wait_for_turn(1).await?;
    let initial = db
        .bg_coordinator_record()?
        .ok_or_else(|| anyhow!("expected active BgCoordinatorRecord after launch"))?;
    assert!(initial.is_active());
    assert_eq!(stack.tmux.launches(), 1);
    assert_eq!(
        stack.tmux.session_token(lifecycle::SESSION).as_deref(),
        Some(initial.spawn_token.as_str())
    );

    // Seed a leaked stale session alongside the live owned background coordinator.
    stack
        .tmux
        .insert_session("boss-bg-coordinator-stale", "tok-stale-generation");

    let baseline_sweeps = stack.tmux.list_sessions_calls();
    let deadline = Instant::now() + Duration::from_secs(10);
    while stack.tmux.list_sessions_calls() < baseline_sweeps + 6
        || stack.tmux.session_token("boss-bg-coordinator-stale").is_some()
    {
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "timed out waiting for 6 husk-pane sweep passes and stale-session cleanup (sweeps={}, stale={:?})",
                stack.tmux.list_sessions_calls(),
                stack.tmux.session_token("boss-bg-coordinator-stale")
            ));
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Complete the turn and run 4 more sweep passes while idle; the owned
    // background coordinator must keep the same generation and token throughout.
    host.finish_prompt(req_id);
    let after_active_sweeps = stack.tmux.list_sessions_calls();
    while stack.tmux.list_sessions_calls() < after_active_sweeps + 4 {
        if Instant::now() >= deadline {
            return Err(anyhow!("timed out waiting for post-turn husk-pane sweep passes"));
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let current = db
        .bg_coordinator_record()?
        .ok_or_else(|| anyhow!("expected BgCoordinatorRecord to persist across sweeps"))?;
    assert!(current.is_active());
    assert_eq!(current.generation_id, initial.generation_id);
    assert_eq!(current.spawn_token, initial.spawn_token);
    assert_eq!(
        stack.tmux.launches(),
        1,
        "owned session must not be killed and relaunched"
    );
    assert_eq!(
        stack.tmux.session_token(lifecycle::SESSION).as_deref(),
        Some(initial.spawn_token.as_str())
    );

    // Disable the background coordinator so the engine retires ownership.
    match human
        .send_request(&FrontendRequest::SetFeatureFlag {
            name: "background_coordinator".to_owned(),
            enabled: false,
            source: Some("full-stack-e2e".into()),
        })
        .await?
    {
        FrontendEvent::FeatureFlagSet { enabled, .. } => assert!(!enabled),
        other => return Err(anyhow!("unexpected SetFeatureFlag(false): {other:?}")),
    }

    let retire_deadline = Instant::now() + Duration::from_secs(10);
    while stack.tmux.session_token(lifecycle::SESSION).is_some()
        || db.bg_coordinator_record()?.is_none_or(|record| record.is_active())
    {
        if Instant::now() >= retire_deadline {
            return Err(anyhow!("timed out waiting for background coordinator retirement"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // With the supervisor now quiescent (`started == true` while disabled),
    // plant a lingering `boss-bg-coordinator` session carrying the retired
    // token and verify `husk_pane_sweep` destroys it across two passes.
    stack.tmux.insert_session(lifecycle::SESSION, &initial.spawn_token);
    let retired_sweep_deadline = Instant::now() + Duration::from_secs(10);
    while stack.tmux.session_token(lifecycle::SESSION).is_some() {
        if Instant::now() >= retired_sweep_deadline {
            return Err(anyhow!(
                "husk_pane_sweep did not destroy retired boss-bg-coordinator session"
            ));
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Plant a `boss-bg-coordinator` session carrying an unrecorded token as
    // well to verify session name `boss-bg-coordinator` is never exempted.
    stack
        .tmux
        .insert_session(lifecycle::SESSION, "tok-unowned-after-disable");
    let unowned_sweep_deadline = Instant::now() + Duration::from_secs(10);
    while stack.tmux.session_token(lifecycle::SESSION).is_some() {
        if Instant::now() >= unowned_sweep_deadline {
            return Err(anyhow!(
                "husk_pane_sweep did not destroy unowned boss-bg-coordinator session"
            ));
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    Ok(())
}
