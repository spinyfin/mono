use super::*;
use boss_protocol::{Product, Project, ProjectStatus, Task, TaskKind, TaskStatus};

fn failed_run_and_execution() -> (WorkRun, WorkExecution) {
    let run = WorkRun::builder()
        .id("run_1")
        .agent_id("agent_1")
        .execution_id("exec_1")
        .created_at("1747000000")
        .status("failed")
        .error_text("pre-start failed: cube workspace goto failed")
        .build();
    let execution = WorkExecution::builder()
        .id("exec_1")
        .work_item_id("task_1")
        .kind(boss_protocol::ExecutionKind::ChoreImplementation)
        .status(boss_protocol::ExecutionStatus::Failed)
        .repo_remote_url("git@example.com:foo.git")
        .created_at("1747000000")
        .last_error("could not restage preserved work: base unresolvable")
        .build();
    (run, execution)
}

#[test]
fn status_text_shows_the_stored_run_and_execution_errors() {
    let (run, execution) = failed_run_and_execution();
    let lines = stored_error_lines(Some(&run), Some(&execution)).join("\n");
    assert!(
        lines.contains("pre-start failed: cube workspace goto failed"),
        "{lines}"
    );
    assert!(
        lines.contains("could not restage preserved work: base unresolvable"),
        "{lines}"
    );
    // Neither error stored: nothing is printed.
    let (mut quiet_run, mut quiet_execution) = failed_run_and_execution();
    quiet_run.error_text = None;
    quiet_execution.last_error = None;
    assert!(stored_error_lines(Some(&quiet_run), Some(&quiet_execution)).is_empty());
}

#[test]
fn status_json_carries_the_stored_run_and_execution_errors() {
    let (run, execution) = failed_run_and_execution();
    let errors = stored_errors_json(Some(&run), Some(&execution));
    assert_eq!(errors["run_error_text"], "pre-start failed: cube workspace goto failed");
    assert_eq!(
        errors["execution_last_error"],
        "could not restage preserved work: base unresolvable"
    );
    let absent = stored_errors_json(None, None);
    assert!(absent["run_error_text"].is_null() && absent["execution_last_error"].is_null());
}

/// What the fake engine knows about; every request a status read makes is
/// answered from it, over a real socket and `BossClient`.
#[derive(Clone)]
struct FakeEngine {
    panes: Vec<HostedPaneStatus>,
    execution: WorkExecution,
    runs: Vec<WorkRun>,
    task: Task,
}

impl FakeEngine {
    fn answer(&self, request: FrontendRequest) -> FrontendEvent {
        match request {
            FrontendRequest::ListHostedPaneStatuses => FrontendEvent::HostedPaneStatusList {
                panes: self.panes.clone(),
            },
            FrontendRequest::GetExecution { id } if id == self.execution.id => FrontendEvent::ExecutionResult {
                execution: self.execution.clone(),
            },
            FrontendRequest::ListRuns { execution_id } => FrontendEvent::RunsList {
                execution_id,
                runs: self.runs.clone(),
            },
            FrontendRequest::GetWorkItem { .. } => FrontendEvent::WorkItemResult {
                item: WorkItem::Task(self.task.clone()),
            },
            FrontendRequest::GetTaskRuntime { work_item_id } => FrontendEvent::TaskRuntimeResult {
                runtime: boss_protocol::TaskRuntime::builder()
                    .work_item_id(work_item_id)
                    .execution_id(self.execution.id.clone())
                    .build(),
            },
            FrontendRequest::ListAttentionItemsForWorkItem { work_item_id } => {
                FrontendEvent::AttentionItemsForWorkItemList {
                    work_item_id,
                    items: Vec::new(),
                }
            }
            other => FrontendEvent::Error {
                message: format!("fake engine does not answer {other:?}"),
            },
        }
    }

    /// Serve one connection on a private socket and report `reference`'s
    /// status against it.
    async fn status(&self, json: bool, reference: &str, states: &[LiveWorkerState]) -> String {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let socket = std::env::temp_dir().join(format!("agents-status-{}.sock", uuid_like()));
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind fake engine socket");
        let engine = self.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Some(line) = lines.next_line().await.expect("read request") {
                let request: boss_protocol::FrontendRequestEnvelope = serde_json::from_str(&line).expect("request");
                let reply =
                    boss_protocol::FrontendEventEnvelope::response(request.request_id, engine.answer(request.payload));
                let mut bytes = serde_json::to_vec(&reply).expect("reply");
                bytes.push(b'\n');
                writer.write_all(&bytes).await.expect("write reply");
            }
        });
        let mut client = BossClient::connect_socket(socket.to_str().expect("utf-8 socket path"))
            .await
            .expect("connect to fake engine");
        let report = status_report_for_reference(&mut client, json, reference, states)
            .await
            .expect("status read succeeds")
            .expect("reference resolves");
        drop(client);
        server.abort();
        let _ = std::fs::remove_file(&socket);
        report
    }
}

fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

fn fake_engine(pane: Option<HostedPaneStatus>) -> FakeEngine {
    let (run, execution) = failed_run_and_execution();
    FakeEngine {
        panes: pane.into_iter().collect(),
        execution,
        runs: vec![run],
        task: task("task_1", TaskKind::Chore),
    }
}

const RUN_ERROR: &str = "pre-start failed: cube workspace goto failed";
const EXECUTION_ERROR: &str = "could not restage preserved work: base unresolvable";

fn assert_shows_both_errors(report: &str, json: bool) {
    if json {
        let value: serde_json::Value = serde_json::from_str(report.trim()).expect("one JSON document");
        assert_eq!(value["errors"]["run_error_text"], RUN_ERROR, "{report}");
        assert_eq!(value["errors"]["execution_last_error"], EXECUTION_ERROR, "{report}");
    } else {
        assert!(
            report.contains(RUN_ERROR) && report.contains(EXECUTION_ERROR),
            "{report}"
        );
    }
}

#[tokio::test]
async fn live_registry_match_shows_stored_errors() {
    let engine = fake_engine(None);
    let states = [worker(1, "exec_1", "Data")];
    for json in [false, true] {
        let report = engine.status(json, "exec_1", &states).await;
        assert_shows_both_errors(&report, json);
    }
    // The live fields stay where they were, next to the new `errors`.
    let report = engine.status(true, "data", &states).await;
    let value: serde_json::Value = serde_json::from_str(report.trim()).expect("json");
    assert_eq!(value["run_id"], "exec_1");
    assert_eq!(value["slot_id"], 1);
}

