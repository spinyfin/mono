use super::*;
use boss_engine_acp_worker::AcpHostEndpoint;
use boss_engine_driver::opencode::OpencodeRuntimeState;
use boss_engine_driver::test_support::*;
use boss_engine_driver::{PermissionInput, WorkerKind};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock};

pub(super) const TOKEN: &str = "FAKE_CONTRACT_SECRET";
pub(super) const MODEL: &str = "global.amazon.ergo-1.0";

#[derive(Clone, Copy)]
pub(super) enum Scenario {
    Brief,
    Cancel,
    MaxTokens,
    ThrottleStorm,
    Expired,
    Guards,
    Communication,
}

pub(super) fn run_id_for(scenario: Scenario) -> &'static str {
    match scenario {
        Scenario::Brief => "brief",
        Scenario::Cancel => "cancel",
        Scenario::MaxTokens => "max-tokens",
        Scenario::ThrottleStorm => "throttle",
        Scenario::Expired => "expired",
        Scenario::Guards => "guards",
        Scenario::Communication => "communication",
    }
}

// Every spawned child is owned immediately, including failed initialization.
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn runfile(raw: impl AsRef<Path>) -> Result<PathBuf> {
    let path = raw.as_ref();
    let mut candidates = vec![path.to_owned()];
    if let Some(dir) = std::env::var_os("RUNFILES_DIR") {
        candidates.push(PathBuf::from(&dir).join("_main").join(path));
        candidates.push(PathBuf::from(dir).join(path));
    }
    for candidate in candidates {
        if candidate.exists() {
            return Ok(fs::canonicalize(candidate)?);
        }
    }
    Err(anyhow!("unreadable runfile {}", path.display()))
}

pub(super) fn wait_for_path(path: &Path, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if path.exists() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(anyhow!("timed out waiting for {}", path.display()))
}

pub(super) struct MockPeer {
    _child: Process,
    state: PathBuf,
}

impl MockPeer {
    fn start(scenario: Scenario, root: &Path, protected_path: &Path) -> Result<Self> {
        let state = root.join("mock.json");
        let child = Command::new(runfile(std::env::var("BOSS_MOCK_BEDROCK_BIN")?)?)
            .arg("--scenario")
            .arg(run_id_for(scenario))
            .arg("--state-file")
            .arg(&state)
            .arg("--protected-path")
            .arg(protected_path)
            .stdin(Stdio::null())
            .spawn()?;
        let peer = Self {
            _child: Process(child),
            state,
        };
        wait_for_path(&peer.state, Duration::from_secs(30))?;
        Ok(peer)
    }

    pub(super) fn snapshot(&self) -> Result<serde_json::Value> {
        Ok(serde_json::from_slice(&fs::read(&self.state)?)?)
    }

    pub(super) fn request_count(&self) -> Result<usize> {
        Ok(self.snapshot()?["requests"].as_array().context("mock requests")?.len())
    }

    pub(super) fn last_path(&self) -> Result<Option<String>> {
        Ok(self.snapshot()?["paths"]
            .as_array()
            .and_then(|v| v.last())
            .and_then(|v| v.as_str())
            .map(str::to_owned))
    }

    pub(super) fn last_body(&self) -> Result<Option<Vec<u8>>> {
        self.snapshot()?["requests"]
            .as_array()
            .and_then(|v| v.last())
            .map(serde_json::to_vec)
            .transpose()
            .map_err(Into::into)
    }

    pub(super) fn responded(&self) -> Result<bool> {
        self.snapshot()?["responded"].as_bool().context("mock response state")
    }

