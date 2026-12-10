use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;

fn python3_available() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

const OWNER_PYTHON_CASES: &[&str] = &[
    "CredentialOwnerTests.test_concurrent_owners_and_worker_refreshes_preserve_shared_item",
    "CredentialOwnerTests.test_keyring_encodings_and_invalid_tokens",
    "CredentialOwnerTests.test_refuses_symlinks_and_hardlinks_without_changing_target",
    "CredentialOwnerTests.test_failed_owner_does_not_publish_a_seed",
    "CredentialOwnerTests.test_owner_fallback_is_copied_and_never_shared",
    "CredentialOwnerTests.test_accessor_is_read_only_and_errors_do_not_echo_credentials",
    "CredentialOwnerTests.test_timeout_kills_keychain_writing_descendant",
    "CredentialOwnerTests.test_keychain_wins_over_stale_fallback",
    "CredentialOwnerTests.test_skips_vendor_when_expiry_is_far",
    "CredentialOwnerTests.test_runs_vendor_when_expiry_is_near",
    "CredentialOwnerTests.test_exit_codes_name_stages_without_secrets",
    "CredentialOwnerTests.test_parses_go_shaped_expiry_and_skips_vendor",
    "CredentialOwnerTests.test_missing_host_item_and_failed_vendor_is_keychain_item",
    "CredentialOwnerTests.test_queued_owner_waits_out_a_slow_vendor",
    "CredentialOwnerTests.test_sigkill_helper_reaps_vendor_and_releases_lock",
    "CredentialOwnerTests.test_nonzero_vendor_exit_kills_descendant_and_releases_lock",
    "CredentialOwnerTests.test_filesystem_and_lock_errors_map_to_stage_codes",
];