#[tokio::test]
async fn work_item_with_a_live_entry_shows_stored_errors() {
    let engine = fake_engine(None);
    let mut state = worker(1, "exec_1", "Data");
    state.work_item_id = Some("task_1".to_owned());
    let states = [state];
    for json in [false, true] {
        let report = engine.status(json, "task_1", &states).await;
        assert_shows_both_errors(&report, json);
    }
}

#[tokio::test]
async fn hosted_pane_resolved_by_name_slot_and_execution_shows_stored_errors() {
    let engine = fake_engine(Some(hosted_pane(
        2,
        "exec_1",
        "Data",
        HostedPaneState::DurableOccupantNoRegistry {
            status: "failed".to_owned(),
        },
    )));
    for reference in ["data", "2", "exec_1"] {
        for json in [false, true] {
            let report = engine.status(json, reference, &[]).await;
            assert_shows_both_errors(&report, json);
        }
    }
}

#[tokio::test]
async fn parked_work_item_shows_an_error_stored_only_on_its_latest_run() {
    let mut engine = fake_engine(None);
    engine.execution.last_error = None;
    for json in [false, true] {
        let report = engine.status(json, "task_1", &[]).await;
        if json {
            let value: serde_json::Value = serde_json::from_str(report.trim()).expect("json");
            assert_eq!(value["errors"]["run_error_text"], RUN_ERROR, "{report}");
            assert!(value["errors"]["execution_last_error"].is_null(), "{report}");
        } else {
            assert!(report.contains(RUN_ERROR) && !report.contains("last error"), "{report}");
        }
    }
}

#[test]
fn tmux_adoption_state_label_marks_not_tmux_hosted_as_remote_detached() {
    assert_eq!(
        tmux_adoption_state_label(TmuxAdoptionState::NotTmuxHosted),
        "remote_detached"
    );
    assert_eq!(tmux_adoption_state_label(TmuxAdoptionState::Adopted), "adopted");
}

#[test]
fn agents_send_output_surfaces_the_probe_receipt() {
    let json = worker_input_sent_json("run-1", 4, Some("probe-9"));
    assert_eq!(json["probe_id"], "probe-9");
    assert_eq!(json["slot_id"], 4);
    assert!(worker_input_sent_json("run-1", 4, None)["probe_id"].is_null());

    let lines = worker_input_sent_lines("run-1", 4, Some("probe-9"));
    assert_eq!(lines[0], "sent input to slot 4 (run run-1)");
    assert_eq!(lines[1], "check delivery with: bossctl probe-status probe-9");
    assert_eq!(worker_input_sent_lines("run-1", 4, None).len(), 1);
}

/// Build a live-worker fixture with a caller-chosen slot id, run id, and
/// crew name. Setting `name` explicitly (rather than deriving it from
/// `slot_id` the way production does) lets the resolver tests target each
/// match tier — and the ambiguous-slot / ambiguous-name paths —
/// independently of the roster's slot→name mapping.
fn worker(slot_id: u8, run_id: &str, name: &str) -> LiveWorkerState {
    let mut state = LiveWorkerState::new_spawning(slot_id, run_id, "opus", 0, None);
    state.name = name.to_owned();
    state
}

#[test]
fn format_live_state_short_shows_pool_and_kind_dashes_when_unset() {
    let state = worker(3, "run_a", "Riker");
    let line = format_live_state_short(&state, TmuxListEvidence::Missing);
    assert!(
        line.contains("pool=-") && line.contains("kind=-"),
        "expected pool=- and kind=- placeholders when unset: {line}"
    );
    assert!(
        line.starts_with("slot 3  name=Riker  run=run_a  model=opus  activity=spawning  pool=-  kind=-"),
        "unexpected column order: {line}"
    );
}

#[test]
fn format_live_state_short_renders_declared_wait() {
    let mut state = worker(3, "run_a", "Riker");
    let plain = format_live_state_short(&state, TmuxListEvidence::Missing);
    assert!(!plain.contains("wait_reason"), "{plain}");
    state.wait_reason = Some("bazel test".to_owned());
    state.wait_expires_at = Some("2026-10-09T12:00:00Z".to_owned());
    let line = format_live_state_short(&state, TmuxListEvidence::Missing);
    assert!(
        line.contains(&format!(
            "wait_reason=\"bazel test\"  wait_expires_at={}",
            boss_engine_utils::format_local::format_local_ms(1_791_547_200_000)
        )),
        "{line}"
    );
}

#[test]
fn format_live_state_short_renders_type_project_host_and_start() {
    let mut state = worker(2, "run_c", "Worf");
    state.agent_type = Some("coding".to_owned());
    state.project_id = Some("proj_1".to_owned());
    state.project_name = Some("Dynamic Agents pane layout".to_owned());
    state.host_id = Some("local".to_owned());
    state.started_at = Some("2026-10-09T01:02:03Z".to_owned());
    let line = format_live_state_short(&state, TmuxListEvidence::Missing);
    assert!(
        line.contains("kind=-  type=coding  project=proj_1  host=local  started_at=2026-10-09T01:02:03Z  tool="),
        "expected metadata columns after kind: {line}"
    );
    // Unfiled and older-engine rows print dashes rather than dropping columns.
    let bare = format_live_state_short(&worker(3, "run_d", "Riker"), TmuxListEvidence::Missing);
    assert!(
        bare.contains("type=-  project=-  host=-  started_at=-"),
        "expected placeholder metadata columns: {bare}"
    );
}

#[test]
fn format_live_state_short_renders_product_task_and_pr() {
    let mut state = worker(2, "run_c", "Worf");
    state.kind = Some("pr_review_guide".to_owned());
    state.work_item_id = Some("prgc_1".to_owned());
    state.work_item_name = Some("Review guide: Add header".to_owned());
    state.owning_work_item_id = Some("task_owner".to_owned());
    state.owning_work_item_title = Some("Owning task".to_owned());
    state.product_name = Some("isse".to_owned());
    state.work_item_short_id = Some(11);
    state.pr_url = Some("https://github.com/spinyfin/isse/pull/6".to_owned());
    let line = format_live_state_short(&state, TmuxListEvidence::Missing);
    assert!(
        line.contains("product=\"isse\"  task=T11  pr=isse#6"),
        "expected product/task/pr columns: {line}"
    );
    assert!(
        line.contains("work_item=task_owner  work_item_name=\"Owning task\""),
        "{line}"
    );
    let bare = format_live_state_short(&worker(3, "run_d", "Riker"), TmuxListEvidence::Missing);
    assert!(
        bare.contains("product=\"-\"  task=-  pr=-"),
        "expected placeholders: {bare}"
    );
    assert_eq!(pr_compact_label("https://example.com/x/y/pull/1"), None);
    assert_eq!(pr_compact_label("https://notgithub.com/x/y/pull/1"), None);
    assert_eq!(pr_compact_label("https://github.com//y/pull/1"), None);
}

