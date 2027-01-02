use super::*;
use boss_engine_coordinator_chat::{ChatService, Generation, GenerationStore};
use boss_protocol::{CoordinatorBackend, CoordinatorChatConnectionPhase};
use boss_tmux::{CommandOutput, CommandRunner};
use std::ffi::OsString;
use std::sync::Arc;

fn initialize_result() -> Value {
    json!({"protocolVersion":1,"agentInfo":{"name":"@agentclientprotocol/codex-acp","version":"2.14.1-boss.3"},
        "agentCapabilities":{"sessionCapabilities":{"close":{}},"promptCapabilities":{"image":true}},
        "_meta":{"jetbrains":{"air":{"version":1,"capabilities":["nativeSubagentSessions","asyncTasks","codexHooks"]}}}})
}

#[test]
fn codex_admission_is_local_and_claude_still_requires_background_subagents() {
    let result = initialize_result();
    validate_initialize(&result).unwrap();
    let mut launch_modes = result.clone();
    launch_modes["agentInfo"]["version"] = json!("2.14.1-boss.2");
    validate_initialize(&launch_modes).unwrap();
    assert!(
        chat::validate_initialize_result(&result)
            .unwrap_err()
            .to_string()
            .contains("backgroundSubagents")
    );
    let mut stock = result.clone();
    stock["agentInfo"]["version"] = json!("2.14.1");
    assert!(
        validate_initialize(&stock)
            .unwrap_err()
            .to_string()
            .contains("qualified adapter")
    );
    let mut missing = result;
    missing["agentCapabilities"]["sessionCapabilities"] = json!({});
    assert!(
        validate_initialize(&missing)
            .unwrap_err()
            .to_string()
            .contains("session/close")
    );
}

fn sample_auth(last_refresh: &str, access: &str, refresh: &str) -> String {
    json!({
        "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": "id-test",
            "access_token": access,
            "refresh_token": refresh,
            "account_id": "acct-test"
        },
        "last_refresh": last_refresh
    })
    .to_string()
}

#[test]
fn only_missing_or_invalid_auth_is_reported_as_login_required() {
    let missing = classify_snapshot_error(boss_codex_auth::CodexAuthError::SourceMissing {
        path: PathBuf::from("/missing-auth.json"),
    });
    assert!(missing.downcast_ref::<CodexLoginRequired>().is_some(), "{missing:#}");

    let invalid = classify_snapshot_error(boss_codex_auth::CodexAuthError::InvalidAuthShape {
        path: PathBuf::from("/auth.json"),
        reason: "empty credentials".to_owned(),
    });
    assert!(invalid.downcast_ref::<CodexLoginRequired>().is_some(), "{invalid:#}");

    for error in [
        boss_codex_auth::CodexAuthError::SourceIsSymlink {
            path: PathBuf::from("/link.json"),
        },
        boss_codex_auth::CodexAuthError::SourceNotRegularFile {
            path: PathBuf::from("/dir"),
        },
        boss_codex_auth::CodexAuthError::Io {
            path: PathBuf::from("/auth.json"),
            source: std::io::Error::other("disk full"),
        },
        boss_codex_auth::CodexAuthError::Lock {
            path: PathBuf::from("/auth.json.boss-lock"),
            source: std::io::Error::other("busy"),
        },
    ] {
        let classified = classify_snapshot_error(error);
        assert!(
            classified.downcast_ref::<CodexLoginRequired>().is_none(),
            "local filesystem failure must not look like a login prompt: {classified:#}"
        );
    }
}

