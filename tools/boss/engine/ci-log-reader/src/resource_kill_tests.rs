use super::*;
use crate::classifier_window::classifier_log;

fn killed_action(exit: u32) -> String {
    format!(
        "INFO: Analyzed 682 targets.\nERROR: /var/lib/buildkite-agent/builds/agent/mono/tools/boss/cli/BUILD.bazel:343:10: Compiling Rust bin //tools/boss/cli:repo_resolution_test (Rustc) failed: (Exit {exit}): process_wrapper failed: error executing Rustc command (from rust_test rule target //tools/boss/cli:repo_resolution_test)\nINFO: 681 targets succeeded.\nFAILED: Build did NOT complete successfully\n"
    )
}

fn failed(log: String) -> JobEvidence {
    JobEvidence {
        state: "failed".into(),
        exit_status: Some(1),
        log_tail: Some(log),
        ..Default::default()
    }
}

#[test]
fn rustc_sigkill_is_infrastructure_through_the_live_classifier_window() {
    for exit in [9, 137] {
        let log = killed_action(exit);
        let evidence = failed(classifier_log(&log));
        let verdict = classify_job(&evidence);
        assert!(
            matches!(
                &verdict,
                Verdict::Transient {
                    signal: TransientSignal::ResourceKill,
                    ..
                }
            ),
            "{verdict:?}"
        );
        assert_eq!(verdict.summary(), "Bazel action killed (SIGKILL)");
        assert!(verdict.evidence().contains(&format!("(Exit {exit})")));
        assert!(matches!(
            classify_job_with_resource_kills(&evidence, false),
            Verdict::Indeterminate { .. }
        ));
    }
}

#[test]
fn actual_change_defects_veto_resource_kill_retries_in_either_order() {
    for diagnostic in [
        "error[E0308]: mismatched types",
        "error: cannot find macro `missing` in this scope",
        "FAIL: //tools/boss/example:example_test",
        "ERROR: /repo/BUILD.bazel:1:1: no such target '//missing:target'",
        "ERROR: /repo/BUILD.bazel:2:1: Compiling Rust rlib example failed: (Exit 1): process_wrapper failed:",
    ] {
        for log in [
            format!("{diagnostic}\n{}", killed_action(9)),
            format!("{}{diagnostic}\n", killed_action(9)),
        ] {
            assert!(
                matches!(
                    classify_job(&failed(classifier_log(&log))),
                    Verdict::Deterministic { .. }
                ),
                "{diagnostic}"
            );
        }
    }
}

#[test]
fn arbitrary_signal_text_does_not_authorize_retries() {
    for log in [
        "warning: example (Exit 9): process_wrapper failed:",
        "command exited with status 137",
        "FAIL: //example:test (Exit 137)",
    ] {
        assert!(!matches!(
            classify_job(&failed(log.into())),
            Verdict::Transient {
                signal: TransientSignal::ResourceKill,
                ..
            }
        ));
    }
    let log = killed_action(1);
    assert_eq!(classify_job(&failed(log)).summary(), "build action failed");
}

#[test]
fn compiler_diagnostic_outside_the_tail_still_vetoes_a_kill() {
    let log = format!(
        "{}{}error: cannot find macro `missing` in this scope\n{}",
        killed_action(9),
        "INFO: progress\n".repeat(6000),
        "INFO: uploading artifacts\n".repeat(6000)
    );
    assert!(matches!(
        classify_job(&failed(classifier_log(&log))),
        Verdict::Deterministic { .. }
    ));
}
