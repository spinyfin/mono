//! Verify switched `bossctl` commands produce identical output with
//! `client_operator_api` on and off against one fixture, and never fall back
//! to `state.db` or the legacy socket on `UNIMPLEMENTED` or a missing API socket.

use std::path::{Path, PathBuf};

use boss_engine::attachments::{AttachmentStore, IngestedImage};
use boss_engine::driver::codex::{CodexRuntimeState, codex_homes_root};
use boss_engine::work::{
    CreateExecutionInput, CreateProductInput, CreateRunInput, ExecutionKind, ExecutionStatus, SubmitAttachmentInput,
    SubmitWorkerProposalInput, WorkDb,
};
use boss_protocol::{
    AttachmentMediaType, Confidence, CreateChoreInput, CreateProjectInput, EffortLevel, MetricLiveEntry, ProjectPlan,
    ProjectPlanEntry, ProjectPlanProposalPayload, ProposalKind, ProposalState, RequestExecutionInput, TaskKind,
};
use boss_work_db_fixtures::WorkDbFixtures;
use bossctl_test_support::engine::{Engine, bind_dummy_frontend, bossctl, bossctl_with_home};
use bossctl_test_support::review_fixture::{self, DOC_ARTIFACT_OTHER_HOST, DOC_ARTIFACT_SLUG, ReviewFixture};
use tokio_stream::wrappers::UnixListenerStream;

mod hosts_switch_parity;

struct SeededFixture {
    db: WorkDb,
    with_plan: String,
    without_plan: String,
    execution_id: String,
    proposal_id: String,
}

