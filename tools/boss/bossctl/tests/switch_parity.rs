//! Verify API-backed `bossctl` commands succeed through the engine API, never
//! fall back to `state.db` or the legacy socket on `UNIMPLEMENTED` or a missing
//! API socket, and print the flag and re-enable command (exiting 1) if an older
//! engine reports an operation disabled by a flag.

use std::path::{Path, PathBuf};
use std::process::Output;

use boss_client_operator::{RetentionPassPolicy, RetentionPassTarget};
use boss_engine_host_load::HostSample;
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::{
    Confidence, CreateProjectInput, EffortLevel, ExecutionKind, ExecutionStatus, MetricLiveEntry, ProjectPlan,
    ProjectPlanEntry, ProjectPlanProposalPayload, ProposalKind, ProposalState, TaskKind,
};
use boss_work_db::{
    CreateExecutionInput, CreateProductInput, CreateRunInput, SubmitWorkerProposalInput, WorkDb, WorkDbTestCreators,
};
use bossctl_test_support::engine::{Engine, bind_dummy_frontend, bossctl, bossctl_with_home};
use bossctl_test_support::review_fixture::{self, DOC_ARTIFACT_OTHER_HOST, DOC_ARTIFACT_SLUG, ReviewFixture};
use tokio_stream::wrappers::UnixListenerStream;

mod hosts_switch_parity;

struct SeededIds {
    with_plan: String,
    without_plan: String,
    execution: String,
    proposal: String,
}

struct SeededFixture {
    db: WorkDb,
    ids: SeededIds,
    names: Vec<(String, String)>,
}

impl SeededFixture {
    fn normalize(&self, output: &str) -> String {
        self.names
            .iter()
            .fold(output.to_owned(), |text, (id, name)| text.replace(id, name))
    }
}

