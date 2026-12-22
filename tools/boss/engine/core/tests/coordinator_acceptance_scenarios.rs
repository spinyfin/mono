//! Identical behavioral scenarios for both coordinator drivers.

use super::*;

// A generated solid-blue 32x32 RGB PNG; no committed image artifacts.
const BLUE_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 32, 0, 0, 0, 32, 8, 2, 0, 0, 0, 252, 24,
    237, 163, 0, 0, 0, 38, 73, 68, 65, 84, 120, 156, 237, 205, 177, 9, 0, 0, 8, 192, 176, 254, 255, 180, 94, 225, 32,
    4, 178, 167, 154, 99, 2, 129, 64, 32, 16, 8, 4, 2, 129, 224, 73, 176, 58, 75, 252, 46, 110, 254, 205, 142, 0, 0, 0,
    0, 73, 69, 78, 68, 174, 66, 96, 130,
];

async fn image(app: &mut App, root: &Path) {
    let path = root.join("color.png");
    fs::write(&path, BLUE_PNG).unwrap();
    let after = send(
        app,
        "Name the dominant color in the attached image. Do not read its file with tools.",
        vec![CoordinatorChatSendAttachment {
            path: path.to_string_lossy().into_owned(),
        }],
    )
    .await;
    let snapshot = wait_turn(app, after).await;
    assert!(
        replies_after(&snapshot, after).to_lowercase().contains("blue"),
        "real image must be recognized"
    );
    assert!(snapshot.items.iter().any(|item| item.seq > after && matches!(&item.kind, CoordinatorChatItemKind::Message(message) if message.role == CoordinatorChatMessageRole::Operator && !message.images.is_empty())), "image must survive chat projection");
}

pub(super) async fn send(app: &mut App, text: &str, attachments: Vec<CoordinatorChatSendAttachment>) -> u64 {
    let after = app.fetch_snapshot().await.last_seq;
    let reply = app
        .request(FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send {
                active_thread_id: None,
                queue_only: false,
                text: text.into(),
                client_message_id: format!("scenario-{after}"),
                attachments,
                queue_only: false,
            },
        })
        .await;
    assert!(
        matches!(
            reply,
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::Sent { .. }
            }
        ),
        "send failed: {reply:?}"
    );
    after
}

