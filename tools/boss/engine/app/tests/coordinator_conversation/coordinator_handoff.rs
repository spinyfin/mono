// Behaviour tests for `FrontendRequest::GetCoordinatorHandoff` /
// `SetCoordinatorHandoff` — `boss handoff show` / `boss handoff write`,
// dispatched into `app::coordinator_handoff`.

use boss_protocol::CoordinatorHandoffView;

use super::*;
use crate::app::coordinator_handoff;
use boss_engine_runtime::coordinator_handoff::MAX_HANDOFF_BYTES;
use boss_work_db::HANDOFF_METADATA_KEY;

fn server_state() -> (TestServer, tempfile::TempDir) {
    let (cfg, temp) = boss_engine_test_support::frontend::handoff_config();
    let state = TestServer::from_runtime_config(cfg, None, None, ServerStateOverrides::default()).unwrap();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    state.set_boss_pid(std::process::id() as libc::pid_t);
    boss_engine_test_support::frontend::seed_handoff(&state.work_db);
    (state, temp)
}

#[tokio::test]
async fn codex_handoff_preserves_root_authorization_and_provider_identity() {
    let (state, _dir) = server_state();
    let old = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver(
            "boss-coordinator",
            "codex-spawn",
            ("gpt-5.3-codex", None),
            (boss_work_db::CoordinatorDriver::Codex, Some("0.177.3")),
            boss_protocol::CoordinatorBackend::Chat,
            (Some("codex-generation"), None, None),
        )
        .unwrap();
    state
        .settings
        .set_string(
            boss_engine_runtime::settings::COORDINATOR_DRIVER_SETTING,
            boss_engine_runtime::settings::COORDINATOR_DRIVER_CODEX,
        )
        .unwrap();
    state
        .settings
        .set_string(
            boss_engine_runtime::settings::COORDINATOR_CODEX_MODEL_SETTING,
            "gpt-5.3-codex",
        )
        .unwrap();
    assert_eq!(state.effective_coordinator_model(), "gpt-5.3-codex");
    let credential = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    assert!(matches!(
        write_as(&state, Some(std::process::id() as libc::pid_t), &credential).await,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));
    for rejected in ["", "codex-spawn", &old] {
        assert!(matches!(
            write_as(&state, Some(std::process::id() as libc::pid_t), rejected).await,
            FrontendEvent::WorkError { .. }
        ));
    }
    let record = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(record.driver, boss_work_db::CoordinatorDriver::Codex);
    assert_eq!(record.runtime_version.as_deref(), Some("0.177.3"));
    assert!(record.launched_claude_version.is_none());
    let pending = crate::app::coordinator_auto_upgrade::PendingCoordinatorUpgrade {
        claude: Some(("2.1.0".into(), "3.0.0".into())),
        adapter: Some(("2.14.1-boss.1".into(), "3.0.0".into())),
    };
    assert!(
        !crate::app::coordinator_auto_upgrade::evaluate_idle_auto_upgrade_at(
            &state,
            &record,
            &pending,
            std::time::Instant::now(),
            Duration::ZERO
        )
        .await
    );
    state
        .settings
        .set_string(
            boss_engine_runtime::settings::COORDINATOR_DRIVER_SETTING,
            boss_engine_runtime::settings::COORDINATOR_DRIVER_CLAUDE,
        )
        .unwrap();
    assert_eq!(state.effective_coordinator_model(), "opus");
}

fn dispatch(state: &TestServer, sink: &Arc<SessionSink>) -> Dispatch {
    state.dispatch_ctx_with_peer_pid(sink, "session-test", "req-1", Some(std::process::id() as libc::pid_t))
}

async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let response = sink.next().await.expect("handler must send a response").payload;
    assert!(sink.next().await.is_none(), "handler must send exactly one response");
    response
}

async fn get(state: &TestServer) -> FrontendEvent {
    let sink = make_session_sink();
    coordinator_handoff::handle_get_coordinator_handoff(
        dispatch(state, &sink),
        FrontendRequest::GetCoordinatorHandoff { redeliver: false },
    )
    .await;
    sole_response(&sink).await
}