#[test]
fn project_status_label_distinguishes_unfiled_from_unreported() {
    let mut state = worker(1, "run_e", "Data");
    assert_eq!(project_status_label(&state), None, "older engine: no claim");
    state.host_id = Some("local".to_owned());
    assert_eq!(project_status_label(&state).as_deref(), Some("Unfiled"));
    state.project_id = Some("proj_9".to_owned());
    assert_eq!(project_status_label(&state).as_deref(), Some("proj_9"));
    state.project_name = Some("Nine".to_owned());
    assert_eq!(project_status_label(&state).as_deref(), Some("Nine (proj_9)"));
}

#[test]
fn format_live_state_short_renders_stamped_pool_and_kind() {
    let mut state = worker(5, "run_b", "Data");
    state.pool = Some("automation".to_owned());
    state.kind = Some("automation_triage".to_owned());
    state.held = true;
    let line = format_live_state_short(&state, TmuxListEvidence::FetchFailed);
    assert!(
        line.contains("pool=automation") && line.contains("kind=automation_triage"),
        "expected stamped pool+kind: {line}"
    );
    assert!(
        line.contains("held=true  tmux_session=-  adoption_state=probe_unavailable"),
        "held and fetch-failed tmux evidence should trail the row: {line}"
    );
}

#[test]
fn format_live_state_short_renders_tmux_observability_fields() {
    let state = worker(5, "exec_tmux", "Data");
    let status = TmuxWorkerStatus::builder()
        .execution_id("exec_tmux")
        .session_name("boss-worker-5")
        .adoption_state(TmuxAdoptionState::Adopted)
        .pane_dead(false)
        .last_output_at("2026-08-19T12:00:00Z")
        .attach_command("/opt/homebrew/bin/tmux -L boss attach-session -t boss-worker-5")
        .build();
    let line = format_live_state_short(&state, TmuxListEvidence::Present(&status));
    assert!(line.contains("tmux_session=boss-worker-5"), "missing session: {line}");
    assert!(
        line.contains("adoption_state=adopted"),
        "missing adoption state: {line}"
    );
    assert!(line.contains("pane_dead=false"), "missing pane state: {line}");
    assert!(
        line.contains("window_activity_at=2026-08-19T12:00:00Z"),
        "missing output time: {line}"
    );
}

#[test]
fn format_live_state_short_distinguishes_missing_row_from_fetch_failure() {
    let state = worker(1, "run_c", "Geordi");
    let missing = format_live_state_short(&state, TmuxListEvidence::Missing);
    let failed = format_live_state_short(&state, TmuxListEvidence::FetchFailed);
    assert!(
        missing.contains("adoption_state=no_status"),
        "engine answered with no row: {missing}"
    );
    assert!(
        failed.contains("adoption_state=probe_unavailable"),
        "engine could not answer: {failed}"
    );
}

fn adopted_status(session_name: Option<&str>, attach_command: Option<&str>) -> TmuxWorkerStatus {
    TmuxWorkerStatus::builder()
        .execution_id("exec_attach")
        .maybe_session_name(session_name)
        .adoption_state(TmuxAdoptionState::Adopted)
        .pane_dead(false)
        .maybe_attach_command(attach_command)
        .build()
}

#[test]
fn attach_command_from_status_refuses_non_adopted() {
    let status = TmuxWorkerStatus::builder()
        .execution_id("exec_attach")
        .session_name("boss-worker-1")
        .adoption_state(TmuxAdoptionState::TokenMismatch)
        .pane_dead(false)
        .attach_command("tmux -L boss attach-session -t boss-worker-1")
        .build();
    let err = attach_command_from_status("exec_attach", &status).unwrap_err();
    assert!(
        err.to_string().contains("adoption_state=token_mismatch"),
        "unexpected refusal: {err}"
    );
}

#[test]
fn attach_command_from_status_refuses_adopted_without_session_name() {
    let status = adopted_status(None, Some("/usr/bin/tmux -L boss attach-session -t missing"));
    let err = attach_command_from_status("exec_attach", &status).unwrap_err();
    assert!(
        err.to_string().contains("has no tmux session name"),
        "unexpected refusal: {err}"
    );
}

#[test]
fn attach_command_from_status_prints_engine_command_without_exec() {
    let command = "/opt/homebrew/bin/tmux -L boss attach-session -t boss-worker-5";
    let status = adopted_status(Some("boss-worker-5"), Some(command));
    let attach = attach_command_from_status("exec_attach", &status).expect("adopted status is attachable");
    assert_eq!(attach.session_name, "boss-worker-5");
    assert_eq!(attach.command, command);
    assert!(
        !attach.command.starts_with("exec "),
        "operator paste must not exec the shell: {}",
        attach.command
    );
}

fn task(id: &str, kind: TaskKind) -> Task {
    Task::builder()
        .id(id)
        .product_id("prod_1")
        .kind(kind)
        .name("n")
        .description("")
        .status(TaskStatus::Todo)
        .created_at("")
        .updated_at("")
        .build()
}

fn product(id: &str) -> Product {
    Product::builder()
        .id(id)
        .name("n")
        .slug("n")
        .description("")
        .status("active")
        .created_at("")
        .updated_at("")
        .build()
}

fn project(id: &str) -> Project {
    Project::builder()
        .id(id)
        .product_id("prod_1")
        .name("n")
        .slug("n")
        .description("")
        .goal("")
        .status(ProjectStatus::Planned)
        .created_at("")
        .updated_at("")
        .build()
}

// ---- resolve_document_path ---------------------------------------------

#[test]
fn resolve_document_path_leaves_absolute_path_untouched() {
    let cwd = Path::new("/some/other/dir");
    assert_eq!(resolve_document_path(cwd, "/abs/path/notes.md"), "/abs/path/notes.md");
}

#[test]
fn resolve_document_path_joins_relative_path_against_cwd() {
    let cwd = Path::new("/home/user/project");
    assert_eq!(
        resolve_document_path(cwd, "docs/notes.md"),
        "/home/user/project/docs/notes.md"
    );
}

// ---- resolve_agent_ref -------------------------------------------------