fn seed_fixture(dir: &Path) -> SeededFixture {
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
    let failed_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(with_plan.id.clone())
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    db.create_run(
        CreateRunInput::builder()
            .execution_id(failed_exec.id.clone())
            .agent_id("worker-1")
            .status("failed")
            .error_text("pre-start run error")
            .build(),
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO task_status_audit (work_item_id, property, old_value, new_value, actor, basis, changed_at, detail)
             VALUES (?1, 'reconciliation', 'running', 'orphaned', 'engine', 'reconcile', '1700000000', 'reconciled parity row')",
            [&with_plan.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO work_attachments (
                 id, execution_id, work_item_id, caption, content_digest,
                 media_type, pixel_width, pixel_height, size_bytes, source_name,
                 created_at, reclaimed_at
             ) VALUES ('atc_parity_1', ?1, ?2, 'Parity shot', 'digest1', 'png', 800, 600, 2048, 'shot.png', '1700000010', NULL)",
            [&execution.id, &with_plan.id],
        )
        .unwrap();
    SeededFixture {
        db,
        with_plan: with_plan.id,
        without_plan: without_plan.id,
        execution_id: execution.id,
        proposal_id: submitted.proposal.id,
    }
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
    let fx = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), fx.db).await;

    for (task_id, json) in [
        (fx.with_plan.as_str(), false),
        (fx.with_plan.as_str(), true),
        (fx.without_plan.as_str(), false),
        (fx.without_plan.as_str(), true),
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
    let fx = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), fx.db).await;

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
async fn executions_proposals_attachments_and_transcript_match_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let fx = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), fx.db).await;
    let socket = engine.frontend.to_str().unwrap();
    let root = dir.path().to_str().unwrap();

    let db_cases: Vec<Vec<String>> = vec![
        vec!["work", "executions", &fx.with_plan, "--state-root", root],
        vec!["--json", "work", "executions", &fx.with_plan, "--state-root", root],
        vec!["work", "executions", &fx.without_plan, "--state-root", root],
        vec!["work", "proposals", "list", "--state-root", root],
        vec![
            "--json",
            "work",
            "proposals",
            "list",
            "--work-item-id",
            &fx.with_plan,
            "--kind",
            "project_plan",
            "--limit",
            "10",
            "--state-root",
            root,
        ],
        vec!["work", "proposals", "show", &fx.proposal_id, "--state-root", root],
        vec![
            "--json",
            "work",
            "proposals",
            "show",
            &fx.proposal_id,
            "--state-root",
            root,
        ],
        vec!["attachments", "list", "--state-root", root],
        vec![
            "--json",
            "attachments",
            "list",
            "--work-item",
            &fx.with_plan,
            "--state-root",
            root,
        ],
        vec![
            "attachments",
            "list",
            "--work-item",
            &fx.without_plan,
            "--state-root",
            root,
        ],
    ]
    .into_iter()
    .map(|args| args.into_iter().map(str::to_owned).collect())
    .collect();

    for case in &db_cases {
        let mut full = vec!["--socket-path", socket];
        full.extend(case.iter().map(String::as_str));

        engine.set_switch(true);
        let reads_before_on = engine.reads();
        let on = bossctl(&full, &[]).await;
        assert!(
            on.status.success(),
            "{case:?} on stderr: {}",
            String::from_utf8_lossy(&on.stderr)
        );
        assert_eq!(engine.reads(), reads_before_on + 1, "{case:?} must hit gRPC handler");

        engine.set_switch(false);
        let reads_before_off = engine.reads();
        let off = bossctl(&full, &[]).await;
        assert!(
            off.status.success(),
            "{case:?} off stderr: {}",
            String::from_utf8_lossy(&off.stderr)
        );
        assert_eq!(
            engine.reads(),
            reads_before_off,
            "{case:?} must bypass gRPC handler when switch off"
        );

        assert_eq!(on.status.code(), off.status.code(), "{case:?}");
        assert_eq!(
            String::from_utf8_lossy(&on.stdout),
            String::from_utf8_lossy(&off.stdout),
            "stdout mismatch for {case:?}"
        );
    }

    let transcript_cases: Vec<Vec<&str>> = vec![
        vec!["agents", "transcript", &fx.execution_id],
        vec!["--json", "agents", "transcript", &fx.execution_id],
        vec![
            "agents",
            "transcript",
            &fx.execution_id,
            "--format",
            "markdown",
            "--no-tools",
        ],
        vec![
            "--json",
            "agents",
            "transcript",
            &fx.execution_id,
            "--format",
            "markdown",
            "--no-tools",
        ],
        vec![
            "agents",
            "transcript",
            &fx.execution_id,
            "--format",
            "jsonl",
            "--lines",
            "2",
        ],
        vec![
            "--json",
            "agents",
            "transcript",
            &fx.execution_id,
            "--format",
            "jsonl",
            "--lines",
            "2",
        ],
    ];

    for case in &transcript_cases {
        let mut full = vec!["--socket-path", socket];
        full.extend(case.iter().copied());

        engine.set_switch(true);
        let reads_before_on = engine.reads();
        let legacy_before_on = engine.legacy_transcripts();
        let on = bossctl(&full, &[]).await;
        assert!(
            on.status.success(),
            "{case:?} on stderr: {}",
            String::from_utf8_lossy(&on.stderr)
        );
        assert_eq!(engine.reads(), reads_before_on + 1, "{case:?} must hit gRPC handler");
        assert_eq!(
            engine.legacy_transcripts(),
            legacy_before_on,
            "{case:?} must not use legacy TailRunTranscript"
        );

        engine.set_switch(false);
        let reads_before_off = engine.reads();
        let legacy_before_off = engine.legacy_transcripts();
        let off = bossctl(&full, &[]).await;
        assert!(
            off.status.success(),
            "{case:?} off stderr: {}",
            String::from_utf8_lossy(&off.stderr)
        );
        assert_eq!(
            engine.reads(),
            reads_before_off,
            "{case:?} must bypass gRPC handler when switch off"
        );
        assert_eq!(
            engine.legacy_transcripts(),
            legacy_before_off + 1,
            "{case:?} must use legacy TailRunTranscript when switch off"
        );

        assert_eq!(on.status.code(), off.status.code(), "{case:?}");
        assert_eq!(
            String::from_utf8_lossy(&on.stdout),
            String::from_utf8_lossy(&off.stdout),
            "stdout mismatch for {case:?}"
        );
    }

    engine.stop().await;
}