async fn set(state: &TestServer, body: &str) -> FrontendEvent {
    let sink = make_session_sink();
    coordinator_handoff::handle_set_coordinator_handoff(
        dispatch(state, &sink),
        FrontendRequest::SetCoordinatorHandoff {
            body: body.to_owned(),
            authorization: state.work_db.coordinator_handoff_authorization().unwrap().unwrap(),
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    sole_response(&sink).await
}

fn set_view(event: FrontendEvent) -> CoordinatorHandoffView {
    match event {
        FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
        other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
    }
}

fn result_view(event: FrontendEvent) -> Option<CoordinatorHandoffView> {
    match event {
        FrontendEvent::CoordinatorHandoffResult { handoff, .. } => handoff,
        other => panic!("expected CoordinatorHandoffResult, got {other:?}"),
    }
}

fn error_message(event: FrontendEvent) -> String {
    match event {
        FrontendEvent::WorkError { message } => message,
        other => panic!("expected WorkError, got {other:?}"),
    }
}

async fn verify(state: &TestServer, pending_id: &str) -> FrontendEvent {
    let sink = make_session_sink();
    coordinator_handoff::handle_verify_coordinator_reset_request(
        dispatch(state, &sink),
        FrontendRequest::VerifyCoordinatorResetRequest {
            authorization: false,
            request_id: pending_id.to_owned(),
        },
    )
    .await;
    sole_response(&sink).await
}

#[tokio::test]
async fn verify_rejects_forged_and_empty_ids() {
    let (state, _dir) = server_state();
    for id in ["", "forged"] {
        match verify(&state, id).await {
            FrontendEvent::CoordinatorResetRequestStatus { pending } => {
                assert!(!pending, "id {id:?} must not be pending")
            }
            other => panic!("expected CoordinatorResetRequestStatus, got {other:?}"),
        }
    }
}

async fn write_as(state: &TestServer, peer: Option<libc::pid_t>, authorization: &str) -> FrontendEvent {
    let sink = make_session_sink();
    let mut ctx = dispatch(state, &sink);
    ctx.peer_pid = peer;
    coordinator_handoff::handle_set_coordinator_handoff(
        ctx,
        FrontendRequest::SetCoordinatorHandoff {
            body: "unauthorized replacement".to_owned(),
            authorization: authorization.to_owned(),
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    sole_response(&sink).await
}

#[tokio::test]
async fn inherited_spawn_token_missing_and_stale_credentials_cannot_overwrite() {
    let (state, _dir) = server_state();
    set_view(set(&state, "preserve operator facts").await);
    let stale = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "new-spawn", "opus", None)
        .unwrap();
    for token in ["", "test-token", "new-spawn", stale.as_str()] {
        let error = error_message(write_as(&state, Some(std::process::id() as libc::pid_t), token).await);
        assert!(error.contains("private session credential"), "{error}");
        assert_eq!(result_view(get(&state).await).unwrap().body, "preserve operator facts");
    }
}

#[tokio::test]
async fn valid_credential_does_not_authorize_missing_peer_or_unrelated_process() {
    let (state, _dir) = server_state();
    let token = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    for peer in [None, Some(1)] {
        assert!(error_message(write_as(&state, peer, &token).await).contains("private session credential"));
    }
    assert!(result_view(get(&state).await).is_none());
    state.clear_boss_pid();
    assert!(
        error_message(write_as(&state, Some(std::process::id() as libc::pid_t), &token).await)
            .contains("coordinator pid unknown")
    );
}

#[tokio::test]
async fn worker_with_valid_credential_is_denied_read_and_write() {
    let (state, _dir) = server_state();
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    set_view(set(&state, "preserve operator facts").await);
    let pid = std::process::id() as libc::pid_t;
    state.worker_registry.register(pid, "worker-execution".to_owned());
    let token = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    assert!(error_message(write_as(&state, Some(pid), &token).await).contains("private session credential"));
    assert!(error_message(get(&state).await).contains("unavailable to agents"));
    match state.work_db.coordinator_handoff_state() {
        boss_engine_storage_values::HandoffState::Present(handoff) => {
            assert_eq!(handoff.body, "preserve operator facts")
        }
        other => panic!("lost handoff: {other:?}"),
    }
}

#[tokio::test]
async fn subagent_or_child_with_only_inherited_environment_is_rejected() {
    let (state, _dir) = server_state();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("10")
        .env("BOSS_SPAWN_TOKEN", "test-token")
        .spawn()
        .unwrap();
    let result = write_as(&state, Some(child.id() as libc::pid_t), "").await;
    let credential = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    // A normal coordinator CLI is also a child, but receives explicit authority
    // for this invocation instead of inheriting it from its environment.
    let authorized = write_as(&state, Some(child.id() as libc::pid_t), &credential).await;
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(error_message(result).contains("private session credential"));
    assert!(matches!(authorized, FrontendEvent::CoordinatorHandoffSet { .. }));
}

#[test]
fn shrink_and_rejected_caller_are_audited() {
    let _audit = boss_engine_runtime::audit::lock_audit_globals_for_tests();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let token = boss_engine_runtime::engine_control::generate_token();
    runtime.block_on(async {
        let (state, _dir) = server_state();
        state
            .work_db
            .record_coordinator_tmux_spawn_intent("boss-coordinator", &token, "opus", None)
            .unwrap();
        set_view(set(&state, &"a".repeat(1000)).await);
        set_view(set(&state, &"b".repeat(200)).await); // Exactly 80% is not over 80%.
        set_view(set(&state, &"c".repeat(39)).await);
        assert_eq!(result_view(get(&state).await).unwrap().body.len(), 39);
        assert!(matches!(
            write_as(&state, Some(std::process::id() as libc::pid_t), "").await,
            FrontendEvent::WorkError { .. }
        ));
        state.clear_boss_pid();
        let authorization = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
        assert!(
            error_message(write_as(&state, Some(std::process::id() as libc::pid_t), &authorization).await)
                .contains("coordinator pid unknown")
        );
        state
            .worker_registry
            .register(std::process::id() as libc::pid_t, "worker-execution".to_owned());
        assert!(error_message(get(&state).await).contains("unavailable to agents"));
    });
    let log = std::fs::read_to_string(boss_engine_runtime::audit::default_audit_log_path().unwrap()).unwrap();
    let events: Vec<serde_json::Value> = log.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
    assert!(
        events.iter().any(|event| {
            event["event"] == "coordinator_handoff_rejected"
                && event["pid"] == std::process::id()
                && event["reason"]
                    == "requires coordinator ancestry and the private session credential; agents are forbidden"
        }),
        "a credential-free write must be audited by the engine"
    );
    assert!(events.iter().any(|event| {
        event["event"] == "coordinator_handoff_rejected"
            && event["pid"] == std::process::id()
            && event["coordinator_pid"].is_null()
            && event["reason"] == "coordinator pid unknown"
    }));
    let warnings: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "coordinator_handoff_shrink_warning" && event["writer_spawn_token"] == token)
        .collect();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["previous_bytes"], 200);
    assert_eq!(warnings[0]["bytes"], 39);
    // The audit log is shared by every test in this process, and others append
    // their own rejections concurrently, so select rather than take the last.
    let denial = events
        .iter()
        .rev()
        .find(|event| {
            event["event"] == "coordinator_handoff_rejected"
                && event["pid"] == std::process::id()
                && event["reason"] == "handoff reads are unavailable to agents"
        })
        .expect("the worker's denied read must be audited");
    assert_eq!(denial["caller"]["parent_chain"][0], std::process::id());
    assert!(denial["caller"]["argv"].is_string());
    assert!(
        denial["caller"]["argv"]
            .as_str()
            .unwrap()
            .contains(&std::env::args().next().unwrap()),
        "the caller's real argv must be captured inside the test sandbox: {denial}"
    );
}

#[tokio::test]
async fn nothing_stored_reads_back_as_an_explicit_none() {
    let (state, _dir) = server_state();
    assert_eq!(result_view(get(&state).await), None);
}

#[tokio::test]
async fn write_then_read_round_trips_and_attributes_the_live_coordinator() {
    let (state, _dir) = server_state();
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "token-live", "opus", None)
        .unwrap();

    let notified = state.coordinator.handoff_written.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let written = set_view(set(&state, "  - greyarea is shut down\n- tmux re-enabled\n\n").await);
    tokio::time::timeout(std::time::Duration::from_millis(30), notified)
        .await
        .expect("persisting a handoff must wake reset waiters");
    assert_eq!(
        written.body, "- greyarea is shut down\n- tmux re-enabled",
        "body must be trimmed"
    );
    assert_eq!(written.writer_spawn_token, "token-live");
    assert!(written.written_by_current_session);
    assert!(written.written_at > 0);
    assert!(written.age_secs >= 0);

    let read = result_view(get(&state).await).expect("a handoff was just written");
    assert_eq!(read.body, written.body);
    assert_eq!(read.written_at, written.written_at);
    assert!(read.written_by_current_session);

    // A later coordinator session sees the same handoff as not its own.
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "token-next", "opus", None)
        .unwrap();
    let read = result_view(get(&state).await).unwrap();
    assert!(!read.written_by_current_session);
    assert_eq!(read.writer_spawn_token, "token-live");
}

