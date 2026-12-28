use super::*;

#[test]
fn prepare_session_start_brief_writes_gatekeeper_digest_into_handoff_brief() {
    let dir = tempfile::tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    db.record_coordinator_tmux_spawn_intent("boss-coordinator", "brief-token", "opus", None)
        .unwrap();
    let product = crate::test_support::create_product(&db);
    let task = crate::test_support::create_active_chore(&db, &product, "Worker question");
    let execution = crate::test_support::create_execution_started_now(&db, &task);
    db.enqueue_gatekeeper_live_signal(
        &execution,
        boss_protocol::GatekeeperTriggerKind::LiveBlocked,
        "blocked on bazel",
    )
    .unwrap();
    db.set_metadata("bg_coordinator.notes", "- Shared Bazel macro is broken")
        .unwrap();

    let _prompt = prepare_session_start_brief(
        &db,
        dir.path(),
        None,
        CoordinatorStartReason::FirstCreation,
        &[],
        None,
        crate::coordinator_tmux::session_start::BriefCredential {
            spawn_token: "brief-token",
            codex_inline_handoff_write: false,
            threads_enabled: true,
            structured_handoff_enabled: true,
        },
    );
    let written = start_brief(dir.path());
    assert!(
        written.contains("Background coordinator activity (background-authored"),
        "{written}"
    );
    assert!(written.contains("Shared Bazel macro is broken"), "{written}");
    assert!(written.contains("<bg-coordinator-notes nonce=\""), "{written}");
    assert!(written.contains(&task), "{written}");
    let events = db
        .gatekeeper_digest(None, coordinator_handoff::START_BRIEF_GATEKEEPER_LIMIT)
        .unwrap();
    assert_eq!(events.events.len(), 1);
    assert!(written.contains(&events.events[0].event.id), "{written}");
}

async fn new_session_args(socket: Option<&Path>) -> Vec<String> {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();
    let mut spawn = spawn_ctx(&db, &tmux, &tmux, "sonnet", dir.path(), &NoneProbe);
    spawn.engine_socket_path = socket;
    recreate_after_confirmation(&spawn, "token", CoordinatorRecreateReason::OperatorReset, false)
        .await
        .unwrap();
    server
        .calls()
        .into_iter()
        .find(|call| call.get(2).map(String::as_str) == Some("new-session"))
        .expect("expected a new-session call")
}

#[tokio::test]
async fn non_production_engine_socket_is_exported_to_the_session() {
    let args = new_session_args(Some(Path::new("/tmp/boss-test-xyz.sock"))).await;
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "-e" && pair[1] == "BOSS_SOCKET_PATH=/tmp/boss-test-xyz.sock"),
        "got {args:?}"
    );
}

#[tokio::test]
async fn production_session_does_not_export_a_socket_path() {
    let args = new_session_args(None).await;
    assert!(
        !args.iter().any(|arg| arg.starts_with("BOSS_SOCKET_PATH=")),
        "got {args:?}"
    );
}

#[tokio::test]
async fn coordinator_spawn_passes_current_app_pid_and_refreshes_on_reattach() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let mut initial = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
    initial.app_pid = Some(13280);
    let created = ensure_for_attach(&initial).await.unwrap();
    let create_call = server
        .calls()
        .into_iter()
        .find(|call| call.get(2).map(String::as_str) == Some("new-session"))
        .expect("expected new-session call");
    assert!(
        create_call.windows(2).any(|pair| pair == ["-e", "BOSS_APP_PID=13280"]),
        "initial spawn must pass BOSS_APP_PID per session: {create_call:?}"
    );

    let (reattach_tmux, reattach_server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
    ));
    let mut reattach = spawn_ctx(&db, &reattach_tmux, &reattach_tmux, "opus", dir.path(), &NoneProbe);
    reattach.app_pid = Some(96758);
    ensure_for_attach(&reattach).await.unwrap();
    assert!(
        reattach_server.calls().iter().any(|call| {
            call.get(2..)
                == Some(
                    &[
                        "set-environment".to_owned(),
                        "-t".to_owned(),
                        COORDINATOR_SESSION_NAME.to_owned(),
                        "BOSS_APP_PID".to_owned(),
                        "96758".to_owned(),
                    ][..],
                )
        }),
        "re-attach after app restart must refresh session-scoped BOSS_APP_PID for new panes: {:?}",
        reattach_server.calls()
    );
}

// --- coordinator prompt re-read nudge ---