fn seed_fixture(dir: &Path) -> SeededFixture {
    let db = WorkDb::open(dir.join("state.db")).unwrap();
    let mut names = Vec::new();
    let mut named = |id: String, name: &str| {
        names.push((id.clone(), format!("<{name}>")));
        id
    };
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Switch Parity")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let product_id = named(product.id.clone(), "product");
    let project_with_plan = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project with plan".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    named(project_with_plan.id.clone(), "project-with-plan");
    let with_plan = db
        .list_tasks(&product_id, Some(&project_with_plan.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .unwrap();
    let with_plan_id = named(with_plan.id.clone(), "with-plan");
    let project_without_plan = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project without plan".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    named(project_without_plan.id.clone(), "project-without-plan");
    let without_plan = db
        .list_tasks(&product_id, Some(&project_without_plan.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .unwrap();
    let without_plan_id = named(without_plan.id.clone(), "without-plan");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(with_plan_id.clone())
                .kind(ExecutionKind::ProjectDesign)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let execution_id = named(execution.id.clone(), "execution");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/42', pr_head_sha = 'abcdef123456' WHERE id = ?1",
            [&with_plan_id],
        )
        .unwrap();
    let plan = ProjectPlan {
        entries: vec![ProjectPlanEntry {
            target_repo_remote_url: None,
            handle: Some("foundation".into()),
            id: None,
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
        design_task_id: with_plan_id.clone(),
        submitted_execution_id: execution_id.clone(),
        pr_url: Some("https://github.com/spinyfin/mono/pull/42".into()),
        pr_head_sha: Some("abcdef123456".into()),
        plan,
        continues: vec![],
    };
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &with_plan_id,
            kind: ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: "parity-plan-1",
        })
        .unwrap()
        .unwrap();
    assert_eq!(submitted.proposal.state, ProposalState::Applied);
    let proposal_id = named(submitted.proposal.id.clone(), "proposal");
    let failed_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(with_plan_id.clone())
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    named(failed_exec.id.clone(), "failed-execution");
    let failed_run = db
        .create_run(
            CreateRunInput::builder()
                .execution_id(failed_exec.id.clone())
                .agent_id("worker-1")
                .status("failed")
                .error_text("pre-start run error")
                .build(),
        )
        .unwrap();
    named(failed_run.id, "failed-run");
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO task_status_audit (work_item_id, property, old_value, new_value, actor, basis, changed_at, detail)
             VALUES (?1, 'reconciliation', 'running', 'orphaned', 'engine', 'reconcile', '1700000000', 'reconciled parity row')",
            [&with_plan_id],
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
            [&execution_id, &with_plan_id],
        )
        .unwrap();
    drop(named);
    db.connect()
        .unwrap()
        .execute_batch(
            "UPDATE work_executions SET created_at = '1700000100';
             UPDATE worker_proposals SET created_at = '1700000100', decided_at = '1700000100';
             UPDATE project_plan_proposals SET created_at = '1700000100', updated_at = '1700000100';",
        )
        .unwrap();
    names.sort_by_key(|(id, _)| std::cmp::Reverse(id.len()));
    SeededFixture {
        db,
        ids: SeededIds {
            with_plan: with_plan_id,
            without_plan: without_plan_id,
            execution: execution_id,
            proposal: proposal_id,
        },
        names,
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
async fn project_plan_output_goes_through_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let fx = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), fx.db.clone()).await;
    let mut recorded = String::new();
    let socket = engine.frontend.to_str().unwrap().to_owned();
    let root = dir.path().to_str().unwrap();
    let normalize = |out: &str| fx.normalize(out);

    for (label, task_id, succeeds) in [
        ("project-plan with-plan", fx.ids.with_plan.as_str(), true),
        ("project-plan without-plan", fx.ids.without_plan.as_str(), true),
        ("project-plan unresolvable", "T-999999", false),
        ("project-plan empty-id", "", false),
    ] {
        let reads_before = engine.reads();
        let text = run_bossctl(&engine.frontend, dir.path(), task_id, false).await;
        let json = run_bossctl(&engine.frontend, dir.path(), task_id, true).await;
        // An empty positional id is refused by clap before the engine is reached.
        let expected_hits = if task_id.is_empty() { 0 } else { 2 };
        assert_eq!(
            engine.reads(),
            reads_before + expected_hits,
            "{label} must hit the engine {expected_hits} times"
        );
        append_recorded(&mut recorded, label, &text, &json, succeeds, &normalize);
    }

    let db_cases: &[(&str, Vec<&str>)] = &[
        (
            "work executions with-plan",
            vec!["work", "executions", &fx.ids.with_plan, "--state-root", root],
        ),
        (
            "work executions without-plan",
            vec!["work", "executions", &fx.ids.without_plan, "--state-root", root],
        ),
        (
            "work proposals list",
            vec!["work", "proposals", "list", "--state-root", root],
        ),
        (
            "work proposals list filtered",
            vec![
                "work",
                "proposals",
                "list",
                "--work-item-id",
                &fx.ids.with_plan,
                "--kind",
                "project_plan",
                "--limit",
                "10",
                "--state-root",
                root,
            ],
        ),
        (
            "work proposals show",
            vec!["work", "proposals", "show", &fx.ids.proposal, "--state-root", root],
        ),
        ("attachments list", vec!["attachments", "list", "--state-root", root]),
        (
            "attachments list with-plan",
            vec![
                "attachments",
                "list",
                "--work-item",
                &fx.ids.with_plan,
                "--state-root",
                root,
            ],
        ),
        (
            "attachments list without-plan",
            vec![
                "attachments",
                "list",
                "--work-item",
                &fx.ids.without_plan,
                "--state-root",
                root,
            ],
        ),
    ];
    for (label, case) in db_cases {
        let reads_before = engine.reads();
        let mut text_args = vec!["--socket-path", socket.as_str()];
        text_args.extend(case.iter().copied());
        let mut json_args = vec!["--socket-path", socket.as_str(), "--json"];
        json_args.extend(case.iter().copied());
        let text = bossctl(&text_args, &[]).await;
        let json = bossctl(&json_args, &[]).await;
        assert_eq!(engine.reads(), reads_before + 2, "{label} must hit the engine twice");
        append_recorded(&mut recorded, label, &text, &json, true, &normalize);
    }

    let execution_id = fx.ids.execution.as_str();
    let transcript_cases: &[(&str, &[&str])] = &[
        ("agents transcript", &["agents", "transcript", execution_id]),
        (
            "agents transcript markdown",
            &[
                "agents",
                "transcript",
                execution_id,
                "--format",
                "markdown",
                "--no-tools",
            ],
        ),
        (
            "agents transcript jsonl",
            &[
                "agents",
                "transcript",
                execution_id,
                "--format",
                "jsonl",
                "--lines",
                "2",
            ],
        ),
    ];
    for (label, case) in transcript_cases {
        let reads_before = engine.reads();
        let legacy_before = engine.legacy_transcripts();
        let mut text_args = vec!["--socket-path", socket.as_str()];
        text_args.extend(case.iter().copied());
        let mut json_args = vec!["--socket-path", socket.as_str(), "--json"];
        json_args.extend(case.iter().copied());
        let text = bossctl(&text_args, &[]).await;
        let json = bossctl(&json_args, &[]).await;
        assert_eq!(engine.reads(), reads_before + 2, "{label} must hit the engine twice");
        assert_eq!(
            engine.legacy_transcripts(),
            legacy_before,
            "{label} must not use TailRunTranscript"
        );
        append_recorded(&mut recorded, label, &text, &json, true, &normalize);
    }

    let error_cases: &[(&str, Vec<&str>)] = &[
        (
            "work executions typo",
            vec!["work", "executions", "typo", "--state-root", root],
        ),
        (
            "work proposals list typo",
            vec![
                "work",
                "proposals",
                "list",
                "--work-item-id",
                "typo",
                "--state-root",
                root,
            ],
        ),
        (
            "work proposals show missing",
            vec!["work", "proposals", "show", "prp_missing", "--state-root", root],
        ),
        (
            "attachments list typo",
            vec!["attachments", "list", "--work-item", "typo", "--state-root", root],
        ),
        ("agents transcript missing", vec!["agents", "transcript", "run_missing"]),
    ];
    for (label, case) in error_cases {
        let reads_before = engine.reads();
        let legacy_before = engine.legacy_transcripts();
        let mut text_args = vec!["--socket-path", socket.as_str()];
        text_args.extend(case.iter().copied());
        let mut json_args = vec!["--socket-path", socket.as_str(), "--json"];
        json_args.extend(case.iter().copied());
        let text = bossctl(&text_args, &[]).await;
        let json = bossctl(&json_args, &[]).await;
        assert_eq!(engine.reads(), reads_before + 2, "{label} must hit the engine twice");
        assert_eq!(
            engine.legacy_transcripts(),
            legacy_before,
            "{label} must not use TailRunTranscript"
        );
        append_recorded(&mut recorded, label, &text, &json, false, &normalize);
    }

    assert_snapshot(&recorded, include_str!("snapshots/work_records.txt"), "work-records");
    engine.stop().await;
}

#[tokio::test]
async fn socket_and_state_overrides_select_one_engine_or_are_refused() {
    let engine_dir = tempfile::tempdir().unwrap();
    let fx = seed_fixture(engine_dir.path());
    let with_plan = fx.ids.with_plan;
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
    for (args, env) in [
        (&flags_conflict, None),
        (&database_conflict, Some(("BOSS_DB_PATH", other_db.as_path()))),
    ] {
        let output = bossctl(args, env.as_slice()).await;
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(stderr(&output).contains("conflicting targets"), "{}", stderr(&output));
    }
    assert_eq!(engine.reads(), 2, "a refused command must not reach the engine");

    engine.stop().await;
}

#[tokio::test]
async fn unknown_operation_returns_unimplemented_without_db_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let fx = seed_fixture(dir.path());
    let with_plan = fx.ids.with_plan;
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
    let with_plan = fx.ids.with_plan;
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

fn push_normalized(buf: &mut String, text: &str) {
    buf.push_str(text);
    if !text.ends_with('\n') {
        buf.push('\n');
    }
}

fn append_recorded(
    buf: &mut String,
    label: &str,
    text: &Output,
    json: &Output,
    succeeds: bool,
    normalize: &dyn Fn(&str) -> String,
) {
    buf.push_str("=== ");
    buf.push_str(label);
    buf.push('\n');
    assert_eq!(
        text.status.success(),
        succeeds,
        "{label} text: {}",
        String::from_utf8_lossy(&text.stderr)
    );
    assert_eq!(
        json.status.success(),
        succeeds,
        "{label} json: {}",
        String::from_utf8_lossy(&json.stderr)
    );
    if succeeds {
        buf.push_str("--- text\n");
        push_normalized(buf, &normalize(&String::from_utf8_lossy(&text.stdout)));
        buf.push_str("--- json\n");
        push_normalized(buf, &normalize(&String::from_utf8_lossy(&json.stdout)));
    } else {
        assert!(
            text.stdout.is_empty(),
            "{label} failing text wrote stdout: {}",
            String::from_utf8_lossy(&text.stdout)
        );
        assert!(
            json.stdout.is_empty(),
            "{label} failing json wrote stdout: {}",
            String::from_utf8_lossy(&json.stdout)
        );
        buf.push_str("--- stderr\n");
        push_normalized(buf, &normalize(&String::from_utf8_lossy(&text.stderr)));
        buf.push_str("--- json-stderr\n");
        push_normalized(buf, &normalize(&String::from_utf8_lossy(&json.stderr)));
    }
}

fn assert_snapshot(actual: &str, recorded: &str, name: &str) {
    if actual == recorded {
        return;
    }
    let path = std::env::temp_dir().join(format!("bossctl-{name}.txt"));
    let _ = std::fs::write(&path, actual);
    panic!(
        "{name} differs from the recorded snapshot ({} bytes actual, {} recorded); wrote {}\n{actual}",
        actual.len(),
        recorded.len(),
        path.display()
    );
}

fn replace_json_number(text: &str, key: &str) -> String {
    let needle = format!("\"{key}\":");
    let mut out = String::new();
    let mut rest = text;
    while let Some(pos) = rest.find(&needle) {
        out.push_str(&rest[..pos]);
        out.push_str(&needle);
        rest = &rest[pos + needle.len()..];
        let trimmed = rest.trim_start();
        out.push_str(&rest[..rest.len() - trimmed.len()]);
        rest = trimmed;
        let digits = rest
            .bytes()
            .take_while(|byte| byte.is_ascii_digit() || *byte == b'-')
            .count();
        out.push_str("\"<ts>\"");
        rest = &rest[digits..];
    }
    out.push_str(rest);
    out
}

fn replace_ages(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '(' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1
                && j + 5 <= chars.len()
                && matches!(chars[j], 's' | 'm' | 'h' | 'd')
                && chars[j + 1..j + 6] == [' ', 'a', 'g', 'o', ')']
            {
                out.push_str("(<age>)");
                i = j + 6;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn normalize_volatile(text: &str) -> String {
    let mut text = replace_ages(text);
    for key in [
        "since_ms",
        "until_ms",
        "current_age_ms",
        "since_epoch_ms",
        "observed_span_ms",
        "ts_ms",
    ] {
        text = replace_json_number(&text, key);
    }
    text
}

async fn record_api_read(
    engine: &Engine,
    dir: &Path,
    command: &[&str],
    succeeds: bool,
    normalize: &dyn Fn(&str) -> String,
) -> String {
    let before = engine.reads();
    let text = run_read(dir, command, false).await;
    let json = run_read(dir, command, true).await;
    assert!(engine.reads() > before, "{command:?} did not reach the engine");
    let mut buf = String::new();
    append_recorded(
        &mut buf,
        &normalize(&command.join(" ")),
        &text,
        &json,
        succeeds,
        normalize,
    );
    buf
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
async fn attachments_list_and_review_show_accept_short_ids() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, fixture) = review_engine(dir.path()).await;
    let short_id: i64 = fixture
        .db
        .connect()
        .unwrap()
        .query_row("SELECT short_id FROM tasks WHERE id = ?1", [&fixture.task_id], |row| {
            row.get(0)
        })
        .unwrap();
    let short = format!("T{short_id}");
    let task = fixture.task_id.as_str();
    let execution_id: String = fixture
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM work_executions WHERE work_item_id = ?1 LIMIT 1",
            [task],
            |row| row.get(0),
        )
        .unwrap();
    fixture
        .db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO work_attachments (
                 id, execution_id, work_item_id, caption, content_digest,
                 media_type, pixel_width, pixel_height, size_bytes, source_name,
                 created_at, reclaimed_at
             ) VALUES ('atc_short_id', ?1, ?2, 'Short-id shot', 'digest_short', 'png', 10, 10, 4, 'shot.png', '1700000010', NULL)",
            [&execution_id, task],
        )
        .unwrap();

    let normalize = |out: &str| fixture.normalize(out);
    let body = |output: &Output| normalize(&String::from_utf8_lossy(&output.stdout));
    let reads_before = engine.reads();
    let attach_full = run_read(dir.path(), &["attachments", "list", "--work-item", task], false).await;
    let attach_full_json = run_read(dir.path(), &["attachments", "list", "--work-item", task], true).await;
    let attach_short = run_read(
        dir.path(),
        &["attachments", "list", "--work-item", short.as_str()],
        false,
    )
    .await;
    let attach_short_json = run_read(
        dir.path(),
        &["attachments", "list", "--work-item", short.as_str()],
        true,
    )
    .await;
    assert!(attach_full.status.success() && attach_full_json.status.success());
    assert!(attach_short.status.success() && attach_short_json.status.success());
    assert_eq!(
        body(&attach_full),
        body(&attach_short),
        "attachments list short id must match the full id"
    );
    assert_eq!(
        body(&attach_full_json),
        body(&attach_short_json),
        "attachments list --json short id must match the full id"
    );
    assert!(
        body(&attach_full).contains("<task>"),
        "attachments list must resolve to the seeded work item: {}",
        body(&attach_full)
    );

    let review_full = run_read(dir.path(), &["review", "show", task], false).await;
    let review_full_json = run_read(dir.path(), &["review", "show", task], true).await;
    let review_short = run_read(dir.path(), &["review", "show", short.as_str()], false).await;
    let review_short_json = run_read(dir.path(), &["review", "show", short.as_str()], true).await;
    assert!(review_full.status.success() && review_full_json.status.success());
    assert!(review_short.status.success() && review_short_json.status.success());
    assert_eq!(
        body(&review_full),
        body(&review_short),
        "review show short id must match the full id"
    );
    assert_eq!(
        body(&review_full_json),
        body(&review_short_json),
        "review show --json short id must match the full id"
    );
    assert!(
        body(&review_full).contains("<task>"),
        "review show must resolve to the seeded work item: {}",
        body(&review_full)
    );
    assert!(
        engine.reads() >= reads_before + 8,
        "short-id and full-id reads must both reach the engine"
    );
    engine.stop().await;
}