#[test]
fn generation_auth_adoption_writes_newer_refresh_back_and_leaves_unchanged_copy() {
    let dir = tempfile::tempdir().unwrap();

    let source = dir.path().join("source.json");
    let original = sample_auth("2026-01-01T00:00:00Z", "access-old", "refresh-old");
    fs::write(&source, &original).unwrap();
    let generation = dir.path().join("gen-rotated");
    let home = generation.join("codex-home");
    fs::create_dir_all(&home).unwrap();
    let snapshot = boss_codex_auth::snapshot_auth_into_codex_home(&source, &home).unwrap();
    persist_auth_provision(&generation, &snapshot).unwrap();
    let rotated = sample_auth("2026-07-26T12:00:00Z", "access-new", "refresh-new");
    fs::write(home.join(boss_codex_auth::AUTH_JSON_NAME), &rotated).unwrap();
    let outcome = adopt_generation_auth(&generation).unwrap();
    assert!(
        matches!(outcome, Some(boss_codex_auth::AdoptOutcome::Adopted { .. })),
        "{outcome:?}"
    );
    assert_eq!(fs::read_to_string(&source).unwrap(), rotated);
    assert!(!home.join(boss_codex_auth::AUTH_JSON_NAME).exists());

    let unchanged_source = dir.path().join("unchanged-source.json");
    let unchanged = sample_auth("2026-01-01T00:00:00Z", "access-same", "refresh-same");
    fs::write(&unchanged_source, &unchanged).unwrap();
    let unchanged_generation = dir.path().join("gen-unchanged");
    let unchanged_home = unchanged_generation.join("codex-home");
    fs::create_dir_all(&unchanged_home).unwrap();
    let unchanged_snapshot =
        boss_codex_auth::snapshot_auth_into_codex_home(&unchanged_source, &unchanged_home).unwrap();
    persist_auth_provision(&unchanged_generation, &unchanged_snapshot).unwrap();
    let outcome = adopt_generation_auth(&unchanged_generation).unwrap();
    assert_eq!(outcome, Some(boss_codex_auth::AdoptOutcome::Unchanged));
    assert_eq!(fs::read_to_string(&unchanged_source).unwrap(), unchanged);
    assert!(!unchanged_home.join(boss_codex_auth::AUTH_JSON_NAME).exists());
}

struct PanePid(libc::pid_t);
#[async_trait::async_trait]
impl CommandRunner for PanePid {
    async fn run(&self, _: &Path, _: &[OsString], _: Option<&Path>) -> std::io::Result<CommandOutput> {
        Ok(CommandOutput {
            success: true,
            code: Some(0),
            stdout: self.0.to_string(),
            stderr: String::new(),
        })
    }
}

fn helper(name: &str) -> PathBuf {
    fs::canonicalize(std::env::var_os(name).unwrap_or_else(|| panic!("{name} must be supplied by Bazel"))).unwrap()
}