#[tokio::test]
async fn freshly_created_session_is_not_nudged() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();

    let (tmux, server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    assert!(
        send_keys_calls(&server.calls()).is_empty(),
        "creation must never nudge the session it just created"
    );
    assert_eq!(
        db.get_metadata(PROMPT_NUDGE_HASH_KEY).unwrap(),
        Some(hash_rendered_prompt(dir.path()).unwrap()),
        "baseline hash must be seeded at creation so the next adoption doesn't spuriously nudge"
    );
}

#[tokio::test]
async fn unchanged_prompt_across_restart_produces_no_nudge() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();

    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    let (tmux, server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
    ));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    assert!(
        send_keys_calls(&server.calls()).is_empty(),
        "an unchanged prompt across a restart must not nudge"
    );
}

#[tokio::test]
async fn absent_baseline_on_adoption_seeds_without_nudging() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();
    assert_eq!(db.get_metadata(PROMPT_NUDGE_HASH_KEY).unwrap(), None);

    let (tmux, server) = tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    assert!(
        send_keys_calls(&server.calls()).is_empty(),
        "a session with no recorded baseline must not be nudged"
    );
    assert_eq!(
        db.get_metadata(PROMPT_NUDGE_HASH_KEY).unwrap(),
        Some(hash_rendered_prompt(dir.path()).unwrap()),
        "adoption with no recorded baseline must persist the current hash"
    );
}

#[tokio::test]
async fn prompt_change_produces_exactly_one_nudge() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();

    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v2").unwrap();
    let (tmux, server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
    ));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    let calls = server.calls();
    let nudges = send_keys_calls(&calls);
    assert_eq!(
        nudges.len(),
        1,
        "a changed prompt must nudge exactly once, got {nudges:?}"
    );
    let message = nudges[0].last().unwrap();
    assert!(
        message.contains(&dir.path().join(RENDERED_PROMPT_FILENAME).display().to_string()),
        "nudge message must name the instructions path, got {message:?}"
    );
    assert_eq!(
        db.get_metadata(PROMPT_NUDGE_HASH_KEY).unwrap(),
        Some(hash_rendered_prompt(dir.path()).unwrap()),
    );
}

#[tokio::test]
async fn second_restart_with_no_further_change_produces_no_additional_nudge() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();

    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v2").unwrap();
    let (tmux, _server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
    ));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    let (tmux, server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
    ));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    assert!(
        send_keys_calls(&server.calls()).is_empty(),
        "no further prompt change must not produce an additional nudge"
    );
}

#[tokio::test]
async fn failed_delivery_leaves_hash_unadvanced_for_retry() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();

    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    let hash_v1 = hash_rendered_prompt(dir.path()).unwrap();
    assert_eq!(db.get_metadata(PROMPT_NUDGE_HASH_KEY).unwrap(), Some(hash_v1.clone()));

    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v2").unwrap();
    let (tmux, server) = tmux_for(FakeTmux::with_send_keys_outcome(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
        true,
    ));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    assert!(
        !send_keys_calls(&server.calls()).is_empty(),
        "delivery must have been attempted"
    );
    assert_eq!(
        db.get_metadata(PROMPT_NUDGE_HASH_KEY).unwrap(),
        Some(hash_v1),
        "a failed delivery must leave the stored hash unadvanced"
    );

    let (tmux, server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
    ));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    assert_eq!(
        send_keys_calls(&server.calls()).len(),
        1,
        "the retried nudge must be delivered exactly once"
    );
    assert_eq!(
        db.get_metadata(PROMPT_NUDGE_HASH_KEY).unwrap(),
        Some(hash_rendered_prompt(dir.path()).unwrap()),
        "a successful retry must advance the stored hash"
    );
}

#[tokio::test]
async fn operator_reset_brief_names_the_reset_and_an_unreadable_handoff() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    db.set_metadata(crate::work::HANDOFF_METADATA_KEY, "{corrupt").unwrap();

    let (tmux, _server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
    ));
    recreate_after_confirmation(
        &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe),
        &created.spawn_token,
        CoordinatorRecreateReason::OperatorReset,
        false,
    )
    .await
    .unwrap();

    let brief = start_brief(dir.path());
    assert!(brief.contains("operator explicitly reset the coordinator"), "{brief}");
    assert!(brief.contains("HANDOFF UNREADABLE"), "{brief}");
    assert!(brief.contains("not valid JSON"), "{brief}");
    assert!(!brief.contains("NO HANDOFF AVAILABLE"), "{brief}");
}