#[test]
fn resolves_by_exact_run_id() {
    let states = [worker(1, "exec_abc", "Riker"), worker(2, "exec_def", "Data")];
    let resolved = resolve_agent_ref("exec_def", &states).expect("run id should resolve");
    assert_eq!(resolved.run_id, "exec_def");
    assert_eq!(resolved.slot_id, 2);
}

#[test]
fn resolves_by_numeric_slot_id() {
    let states = [worker(1, "exec_abc", "Riker"), worker(7, "exec_def", "Yar")];
    let resolved = resolve_agent_ref("7", &states).expect("slot id should resolve");
    assert_eq!(resolved.slot_id, 7);
    assert_eq!(resolved.run_id, "exec_def");
}

#[test]
fn run_slot_and_persona_references_resolve_to_the_same_focus_target() {
    // `agents focus` sends only the resolved run id to the engine, so the
    // three reference forms must be interchangeable.
    let states = [worker(1, "exec_abc", "Riker"), worker(7, "exec_def", "Yar")];
    for reference in ["exec_def", "7", "yar"] {
        assert_eq!(
            resolve_agent_ref(reference, &states)
                .expect("reference should resolve")
                .run_id,
            "exec_def",
            "{reference}"
        );
    }
}

#[test]
fn resolves_by_name_case_insensitive() {
    let states = [worker(1, "exec_abc", "Riker"), worker(2, "exec_def", "Data")];
    let resolved = resolve_agent_ref("dATa", &states).expect("crew name should resolve");
    assert_eq!(resolved.slot_id, 2);
    assert_eq!(resolved.run_id, "exec_def");
}

#[test]
fn resolves_durable_personas_independently_of_slots_including_overflow() {
    let states = [worker(27, "local", "Riker"), worker(241, "remote", "Ensign 1 (Remote)")];
    assert_eq!(resolve_agent_ref("riker", &states).unwrap().run_id, "local");
    assert_eq!(
        resolve_agent_ref("ENSIGN 1 (REMOTE)", &states).unwrap().run_id,
        "remote"
    );
    assert_eq!(resolve_agent_ref("241", &states).unwrap().run_id, "remote");
    let panes = [hosted_pane(9, "historical", "Ensign 2", HostedPaneState::Husk)];
    assert_eq!(
        resolve_hosted_pane_ref("ensign 2", &panes).unwrap().unwrap().run_id,
        "historical"
    );
}

#[test]
fn missing_overflow_and_remote_names_never_become_work_item_selectors() {
    for name in ["Ensign 1", "ensign 56", "Ensign 3 (Remote)", "riker (REMOTE)"] {
        assert!(looks_like_name_or_slot(name), "{name}");
        assert!(!work_item_fallback_eligible(name), "{name}");
    }
    assert!(!looks_like_name_or_slot("Ensign engineering"));
}

/// Slot 4's crew name is "La Forge" — the space is part of the name,
/// and the case-insensitive *exact* match honours it.
#[test]
fn resolves_multiword_name_with_space() {
    let states = [worker(4, "exec_d", "La Forge")];
    let resolved = resolve_agent_ref("la forge", &states).expect("multi-word name should resolve");
    assert_eq!(resolved.slot_id, 4);
}

/// A numeric reference that matches one worker's run id and *also*
/// another worker's slot resolves to the run-id match — a defensive
/// case, since real run ids are never bare numbers, but it pins the
/// tier order (run id before slot).
#[test]
fn run_id_match_takes_precedence_over_slot() {
    let states = [worker(2, "1", "Data"), worker(1, "exec_a", "Riker")];
    let resolved = resolve_agent_ref("1", &states).expect("run id tier should win");
    assert_eq!(resolved.run_id, "1");
    assert_eq!(resolved.slot_id, 2, "run-id match must win over the slot match");
}

/// A reference that matches one worker's run id and *also* another
/// worker's name resolves to the run-id match — the run-id tier is
/// consulted first and short-circuits.
#[test]
fn run_id_match_takes_precedence_over_name() {
    let states = [worker(1, "shared", "Riker"), worker(2, "exec_def", "shared")];
    let resolved = resolve_agent_ref("shared", &states).expect("run id tier should win");
    assert_eq!(resolved.slot_id, 1, "run-id match must win over the name match");
    assert_eq!(resolved.run_id, "shared");
}

/// A numeric reference that matches one worker's slot and *also*
/// another worker's (numeric) name resolves to the slot match — the
/// slot tier is consulted before the name tier.
#[test]
fn slot_match_takes_precedence_over_name() {
    let states = [worker(5, "exec_abc", "Data"), worker(2, "exec_def", "5")];
    let resolved = resolve_agent_ref("5", &states).expect("slot tier should win");
    assert_eq!(resolved.slot_id, 5, "slot match must win over the name match");
    assert_eq!(resolved.run_id, "exec_abc");
}

#[test]
fn ambiguous_name_reports_all_candidates() {
    let states = [worker(1, "exec_abc", "Data"), worker(2, "exec_def", "Data")];
    let err = resolve_agent_ref("data", &states).expect_err("two workers share a name");
    let msg = err.to_string();
    assert!(msg.contains("matches multiple live workers"), "message was: {msg}");
    assert!(msg.contains("slot 1 (Data) run exec_abc"), "message was: {msg}");
    assert!(msg.contains("slot 2 (Data) run exec_def"), "message was: {msg}");
}

#[test]
fn ambiguous_slot_reports_all_candidates() {
    let states = [worker(3, "exec_abc", "Worf"), worker(3, "exec_def", "Riker")];
    let err = resolve_agent_ref("3", &states).expect_err("two workers share a slot");
    let msg = err.to_string();
    assert!(msg.contains("matches multiple live workers"), "message was: {msg}");
    assert!(msg.contains("slot 3 (Worf) run exec_abc"), "message was: {msg}");
    assert!(msg.contains("slot 3 (Riker) run exec_def"), "message was: {msg}");
}

#[test]
fn no_match_errors_with_live_candidates() {
    let states = [worker(2, "exec_def", "Data"), worker(1, "exec_abc", "Riker")];
    let err = resolve_agent_ref("nonesuch", &states).expect_err("no worker matches");
    let msg = err.to_string();
    assert!(msg.contains("no live worker matches `nonesuch`"), "message was: {msg}");
    // The candidate summary is appended and sorted by slot id.
    assert!(
        msg.contains("Live: slot 1 (Riker), slot 2 (Data)"),
        "message was: {msg}"
    );
}

