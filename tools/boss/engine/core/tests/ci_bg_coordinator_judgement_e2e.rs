//! Isolated-engine acceptance tests for background-coordinator CI judgements:
//! - Trigger (`ci_ambiguous_classification`): ambiguous Buildkite failures
//!   classified as `infrastructure` / `code` / `unclear`, with Buildkite retry,
//!   `gatekeeper_actions` audit, CI popover display summary, and single-action
//!   RPC confinement.
//! - Trigger (`ci_fair_test_judgement`): refunding a prior budget-consuming
//!   CI-fix attempt whose follow-up build failed unclearly.
//! - Trigger (`ci_exhausted_budget`): granting at most one extra attempt per
//!   PR with a seeded coordinator diagnosis focus line, staying exhausted once
//!   that extra attempt is spent, while preserving manual `RetryCiRemediation`.
//! - Unavailable and timeout fallbacks (always deterministic, never `"pass"`),
//!   plus feature-flag default-off and runtime toggle-off behaviour.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use boss_client::BossClient;
use boss_engine::app::{BgCoordinatorOverrides, ServeOverrides};
use boss_engine::bg_coordinator::{dispatcher::prompt_event_id, environment, lifecycle};
use boss_engine::coordinator_tmux::chat_backend::{ChatLaunchContext, ChatPreflightProbe, ChatPreflightResult};
use boss_engine::merge_poller::ci_log_reader::{
    BuildkiteBuild, BuildkiteJob, CiLogReader, JobOutcome, JobRetry, RecentJobRun,
};
use boss_engine::merge_poller::ci_watch::{PrDiffSummaryFetcher, SharedCiLogReaderFactory};
use boss_engine::merge_poller::{
    CiProvider, MergeProbe, OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState,
    PrReviewState, RequiredCheckFailure,
};
use boss_engine::work::gatekeeper_guard::GatekeeperBinding;
use boss_engine::work::{CiRemediationInsertInput, WorkDb};
use boss_engine_coordinator_chat::GenerationStore;
use boss_engine_coordinator_chat_mock_host::MockHost;
use boss_protocol::{
    CiCoordinatorClassification, CiPrDiffSummary, CreateChoreInput, CreateProductInput, FrontendEvent,
    FrontendEventEnvelope, FrontendRequest, FrontendRequestEnvelope, GatekeeperActionKind, GatekeeperDisposition,
    GatekeeperRefusal, GatekeeperResolution, GatekeeperTriggerKind, Task, TaskKind, TaskStatus, WorkItem,
    WorkItemPatch,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::Notify;

mod common;
use common::{TestEngine, TestEngineOptions};

const CI_JUDGEMENT_FLAG: &str = "ci_bg_coordinator_judgement";

/// Reparented socket peer classified as `PeerClass::Other` (human/interactive)
/// while the test process itself holds `bg_coordinator_pid`.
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
}

struct HealthyPreflight;

#[async_trait]
impl ChatPreflightProbe for HealthyPreflight {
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

struct FailingPreflight;

#[async_trait]
impl ChatPreflightProbe for FailingPreflight {
    async fn check(&self, _: Option<&[String]>) -> Result<ChatPreflightResult> {
        Err(anyhow!("claude binary unavailable on host"))
    }
}

struct FakeTmux {
    db_path: Mutex<Option<PathBuf>>,
    host: Mutex<Option<Arc<MockHost>>>,
    token: Mutex<Option<String>>,
    launched: Notify,
}

impl FakeTmux {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            db_path: Mutex::new(None),
            host: Mutex::new(None),
            token: Mutex::new(None),
            launched: Notify::new(),
        })
    }

    fn set_db_path(&self, path: PathBuf) {
        *self.db_path.lock().unwrap() = Some(path);
    }

    async fn wait_for_host(&self) -> Arc<MockHost> {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let notified = self.launched.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(host) = self.host.lock().unwrap().clone() {
                    return host;
                }
                notified.await;
            }
        })
        .await
        .expect("background coordinator MockHost did not launch")
    }
}

