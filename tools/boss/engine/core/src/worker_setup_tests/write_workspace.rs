use super::super::*;
use super::helpers::*;

#[test]
fn claude_trust_override_is_thread_local_and_restores_nested_paths() {
    use crate::driver::claude::{claude_global_config_path, pre_trust_workspace};

    let original = claude_global_config_path();
    let home = std::env::var_os("HOME");
    let guard = ClaudeConfigGuard::new();
    let private = claude_global_config_path().unwrap();
    std::thread::spawn(move || {
        // A concurrent caller without an override still resolves the original
        // destination, never the parent test's private assertion path.
        assert_eq!(claude_global_config_path(), original);
        let _other = ClaudeConfigGuard::new();
        let workspace = TempDir::new().unwrap();
        pre_trust_workspace(workspace.path());
        assert!(claude_global_config_path().unwrap().exists());
    })
    .join()
    .unwrap();
    assert!(!private.exists());
    {
        let _nested = ClaudeConfigGuard::new();
        assert_ne!(claude_global_config_path().unwrap(), private);
    }
    assert_eq!(claude_global_config_path().unwrap(), private);
    assert_eq!(std::env::var_os("HOME"), home);
    drop(guard);
    assert_ne!(claude_global_config_path(), Some(private));
}

#[test]
fn write_workspace_files_creates_claude_dir_and_writes_all_files() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        run_id: "run-1".into(),
        lease_id: "test-lease".into(),
        workspace_path: dir.path().to_path_buf(),
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        boss_event_path: PathBuf::from("/tmp/boss-event"),
        ..sample_input()
    };

    let written = write_workspace_files(&input, &ClaudeDriver).unwrap();

    assert!(written.claude_md_path.exists());
    assert!(written.settings_path.exists());
    assert!(written.gitignore_path.exists());
    assert_eq!(written.claude_md_path, dir.path().join(".claude").join("CLAUDE.md"));
    assert_eq!(written.gitignore_path, dir.path().join(".claude").join(".gitignore"));

    let claude_md_contents = std::fs::read_to_string(&written.claude_md_path).unwrap();
    assert!(claude_md_contents.contains("test-lease"));

    // The settings file must be valid JSON on disk.
    let settings_contents = std::fs::read_to_string(&written.settings_path).unwrap();
    let _: serde_json::Value = serde_json::from_str(&settings_contents).unwrap();

    // Regression guard for the clobbered-`.claude/settings.json`
    // bug: the engine must NEVER drop a settings file into the
    // workspace tree (where `jj`/`git` could ship it). Neither the
    // shared `settings.json` nor the local-override
    // `settings.local.json` may exist under `.claude/`, and the
    // settings file it does write must live outside the workspace.
    let claude_dir = dir.path().join(".claude");
    assert!(
        !claude_dir.join("settings.json").exists(),
        "engine must not write .claude/settings.json into the workspace",
    );
    assert!(
        !claude_dir.join("settings.local.json").exists(),
        "engine must not write .claude/settings.local.json into the workspace",
    );
    assert!(
        !written.settings_path.starts_with(dir.path()),
        "worker settings file must live outside the workspace tree, got: {}",
        written.settings_path.display(),
    );

    // The .gitignore must use the catch-all `*` pattern so every
    // engine-injected file in `.claude/` (including dotfiles and
    // `.gitignore` itself) is hidden from `jj status` / `git status`.
    let gitignore_contents = std::fs::read_to_string(&written.gitignore_path).unwrap();
    assert_eq!(gitignore_contents, "*\n");
}

#[test]
fn write_workspace_files_for_claude_adds_compact_instructions_with_no_flag() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        run_id: "run-compact".into(),
        lease_id: "lease-compact".into(),
        workspace_path: dir.path().to_path_buf(),
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        boss_event_path: PathBuf::from("/tmp/boss-event"),
        ..sample_input()
    };

    let written = write_workspace_files(&input, &ClaudeDriver).unwrap();
    let rules = std::fs::read_to_string(&written.claude_md_path).unwrap();
    assert!(
        rules.contains(COMPACT_INSTRUCTIONS_HEADING),
        "Claude workers must get compact instructions with no experiment flag"
    );
    assert_eq!(
        with_compact_instructions(rules.clone()),
        rules,
        "write path must apply compact instructions once"
    );
    assert!(
        !rules.to_lowercase().contains("worker_autocompact"),
        "worker rules must not mention the retired experiment key"
    );
}