#[test]
fn no_match_with_no_live_workers() {
    let err = resolve_agent_ref("anything", &[]).expect_err("no workers at all");
    let msg = err.to_string();
    assert!(msg.contains("no live worker matches `anything`"), "message was: {msg}");
    assert!(msg.contains("no live workers"), "message was: {msg}");
}

// ---- agents stop fallback ---------------------------------------------

/// `agents stop` must remain usable for a worker the engine has lost track
/// of — the shape whose `LiveWorkerState` was cleared while its process
/// kept running. An `exec_…` selector that misses the live list is the
/// signal that lets `agents_stop` forward it to the engine anyway rather
/// than reporting `no live worker matches` and leaving `kill <pid>` as
/// the only way to stop it.
#[test]
fn execution_ids_are_recognised_for_the_untracked_stop_fallback() {
    assert!(looks_like_execution_id("exec_18c6a6add38b5fe0_97"));
    assert!(looks_like_execution_id("exec_"));
}

/// The fallback must stay narrow. A crew name or slot number that misses
/// is far more likely a typo than a stranded worker, and forwarding it to
/// the engine as a run id would turn a clear error into a silent no-op.
#[test]
fn names_and_slots_do_not_get_the_untracked_stop_fallback() {
    assert!(!looks_like_execution_id("Worf"));
    assert!(!looks_like_execution_id("3"));
    assert!(!looks_like_execution_id("markdown-striping"));
    assert!(!looks_like_execution_id("task_abc"));
}

// ---- pick_unique -------------------------------------------------------

#[test]
fn pick_unique_returns_sole_match() {
    let states = [worker(4, "exec_abc", "La Forge")];
    let resolved = pick_unique("La Forge", vec![&states[0]], &states).expect("exactly one match");
    assert_eq!(resolved.slot_id, 4);
    assert_eq!(resolved.run_id, "exec_abc");
}

#[test]
fn pick_unique_bails_on_multiple_matches() {
    let states = [worker(1, "exec_abc", "Riker"), worker(2, "exec_def", "Data")];
    let err = pick_unique("x", vec![&states[0], &states[1]], &states).expect_err("two matches");
    let msg = err.to_string();
    assert!(msg.contains("`x` matches multiple live workers"), "message was: {msg}");
    assert!(msg.contains("slot 1 (Riker) run exec_abc"), "message was: {msg}");
    assert!(msg.contains("slot 2 (Data) run exec_def"), "message was: {msg}");
}

// ---- live_candidates_summary ------------------------------------------

#[test]
fn summary_reports_no_live_workers_when_empty() {
    assert_eq!(live_candidates_summary(&[]), "no live workers");
}

#[test]
fn summary_lists_workers_sorted_by_slot_id() {
    // Deliberately out of slot order on input to prove the sort.
    let states = [worker(2, "exec_def", "Data"), worker(1, "exec_abc", "Riker")];
    assert_eq!(live_candidates_summary(&states), "Live: slot 1 (Riker), slot 2 (Data)");
}

// ---- resolve_hosted_pane_ref / no_worker_matches_error -----------------

fn hosted_pane(slot_id: u8, run_id: &str, crew_name: &str, state: HostedPaneState) -> HostedPaneStatus {
    HostedPaneStatus {
        slot_id,
        run_id: run_id.to_owned(),
        crew_name: crew_name.to_owned(),
        summary: None,
        task_title: None,
        state,
    }
}

/// A crew name the app still displays, backing a run the live registry
/// has dropped entirely, must still resolve — by name, by slot, and by
/// run id.
#[test]
fn resolves_terminal_entry_live_process_pane_by_name_slot_and_run_id() {
    let panes = [hosted_pane(
        1,
        "exec_riker",
        "Riker",
        HostedPaneState::LiveProcessNoRegistry {
            evidence: "durably-recorded shell pid 33112 is alive".to_owned(),
        },
    )];
    let by_name = resolve_hosted_pane_ref("riker", &panes)
        .expect("no ambiguity")
        .expect("name should resolve");
    assert_eq!(by_name.run_id, "exec_riker");
    let by_slot = resolve_hosted_pane_ref("1", &panes)
        .expect("no ambiguity")
        .expect("slot should resolve");
    assert_eq!(by_slot.crew_name, "Riker");
    let by_run = resolve_hosted_pane_ref("exec_riker", &panes)
        .expect("no ambiguity")
        .expect("run id should resolve");
    assert_eq!(by_run.slot_id, 1);
}

#[test]
fn durable_occupant_renderings_name_agents_stop_and_omit_retire_pane() {
    let pane = hosted_pane(
        1,
        "exec_riker",
        "Riker",
        HostedPaneState::DurableOccupantNoRegistry {
            status: "running".to_owned(),
        },
    );
    for out in [
        durable_occupant_list_line(&pane, "running"),
        durable_occupant_detail_lines(&pane, "running"),
    ] {
        assert!(out.contains("agents stop exec_riker"), "output was: {out}");
        assert!(!out.contains("retire-pane"), "output was: {out}");
    }
}

#[test]
fn resolve_hosted_pane_ref_misses_return_none_not_error() {
    let panes = [hosted_pane(1, "exec_riker", "Riker", HostedPaneState::Husk)];
    assert!(
        resolve_hosted_pane_ref("nonesuch", &panes)
            .expect("a miss is not an error")
            .is_none()
    );
}

#[test]
fn resolve_hosted_pane_ref_bails_on_ambiguous_name() {
    let panes = [
        hosted_pane(1, "exec_a", "Data", HostedPaneState::Husk),
        hosted_pane(2, "exec_b", "Data", HostedPaneState::Husk),
    ];
    let err = resolve_hosted_pane_ref("data", &panes).expect_err("two panes share a name");
    let msg = err.to_string();
    assert!(msg.contains("matches multiple tracked panes"), "message was: {msg}");
}

#[test]
fn resolve_hosted_pane_ref_prefers_live_pane_over_husk_with_reused_name() {
    let panes = [
        hosted_pane(1, "exec_old", "Data", HostedPaneState::Husk),
        hosted_pane(2, "exec_new", "Data", HostedPaneState::Live),
    ];
    let pane = resolve_hosted_pane_ref("data", &panes)
        .expect("a live pane disambiguates")
        .expect("name matches");
    assert_eq!(pane.run_id, "exec_new");
}

