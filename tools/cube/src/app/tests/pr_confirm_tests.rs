//! The post-push confirm step: what GitHub reports for the PR's head and
//! mergeable state, and what is reported when it has not settled.

use std::time::Duration;

use super::support::{ExpectedCommand, FakeRunner};
use crate::app::pr_confirm::{
    CONFIRM_ENV, ConfirmSettings, Confirmation, DEFAULT_CONFIRM_TIMEOUT, Mergeable, confirm_pr_state, enabled_from_env,
    timeout_from_env,
};

const PUSHED: &str = "1111111111111111111111111111111111111111";
const OLDER: &str = "2222222222222222222222222222222222222222";

fn pr_read(cwd: &std::path::Path, json: &str) -> ExpectedCommand {
    ExpectedCommand::ok(cwd.to_path_buf(), "gh", &["api", "repos/spinyfin/mono/pulls/7"], json)
}

fn pr_json(sha: &str, mergeable: &str, state: &str) -> String {
    format!(r#"{{"head":{{"sha":"{sha}"}},"mergeable":{mergeable},"mergeable_state":"{state}"}}"#)
}

fn confirm(runner: &FakeRunner, timeout: Duration) -> crate::app::pr_confirm::PrConfirmation {
    let cwd = std::env::current_dir().expect("cwd");
    confirm_pr_state(
        runner,
        &cwd,
        "spinyfin/mono",
        7,
        PUSHED,
        ConfirmSettings::for_test(timeout),
    )
}

#[test]
fn reports_head_and_mergeable_when_github_has_both() {
    let cwd = std::env::current_dir().expect("cwd");
    let runner = FakeRunner::new(vec![pr_read(&cwd, &pr_json(PUSHED, "true", "clean"))]);
    let got = confirm(&runner, Duration::from_secs(5));
    runner.assert_exhausted();

    assert_eq!(got.outcome, Confirmation::Confirmed);
    assert!(got.head_confirmed);
    assert_eq!(got.github_head.as_deref(), Some(PUSHED));
    assert_eq!(got.mergeable, Mergeable::Yes);
    assert_eq!(got.merge_state, "clean");
    let fields = got.payload_fields();
    assert_eq!(fields["confirmation"], "confirmed");
    assert_eq!(fields["mergeable"], "mergeable");
    assert_eq!(fields["merge_state"], "clean");
    assert_eq!(fields["github_head"], PUSHED);
    assert_eq!(fields["head_confirmed"], true);
}

#[test]
fn a_conflicting_pr_is_confirmed_as_conflicting() {
    let cwd = std::env::current_dir().expect("cwd");
    let runner = FakeRunner::new(vec![pr_read(&cwd, &pr_json(PUSHED, "false", "dirty"))]);
    let got = confirm(&runner, Duration::from_secs(5));
    runner.assert_exhausted();

    assert_eq!(got.outcome, Confirmation::Confirmed);
    assert_eq!(got.mergeable, Mergeable::Conflicting);
    assert_eq!(got.merge_state, "dirty");
}

#[test]
fn keeps_reading_until_github_reflects_the_head_and_settles_mergeable() {
    let cwd = std::env::current_dir().expect("cwd");
    let runner = FakeRunner::new(vec![
        // GitHub still on the previous head.
        pr_read(&cwd, &pr_json(OLDER, "true", "clean")),
        // New head, mergeable not computed yet.
        pr_read(&cwd, &pr_json(PUSHED, "null", "unknown")),
        pr_read(&cwd, &pr_json(PUSHED, "true", "behind")),
    ]);
    let got = confirm(&runner, Duration::from_secs(30));
    runner.assert_exhausted();

    assert_eq!(got.outcome, Confirmation::Confirmed);
    assert_eq!(got.mergeable, Mergeable::Yes);
    assert_eq!(got.merge_state, "behind");
}

#[test]
fn unsettled_mergeable_at_the_bound_is_reported_unknown() {
    let cwd = std::env::current_dir().expect("cwd");
    let runner = FakeRunner::new(vec![pr_read(&cwd, &pr_json(PUSHED, "null", "unknown"))]);
    let got = confirm(&runner, Duration::ZERO);
    runner.assert_exhausted();

    assert_eq!(got.outcome, Confirmation::TimedOut);
    assert!(got.head_confirmed);
    assert_eq!(got.mergeable, Mergeable::Unknown);
    assert_eq!(got.merge_state, "unknown");
    assert!(got.summary_line().unwrap().contains("not yet computed"));
}

#[test]
fn a_stale_head_at_the_bound_reports_unknown_mergeability_not_the_old_heads() {
    // GitHub reports `mergeable: true` — but for the previous head. That says
    // nothing about the pushed one and must not be passed on as its state.
    let cwd = std::env::current_dir().expect("cwd");
    let runner = FakeRunner::new(vec![pr_read(&cwd, &pr_json(OLDER, "true", "clean"))]);
    let got = confirm(&runner, Duration::ZERO);
    runner.assert_exhausted();

    assert_eq!(got.outcome, Confirmation::TimedOut);
    assert!(!got.head_confirmed);
    assert_eq!(got.github_head.as_deref(), Some(OLDER));
    assert_eq!(got.mergeable, Mergeable::Unknown);
    assert_eq!(got.merge_state, "unknown");
    let fields = got.payload_fields();
    assert_eq!(fields["head_confirmed"], false);
    assert_eq!(fields["mergeable"], "unknown");
}

#[test]
fn an_unreadable_pr_is_an_error_state_with_unknown_mergeability() {
    let cwd = std::env::current_dir().expect("cwd");
    let runner = FakeRunner::new(vec![ExpectedCommand::failing(
        cwd,
        "gh",
        &["api", "repos/spinyfin/mono/pulls/7"],
        "HTTP 502",
    )]);
    let got = confirm(&runner, Duration::from_secs(30));
    runner.assert_exhausted();

    assert_eq!(got.outcome, Confirmation::Failed);
    assert_eq!(got.mergeable, Mergeable::Unknown);
    assert!(got.error.as_deref().unwrap().contains("HTTP 502"));
    assert!(got.summary_line().unwrap().contains("state unknown"));
}

#[test]
fn disabled_makes_no_github_call() {
    let runner = FakeRunner::new(vec![]);
    let cwd = std::env::current_dir().expect("cwd");
    let got = confirm_pr_state(
        &runner,
        &cwd,
        "spinyfin/mono",
        7,
        PUSHED,
        ConfirmSettings {
            enabled: false,
            ..ConfirmSettings::for_test(Duration::from_secs(5))
        },
    );
    runner.assert_exhausted();

    assert_eq!(got.outcome, Confirmation::Disabled);
    assert_eq!(got.payload_fields()["confirmation"], "disabled");
    assert!(got.summary_line().is_none());
}

#[test]
fn kill_switch_only_turns_off_on_an_explicit_off_value() {
    assert!(enabled_from_env(None));
    for on in ["1", "true", "on", "yes", "", "anything"] {
        assert!(enabled_from_env(Some(on)), "{on:?} must leave the step on");
    }
    for off in ["0", "false", "OFF", " no "] {
        assert!(!enabled_from_env(Some(off)), "{off:?} must turn the step off");
    }
    assert_eq!(CONFIRM_ENV, "CUBE_PR_CONFIRM");
}

#[test]
fn timeout_override_is_a_positive_number_of_seconds() {
    assert_eq!(timeout_from_env(None), DEFAULT_CONFIRM_TIMEOUT);
    assert_eq!(timeout_from_env(Some("90")), Duration::from_secs(90));
    for bad in ["0", "-3", "soon", ""] {
        assert_eq!(timeout_from_env(Some(bad)), DEFAULT_CONFIRM_TIMEOUT, "{bad:?}");
    }
}

#[test]
fn a_stalled_request_uses_the_remaining_deadline_and_reports_unknown() {
    use crate::app::errors::{CubeError, Result};
    use crate::command_runner::{CommandInvocation, CommandRunner};

    struct Stalled;
    impl CommandRunner for Stalled {
        fn run(&self, _: &CommandInvocation) -> Result<String> {
            panic!("confirmation must not make an unbounded request");
        }

        fn run_with_timeout(&self, invocation: &CommandInvocation, timeout: Duration) -> Result<String> {
            assert_eq!(invocation.program, "gh");
            assert!(timeout > Duration::ZERO && timeout <= Duration::from_secs(5));
            Err(CubeError::CommandTimedOut {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                timeout_secs: timeout.as_secs(),
            })
        }
    }
    let got = confirm_pr_state(
        &Stalled,
        &std::env::current_dir().unwrap(),
        "spinyfin/mono",
        7,
        PUSHED,
        ConfirmSettings::for_test(Duration::from_secs(5)),
    );
    assert_eq!(got.outcome, Confirmation::TimedOut);
    assert!(!got.head_confirmed);
    assert_eq!(got.mergeable, Mergeable::Unknown);
    assert!(got.summary_line().unwrap().contains("mergeable unknown"));
}

#[test]
fn expiry_between_reads_preserves_the_confirmed_head_without_another_request() {
    let cwd = std::env::current_dir().unwrap();
    let runner = FakeRunner::new(vec![pr_read(&cwd, &pr_json(PUSHED, "null", "unknown"))]);
    let got = confirm_pr_state(
        &runner,
        &cwd,
        "spinyfin/mono",
        7,
        PUSHED,
        ConfirmSettings {
            enabled: true,
            timeout: Duration::from_millis(10),
            interval: Duration::from_secs(1),
        },
    );
    runner.assert_exhausted();
    assert_eq!(got.outcome, Confirmation::TimedOut);
    assert!(got.head_confirmed);
    assert_eq!(got.github_head.as_deref(), Some(PUSHED));
    assert_eq!(got.mergeable, Mergeable::Unknown);
}