#[tokio::test]
async fn review_and_comment_variants_keep_recorded_output() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, fixture) = review_engine(dir.path()).await;
    let task = fixture.task_id.as_str();
    let mut recorded = String::new();
    let normalize = |out: &str| fixture.normalize(out);

    recorded.push_str(&record_api_read(&engine, dir.path(), &["review", "show", task], true, &normalize).await);
    recorded.push_str(
        &record_api_read(
            &engine,
            dir.path(),
            &["review", "show", "task_missing"],
            false,
            &normalize,
        )
        .await,
    );
    recorded.push_str(&record_api_read(&engine, dir.path(), &["review", "batches", task], true, &normalize).await);
    recorded.push_str(
        &record_api_read(
            &engine,
            dir.path(),
            &["review", "batches", task, "--reports"],
            true,
            &normalize,
        )
        .await,
    );
    recorded.push_str(&record_api_read(&engine, dir.path(), &["review", "batches", "typo"], false, &normalize).await);
    for (id, succeeds) in [
        (fixture.reported_member_id.as_str(), true),
        (fixture.report_proposal_id.as_str(), true),
        (fixture.pending_member_id.as_str(), false),
        (fixture.blocked_proposal_id.as_str(), false),
        ("typo", false),
    ] {
        recorded.push_str(&record_api_read(&engine, dir.path(), &["review", "report", id], succeeds, &normalize).await);
    }
    recorded.push_str(&record_api_read(&engine, dir.path(), &["review", "live-batches"], true, &normalize).await);
    recorded.push_str(
        &record_api_read(
            &engine,
            dir.path(),
            &["review", "live-batches", "--reports"],
            true,
            &normalize,
        )
        .await,
    );
    for args in [
        &["review", "stats"][..],
        &["review", "stats", "--product", "review-parity"],
        &["review", "stats", "--product", "no-such-product"],
        &["review", "stats", "--since", "1700000750", "--until", "1700000900"],
    ] {
        recorded.push_str(&record_api_read(&engine, dir.path(), args, true, &normalize).await);
    }
    for args in [
        &["comments", "list"][..],
        &["comments", "list", "--include-resolved"],
        &["comments", "list", "--task", task],
        &["comments", "list", "--artifact", DOC_ARTIFACT_SLUG],
        &["comments", "list", "--artifact", DOC_ARTIFACT_OTHER_HOST],
        &["comments", "list", "--intent", "question"],
        &["comments", "list", "--awaiting-answer"],
        &["comments", "list", "--awaiting-answer", "--older-than", "1h"],
    ] {
        recorded.push_str(&record_api_read(&engine, dir.path(), args, true, &normalize).await);
    }
    for (id, succeeds) in [
        (fixture.question_comment_id.as_str(), true),
        (fixture.resolved_comment_id.as_str(), true),
        ("typo", false),
    ] {
        recorded.push_str(&record_api_read(&engine, dir.path(), &["comments", "show", id], succeeds, &normalize).await);
        recorded.push_str(&record_api_read(&engine, dir.path(), &["comments", "runs", id], succeeds, &normalize).await);
    }

    assert_snapshot(
        &recorded,
        include_str!("snapshots/review_comments.txt"),
        "review-comments",
    );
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
        boss_work_db::GithubApiCallRow {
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
        boss_work_db::GithubApiCallRow {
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
    db.host_load_insert(&HostSample {
        ts_ms: 100,
        load_avg_1m: Some(1.0),
        ..HostSample::default()
    })
    .unwrap();
}

async fn run_cli(frontend: &Path, args: &[&str], json: bool) -> std::process::Output {
    let mut all = vec!["--socket-path", frontend.to_str().unwrap()];
    if json {
        all.push("--json");
    }
    all.extend_from_slice(args);
    bossctl(&all, &[]).await
}

fn metric_value(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn stored_metrics_and_usage_reads_go_through_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    seed_stored_metrics(&db);
    seed_usage_and_host(&db);
    let engine = Engine::start(dir.path(), db).await;
    let normalize = |out: &str| {
        let mut text = normalize_volatile(out);
        if let Some(idx) = text.find("Host load — latest sample ") {
            let start = idx + "Host load — latest sample ".len();
            if let Some(rel) = text[start..].find(" (") {
                text.replace_range(start..start + rel, "<sample-time>");
            }
        }
        text
    };
    let mut recorded = String::new();

    let commands: &[&[&str]] = &[
        &["metrics", "list"],
        &["metrics", "list", "--prefix", "demo."],
        &["metrics", "show", "demo.counter"],
        &["metrics", "show", "missing"],
        &["metrics", "github"],
        &["metrics", "host"],
    ];
    for command in commands {
        let before = engine.reads();
        let mut args = command.to_vec();
        args.extend(["--state-root", dir.path().to_str().unwrap()]);
        let text = run_cli(&engine.frontend, &args, false).await;
        let json = run_cli(&engine.frontend, &args, true).await;
        assert_eq!(engine.reads(), before + 2, "{command:?}");
        append_recorded(&mut recorded, &command.join(" "), &text, &json, true, &normalize);
    }
    assert_snapshot(&recorded, include_str!("snapshots/metrics.txt"), "metrics");
    engine.stop().await;
}

#[tokio::test]
async fn live_metrics_and_reset_go_through_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    seed_stored_metrics(&db);
    let engine = Engine::start(dir.path(), db.clone()).await;

    seed_live_metrics(&engine);
    let live = run_cli(&engine.frontend, &["metrics", "show", "--live", "demo.counter"], true).await;
    assert!(live.status.success(), "{}", String::from_utf8_lossy(&live.stderr));
    let live_json = metric_value(&live);
    assert_eq!(live_json["entry"]["name"], "demo.counter");
    assert_eq!(live_json["entry"]["value"], 5);

    let missing = run_cli(&engine.frontend, &["metrics", "show", "--live", "missing"], true).await;
    assert!(missing.status.success(), "{}", String::from_utf8_lossy(&missing.stderr));
    assert!(metric_value(&missing)["entry"].is_null());

    seed_stored_metrics(&db);
    seed_live_metrics(&engine);
    let reset_named = run_cli(&engine.frontend, &["metrics", "reset", "demo.counter"], true).await;
    assert!(
        reset_named.status.success(),
        "{}",
        String::from_utf8_lossy(&reset_named.stderr)
    );
    let reset_named_json = metric_value(&reset_named);
    assert_eq!(reset_named_json["counters_reset"], 1);
    let live_after =
        metric_value(&run_cli(&engine.frontend, &["metrics", "show", "--live", "demo.counter"], true).await);
    assert_eq!(live_after["entry"]["value"], 0);
    let stored_after = metric_value(
        &run_cli(
            &engine.frontend,
            &[
                "metrics",
                "show",
                "demo.counter",
                "--state-root",
                dir.path().to_str().unwrap(),
            ],
            true,
        )
        .await,
    );
    assert_eq!(stored_after["entry"]["value"], 0);
    let other = metric_value(
        &run_cli(
            &engine.frontend,
            &[
                "metrics",
                "show",
                "demo.other",
                "--state-root",
                dir.path().to_str().unwrap(),
            ],
            true,
        )
        .await,
    );
    assert_eq!(other["entry"]["value"], 2);

    seed_stored_metrics(&db);
    seed_live_metrics(&engine);
    let reset_all = run_cli(&engine.frontend, &["metrics", "reset", "--all"], true).await;
    assert!(
        reset_all.status.success(),
        "{}",
        String::from_utf8_lossy(&reset_all.stderr)
    );
    for name in ["demo.counter", "demo.gauge"] {
        let live_value = metric_value(&run_cli(&engine.frontend, &["metrics", "show", "--live", name], true).await);
        assert_eq!(live_value["entry"]["value"], 0, "{name} live after --all");
    }
    let other_live = metric_value(&run_cli(&engine.frontend, &["metrics", "show", "--live", "demo.other"], true).await);
    assert!(
        other_live["entry"].is_null(),
        "demo.other is stored-only and has no live entry after --all: {other_live}"
    );
    for name in ["demo.counter", "demo.other", "demo.gauge"] {
        let stored_value = metric_value(
            &run_cli(
                &engine.frontend,
                &["metrics", "show", name, "--state-root", dir.path().to_str().unwrap()],
                true,
            )
            .await,
        );
        assert_eq!(stored_value["entry"]["value"], 0, "{name} stored after --all");
    }
    engine.stop().await;
}