/// Requirement: a total miss must list what was searched, including
/// the non-live candidates — not only the live crew.
#[test]
fn no_worker_matches_error_lists_non_live_candidates_too() {
    let states = [worker(2, "exec_data", "Data")];
    let hosted = [
        hosted_pane(2, "exec_data", "Data", HostedPaneState::Live),
        hosted_pane(
            1,
            "exec_riker",
            "Riker",
            HostedPaneState::LiveProcessNoRegistry {
                evidence: "durably-recorded shell pid 33112 is alive".to_owned(),
            },
        ),
        hosted_pane(3, "exec_worf", "Worf", HostedPaneState::Husk),
    ];
    let err = no_worker_matches_error("nonesuch", &states, &hosted);
    let msg = err.to_string();
    assert!(msg.contains("Live: slot 2 (Data)"), "message was: {msg}");
    assert!(msg.contains("Also tracked (not live)"), "message was: {msg}");
    assert!(
        msg.contains("slot 1 (Riker) run exec_riker [terminal entry, live process]"),
        "message was: {msg}"
    );
    assert!(msg.contains("slot 3 (Worf) run exec_worf [husk]"), "message was: {msg}");
    // The Live-classified pane is not double-listed in the "not live" tail.
    assert!(!msg.contains("slot 2 (Data) run exec_data ["), "message was: {msg}");
}

#[test]
fn no_worker_matches_error_omits_tail_when_nothing_non_live() {
    let err = no_worker_matches_error("nonesuch", &[], &[]);
    assert_eq!(err.to_string(), "no worker matches `nonesuch`. no live workers");
}

// ---- looks_like_name_or_slot ------------------------------------------

#[test]
fn numeric_slot_looks_like_name_or_slot() {
    assert!(looks_like_name_or_slot("5"));
    assert!(looks_like_name_or_slot("0"));
    assert!(looks_like_name_or_slot("300"));
}

#[test]
fn roster_name_looks_like_name_or_slot_case_insensitive() {
    assert!(looks_like_name_or_slot("Riker"));
    assert!(looks_like_name_or_slot("riker"));
    assert!(looks_like_name_or_slot("LA FORGE"));
}

#[test]
fn non_slot_references_do_not_look_like_name_or_slot() {
    assert!(!looks_like_name_or_slot("exec_18ad9f"));
    assert!(!looks_like_name_or_slot("Picard"));
}

// ---- work_item_fallback_eligible --------------------------------------

#[test]
fn work_item_fallback_excludes_slot_shaped_references_and_crew_names() {
    assert!(!work_item_fallback_eligible("1"));
    assert!(!work_item_fallback_eligible("300"));
    assert!(!work_item_fallback_eligible("riker"));
}

#[test]
fn work_item_fallback_allows_work_item_and_execution_references() {
    assert!(work_item_fallback_eligible("exec_18ad9f"));
    assert!(work_item_fallback_eligible("T1"));
    assert!(work_item_fallback_eligible("task_123"));
}

// ---- WorkItem::primary_id ---------------------------------------------

#[test]
fn primary_id_for_each_work_item_variant() {
    assert_eq!(WorkItem::Product(product("prod_9")).primary_id(), "prod_9");
    assert_eq!(WorkItem::Project(project("proj_9")).primary_id(), "proj_9");
    assert_eq!(WorkItem::Task(task("task_9", TaskKind::Task)).primary_id(), "task_9");
    assert_eq!(
        WorkItem::Chore(task("chore_9", TaskKind::Chore)).primary_id(),
        "chore_9"
    );
}

// ---- parse_transcript_tail_events --------------------------------------

use boss_engine::transcript_markdown::TranscriptEventKind;

fn assistant_texts(events: &[boss_engine::transcript_markdown::TranscriptEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            TranscriptEventKind::AssistantText(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn parse_transcript_tail_events_reads_claude_dialect_without_a_driver() {
    let jsonl = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;
    let events = parse_transcript_tail_events(jsonl, None, "/tmp/t.jsonl").expect("claude dialect must parse");
    assert_eq!(assistant_texts(&events), vec!["hi".to_owned()]);
}

#[test]
fn parse_transcript_tail_events_falls_back_to_the_grok_driver_for_acp_records() {
    // Grok's raw ACP `session/update` envelope carries no top-level
    // `type` field, so the direct schema check must fail before the
    // driver fallback kicks in — this is the exact shape
    // `bossctl agents transcript` received for a Grok run and rendered
    // nothing for.
    let jsonl = concat!(
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"[blocked] reason=\"needs a decision\""}}}}"#,
    );
    assert!(
        boss_engine::transcript_markdown::parse_transcript_checked(jsonl).is_err(),
        "raw ACP content must not match the Claude/Codex schema directly"
    );
    let events = parse_transcript_tail_events(jsonl, Some("grok"), "/tmp/t.jsonl").expect("grok driver must normalize");
    assert!(
        assistant_texts(&events)
            .iter()
            .any(|text| text.contains("[blocked] reason=\"needs a decision\"")),
        "grok ACP prose must survive the driver-aware fallback parse; got {events:?}",
    );
}

#[test]
fn parse_transcript_tail_events_errors_when_driver_resolves_but_cannot_normalize_content() {
    // A resolvable driver slug that still can't make sense of the tail
    // content (e.g. a Grok tail window landing entirely on a
    // `session_update` variant `parse_acp_envelope` maps to `Unknown`,
    // or any other non-empty content the driver silently drops) must
    // not swallow the original schema error into an empty transcript:
    // `parse_transcript_tail_events` documents that content it cannot
    // normalize is an error, never an empty render.
    let jsonl = concat!(
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"totally_unknown_variant","foo":"bar"}}}"#,
    );
    assert!(
        boss_engine::transcript_markdown::parse_transcript_checked(jsonl).is_err(),
        "raw ACP content must not match the Claude/Codex schema directly"
    );
    let err = parse_transcript_tail_events(jsonl, Some("grok"), "/tmp/t.jsonl")
        .expect_err("a resolvable driver that normalizes to nothing must still surface the schema error");
    assert!(err.to_string().contains("rendering transcript"), "got: {err}");
}

#[test]
fn parse_transcript_tail_events_errors_when_no_driver_can_normalize_unknown_content() {
    let jsonl = r#"{"totally":"unrecognised"}"#;
    let err = parse_transcript_tail_events(jsonl, None, "/tmp/t.jsonl")
        .expect_err("unrecognised content with no driver to fall back on must still error");
    assert!(err.to_string().contains("rendering transcript"));
}