async fn idle(service: &ChatService, minimum_seq: u64) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let state = service.fetch(0).await.unwrap().state;
            if state.last_seq > minimum_seq && state.phase == CoordinatorChatConnectionPhase::Idle {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

fn context(root: &Path, generation: &Generation, pid: libc::pid_t) -> (chat::ChatLaunchContext, Tmux) {
    let ctx = chat::ChatLaunchContext::builder()
        .driver(CoordinatorDriver::Codex)
        .host_socket_path_override(root.join("host.sock"))
        .generation_store_root_override(generation.dir().parent().unwrap().to_path_buf())
        .build();
    let tmux = Tmux::with_runner_and_socket("/fixture/tmux", Arc::new(PanePid(pid)), root.join("tmux.sock")).unwrap();
    (ctx, tmux)
}

#[tokio::test]
async fn genuine_host_initializes_delivers_private_brief_adopts_permissions_and_closes_codex() {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
    let adapter = dir.path().join("adapter.py");
    // A scripted ACP peer behind the real host. No provider network or login.
    fs::write(&adapter, format!(r#"
import json, sys
def emit(value):
    print(json.dumps(value), flush=True)
def update(value):
    emit({{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"root","update":value}}}})
pending = None
for line in sys.stdin:
    req = json.loads(line)
    method = req.get("method")
    if method == "initialize":
        result = {initialize}
    elif method == "session/new":
        assert "_meta" not in req["params"]
        result = {{"sessionId":"root","modes":{{"currentModeId":"read-only","availableModes":[{{"id":"read-only","name":"Read only"}}]}}}}
    elif method == "session/set_mode":
        assert req["params"]["modeId"] == "read-only"
        result = {{}}
    elif method == "session/set_config_option":
        result = {{}}
    elif method == "session/prompt":
        text = req["params"]["prompt"][0]["text"]
        if text == "launch":
            update({{"sessionUpdate":"subagent_spawned","subagentSessionId":"child","name":"research"}})
        if text == "complete":
            emit({{"jsonrpc":"2.0","id":req["id"],"result":{{"stopReason":"end_turn"}}}})
            update({{"sessionUpdate":"subagent_state_update","subagentSessionId":"child","state":"completed"}})
            continue
        if text == "permission":
            pending = req["id"]
            emit({{"jsonrpc":"2.0","id":99,"method":"session/request_permission","params":{{"sessionId":"root","toolCall":{{"toolCallId":"tool","title":"Write","status":"pending"}},"options":[{{"optionId":"reject_once","name":"Reject","kind":"reject_once"}}]}}}})
            continue
        update({{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":text}}}})
        result = {{"stopReason":"end_turn"}}
    elif method == "session/close":
        emit({{"jsonrpc":"2.0","id":req["id"],"result":{{}}}})
        break
    elif pending is not None and req.get("id") == 99:
        assert req["result"]["outcome"]["optionId"] == "reject_once"
        emit({{"jsonrpc":"2.0","id":pending,"result":{{"stopReason":"cancelled"}}}})
        pending = None
        continue
    else:
        raise RuntimeError(req)
    emit({{"jsonrpc":"2.0","id":req["id"],"result":result}})
"#, initialize = initialize_result().to_string().replace("true", "True"))).unwrap();
    let mut host = tokio::process::Command::new(helper("BOSS_TEST_AGENT_HOST"))
        .args(["--socket"])
        .arg(dir.path().join("host.sock"))
        .arg("--journal")
        .arg(generation.wire_path())
        .args(["--", "python3"])
        .arg(adapter)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (ctx, tmux) = context(dir.path(), &generation, host.id().unwrap() as libc::pid_t);
    let endpoint = HostEndpoint {
        socket_path: dir.path().join("host.sock"),
        peer_pid: host.id().unwrap() as libc::pid_t,
    };
    initialize(
        &endpoint,
        dir.path(),
        ("gpt-5.3-codex", Some("high")),
        Duration::from_secs(15),
        codex_policy::CodexLaunchPolicy::ReadOnly,
    )
    .await
    .unwrap();
    fs::write(generation.dir().join("setup-complete"), "").unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    db.record_coordinator_tmux_spawn_intent_with_driver(
        "boss-coordinator",
        "spawn",
        ("gpt-5.3-codex", None),
        (CoordinatorDriver::Codex, Some("0.177.3")),
        CoordinatorBackend::Chat,
        (Some(generation.id()), None, None),
    )
    .unwrap();
    let secret = db.coordinator_handoff_authorization().unwrap().unwrap();
    chat::write_private_initial_prompt(dir.path(), &format!("private root handoff {secret}")).unwrap();
    let record = db.coordinator_tmux_record().unwrap().unwrap();
    let service = chat::adopt_chat_session(&db, &tmux, &record, dir.path(), Some(&ctx))
        .await
        .unwrap();
    idle(&service, 10).await;
    fs::write(dir.path().join("AGENTS.md"), "initial Codex instructions").unwrap();
    super::super::prompt_nudge::seed_prompt_nudge_baseline(&db, dir.path());
    fs::write(dir.path().join("CLAUDE.md"), "changed Claude instructions").unwrap();
    let intent_count = boss_engine_coordinator_chat::read_intent_file_if_exists(&generation.intent_path())
        .unwrap()
        .len();
    super::super::prompt_nudge::maybe_nudge_prompt_change_with_chat(&db, &tmux, &record, dir.path(), Some(&service))
        .await;
    assert_eq!(
        boss_engine_coordinator_chat::read_intent_file_if_exists(&generation.intent_path())
            .unwrap()
            .len(),
        intent_count
    );
    let before_nudge = service.fetch(0).await.unwrap().state.last_seq;
    fs::write(dir.path().join("AGENTS.md"), "updated Codex instructions").unwrap();
    super::super::prompt_nudge::maybe_nudge_prompt_change_with_chat(&db, &tmux, &record, dir.path(), Some(&service))
        .await;
    idle(&service, before_nudge).await;
    let view = service.fetch(0).await.unwrap();
    assert!(!serde_json::to_string(&view).unwrap().contains(&secret));
    let before = view.state.last_seq;
    service.shutdown().await;
    let service = chat::adopt_chat_session(&db, &tmux, &record, dir.path(), Some(&ctx))
        .await
        .unwrap();
    assert_eq!(service.fetch(0).await.unwrap().state.last_seq, before);
    service
        .send_operator_message("permission".to_owned(), "owner".to_owned())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while service.fetch(0).await.unwrap().state.phase != CoordinatorChatConnectionPhase::WaitingForPermission {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    service.answer_permission("99", "reject_once").await.unwrap();
    idle(&service, before).await;
    for text in ["launch", "owner while child runs"] {
        let before = service.fetch(0).await.unwrap().state.last_seq;
        service
            .send_operator_message(text.to_owned(), text.to_owned())
            .await
            .unwrap();
        idle(&service, before).await;
    }
    service
        .send_operator_message("complete".to_owned(), "complete".to_owned())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let view = service.fetch(0).await.unwrap();
            if view.state.phase == CoordinatorChatConnectionPhase::Idle
                && serde_json::to_string(&view)
                    .unwrap()
                    .contains("background coordinator child (child) finished")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    service.shutdown().await;
    let service = chat::adopt_chat_session(&db, &tmux, &record, dir.path(), Some(&ctx))
        .await
        .unwrap();
    let intents = boss_engine_coordinator_chat::read_intent_file_if_exists(&generation.intent_path()).unwrap();
    assert_eq!(intents.iter().filter(|intent| matches!(&intent.kind,
        boss_engine_coordinator_chat::IntentRecordKind::Queued { client_message_id: Some(id), .. } if id.starts_with("codex-child-wake:")
    )).count(), 1, "adoption must not duplicate a durable wake");
    service.shutdown().await;
    close_endpoint(&endpoint).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(10), host.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn packaged_runtime_uses_isolated_auth_policy_for_both_auto_review_settings() {
    // Routine access is permanent; verify provisioning, config rendering, and
    // auth isolation for both automatic-review settings under the sandboxed
    // bazel test runner.
    let _ = prepare_packaged_runtime_fixture(true).await;
    let _ = prepare_packaged_runtime_fixture(false).await;
    // The ReadOnly leg (still reachable when no launch context is supplied)
    // completes genuine packaged host + ACP session setup inside the macOS
    // bazel test sandbox. The RoutineAccess live host-setup leg applies a Codex
    // permission profile whose filesystem deny rules cannot nest under macOS
    // bazel test's Seatbelt sandbox; it runs in
    // packaged_runtime_routine_access_genuine_host_setup via
    // //tools/boss/engine/core:codex_packaged_routine_access_live_test.
    packaged_runtime_host_setup_with_fixture(prepare_packaged_read_only_fixture().await).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "macOS Seatbelt nesting denies Codex permission-profile filesystem reads under bazel test; run via //tools/boss/engine/core:codex_packaged_routine_access_live_test"]
async fn packaged_runtime_routine_access_genuine_host_setup() {
    // Genuine host + ACP session setup applies a Codex permission profile whose
    // filesystem deny rules cannot nest under macOS bazel test's Seatbelt
    // sandbox; the live target runs both automatic-review settings.
    packaged_runtime_host_setup(false).await;
    packaged_runtime_host_setup(true).await;
}

#[cfg(target_os = "macos")]
const PACKAGED_FIXTURE_AUTH: &str = r#"{"OPENAI_API_KEY":"sk-isolated-coordinator-fixture"}"#;

#[cfg(target_os = "macos")]
struct PackagedRuntimeFixture {
    dir: tempfile::TempDir,
    cwd: PathBuf,
    source: PathBuf,
    generation: Generation,
    prepared: PreparedCodex,
}

#[cfg(target_os = "macos")]
async fn prepare_packaged_runtime_fixture(enabled: bool) -> PackagedRuntimeFixture {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let cwd = dir.path().join("session");
    fs::create_dir(&cwd).unwrap();
    fs::write(
        cwd.join("AGENTS.md"),
        "Coordinator fixture. Never delegate credentials.\n",
    )
    .unwrap();
    let source = dir.path().join("auth.json");
    fs::write(&source, PACKAGED_FIXTURE_AUTH).unwrap();
    let ctx = chat::ChatLaunchContext::builder()
        .driver(CoordinatorDriver::Codex)
        .codex_auto_review(enabled)
        .codex_runtime(CodexRuntimePaths {
            host: helper("BOSS_TEST_AGENT_HOST"),
            adapter: helper("BOSS_TEST_COORDINATOR_CODEX_ADAPTER"),
            cli: helper("BOSS_TEST_COORDINATOR_CODEX_CLI"),
            auth_source: source.clone(),
        })
        .build();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
    let prepared = prepare(&cwd, generation.dir(), Some(&ctx)).await.unwrap();
    assert_eq!(prepared.policy.mode(), "permission-profile:boss-coordinator");
    let config: toml::Value = toml::from_str(&fs::read_to_string(prepared.home.join("config.toml")).unwrap()).unwrap();
    assert_eq!(config["default_permissions"].as_str(), Some("boss-coordinator"));
    assert!(config.get("sandbox_mode").is_none());
    assert_eq!(
        config["permissions"]["boss-coordinator"]["filesystem"][prepared.home.join("auth.json").to_str().unwrap()]
            .as_str(),
        Some("deny")
    );
    if enabled {
        assert_eq!(
            config["approvals_reviewer"].as_str(),
            Some(codex_policy::APPROVALS_REVIEWER_AUTO_REVIEW)
        );
    } else {
        assert!(config.get("approvals_reviewer").is_none());
    }
    assert_eq!(prepared.version, "0.177.3");
    assert_eq!(
        fs::read_to_string(prepared.home.join("auth.json")).unwrap(),
        PACKAGED_FIXTURE_AUTH
    );
    assert!(
        !fs::symlink_metadata(prepared.home.join("auth.json"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::metadata(&prepared.home).unwrap().permissions().mode() & 0o777,
        0o700
    );
    PackagedRuntimeFixture {
        dir,
        cwd,
        source,
        generation,
        prepared,
    }
}

#[cfg(target_os = "macos")]
async fn prepare_packaged_read_only_fixture() -> PackagedRuntimeFixture {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let cwd = dir.path().join("session");
    fs::create_dir(&cwd).unwrap();
    fs::write(
        cwd.join("AGENTS.md"),
        "Coordinator fixture. Never delegate credentials.\n",
    )
    .unwrap();
    let source = dir.path().join("auth.json");
    fs::write(&source, PACKAGED_FIXTURE_AUTH).unwrap();
    let paths = CodexRuntimePaths {
        host: helper("BOSS_TEST_AGENT_HOST"),
        adapter: helper("BOSS_TEST_COORDINATOR_CODEX_ADAPTER"),
        cli: helper("BOSS_TEST_COORDINATOR_CODEX_CLI"),
        auth_source: source.clone(),
    };
    let version = probe_cli_version(&paths.cli).await.unwrap();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
    let home = generation.dir().join("codex-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let policy = codex_policy::CodexLaunchPolicy::ReadOnly;
    let provision_paths = paths.clone();
    let provision_home = home.clone();
    let provision_generation = generation.dir().to_path_buf();
    let provision_cwd = cwd.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let snapshot = boss_codex_auth::snapshot_auth_into_codex_home(&provision_paths.auth_source, &provision_home)
            .map_err(classify_snapshot_error)?;
        persist_auth_provision(&provision_generation, &snapshot)?;
        let observer = boss_engine_codex_hook_trust::CodexAppServerObserver::new(provision_paths.cli);
        codex_policy::materialize_coordinator_codex_home(&provision_home, &provision_cwd, &observer, policy, true)?;
        Ok(())
    })
    .await
    .unwrap()
    .unwrap();
    let config: toml::Value = toml::from_str(&fs::read_to_string(home.join("config.toml")).unwrap()).unwrap();
    assert_eq!(config["sandbox_mode"].as_str(), Some("read-only"));
    assert!(config.get("approvals_reviewer").is_none());
    assert!(config.get("default_permissions").is_none());
    assert_eq!(version, "0.177.3");
    PackagedRuntimeFixture {
        dir,
        cwd,
        source,
        generation,
        prepared: PreparedCodex {
            paths,
            home,
            version,
            policy,
        },
    }
}

#[cfg(target_os = "macos")]
async fn packaged_runtime_host_setup(enabled: bool) {
    packaged_runtime_host_setup_with_fixture(prepare_packaged_runtime_fixture(enabled).await).await;
}

#[cfg(target_os = "macos")]
async fn packaged_runtime_host_setup_with_fixture(fixture: PackagedRuntimeFixture) {
    let expected_mode = fixture.prepared.policy.mode();
    let socket = fixture.dir.path().join("host.sock");
    let mut host = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(
            fixture
                .prepared
                .launch_command(&socket, &fixture.generation.wire_path()),
        )
        .current_dir(&fixture.cwd)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let endpoint = HostEndpoint {
        socket_path: socket,
        peer_pid: host.id().unwrap() as libc::pid_t,
    };
    initialize(
        &endpoint,
        &fixture.cwd,
        ("gpt-6.2-sol", Some("high")),
        Duration::from_secs(30),
        fixture.prepared.policy,
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "{error:#}; fixture wire: {}",
            fs::read_to_string(fixture.generation.wire_path()).unwrap()
        )
    });
    let service = chat::start_and_wait_for_service(
        fixture.generation,
        endpoint.clone(),
        CredentialRedactor::none(),
        boss_engine_coordinator_chat::ServiceTuning::default(),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert_eq!(
        service.fetch(0).await.unwrap().state.mode.as_deref(),
        Some(expected_mode)
    );
    service.shutdown().await;
    close_endpoint(&endpoint).await.unwrap();
    // The durable host remains until the pane is terminated. SIGTERM follows
    // the acknowledged close; its normal process-group cleanup remains active.
    unsafe {
        libc::kill(host.id().unwrap() as libc::pid_t, libc::SIGTERM);
    }
    let status = tokio::time::timeout(Duration::from_secs(10), host.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(status.code(), Some(0 | 143)),
        "host must exit without SIGKILL: {status}"
    );
    assert_eq!(fs::read_to_string(fixture.source).unwrap(), PACKAGED_FIXTURE_AUTH);
}

#[test]
fn launch_command_keeps_the_generation_policy_when_later_launches_change() {
    let dir = tempfile::tempdir().unwrap();
    let host = dir.path().join("host");
    fs::write(&host, "#!/bin/sh\nprintf '%s\\n' \"$INITIAL_AGENT_MODE\"\n").unwrap();
    fs::set_permissions(&host, fs::Permissions::from_mode(0o700)).unwrap();
    let make = |policy| PreparedCodex {
        paths: CodexRuntimePaths {
            host: host.clone(),
            adapter: PathBuf::from("/fixture/adapter"),
            cli: PathBuf::from("/fixture/codex-cli"),
            auth_source: PathBuf::from("/fixture/auth.json"),
        },
        home: dir.path().to_owned(),
        version: "0.177.3".to_owned(),
        policy,
    };
    let running = make(codex_policy::CodexLaunchPolicy::RoutineAccess);
    let replacement = make(codex_policy::CodexLaunchPolicy::ReadOnly);
    for (generation, expected) in [
        (&replacement, "read-only"),
        (&running, "permission-profile:boss-coordinator"),
    ] {
        // Execute the generated command with a harmless host to inspect the
        // environment received by the adapter, rather than its source string.
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(generation.launch_command(Path::new("/tmp/host.sock"), Path::new("/tmp/journal")))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    }
}