#[tokio::test]
async fn live_metrics_show_ignores_boss_db_path() {
    let dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let other_db = other_dir.path().join("state.db");
    let _other = WorkDb::open(other_db.clone()).unwrap();
    let engine = Engine::start(dir.path(), db.clone()).await;

    seed_live_metrics(&engine);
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
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    engine.stop().await;
}

#[tokio::test]
async fn prune_and_sweeps_go_through_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start(dir.path(), db).await;
    let root = dir.path().to_str().unwrap();
    let normalize = |out: &str| out.replace(root, "<state-root>");
    let mut recorded = String::new();

    let day = 24 * 60 * 60;
    let cases: &[(&[&str], RetentionPassTarget, RetentionPassPolicy)] = &[
        (
            &["executions", "prune", "--keep-per-work-item", "0", "--dry-run"],
            RetentionPassTarget::Executions,
            RetentionPassPolicy {
                max_age_secs: 14 * day,
                max_total_bytes: 0,
                keep_per_work_item: 0,
            },
        ),
        (
            &["attachments", "sweep", "--dry-run"],
            RetentionPassTarget::Attachments,
            RetentionPassPolicy {
                max_age_secs: 90 * day,
                max_total_bytes: 1024 * 1024 * 1024,
                keep_per_work_item: 0,
            },
        ),
        (
            &["codex-homes", "sweep", "--dry-run"],
            RetentionPassTarget::CodexHomes,
            RetentionPassPolicy {
                max_age_secs: 14 * day,
                max_total_bytes: 500 * 1024 * 1024,
                keep_per_work_item: 0,
            },
        ),
        (
            &["grok-homes", "sweep", "--dry-run"],
            RetentionPassTarget::GrokHomes,
            RetentionPassPolicy {
                max_age_secs: 14 * day,
                max_total_bytes: 500 * 1024 * 1024,
                keep_per_work_item: 0,
            },
        ),
        (
            &["agy-homes", "sweep", "--dry-run"],
            RetentionPassTarget::AgyHomes,
            RetentionPassPolicy {
                max_age_secs: 14 * day,
                max_total_bytes: 500 * 1024 * 1024,
                keep_per_work_item: 0,
            },
        ),
    ];
    for (command, expected_target, expected_policy) in cases {
        let before = engine.retention_calls.lock().unwrap().len();
        let mut args = (*command).to_vec();
        args.extend(["--state-root", root]);
        let text = run_cli(&engine.frontend, &args, false).await;
        let json = run_cli(&engine.frontend, &args, true).await;
        {
            let calls = engine.retention_calls.lock().unwrap();
            let new_calls = &calls[before..];
            assert_eq!(new_calls.len(), 2, "{command:?}");
            for (target, policy, dry_run) in new_calls {
                assert_eq!(target, expected_target, "{command:?}");
                assert_eq!(policy, &Some(*expected_policy), "{command:?}");
                assert!(*dry_run, "{command:?}");
            }
        }
        append_recorded(&mut recorded, &command.join(" "), &text, &json, true, &normalize);
    }
    assert_snapshot(&recorded, include_str!("snapshots/retention.txt"), "retention");
    engine.stop().await;
}