#[test]
fn parse_transcript_tail_events_grok_joins_tool_call_and_surfaces_hook_events() {
    // A `tool_call` / `tool_call_update` pair only joins into one
    // `ToolUse` (no spurious filler for the update line) because
    // `parse_transcript_with_driver` builds a stateful
    // `GrokTranscriptSession` for the whole tail — an isolated
    // per-line normalize (a regression back to
    // `normalize_transcript_entry`) would instead see the update in
    // isolation, fail the `toolCallId` correlation, and emit an
    // extra `{"type":"system"}` filler event with no subtype. A
    // `hook_execution` record must also surface as a system event so
    // hook events render alongside assistant text and tool calls/results.
    let jsonl = concat!(
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"tool_call","toolCallId":"call-1","title":"run_terminal_command","rawInput":{"command":"echo hi"}}}}"#,
        "\n",
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"tool_call_update","toolCallId":"call-1","rawOutput":{"exit_code":0,"output":"hi"}}}}"#,
        "\n",
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"hook_execution","event_name":"Stop"}}}"#,
    );
    let events = parse_transcript_tail_events(jsonl, Some("grok"), "/tmp/t.jsonl").expect("grok driver must normalize");

    let tool_uses: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            TranscriptEventKind::ToolUse { name, input } => Some((name.as_str(), input)),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_uses.len(),
        1,
        "expected exactly one joined tool call; got {events:?}"
    );
    assert_eq!(tool_uses[0].0, "Bash");
    assert_eq!(tool_uses[0].1, &serde_json::json!({"command": "echo hi"}));

    let system_events: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            TranscriptEventKind::System { subtype, .. } => Some(subtype.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        system_events,
        vec![Some("hook_execution".to_owned())],
        "the tool_call_update must join silently (no unmatched filler) and the hook \
         execution must be the only system event; got {events:?}",
    );

    let render_opts = boss_engine::transcript_markdown::RenderOpts {
        hide_tools: true,
        ..Default::default()
    };
    let segments = boss_engine::transcript_markdown::events_to_segments(&events, &render_opts);
    assert!(
        segments
            .iter()
            .all(|segment| segment.role != boss_engine::transcript_markdown::SegmentRole::Tool),
        "--no-tools must drop the Grok tool segment exactly as it does for Claude; got {segments:?}",
    );
}

#[test]
fn parse_transcript_tail_events_errors_when_driver_slug_is_unknown() {
    let jsonl = r#"{"totally":"unrecognised"}"#;
    let err = parse_transcript_tail_events(jsonl, Some("not-a-real-driver"), "/tmp/t.jsonl")
        .expect_err("an unresolvable driver slug must not swallow the schema error");
    assert!(err.to_string().contains("rendering transcript"));
}

#[test]
fn parse_transcript_tail_events_normalizes_registered_kiro() {
    let jsonl = concat!(
        r#"{"id":"u","timestamp":"2026-12-03T17:31:13.158Z","payload":{"type":"user","content":[{"type":"text","text":"do the work"}]}}"#,
        "\n",
        r#"{"id":"call","timestamp":"2026-12-03T17:31:14.341Z","payload":{"type":"tool_call","toolName":"read_file","toolCallId":"c1","args":{"path":"/tmp/marker"}}}"#,
        "\n",
        r#"{"id":"result","timestamp":"2026-12-03T17:31:20.457Z","payload":{"type":"tool_result","success":true,"toolCallId":"c1","content":"marker"}}"#,
        "\n",
        r#"{"id":"a","timestamp":"2026-12-03T17:31:21.609Z","payload":{"type":"assistant","content":[{"type":"text","text":"[blocked] reason=\"needs a coordinator decision\""}]}}"#,
        "\n",
    );
    assert!(
        boss_engine::transcript_markdown::parse_transcript_checked(jsonl).is_err(),
        "raw kiro messages.jsonl must not match the Claude/Codex schema directly"
    );
    let events = parse_transcript_tail_events(jsonl, Some("kiro"), "/tmp/t.jsonl").expect("kiro driver must normalize");
    assert!(
        assistant_texts(&events)
            .iter()
            .any(|text| text.contains("[blocked] reason=\"needs a coordinator decision\"")),
        "kiro assistant prose must survive the CLI transcript fallback; got {events:?}",
    );
    assert!(
        events.iter().any(|event| matches!(
            &event.kind,
            TranscriptEventKind::ToolResult { output, is_error: false } if output == "marker"
        )),
        "kiro tool_result must join through the CLI parse path; got {events:?}",
    );
}

