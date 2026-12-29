//! Verify every `bossctl` command moved to the engine API produces identical
//! output with `client_operator_api` on and off against one fixture, and never
//! falls back to `state.db` on `UNIMPLEMENTED` or a missing API socket.

use std::path::{Path, PathBuf};

use boss_engine::work::{
    CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus, SubmitWorkerProposalInput, WorkDb,
};
use boss_protocol::{
    Confidence, CreateProjectInput, EffortLevel, ProjectPlan, ProjectPlanEntry, ProjectPlanProposalPayload,
    ProposalKind, ProposalState, TaskKind,
};
use boss_work_db_fixtures::WorkDbFixtures;
use bossctl_test_support::engine::{Engine, bind_dummy_frontend, bossctl, bossctl_with_home};
use bossctl_test_support::review_fixture::{self, DOC_ARTIFACT_OTHER_HOST, DOC_ARTIFACT_SLUG, ReviewFixture};
use tokio_stream::wrappers::UnixListenerStream;

mod hosts_switch_parity;

fn seed_fixture(dir: &Path) -> (WorkDb, String, String) {
    let db = WorkDb::open(dir.join("state.db")).unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Switch Parity")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let project_with_plan = db
        .fixture_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project with plan".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let with_plan = db
        .list_tasks(&product.id, Some(&project_with_plan.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .unwrap();
    let project_without_plan = db
        .fixture_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project without plan".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let without_plan = db
        .list_tasks(&product.id, Some(&project_without_plan.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(with_plan.id.clone())
                .kind(ExecutionKind::ProjectDesign)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/42', pr_head_sha = 'abcdef123456' WHERE id = ?1",
            [&with_plan.id],
        )
        .unwrap();
    let plan = ProjectPlan {
        entries: vec![ProjectPlanEntry {
            target_repo_remote_url: None,
            handle: Some("foundation".into()),
            title: "Operator API foundation".into(),
            kind: TaskKind::ProjectTask,
            deliverables: vec!["Caller policy".into(), "Shared client".into()],
            likely_changed_files: vec!["tools/boss/bossctl/src/api_client.rs".into()],
            estimated_changed_files: 30,
            estimated_changed_lines: 1450,
            generated_deletions: None,
            effort: EffortLevel::Large,
            reasoning: "Shared foundation".into(),
            description: "First slice".into(),
            ordinal: Some(1),
            deferred: false,
        }],
        edges: Vec::new(),
        merge_order_hints: Vec::new(),
        confidence: Confidence::High,
        notes: "Parity fixture".into(),
    };
    let payload = ProjectPlanProposalPayload {
        design_task_id: with_plan.id.clone(),
        submitted_execution_id: execution.id.clone(),
        pr_url: Some("https://github.com/spinyfin/mono/pull/42".into()),
        pr_head_sha: Some("abcdef123456".into()),
        plan,
    };
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &with_plan.id,
            kind: ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: "parity-plan-1",
        })
        .unwrap()
        .unwrap();
    assert_eq!(submitted.proposal.state, ProposalState::Applied);
    (db, with_plan.id, without_plan.id)
}

async fn run_bossctl(frontend_socket: &Path, state_root: &Path, task_id: &str, json: bool) -> std::process::Output {
    let mut args = vec!["--socket-path", frontend_socket.to_str().unwrap()];
    if json {
        args.push("--json");
    }
    args.extend([
        "work",
        "project-plan",
        task_id,
        "--state-root",
        state_root.to_str().unwrap(),
    ]);
    bossctl(&args, &[]).await
}

#[tokio::test]
async fn project_plan_output_matches_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (db, with_plan, without_plan) = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), db).await;

    for (task_id, json) in [
        (with_plan.as_str(), false),
        (with_plan.as_str(), true),
        (without_plan.as_str(), false),
        (without_plan.as_str(), true),
    ] {
        engine.set_switch(true);
        let reads_before_on = engine.reads();
        let on = run_bossctl(&engine.frontend, dir.path(), task_id, json).await;
        assert!(
            on.status.success(),
            "on stderr: {}",
            String::from_utf8_lossy(&on.stderr)
        );
        assert_eq!(engine.reads(), reads_before_on + 1);

        engine.set_switch(false);
        let reads_before_off = engine.reads();
        let off = run_bossctl(&engine.frontend, dir.path(), task_id, json).await;
        assert!(
            off.status.success(),
            "off stderr: {}",
            String::from_utf8_lossy(&off.stderr)
        );
        assert_eq!(engine.reads(), reads_before_off, "the kill switch must refuse the call");

        assert_eq!(on.status.code(), off.status.code());
        assert_eq!(
            String::from_utf8_lossy(&on.stdout),
            String::from_utf8_lossy(&off.stdout),
            "stdout mismatch for task_id={task_id} json={json}"
        );
    }

    engine.stop().await;
}

