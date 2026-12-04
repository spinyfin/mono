//! Exercise the actual entry points without invoking an authenticated vendor CLI.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const BINARIES: [&str; 3] = ["AGY_RULES_PROBE", "AGY_PROGRESSION_PROBE", "AGY_QUOTA_PROBE"];

#[test]
fn every_binary_rejects_extra_arguments_before_creating_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    for binary in BINARIES {
        for tail in [
            vec!["unexpected"],
            vec!["--model"],
            vec!["--model", "claude-opus-5-5-low", "unexpected"],
            vec!["--scratch", "unexpected"],
        ] {
            let evidence = tmp.path().join("must-not-exist");
            let output = Command::new(std::env::var(binary).unwrap())
                .arg(&evidence)
                .args(tail)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{binary}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("usage:"));
            assert!(
                !evidence.exists(),
                "{binary} created evidence before rejecting arguments"
            );
        }
    }
}

#[test]
fn model_selection_keeps_private_roots_and_cannot_bypass_binary_checks() {
    let tmp = tempfile::tempdir().unwrap();
    for binary in BINARIES {
        let evidence = tmp.path().join(binary);
        let unrelated = tmp.path().join("unrelated");
        let output = Command::new(std::env::var(binary).unwrap())
            .arg(&evidence)
            .args(["--model", "claude-opus-5-5-low"])
            .env("BOSS_AGY_BIN", tmp.path().join("missing-vendor"))
            .env("BOSS_AGY_HOMES_DIR", &unrelated)
            .env("BOSS_WORKER_TRANSCRIPTS_ROOT", &unrelated)
            .env("BOSS_AGY_SKIP_BINARY_ASSERT", "1")
            .env("BOSS_AGY_SKIP_POSTURE_ASSERT", "1")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("agy CLI is not installed"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::metadata(&evidence).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(evidence.join("homes").is_dir());
        assert!(!unrelated.exists());
        let identity = fs::read_to_string(evidence.join("model-selection.json")).unwrap();
        assert!(identity.contains("claude-opus-5-5-low"));
        assert!(identity.contains("unobserved"));
    }
}