#[tokio::test]
async fn moved_read_errors_match_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let fx = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), fx.db).await;
    for command in [
        vec!["work", "executions", "typo"],
        vec!["work", "proposals", "list", "--work-item-id", "typo"],
        vec!["work", "proposals", "show", "prp_missing"],
        vec!["attachments", "list", "--work-item", "typo"],
    ] {
        assert_parity(&engine, dir.path(), &command, false).await;
    }
    for json in [false, true] {
        let command = &["agents", "transcript", "run_missing"];
        engine.set_switch(true);
        let before = engine.reads();
        let on = run_cli(&engine.frontend, command, json).await;
        assert_eq!(engine.reads(), before + 1);
        engine.set_switch(false);
        let before = engine.legacy_transcripts();
        let off = run_cli(&engine.frontend, command, json).await;
        assert_eq!(engine.legacy_transcripts(), before + 1);
        assert!(!on.status.success());
        assert_eq!(on.status.code(), off.status.code());
        assert_eq!(on.stdout, off.stdout);
        assert_eq!(on.stderr, off.stderr);
    }
    engine.stop().await;
}

#[tokio::test]
async fn socket_and_state_overrides_select_one_engine_or_are_refused() {
    let engine_dir = tempfile::tempdir().unwrap();
    let fx = seed_fixture(engine_dir.path());
    let with_plan = fx.with_plan;
    let engine = Engine::start(engine_dir.path(), fx.db).await;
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
    let fx = seed_fixture(dir.path());
    let with_plan = fx.with_plan;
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
    let fx = seed_fixture(dir.path());
    let with_plan = fx.with_plan;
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
fn seed_stored_metrics(db: &WorkDb) {
    for (name, value) in [("demo.counter", 5_i64), ("demo.other", 2)] {
        db.connect()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO metrics_counter (name, value, updated_at_ms, description) VALUES (?1, ?2, 1, 'demo counter')",
                rusqlite::params![name, value],
            )
            .unwrap();
    }
    db.connect()
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO metrics_gauge (name, value, observed_at_ms, description) VALUES ('demo.gauge', 6, 1, 'demo gauge')",
            [],
        )
        .unwrap();
}

fn seed_live_metrics(engine: &Engine) {
    *engine.live_metrics.lock().unwrap() = vec![
        MetricLiveEntry {
            name: "demo.counter".into(),
            description: "demo counter".into(),
            kind: "counter".into(),
            value: 5,
            timestamp_ms: 1,
            stale: false,
        },
        MetricLiveEntry {
            name: "demo.gauge".into(),
            description: "demo gauge".into(),
            kind: "gauge".into(),
            value: 6,
            timestamp_ms: 1,
            stale: false,
        },
    ];
}

fn seed_usage_and_host(db: &WorkDb) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    db.insert_github_api_calls(&[
        boss_engine::work::GithubApiCallRow {
            started_at_ms: now - 2_000,
            caller: "merge_poller".into(),
            api: "graphql".into(),
            verb: "api graphql".into(),
            endpoint: "graphql".into(),
            outcome: "ok".into(),
            duration_ms: 5,
            points_cost: Some(10),
            points_remaining: Some(4_000),
            points_limit: Some(5_000),
            reset_at_ms: None,
        },
        boss_engine::work::GithubApiCallRow {
            started_at_ms: now - 1_000,
            caller: "merge_poller".into(),
            api: "graphql".into(),
            verb: "api graphql".into(),
            endpoint: "graphql".into(),
            outcome: "ok".into(),
            duration_ms: 5,
            points_cost: Some(15),
            points_remaining: Some(3_990),
            points_limit: Some(5_000),
            reset_at_ms: None,
        },
    ])
    .unwrap();
    db.host_load_insert(&boss_engine::host_load::HostSample {
        ts_ms: 100,
        load_avg_1m: Some(1.0),
        ..boss_engine::host_load::HostSample::default()
    })
    .unwrap();
}

fn seed_old_execution(db: &WorkDb, label: &str) {
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name(format!("Retention {label}"))
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let task = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id)
                .name(format!("Old execution {label}"))
                .autostart(false)
                .build(),
        )
        .unwrap();
    let execution = db
        .request_execution(RequestExecutionInput::builder().work_item_id(task.id).build())
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'abandoned', created_at = '1', started_at = NULL WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
}

