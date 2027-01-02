//! Control commands preserve output and status while changing transport.
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_work_db::WorkDb;
use bossctl_test_support::engine::{Engine, bossctl};

#[tokio::test]
async fn control_commands_and_wait_exit_codes_match_on_both_transports() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::start(dir.path(), WorkDb::open(dir.path().join("state.db")).unwrap()).await;
    let commands: &[(&[&str], i32)] = &[
        (&["agents", "stop", "Data"], 0),
        (&["agents", "hold", "Data", "--reason", "inspection"], 0),
        (&["agents", "release-hold", "Data"], 0),
        (&["agents", "reap", "Data"], 0),
        (&["agents", "focus", "Data"], 0),
        (&["agents", "send", "Data", "continue"], 0),
        (&["agents", "send", "Data", "refuse"], 1),
        (&["agents", "interrupt", "Data"], 0),
        (&["agents", "retire-pane", "Riker"], 0),
        (&["agents", "launch", "task_control"], 0),
        (&["agents", "launch", "task_control", "--wait-for-slot"], 0),
        (&["probe", "Data", "continue", "--urgent"], 0),
        (&["probe", "Data", "continue", "--no-interrupt"], 0),
        (&["probe", "Data", "fail"], 1),
        (&["probe", "Data", "refuse"], 1),
        (&["work", "start", "task_control"], 0),
        (&["work", "cancel", "exec_control"], 0),
        (&["work", "clear-predecessor", "task_control"], 0),
        (&["executions", "cancel", "exec_control", "--reason", "obsolete"], 0),
        (&["executions", "cancel", "--work-item", "task_control"], 0),
        (&["reveal", "task_control"], 0),
        (&["reveal", "ambiguous"], 1),
        (&["open", "notes.md"], 0),
        (&["work", "wait", "exec_control"], 0),
        (&["work", "wait", "exec_control_failed"], 1),
        (&["work", "wait", "exec_control_ready", "--timeout", "1"], 3),
        (&["work", "wait", "exec_control_missing"], 4),
        (&["work", "wait", "exec_control_ready", "--until-not", "queued"], 5),
        (&["work", "wait", "task_control", "--until-not", "queued"], 5),
    ];
    for (command, expected_code) in commands {
        for json in [false, true] {
            let mut args = vec!["--socket-path", engine.frontend.to_str().unwrap()];
            if json {
                args.push("--json");
            }
            args.extend_from_slice(command);
            engine.flags.set(CLIENT_OPERATOR_API_FLAG, true).unwrap();
            let on = bossctl(&args, &[]).await;
            let api = engine.take_api_inspection_requests();
            let legacy = engine.take_legacy_inspection_requests();
            assert!(!api.is_empty(), "no API request: {command:?}");
            assert!(
                legacy.is_empty(),
                "unexpected frontend request: {command:?}: {legacy:?}"
            );
            assert_eq!(
                on.status.code(),
                Some(*expected_code),
                "{command:?}: {}",
                String::from_utf8_lossy(&on.stderr)
            );

            engine.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
            let off = bossctl(&args, &[]).await;
            assert!(engine.take_api_inspection_requests().is_empty(), "{command:?}");
            let legacy = engine.take_legacy_inspection_requests();
            assert!(!legacy.is_empty(), "no fallback: {command:?}");
            assert_eq!(off.status.code(), on.status.code(), "{command:?}");
            assert_eq!(
                String::from_utf8_lossy(&off.stdout),
                String::from_utf8_lossy(&on.stdout),
                "{command:?}"
            );
            assert_eq!(
                String::from_utf8_lossy(&off.stderr),
                String::from_utf8_lossy(&on.stderr),
                "{command:?}"
            );
            // Every submitted request, including non-default flags and resolved
            // references, must arrive unchanged on the other transport.
            if !command.contains(&"--timeout") {
                assert_eq!(legacy, api, "{command:?}");
            }
        }
    }
    engine.stop().await;
}
