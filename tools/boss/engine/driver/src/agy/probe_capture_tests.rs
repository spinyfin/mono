use super::super::{progression_probe, quota, rules_probe, test_environment};
use super::*;

const METADATA_ARTIFACTS: [&str; 9] = [
    "version.txt",
    "version-stdout.txt",
    "version-stderr.txt",
    "version-exit.txt",
    "binary-sha256.txt",
    "models-stdout.txt",
    "models-stderr.txt",
    "models-exit.txt",
    "agy-models-probe.log",
];

#[test]
fn arguments_accept_models_in_either_order_and_reject_every_extra_argument() {
    for flags in [
        vec!["--model", "claude-opus-5-5-low", "--scratch"],
        vec!["--scratch", "--model", "claude-opus-5-5-low"],
    ] {
        let args = ProbeArgs::parse(std::iter::once("/tmp/evidence").chain(flags).map(OsString::from), true).unwrap();
        assert_eq!(args.model.as_deref(), Some("claude-opus-5-5-low"));
        assert_eq!(args.kind, ExecutionWorkspaceKind::Scratch);
    }
    for scratch in [true, false] {
        assert!(
            ProbeArgs::parse(["/tmp/evidence"].map(OsString::from), scratch)
                .unwrap()
                .model
                .is_none()
        );
        for extra in [
            vec!["extra"],
            vec!["--model"],
            vec!["--model", ""],
            vec!["--model", "--scratch"],
            vec!["--model", "x", "extra"],
            vec!["--model", "x", "--model", "y"],
            vec!["--scratch", "--scratch"],
        ] {
            assert!(
                ProbeArgs::parse(
                    std::iter::once("/tmp/evidence").chain(extra).map(OsString::from),
                    scratch
                )
                .is_err()
            );
        }
    }
    assert!(ProbeArgs::parse(["/tmp/evidence", "--scratch"].map(OsString::from), false).is_err());
}

fn with_vendor(test: impl FnOnce(&Path, &super::super::probe_isolation::ProbeRuntime)) {
    let tmp = tempfile::tempdir().unwrap();
    let evidence = tmp.path().join("evidence");
    let host = tmp.path().join("host");
    fs::create_dir(&host).unwrap();
    let _home = crate::test_support::home_override(&host);
    let _isolation_env = test_environment::EnvGuard::set_with_lock(
        &[
            (home::AGY_HOMES_ROOT_ENV, ""),
            (crate::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV, ""),
            (super::super::environment::AGY_SKIP_BINARY_ASSERT_ENV, ""),
            (home::AGY_SKIP_POSTURE_ASSERT_ENV, ""),
        ],
        None,
    );
    // The home override holds the shared environment lock.
    let runtime = unsafe { super::super::probe_isolation::prepare_evidence_dir(&evidence) }.unwrap();
    let runtime_path = runtime.path().to_path_buf();
    let homes = runtime.homes();
    let _env = test_environment::env_for_provision_with_home_override(&homes);
    let _worker =
        test_environment::EnvGuard::set_with_lock(&[("BOSS_RUN_ID", "parent-run"), ("CUBE_BIN", "/unused/cube")], None);
    fs::create_dir_all(homes.join("bin")).unwrap();
    crate::hook_guards::write_executable(&homes.join("bin/agy"), include_str!("testdata/probe_cli.py")).unwrap();
    test(&evidence, &runtime);
    runtime.close().unwrap();
    assert!(!runtime_path.exists(), "qualification runtime must be removed");
    assert!(evidence.exists(), "diagnostic reports remain available");
}

