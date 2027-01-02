//! Production local dispatch through private tmux, real OpenCode and fake Bedrock and OpenRouter peers.

use anyhow::{Context, Result, bail, ensure};
use boss_client::BossClient;
use boss_engine::{
    config::{RuntimeConfig, WorkConfig},
    work::{WorkDb, WorkDbTestCreators},
};
use boss_engine_app::app::{Credentials, ServeDependencies, ServeOverrides, serve_with_overrides};
use boss_engine_driver::test_support::*;
use boss_protocol::{
    CreateChoreInput, CreateProductInput, DriverTrafficSplit, FrontendEvent, FrontendRequest, RequestExecutionInput,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

mod opencode_dispatch {
    pub mod assertions;
    pub mod cube;
}
use opencode_dispatch::{assertions::*, cube::TemporaryWorkspace};

/// The provider behind the OpenCode harness that one dispatch drives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Bedrock,
    OpenRouter,
    OpenRouterErgo,
}

impl Provider {
    fn driver(self) -> &'static str {
        match self {
            Self::Bedrock => "bedrock",
            Self::OpenRouter | Self::OpenRouterErgo => "openrouter",
        }
    }

    fn is_openrouter(self) -> bool {
        matches!(self, Self::OpenRouter | Self::OpenRouterErgo)
    }

    fn mock_binary_env(self) -> &'static str {
        match self {
            Self::Bedrock => "BOSS_MOCK_BEDROCK_BIN",
            Self::OpenRouter | Self::OpenRouterErgo => "BOSS_MOCK_OPENROUTER_BIN",
        }
    }

    /// The fake credential the peer expects.
    fn secret(self) -> &'static str {
        match self {
            Self::Bedrock => "FAKE_CONTRACT_SECRET",
            Self::OpenRouter | Self::OpenRouterErgo => "FAKE_OPENROUTER_SECRET",
        }
    }

    fn model(self) -> &'static str {
        match self {
            Self::Bedrock => "global.amazon.ergo-1.0",
            Self::OpenRouter => boss_engine_driver::opencode::openrouter_models::DEEPSEEK_FLASH_MODEL,
            Self::OpenRouterErgo => boss_engine_driver::opencode::openrouter_models::ERGO_MODEL,
        }
    }

    fn expected_serving_provider(self) -> &'static str {
        match self {
            Self::OpenRouterErgo => "InferenceNet",
            Self::OpenRouter => "Morph",
            Self::Bedrock => "",
        }
    }

    fn expected_cost_nanos_per_request(self) -> i64 {
        match self {
            Self::OpenRouterErgo => 225_000,
            Self::OpenRouter => 123_450,
            Self::Bedrock => 0,
        }
    }
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct NoCredentials;
impl boss_credential_store::CredentialStore for NoCredentials {
    fn get_raw(&self) -> Result<Option<String>, boss_credential_store::CredentialStoreError> {
        Ok(None)
    }
    fn set_raw(&self, _: &str) -> Result<(), boss_credential_store::CredentialStoreError> {
        panic!("no live credentials")
    }
    fn delete_raw(&self) -> Result<(), boss_credential_store::CredentialStoreError> {
        panic!("no live credentials")
    }
}

fn binary(name: &str) -> Result<PathBuf> {
    fs::canonicalize(std::env::var(name)?).with_context(|| format!("resolve {name}"))
}