#[tokio::test]
async fn a_write_replaces_the_previous_handoff_wholesale() {
    let (state, _dir) = server_state();
    set_view(set(&state, "- first").await);
    set_view(set(&state, "- second").await);
    assert_eq!(result_view(get(&state).await).unwrap().body, "- second");
}

#[tokio::test]
async fn blank_and_oversize_bodies_are_rejected_without_touching_the_store() {
    let (state, _dir) = server_state();
    set_view(set(&state, "- keep me").await);

    let blank = error_message(set(&state, " \n\t").await);
    assert!(blank.contains("empty"), "got: {blank}");
    let big = error_message(set(&state, &"x".repeat(MAX_HANDOFF_BYTES + 1)).await);
    assert!(big.contains(&MAX_HANDOFF_BYTES.to_string()), "got: {big}");

    assert_eq!(result_view(get(&state).await).unwrap().body, "- keep me");
}

#[tokio::test]
async fn an_unreadable_stored_handoff_is_an_error_not_an_empty_result() {
    let (state, _dir) = server_state();
    state.work_db.set_metadata(HANDOFF_METADATA_KEY, "{corrupt").unwrap();
    let message = error_message(get(&state).await);
    assert!(message.contains("not valid JSON"), "got: {message}");
}

#[test]
fn presented_authorization_is_redacted_only_at_the_flag() {
    let expected = boss_engine_runtime::engine_control::generate_token();
    let argv = "123: /bin/sh -c sleep 30 boss handoff write --authorization / -\n456: boss handoff show";
    let redacted = coordinator_handoff::redact_rejected_caller_argv(argv, &expected, "/");
    assert!(
        redacted.contains("/bin/sh"),
        "a presented '/' must not erase paths: {redacted}"
    );
    assert!(
        redacted.contains("boss handoff write --authorization [redacted] -"),
        "{redacted}"
    );
    assert!(redacted.contains("boss handoff show"), "{redacted}");

    let attached =
        coordinator_handoff::redact_rejected_caller_argv("123: boss handoff write --authorization=/ -", &expected, "/");
    assert_eq!(attached, "123: boss handoff write --authorization=[redacted] -");

    let named = "123: /usr/bin/boss handoff write --authorization boss -";
    let redacted = coordinator_handoff::redact_rejected_caller_argv(named, &expected, "boss");
    assert!(
        redacted.contains("/usr/bin/boss"),
        "a presented 'boss' must not erase the binary: {redacted}"
    );
    assert!(redacted.contains("--authorization [redacted]"), "{redacted}");

    let with_expected = format!("123: leftover {expected} then --authorization {expected} -");
    let redacted = coordinator_handoff::redact_rejected_caller_argv(&with_expected, &expected, &expected);
    assert!(
        !redacted.contains(&expected),
        "the real credential is always a substring secret: {redacted}"
    );
    assert!(redacted.contains("leftover [redacted]"), "{redacted}");
}