#[test]
fn write_workspace_files_with_lean_environment_writes_permission_acknowledgements() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        run_id: "run-lean-acks".into(),
        lease_id: "lease-lean-acks".into(),
        workspace_path: dir.path().to_path_buf(),
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        boss_event_path: PathBuf::from("/tmp/boss-event"),
        ..sample_input()
    };
    let untreated = write_workspace_files(&input, &ClaudeDriver).unwrap();
    let untreated_settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&untreated.settings_path).unwrap()).unwrap();
    assert!(untreated_settings.get("skipDangerousModePermissionPrompt").is_none());
    assert!(untreated_settings.get("skipAutoPermissionPrompt").is_none());

    let treated = write_workspace_files_with_options(
        &input,
        &ClaudeDriver,
        &crate::driver::LaunchOptions {
            lean_environment: true,
            ..crate::driver::LaunchOptions::default()
        },
    )
    .unwrap();
    let treated_settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&treated.settings_path).unwrap()).unwrap();
    for (key, enabled) in crate::driver::claude::CLAUDE_LEAN_PERMISSION_ACKNOWLEDGEMENTS {
        assert_eq!(
            treated_settings[*key],
            serde_json::Value::Bool(*enabled),
            "lean --settings must carry {key}"
        );
    }
    assert!(
        treated_settings["hooks"]
            .as_object()
            .is_some_and(|h| h.contains_key("SessionStart")),
        "lean --settings must still carry hooks"
    );
}

#[test]
fn write_workspace_files_pre_trusts_workspace_in_claude_json() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        run_id: "run-trust".into(),
        lease_id: "lease-trust".into(),
        workspace_path: dir.path().to_path_buf(),
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        boss_event_path: PathBuf::from("/tmp/boss-event"),
        ..sample_input()
    };

    write_workspace_files(&input, &ClaudeDriver).unwrap();

    // The private trust store now has a .claude.json marking this
    // workspace as trusted, so the worker's claude session skips the
    // folder-trust dialog. Resolved via the driver's own accessor (ClaudeConfigGuard
    // above redirects this thread's config), so this stays correct if the driver ever moves
    // where it seeds trust.
    let config_path = crate::driver::claude::claude_global_config_path().unwrap();
    let config: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    let key = dir.path().display().to_string();
    assert_eq!(
        config["projects"][&key]["hasTrustDialogAccepted"],
        serde_json::Value::Bool(true),
    );
}

#[test]
fn write_workspace_files_overwrites_existing_files() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let claude_dir = dir.path().join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(claude_dir.join("CLAUDE.md"), "stale content").unwrap();

    let input = WorkerSetupInput {
        run_id: "run-overwrite".into(),
        lease_id: "new-lease".into(),
        workspace_path: dir.path().to_path_buf(),
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        boss_event_path: PathBuf::from("/tmp/boss-event"),
        ..sample_input()
    };

    write_workspace_files(&input, &ClaudeDriver).unwrap();
    let contents = std::fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap();
    assert!(contents.contains("new-lease"));
    assert!(!contents.contains("stale content"));
}

#[test]
fn claude_dir_for_appends_dot_claude() {
    let dir = claude_dir_for(Path::new("/some/workspace"));
    assert_eq!(dir, PathBuf::from("/some/workspace/.claude"));
}