    pub(super) fn assert_valid(&self) -> Result<()> {
        assert_eq!(self.snapshot()?["errors"], serde_json::json!([]));
        Ok(())
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct Fixture {
    pub mock: MockPeer,
    pub state: OpencodeRuntimeState,
    pub workspace: PathBuf,
    _inputs: BedrockInputsOverride,
    _homes: OpencodeHomesOverride,
    _store: ThreadTranscriptStoreOverride,
    _tmp: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = boss_engine_driver::opencode::home::teardown(&self.state);
        let _ = boss_engine_driver::opencode::home::reclaim(&self.state.opencode_home);
    }
}

pub(super) async fn provision_for(scenario: Scenario) -> Result<Fixture> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let run_id = run_id_for(scenario);
    let mock = MockPeer::start(scenario, root, &root.join("homes").join(run_id).join("bedrock-token"))?;
    let endpoint = mock.snapshot()?["endpoint"]
        .as_str()
        .context("mock endpoint")?
        .to_owned();
    let token_path = root.join("token");
    fs::write(&token_path, TOKEN)?;
    let inputs = bedrock_inputs_override(&token_path, Some(&endpoint));
    let homes = opencode_homes_override(&root.join("homes"));
    let store = transcript_store_thread_override(&root.join("transcripts"));
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace)?;
    let state = boss_engine_driver::opencode::home::provision(&workspace, run_id)?;
    let path_guard = root.join("path-guard.py");
    fs::write(&path_guard, boss_engine_driver::path_guard::PATH_GUARD_SCRIPT)?;
    let input = PermissionInput::builder()
        .worker_kind(WorkerKind::Standard)
        .workspace_path(workspace.clone())
        .events_socket_path(root.join("engine/events.sock"))
        .boss_event_path(root.join("boss-event"))
        .run_id(run_id)
        .lease_id("fixture-lease")
        .execution_kind("chore_implementation")
        .is_remote(false)
        .path_guard_script(path_guard)
        .build();
    OpencodeBedrockDriver::default()
        .write_permission_config(&input, &workspace)
        .await?;
    Ok(Fixture::builder()
        .mock(mock)
        .state(state)
        .workspace(workspace)
        .inputs(inputs)
        .homes(homes)
        .store(store)
        .tmp(tmp)
        .build())
}

/// Cap concurrent packaged Bun `opencode 1.19.6` JIT subprocesses inside one
/// test container so six parallel JS runtimes do not starve each other's
/// internal loopback HTTP server while all non-subprocess tests run in parallel.
static PACKAGED_OPENCODE_PERMIT: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(1)));

struct PackagedChild {
    _process: Process,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

pub(super) struct PackagedSession {
    _child: PackagedChild,
    pub controller: AcpWorkerController,
    pub usage_path: PathBuf,
    pub endpoint: AcpHostEndpoint,
    pub journal: PathBuf,
}

impl PackagedSession {
    pub(super) async fn start(workspace: &Path, state: &OpencodeRuntimeState) -> Result<Self> {
        let permit = Arc::clone(&PACKAGED_OPENCODE_PERMIT)
            .acquire_owned()
            .await
            .context("packaged opencode permit")?;
        let driver = OpencodeBedrockDriver::default();
        let plan = driver.spawn_invocation(
            SpawnRequest::builder()
                .model(MODEL)
                .non_opus_auto_mode(false)
                .run_id(
                    state
                        .opencode_home
                        .file_name()
                        .and_then(|n| n.to_str())
                        .context("run id")?,
                )
                .build(),
        );
        let mut argv = shlex::split(&plan.command).context("spawn plan shell words")?;
        anyhow::ensure!(
            argv.first().is_some_and(|word| word == "exec"),
            "spawn refused: {}",
            plan.command
        );
        argv.remove(0);
        // Bazel rootpaths are relative to the runfiles cwd. Resolve only the
        // executable paths before moving the child into its workspace.
        argv[0] = runfile(&argv[0])?.display().to_string();
        let runtime = argv.iter().position(|word| word == "--").context("host separator")? + 1;
        argv[runtime] = runfile(&argv[runtime])?.display().to_string();
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .env("AWS_BEARER_TOKEN_BEDROCK", "LEAKED_INHERITED_TOKEN");
        for directive in &plan.env {
            directive.apply_to_command(&mut command);
        }
        let process = Process(command.spawn().context("spawn plan")?);
        let pid = libc::pid_t::try_from(process.0.id()).expect("host pid");
        let child = PackagedChild {
            _process: process,
            _permit: permit,
        };
        let endpoint = AcpHostEndpoint::new(&state.socket_path, pid);
        let launch = driver
            .acp_worker_launch(Some(&state.to_driver_runtime_state()), "e2e", workspace)
            .context("ACP launch")?;
        let tuning = AcpControllerTuning::builder()
            .connect_timeout(Duration::from_secs(30))
            .takeover_timeout(Duration::from_secs(20))
            .request_timeout(Duration::from_secs(90))
            .write_timeout(Duration::from_secs(10))
            .close_timeout(Duration::from_secs(15))
            .build();
        let controller = AcpWorkerController::connect_and_initialize(&endpoint, &launch.session_config, tuning).await?;
        Ok(Self {
            _child: child,
            controller,
            usage_path: launch.usage_jsonl_path.context("usage path")?,
            endpoint,
            journal: state.journal_path.clone(),
        })
    }
}
