use super::*;

use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;

const PARK_FLAG: &str = "park_until_wake";

async fn start_engine() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start(dir.path(), db).await;
    (dir, engine)
}

async fn run_cmd(engine: &Engine, command: &[&str]) -> std::process::Output {
    let socket = engine.frontend.to_str().unwrap();
    let mut args = vec!["--socket-path", socket];
    args.extend_from_slice(command);
    bossctl(&args, &[]).await
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn assert_ok(output: &std::process::Output, command: &[&str]) {
    assert!(output.status.success(), "{command:?} failed: {}", stderr(output));
}

struct Hit {
    reads: usize,
    legacy: usize,
}

fn hits(engine: &Engine) -> Hit {
    Hit {
        reads: engine.reads(),
        legacy: engine.legacy_operator(),
    }
}

async fn assert_api(engine: &Engine, command: &[&str]) -> std::process::Output {
    let before = hits(engine);
    let output = run_cmd(engine, command).await;
    assert_ok(&output, command);
    assert!(
        engine.reads() > before.reads,
        "{command:?} must hit the operator API (reads {} -> {})",
        before.reads,
        engine.reads()
    );
    assert_eq!(
        engine.legacy_operator(),
        before.legacy,
        "{command:?} must not use the older frontend socket"
    );
    output
}

async fn assert_legacy(engine: &Engine, command: &[&str]) -> std::process::Output {
    let before = hits(engine);
    let output = run_cmd(engine, command).await;
    assert_ok(&output, command);
    assert_eq!(
        engine.reads(),
        before.reads,
        "{command:?} must not hit the operator API while the switch is off"
    );
    assert!(
        engine.legacy_operator() > before.legacy,
        "{command:?} must use the older frontend socket (legacy {} -> {})",
        before.legacy,
        engine.legacy_operator()
    );
    output
}

const COMMANDS: &[&[&str]] = &[
    &["flags", "list"],
    &["flags", "set", PARK_FLAG, "on"],
    &["flags", "unset", PARK_FLAG],
    &["dispatch", "traffic-split"],
    &["dispatch", "traffic-split", "--claude", "100"],
    &["dispatch", "traffic-split", "--level", "grok=a_lot"],
    &["dispatch", "pacing"],
    &["dispatch", "pacing", "claude", "--cap", "4"],
    &["dispatch", "bedrock-concurrency"],
    &["dispatch", "bedrock-concurrency", "--set", "3"],
    &["review", "start", "--pr", "42", "--repo", "example/repo"],
    &["review", "drivers"],
    &["review", "drivers", "set", "agy", "claude"],
    &["merge-clicks"],
];

#[tokio::test]
async fn flags_traffic_review_and_merge_clicks_go_through_the_api() {
    let (_dir, engine) = start_engine().await;
    for command in COMMANDS {
        let output = assert_api(&engine, command).await;
        match command {
            ["flags", "list"] => {
                assert!(
                    stdout(&output).contains(CLIENT_OPERATOR_API_FLAG),
                    "{}",
                    stdout(&output)
                );
            }
            ["review", "start", ..] => {
                assert!(
                    stdout(&output).contains("admitted review batch batch-example"),
                    "{}",
                    stdout(&output)
                );
            }
            ["review", "drivers"] => {
                assert!(
                    stdout(&output).contains("Pre-merge review drivers:"),
                    "{}",
                    stdout(&output)
                );
            }
            ["dispatch", "bedrock-concurrency"] => {
                assert!(
                    stdout(&output).contains("Bedrock maximum workers:"),
                    "{}",
                    stdout(&output)
                );
            }
            _ => {}
        }
    }
    engine.stop().await;
}

#[tokio::test]
async fn flags_traffic_review_and_merge_clicks_use_the_older_socket_when_the_switch_is_off() {
    let (_dir, engine) = start_engine().await;
    engine.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
    assert!(!engine.flags.is_enabled(CLIENT_OPERATOR_API_FLAG));
    for command in COMMANDS {
        let output = assert_legacy(&engine, command).await;
        if matches!(command, ["flags", "list"]) {
            assert!(
                stdout(&output).contains(CLIENT_OPERATOR_API_FLAG),
                "{}",
                stdout(&output)
            );
        }
    }
    engine.stop().await;
}

#[tokio::test]
async fn flags_set_turns_the_operator_api_back_on_while_it_is_off() {
    let (_dir, engine) = start_engine().await;
    engine.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
    assert!(!engine.flags.is_enabled(CLIENT_OPERATOR_API_FLAG));

    let turned_on = assert_legacy(&engine, &["flags", "set", CLIENT_OPERATOR_API_FLAG, "on"]).await;
    assert!(stdout(&turned_on).contains("off -> on"), "{}", stdout(&turned_on));
    assert!(engine.flags.is_enabled(CLIENT_OPERATOR_API_FLAG));

    let listed = assert_api(&engine, &["flags", "list"]).await;
    assert!(
        stdout(&listed).contains(CLIENT_OPERATOR_API_FLAG),
        "{}",
        stdout(&listed)
    );
    engine.stop().await;
}

#[tokio::test]
async fn flags_set_turns_the_operator_api_off_and_reports_the_change() {
    for json in [false, true] {
        let (_dir, engine) = start_engine().await;
        assert!(engine.flags.is_enabled(CLIENT_OPERATOR_API_FLAG));
        let before = hits(&engine);
        let mut command = vec!["flags", "set", CLIENT_OPERATOR_API_FLAG, "off"];
        if json {
            command.insert(0, "--json");
        }
        let output = run_cmd(&engine, &command).await;
        assert_ok(&output, &command);
        if json {
            let change: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(change["name"], CLIENT_OPERATOR_API_FLAG);
            assert_eq!(change["previous"], true);
            assert_eq!(change["enabled"], false);
            assert_eq!(change["overridden"], true);
        } else {
            assert!(
                stdout(&output).contains("client_operator_api: on -> off"),
                "{}",
                stdout(&output)
            );
        }
        assert!(!engine.flags.is_enabled(CLIENT_OPERATOR_API_FLAG));
        assert_eq!(engine.reads(), before.reads + 2, "list then mutation use the API");
        assert_eq!(
            engine.legacy_operator(),
            before.legacy + 1,
            "only the after snapshot uses the older socket"
        );
        assert_legacy(&engine, &["flags", "list"]).await;
        engine.stop().await;
    }
}

#[tokio::test]
async fn flags_traffic_review_do_not_fall_back_when_api_is_missing_or_unimplemented() {
    let dir = tempfile::tempdir().unwrap();
    let frontend = dir.path().join("engine.sock");
    let grpc = dir.path().join("engine.grpc.sock");
    let frontend_task = bind_dummy_frontend(&frontend).await;
    let commands: &[&[&str]] = &[
        &["flags", "list"],
        &["dispatch", "traffic-split"],
        &["dispatch", "pacing", "claude", "--cap", "4"],
        &["dispatch", "bedrock-concurrency"],
        &["review", "start", "--pr", "42"],
        &["review", "drivers"],
        &["merge-clicks"],
    ];
    for unimplemented in [false, true] {
        let server = if unimplemented {
            let listener = tokio::net::UnixListener::bind(&grpc).unwrap();
            Some(tokio::spawn(
                tonic::transport::Server::builder()
                    .add_routes(tonic::service::Routes::builder().routes())
                    .serve_with_incoming(UnixListenerStream::new(listener)),
            ))
        } else {
            None
        };
        for command in commands {
            let mut args = vec!["--socket-path", frontend.to_str().unwrap()];
            args.extend_from_slice(command);
            let output = bossctl(&args, &[]).await;
            assert!(
                !output.status.success() && output.stdout.is_empty(),
                "{command:?} unimplemented={unimplemented}: {}",
                stderr(&output)
            );
            let err = stderr(&output);
            assert!(
                err.contains(if unimplemented {
                    "older than this bossctl"
                } else {
                    "missing or unavailable"
                }),
                "{command:?} unimplemented={unimplemented}: {err}"
            );
        }
        if let Some(server) = server {
            server.abort();
        }
        let _ = std::fs::remove_file(&grpc);
    }
    frontend_task.abort();
}

#[tokio::test]
async fn refused_settings_changes_preserve_command_prefixes_without_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start_with_settings_refusal(dir.path(), db, true).await;
    let cases: &[(&[&str], &str)] = &[
        (&["flags", "set", PARK_FLAG, "on"], "feature flag change refused"),
        (&["flags", "unset", PARK_FLAG], "feature flag change refused"),
        (
            &["dispatch", "traffic-split", "--claude", "100"],
            "driver traffic split request refused",
        ),
        (
            &["dispatch", "traffic-split", "--level", "grok=a_lot"],
            "driver traffic split request refused",
        ),
        (
            &["dispatch", "pacing", "claude", "--cap", "4"],
            "driver traffic split request refused",
        ),
        (
            &["dispatch", "bedrock-concurrency", "--set", "3"],
            "driver traffic split request refused",
        ),
    ];
    for (command, prefix) in cases {
        let before = hits(&engine);
        let output = run_cmd(&engine, command).await;
        assert_eq!(output.status.code(), Some(1), "{command:?}: {}", stderr(&output));
        assert!(
            stderr(&output).contains(&format!("{prefix}: interactive admission required")),
            "{command:?}: {}",
            stderr(&output)
        );
        assert!(engine.reads() > before.reads, "refusal must come from the API");
        assert_eq!(engine.legacy_operator(), before.legacy, "a refusal must not fall back");
    }
    engine.stop().await;
}