/// Seed one attachment and one Codex driver home that the default sweep
/// policies consider expired. The returned guard owns the home directory.
fn seed_sweepable_data(db: &WorkDb, state_root: &Path) -> tempfile::TempDir {
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Retention sweeps")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let task = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id)
                .name("Old sweepable data")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let execution = db
        .request_execution(RequestExecutionInput::builder().work_item_id(task.id.clone()).build())
        .unwrap();

    // The CLI subprocess and the in-process engine share TMPDIR, so both
    // accept a home under this root.
    let homes_root = codex_homes_root();
    std::fs::create_dir_all(&homes_root).unwrap();
    let home = tempfile::tempdir_in(homes_root).unwrap();
    std::fs::write(home.path().join("history.jsonl"), b"history").unwrap();
    let state = CodexRuntimeState {
        codex_home: home.path().to_path_buf(),
        auth_source_path: state_root.join("auth.json"),
        auth_fingerprint: "fingerprint".into(),
        auth_policy: "SnapshotWithRefreshAdoption".into(),
    }
    .to_driver_runtime_state();
    db.set_driver_runtime_state(&execution.id, Some(&state)).unwrap();

    let attachment = db
        .submit_work_attachment(SubmitAttachmentInput {
            execution_id: &execution.id,
            work_item_id: &task.id,
            image: &IngestedImage {
                content_digest: "expired_digest".into(),
                media_type: AttachmentMediaType::Png,
                pixel_width: 10,
                pixel_height: 10,
                size_bytes: 4,
                source_name: "shot.png".into(),
            },
            caption: "",
        })
        .unwrap()
        .unwrap()
        .attachment;
    AttachmentStore::under_state_root(state_root)
        .write_blob("expired_digest", AttachmentMediaType::Png, b"data")
        .unwrap();
    let connection = db.connect().unwrap();
    connection
        .execute(
            "UPDATE work_executions SET status = 'abandoned', created_at = '1', finished_at = '1', started_at = NULL WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE work_attachments SET created_at = '1' WHERE id = ?1",
            [&attachment.id],
        )
        .unwrap();
    home
}

async fn run_cli(frontend: &Path, args: &[&str], json: bool) -> std::process::Output {
    let mut all = vec!["--socket-path", frontend.to_str().unwrap()];
    if json {
        all.push("--json");
    }
    all.extend_from_slice(args);
    bossctl(&all, &[]).await
}

fn normalized_json(output: &std::process::Output, drop: &[&str]) -> String {
    let mut value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    if let Some(object) = value.as_object_mut() {
        for key in drop {
            object.remove(*key);
        }
    }
    value.to_string()
}