/// Only test in this binary: environment is configured before the first async runtime starts.
#[test]
fn fresh_opencode_dispatch_reports_progress_and_completes_turn() -> Result<()> {
    let shared = tempfile::tempdir()?;
    for key in [
        "BOSS_JJ_BIN",
        "BOSS_EVENT_BIN",
        "BOSS_OPENCODE_BIN",
        "BOSS_AGENT_HOST_BIN",
    ] {
        let path = binary(key)?;
        // SAFETY: this test binary has one synchronous test; no runtime or children yet.
        unsafe {
            std::env::set_var(key, path);
        }
    }
    let tmux = binary("TEST_TMUX_BIN")?;
    let tmux_bin_dir = shared.path().join("tmux-bin");
    fs::create_dir(&tmux_bin_dir)?;
    std::os::unix::fs::symlink(&tmux, tmux_bin_dir.join("tmux"))?;
    let mut paths = vec![tmux_bin_dir];
    paths.extend(
        std::env::split_paths(&std::env::var_os("PATH").context("test PATH")?).filter(|dir| !dir.join("tmux").exists()),
    );
    // SAFETY: single-test setup before the runtime. Production discovery resolves the
    // declared Bazel tmux binary from PATH with any ambient host tmux excluded.
    unsafe {
        std::env::set_var("PATH", std::env::join_paths(paths)?);
    }
    // SAFETY: same single-test setup; never inherit a live engine's event socket.
    unsafe {
        std::env::remove_var("BOSS_EVENTS_SOCKET");
    }
    for provider in [Provider::Bedrock, Provider::OpenRouter, Provider::OpenRouterErgo] {
        run_provider(provider, &tmux)
            .with_context(|| format!("{} ({}) dispatch", provider.driver(), provider.model()))?;
    }
    Ok(())
}

/// One dispatch in its own state, homes and runtime, so nothing carries over between providers.
fn run_provider(provider: Provider, tmux: &Path) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let workspace = root.join("workspace");
    fs::create_dir(&workspace)?;
    let jj = binary("BOSS_JJ_BIN")?;
    let initialized = Command::new(&jj).args(["git", "init"]).arg(&workspace).output()?;
    ensure!(
        initialized.status.success(),
        "jj init: {}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let mock_state = root.join("mock.json");
    let mut mock_cmd = Command::new(binary(provider.mock_binary_env())?);
    mock_cmd.args(["--scenario", "brief", "--state-file"]).arg(&mock_state);
    if provider == Provider::OpenRouterErgo {
        mock_cmd.args(["--model", "ergo"]);
    }
    let _mock = Process(mock_cmd.stdin(Stdio::null()).spawn()?);
    let token = root.join("token");
    fs::write(&token, provider.secret())?;
    let _home = home_override(root);
    let _homes = opencode_homes_override(&root.join("homes"));
    let _store = transcript_store_thread_override(&root.join("transcripts"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !mock_state.exists() {
                ensure!(tokio::time::Instant::now() < deadline, "mock endpoint did not bind");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let peer: serde_json::Value = serde_json::from_slice(&fs::read(&mock_state)?)?;
            let endpoint = peer["endpoint"].as_str().context("mock endpoint")?;
            let _bedrock = (provider == Provider::Bedrock).then(|| bedrock_inputs_override(&token, Some(endpoint)));
            let _openrouter = provider
                .is_openrouter()
                .then(|| openrouter::openrouter_inputs_override(&token, Some(endpoint)));
            dispatch(provider, root, &workspace, &mock_state, tmux).await
        })
}

async fn dispatch(
    provider: Provider,
    root: &Path,
    workspace: &Path,
    mock_state: &Path,
    tmux_binary: &Path,
) -> Result<()> {
    let tmux_socket = root.join("tmux.sock");
    let preflight = boss_engine::tmux_preflight::TmuxPreflight::probe_with_socket(&tmux_socket).await;
    ensure!(
        preflight
            == boss_engine::tmux_preflight::TmuxPreflight::Ready {
                program: tmux_binary.to_path_buf(),
                version: boss_tmux::TmuxVersion { major: 3, minor: 8 },
            },
        "expected production preflight to resolve pinned Bazel tmux 3.8 at {}, got {preflight:?}",
        tmux_binary.display()
    );
    let tmux_guard = tmux_fixture::TmuxServerGuard::new(tmux_binary.to_path_buf(), tmux_socket.clone());
    let socket = root.join("engine.sock");
    let db_path = root.join("state.db");
    let cfg = Arc::new(RuntimeConfig::from_parts(
        WorkConfig::builder()
            .cwd(root.to_owned())
            .db_path(db_path.clone())
            .tmux_socket_path(tmux_socket.clone())
            .build(),
        None,
    ));
    let overrides =
        ServeOverrides::builder()
            .cube_client(
                Arc::new(TemporaryWorkspace(workspace.to_owned())) as Arc<dyn boss_execution_contracts::CubeClient>
            )
            .local_capabilities(vec![
                "drivers-probed=true".into(),
                format!("driver={}", provider.driver()),
            ])
            .build();
    let engine = tokio::spawn(serve_with_overrides(
        cfg,
        socket.clone(),
        None,
        None,
        None,
        None,
        ServeDependencies {
            overrides,
            credentials: Credentials {
                github: Arc::new(NoCredentials),
                trunk: Arc::new(NoCredentials),
                runbook_asc: Arc::new(NoCredentials),
                runbook_buildkite: Arc::new(NoCredentials),
            },
        },
    ));
    let result = exercise(provider, &socket, &db_path, root, mock_state).await;
    engine.abort();
    let _ = engine.await;
    drop(tmux_guard);
    let cleanup = cleanup_homes(&root.join("homes"));
    result.and(cleanup)
}

fn cleanup_homes(root: &Path) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let home = entry?.path();
        let state = serde_json::from_slice(&fs::read(home.join("runtime-state.json"))?)?;
        boss_engine_driver::opencode::home::teardown(&state)?;
        boss_engine_driver::opencode::home::reclaim(&home)?;
    }
    Ok(())
}

