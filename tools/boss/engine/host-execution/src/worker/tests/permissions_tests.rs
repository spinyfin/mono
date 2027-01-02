use super::*;
use boss_engine_driver::agy::{
    AgyRuntimeState,
    permissions::{HOOKS_LOADED_LINE, SettingsPlan, render_settings},
};

fn agy_state(root: &std::path::Path) -> (AgyRuntimeState, String) {
    let state = AgyRuntimeState {
        process_home: root.join("process-home"),
        control_dir: root.join("control"),
        session_settings_path: root.join("settings.json"),
        log_file: root.join("agy.log"),
        workspace_path: root.join("workspace"),
        agy_binary: "/nonexistent/agy".into(),
    };
    let settings = render_settings(&SettingsPlan {
        worker_kind: boss_engine_driver::WorkerKind::Standard,
        workspace: &state.workspace_path,
        boss_data_dir: None,
        hooks_dir: &state.process_home.join(".gemini/config"),
        control_dir: &state.control_dir,
        rules_root: &root.join("rules-root"),
        own_sessions_dir: None,
    })
    .unwrap();
    let body = settings.to_json().unwrap();
    let value: Value = serde_json::from_str(&body).unwrap();
    let deny = value["permissions"]["deny"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| rule.as_str().unwrap())
        .collect::<Vec<_>>()
        .join(" ");
    std::fs::write(&state.session_settings_path, &body).unwrap();
    let matching = format!(
        "CLI settings initialized: permissions=&{{Allow:[] Deny:[{deny}] Ask:[]}}, toolPermission=request-review\n{HOOKS_LOADED_LINE}\nChainedAuth: authenticated via keyring\n"
    );
    (state, matching)
}

#[tokio::test]
async fn agy_rechecks_settings_before_input_and_kills_on_invalid_rules() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let supervisor = supervisor(root.path(), fake.clone()).await;
    seed(&supervisor.store, Phase::Alive);
    let (state, matching) = agy_state(root.path());
    update(&supervisor.store, |record| {
        record.driver_id = "agy".into();
        record.runtime_state = Some(state.to_driver_runtime_state());
    });
    assert!(!permissions::check(&stored(&supervisor.store)).unwrap());
    std::fs::write(&state.log_file, matching).unwrap();
    let result = supervisor
        .execute(&deliver_command("valid", DeliveryKind::Answer, "hello"), false, 1)
        .await;
    assert_eq!(result.code, ResultCode::Ok as i32, "{}", result.reason);
    fake.sent.lock().unwrap().clear();
    std::fs::write(&state.log_file, "ignoring invalid deny rule").unwrap();
    let record = stored(&supervisor.store);
    assert!(supervisor.wait_for_brief(&record).await.is_err());
    let result = supervisor
        .execute(&deliver_command("invalid", DeliveryKind::Answer, "secret"), false, 2)
        .await;
    assert_eq!(result.code, ResultCode::Rejected as i32, "{}", result.reason);
    assert!(result.reason.contains("dropped rendered permission rules"));
    assert!(fake.sent.lock().unwrap().is_empty());
    assert!(
        !fake
            .sessions
            .lock()
            .unwrap()
            .contains_key(&session_name(&spawn_token()))
    );
    assert_eq!(stored(&supervisor.store).phase, Phase::Terminal);
}

#[tokio::test]
async fn wait_for_brief_kills_when_delivered_without_settings_initialization() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let supervisor = supervisor(root.path(), fake.clone()).await;
    seed(&supervisor.store, Phase::Alive);
    let (state, _matching) = agy_state(root.path());
    let home = run_home_delivered("settings-no-init");
    update(&supervisor.store, |record| {
        record.driver_id = "agy".into();
        record.runtime_state = Some(state.to_driver_runtime_state());
        record.home = Some(home);
    });
    let pane = supervisor.wait_for_brief(&stored(&supervisor.store)).await.unwrap();
    assert_eq!(pane_life(&pane), PaneLife::BriefNotDelivered);
    assert!(
        !fake
            .sessions
            .lock()
            .unwrap()
            .contains_key(&session_name(&spawn_token()))
    );
}