#[tokio::test]
async fn metrics_and_retention_commands_never_fall_back_when_the_api_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    seed_stored_metrics(&db);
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
async fn large_transcript_over_4mib_and_over_frame_limit_goes_through_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let fx = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), fx.db).await;
    let socket = engine.frontend.to_str().unwrap();

    for (run_id, min_bytes, min_grpc_calls) in [
        ("run_large_5mb", 4 * 1024 * 1024, 1usize),
        ("run_large_36mb", boss_protocol_client::MAX_FRAME_BYTES, 3usize),
    ] {
        let args = ["--socket-path", socket, "agents", "transcript", run_id, "--lines", "0"];

        let reads_before = engine.reads();
        let legacy_before = engine.legacy_transcripts();
        let out = bossctl(&args, &[]).await;
        assert!(
            out.status.success(),
            "{run_id} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let grpc_calls = engine.reads() - reads_before;
        assert!(
            grpc_calls >= min_grpc_calls,
            "{run_id} expected at least {min_grpc_calls} gRPC calls, got {grpc_calls}"
        );
        assert_eq!(engine.legacy_transcripts(), legacy_before);
        assert!(
            out.stdout.len() > min_bytes,
            "{run_id} expected > {min_bytes} bytes, got {}",
            out.stdout.len()
        );
    }

    engine.stop().await;
}