async fn exercise(provider: Provider, socket: &Path, db_path: &Path, root: &Path, mock_state: &Path) -> Result<()> {
    ensure!(
        boss_client::wait_for_socket(socket.to_str().context("socket")?, Duration::from_secs(30)).await,
        "engine did not bind"
    );
    let db = WorkDb::open(db_path.to_owned())?;
    // Bedrock is reached through the traffic split; OpenRouter only by pinning a task to it.
    if provider == Provider::Bedrock {
        db.set_driver_traffic_split(DriverTrafficSplit {
            bedrock: 100,
            ..DriverTrafficSplit::new(0, 0, 0, 0)
        })?;
    }
    let product = db.create_product(
        CreateProductInput::builder()
            .name("OpenCode fixture")
            .repo_remote_url("https://example.invalid/opencode-fixture.git")
            .build(),
    )?;
    let chore = db.create_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Reply with contract complete")
            .autostart(false)
            .maybe_driver(provider.is_openrouter().then(|| provider.driver()))
            .maybe_model_override((provider == Provider::OpenRouterErgo).then(|| provider.model()))
            .build(),
    )?;
    let mut client = BossClient::connect_socket(socket.to_str().context("socket")?).await?;
    let execution = match client
        .send_request(&FrontendRequest::RequestExecution {
            input: RequestExecutionInput::builder().work_item_id(chore.id).build(),
        })
        .await?
    {
        FrontendEvent::ExecutionRequested { execution } => execution,
        other => bail!("request execution: {other:?}"),
    };
    let home = root.join("homes").join(&execution.id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let current = db.get_execution(&execution.id)?;
        ensure!(
            current.last_error.is_none(),
            "dispatch failed: {:?}",
            current.last_error
        );
        let runs = db.list_runs(&execution.id)?;
        ensure!(
            runs.iter().all(|run| run.error_text.is_none()),
            "dispatch failed: {runs:?}"
        );
        if db.transcript_path_for_execution(&execution.id)?.is_some() {
            let peer: serde_json::Value = serde_json::from_slice(&fs::read(mock_state)?)?;
            if peer["responded"] == true {
                break;
            }
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "dispatch did not produce progress: {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ensure!(
        fs::symlink_metadata(home.join("sessions"))?.file_type().is_symlink(),
        "real provisioning must create the sessions link"
    );
    match provider {
        Provider::Bedrock => assert_model_request(mock_state)?,
        Provider::OpenRouter | Provider::OpenRouterErgo => assert_openrouter_request(mock_state, &home)?,
    }
    let transcript = db
        .transcript_path_for_execution(&execution.id)?
        .context("engine recorded transcript")?;
    loop {
        if db.latest_run_turn_boundary_for_execution(&execution.id)?.is_some() {
            break;
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "engine did not observe a turn boundary"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_successful_prompt(Path::new(&transcript))?;
    let launched = db.get_execution(&execution.id)?;
    ensure!(launched.driver.as_deref() == Some(provider.driver()), "{launched:?}");
    ensure!(launched.model.as_deref() == Some(provider.model()), "{launched:?}");
    ensure!(
        db.get_run_progress_session_identity(&execution.id)?.is_some(),
        "engine did not observe SessionStart"
    );
    if provider.is_openrouter() {
        // Capture runs behind the turn boundary, so wait for it to catch up.
        while let Err(mismatch) = assert_recorded_openrouter_run(
            &db,
            &execution.id,
            mock_state,
            provider.expected_serving_provider(),
            provider.expected_cost_nanos_per_request(),
        ) {
            ensure!(tokio::time::Instant::now() < deadline, "{mismatch:#}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Only the key source and the private staged copy may hold the key, and
        // the homes are still in place here.
        assert_secret_only_in(
            root,
            provider.secret(),
            &[root.join("token"), home.join("openrouter-key")],
        )?;
    }
    let projected = client
        .send_request(&FrontendRequest::ExecutionTranscript {
            execution_id: execution.id,
            run_id: None,
        })
        .await?;
    let FrontendEvent::ExecutionTranscriptResult { segments, .. } = projected else {
        bail!("engine transcript projection: {projected:?}")
    };
    ensure!(
        segments
            .iter()
            .any(|segment| segment.role == boss_protocol::SegmentRole::Assistant
                && segment.markdown.contains("contract complete")),
        "engine did not project response: {segments:?}"
    );
    println!(
        "real OpenCode dispatched to {}; model request, engine transcript, response and end_turn observed",
        provider.driver()
    );
    if provider == Provider::Bedrock {
        verify_live_rollback(&mut client, root).await?;
    }
    Ok(())
}

async fn verify_live_rollback(client: &mut BossClient, root: &Path) -> Result<()> {
    use boss_engine_driver::{AgentDriver, OpencodeBedrockDriver, ProgressIngress, ProgressObservationConfig};
    let driver = OpencodeBedrockDriver::default();
    driver
        .provision_workspace(&root.join("workspace"), "rollback fixture", "rollback-probe")
        .await?;
    let config = ProgressObservationConfig {
        run_id: "rollback-probe".into(),
        lease_id: "fixture".into(),
        workspace_path: root.join("workspace"),
        events_socket_path: root.join("events.sock"),
        forwarder_binary: binary("BOSS_EVENT_BIN")?,
    };
    let flag = "opencode_durable_progress_root".to_owned();
    let response = client
        .send_request(&FrontendRequest::SetFeatureFlag {
            name: flag.clone(),
            enabled: false,
            source: None,
        })
        .await?;
    ensure!(matches!(response, FrontendEvent::FeatureFlagSet { .. }), "{response:?}");
    let ProgressIngress::AgentJsonlFile(legacy) = driver.progress_observation_wiring(&config) else {
        bail!("journal ingress missing")
    };
    let error = boss_engine_driver::discovery::PreparedSource::new(legacy).unwrap_err();
    ensure!(error.contains("sessions is not a real directory"), "rollback: {error}");
    let response = client
        .send_request(&FrontendRequest::UnsetFeatureFlag {
            name: flag,
            source: None,
        })
        .await?;
    ensure!(matches!(response, FrontendEvent::FeatureFlagSet { .. }), "{response:?}");
    let ProgressIngress::AgentJsonlFile(durable) = driver.progress_observation_wiring(&config) else {
        bail!("journal ingress missing")
    };
    boss_engine_driver::discovery::PreparedSource::new(durable).map_err(anyhow::Error::msg)?;
    Ok(())
}
