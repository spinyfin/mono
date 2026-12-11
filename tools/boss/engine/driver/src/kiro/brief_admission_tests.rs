//! Initial-brief admission through the real launcher and Boss's
//! `UserPromptSubmit` hook, against a stand-in CLI that edits the paste the
//! way kiro-cli's composer does.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Output;

use super::home::KiroRuntimeState;
use super::tests::{KiroTestFixture, execute_spawn_plan};
use super::{KIRO_SONNET_MODEL, KiroDriver};
use crate::{AgentDriver, SpawnRequest, WorkerKind, initial_prompt};

struct Launch {
    output: Output,
    runtime: KiroRuntimeState,
    delivery_home: std::path::PathBuf,
}

async fn launch(fx: &KiroTestFixture, run_id: &str, brief: &str) -> Launch {
    let driver = KiroDriver::default();
    let state = driver
        .provision_workspace(&fx.workspace, brief, run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    driver
        .write_permission_config(
            &fx.permission_input(run_id, WorkerKind::Standard, false),
            fx._temp.path(),
        )
        .await
        .unwrap();
    let plan = driver.spawn_invocation(
        SpawnRequest::builder()
            .model(KIRO_SONNET_MODEL)
            .effort("low")
            .non_opus_auto_mode(false)
            .run_id(run_id)
            .build(),
    );
    fs::write(
        driver.agent_rules_destination(&fx.workspace, run_id),
        "# Boss worker rules\n",
    )
    .unwrap();
    driver.attest_worker_rules(run_id).unwrap();
    let output = execute_spawn_plan(&plan, &fx.workspace, &[]);
    Launch {
        output,
        runtime,
        delivery_home: driver.delivery_home(&fx.workspace, run_id),
    }
}

#[tokio::test]
async fn brief_with_crlf_tabs_and_colour_codes_is_admitted_and_starts_the_first_turn() {
    // A revision brief quoting a CRLF, tab-indented, coloured CI log. The
    // composer rewrites all three before the prompt hook sees the text.
    let fx = KiroTestFixture::new(Some("composer_rewrites"), true);
    let brief = "Revision brief\r\nCI log:\r\n\t\u{1b}[1;31mFAILED\u{1b}[0m //tools:foo\r\n";
    let launch = launch(&fx, "run-brief-composer-rewrites", brief).await;

    assert!(
        launch.output.status.success(),
        "exit {:?}\nstderr: {}",
        launch.output.status.code(),
        String::from_utf8_lossy(&launch.output.stderr)
    );
    assert!(initial_prompt::delivered_marker_present(&launch.delivery_home));
    let delivered = fs::read_to_string(launch.runtime.tmp_dir.join("delivered-prompts.txt")).unwrap();
    assert!(
        delivered.contains("Revision brief\nCI log:\n  FAILED //tools:foo"),
        "{delivered:?}"
    );
}

#[tokio::test]
async fn rejected_brief_reports_the_prompt_hook_reason_in_the_launch_failure() {
    // The composer edits the brief in a way Boss cannot anticipate, so the
    // hook is right to refuse it. The launch must fail with the hook's own
    // reason, not a first-turn timeout or Kiro's "See the hook output".
    let fx = KiroTestFixture::new(Some("edits_prompt"), true);
    let brief = "PRIVATE_REJECTED_BRIEF_SENTINEL_5530";
    let launch = launch(&fx, "run-brief-rejected", brief).await;

    let stderr = String::from_utf8_lossy(&launch.output.stderr);
    assert_eq!(launch.output.status.code(), Some(1), "stderr: {stderr}");
    assert!(initial_prompt::delivered_marker_present(&launch.delivery_home));
    let expected = "Boss's UserPromptSubmit hook rejected the initial brief: \
                    prompt digest was not admitted at a confirmed turn boundary (received ";
    assert!(stderr.contains(expected), "stderr: {stderr}");
    assert!(!stderr.contains("timed out"), "stderr: {stderr}");

    // The runner attaches these diagnostics to the execution's error.
    let diagnostics = initial_prompt::startup_failure_diagnostics(&launch.delivery_home).unwrap();
    assert!(diagnostics.contains(expected), "{diagnostics}");
    assert!(
        !diagnostics.contains(brief),
        "rejection must not record prompt text: {diagnostics}"
    );
    assert!(!launch.runtime.tmp_dir.join("delivered-prompts.txt").exists());
}

#[tokio::test]
async fn damaged_admission_state_reports_the_hook_exception_without_prompt_text() {
    for (mode, error_type) in [
        ("corrupt_admission", "JSONDecodeError"),
        ("remove_admission", "FileNotFoundError"),
    ] {
        let fx = KiroTestFixture::new(Some(mode), true);
        let brief = "PRIVATE_DAMAGED_ADMISSION_BRIEF_SENTINEL";
        let launch = launch(&fx, mode, brief).await;
        let stderr = String::from_utf8_lossy(&launch.output.stderr);
        assert_eq!(launch.output.status.code(), Some(1), "{stderr}");
        let diagnostics = initial_prompt::startup_failure_diagnostics(&launch.delivery_home).unwrap();
        let artifact = launch.runtime.control_dir.join("prompt-rejection.json");
        let reason = fs::read_to_string(&artifact).unwrap();
        assert_eq!(fs::metadata(&artifact).unwrap().permissions().mode() & 0o777, 0o600);
        for text in [&*stderr, &diagnostics, &reason] {
            assert!(text.contains(error_type), "{text}");
            assert!(!text.contains(brief), "{text}");
            assert!(!text.contains("timed out"), "{text}");
        }
        assert!(!launch.runtime.tmp_dir.join("delivered-prompts.txt").exists());
    }
}