#[async_trait]
impl boss_tmux::CommandRunner for FakeTmux {
    async fn run(
        &self,
        _: &Path,
        args: &[std::ffi::OsString],
        _: Option<&Path>,
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        let args: Vec<_> = args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        let stdout = match args.get(2).map(String::as_str) {
            Some("show-environment") => match self.token.lock().unwrap().as_ref() {
                Some(t) => format!("BOSS_SPAWN_TOKEN={t}\n"),
                None => {
                    return Ok(boss_tmux::CommandOutput {
                        success: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: format!("can't find session: {}", lifecycle::SESSION),
                    });
                }
            },
            Some("display-message") => match args.last().map(String::as_str) {
                Some("#{pane_pid}") => std::process::id().to_string(),
                Some("#{pane_id}") => "%1".into(),
                _ => "0".into(),
            },
            Some("new-session") => {
                let dir_pos = args.iter().position(|a| a == "-c").expect("tmux -c working dir");
                let bg_dir = PathBuf::from(&args[dir_pos + 1]);
                let paths = environment::Paths::under(bg_dir.parent().expect("bg_dir parent"));
                let db_path = self.db_path.lock().unwrap().clone().expect("db_path configured");
                let db = WorkDb::open(db_path).expect("open db in FakeTmux");
                let record = db.bg_coordinator_record().unwrap().expect("bg_coordinator record");
                let generation = GenerationStore::new(paths.generations.clone())
                    .open(&record.generation_id)
                    .expect("open generation");
                let mock = Arc::new(MockHost::start(
                    paths.host_socket.parent().expect("host_socket parent"),
                    generation.wire_path(),
                    vec![],
                    false,
                ));
                *self.token.lock().unwrap() = Some(record.spawn_token);
                *self.host.lock().unwrap() = Some(mock);
                self.launched.notify_waiters();
                String::new()
            }
            Some("if-shell") => {
                self.host.lock().unwrap().take();
                self.token.lock().unwrap().take();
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

#[derive(Default)]
struct DynamicMergeProbeState {
    by_url: HashMap<String, (String, OpenPrCiStatus)>,
}

#[derive(Clone, Default)]
struct DynamicMergeProbe {
    state: Arc<Mutex<DynamicMergeProbeState>>,
}

impl DynamicMergeProbe {
    fn set_failing(&self, pr_url: &str, head_sha: &str, check_name: &str, target_url: &str, job_id: &str) {
        self.state.lock().unwrap().by_url.insert(
            pr_url.to_owned(),
            (
                head_sha.to_owned(),
                OpenPrCiStatus::Failing {
                    failures: vec![
                        RequiredCheckFailure::builder()
                            .name(check_name)
                            .conclusion("FAILURE")
                            .target_url(target_url)
                            .provider(CiProvider::Buildkite)
                            .provider_job_id(job_id)
                            .job_key("bazel-build-test")
                            .build(),
                    ],
                },
            ),
        );
    }
}

#[async_trait]
impl MergeProbe for DynamicMergeProbe {
    async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        let entry = self.state.lock().unwrap().by_url.get(pr_url).cloned();
        let (head_sha, ci) = entry.unwrap_or_else(|| ("sha-green".to_owned(), OpenPrCiStatus::Clean));
        Ok(PrLifecycleProbe::builder()
            .url(pr_url.to_owned())
            .state(PrLifecycleState::Open(OpenPrStatus {
                mergeability: OpenPrMergeability::Clean,
                ci,
            }))
            .head_ref_oid(head_sha)
            .head_ref_name("feature/ci-judgement".to_owned())
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build())
    }
}

#[derive(Default)]
struct StubBuildkiteState {
    builds_by_url: HashMap<String, BuildkiteBuild>,
    logs_by_job: HashMap<String, String>,
    history: Vec<RecentJobRun>,
    retried_jobs: Vec<String>,
}

struct StubBuildkiteReader {
    url: String,
    state: Arc<Mutex<StubBuildkiteState>>,
}

#[async_trait]
impl CiLogReader for StubBuildkiteReader {
    async fn read_log_tail(&self, job_id: &str, _n_lines: usize) -> Result<String> {
        self.state
            .lock()
            .unwrap()
            .logs_by_job
            .get(job_id)
            .cloned()
            .ok_or_else(|| anyhow!("no stub log for {job_id}"))
    }

    async fn read_log_full(&self, job_id: &str) -> Result<String> {
        self.read_log_tail(job_id, 5000).await
    }

    async fn read_build_record(&self) -> Result<Option<BuildkiteBuild>> {
        let base = self.url.split('#').next().unwrap_or(&self.url);
        Ok(self.state.lock().unwrap().builds_by_url.get(base).cloned())
    }

    async fn read_host(&self, job_id: &str) -> Result<(Option<String>, Option<String>)> {
        let guard = self.state.lock().unwrap();
        let host = guard
            .builds_by_url
            .values()
            .flat_map(|b| b.jobs.iter())
            .find(|j| j.id == job_id)
            .and_then(|j| j.agent_name.clone());
        Ok((host, None))
    }

    async fn read_recent_job_history(
        &self,
        _step_key: Option<&str>,
        _job_name: Option<&str>,
    ) -> Result<Vec<RecentJobRun>> {
        Ok(self.state.lock().unwrap().history.clone())
    }

    async fn retry_job(&self, job_id: &str) -> Result<String> {
        let mut guard = self.state.lock().unwrap();
        guard.retried_jobs.push(job_id.to_owned());
        Ok(format!(
            "https://buildkite.com/spinyfin/mono/builds/900#{job_id}-retried"
        ))
    }

    async fn retrigger(&self, id: &str) -> Result<String> {
        Ok(id.to_owned())
    }

    fn worker_cli_invocation_hint(&self, job_id: &str) -> String {
        format!("bk job log {job_id}")
    }
}

struct CiTestRig {
    engine: TestEngine,
    tmux: Arc<FakeTmux>,
    probe: DynamicMergeProbe,
    bk: Arc<Mutex<StubBuildkiteState>>,
}

impl CiTestRig {
    async fn spawn(bg_overrides: BgCoordinatorOverrides, preflight_ok: bool) -> Result<Self> {
        let fake_tmux = FakeTmux::new();
        let tmux = boss_tmux::Tmux::with_runner_and_socket(
            PathBuf::from("/fake/tmux"),
            fake_tmux.clone(),
            PathBuf::from("/tmp/fake-tmux.sock"),
        )?;
        let preflight: Arc<dyn ChatPreflightProbe> = if preflight_ok {
            Arc::new(HealthyPreflight)
        } else {
            Arc::new(FailingPreflight)
        };
        let mut overrides = bg_overrides;
        overrides.chat = Some(ChatLaunchContext {
            preflight_override: Some(preflight),
            ..Default::default()
        });
        if overrides.poll_interval.is_none() {
            overrides.poll_interval = Some(Duration::from_millis(40));
        }
        if overrides.sweep_interval.is_none() {
            overrides.sweep_interval = Some(Duration::from_millis(60));
        }

        let probe = DynamicMergeProbe::default();
        let bk = Arc::new(Mutex::new(StubBuildkiteState {
            history: vec![
                RecentJobRun {
                    job_id: "j-main".into(),
                    build_number: "898".into(),
                    branch: "main".into(),
                    state: "passed".into(),
                    host: Some("mac-mini-2".into()),
                    web_url: Some("https://buildkite.com/spinyfin/mono/builds/898#j-main".into()),
                },
                RecentJobRun {
                    job_id: "j-other".into(),
                    build_number: "899".into(),
                    branch: "boss/other-pr".into(),
                    state: "failed".into(),
                    host: Some("rascal".into()),
                    web_url: Some("https://buildkite.com/spinyfin/mono/builds/899#j-other".into()),
                },
            ],
            ..Default::default()
        }));
        let bk_for_factory = bk.clone();
        let reader_factory: SharedCiLogReaderFactory = Arc::new(move |_, url| {
            Box::new(StubBuildkiteReader {
                url: url.to_owned(),
                state: bk_for_factory.clone(),
            })
        });
        let diff_fetcher: PrDiffSummaryFetcher = Arc::new(|_pr_url| {
            Box::pin(async {
                CiPrDiffSummary::builder()
                    .additions(18)
                    .deletions(4)
                    .changed_files_count(2)
                    .files(vec![
                        "tools/boss/engine/core/src/permissions.rs".to_owned(),
                        "tools/boss/engine/core/src/permissions_tests.rs".to_owned(),
                    ])
                    .status("ok")
                    .title("Tighten worker policy checks")
                    .build()
            })
        });

        let engine = TestEngine::spawn_with(TestEngineOptions {
            on_disk_db: true,
            serve_overrides: Some(ServeOverrides {
                merge_probe: Some(Arc::new(probe.clone())),
                merge_poll_probe: Some(Arc::new(probe.clone())),
                merge_poll_interval: Some(Duration::from_millis(80)),
                ci_log_reader_factory: Some(reader_factory),
                pr_diff_fetcher: Some(diff_fetcher),
                tmux: Some(tmux),
                bg_coordinator: Some(overrides),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?;
        fake_tmux.set_db_path(engine.db_path.clone());
        Ok(Self {
            engine,
            tmux: fake_tmux,
            probe,
            bk,
        })
    }

    fn db(&self) -> Result<WorkDb> {
        WorkDb::open(self.engine.db_path.clone())
    }

    fn seed_buildkite_job(&self, build_number: u64, job_id: &str, host: &str, exit_status: i64, log: &str) -> String {
        let web_url = format!("https://buildkite.com/spinyfin/mono/builds/{build_number}");
        let mut guard = self.bk.lock().unwrap();
        guard.builds_by_url.insert(
            web_url.clone(),
            BuildkiteBuild {
                commit: String::new(),
                number: build_number,
                branch: "feature/ci-judgement".into(),
                state: "failed".into(),
                web_url: web_url.clone(),
                jobs: vec![
                    BuildkiteJob::builder()
                        .id(job_id)
                        .name(":bazel: bazel-build-test")
                        .step_key("bazel-build-test")
                        .agent_name(host)
                        .outcome(JobOutcome {
                            state: "failed".into(),
                            exit_status: Some(exit_status),
                            signal_reason: None,
                        })
                        .retry(JobRetry {
                            superseded: false,
                            source_job_id: None,
                        })
                        .build(),
                ],
            },
        );
        guard.logs_by_job.insert(job_id.to_owned(), log.to_owned());
        format!("{web_url}#{job_id}")
    }

    async fn set_ci_flag(&self, human: &mut HumanPeer, enabled: bool) -> Result<()> {
        match human
            .send_request(&FrontendRequest::SetFeatureFlag {
                name: CI_JUDGEMENT_FLAG.to_owned(),
                enabled,
                source: Some("ci-bg-coordinator-e2e".into()),
            })
            .await?
        {
            FrontendEvent::FeatureFlagSet { enabled: actual, .. } => assert_eq!(actual, enabled),
            other => return Err(anyhow!("unexpected SetFeatureFlag: {other:?}")),
        }
        if enabled {
            let db = self.db()?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while db.get_metadata("bg_coordinator.available")?.as_deref() != Some("true") {
                if Instant::now() >= deadline {
                    return Err(anyhow!("background coordinator never became available"));
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }
        Ok(())
    }

    async fn wait_for_turn(&self, expected_count: usize) -> Result<(Arc<MockHost>, i64, String, String)> {
        let host = self.tmux.wait_for_host().await;
        let prompts = tokio::time::timeout(Duration::from_secs(20), host.wait_for_prompt_count(expected_count))
            .await
            .map_err(|_| anyhow!("timed out waiting for prompt #{expected_count}"))?;
        let (req_id, text) = prompts[expected_count - 1].clone();
        let event_id = prompt_event_id(&text)
            .ok_or_else(|| anyhow!("ACP prompt missing gatekeeper event header: {text}"))?
            .to_owned();
        Ok((host, req_id, event_id, text))
    }
}

async fn connect_paused_human(engine: &TestEngine) -> Result<HumanPeer> {
    let mut human = HumanPeer::connect(&engine.socket_path).await?;
    match human
        .send_request(&FrontendRequest::SetDispatchPaused {
            paused: true,
            reason: Some("ci judgement e2e".into()),
            scope: None,
        })
        .await?
    {
        FrontendEvent::DispatchStateResult { .. } => Ok(human),
        other => Err(anyhow!("unexpected SetDispatchPaused: {other:?}")),
    }
}

async fn seed_in_review_chore(
    human: &mut HumanPeer,
    db: &WorkDb,
    product_id: &str,
    name: &str,
    pr_url: &str,
    head_sha: &str,
) -> Result<Task> {
    let chore = match human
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
        } => t,
        other => return Err(anyhow!("unexpected CreateChore: {other:?}")),
    };
    db.update_task(
        &chore.id,
        WorkItemPatch::builder().pr_url(pr_url).status("in_review").build(),
        "engine",
    )?;
    db.connect()?.execute(
        "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
        rusqlite::params![chore.id, head_sha],
    )?;
    human.fetch_task(&chore.id).await
}

async fn create_product(human: &mut HumanPeer) -> Result<String> {
    match human
        .send_request(&FrontendRequest::CreateProduct {
            input: CreateProductInput::builder()
                .name("Mono")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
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

#[tokio::test]
async fn flag_off_and_runtime_toggle_off_fall_back_to_deterministic_behaviour() -> Result<()> {
    let rig = CiTestRig::spawn(BgCoordinatorOverrides::default(), true).await?;
    let mut human = connect_paused_human(&rig.engine).await?;
    let db = rig.db()?;

    // 1. Verify feature flag is registered in `ListFeatureFlags`, off by default.
    match human.send_request(&FrontendRequest::ListFeatureFlags).await? {
        FrontendEvent::FeatureFlagsList { flags, .. } => {
            let flag = flags
                .iter()
                .find(|f| f.name == CI_JUDGEMENT_FLAG)
                .expect("ci_bg_coordinator_judgement must be registered");
            assert!(!flag.default_enabled);
            assert!(!flag.enabled);
        }
        other => return Err(anyhow!("unexpected ListFeatureFlags: {other:?}")),
    }

    let product_id = create_product(&mut human).await?;

    // 2. With flag off, an ambiguous CI failure immediately dispatches a normal CI-fix revision
    //    without creating any gatekeeper event.
    let pr1 = "https://github.com/spinyfin/mono/pull/701";
    let job1_url = rig.seed_buildkite_job(
        701,
        "job-off-1",
        "rascal",
        1,
        "error sending request for url (https://static.crates.io/crates/foo): connection closed before message completed\nFAILED: Build did NOT complete successfully",
    );
    rig.probe
        .set_failing(pr1, "sha-off-1", "bazel-build-test", &job1_url, "job-off-1");
    let chore1 = seed_in_review_chore(&mut human, &db, &product_id, "Flag-off CI item", pr1, "sha-off-1").await?;

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if db.get_ci_attempts_used(&chore1.id)? == 1 {
            break;
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("flag-off PR never spawned normal CI-fix attempt"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        db.list_gatekeeper_events_for_item(&chore1.id)?.is_empty(),
        "flag-off path must not enqueue coordinator CI judgement events"
    );

    // 3. Enable flag at runtime, wait for an active CI judgement turn, then toggle the flag OFF at
    //    runtime and confirm the active event fails open (`passthrough_unavailable`) and falls back
    //    to normal CI-fix dispatch.
    rig.set_ci_flag(&mut human, true).await?;
    let pr2 = "https://github.com/spinyfin/mono/pull/702";
    let job2_url = rig.seed_buildkite_job(
        702,
        "job-toggle-2",
        "rascal",
        137,
        "FATAL: bazel crashed due to an internal error",
    );
    rig.probe
        .set_failing(pr2, "sha-toggle-2", "bazel-build-test", &job2_url, "job-toggle-2");
    let chore2 = seed_in_review_chore(
        &mut human,
        &db,
        &product_id,
        "Runtime toggle-off item",
        pr2,
        "sha-toggle-2",
    )
    .await?;

    let (host, req_id, event_id, _prompt) = rig.wait_for_turn(1).await?;
    assert_eq!(db.get_ci_attempts_used(&chore2.id)?, 0);

    // Toggle flag OFF mid-evaluation.
    rig.set_ci_flag(&mut human, false).await?;
    host.finish_prompt(req_id);

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let ev = db.get_gatekeeper_event(&event_id)?.expect("event exists");
        if ev.disposition == Some(GatekeeperDisposition::PassthroughUnavailable)
            && db.get_ci_attempts_used(&chore2.id)? == 1
        {
            break;
        }
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "runtime toggle-off did not promote event to passthrough_unavailable and fall back to CI-fix"
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[tokio::test]
async fn ambiguous_classification_infrastructure_retries_job_and_enforces_single_action_confinement() -> Result<()> {
    let rig = CiTestRig::spawn(BgCoordinatorOverrides::default(), true).await?;
    let mut human = connect_paused_human(&rig.engine).await?;
    rig.set_ci_flag(&mut human, true).await?;
    let db = rig.db()?;
    let product_id = create_product(&mut human).await?;

    let pr_url = "https://github.com/spinyfin/mono/pull/710";
    let job_url = rig.seed_buildkite_job(
        710,
        "job-ambig-1",
        "rascal",
        1,
        "error sending request for url (https://static.crates.io/crates/serde): connection closed before message completed\nFAILED: Build did NOT complete successfully",
    );
    rig.probe
        .set_failing(pr_url, "sha-ambig-1", "bazel-build-test", &job_url, "job-ambig-1");
    let chore = seed_in_review_chore(
        &mut human,
        &db,
        &product_id,
        "Ambiguous infra item",
        pr_url,
        "sha-ambig-1",
    )
    .await?;

    let (host, req_id, event_id, prompt_text) = rig.wait_for_turn(1).await?;
    let event = db.get_gatekeeper_event(&event_id)?.expect("event exists");
    assert_eq!(event.trigger_kind, GatekeeperTriggerKind::CiAmbiguousClassification);
    assert!(prompt_text.contains("rascal"), "prompt must carry job host");
    assert!(
        prompt_text.contains("connection closed before message completed"),
        "prompt must carry log excerpt"
    );
    assert!(
        prompt_text.contains("boss/other-pr") && prompt_text.contains("898"),
        "prompt must carry recent history on main and other PRs"
    );
    assert!(
        prompt_text.contains("permissions_tests.rs"),
        "prompt must carry PR diff summary"
    );

    let mut bg = BossClient::connect_socket(rig.engine.socket_str()).await?;

    // Confinement check 1: work-item mutation is refused on a CI judgement turn.
    match bg
        .send_request(&FrontendRequest::UpdateWorkItem {
            id: chore.id.clone(),
            patch: Box::new(WorkItemPatch::builder().description("unauthorized rewrite").build()),
        })
        .await?
    {
        FrontendEvent::GatekeeperRejected { reason, .. } => assert_eq!(reason, GatekeeperRefusal::Scope),
        other => return Err(anyhow!("expected Scope refusal on UpdateWorkItem, got {other:?}")),
    }

    // Confinement check 2: notes write is refused on a CI judgement turn.
    let spawn_token = db.bg_coordinator_record()?.expect("bg record").spawn_token;
    match bg
        .send_request(&FrontendRequest::WriteGatekeeperNotes {
            event_id: event_id.clone(),
            spawn_token,
            body: "unauthorized note".into(),
        })
        .await?
    {
        FrontendEvent::GatekeeperRejected { reason, .. } => assert_eq!(reason, GatekeeperRefusal::Scope),
        other => return Err(anyhow!("expected Scope refusal on WriteGatekeeperNotes, got {other:?}")),
    }

    // CI job retries are refused too, at both the pre-flight check and the
    // reservation, even though the PR is the event's own.
    let binding = GatekeeperBinding {
        event_id: event_id.clone(),
        spawn_token: db.bg_coordinator_record()?.expect("bg record").spawn_token,
    };
    let preflight = db.check_bg_ci_retry_allowed(&binding, pr_url, "bazel-build-test", None);
    let reserve = db.reserve_gatekeeper_ci_retry(&binding, pr_url, "bazel-build-test", None, serde_json::json!({}));
    for refusal in [preflight.err(), reserve.err()] {
        let message = refusal.expect("CI retry must be refused").to_string();
        assert!(message.contains("CI judgement events permit only"), "{message}");
    }

    // Confinement check 3: mismatched resolution kind (`CiRefund` on `CiAmbiguousClassification`) is refused.
    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.clone(),
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "wrong action".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::CiRefund { refund: true },
        })
        .await?
    {
        FrontendEvent::GatekeeperRejected { reason, .. } => assert_eq!(reason, GatekeeperRefusal::InvalidResolution),
        other => {
            return Err(anyhow!(
                "expected InvalidResolution on mismatched action, got {other:?}"
            ));
        }
    }

    // Confinement check 4: non-background peer (`HumanPeer`) cannot resolve gatekeeper events.
    match human
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.clone(),
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "human attempt".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::CiClassify {
                classification: CiCoordinatorClassification::Infrastructure,
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperRejected { reason, .. } => assert_eq!(reason, GatekeeperRefusal::HumanOnly),
        other => return Err(anyhow!("expected HumanOnly refusal for human peer, got {other:?}")),
    }

    // Single allowed action succeeds: classify as `infrastructure`.
    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.clone(),
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "network reset fetching crates".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::CiClassify {
                classification: CiCoordinatorClassification::Infrastructure,
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperEvent { detail } => {
            assert_eq!(detail.event.disposition, Some(GatekeeperDisposition::Judged));
            assert_eq!(detail.actions.len(), 1);
            assert_eq!(detail.actions[0].action_kind, GatekeeperActionKind::ClassifyCiFailure);
        }
        other => return Err(anyhow!("unexpected ResolveGatekeeperEvent: {other:?}")),
    }
    host.finish_prompt(req_id);

    // Wait for `merge_poller` to execute the Buildkite per-job retry and record the popover summary.
    let expected_summary = "Background coordinator judged this infrastructure: network reset fetching crates; retried";
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let retried = rig.bk.lock().unwrap().retried_jobs.clone();
        let card = human.fetch_task(&chore.id).await?;
        if retried == vec!["job-ambig-1".to_owned()]
            && card
                .ci_failure_classifications
                .iter()
                .any(|c| c.display_summary.as_deref() == Some(expected_summary))
        {
            break;
        }
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "timed out waiting for Buildkite retry + popover summary; retried={retried:?}, card={:?}",
                card.ci_failure_classifications
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        db.get_ci_attempts_used(&chore.id)?,
        0,
        "coordinator infra retry must not spend a CI-fix attempt"
    );
    Ok(())
}

#[tokio::test]
async fn fair_test_judgement_refunds_attempt_when_followup_build_is_unclear() -> Result<()> {
    let rig = CiTestRig::spawn(BgCoordinatorOverrides::default(), true).await?;
    let mut human = connect_paused_human(&rig.engine).await?;
    rig.set_ci_flag(&mut human, true).await?;
    let db = rig.db()?;
    let product_id = create_product(&mut human).await?;

    let pr_url = "https://github.com/spinyfin/mono/pull/720";
    let chore = seed_in_review_chore(
        &mut human,
        &db,
        &product_id,
        "Fair-test refund item",
        pr_url,
        "sha-fix-1",
    )
    .await?;

    // Seed a completed budget-consuming CI-fix attempt whose pushed commit is `sha-fix-1`.
    let prior_attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product_id.clone(),
            work_item_id: chore.id.clone(),
            pr_url: pr_url.to_owned(),
            pr_number: 720,
            head_branch: "feature/ci-judgement".into(),
            head_sha_at_trigger: "sha-initial".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: r#"[{"name":"bazel-build-test","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/719#job-0","provider":"buildkite","provider_job_id":"job-0","job_key":"bazel-build-test"}]"#.into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })?
        .expect("insert prior attempt");
    db.connect()?.execute(
        "UPDATE ci_remediations SET status = 'failed', head_sha_after = 'sha-fix-1' WHERE id = ?1",
        [&prior_attempt.id],
    )?;
    db.increment_ci_attempts_used(&chore.id)?;
    assert_eq!(db.get_ci_attempts_used(&chore.id)?, 1);

    // Follow-up build on `sha-fix-1` fails ambiguously.
    let job_url = rig.seed_buildkite_job(
        720,
        "job-unclear-1",
        "rascal",
        137,
        "TIMEOUT: //tools/boss/engine/core:integration_test (Summary)\nFAILED: Build did NOT complete successfully",
    );
    rig.probe
        .set_failing(pr_url, "sha-fix-1", "bazel-build-test", &job_url, "job-unclear-1");

    // Turn 1: coordinator classifies the ambiguous job as `unclear`.
    let (host, req_1, event_1, _) = rig.wait_for_turn(1).await?;
    assert_eq!(
        db.get_gatekeeper_event(&event_1)?.unwrap().trigger_kind,
        GatekeeperTriggerKind::CiAmbiguousClassification
    );
    let mut bg = BossClient::connect_socket(rig.engine.socket_str()).await?;
    bg.send_request(&FrontendRequest::ResolveGatekeeperEvent {
        event_id: event_1,
        decision_summary: boss_protocol::GatekeeperOutcome {
            situation: "A worker requested help.".into(),
            decision: "timeout during artifact upload; cannot confirm infra retry safety".into(),
            reason: "The recorded evidence supports this resolution.".into(),
            actions: vec!["Applied the resolution.".into()],
        },
        resolution: GatekeeperResolution::CiClassify {
            classification: CiCoordinatorClassification::Unclear,
        },
    })
    .await?;
    host.finish_prompt(req_1);

    // Turn 2: engine asks `ci_fair_test_judgement` before charging another attempt.
    let (host, req_2, event_2, fair_prompt) = rig.wait_for_turn(2).await?;
    let ev2 = db.get_gatekeeper_event(&event_2)?.expect("fair-test event");
    assert_eq!(ev2.trigger_kind, GatekeeperTriggerKind::CiFairTestJudgement);
    assert!(
        fair_prompt.contains(&prior_attempt.id),
        "fair-test prompt must reference the refundable attempt id"
    );
    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_2.clone(),
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "prior fix never got a clean test run".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::CiRefund { refund: true },
        })
        .await?
    {
        FrontendEvent::GatekeeperEvent { detail } => {
            assert_eq!(detail.actions.len(), 1);
            assert_eq!(detail.actions[0].action_kind, GatekeeperActionKind::RefundCiAttempt);
        }
        other => return Err(anyhow!("unexpected fair-test resolve: {other:?}")),
    }
    host.finish_prompt(req_2);

    // Wait for prior attempt to be refunded (`consumes_budget = 0`) and replacement attempt to spawn
    // so net `ci_attempts_used` stays at 1 (1 refunded + 1 replacement = 1, not 2).
    let expected_refund_line =
        "Background coordinator refunded prior CI-fix attempt: prior fix never got a clean test run";
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let refreshed_prior = db.get_ci_remediation(&prior_attempt.id)?.expect("prior row");
        let card = human.fetch_task(&chore.id).await?;
        let all_attempts = db.list_ci_remediations(Some(&product_id), &[], Some(&chore.id), None)?;
        if refreshed_prior.consumes_budget == 0
            && all_attempts.len() == 2
            && db.get_ci_attempts_used(&chore.id)? == 1
            && card
                .ci_failure_classifications
                .iter()
                .any(|c| c.display_summary.as_deref() == Some(expected_refund_line))
        {
            break;
        }
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "timed out waiting for fair-test refund + replacement attempt; prior={refreshed_prior:?}, used={}, card={:?}",
                db.get_ci_attempts_used(&chore.id)?,
                card.ci_failure_classifications
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The replacement attempt's follow-up build is unclear as well. A PR gets
    // at most one coordinator refund, so a second `refund: true` is declined.
    let deadline = Instant::now() + Duration::from_secs(15);
    let replacement = loop {
        if let Some(attempt) = db
            .list_ci_remediations(Some(&product_id), &[], Some(&chore.id), None)?
            .into_iter()
            .find(|a| a.id != prior_attempt.id && a.revision_task_id.is_some())
        {
            break attempt;
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("replacement attempt never got a revision"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // Its revision finishes, freeing the PR for the next detection.
    db.connect()?.execute(
        "UPDATE tasks SET status = 'done' WHERE id = ?1",
        [&replacement.revision_task_id],
    )?;
    db.connect()?.execute(
        "UPDATE ci_remediations SET status = 'failed', head_sha_after = 'sha-fix-2' WHERE id = ?1",
        [&replacement.id],
    )?;
    let job2_url = rig.seed_buildkite_job(
        721,
        "job-unclear-2",
        "rascal",
        137,
        "TIMEOUT: //tools/boss/engine/core:integration_test (Summary)\nFAILED: Build did NOT complete successfully",
    );
    rig.probe
        .set_failing(pr_url, "sha-fix-2", "bazel-build-test", &job2_url, "job-unclear-2");

    let (host, req_3, event_3, _) = rig.wait_for_turn(3).await?;
    bg.send_request(&FrontendRequest::ResolveGatekeeperEvent {
        event_id: event_3,
        decision_summary: boss_protocol::GatekeeperOutcome {
            situation: "A worker requested help.".into(),
            decision: "same timeout again".into(),
            reason: "The recorded evidence supports this resolution.".into(),
            actions: vec!["Applied the resolution.".into()],
        },
        resolution: GatekeeperResolution::CiClassify {
            classification: CiCoordinatorClassification::Unclear,
        },
    })
    .await?;
    host.finish_prompt(req_3);
    let (host, req_4, event_4, _) = rig.wait_for_turn(4).await?;
    assert_eq!(
        db.get_gatekeeper_event(&event_4)?.unwrap().trigger_kind,
        GatekeeperTriggerKind::CiFairTestJudgement
    );
    bg.send_request(&FrontendRequest::ResolveGatekeeperEvent {
        event_id: event_4,
        decision_summary: boss_protocol::GatekeeperOutcome {
            situation: "A worker requested help.".into(),
            decision: "refund again".into(),
            reason: "The recorded evidence supports this resolution.".into(),
            actions: vec!["Applied the resolution.".into()],
        },
        resolution: GatekeeperResolution::CiRefund { refund: true },
    })
    .await?;
    host.finish_prompt(req_4);
    assert_eq!(
        db.get_ci_remediation(&replacement.id)?
            .expect("replacement row")
            .consumes_budget,
        1,
        "second coordinator refund on the same PR must be declined"
    );
    assert!(
        db.list_ci_failure_classifications_for_work_item(&chore.id, 20)?
            .iter()
            .any(|c| c.decision == "attempt_not_refunded")
    );
    Ok(())
}

#[tokio::test]
async fn ambiguous_classification_code_spawns_normal_fix_without_fair_test_question() -> Result<()> {
    let rig = CiTestRig::spawn(BgCoordinatorOverrides::default(), true).await?;
    let mut human = connect_paused_human(&rig.engine).await?;
    rig.set_ci_flag(&mut human, true).await?;
    let db = rig.db()?;
    let product_id = create_product(&mut human).await?;

    let pr_url = "https://github.com/spinyfin/mono/pull/715";
    let job_url = rig.seed_buildkite_job(
        715,
        "job-code-1",
        "rascal",
        137,
        "TIMEOUT: //tools/boss/engine/core:integration_test (Summary)\nFAILED: Build did NOT complete successfully",
    );
    rig.probe
        .set_failing(pr_url, "sha-code-1", "bazel-build-test", &job_url, "job-code-1");
    let chore = seed_in_review_chore(&mut human, &db, &product_id, "Code verdict item", pr_url, "sha-code-1").await?;

    let (host, req_id, event_id, _) = rig.wait_for_turn(1).await?;
    let mut bg = BossClient::connect_socket(rig.engine.socket_str()).await?;
    bg.send_request(&FrontendRequest::ResolveGatekeeperEvent {
        event_id: event_id.clone(),
        decision_summary: boss_protocol::GatekeeperOutcome {
            situation: "A worker requested help.".into(),
            decision: "the PR's own change hangs this test".into(),
            reason: "The recorded evidence supports this resolution.".into(),
            actions: vec!["Applied the resolution.".into()],
        },
        resolution: GatekeeperResolution::CiClassify {
            classification: CiCoordinatorClassification::Code,
        },
    })
    .await?;
    host.finish_prompt(req_id);

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let attempts = db.list_ci_remediations(Some(&product_id), &[], Some(&chore.id), None)?;
        if attempts.len() == 1 && attempts[0].revision_task_id.is_some() && db.get_ci_attempts_used(&chore.id)? == 1 {
            assert_eq!(attempts[0].consumes_budget, 1);
            break;
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("code verdict never spawned a CI-fix revision: {attempts:?}"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let events = db.list_gatekeeper_events_for_item(&chore.id)?;
    assert_eq!(events.len(), 1, "no fair-test question may follow a code verdict");
    assert!(rig.bk.lock().unwrap().retried_jobs.is_empty());
    Ok(())
}

#[tokio::test]
async fn exhausted_budget_grants_at_most_one_extra_attempt_seeds_focus_and_preserves_manual_try_again() -> Result<()> {
    let rig = CiTestRig::spawn(BgCoordinatorOverrides::default(), true).await?;
    let mut human = connect_paused_human(&rig.engine).await?;
    rig.set_ci_flag(&mut human, true).await?;
    let db = rig.db()?;
    let product_id = create_product(&mut human).await?;

    let pr_url = "https://github.com/spinyfin/mono/pull/730";
    let chore = seed_in_review_chore(
        &mut human,
        &db,
        &product_id,
        "Exhausted budget item",
        pr_url,
        "sha-exhaust-2",
    )
    .await?;

    // Set per-PR budget = 2 and record 2 already-spent CI-fix attempts.
    db.set_ci_attempt_budget(&chore.id, Some(2))?;
    for (idx, trigger_sha, after_sha) in [("1", "sha-0", "sha-1"), ("2", "sha-1", "sha-exhaust-2")] {
        let row = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product_id.clone(),
                work_item_id: chore.id.clone(),
                pr_url: pr_url.to_owned(),
                pr_number: 730,
                head_branch: "feature/ci-judgement".into(),
                head_sha_at_trigger: trigger_sha.into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: format!(
                    r#"[{{"name":"bazel-build-test","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/72{idx}#job-{idx}","provider":"buildkite","provider_job_id":"job-{idx}","job_key":"bazel-build-test"}}]"#
                ),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })?
            .expect("insert spent attempt");
        db.connect()?.execute(
            "UPDATE ci_remediations SET status = 'failed', head_sha_after = ?2 WHERE id = ?1",
            rusqlite::params![row.id, after_sha],
        )?;
        db.increment_ci_attempts_used(&chore.id)?;
    }
    assert_eq!(db.get_ci_attempts_used(&chore.id)?, 2);

    // Unambiguous code failure on `sha-exhaust-2` so ambiguous classification and fair-test judgement are skipped,
    // hitting `used (2) >= budget (2)` -> `ci_exhausted_budget`.
    let job_url = rig.seed_buildkite_job(
        730,
        "job-code-exhaust",
        "linux-worker-1",
        3,
        "FAIL: //tools/boss/engine/core:permissions_tests (Argument list too long)\nFAILED: Build did NOT complete successfully",
    );
    rig.probe.set_failing(
        pr_url,
        "sha-exhaust-2",
        "bazel-build-test",
        &job_url,
        "job-code-exhaust",
    );

    let (host, req_1, event_1, exhaust_prompt) = rig.wait_for_turn(1).await?;
    let ev1 = db.get_gatekeeper_event(&event_1)?.expect("exhausted-budget event");
    assert_eq!(ev1.trigger_kind, GatekeeperTriggerKind::CiExhaustedBudget);
    assert!(
        exhaust_prompt.contains("Argument list too long"),
        "exhausted-budget prompt must carry failing log excerpt"
    );

    let focus_line =
        "Linux-only: argv over 128 KiB in permissions_tests.rs:1274; pass the policy path instead of inlining it";
    let mut bg = BossClient::connect_socket(rig.engine.socket_str()).await?;
    match bg
        .send_request(&FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_1.clone(),
            decision_summary: boss_protocol::GatekeeperOutcome {
                situation: "A worker requested help.".into(),
                decision: "prior two attempts missed Linux MAX_ARG_STRLEN".into(),
                reason: "The recorded evidence supports this resolution.".into(),
                actions: vec!["Applied the resolution.".into()],
            },
            resolution: GatekeeperResolution::CiGrantExtraAttempt {
                grant: true,
                focus: Some(focus_line.to_owned()),
            },
        })
        .await?
    {
        FrontendEvent::GatekeeperEvent { detail } => {
            assert_eq!(detail.actions.len(), 1);
            assert_eq!(detail.actions[0].action_kind, GatekeeperActionKind::GrantCiExtraAttempt);
        }
        other => return Err(anyhow!("unexpected CiGrantExtraAttempt: {other:?}")),
    }
    host.finish_prompt(req_1);

    // Wait for the 3rd (extra) CI-fix revision to spawn with the coordinator diagnosis focus seeded.
    let extra_revision = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(active) = db.active_ci_remediation_for_work_item(&chore.id)?
                && let Some(rev_id) = active.revision_task_id.as_deref()
            {
                let rev = human.fetch_task(rev_id).await?;
                assert_eq!(rev.kind, TaskKind::Revision);
                break rev;
            }
            if Instant::now() >= deadline {
                return Err(anyhow!("extra CI-fix revision never spawned"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    assert!(
        extra_revision
            .description
            .contains(&format!("Coordinator diagnosis focus: {focus_line}")),
        "extra CI-fix revision brief must carry coordinator focus, got {:?}",
        extra_revision.description
    );
    assert_eq!(db.get_ci_attempts_used(&chore.id)?, 3);
    let card_with_grant = human.fetch_task(&chore.id).await?;
    let expected_grant_summary = format!(
        "Background coordinator granted one extra repair attempt (focus: {focus_line}): prior two attempts missed Linux MAX_ARG_STRLEN"
    );
    assert!(
        card_with_grant
            .ci_failure_classifications
            .iter()
            .any(|c| c.display_summary.as_deref() == Some(expected_grant_summary.as_str())),
        "CI popover must surface extra-attempt grant summary: {:?}",
        card_with_grant.ci_failure_classifications
    );

    // Retire the extra attempt + revision as failed on a new commit `sha-exhaust-3`, and confirm
    // the ONE-EXTRA-ATTEMPT-PER-PR cap holds: no second coordinator turn is requested and the
    // parent flips to `blocked: ci_failure_exhausted`.
    let active_extra = db
        .active_ci_remediation_for_work_item(&chore.id)?
        .expect("active extra remediation");
    db.connect()?.execute(
        "UPDATE ci_remediations SET status = 'failed', head_sha_after = 'sha-exhaust-3' WHERE id = ?1",
        [&active_extra.id],
    )?;
    db.update_task(
        &extra_revision.id,
        WorkItemPatch::builder().status("done").build(),
        "engine",
    )?;
    db.connect()?.execute(
        "UPDATE tasks SET pr_head_sha = 'sha-exhaust-3' WHERE id = ?1",
        [&chore.id],
    )?;
    let job_url_2 = rig.seed_buildkite_job(
        731,
        "job-code-exhaust-2",
        "linux-worker-2",
        3,
        "FAIL: //tools/boss/engine/core:permissions_tests (still failing)\nFAILED: Build did NOT complete successfully",
    );
    rig.probe.set_failing(
        pr_url,
        "sha-exhaust-3",
        "bazel-build-test",
        &job_url_2,
        "job-code-exhaust-2",
    );

    let exhausted_card = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let t = human.fetch_task(&chore.id).await?;
            if t.status == TaskStatus::Blocked && t.blocked_reason.as_deref() == Some("ci_failure_exhausted") {
                break t;
            }
            if Instant::now() >= deadline {
                return Err(anyhow!(
                    "PR did not exhaust after spending its one extra attempt: {t:?}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    assert_eq!(exhausted_card.ci_attempts_used, 3);
    assert_eq!(
        db.list_gatekeeper_events_for_item(&chore.id)?.len(),
        1,
        "at most one extra-attempt judgement may be requested once an extra attempt was granted"
    );

    // Manual "Try again" (`RetryCiRemediation`) continues to work: resets `ci_attempts_used = 0`,
    // unblocks the parent to `in_review`, and allows normal CI-fix dispatch again.
    match human
        .send_request(&FrontendRequest::RetryCiRemediation {
            selector: chore.id.clone(),
        })
        .await?
    {
        FrontendEvent::CiRemediationRetryDone {
            budget, was_exhausted, ..
        } => {
            assert!(was_exhausted);
            assert_eq!(budget.used, 0);
        }
        other => return Err(anyhow!("unexpected RetryCiRemediation: {other:?}")),
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if db.get_ci_attempts_used(&chore.id)? == 1 {
            break;
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("manual RetryCiRemediation did not resume CI-fix dispatch"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[tokio::test]
async fn unavailable_and_timeout_fall_back_to_deterministic_behaviour_never_pass() -> Result<()> {
    // Part A: Background coordinator unavailable (preflight fails) -> immediate deterministic fallback.
    {
        let rig = CiTestRig::spawn(BgCoordinatorOverrides::default(), false).await?;
        let mut human = connect_paused_human(&rig.engine).await?;
        match human
            .send_request(&FrontendRequest::SetFeatureFlag {
                name: CI_JUDGEMENT_FLAG.to_owned(),
                enabled: true,
                source: Some("unavailable-e2e".into()),
            })
            .await?
        {
            FrontendEvent::FeatureFlagSet { enabled: true, .. } => {}
            other => return Err(anyhow!("unexpected SetFeatureFlag: {other:?}")),
        }
        let db = rig.db()?;
        let product_id = create_product(&mut human).await?;
        let pr_url = "https://github.com/spinyfin/mono/pull/740";
        let job_url = rig.seed_buildkite_job(
            740,
            "job-unavail-1",
            "rascal",
            137,
            "FATAL: bazel crashed due to an internal error",
        );
        rig.probe
            .set_failing(pr_url, "sha-unavail-1", "bazel-build-test", &job_url, "job-unavail-1");
        let chore = seed_in_review_chore(
            &mut human,
            &db,
            &product_id,
            "Unavailable fallback",
            pr_url,
            "sha-unavail-1",
        )
        .await?;

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if db.get_ci_attempts_used(&chore.id)? == 1 {
                break;
            }
            if Instant::now() >= deadline {
                return Err(anyhow!("unavailable coordinator never fell back to CI-fix attempt"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let events = db.list_gatekeeper_events_for_item(&chore.id)?;
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].disposition,
            Some(GatekeeperDisposition::PassthroughUnavailable)
        );
        let card = human.fetch_task(&chore.id).await?;
        assert_ne!(card.status, TaskStatus::Done, "fallback must never mark PR passed/done");
    }

    // Part B: Coordinator evaluation times out (`evaluation_deadline_secs = 1`) -> `GatekeeperTimeoutSweep`
    // promotes to `passthrough_timeout` and `merge_poller` falls back to `blocked: ci_failure_exhausted`.
    {
        let rig = CiTestRig::spawn(
            BgCoordinatorOverrides {
                queued_deadline_secs: Some(1),
                evaluation_deadline_secs: Some(1),
                sweep_interval: Some(Duration::from_millis(80)),
                ..Default::default()
            },
            true,
        )
        .await?;
        let mut human = connect_paused_human(&rig.engine).await?;
        rig.set_ci_flag(&mut human, true).await?;
        let db = rig.db()?;
        let product_id = create_product(&mut human).await?;
        let pr_url = "https://github.com/spinyfin/mono/pull/741";
        let chore = seed_in_review_chore(
            &mut human,
            &db,
            &product_id,
            "Timeout fallback",
            pr_url,
            "sha-timeout-1",
        )
        .await?;
        db.set_ci_attempt_budget(&chore.id, Some(1))?;
        let spent = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product_id.clone(),
                work_item_id: chore.id.clone(),
                pr_url: pr_url.to_owned(),
                pr_number: 741,
                head_branch: "feature/ci-judgement".into(),
                head_sha_at_trigger: "sha-0".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: r#"[{"name":"bazel-build-test","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/740#j0","provider":"buildkite","provider_job_id":"j0","job_key":"bazel-build-test"}]"#.into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })?
            .expect("insert spent");
        db.connect()?.execute(
            "UPDATE ci_remediations SET status = 'failed', head_sha_after = 'sha-timeout-1' WHERE id = ?1",
            [&spent.id],
        )?;
        db.increment_ci_attempts_used(&chore.id)?;

        let job_url = rig.seed_buildkite_job(
            741,
            "job-timeout-code",
            "linux-worker-1",
            3,
            "FAIL: //tools/boss/engine/core:unit_test\nFAILED: Build did NOT complete successfully",
        );
        rig.probe.set_failing(
            pr_url,
            "sha-timeout-1",
            "bazel-build-test",
            &job_url,
            "job-timeout-code",
        );

        let (_host, _req_id, event_id, _) = rig.wait_for_turn(1).await?;
        // Deliberately do NOT resolve — let `GatekeeperTimeoutSweep` expire the turn.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let ev = db.get_gatekeeper_event(&event_id)?.expect("timeout event");
            let card = human.fetch_task(&chore.id).await?;
            if ev.disposition == Some(GatekeeperDisposition::PassthroughTimeout)
                && card.status == TaskStatus::Blocked
                && card.blocked_reason.as_deref() == Some("ci_failure_exhausted")
            {
                break;
            }
            if Instant::now() >= deadline {
                return Err(anyhow!(
                    "timed-out coordinator turn did not promote to passthrough_timeout and exhaust PR: ev={ev:?}, card={card:?}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }

    Ok(())
}