/// Call-site cutover acceptance: `write_workspace_files` must invoke the
/// *passed* driver's trait methods (config_dir, agent_rules_preamble,
/// progress_observation_wiring), not hardcode Claude's. A stub registered
/// with a non-`.claude` config dir proves the registry-resolved driver is
/// load-bearing on this call path.
#[test]
fn write_workspace_files_uses_resolved_non_claude_driver() {
    use crate::driver::test_support::{StubDriver, stub_descriptor};
    use crate::driver::{Capability, CapabilitySet};

    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        run_id: "run-stub".into(),
        lease_id: "lease-stub".into(),
        workspace_path: dir.path().to_path_buf(),
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        boss_event_path: PathBuf::from("/tmp/boss-event"),
        ..sample_input()
    };

    let mut descriptor = stub_descriptor();
    descriptor.name = "stub-codex";
    descriptor.config_dir = ".stub";
    descriptor.agent_rules_filename = "AGENTS.md";
    let driver = StubDriver::new(descriptor, CapabilitySet::new([Capability::Spawn]));

    let written = write_workspace_files(&input, &driver).unwrap();

    // Config dir and rules file come from the stub's descriptor, not Claude's.
    assert_eq!(
        written.claude_md_path,
        dir.path().join(".stub").join("AGENTS.md"),
        "agent-rules path must use the resolved driver's config_dir + filename",
    );
    assert!(written.claude_md_path.exists());
    assert!(!dir.path().join(".claude").join("CLAUDE.md").exists());

    let rules = std::fs::read_to_string(&written.claude_md_path).unwrap();
    assert!(
        rules.contains("stub-driver preamble"),
        "agent-rules must include the stub's preamble, not Claude's; got: {rules:?}",
    );
    assert!(
        !rules.contains(COMPACT_INSTRUCTIONS_HEADING),
        "non-Claude workers must not receive Claude compact instructions"
    );

    // StdoutJsonl ingress → no Claude boss-event lifecycle hooks. An empty
    // PreToolUse array may still be present (interception layer inserts the
    // key before extending); the seven Claude lifecycle events must not be.
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&written.settings_path).unwrap()).unwrap();
    let hooks = settings
        .get("hooks")
        .and_then(|h| h.as_object())
        .cloned()
        .unwrap_or_default();
    for claude_lifecycle in [
        "SessionStart",
        "UserPromptSubmit",
        "PostToolUse",
        "Stop",
        "Notification",
        "SessionEnd",
    ] {
        assert!(
            !hooks.contains_key(claude_lifecycle),
            "stub StdoutJsonl driver must not emit Claude lifecycle hook {claude_lifecycle}, got: {hooks:?}",
        );
    }
}

#[test]
fn kiro_rules_are_attested_by_shared_setup_after_spawn_planning() {
    use crate::driver::kiro::{home, integrity};
    use crate::driver::{AgentDriver, KiroDriver, PermissionInput, SpawnRequest};

    let _shared = lock_shared_settings_dir();
    let _env_lock = home::KIRO_HOMES_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let temp = TempDir::new().unwrap();
    // Keep transcript resolution stable while other tests override the shared store.
    let _transcripts = crate::driver::test_support::transcript_store_override(&temp.path().join("transcripts"));
    let homes = temp.path().join("homes");
    std::fs::create_dir_all(&homes).unwrap();
    struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            for (key, value) in self.0.drain(..) {
                // SAFETY: held scoped-home test lock serializes environment overrides.
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }
    let fake_binary = temp.path().join("kiro-cli");
    std::fs::write(&fake_binary, "#!/bin/sh\nexit 0\n").unwrap();
    let fake_boss_event = temp.path().join("boss-event");
    std::fs::write(&fake_boss_event, "#!/bin/sh\ncat >/dev/null\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&fake_boss_event, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut restore = RestoreEnv(Vec::new());
    for (key, value) in [
        ("BOSS_KIRO_HOMES_DIR", homes.to_str().unwrap()),
        ("BOSS_KIRO_BIN", fake_binary.to_str().unwrap()),
        ("BOSS_KIRO_SKIP_BINARY_ASSERT", "1"),
        ("BOSS_KIRO_SKIP_AUTH_PROBE", "1"),
    ] {
        restore.0.push((key, std::env::var_os(key)));
        // SAFETY: held scoped-home test lock serializes environment overrides.
        unsafe {
            std::env::set_var(key, value);
        }
    }
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let data_dir = temp.path().join("boss-data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let input = WorkerSetupInput {
        run_id: "kiro-shared-rules".into(),
        workspace_path: workspace.clone(),
        events_socket_path: data_dir.join("events.sock"),
        boss_event_path: fake_boss_event,
        ..sample_input()
    };
    let driver = KiroDriver::default();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for input in terminal_matrix(&input) {
            driver
                .provision_workspace(&workspace, "brief", &input.run_id)
                .await
                .unwrap();
            driver
                .write_permission_config(
                    &PermissionInput::builder()
                        .worker_kind(crate::driver::WorkerKind::Standard)
                        .workspace_path(workspace.clone())
                        .events_socket_path(input.events_socket_path.clone())
                        .boss_event_path(input.boss_event_path.clone())
                        .run_id(&input.run_id)
                        .lease_id(&input.lease_id)
                        .execution_kind(&input.execution_kind)
                        .is_remote(false)
                        .build(),
                    temp.path(),
                )
                .await
                .unwrap();
            let plan = driver.spawn_invocation(
                SpawnRequest::builder()
                    .model(crate::driver::kiro::KIRO_SONNET_MODEL)
                    .non_opus_auto_mode(false)
                    .run_id(&input.run_id)
                    .build(),
            );
            assert!(!plan.command.contains("spawn refused"), "{}", plan.command);
            let path = home::control_dir_for_run(&input.run_id)
                .unwrap()
                .join(integrity::INTEGRITY_MANIFEST_FILENAME);
            assert!(integrity::read_manifest(&path).unwrap().rules_sha256.is_none());
            let written = write_workspace_files(&input, &driver).unwrap();
            assert_written_terminal_rules(&input, &driver, &written);
            let manifest = integrity::read_manifest(&path).unwrap();
            assert_eq!(manifest.rules_file, written.claude_md_path);
            assert!(manifest.rules_sha256.is_some());
            integrity::verify_on_disk_scopes(&manifest).unwrap();
            assert!(integrity::verify_pre_handshake(&manifest).is_ok());
            std::fs::write(&written.claude_md_path, "drift").unwrap();
            let err = format!("{:#}", integrity::verify_pre_handshake(&manifest).unwrap_err());
            assert!(err.contains("digest drift in Boss worker rules"), "{err}");
        }
    });
}