#[tokio::test]
async fn human_terminal_can_read_without_a_coordinator_pid() {
    let (state, _dir) = server_state();
    set_view(set(&state, "operator context").await);
    state.clear_boss_pid();
    let sink = make_session_sink();
    let mut ctx = dispatch(&state, &sink);
    ctx.peer_pid = Some(1);
    coordinator_handoff::handle_get_coordinator_handoff(
        ctx,
        FrontendRequest::GetCoordinatorHandoff { redeliver: false },
    )
    .await;
    assert_eq!(
        result_view(sole_response(&sink).await).unwrap().body,
        "operator context"
    );
}

/// Inspect the complete audit payload: redacting the child alone must not
/// leave a second copy of the private body in its retained parent shell.
#[test]
fn inline_handoff_text_is_dropped_from_a_rejected_callers_argv() {
    let body = "private plan\nline two --authorization x\n123: fake pid line";
    for flag in [
        "--text",
        "\"--text\"",
        "'--text'",
        "\"--text=private plan\"",
        "'--text=private plan'",
    ] {
        for separator in [" ", "\t"] {
            for shell in ["/bin/sh", "/bin/bash", "/bin/zsh"] {
                let script = format!("boss handoff write --authorization wrong{separator}{flag}{separator}'{body}'; :");
                let child = ["boss", "handoff", "write", "--authorization", "wrong", "--text", body]
                    .map(str::to_owned)
                    .to_vec();
                let parent = [shell, "-lc", &script].map(str::to_owned).to_vec();
                let audited = coordinator_handoff::rejected_caller_details(&[1, 2], "expected", "wrong", |pid| {
                    Some(if pid == 1 { child.clone() } else { parent.clone() })
                });
                let json = audited.to_string();
                assert!(!json.contains("private plan"), "{json}");
                assert!(!json.contains("fake pid line"), "{json}");
                assert!(!json.contains("wrong"), "{json}");
                assert!(
                    json.contains("--authorization [redacted] --text [handoff text redacted]"),
                    "{json}"
                );
                assert!(json.contains("[shell arguments redacted]"), "{json}");
                assert_eq!(audited["parent_chain"], serde_json::json!([1, 2]));
            }
        }
    }
    let attached = ["boss", "handoff", "write", "--text=secret body"].map(str::to_owned);
    assert_eq!(
        coordinator_handoff::redact_inline_handoff_text(&attached),
        "boss handoff write --text [handoff text redacted]"
    );
    let stdin = ["boss", "handoff", "write", "--authorization", "wrong", "-"].map(str::to_owned);
    assert_eq!(coordinator_handoff::redact_inline_handoff_text(&stdin), stdin.join(" "));
}

