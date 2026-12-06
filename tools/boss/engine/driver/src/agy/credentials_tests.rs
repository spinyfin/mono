use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;

#[test]
fn credential_owner_serializes_host_refresh_and_isolates_concurrent_workers() {
    let tmp = tempfile::tempdir().unwrap();
    let helper = tmp.path().join("credential_owner.py");
    fs::write(&helper, OWNER_SCRIPT).unwrap();
    let mut command = std::process::Command::new("python3");
    command
        .args(["-c", include_str!("credential_owner_tests.py")])
        .arg(helper);
    let output = super::super::environment::run_agy_bounded(&mut command, std::time::Duration::from_secs(60)).unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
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
    assert!(validate_bridge(&home, Some(&replacement)).is_err());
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
    for (status, log) in [(failed, authenticated.as_str()), (success, "secret sentinel")] {
        let error = verify_probe(status, log).unwrap_err().to_string();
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
        let error = format!("{error:#}");
        assert!(error.contains(ERROR_PREFIX), "{error}");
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