#[tokio::test]
async fn project_plan_unresolvable_id_matches_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _with_plan, _without_plan) = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), db).await;

    for (id, expected) in [
        ("T-999999", "could not resolve id T-999999"),
        ("", "invalid design_task_id"),
    ] {
        for json in [false, true] {
            engine.set_switch(true);
            let on = run_bossctl(&engine.frontend, dir.path(), id, json).await;
            assert!(
                !on.status.success(),
                "on stderr: {}",
                String::from_utf8_lossy(&on.stderr)
            );
            assert!(on.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&on.stderr).contains(expected),
                "on stderr: {}",
                String::from_utf8_lossy(&on.stderr)
            );

            engine.set_switch(false);
            let off = run_bossctl(&engine.frontend, dir.path(), id, json).await;
            assert!(
                !off.status.success(),
                "off stderr: {}",
                String::from_utf8_lossy(&off.stderr)
            );
            assert!(off.stdout.is_empty());

            assert_eq!(on.status.code(), off.status.code());
            assert_eq!(on.stderr, off.stderr, "stderr mismatch for id={id:?} json={json}");
        }
    }

    engine.stop().await;
}

#[tokio::test]
async fn socket_and_state_overrides_select_one_engine_or_are_refused() {
    let engine_dir = tempfile::tempdir().unwrap();
    let (db, with_plan, _without_plan) = seed_fixture(engine_dir.path());
    let engine = Engine::start(engine_dir.path(), db).await;
    // A different database, with no engine beside it and none of the plans.
    let other = tempfile::tempdir().unwrap();
    let other_db = other.path().join("state.db");
    drop(WorkDb::open(other_db.clone()).unwrap());

    let socket = engine.frontend.to_str().unwrap();
    let engine_root = engine_dir.path().to_str().unwrap();
    let other_root = other.path().to_str().unwrap();
    let other_socket = other.path().join("engine.sock");
    let command = ["work", "project-plan", with_plan.as_str()];
    let stderr = |output: &std::process::Output| String::from_utf8_lossy(&output.stderr).into_owned();

    let socket_only = bossctl(&[["--socket-path", socket].as_slice(), &command].concat(), &[]).await;
    assert!(socket_only.status.success(), "{}", stderr(&socket_only));
    assert_eq!(engine.reads(), 1);

    // --state-root alone picks the engine in that directory, over the environment.
    let root_args = [command.as_slice(), &["--state-root", engine_root]].concat();
    let root_only = bossctl(&root_args, &[("BOSS_SOCKET_PATH", &other_socket)]).await;
    assert!(root_only.status.success(), "{}", stderr(&root_only));
    assert_eq!(engine.reads(), 2);
    assert_eq!(root_only.stdout, socket_only.stdout);

    // BOSS_DB_PATH must not silently answer from the live state.db when it
    // names a different file beside the engine's socket.
    let backup_db = engine_dir.path().join("backup.db");
    drop(WorkDb::open(backup_db.clone()).unwrap());
    let backup_only = bossctl(&command, &[("BOSS_DB_PATH", backup_db.as_path())]).await;
    assert!(!backup_only.status.success() && backup_only.stdout.is_empty());
    assert!(
        stderr(&backup_only).contains("--socket-path"),
        "{}",
        stderr(&backup_only)
    );
    assert_eq!(engine.reads(), 2, "a refused command must not reach the engine");

    let no_engine = bossctl(&[command.as_slice(), &["--state-root", other_root]].concat(), &[]).await;
    assert!(!no_engine.status.success() && no_engine.stdout.is_empty());
    assert!(
        stderr(&no_engine).contains("no engine socket"),
        "{}",
        stderr(&no_engine)
    );

    let flags_conflict = [
        ["--socket-path", socket].as_slice(),
        &command,
        &["--state-root", other_root],
    ]
    .concat();
    let database_conflict = [["--socket-path", socket].as_slice(), &command].concat();
    for on in [true, false] {
        engine.set_switch(on);
        for (args, env) in [
            (&flags_conflict, None),
            (&database_conflict, Some(("BOSS_DB_PATH", other_db.as_path()))),
        ] {
            let output = bossctl(args, env.as_slice()).await;
            assert!(!output.status.success() && output.stdout.is_empty());
            assert!(stderr(&output).contains("conflicting targets"), "{}", stderr(&output));
        }
    }
    assert_eq!(engine.reads(), 2, "a refused command must not reach the engine");

    engine.stop().await;
}