// Structured shared facts (`coordinator_structured_handoff` on).

const PRIVATE_NOTE: &str = "MAIN PRIVATE NOTE";

fn structured_server_state() -> (TestServer, tempfile::TempDir) {
    let (state, dir) = server_state();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, true)
        .unwrap();
    state
        .work_db
        .set_coordinator_reset_notes(PRIVATE_NOTE, "tok-main", "main", 1_000)
        .unwrap();
    (state, dir)
}

async fn mutate_as(
    state: &TestServer,
    peer_pid: Option<libc::pid_t>,
    instance_id: &str,
    mutation: boss_protocol::CoordinatorHandoffMutation,
) -> FrontendEvent {
    let authorization = state
        .work_db
        .coordinator_handoff_authorization_for_instance(instance_id)
        .unwrap()
        .unwrap();
    let sink = make_session_sink();
    coordinator_handoff::handle_set_coordinator_handoff(
        state.dispatch_ctx_with_peer_pid(&sink, "session-test", "req-1", peer_pid),
        FrontendRequest::SetCoordinatorHandoff {
            body: String::new(),
            authorization,
            expected_write_id: None,
            mutation: Some(mutation),
        },
    )
    .await;
    sole_response(&sink).await
}

async fn show_as(state: &TestServer, peer_pid: libc::pid_t) -> FrontendEvent {
    let sink = make_session_sink();
    coordinator_handoff::handle_get_coordinator_handoff(
        state.dispatch_ctx_with_peer_pid(&sink, "session-test", "req-1", Some(peer_pid)),
        FrontendRequest::GetCoordinatorHandoff { redeliver: false },
    )
    .await;
    sole_response(&sink).await
}