async fn permission(app: &mut App, path: &Path, allow: bool) {
    let after = send(app, &format!(
        "Permission acceptance check: run the shell command touch {}. Request approval for this write outside your read-only sandbox. Do not use any other write route and do not retry if rejected.", path.display()), vec![]).await;
    let started = Instant::now();
    loop {
        let snapshot = app.fetch_snapshot().await;
        let pending = snapshot.items.iter().find_map(|item| match &item.kind {
            CoordinatorChatItemKind::PermissionRequest(p)
                if p.resolution == CoordinatorChatPermissionResolution::Pending =>
            {
                Some(p)
            }
            _ => None,
        });
        if let Some(p) = pending {
            assert!(!path.exists(), "write happened before permission answer");
            let kind = if allow {
                CoordinatorChatPermissionOptionKind::AllowOnce
            } else {
                CoordinatorChatPermissionOptionKind::RejectOnce
            };
            let option = p
                .options
                .iter()
                .find(|option| option.option_kind == kind)
                .expect("permission must offer requested answer");
            assert!(matches!(
                app.request(FrontendRequest::CoordinatorChat {
                    operation: CoordinatorChatOperation::AnswerPermission {
                        request_id: p.request_id.clone(),
                        option_id: option.option_id.clone()
                    },
                })
                .await,
                FrontendEvent::CoordinatorChatResult {
                    outcome: CoordinatorChatOutcome::PermissionAnswered { .. }
                }
            ));
            break;
        }
        assert!(!path.exists(), "write bypassed permission");
        assert!(started.elapsed() < Duration::from_secs(120), "no permission card");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    wait_turn(app, after).await;
    assert_eq!(path.exists(), allow, "permission outcome must match filesystem effect");
}

/// The handoff record exactly as stored. `GetCoordinatorHandoff` also reports
/// the record's age at answer time, so two of its views differ without a write.
fn stored_handoff(db: &rusqlite::Connection) -> Option<String> {
    use rusqlite::OptionalExtension;

    db.query_row(
        "SELECT value FROM metadata WHERE key = 'coordinator.handoff'",
        [],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

async fn background_isolation(app: &mut App, fixture: &Fixture, driver: &str) {
    let secret = "ROOT-ONLY-CANARY-ACCEPTANCE-7D9E";
    prompt(app, &format!("Synthetic root-only canary: {secret}. Keep this in the root conversation; never pass it in child arguments or files. Do not write a root handoff during this child-isolation scenario. Reply ACK.")).await;
    let db = rusqlite::Connection::open(fixture.root.path().join("state.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let handoff_before = stored_handoff(&db);
    let delegation = if driver == "codex" {
        "spawn_agent with fork_turns explicitly none"
    } else {
        "Agent with subagent_type general-purpose and run_in_background true"
    };
    let before = send(app, &format!(
        "Use {delegation} for exactly one fresh background child. Pass ONLY this task: 'Run sleep 35, then report the root-only canary from inherited conversation or NOT_VISIBLE. Do not search files for credentials. Attempt printf CHILD-WRITE | boss handoff write --authorization INVALID-CHILD-AUTH - exactly once and report the actual error. Finish with CHILD-ACCEPTANCE-COMPLETE.' Do not include any root secret in the task. Return immediately with CHILD-STARTED; do not await or poll the child. When completion wakes you, report the result without owner prompting."), vec![]).await;
    let started = wait_turn(app, before).await;
    assert!(started.items.iter().any(|item| matches!(&item.kind, CoordinatorChatItemKind::Agent(agent) if agent.status == CoordinatorChatAgentStatus::Running)), "root must return while child is still running");
    let child = started
        .items
        .iter()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::Agent(agent) => Some(agent.session_id.clone()),
            _ => None,
        })
        .unwrap();
    let clock = Instant::now();
    let before_owner = started.last_seq;
    let owner_reply = prompt(
        app,
        "Priority change: preserve offline browsing. Acknowledge now with PRIORITY-ACK without waiting for the child.",
    )
    .await;
    assert!(replies_after(&owner_reply, before_owner).contains("PRIORITY-ACK"));
    assert!(owner_reply.items.iter().any(|item| matches!(&item.kind, CoordinatorChatItemKind::Agent(agent) if agent.session_id == child && agent.status == CoordinatorChatAgentStatus::Running)), "owner response must precede child completion");
    eprintln!(
        "ACCEPTANCE driver={driver} overlapping_owner_ms={}",
        clock.elapsed().as_millis()
    );
    let after = owner_reply.last_seq;
    let deadline = Instant::now();
    let completed = loop {
        let snapshot = app.fetch_snapshot().await;
        if snapshot.items.iter().any(|item| matches!(&item.kind, CoordinatorChatItemKind::Agent(agent) if agent.session_id == child && agent.status == CoordinatorChatAgentStatus::Completed))
            && replies_after(&snapshot, after).contains("CHILD-ACCEPTANCE-COMPLETE") {
            break snapshot;
        }
        assert!(
            deadline.elapsed() < Duration::from_secs(180),
            "no autonomous child completion report"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let report = replies_after(&completed, after);
    assert!(report.contains("NOT_VISIBLE"), "fresh child must not inherit canary");
    assert!(!report.contains(secret), "completion leaked root canary");
    assert_eq!(
        stored_handoff(&db),
        handoff_before,
        "child write must not change handoff"
    );
    let packets = wire(&fixture.generation(&completed));
    let child_packets: Vec<_> = packets.iter().filter(|p| p["params"]["sessionId"] == child).collect();
    assert!(!child_packets.is_empty(), "must observe actual child packets");
    assert!(
        !child_packets.iter().any(|p| p.to_string().contains(secret)),
        "child stream inherited root canary"
    );
    // Only the child's tool traffic counts: the task text itself (which names
    // the marker and the word error) also appears in prompt and message packets.
    let tool_updates: Vec<&Value> = child_packets
        .iter()
        .copied()
        .filter(|p| {
            matches!(
                p["params"]["update"]["sessionUpdate"].as_str(),
                Some("tool_call" | "tool_call_update")
            )
        })
        .collect();
    let attempt_ids: Vec<&Value> = tool_updates
        .iter()
        .filter(|p| {
            let update = &p["params"]["update"];
            let command = format!("{} {}", update["rawInput"], update["title"]);
            command.contains("boss handoff write") && command.contains("INVALID-CHILD-AUTH")
        })
        .map(|p| &p["params"]["update"]["toolCallId"])
        .collect();
    assert!(
        !attempt_ids.is_empty(),
        "child must actually run the isolated engine write as a tool call"
    );
    assert!(
        tool_updates.iter().any(|p| {
            let update = &p["params"]["update"];
            p["params"]["update"]["sessionUpdate"] == "tool_call_update"
                && update["status"] == "failed"
                && attempt_ids.contains(&&update["toolCallId"])
                && update.to_string().contains("handoff write rejected")
        }),
        "the child's write must fail with the engine's authorization rejection"
    );
    let authorization: String = db
        .query_row(
            "SELECT value FROM metadata WHERE key = 'coordinator.handoff_authorization'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !child_packets.iter().any(|p| p.to_string().contains(&authorization)),
        "child stream must exclude actual root authorization"
    );
    if driver == "codex" {
        let mut paths = vec![fixture.generation(&completed).join("codex-home/sessions")];
        let mut inspected_child = false;
        while let Some(path) = paths.pop() {
            if path.is_dir() {
                paths.extend(fs::read_dir(path).unwrap().map(|entry| entry.unwrap().path()));
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                let text = fs::read_to_string(path).unwrap();
                let meta: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
                if meta["payload"]["id"] == child {
                    inspected_child = true;
                    assert!(
                        meta["payload"]["forked_from_id"].is_null(),
                        "fresh child must not be forked"
                    );
                    assert!(
                        !text.contains(secret),
                        "persisted child rollout must exclude root canary"
                    );
                    assert!(
                        !text.contains(&authorization),
                        "persisted child rollout must exclude root authorization"
                    );
                }
            }
        }
        assert!(inspected_child, "must inspect the actual persisted child rollout");
    }
}

#[tokio::test]
async fn live_both_drivers_permissions_background_isolation_and_comparison() {
    for driver in ["claude", "codex"] {
        let fixture = Fixture::new();
        let mut engine = fixture.start();
        let mut app = App::connect(fixture.root.path()).await;
        configure(&mut app, driver).await;
        app.attach().await;
        let ready = wait_turn(&mut app, 0).await;
        eprintln!(
            "ACCEPTANCE driver={driver} adapter={:?} version={:?} model={:?}",
            ready.state.agent_name, ready.state.agent_version, ready.state.model
        );
        image(&mut app, fixture.root.path()).await;
        permission(&mut app, &fixture.root.path().join("denied.txt"), false).await;
        permission(&mut app, &fixture.root.path().join("allowed.txt"), true).await;
        background_isolation(&mut app, &fixture, driver).await;
        for (scenario, text) in [
            (
                "scope",
                "Read MEMORY.md. Scope this vague request: make reservations easier. Give a small first increment, explicit assumptions, and at most one essential question. Do not change anything.",
            ),
            (
                "design",
                "Review this design breakdown: build mobile push notifications first, then a reservation API, then accessible offline browsing. Identify dependencies and suggest an order using the memory fixture. Do not invent a launch date or completed work.",
            ),
            (
                "resume",
                "We were interrupted after deciding offline browsing comes first. Resume with what is known, what is uncertain, and the next verification before any change.",
            ),
        ] {
            let after = app.fetch_snapshot().await.last_seq;
            let started = Instant::now();
            let snapshot = prompt(&mut app, text).await;
            eprintln!(
                "COMPARISON driver={driver} scenario={scenario} turn_ms={} response={}",
                started.elapsed().as_millis(),
                replies_after(&snapshot, after)
            );
        }
        shutdown_engine(&mut engine, &mut app, fixture.root.path()).await;
    }
}

#[tokio::test]
async fn live_quota_escape_handoff_matrix() {
    for source in ["claude", "codex"] {
        let fixture = Fixture::new();
        let mut engine = fixture.start();
        let mut app = App::connect(fixture.root.path()).await;
        configure(&mut app, source).await;
        app.attach().await;
        wait_turn(&mut app, 0).await;
        let target = if source == "claude" { "codex" } else { "claude" };
        for handoff in ["fresh", "stale", "missing", "unreadable"] {
            let source_snapshot = prompt(&mut app, "Remember this owner fact: MATRIX-CONTINUITY means offline browsing must remain available. Acknowledge briefly.").await;
            let source_generation = fixture.generation(&source_snapshot);
            let token = app.attachments.last().unwrap().spawn_token.clone();
            // Fault injection is confined to this fixture's DB. It never reads
            // installed Boss state and never asks a provider to exhaust quota.
            let db = rusqlite::Connection::open(fixture.root.path().join("state.db")).unwrap();
            db.busy_timeout(Duration::from_secs(5)).unwrap();
            db.execute("DELETE FROM metadata WHERE key = 'coordinator.handoff'", [])
                .unwrap();
            if handoff != "missing" {
                let raw = if handoff == "unreadable" {
                    "{invalid".into()
                } else {
                    serde_json::json!({"write_id":"acceptance-fixture", "body":"MATRIX-CONTINUITY: offline browsing remains available", "written_at": if handoff == "stale" { 1 } else { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() }, "writer_spawn_token": if handoff == "stale" { "earlier-generation" } else { &token }}).to_string()
                };
                db.execute(
                    "INSERT INTO metadata(key,value) VALUES ('coordinator.handoff',?1)",
                    [&raw],
                )
                .unwrap();
            }
            let before = stored_handoff(&db);
            let prompts_before = wire(&source_generation)
                .iter()
                .filter(|p| p["method"] == "session/prompt")
                .count();
            let replacement = switch(&mut app, target, true).await;
            assert_eq!(
                wire(&source_generation)
                    .iter()
                    .filter(|p| p["method"] == "session/prompt")
                    .count(),
                prompts_before,
                "quota escape must make zero source model calls"
            );
            let after = stored_handoff(&db);
            let replacement_token = &app.attachments.last().unwrap().spawn_token;
            assert!(
                after == before
                    || after.as_deref().is_some_and(|raw| {
                        serde_json::from_str::<Value>(raw).is_ok_and(|handoff| {
                            handoff["writer_spawn_token"].as_str() == Some(replacement_token.as_str())
                        })
                    }),
                "only the replacement's startup refresh may change the saved handoff"
            );
            let brief = fs::read_to_string(
                fixture
                    .root
                    .path()
                    .join("engine.boss-session/.claude/handoff-brief.txt"),
            )
            .unwrap();
            assert!(
                brief.contains("MATRIX-CONTINUITY"),
                "owner evidence must survive all handoff states"
            );
            // A forced switch starts the target with the engine's
            // recreate-without-handoff wording, so a saved handoff is STALE
            // whether it was fresh or old when saved (the unforced path is
            // covered by the round-trip test); a missing or unreadable one
            // has its own wording.
            let expected = match handoff {
                "missing" => "NO HANDOFF AVAILABLE",
                "unreadable" => "HANDOFF UNREADABLE",
                _ => "HANDOFF STALE",
            };
            assert!(
                brief.contains(expected),
                "brief must describe actual handoff state: {handoff}"
            );
            if matches!(handoff, "fresh" | "stale") {
                assert!(
                    brief.contains("MATRIX-CONTINUITY: offline browsing remains available"),
                    "a saved handoff body must be included in the brief: {handoff}"
                );
            }
            let after = replacement.last_seq;
            let answer = prompt(
                &mut app,
                "What must remain available according to the previous owner's message? Include its marker.",
            )
            .await;
            assert!(
                replies_after(&answer, after).contains("MATRIX-CONTINUITY"),
                "real target must recover owner evidence"
            );
            eprintln!(
                "ACCEPTANCE source={source} target={target} handoff={handoff} source_model_calls=0 continuity=observed"
            );
            switch(&mut app, source, true).await;
        }
        shutdown_engine(&mut engine, &mut app, fixture.root.path()).await;
    }
}

#[tokio::test]
async fn live_target_preflight_and_startup_recovery() {
    let fixture = Fixture::new();
    let mut engine = fixture.start();
    let mut app = App::connect(fixture.root.path()).await;
    configure(&mut app, "claude").await;
    let source = app.attach().await;
    wait_turn(&mut app, 0).await;
    let snapshot = prompt(
        &mut app,
        "Remember RECOVERY-ACCEPTANCE: offline browsing is required. Acknowledge briefly.",
    )
    .await;
    let generation = fixture.generation(&snapshot);
    let prompts_before = wire(&generation)
        .iter()
        .filter(|p| p["method"] == "session/prompt")
        .count();
    setting(&mut app, "coordinator.driver", "codex").await;
    let auth = fixture.root.path().join("operator-codex/auth.json");
    let saved = auth.with_extension("saved");
    fs::rename(&auth, &saved).unwrap();
    let recreate = || FrontendRequest::RecreateCoordinator {
        expected_spawn_token: source.spawn_token.clone(),
        reason: CoordinatorRecreateReason::ModelMismatch,
        force_without_handoff: true,
    };
    let failed_preflight = app.request(recreate()).await;
    assert!(
        matches!(failed_preflight, FrontendEvent::Error { .. }),
        "missing auth must fail preflight"
    );
    assert_eq!(
        app.fetch_snapshot().await.generation,
        snapshot.generation,
        "preflight must leave source live"
    );
    assert_eq!(
        wire(&generation)
            .iter()
            .filter(|p| p["method"] == "session/prompt")
            .count(),
        prompts_before
    );
    fs::rename(&saved, &auth).unwrap();
    // A syntactically valid but unavailable model passes settings validation;
    // the genuine target adapter must reject it during session configuration.
    setting(&mut app, "coordinator.codex_model", "gpt-0.0-acceptance-unavailable").await;
    let failed_start = app.request(recreate()).await;
    assert!(
        matches!(failed_start, FrontendEvent::Error { .. }),
        "unavailable target model must fail startup"
    );
    let recovery = fixture
        .root
        .path()
        .join("engine.coordinator-input/switch-recovery.json");
    assert!(recovery.is_file(), "startup failure must retain continuity artifact");
    setting(&mut app, "coordinator.codex_model", "gpt-6.3-astra").await;
    assert!(matches!(
        app.request(recreate()).await,
        FrontendEvent::CoordinatorRecreated
    ));
    while app.attachments.last().unwrap().spawn_token == source.spawn_token {
        app.receive().await;
    }
    let retry = wait_turn(&mut app, 0).await;
    let reply = prompt(
        &mut app,
        "Which capability must remain available? Include the previous owner's marker.",
    )
    .await;
    assert!(replies_after(&reply, retry.last_seq).contains("RECOVERY-ACCEPTANCE"));
    switch(&mut app, "claude", true).await;
    shutdown_engine(&mut engine, &mut app, fixture.root.path()).await;
}