#[tokio::test]
async fn disabled_flag_from_older_engine_exits_1_and_names_flag_and_reenable_command() {
    let dir = tempfile::tempdir().unwrap();
    let frontend = dir.path().join("engine.sock");
    let grpc = dir.path().join("engine.grpc.sock");
    let frontend_task = bind_dummy_frontend(&frontend).await;

    let cases: &[(&[&str], &str)] = &[
        (&["review", "show", "task_1"], "client_operator_api"),
        (&["comments", "list"], "client_operator_api"),
        (&["work", "executions", "task_1"], "client_operator_api"),
        (&["work", "proposals", "list"], "client_operator_api"),
        (&["work", "project-plan", "task_1"], "client_operator_api"),
        (&["attachments", "list"], "client_operator_api"),
        (&["hosts", "list"], "client_operator_api"),
        (
            &["hosts", "add", "h1", "--ssh-target", "user@h1"],
            "operator_host_provisioning",
        ),
        (&["metrics", "list"], "client_operator_api"),
        (&["executions", "prune", "--dry-run"], "operator_retention_pass"),
    ];

    for (command, flag) in cases {
        let listener = tokio::net::UnixListener::bind(&grpc).unwrap();
        let flag_name = (*flag).to_owned();
        macro_rules! stub_service {
            ($name:ident, $svc:literal) => {{
                #[derive(Clone)]
                struct $name(String);
                impl tonic::server::NamedService for $name {
                    const NAME: &'static str = $svc;
                }
                impl tower::Service<tonic::codegen::http::Request<tonic::body::BoxBody>> for $name {
                    type Response = tonic::codegen::http::Response<tonic::body::BoxBody>;
                    type Error = std::convert::Infallible;
                    type Future = std::pin::Pin<
                        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
                    >;
                    fn poll_ready(
                        &mut self,
                        _cx: &mut std::task::Context<'_>,
                    ) -> std::task::Poll<Result<(), Self::Error>> {
                        std::task::Poll::Ready(Ok(()))
                    }
                    fn call(&mut self, _req: tonic::codegen::http::Request<tonic::body::BoxBody>) -> Self::Future {
                        let status = boss_client_grpc::disabled_by_flag_status(&self.0);
                        Box::pin(async move { Ok(status.into_http()) })
                    }
                }
                $name(flag_name.clone())
            }};
        }
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(stub_service!(MergeReviewStub, "boss.client.v1.MergeReviewService"))
                .add_service(stub_service!(AttentionStub, "boss.client.v1.AttentionService"))
                .add_service(stub_service!(RunsStub, "boss.client.v1.RunsService"))
                .add_service(stub_service!(WorkCatalogStub, "boss.client.v1.WorkCatalogService"))
                .add_service(stub_service!(BoardStub, "boss.client.v1.BoardService"))
                .add_service(stub_service!(SettingsStub, "boss.client.v1.SettingsService"))
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );
        let mut args = vec!["--socket-path", frontend.to_str().unwrap()];
        args.extend_from_slice(command);
        let out = bossctl(&args, &[]).await;
        server.abort();
        let _ = std::fs::remove_file(&grpc);
        assert_eq!(out.status.code(), Some(1), "{command:?}");
        assert!(out.stdout.is_empty(), "{command:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(flag), "{command:?}: {stderr}");
        assert!(
            stderr.contains(&format!("bossctl flags set {flag} on")),
            "{command:?}: {stderr}"
        );
    }

    frontend_task.abort();
}