#[tokio::test]
async fn wait_for_brief_fails_closed_on_a_mismatched_settings_line() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let supervisor = supervisor(root.path(), fake.clone()).await;
    seed(&supervisor.store, Phase::Alive);
    let (state, _matching) = agy_state(root.path());
    std::fs::write(
        &state.log_file,
        "CLI settings initialized: permissions=&{Allow:[] Deny:[] Ask:[]}, toolPermission=always-proceed",
    )
    .unwrap();
    update(&supervisor.store, |record| {
        record.driver_id = "agy".into();
        record.runtime_state = Some(state.to_driver_runtime_state());
        record.home = Some(run_home_delivered("settings-mismatch"));
    });
    let record = stored(&supervisor.store);
    assert!(supervisor.wait_for_brief(&record).await.is_err());
    let result = supervisor
        .execute(&deliver_command("mismatch", DeliveryKind::Answer, "secret"), false, 1)
        .await;
    assert_eq!(result.code, ResultCode::Rejected as i32, "{}", result.reason);
    assert!(
        result.reason.contains("differ from the rendered posture"),
        "{}",
        result.reason
    );
    assert!(fake.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn agy_sign_in_menu_rejects_text_and_return_without_sending() {
    const SCREEN: &str = "Welcome to the Antigravity CLI. You are currently not signed in.\n\
Select login method:\n\
> 1. Google OAuth\n\
  2. Use a Google Cloud project\n\
  ↑/↓ Navigate · enter Select";
    for kind in [DeliveryKind::Nudge, DeliveryKind::Interrupt] {
        let root = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeTmux::default());
        *fake.visible.lock().unwrap() = SCREEN.into();
        live(&fake);
        let supervisor = supervisor(root.path(), fake.clone()).await;
        seed(&supervisor.store, Phase::Alive);
        let (state, matching) = agy_state(root.path());
        std::fs::write(&state.log_file, matching).unwrap();
        update(&supervisor.store, |record| {
            record.driver_id = "agy".into();
            record.runtime_state = Some(state.to_driver_runtime_state());
        });
        let result = supervisor
            .execute(&deliver_command("sign-in", kind, "injected"), false, 1)
            .await;
        assert_eq!(result.code, ResultCode::Rejected as i32, "{kind:?}: {}", result.reason);
        assert_eq!(
            result.reason,
            boss_tmux::BlockingDialogOnScreen::delivery_attempt_reason(&boss_tmux::BlockingDialogOnScreen {
                marker: "Select login method:".into(),
            }),
            "{kind:?}: {}",
            result.reason
        );
        assert!(fake.sent.lock().unwrap().is_empty(), "{kind:?}");
    }
}