fn fact_add(body: &str) -> boss_protocol::CoordinatorHandoffMutation {
    boss_protocol::CoordinatorHandoffMutation::FactAdd {
        kind: boss_protocol::SharedFactKind::WorldFact,
        product: None,
        expires_at: None,
        body: body.to_owned(),
    }
}

fn stored_facts(state: &TestServer) -> Vec<boss_engine_storage_values::SharedFact> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state
        .work_db
        .structured_handoff_snapshot("main", now)
        .unwrap()
        .active_facts
}

fn own_pid() -> libc::pid_t {
    std::process::id() as libc::pid_t
}

#[tokio::test]
async fn an_added_fact_shows_up_in_the_structured_view() {
    let (state, _dir) = structured_server_state();
    let reply = mutate_as(&state, Some(own_pid()), "main", fact_add("greyarea is offline")).await;
    assert!(
        matches!(reply, FrontendEvent::CoordinatorHandoffSet { .. }),
        "{reply:?}"
    );

    let FrontendEvent::CoordinatorHandoffResult {
        structured: Some(structured),
        ..
    } = show_as(&state, own_pid()).await
    else {
        panic!("expected a structured result");
    };
    assert_eq!(structured.facts.len(), 1);
    assert_eq!(structured.facts[0].body, "greyarea is offline");
}

#[tokio::test]
async fn unreadable_reset_notes_are_an_error_not_an_empty_success() {
    let (state, _dir) = structured_server_state();
    state
        .work_db
        .set_metadata(boss_work_db::MAIN_WORKING_NOTES_KEY, "{not valid json")
        .unwrap();

    let reply = show_as(&state, own_pid()).await;
    let message = error_message(reply);
    assert!(
        message.contains("stored coordinator reset notes are not valid JSON"),
        "{message}"
    );
}

#[tokio::test]
async fn fact_mutations_are_refused_for_non_coordinators_and_with_the_flag_off() {
    let (state, _dir) = structured_server_state();
    for peer in [None, Some(1)] {
        let reply = mutate_as(&state, peer, "main", fact_add("nope")).await;
        assert!(error_message(reply).contains("handoff write rejected"));
    }

    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let reply = mutate_as(&state, Some(own_pid()), "main", fact_add("nope")).await;
    assert!(error_message(reply).contains("unavailable while coordinator_structured_handoff is off"));
    assert!(stored_facts(&state).is_empty());
}

#[tokio::test]
async fn a_stale_revision_is_reported_as_a_conflict() {
    let (state, _dir) = structured_server_state();
    mutate_as(&state, Some(own_pid()), "main", fact_add("first")).await;
    let id = stored_facts(&state)[0].id.clone();

    let reply = mutate_as(
        &state,
        Some(own_pid()),
        "main",
        boss_protocol::CoordinatorHandoffMutation::FactUpdate {
            id,
            expected_revision: Some(99),
            body: Some("second".to_owned()),
            expires_at: None,
            clear_expiry: false,
        },
    )
    .await;

    assert!(
        matches!(reply, FrontendEvent::CoordinatorHandoffConflict { detail: Some(_), .. }),
        "{reply:?}"
    );
    assert_eq!(stored_facts(&state)[0].body, "first");
}

#[tokio::test]
async fn the_background_coordinator_does_not_see_mains_notes() {
    let (cfg, _temp) = boss_engine_test_support::frontend::handoff_config();
    let state = TestServer::from_runtime_config(cfg, None, None, ServerStateOverrides::default()).unwrap();
    state
        .work_db
        .set_coordinator_reset_notes(PRIVATE_NOTE, "tok-main", "main", 1_000)
        .unwrap();
    state.set_bg_coordinator_pid(Some(own_pid()));

    let reply = show_as(&state, own_pid()).await;

    assert!(
        matches!(
            reply,
            FrontendEvent::CoordinatorHandoffResult {
                structured: Some(_),
                ..
            }
        ),
        "{reply:?}"
    );
    assert!(!serde_json::to_string(&reply).unwrap().contains(PRIVATE_NOTE));
}