#[test]
fn registered_drivers_write_selected_terminal_rules_to_their_actual_destination() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let registry = crate::driver::DriverRegistry::default();
    for slug in registry.slugs() {
        // Kiro requires an attested home; the provisioning test above exercises
        // the same matrix after preparing that home through the real driver.
        if slug == "kiro" {
            continue;
        }
        let driver = registry.require(slug).unwrap();
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let _codex_homes = driver
            .descriptor()
            .uses_harness(crate::driver::HARNESS_CODEX)
            .then(|| crate::driver::test_support::codex_homes_override(&dir.path().join("codex-homes")));
        let _grok_homes = driver
            .descriptor()
            .uses_harness(crate::driver::HARNESS_GROK)
            .then(|| crate::driver::test_support::grok_homes_override(&dir.path().join("grok-homes")));
        let _agy_homes = driver
            .descriptor()
            .uses_harness(crate::driver::HARNESS_AGY)
            .then(|| crate::driver::test_support::agy_homes_override(&dir.path().join("agy-homes")));
        let mut input = sample_input();
        input.workspace_path = workspace;
        input.run_id = format!("terminal-{}", dir.path().file_name().unwrap().to_string_lossy());
        for input in terminal_matrix(&input) {
            let written = write_workspace_files(&input, driver.as_ref()).unwrap();
            assert_written_terminal_rules(&input, driver.as_ref(), &written);
        }
    }
}

fn terminal_matrix(base: &WorkerSetupInput) -> Vec<WorkerSetupInput> {
    let mut inputs = Vec::new();
    for kind in ["task_implementation", "revision_implementation", "project_design"] {
        for slim in [false, true] {
            for protocol in [WorkerTerminalProtocol::Legacy, WorkerTerminalProtocol::Normal] {
                let mut input = base.clone();
                input.run_id = format!("{}-{kind}-{slim}-{protocol:?}", base.run_id);
                input.execution_kind = kind.into();
                input.slim_worker_brief = slim;
                input.worker_terminal_protocol = protocol;
                inputs.push(input);
            }
        }
    }
    inputs
}

fn assert_written_terminal_rules(
    input: &WorkerSetupInput,
    driver: &dyn crate::driver::AgentDriver,
    written: &WrittenFiles,
) {
    assert_eq!(
        written.claude_md_path,
        driver.agent_rules_destination(&input.workspace_path, &input.run_id)
    );
    let text = std::fs::read_to_string(&written.claude_md_path).unwrap();
    let preamble = driver.agent_rules_preamble(false);
    assert!(text.contains(&preamble), "{}", driver.descriptor().name);
    let expected = with_compact_instructions_for_driver(
        render_claude_md(input, &preamble, driver.descriptor().config_dir),
        driver.descriptor().name,
    );
    assert_eq!(text, expected);
    assert_eq!(
        text.contains("## Worker completion protocol"),
        input.worker_terminal_protocol == WorkerTerminalProtocol::Normal
    );
    if driver.descriptor().name == "codex" {
        assert!(text.contains("write_stdin"));
        assert!(text.contains("exit_code"));
    }
}