#[test]
fn credential_owner_serializes_host_refresh_and_isolates_concurrent_workers() {
    if !python3_available() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let helper = tmp.path().join("credential_owner.py");
    let tests = tmp.path().join("credential_owner_tests.py");
    fs::write(&helper, OWNER_SCRIPT).unwrap();
    fs::write(&tests, include_str!("credential_owner_tests.py")).unwrap();
    let mut failures = Vec::new();
    for case in OWNER_PYTHON_CASES {
        let mut command = std::process::Command::new("python3");
        command.arg("-I").arg(&tests).arg(&helper).arg(case);
        let output =
            super::super::environment::run_agy_bounded(&mut command, std::time::Duration::from_secs(60)).unwrap();
        if !output.status.success() {
            failures.push(format!(
                "{case}: {}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn owner_invocation_is_a_short_path_command() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir(&home).unwrap();
    let command = owner_command(&home, &tmp.path().join("keychain"), &tmp.path().join("agy")).unwrap();
    let rendered = crate::bounded_command::render_command(&command);
    assert!(rendered.starts_with("python3 -I "), "{rendered}");
    assert!(rendered.contains("credential-owner.py"), "{rendered}");
    assert!(!rendered.contains("def seed"), "{rendered}");
    assert!(!rendered.contains("KEYCHAIN"), "{rendered}");
    assert!(!rendered.contains(OWNER_SCRIPT.trim()), "{rendered}");
}

#[test]
fn owner_exit_codes_name_the_failure_stage_without_secrets() {
    for (code, needle) in [
        (3, "vendor refresh failed or timed out"),
        (4, "host keychain item absent or unreadable"),
        (5, "token decode or validation failed"),
        (6, "aliased credential path refused"),
        (7, "owner directory or token file is not accessible"),
        (8, "host credential lock failed or timed out"),
        (1, "credential owner could not refresh or seed private token"),
    ] {
        let error = format!("{:#}", owner_failure(std::process::ExitStatus::from_raw(code << 8)));
        assert!(error.contains(ERROR_PREFIX), "{error}");
        let launch_error = owner_failure(std::process::ExitStatus::from_raw(code << 8));
        assert!(launch_error.is::<crate::DriverCredentialsUnavailable>());
        assert_eq!(
            crate::is_definite_cli_refusal(&admission_result(Err(launch_error)).unwrap_err()),
            !matches!(code, 7 | 8)
        );
        assert!(error.contains(needle), "{error}");
        assert!(!error.contains("secret sentinel"), "{error}");
        assert!(!error.contains("refresh_token"), "{error}");
    }
}

#[test]
fn sign_in_dialog_is_typed_but_approval_dialogs_are_not_credentials() {
    use crate::AgentDriver;
    let driver = crate::AgyDriver::default();
    let error = driver
        .credential_failure_for_dialog(crate::agy::SELECT_LOGIN_METHOD)
        .unwrap();
    assert_eq!(error.driver, "agy");
    assert!(error.reason.contains("sign-in"));
    assert!(driver.credential_failure_for_dialog("Run this command?").is_none());
    assert!(
        driver
            .credential_failure_for_dialog("Do you trust the contents of this project?")
            .is_none()
    );
}

#[test]
fn bridge_follows_atomic_replacement_and_rejects_missing_empty_or_wrong_store() {
    let tmp = tempfile::tempdir().unwrap();
    let host = tmp.path().join("host-keychain");
    let home = tmp.path().join("home");
    let bridge = home.join(LOGIN_KEYCHAIN_LEAF);
    fs::create_dir_all(bridge.parent().unwrap()).unwrap();
    fs::write(&host, b"dummy old credential").unwrap();
    symlink(&host, &bridge).unwrap();
    validate_bridge(&home, Some(&host)).unwrap();
    let replacement = tmp.path().join("replacement");
    fs::write(&replacement, b"dummy refreshed credential").unwrap();
    fs::rename(&replacement, &host).unwrap();
    validate_bridge(&home, Some(&host)).unwrap();
    assert_eq!(fs::read(&bridge).unwrap(), b"dummy refreshed credential");
    let wrong_store = validate_bridge(&home, Some(&replacement)).unwrap_err();
    assert!(
        wrong_store.is::<crate::DriverCredentialsUnavailable>(),
        "{wrong_store:#}"
    );
    fs::remove_file(&bridge).unwrap();
    let missing_bridge = validate_bridge(&home, Some(&host)).unwrap_err();
    assert!(
        missing_bridge.is::<crate::DriverCredentialsUnavailable>(),
        "{missing_bridge:#}"
    );
    symlink(&host, &bridge).unwrap();
    fs::write(&host, b"").unwrap();
    assert!(
        validate_bridge(&home, Some(&host))
            .unwrap_err()
            .to_string()
            .contains("nonempty")
    );
    fs::remove_file(&host).unwrap();
    assert!(
        validate_bridge(&home, Some(&host))
            .unwrap_err()
            .to_string()
            .contains("unavailable")
    );
    assert!(
        validate_bridge(&home, None)
            .unwrap_err()
            .to_string()
            .contains("host login keychain is missing")
    );
}

#[test]
fn probe_requires_success_and_authentication_without_echoing_output() {
    let success = std::process::ExitStatus::from_raw(0);
    let failed = std::process::ExitStatus::from_raw(256);
    let authenticated = format!("{AUTHENTICATED} keyring\n");
    verify_probe(success, &authenticated).unwrap();
    let transient = verify_probe(failed, &authenticated).unwrap_err();
    assert!(transient.is::<crate::DriverCredentialsUnavailable>());
    assert!(!crate::is_definite_cli_refusal(
        &admission_result(Err(transient)).unwrap_err()
    ));
    {
        let error = verify_probe(success, "secret sentinel")
            .unwrap_err()
            .context("live posture probe");
        assert!(error.is::<crate::DriverCredentialsUnavailable>());
        let error = format!("{error:#}");
        let error = error.strip_prefix("live posture probe: ").unwrap();
        assert!(error.starts_with(ERROR_PREFIX), "{error}");
        assert!(!error.contains("secret sentinel"));
    }
}

#[test]
fn inventory_does_not_traverse_a_symlinked_library_ancestor() {
    let tmp = tempfile::tempdir().unwrap();
    let host = tmp.path().join("host-library");
    fs::create_dir_all(host.join("Application Support")).unwrap();
    fs::write(host.join("Application Support/host-only-file"), b"private").unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    symlink(&host, home.join("Library")).unwrap();
    let control = tmp.path().join("control");
    record_inventory(&home, &control, "test").unwrap();
    let inventory = fs::read_to_string(control.join("credential-files-test.json")).unwrap();
    assert!(inventory.contains("symlink ancestor; not traversed"));
    assert!(!inventory.contains("host-only-file"));
}

#[test]
fn failed_provisioning_keeps_probe_log_and_fallback_metadata_without_echoing_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let host = tmp.path().join("host");
    let source = host.join(LOGIN_KEYCHAIN_LEAF);
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(source, b"dummy keychain").unwrap();
    let _home = crate::test_support::home_override(&host);
    let homes = tmp.path().join("homes");
    let _guard = super::super::test_environment::env_for_provision_with_live_probe(&homes);
    for status in [0, 1] {
        crate::hook_guards::write_executable(
            &homes.join("bin/agy"),
            &format!(
                "#!/bin/sh\nprintf 'authentication unavailable\\n' >> \"$2\"\nprintf 'secret sentinel' > \"$HOME/.gemini/antigravity-cli/antigravity-oauth-token\"\nprintf 'secret sentinel'\nexit {status}\n"
            ),
        )
        .unwrap();
        let run = format!("probe-failure-{status}");
        let control = homes.join(&run).join("control");
        fs::create_dir_all(&control).unwrap();
        fs::write(
            control.join("agy-models-probe.log"),
            format!("{AUTHENTICATED} keyring\n"),
        )
        .unwrap();
        let workspace = tmp.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let error = super::super::home::provision_agy_home(&workspace, "brief", &run).unwrap_err();
        assert_eq!(error.is::<crate::DriverCredentialsUnavailable>(), status == 0);
        assert_eq!(crate::is_definite_cli_refusal(&error), status == 0);
        let error = format!("{error:#}");
        assert!(
            error.contains(if status == 0 {
                ERROR_PREFIX
            } else {
                "observation inconclusive"
            }),
            "{error}"
        );
        assert!(!error.contains("secret sentinel"));
        let control = homes.join(run).join("control");
        assert_eq!(
            fs::read_to_string(control.join("agy-models-probe.log")).unwrap(),
            "authentication unavailable\n"
        );
        let inventory = fs::read_to_string(control.join("credential-files-after-probe.json")).unwrap();
        assert!(inventory.contains("antigravity-oauth-token"));
        assert!(!inventory.contains("secret sentinel"));
    }
}

#[test]
fn concurrent_homes_keep_only_metadata_and_follow_the_same_live_store() {
    let tmp = tempfile::tempdir().unwrap();
    let host = tmp.path().join("host");
    let source = host.join(LOGIN_KEYCHAIN_LEAF);
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    let _home = crate::test_support::home_override(&host);
    let homes = tmp.path().join("homes");
    let _guard = super::super::test_environment::env_for_provision_with_home_override(&homes);
    fs::write(&source, b"credential contents must never be logged").unwrap();
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    std::thread::scope(|scope| {
        for index in 0..16 {
            let source = &source;
            let workspace = &workspace;
            scope.spawn(move || {
                let runtime =
                    super::super::home::provision_agy_home(workspace, "brief", &format!("run-{index}")).unwrap();
                let home = runtime.process_home;
                let control = runtime.control_dir;
                let state = home.join(".gemini/antigravity-cli");
                fs::create_dir_all(&state).unwrap();
                let fallback = state.join("antigravity-oauth-token");
                fs::write(&fallback, b"fallback contents must never be logged").unwrap();
                fs::set_permissions(&fallback, fs::Permissions::from_mode(0o000)).unwrap();
                // Do not follow an arbitrary tool delegate into another store.
                fs::create_dir_all(home.join(".config")).unwrap();
                symlink(source.parent().unwrap(), home.join(".config/external")).unwrap();
                validate_bridge(&home, Some(source)).unwrap();
                record_inventory(&home, &control, "test").unwrap();
                let evidence = fs::read_to_string(control.join("credential-files-test.json")).unwrap();
                assert!(!evidence.contains("contents must never be logged"));
                let evidence: Value = serde_json::from_str(&evidence).unwrap();
                let entries = evidence["entries"].as_array().unwrap();
                let fallback = entries
                    .iter()
                    .find(|entry| entry["path"] == ".gemini/antigravity-cli/antigravity-oauth-token")
                    .unwrap();
                assert_eq!(fallback["size"], b"fallback contents must never be logged".len());
                assert!(fallback["mtime_unix_seconds"].as_i64().unwrap() > 0);
                assert!(
                    !entries
                        .iter()
                        .any(|entry| entry["path"].as_str().unwrap().starts_with(".config/external/"))
                );
            });
        }
    });
}

#[test]
fn admission_probes_both_agy_variants_in_private_homes_and_recovers() {
    use crate::AgentDriver;
    let tmp = tempfile::tempdir().unwrap();
    let host = tmp.path().join("host");
    let keychain = host.join(LOGIN_KEYCHAIN_LEAF);
    fs::create_dir_all(keychain.parent().unwrap()).unwrap();
    fs::write(&keychain, b"dummy keychain").unwrap();
    let _home = crate::test_support::home_override(&host);
    let homes = tmp.path().join("homes");
    let _fixture = super::super::test_environment::env_for_provision_with_live_probe(&homes);
    let binary = homes.join("bin/agy");
    let _binary = super::super::test_environment::EnvGuard::set_with_lock(
        &[(super::super::AGY_BIN_ENV, binary.to_str().unwrap())],
        None,
    );
    for driver in [
        super::super::AgyDriver::default(),
        super::super::AgyDriver::new(super::super::AgyQuotaGroup::ThirdParty),
    ] {
        driver.check_cli_admission().unwrap();
        let healthy = fs::read_to_string(&binary).unwrap();
        crate::hook_guards::write_executable(
            &binary,
            "#!/bin/sh\necho 'Please sign in to view available models' >&2\nexit 1\n",
        )
        .unwrap();
        assert!(crate::is_definite_cli_refusal(
            &driver.check_cli_admission().unwrap_err()
        ));
        crate::hook_guards::write_executable(&binary, "#!/bin/sh\necho 'DNS lookup failed' >&2\nexit 1\n").unwrap();
        assert!(!crate::is_definite_cli_refusal(
            &driver.check_cli_admission().unwrap_err()
        ));
        crate::hook_guards::write_executable(&binary, &healthy).unwrap();
        fs::remove_file(&keychain).unwrap();
        let error = driver.check_cli_admission().unwrap_err();
        assert!(crate::is_definite_cli_refusal(&error), "{error:#}");
        fs::write(&keychain, b"dummy keychain").unwrap();
        driver.check_cli_admission().unwrap();
    }
    let starts = super::super::test_environment::fake_agy_starts(&homes);
    assert_eq!(starts.len(), 4);
    for start in starts {
        assert_ne!(start["home"].as_str().unwrap(), host.to_str().unwrap());
        assert!(!Path::new(start["home"].as_str().unwrap()).exists());
    }
}