fn normalized_host_text(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.starts_with("Host load — latest sample"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn stored_metrics_and_usage_reads_match_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    seed_stored_metrics(&db);
    seed_usage_and_host(&db);
    let engine = Engine::start(dir.path(), db).await;

    let commands: &[&[&str]] = &[
        &["metrics", "list"],
        &["metrics", "list", "--prefix", "demo."],
        &["metrics", "show", "demo.counter"],
        &["metrics", "show", "missing"],
        &["metrics", "github"],
        &["metrics", "host"],
    ];
    for command in commands {
        for json in [false, true] {
            let mut outputs = Vec::new();
            for on in [true, false] {
                engine.set_switch(on);
                let before = engine.reads();
                let mut args = command.to_vec();
                args.extend(["--state-root", dir.path().to_str().unwrap()]);
                let output = run_cli(&engine.frontend, &args, json).await;
                assert!(
                    output.status.success(),
                    "{command:?} json={json} on={on}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(engine.reads(), before + usize::from(on), "{command:?}");
                let normalized = match *command {
                    ["metrics", "github"] if json => normalized_json(&output, &["since_epoch_ms"]),
                    ["metrics", "github"] => String::from_utf8_lossy(&output.stdout).into_owned(),
                    ["metrics", "host"] if json => normalized_json(&output, &["window", "current_age_ms"]),
                    ["metrics", "host"] => normalized_host_text(&output),
                    _ => String::from_utf8_lossy(&output.stdout).into_owned(),
                };
                outputs.push(normalized);
            }
            assert_eq!(outputs[0], outputs[1], "{command:?} json={json}");
        }
    }
    engine.stop().await;
}

#[tokio::test]
async fn live_metrics_and_reset_match_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    seed_stored_metrics(&db);
    let engine = Engine::start(dir.path(), db.clone()).await;

    for command in [
        &["metrics", "show", "--live", "demo.counter"][..],
        &["metrics", "show", "--live", "missing"][..],
        &["metrics", "reset", "demo.counter"][..],
        &["metrics", "reset", "--all"][..],
    ] {
        for json in [false, true] {
            let mut outputs = Vec::new();
            for on in [true, false] {
                seed_stored_metrics(&db);
                seed_live_metrics(&engine);
                engine.set_switch(on);
                let output = run_cli(&engine.frontend, command, json).await;
                assert!(
                    output.status.success(),
                    "{command:?} json={json} on={on}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                outputs.push(String::from_utf8_lossy(&output.stdout).into_owned());
            }
            assert_eq!(outputs[0], outputs[1], "{command:?} json={json}");
        }
    }
    engine.stop().await;
}

#[tokio::test]
async fn live_metrics_show_ignores_boss_db_path_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let other_db = other_dir.path().join("state.db");
    let _other = WorkDb::open(other_db.clone()).unwrap();
    let engine = Engine::start(dir.path(), db.clone()).await;

    let mut outputs = Vec::new();
    for on in [true, false] {
        seed_live_metrics(&engine);
        engine.set_switch(on);
        let output = bossctl(
            &[
                "--socket-path",
                engine.frontend.to_str().unwrap(),
                "--json",
                "metrics",
                "show",
                "--live",
                "demo.counter",
            ],
            &[("BOSS_DB_PATH", other_db.as_path())],
        )
        .await;
        assert!(
            output.status.success(),
            "on={on}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        outputs.push(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    assert_eq!(outputs[0], outputs[1]);
    engine.stop().await;
}

#[tokio::test]
async fn prune_and_sweeps_match_with_either_switch_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    seed_old_execution(&db, "prune");
    let _codex_home = seed_sweepable_data(&db, dir.path());
    let engine = Engine::start(dir.path(), db).await;

    let commands: &[&[&str]] = &[
        &["executions", "prune", "--keep-per-work-item", "0", "--dry-run"],
        &["attachments", "sweep", "--dry-run"],
        &["codex-homes", "sweep", "--dry-run"],
        &["grok-homes", "sweep", "--dry-run"],
        &["agy-homes", "sweep", "--dry-run"],
    ];
    for command in commands {
        for json in [false, true] {
            engine.set_switch(true);
            engine.set_retention_switch(true);
            let before = engine.retention_calls.lock().unwrap().len();
            let mut args = command.to_vec();
            args.extend(["--state-root", dir.path().to_str().unwrap()]);
            let on = run_cli(&engine.frontend, &args, json).await;
            assert!(
                on.status.success(),
                "{command:?} json={json}: {}",
                String::from_utf8_lossy(&on.stderr)
            );
            assert_eq!(engine.retention_calls.lock().unwrap().len(), before + 1);
            if json {
                let report: serde_json::Value = serde_json::from_slice(&on.stdout).unwrap();
                let nonzero: &[&str] = match command[0] {
                    "executions" => &["deleted"],
                    "attachments" => &["scanned", "reclaimed_rows", "reclaimed_bytes"],
                    "codex-homes" => &["scanned", "deleted", "deleted_bytes"],
                    _ => &[],
                };
                for field in nonzero {
                    assert!(
                        report[field].as_u64().is_some_and(|count| count > 0),
                        "{command:?}: {field} must count the seeded data: {report}"
                    );
                }
            }

            for off_switch in ["client_operator_api", "operator_retention_pass"] {
                engine.set_switch(true);
                engine.set_retention_switch(true);
                match off_switch {
                    "client_operator_api" => engine.set_switch(false),
                    _ => engine.set_retention_switch(false),
                }
                let before = engine.retention_calls.lock().unwrap().len();
                let off = run_cli(&engine.frontend, &args, json).await;
                assert!(
                    off.status.success(),
                    "{command:?} json={json} off={off_switch}: {}",
                    String::from_utf8_lossy(&off.stderr)
                );
                assert_eq!(engine.retention_calls.lock().unwrap().len(), before);
                assert_eq!(
                    String::from_utf8_lossy(&on.stdout),
                    String::from_utf8_lossy(&off.stdout),
                    "{command:?} json={json} off={off_switch}"
                );
            }
        }
    }
    engine.stop().await;
}

#[tokio::test]
async fn metrics_and_retention_commands_never_fall_back_when_the_api_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    seed_stored_metrics(&db);
    seed_old_execution(&db, "missing-api");
    let frontend = dir.path().join("engine.sock");
    let frontend_task = bind_dummy_frontend(&frontend).await;

    let commands: &[&[&str]] = &[
        &["metrics", "list"],
        &["metrics", "show", "demo.counter"],
        &["metrics", "show", "--live", "demo.counter"],
        &["metrics", "github"],
        &["metrics", "host"],
        &["metrics", "reset", "demo.counter"],
        &["executions", "prune", "--dry-run"],
        &["attachments", "sweep", "--dry-run"],
        &["codex-homes", "sweep", "--dry-run"],
        &["grok-homes", "sweep", "--dry-run"],
        &["agy-homes", "sweep", "--dry-run"],
    ];
    for command in commands {
        let mut args = command.to_vec();
        if command != &["metrics", "reset", "demo.counter"] {
            args.extend(["--state-root", dir.path().to_str().unwrap()]);
        }
        let output = run_cli(&frontend, &args, false).await;
        assert!(!output.status.success(), "{command:?}");
        assert!(output.stdout.is_empty(), "{command:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("missing or unavailable"), "{command:?}: {stderr}");
    }
    frontend_task.abort();
}

#[tokio::test]
async fn large_transcript_over_4mib_and_over_frame_limit_matches_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let fx = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), fx.db).await;
    let socket = engine.frontend.to_str().unwrap();

    for (run_id, min_bytes, min_grpc_calls) in [
        ("run_large_5mb", 4 * 1024 * 1024, 1usize),
        ("run_large_36mb", boss_protocol_client::MAX_FRAME_BYTES, 3usize),
    ] {
        let args = ["--socket-path", socket, "agents", "transcript", run_id, "--lines", "0"];

        engine.set_switch(true);
        let reads_before_on = engine.reads();
        let legacy_before_on = engine.legacy_transcripts();
        let on = bossctl(&args, &[]).await;
        assert!(
            on.status.success(),
            "{run_id} on stderr: {}",
            String::from_utf8_lossy(&on.stderr)
        );
        let grpc_calls = engine.reads() - reads_before_on;
        assert!(
            grpc_calls >= min_grpc_calls,
            "{run_id} expected at least {min_grpc_calls} gRPC calls, got {grpc_calls}"
        );
        assert_eq!(engine.legacy_transcripts(), legacy_before_on);
        assert!(
            on.stdout.len() > min_bytes,
            "{run_id} expected > {min_bytes} bytes, got {}",
            on.stdout.len()
        );

        engine.set_switch(false);
        let reads_before_off = engine.reads();
        let legacy_before_off = engine.legacy_transcripts();
        let off = bossctl(&args, &[]).await;
        assert!(
            off.status.success(),
            "{run_id} off stderr: {}",
            String::from_utf8_lossy(&off.stderr)
        );
        assert_eq!(engine.reads(), reads_before_off);
        assert_eq!(engine.legacy_transcripts(), legacy_before_off + 1);

        assert_eq!(on.stdout.len(), off.stdout.len(), "{run_id} length mismatch");
        assert_eq!(on.stdout, off.stdout, "{run_id} content mismatch");
    }

    engine.stop().await;
}