#[tokio::test]
async fn unknown_operation_returns_unimplemented_without_db_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, with_plan, _without_plan) = seed_fixture(dir.path());
    let frontend = dir.path().join("engine.sock");
    let grpc = dir.path().join("engine.grpc.sock");
    let frontend_task = bind_dummy_frontend(&frontend).await;

    // Serve an empty gRPC router to simulate an older engine without WorkCatalogService.
    let listener = tokio::net::UnixListener::bind(&grpc).unwrap();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_routes(tonic::service::Routes::builder().routes())
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );

    let output = run_bossctl(&frontend, dir.path(), &with_plan, true).await;
    assert!(!output.status.success(), "expected UNIMPLEMENTED failure");
    assert!(output.stdout.is_empty(), "must not fall back to state.db");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("the running engine is older than this bossctl; restart it"),
        "unexpected stderr: {stderr}"
    );

    server.abort();
    frontend_task.abort();
}

#[tokio::test]
async fn missing_api_socket_reports_clear_error_without_db_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, with_plan, _without_plan) = seed_fixture(dir.path());
    let frontend = dir.path().join("engine.sock");
    let grpc: PathBuf = dir.path().join("engine.grpc.sock");
    let frontend_task = bind_dummy_frontend(&frontend).await;

    let output = run_bossctl(&frontend, dir.path(), &with_plan, false).await;
    assert!(!output.status.success(), "expected missing-API-socket failure");
    assert!(output.stdout.is_empty(), "must not fall back to state.db");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(frontend.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains(grpc.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("missing or unavailable"), "{stderr}");

    frontend_task.abort();
}

/// Run `bossctl [--json] <command> --state-root <dir>`.
async fn run_read(dir: &Path, command: &[&str], json: bool) -> std::process::Output {
    let mut args = Vec::new();
    if json {
        args.push("--json");
    }
    args.extend(command);
    args.extend(["--state-root", dir.to_str().unwrap()]);
    bossctl(&args, &[]).await
}

/// Require the same stdout, stderr and exit code with the switch on and off,
/// for both output forms, and that only the switch-on run reaches the engine.
async fn assert_parity(engine: &Engine, dir: &Path, command: &[&str], succeeds: bool) {
    for json in [false, true] {
        engine.set_switch(true);
        let before_on = engine.reads();
        let on = run_read(dir, command, json).await;
        assert!(engine.reads() > before_on, "{command:?} did not reach the engine");

        engine.set_switch(false);
        let before_off = engine.reads();
        let off = run_read(dir, command, json).await;
        assert_eq!(engine.reads(), before_off, "the kill switch must refuse {command:?}");

        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        assert_eq!(on.status.success(), succeeds, "{command:?}: {}", text(&on.stderr));
        assert_eq!(on.status.code(), off.status.code(), "{command:?} json={json}");
        assert_eq!(text(&on.stdout), text(&off.stdout), "stdout of {command:?} json={json}");
        assert_eq!(text(&on.stderr), text(&off.stderr), "stderr of {command:?} json={json}");
    }
}

async fn review_engine(dir: &Path) -> (Engine, ReviewFixture) {
    let fixture = review_fixture::seed(dir);
    let engine = Engine::start(dir, fixture.db.clone()).await;
    (engine, fixture)
}

/// Compare both output forms of `command` with output recorded from the
/// database-reading `bossctl`.
async fn assert_recorded(command: &[&str], fixture_args: fn(&ReviewFixture) -> Vec<String>, recorded: &str) {
    let dir = tempfile::tempdir().unwrap();
    let (engine, fixture) = review_engine(dir.path()).await;
    let extra = fixture_args(&fixture);
    let full: Vec<&str> = command
        .iter()
        .copied()
        .chain(extra.iter().map(String::as_str))
        .collect();
    let mut actual = String::new();
    for json in [false, true] {
        let output = run_read(dir.path(), &full, json).await;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        actual.push_str(if json { "--- json\n" } else { "--- text\n" });
        actual.push_str(&fixture.normalize(&String::from_utf8_lossy(&output.stdout)));
    }
    if actual != recorded {
        println!("{actual}");
        panic!("output of {full:?} differs from the recorded snapshot");
    }
    engine.stop().await;
}