#[tokio::test]
async fn dispatch_and_ci_commands_use_api_or_legacy_socket_by_flag() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start(dir.path(), db).await;
    let socket = engine.frontend.to_str().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/1";
    let cases: &[(&str, &[&str])] = &[
        ("pause", &["pause", "--reason", "test"]),
        ("resume", &["resume"]),
        ("state", &["state"]),
        ("conditions", &["conditions"]),
        ("dispatch pause", &["dispatch", "pause", "--reason", "test"]),
        ("dispatch resume", &["dispatch", "resume"]),
        ("dispatch state", &["dispatch", "state"]),
        ("dispatch focus show", &["dispatch", "focus", "show"]),
        ("dispatch focus set", &["dispatch", "focus", "set", "product"]),
        ("dispatch focus add", &["dispatch", "focus", "add", "product"]),
        ("dispatch focus remove", &["dispatch", "focus", "remove", "product"]),
        ("dispatch focus clear", &["dispatch", "focus", "clear"]),
        ("dispatch concurrency", &["dispatch", "concurrency"]),
        ("dispatch concurrency set", &["dispatch", "concurrency", "--set", "4"]),
        ("dispatch stuck", &["dispatch", "stuck", "--json"]),
        ("automation pause", &["automation", "pause", "--reason", "test"]),
        ("automation resume", &["automation", "resume"]),
        ("automation state", &["automation", "state"]),
        ("selected-product", &["selected-product", "--json"]),
        (
            "devices enable-listener",
            &["devices", "enable-listener", "--port", "9443"],
        ),
        ("devices disable-listener", &["devices", "disable-listener"]),
        ("ci log", &["ci", "log", "--pr", pr]),
        ("ci retry", &["ci", "retry", "--pr", pr, "--reason", "disk"]),
    ];

    for (label, args) in cases {
        let mut cmd = vec!["--socket-path", socket];
        cmd.extend(args.iter().copied());

        let reads_before = engine.reads();
        let legacy_before = engine.legacy_transcripts();
        let on = bossctl(&cmd, &[]).await;
        assert!(
            on.status.success(),
            "{label} on stderr: {}",
            String::from_utf8_lossy(&on.stderr)
        );
        assert!(
            engine.reads() > reads_before,
            "{label} on must hit the typed API (reads {reads_before} -> {})",
            engine.reads()
        );
        assert_eq!(
            engine.legacy_transcripts(),
            legacy_before,
            "{label} on must not use the older socket"
        );
        let on_stdout = on.stdout.clone();

        engine.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
        let reads_before = engine.reads();
        let legacy_before = engine.legacy_transcripts();
        let off = bossctl(&cmd, &[]).await;
        assert!(
            off.status.success(),
            "{label} off stderr: {}",
            String::from_utf8_lossy(&off.stderr)
        );
        assert_eq!(
            engine.reads(),
            reads_before,
            "{label} off must not reach operator handlers"
        );
        assert!(
            engine.legacy_transcripts() > legacy_before,
            "{label} off must use the older socket (legacy {legacy_before} -> {})",
            engine.legacy_transcripts()
        );
        assert_eq!(off.stdout, on_stdout, "{label} stdout must match across the flag");
        engine.flags.set(CLIENT_OPERATOR_API_FLAG, true).unwrap();
    }

    engine.stop().await;
}