#[tokio::test]
async fn launch_retries_only_cap_refusals() {
    use std::cell::Cell;
    use std::time::Duration;
    for (wait, message, expected) in [
        (true, "main pool already at hard cap (16); cannot force-dispatch x", 2),
        (false, "main pool already at hard cap (16); cannot force-dispatch x", 1),
        (true, "unmet dependency", 1),
    ] {
        let calls = Cell::new(0);
        let response = launch_with_retry(
            || {
                calls.set(calls.get() + 1);
                let message = if calls.get() == 1 { message } else { "different error" };
                async move {
                    Ok(FrontendEvent::WorkError {
                        message: message.into(),
                    })
                }
            },
            wait,
            None,
            Duration::ZERO,
            Duration::ZERO,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(calls.get(), expected);
        assert!(
            matches!(response, FrontendEvent::WorkError { message: m } if m == if expected == 2 { "different error" } else { message })
        );
    }
}

#[tokio::test]
async fn launch_does_not_retry_transport_errors() {
    let calls = std::cell::Cell::new(0);
    let error = launch_with_retry(
        || {
            calls.set(calls.get() + 1);
            async { bail!("connection lost") }
        },
        true,
        None,
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(calls.get(), 1);
    assert!(error.to_string().contains("connection lost"));
}

#[tokio::test]
async fn launch_short_deadline_returns_cap_refusal_without_another_request() {
    use std::time::Duration;
    let calls = std::cell::Cell::new(0);
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        launch_with_retry(
            || {
                calls.set(calls.get() + 1);
                async {
                    Ok(FrontendEvent::WorkError {
                        message: "pool already at hard cap (16)".into(),
                    })
                }
            },
            true,
            Some(tokio::time::Instant::now() + Duration::from_millis(10)),
            Duration::from_secs(5),
            Duration::from_secs(5),
            |_| {},
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(calls.get(), 1);
    let text = response.to_string();
    assert!(text.contains("timed out after"), "{text}");
    assert!(text.contains("pool already at hard cap (16)"), "{text}");
}

#[tokio::test]
async fn launch_expired_deadline_never_sends() {
    let calls = std::cell::Cell::new(0);
    let result = launch_with_retry(
        || {
            calls.set(calls.get() + 1);
            async {
                Ok(FrontendEvent::WorkError {
                    message: "unexpected".into(),
                })
            }
        },
        true,
        Some(tokio::time::Instant::now()),
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        |_| {},
    )
    .await;
    assert!(result.is_err());
    assert_eq!(calls.get(), 0);
}

#[tokio::test(start_paused = true)]
async fn launch_backoff_doubles_caps_and_notifies_once() {
    use std::{cell::RefCell, time::Duration};
    let attempts = RefCell::new(Vec::new());
    let notices = RefCell::new(Vec::new());
    let response = launch_with_retry(
        || {
            let mut attempts = attempts.borrow_mut();
            attempts.push(tokio::time::Instant::now());
            let message = if attempts.len() <= 4 {
                boss_protocol::pool_hard_cap_refusal_message("main", 16, "ready")
            } else {
                "finished waiting".to_owned()
            };
            async move { Ok(FrontendEvent::WorkError { message }) }
        },
        true,
        None,
        Duration::from_secs(5),
        Duration::from_secs(12),
        |message| notices.borrow_mut().push(message.to_owned()),
    )
    .await
    .unwrap();
    assert!(matches!(response, FrontendEvent::WorkError { message } if message == "finished waiting"));
    let gaps: Vec<_> = attempts.borrow().windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(gaps, [5, 10, 12, 12].map(Duration::from_secs));
    assert_eq!(*notices.borrow(), ["waiting for a worker slot (pool at hard cap)"]);
}

#[test]
fn reveal_ambiguous_text_prints_actionable_selectors_without_duplicating_message() {
    let event = FrontendEvent::WorkItemRevealAmbiguous {
        selector: "T42".into(),
        message: "T42 exists in Boss and isse — which one?".into(),
        candidates: vec![
            boss_protocol::WorkItemRevealChoice {
                id: "task_boss".into(),
                name: "Boss row".into(),
                product_name: "Boss".into(),
                product_slug: "boss".into(),
                status: "active".into(),
            },
            boss_protocol::WorkItemRevealChoice {
                id: "task_isse".into(),
                name: "isse row".into(),
                product_name: "isse".into(),
                product_slug: "isse".into(),
                status: "todo".into(),
            },
        ],
    };

    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = handle_reveal_response(event, false, &mut out, &mut err);
    let bail_msg = result.expect_err("ambiguous reveal must fail").to_string();
    let stdout = String::from_utf8(out).unwrap();
    let stderr = String::from_utf8(err).unwrap();

    assert!(stdout.is_empty(), "text mode should not write to stdout: {stdout}");
    assert!(
        stderr.contains("T42 exists in Boss and isse — which one?"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("task_boss (boss/42)") && stderr.contains("Boss — Boss row [active]"),
        "stderr must include canonical id and slug/n for Boss: {stderr}"
    );
    assert!(
        stderr.contains("task_isse (isse/42)") && stderr.contains("isse — isse row [todo]"),
        "stderr must include canonical id and slug/n for isse: {stderr}"
    );
    assert_ne!(
        bail_msg, "T42 exists in Boss and isse — which one?",
        "bail must not duplicate the full ambiguity message"
    );
    assert!(
        bail_msg.contains("ambiguous") && bail_msg.contains("ids above"),
        "bail_msg={bail_msg}"
    );
}

#[test]
fn reveal_ambiguous_json_emits_structured_candidates_with_product_slug() {
    let event = FrontendEvent::WorkItemRevealAmbiguous {
        selector: "T42".into(),
        message: "T42 exists in Boss and isse — which one?".into(),
        candidates: vec![
            boss_protocol::WorkItemRevealChoice {
                id: "task_boss".into(),
                name: "Boss row".into(),
                product_name: "Boss".into(),
                product_slug: "boss".into(),
                status: "active".into(),
            },
            boss_protocol::WorkItemRevealChoice {
                id: "task_isse".into(),
                name: "isse row".into(),
                product_name: "isse".into(),
                product_slug: "isse".into(),
                status: "todo".into(),
            },
        ],
    };

    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = handle_reveal_response(event, true, &mut out, &mut err);
    assert!(result.is_err(), "ambiguous reveal must fail in JSON mode too");
    assert!(err.is_empty(), "JSON mode should not write text to stderr");

    let payload: serde_json::Value = serde_json::from_slice(&out).expect("valid JSON on stdout");
    assert_eq!(payload["status"], "ambiguous");
    assert_eq!(payload["selector"], "T42");
    assert_eq!(payload["message"], "T42 exists in Boss and isse — which one?");
    let candidates = payload["candidates"].as_array().expect("candidates array");
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["id"], "task_boss");
    assert_eq!(candidates[0]["product_slug"], "boss");
    assert_eq!(candidates[1]["id"], "task_isse");
    assert_eq!(candidates[1]["product_slug"], "isse");
}

#[test]
fn kiro_tail_without_sensitive_call_withholds_result_in_both_renderers() {
    let jsonl = r#"{"payload":{"type":"tool_result","toolCallId":"secret","success":true,"content":"violet-rose-42"}}"#;
    let events = parse_transcript_tail_events(jsonl, Some("kiro"), "/tmp/messages.jsonl").unwrap();
    let opts = boss_engine::transcript_markdown::RenderOpts::default();
    let text = boss_engine::transcript_markdown::render_text(&events, &opts);
    let markdown = boss_engine::transcript_markdown::segments_to_markdown(
        &boss_engine::transcript_markdown::events_to_segments(&events, &opts),
    );
    for rendered in [text, markdown] {
        assert!(!rendered.contains("violet-rose-42"), "{rendered}");
        assert!(rendered.contains("output withheld"), "{rendered}");
    }
}

#[test]
fn agents_list_labels_overflow_slots() {
    for slot in [60, 61, 68, 69, 200] {
        let line = format_live_state_short(&worker(slot, "overflow-run", "Riker"), TmuxListEvidence::Missing);
        assert_eq!(line.contains("overflow=true"), (61..=68).contains(&slot));
    }
}

#[test]
fn recovery_status_uses_a_local_deadline_and_marks_elapsed_waits() {
    let mut state = worker(3, "run_a", "Riker");
    state.recovery_status = Some("waiting on Kiro rate limit".into());
    state.recovery_resume_at = Some(1);
    assert_eq!(
        recovery_caption(&state).as_deref(),
        Some("waiting on Kiro rate limit; resuming now")
    );
    state.recovery_resume_at = Some(4_000_000_000);
    let expected = boss_engine_utils::format_local::format_local_ms(4_000_000_000_000);
    assert_eq!(
        recovery_caption(&state).unwrap(),
        format!("waiting on Kiro rate limit; resumes at {expected}")
    );
}