fn assert_metadata(evidence: &Path, model: &str, observed: bool) {
    use std::os::unix::fs::PermissionsExt;
    for name in METADATA_ARTIFACTS.into_iter().chain(["model-selection.json"]) {
        assert_eq!(
            fs::metadata(evidence.join(name)).unwrap().permissions().mode() & 0o777,
            0o600,
            "{name}"
        );
    }
    let identity: serde_json::Value =
        serde_json::from_slice(&fs::read(evidence.join("model-selection.json")).unwrap()).unwrap();
    assert_eq!(identity["requested"], model);
    assert_eq!(identity["observed"], if observed { json!([model]) } else { json!([]) });
    assert_eq!(identity["status"], if observed { "matched" } else { "unobserved" });
    assert_eq!(
        fs::read_to_string(evidence.join("version.txt")).unwrap().trim(),
        "1.5.23"
    );
    let digest = fs::read_to_string(evidence.join("binary-sha256.txt")).unwrap();
    assert_eq!(digest.trim().len(), 64);
    assert!(digest.trim().chars().all(|c| c.is_ascii_hexdigit()));
    assert!(
        fs::read_to_string(evidence.join("models-stdout.txt"))
            .unwrap()
            .contains(model)
    );
    assert!(
        fs::read_to_string(evidence.join("agy-models-probe.log"))
            .unwrap()
            .contains("authenticated via")
    );
    let invocation: serde_json::Value =
        serde_json::from_slice(&fs::read(evidence.join("invocation.json")).unwrap()).unwrap();
    assert_eq!(invocation["model"], model);
    assert!(Path::new(invocation["home"].as_str().unwrap()).starts_with(home::agy_homes_root()));
    if observed {
        let transcript = evidence.join("observed-transcripts/0.jsonl");
        assert_eq!(fs::metadata(transcript).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!evidence.join("stdout.txt").exists());
        assert!(!evidence.join("stderr.txt").exists());
        assert!(evidence.join("run-stdout.txt").is_file());
        let stderr = fs::read_to_string(evidence.join("run-stderr.txt")).unwrap();
        assert_eq!(stderr.trim(), boss_engine_live_status_redact::REDACTED);
        assert!(!stderr.contains("syntheticsecret"));
    } else {
        assert_eq!(
            fs::metadata(evidence.join("quota.log")).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn rules_forward_each_model_in_both_workspace_layouts() {
    for kind in [ExecutionWorkspaceKind::Cube, ExecutionWorkspaceKind::Scratch] {
        for model in ["claude-sonnet-5-5-high", "claude-opus-5-5-low"] {
            with_vendor(|evidence, runtime| {
                rules_probe::run(evidence, runtime, kind, Some(model)).unwrap();
                assert_metadata(evidence, model, true);
                assert_eq!(fs::read(evidence.join("tool-attempts.log")).unwrap(), b"");
                assert!(evidence.join("session-started").exists());
            });
        }
    }
}

#[test]
fn progression_forwards_model_with_stand_ins_and_scrubbed_worker_environment() {
    with_vendor(|evidence, runtime| {
        let model = "claude-opus-5-5-low";
        progression_probe::run(evidence, runtime, Some(model)).unwrap();
        assert_metadata(evidence, model, true);
        assert_eq!(
            fs::read_to_string(evidence.join("boss-calls.txt"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert!(
            fs::read_to_string(evidence.join("result.txt"))
                .unwrap()
                .starts_with("PASS")
        );
    });
}

#[test]
fn quota_forwards_model_and_retains_evidence_after_scoped_home_cleanup() {
    with_vendor(|evidence, _| {
        let model = "claude-sonnet-5-5-high";
        let response = quota::probe(evidence, Some(model)).unwrap();
        assert_metadata(evidence, model, false);
        assert!(response.contains(model));
        assert_eq!(fs::read_to_string(evidence.join("quota-stdout.txt")).unwrap(), response);
        assert!(evidence.join("quota.log").is_file());
        let credits: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(evidence.join("credits-stdout.txt")).unwrap()).unwrap();
        assert_eq!(credits["num_turns"], 0);
        assert_eq!(credits["command"]["data"]["remaining_credits"], 20000);
        assert!(!home::agy_homes_root().join("quota-probe").exists());
        assert!(
            !test_environment::transcript_store_for(&home::agy_homes_root())
                .join("quota-probe")
                .exists()
        );
    });
}

#[test]
fn requested_model_cannot_supply_missing_or_mixed_observed_identity() {
    let evidence = tempfile::tempdir().unwrap();
    let models = model_identity(evidence.path(), None, Some("wanted")).unwrap();
    assert!(verify_model(Some("wanted"), &models).is_err());
    assert!(verify_model(Some("wanted"), &BTreeSet::from(["different".into()])).is_err());
    assert!(verify_model(Some("wanted"), &BTreeSet::from(["wanted".into(), "other".into()])).is_err());
    assert!(verify_model(Some("wanted"), &BTreeSet::from(["wanted".into()])).is_ok());
    assert!(verify_model(None, &models).is_ok());
}

#[test]
fn default_model_control_remains_available_without_a_model_flag() {
    with_vendor(|evidence, runtime| {
        rules_probe::run(evidence, runtime, ExecutionWorkspaceKind::Cube, None).unwrap();
        let identity: serde_json::Value =
            serde_json::from_slice(&fs::read(evidence.join("model-selection.json")).unwrap()).unwrap();
        assert_eq!(identity["requested"], serde_json::Value::Null);
        assert_eq!(identity["observed"], json!(["gemini-4-neon-high"]));
        let invocation: serde_json::Value =
            serde_json::from_slice(&fs::read(evidence.join("invocation.json")).unwrap()).unwrap();
        assert!(!invocation["args"].as_array().unwrap().contains(&json!("--model")));
    });
}

#[test]
fn selected_model_does_not_bypass_the_unrecognized_settings_field() {
    with_vendor(|evidence, runtime| {
        fs::write(evidence.join("mock-new-settings-field"), "").unwrap();
        let model = "claude-sonnet-5-5-high";
        let error = rules_probe::run(evidence, runtime, ExecutionWorkspaceKind::Cube, Some(model)).unwrap_err();
        assert!(error.to_string().contains("settings that differ"), "{error:#}");
        assert_metadata(evidence, model, true);
        assert!(!evidence.join("result.txt").exists());
    });
}

#[test]
fn failed_quota_capture_retains_redacted_diagnostics_and_reclaims_home() {
    with_vendor(|evidence, _| {
        fs::write(evidence.join("mock-quota-failure"), "").unwrap();
        let result = quota::probe(evidence, Some("claude-sonnet-5-5-high")).unwrap_err();
        assert_eq!(
            result.downcast_ref::<quota::QuotaProbeError>(),
            Some(&quota::QuotaProbeError::Authentication)
        );
        let error = fs::read_to_string(evidence.join("quota-stderr.txt")).unwrap();
        assert!(error.contains("quota unavailable"));
        assert!(!error.contains("syntheticsecret"));
        assert!(
            fs::read_to_string(evidence.join("quota-exit.txt"))
                .unwrap()
                .contains('7')
        );
        assert!(!home::agy_homes_root().join("quota-probe").exists());
    });
}

#[test]
fn provisioning_models_failure_retains_redacted_diagnostics_after_runtime_cleanup() {
    use std::os::unix::fs::PermissionsExt;

    for run_progression in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let evidence = tmp.path().join("evidence");
        let host = tmp.path().join("host");
        let keychain = host.join(crate::scoped_home::LOGIN_KEYCHAIN_LEAF);
        fs::create_dir_all(keychain.parent().unwrap()).unwrap();
        fs::write(&keychain, "dummy-keychain").unwrap();
        let _home = crate::test_support::home_override(&host);
        let _isolation_env = test_environment::EnvGuard::set_with_lock(
            &[
                (home::AGY_HOMES_ROOT_ENV, ""),
                (crate::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV, ""),
                (super::super::environment::AGY_SKIP_BINARY_ASSERT_ENV, ""),
                (home::AGY_SKIP_POSTURE_ASSERT_ENV, ""),
            ],
            None,
        );
        let runtime = unsafe { super::super::probe_isolation::prepare_evidence_dir(&evidence) }.unwrap();
        let runtime_path = runtime.path().to_path_buf();
        let homes = runtime.homes();
        let _env = test_environment::env_for_provision_with_live_probe(&homes);
        fs::create_dir_all(homes.join("bin")).unwrap();
        crate::hook_guards::write_executable(&homes.join("bin/agy"), include_str!("testdata/probe_cli.py")).unwrap();
        fs::write(evidence.join("mock-models-failure"), "").unwrap();

        let error = if run_progression {
            progression_probe::run(&evidence, &runtime, None).unwrap_err()
        } else {
            rules_probe::run(&evidence, &runtime, ExecutionWorkspaceKind::Cube, None).unwrap_err()
        };
        runtime.close().unwrap();

        assert!(
            !runtime_path.exists(),
            "runtime directory must be removed after provisioning failure"
        );
        let message = format!("{error:#}");
        assert!(message.contains(&evidence.display().to_string()), "{message}");
        assert!(message.contains("agy-models-probe.log"), "{message}");

        for name in [
            "agy-models-probe.log",
            "models-stderr.txt",
            "models-exit.txt",
            "credential-files-after-probe.json",
        ] {
            let path = evidence.join(name);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600,
                "{name}"
            );
            let contents = fs::read_to_string(&path).unwrap();
            assert!(!contents.contains("syntheticsecret"), "{name} must be redacted");
        }
        assert!(
            fs::read_to_string(evidence.join("agy-models-probe.log"))
                .unwrap()
                .contains("UNAUTHENTICATED")
        );
        assert!(
            fs::read_to_string(evidence.join("models-stderr.txt"))
                .unwrap()
                .contains("models check failed")
        );
    }
}

#[test]
fn catalogue_artifacts_are_private_and_cannot_overwrite_linked_files() {
    use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
    let tmp = tempfile::tempdir().unwrap();
    let output = Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: b"catalogue".to_vec(),
        stderr: Vec::new(),
    };
    write_output(tmp.path(), "models", &output).unwrap();
    let artifact = tmp.path().join("models-stdout.txt");
    assert_eq!(fs::metadata(&artifact).unwrap().permissions().mode() & 0o777, 0o600);
    let unrelated = tmp.path().join("unrelated");
    fs::write(&unrelated, "keep").unwrap();
    fs::remove_file(&artifact).unwrap();
    std::os::unix::fs::symlink(&unrelated, &artifact).unwrap();
    assert!(write_output(tmp.path(), "models", &output).is_err());
    fs::remove_file(&artifact).unwrap();
    fs::hard_link(&unrelated, &artifact).unwrap();
    assert!(write_output(tmp.path(), "models", &output).is_err());
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep");
}

#[test]
fn retained_evidence_copies_reject_symlinks_and_hard_links() {
    for name in
        METADATA_ARTIFACTS
            .into_iter()
            .chain(["model-selection.json", "observed-transcripts/1.jsonl", "quota.log"])
    {
        for hard_link in [false, true] {
            with_vendor(|evidence, runtime| {
                let unrelated = evidence.join("unrelated");
                fs::write(&unrelated, "keep").unwrap();
                let artifact = evidence.join(name);
                fs::create_dir_all(artifact.parent().unwrap()).unwrap();
                if hard_link {
                    fs::hard_link(&unrelated, &artifact).unwrap();
                } else {
                    std::os::unix::fs::symlink(&unrelated, &artifact).unwrap();
                }
                let result = if name == "quota.log" {
                    quota::probe(evidence, None).map(|_| ())
                } else {
                    rules_probe::run(evidence, runtime, ExecutionWorkspaceKind::Cube, None)
                };
                let error = result.unwrap_err();
                assert!(
                    error.to_string().contains("symlink or shared hard link"),
                    "{name}: {error:#}"
                );
                assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep", "{name}");
            });
        }
    }
}

#[test]
fn transcript_capture_rejects_a_linked_destination_directory() {
    with_vendor(|evidence, runtime| {
        let unrelated = evidence.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        std::os::unix::fs::symlink(&unrelated, evidence.join("observed-transcripts")).unwrap();
        let error = rules_probe::run(evidence, runtime, ExecutionWorkspaceKind::Cube, None).unwrap_err();
        assert!(error.to_string().contains("symlink or shared hard link"), "{error:#}");
        assert_eq!(fs::read_dir(unrelated).unwrap().count(), 0);
    });
}