#[tokio::test]
async fn review_show_keeps_its_recorded_output() {
    assert_recorded(
        &["review", "show"],
        |fixture| vec![fixture.task_id.clone()],
        include_str!("snapshots/review_show.txt"),
    )
    .await;
}

#[tokio::test]
async fn comments_list_keeps_its_recorded_output() {
    assert_recorded(
        &["comments", "list", "--include-resolved"],
        |_| Vec::new(),
        include_str!("snapshots/comments_list.txt"),
    )
    .await;
}

#[tokio::test]
async fn review_show_is_the_same_with_the_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, fixture) = review_engine(dir.path()).await;
    let task = fixture.task_id.as_str();
    assert_parity(&engine, dir.path(), &["review", "show", task], true).await;
    for unknown in ["task_missing", "typo"] {
        assert_parity(&engine, dir.path(), &["review", "show", unknown], false).await;
    }
    engine.stop().await;
}

#[tokio::test]
async fn review_batches_is_the_same_with_the_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, fixture) = review_engine(dir.path()).await;
    let task = fixture.task_id.as_str();
    assert_parity(&engine, dir.path(), &["review", "batches", task], true).await;
    assert_parity(&engine, dir.path(), &["review", "batches", task, "--reports"], true).await;
    for unknown in ["task_missing", "typo"] {
        assert_parity(&engine, dir.path(), &["review", "batches", unknown], false).await;
    }
    engine.stop().await;
}

#[tokio::test]
async fn review_report_is_the_same_with_the_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, fixture) = review_engine(dir.path()).await;
    for (id, succeeds) in [
        (fixture.reported_member_id.as_str(), true),
        (fixture.report_proposal_id.as_str(), true),
        (fixture.pending_member_id.as_str(), false),
        (fixture.blocked_proposal_id.as_str(), false),
        ("typo", false),
    ] {
        assert_parity(&engine, dir.path(), &["review", "report", id], succeeds).await;
    }
    engine.stop().await;
}

#[tokio::test]
async fn review_live_batches_is_the_same_with_the_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _fixture) = review_engine(dir.path()).await;
    assert_parity(&engine, dir.path(), &["review", "live-batches"], true).await;
    assert_parity(&engine, dir.path(), &["review", "live-batches", "--reports"], true).await;
    engine.stop().await;
}

#[tokio::test]
async fn review_stats_is_the_same_with_the_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _fixture) = review_engine(dir.path()).await;
    for args in [
        &[][..],
        &["--product", "review-parity"],
        &["--product", "no-such-product"],
        &["--since", "1700000750", "--until", "1700000900"],
    ] {
        let command = [&["review", "stats"][..], args].concat();
        assert_parity(&engine, dir.path(), &command, true).await;
    }
    engine.stop().await;
}

#[tokio::test]
async fn comments_list_is_the_same_with_the_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, fixture) = review_engine(dir.path()).await;
    for args in [
        &[][..],
        &["--include-resolved"],
        &["--task", fixture.task_id.as_str()],
        &["--artifact", DOC_ARTIFACT_SLUG],
        &["--artifact", DOC_ARTIFACT_OTHER_HOST],
        &["--intent", "question"],
        &["--awaiting-answer"],
        &["--awaiting-answer", "--older-than", "1h"],
    ] {
        let command = [&["comments", "list"][..], args].concat();
        assert_parity(&engine, dir.path(), &command, true).await;
    }
    engine.stop().await;
}

#[tokio::test]
async fn comments_show_is_the_same_with_the_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, fixture) = review_engine(dir.path()).await;
    for (id, succeeds) in [
        (fixture.question_comment_id.as_str(), true),
        (fixture.resolved_comment_id.as_str(), true),
        ("typo", false),
    ] {
        assert_parity(&engine, dir.path(), &["comments", "show", id], succeeds).await;
    }
    engine.stop().await;
}

#[tokio::test]
async fn comments_runs_is_the_same_with_the_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, fixture) = review_engine(dir.path()).await;
    for (id, succeeds) in [
        (fixture.question_comment_id.as_str(), true),
        (fixture.resolved_comment_id.as_str(), true),
        ("typo", false),
    ] {
        assert_parity(&engine, dir.path(), &["comments", "runs", id], succeeds).await;
    }
    engine.stop().await;
}