#[tokio::test]
async fn registered_kiro_rechecks_integrity_and_blocks_approval_dialogs() {
    use std::os::unix::fs::PermissionsExt;

    use boss_engine_driver::kiro::{
        ADMITTED_KAS_VERSION, ADMITTED_KIRO_CLI_VERSION, AGENT_PROFILE_NAME, FALSE_POSITIVE_BUILDER_TOKEN_LOG,
        KIRO_AUTH_DIR_ENV, KIRO_BIN_ENV, KIRO_HOMES_ENV_TEST_LOCK, KIRO_HOMES_ROOT_ENV, KiroRuntimeState,
        workspace_root_key,
    };
    use boss_engine_driver::{AgentDriver, DriverRegistry, KiroDriver, PermissionInput, WorkerKind};

    assert!(
        DriverRegistry::default().get("kiro").is_some(),
        "kiro must be registered in DriverRegistry::default()"
    );

    let root = tempfile::tempdir().unwrap();
    let host_home = root.path().join("host-home");
    let workspace = root.path().join("workspace");
    let homes_root = root.path().join("kiro-homes");
    let auth_dir = host_home.join("Library/Application Support/kiro-cli");
    let bin_dir = root.path().join("bin");
    std::fs::create_dir_all(&auth_dir).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&homes_root).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::write(auth_dir.join("data.sqlite3"), b"placeholder").unwrap();

    let kiro_bin = bin_dir.join("kiro-cli");
    std::fs::write(
        &kiro_bin,
        "#!/usr/bin/env python3\nimport json, sys\nif sys.argv[1:] == ['--version']:\n    print('kiro-cli 3.8.2')\nelif sys.argv[1:2] == ['whoami']:\n    print(json.dumps({'account': {'provider': 'social'}}))\n",
    )
    .unwrap();
    std::fs::set_permissions(&kiro_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let boss_event_bin = bin_dir.join("boss-event");
    std::fs::write(
        &boss_event_bin,
        "#!/usr/bin/env python3\nimport sys; sys.stdin.read()\n",
    )
    .unwrap();
    std::fs::set_permissions(&boss_event_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run_id = "run-host-exec-kiro";
    let driver = KiroDriver::default();
    let state = {
        let _lock = KIRO_HOMES_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _store = boss_engine_driver::test_support::transcript_store_override(&homes_root.join("transcripts"));
        let saved = [
            ("HOME", std::env::var_os("HOME")),
            (KIRO_HOMES_ROOT_ENV, std::env::var_os(KIRO_HOMES_ROOT_ENV)),
            (KIRO_AUTH_DIR_ENV, std::env::var_os(KIRO_AUTH_DIR_ENV)),
            (KIRO_BIN_ENV, std::env::var_os(KIRO_BIN_ENV)),
        ];
        // SAFETY: guarded by `KIRO_HOMES_ENV_TEST_LOCK`.
        unsafe {
            std::env::set_var("HOME", &host_home);
            std::env::set_var(KIRO_HOMES_ROOT_ENV, &homes_root);
            std::env::set_var(KIRO_AUTH_DIR_ENV, &auth_dir);
            std::env::set_var(KIRO_BIN_ENV, &kiro_bin);
        }
        let provisioned = boss_engine_driver::kiro::provision_kiro_home_with_kind(
            &workspace,
            "brief",
            run_id,
            boss_engine_driver::ExecutionWorkspaceKind::Cube,
            false,
        )
        .unwrap();
        let perm_input = PermissionInput::builder()
            .worker_kind(WorkerKind::Standard)
            .workspace_path(workspace.clone())
            .events_socket_path(root.path().join("boss-data/events.sock"))
            .boss_event_path(boss_event_bin.clone())
            .run_id(run_id)
            .lease_id("lease-host-exec")
            .execution_kind("task_implementation")
            .is_remote(false)
            .build();
        boss_engine_driver::kiro::install_kiro_permissions(&perm_input).unwrap();
        for (k, prev) in saved.into_iter().rev() {
            // SAFETY: guarded by `KIRO_HOMES_ENV_TEST_LOCK`.
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        provisioned
    };
    // Integrity rechecks resolve the same store as provisioning, including
    // after the temporary host HOME has been restored.
    let _store = boss_engine_driver::test_support::transcript_store_override(&homes_root.join("transcripts"));
    let _ = driver.descriptor();

    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let supervisor = supervisor(root.path(), fake.clone()).await;
    seed(&supervisor.store, Phase::Alive);
    update(&supervisor.store, |record| {
        record.driver_id = "kiro".into();
        record.runtime_state = Some(state.to_driver_runtime_state());
    });

    // Before Kiro session + handshake artifacts exist -> NotYetInitialized (`false`).
    assert!(!permissions::check(&stored(&supervisor.store)).unwrap());

    // Populate session.json, logs, dump, bound-session, and handshake attestation.
    let ws_canon = std::fs::canonicalize(&state.workspace_path).unwrap();
    let ws_key = workspace_root_key(std::slice::from_ref(&ws_canon));
    let session_id = "sess_host_exec_1";
    let sess_dir = state.kiro_home.join("sessions").join(&ws_key).join(session_id);
    std::fs::create_dir_all(&sess_dir).unwrap();
    std::fs::write(
        sess_dir.join("session.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "id": session_id,
            "modelId": "claude-sonnet-5.5",
            "effortLevel": "high",
            "rootPaths": [ws_canon],
            "_meta": {"kiro": {"modeId": AGENT_PROFILE_NAME}},
        }))
        .unwrap(),
    )
    .unwrap();
    let log_dir = state.kiro_home.join("logs/20261204T000000-1");
    std::fs::create_dir_all(&log_dir).unwrap();
    let sessions_canon = std::fs::canonicalize(state.kiro_home.join("sessions")).unwrap();
    std::fs::write(
        log_dir.join("kiro.log"),
        format!(
            "{{\"level\":\"info\",\"message\":\"Initializing persistence at {}\"}}\n\
             {{\"level\":\"info\",\"message\":\"userAgent.gate.decided {{\\\"customUserAgent\\\":\\\"KiroCLI/{ADMITTED_KIRO_CLI_VERSION} KAS/{ADMITTED_KAS_VERSION}\\\"}}\"}}\n",
            sessions_canon.display()
        ),
    )
    .unwrap();
    let chat_log_dir = state.tmp_dir.join("kiro-log");
    std::fs::create_dir_all(&chat_log_dir).unwrap();
    std::fs::write(
        chat_log_dir.join("kiro-chat.log"),
        format!("{FALSE_POSITIVE_BUILDER_TOKEN_LOG}\nAuto-install disabled; skipping background update check\n"),
    )
    .unwrap();
    let agent_canon = std::fs::canonicalize(state.kiro_home.join("agents/boss-worker.json")).unwrap();
    let dump_sess = state.dump_dir.join(session_id);
    std::fs::create_dir_all(&dump_sess).unwrap();
    std::fs::write(
        dump_sess.join("0001.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "resolution": {
                "settings": [],
                "resources": [{
                    "type": "agent",
                    "items": [{
                        "krn": "krn:user-local::agent/boss-worker.json",
                        "layer": "user-local",
                        "standing": {"kind": "active"},
                        "readFrom": {"uri": format!("file://{}", agent_canon.display())},
                    }]
                }]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        state.control_dir.join("bound-session.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "session_id": session_id,
            "workspace_key": ws_key,
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        state.control_dir.join("kiro-handshake-attestation.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "session_id": session_id,
            "cwd": ws_canon,
            "hook_event_name": "UserPromptSubmit",
            "blocked": true,
            "at_unix_ms": 1,
        }))
        .unwrap(),
    )
    .unwrap();

    // Clean initialized Kiro run -> delivery succeeds.
    assert!(permissions::check(&stored(&supervisor.store)).unwrap());
    let ok_res = supervisor
        .execute(&deliver_command("kiro-ok", DeliveryKind::Answer, "hello"), false, 1)
        .await;
    assert_eq!(ok_res.code, ResultCode::Ok as i32, "{}", ok_res.reason);
    fake.sent.lock().unwrap().clear();

    // Unanswered approval dialog on screen -> rejected by blocking_dialog_markers, zero keys sent!
    *fake.visible.lock().unwrap() = "Fs Write requires approval\n❯ Allow once\n  Deny once\n  Create deny rule".into();
    let blocked_res = supervisor
        .execute(
            &deliver_command("kiro-approval-dialog", DeliveryKind::Nudge, "never-approve"),
            false,
            2,
        )
        .await;
    assert_eq!(blocked_res.code, ResultCode::Rejected as i32, "{}", blocked_res.reason);
    assert!(
        blocked_res.reason.contains("requires approval"),
        "{}",
        blocked_res.reason
    );
    assert!(fake.sent.lock().unwrap().is_empty());
    *fake.visible.lock().unwrap() = String::new();

    // Tamper with the attested permission adapter -> permission check fails closed and kills session!
    let KiroRuntimeState { control_dir, .. } = state;
    let adapter_path = control_dir.join("kiro-permission-adapter.py");
    let orig = std::fs::read_to_string(&adapter_path).unwrap();
    std::fs::write(&adapter_path, format!("{orig}\n# tampered\n")).unwrap();
    let drift_res = supervisor
        .execute(&deliver_command("kiro-drift", DeliveryKind::Answer, "secret"), false, 3)
        .await;
    assert_eq!(drift_res.code, ResultCode::Rejected as i32, "{}", drift_res.reason);
    assert!(drift_res.reason.contains("digest drift"), "{}", drift_res.reason);
    assert!(fake.sent.lock().unwrap().is_empty());
    assert_eq!(stored(&supervisor.store).phase, Phase::Terminal);
}
