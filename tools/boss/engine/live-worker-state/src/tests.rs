use super::*;
use boss_protocol::{ExecutionKind, LiveWorkerMetadata, SessionStartSource, StopReason, WorkItemBinding, WorkerEvent};

#[path = "tests/revival_tests.rs"]
mod revival_tests;

#[path = "tests/live_worker_state_declared_wait_tests.rs"]
mod declared_wait_tests;

fn pre_tool(tool: &str) -> WorkerEvent {
    WorkerEvent::PreToolUse {
        session_id: "s".into(),
        tool_name: tool.into(),
        tool_input: serde_json::Value::Null,
    }
}

fn post_tool(tool: &str) -> WorkerEvent {
    WorkerEvent::PostToolUse {
        session_id: "s".into(),
        tool_name: tool.into(),
        tool_input: serde_json::Value::Null,
        tool_response: serde_json::Value::Null,
    }
}

fn stop_event() -> WorkerEvent {
    WorkerEvent::Stop {
        session_id: "s".into(),
        stop_hook_active: false,
        stop_reason: StopReason::Completed,
    }
}

#[test]
fn update_shell_pid_finds_slot_by_run_id() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(3, "run-abc", "claude-opus-4-7", 0, None);
    let slot = reg.update_shell_pid("run-abc", 55555);
    assert_eq!(slot, Some(3));
    let state = reg.get(3).unwrap();
    assert_eq!(state.shell_pid, 55555);
}

#[test]
fn update_shell_pid_returns_none_for_unknown_run_id() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(3, "run-abc", "claude-opus-4-7", 0, None);
    let slot = reg.update_shell_pid("run-xyz", 99999);
    assert_eq!(slot, None);
    let state = reg.get(3).unwrap();
    assert_eq!(state.shell_pid, 0, "unmatched run must not be modified");
}

#[test]
fn register_spawn_creates_entry_with_spawning_activity() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(2, "run-1", "claude-opus-4-7", 12345, None);
    let state = reg.get(2).unwrap();
    assert_eq!(state.slot_id, 2);
    assert_eq!(state.run_id, "run-1");
    assert_eq!(state.model, "claude-opus-4-7");
    assert_eq!(state.observed_model, None);
    assert_eq!(state.shell_pid, 12345);
    assert_eq!(state.activity, WorkerActivity::Spawning);
    assert!(state.work_item_id.is_none());
    assert!(state.work_item_name.is_none());
    assert!(state.execution_id.is_none());
}

#[test]
fn activity_for_run_prefers_working_across_duplicate_live_slots() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.register_spawn(2, "run-1", "claude-opus-4-7", 2, None);
    reg.apply_event(
        1,
        &WorkerEvent::Stop {
            session_id: "s".into(),
            stop_hook_active: false,
            stop_reason: StopReason::Completed,
        },
    );
    reg.apply_event(
        2,
        &WorkerEvent::PreToolUse {
            session_id: "s".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::Value::Null,
        },
    );

    assert_eq!(reg.activity_for_run("run-1"), Some(WorkerActivity::Working));
}

#[test]
fn register_spawn_with_binding_records_work_item_fields() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(
        2,
        "exec-1",
        "claude-opus-4-7",
        12345,
        Some(WorkItemBinding {
            work_item_id: "task_18ad1b81532ac910_4".into(),
            work_item_name: "Fix fencer scraping".into(),
            execution_id: "exec-1".into(),
        }),
    );
    let state = reg.get(2).unwrap();
    assert_eq!(state.work_item_id.as_deref(), Some("task_18ad1b81532ac910_4"));
    assert_eq!(state.work_item_name.as_deref(), Some("Fix fencer scraping"));
    assert_eq!(state.execution_id.as_deref(), Some("exec-1"));
    assert!(state.pool.is_none());
    assert!(state.kind.is_none());
}

#[test]
fn register_spawn_with_capabilities_stamps_pool_and_kind() {
    // Production spawn paths pass attributed pool + execution kind so
    // `bossctl agents list` can render them without joining the
    // execution table. Tests that use `register_spawn` leave both None.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn_with_capabilities(
        2,
        "exec-1",
        "claude-opus-4-7",
        12345,
        Some(WorkItemBinding {
            work_item_id: "task_abc".into(),
            work_item_name: "Fix fencer scraping".into(),
            execution_id: "exec-1".into(),
        }),
        true,
        LiveSpawnRouting::new("automation", "chore_implementation"),
    );
    let state = reg.get(2).unwrap();
    assert_eq!(state.pool.as_deref(), Some("automation"));
    assert_eq!(state.kind.as_deref(), Some("chore_implementation"));
}

#[test]
fn register_spawn_stamps_routing_driver() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn_with_capabilities(
        1,
        "run-1",
        "opus",
        1,
        None,
        false,
        LiveSpawnRouting::none().with_driver(Some("openrouter")),
    );
    assert_eq!(reg.get(1).unwrap().driver.as_deref(), Some("openrouter"));
}

#[test]
fn same_run_readoption_fills_missing_driver_without_replacing() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn_with_capabilities(1, "run-1", "opus", 1, None, false, LiveSpawnRouting::none());
    assert_eq!(reg.get(1).unwrap().driver, None);

    reg.register_readoption(
        1,
        "run-1",
        "opus",
        1,
        None,
        false,
        LiveSpawnRouting::none().with_driver(Some("bedrock")),
        ReadoptionEvidence::LiveShellPid,
    );
    assert_eq!(reg.get(1).unwrap().driver.as_deref(), Some("bedrock"));

    reg.register_readoption(
        1,
        "run-1",
        "opus",
        1,
        None,
        false,
        LiveSpawnRouting::none().with_driver(Some("openrouter")),
        ReadoptionEvidence::LiveShellPid,
    );
    assert_eq!(
        reg.get(1).unwrap().driver.as_deref(),
        Some("bedrock"),
        "same-run readoption must not replace an existing driver"
    );
}

#[test]
fn attributed_pool_label_matches_coordinator_routing() {
    assert_eq!(attributed_pool_label(ExecutionKind::PrReview, false), "review");
    assert_eq!(attributed_pool_label(ExecutionKind::PrReview, true), "review");
    assert_eq!(attributed_pool_label(ExecutionKind::PrReviewGuide, false), "review");
    assert_eq!(attributed_pool_label(ExecutionKind::PrReviewGuide, true), "review");
    assert_eq!(
        attributed_pool_label(ExecutionKind::AutomationTriage, false),
        "automation"
    );
    assert_eq!(
        attributed_pool_label(ExecutionKind::TaskImplementation, true),
        "automation"
    );
    assert_eq!(attributed_pool_label(ExecutionKind::ChoreImplementation, false), "main");
    assert_eq!(
        attributed_pool_label(ExecutionKind::RevisionImplementation, false),
        "main"
    );
    // A progression run is its own pool even when the stuck item it is bound to
    // came from an automation.
    assert_eq!(attributed_pool_label(ExecutionKind::Progression, false), "progression");
    assert_eq!(attributed_pool_label(ExecutionKind::Progression, true), "progression");
}

/// The badge type (`AgentType::for_execution`) and the pool stamped on the same
/// `LiveWorkerState` (`attributed_pool_label`) encode the same
/// review > automation precedence; this fails if either drifts.
#[test]
fn agent_type_agrees_with_attributed_pool_label_for_every_kind() {
    use boss_protocol::AgentType;
    for kind in ExecutionKind::ALL {
        for has_source_automation in [false, true] {
            let pool = attributed_pool_label(kind.clone(), has_source_automation);
            let agent_type = AgentType::for_execution(kind, has_source_automation);
            assert_eq!(
                agent_type == AgentType::Review,
                pool == "review",
                "review split diverged for {kind:?} (automation={has_source_automation})"
            );
            // A progression run is badged as automation (no human asked for it)
            // until the app grows a dedicated badge, but it reports its own pool.
            assert_eq!(
                agent_type == AgentType::Automation,
                matches!(pool, "automation" | "progression"),
                "automation split diverged for {kind:?} (automation={has_source_automation})"
            );
        }
    }
}

#[test]
fn release_slot_clears_entry() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    assert!(reg.get(1).is_some());
    reg.release_slot(1);
    assert!(reg.get(1).is_none());
}

#[test]
fn pre_tool_use_marks_working_with_tool_name() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    let changed = reg.apply_event(1, &pre_tool("Bash"));
    assert!(changed);
    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::Working);
    assert_eq!(state.current_tool.as_deref(), Some("Bash"));
    assert!(state.last_event_at.is_some());
}

#[test]
fn post_tool_use_clears_current_tool_and_records_end_time() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(1, &pre_tool("Bash"));
    reg.apply_event(1, &post_tool("Bash"));
    let state = reg.get(1).unwrap();
    assert!(state.current_tool.is_none());
    assert!(state.last_tool_ended_at.is_some());
    assert_eq!(state.activity, WorkerActivity::Working);
}

#[test]
fn stop_after_tools_transitions_to_waiting_for_input() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(1, &pre_tool("Bash"));
    reg.apply_event(1, &post_tool("Bash"));
    reg.apply_event(1, &stop_event());
    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::WaitingForInput);
    assert!(state.current_tool.is_none());
}

#[test]
fn notification_then_stop_marks_waiting_for_input() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::Notification {
            session_id: "s".into(),
            message: "claude needs permission".into(),
        },
    );
    reg.apply_event(1, &stop_event());
    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::WaitingForInput);
}

#[test]
fn pretooluse_after_notification_clears_pending_flag_and_marks_working() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::Notification {
            session_id: "s".into(),
            message: "permission".into(),
        },
    );
    reg.apply_event(1, &pre_tool("Edit"));
    reg.apply_event(1, &stop_event());
    let state = reg.get(1).unwrap();
    // Stop without a declared wait still requires input.
    assert_eq!(state.activity, WorkerActivity::WaitingForInput);
}

#[test]
fn awaiting_input_incapable_driver_never_shows_waiting_for_input() {
    // A driver that doesn't declare `Capability::AwaitingInputSignal`
    // must never produce `WaitingForInput`, even if a `Notification`
    // event somehow arrives — the honest degrade is to leave activity
    // untouched (Working here) so `Stop` falls through to `Idle`,
    // never a fabricated `WaitingForInput`.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_awaiting_input_capable(1, false);
    reg.apply_event(1, &pre_tool("Bash"));
    let before = reg.get(1).unwrap();
    assert_eq!(before.activity, WorkerActivity::Working);

    reg.apply_event(
        1,
        &WorkerEvent::Notification {
            session_id: "s".into(),
            message: "claude needs permission".into(),
        },
    );
    let after_notification = reg.get(1).unwrap();
    assert_eq!(
        after_notification.activity,
        WorkerActivity::Working,
        "an untrusted Notification must not change activity"
    );

    reg.apply_event(1, &stop_event());
    let after_stop = reg.get(1).unwrap();
    assert_eq!(
        after_stop.activity,
        WorkerActivity::Idle,
        "Stop must resolve to Idle, not a guessed WaitingForInput"
    );
}

#[test]
fn awaiting_input_capable_defaults_true_matching_claude_behaviour() {
    // Every existing caller of `register_spawn` (Claude is the only
    // production driver today) must see byte-identical behaviour
    // without calling `set_awaiting_input_capable` at all.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::Notification {
            session_id: "s".into(),
            message: "claude needs permission".into(),
        },
    );
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
}

#[test]
fn release_slot_resets_awaiting_input_capable_to_default_on_respawn() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_awaiting_input_capable(1, false);
    reg.release_slot(1);
    reg.register_spawn(1, "run-2", "claude-opus-4-7", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::Notification {
            session_id: "s".into(),
            message: "claude needs permission".into(),
        },
    );
    assert_eq!(
        reg.get(1).unwrap().activity,
        WorkerActivity::WaitingForInput,
        "a fresh spawn into a recycled slot must not inherit the prior run's flag"
    );
}

#[test]
fn register_spawn_with_capabilities_seeds_flag_at_registration() {
    // The capability travels with registration in one call, so there is
    // no window where a hook event could race a follow-up setter call.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn_with_capabilities(1, "run-1", "claude-opus-4-7", 1, None, false, LiveSpawnRouting::none());
    reg.apply_event(
        1,
        &WorkerEvent::Notification {
            session_id: "s".into(),
            message: "claude needs permission".into(),
        },
    );
    assert_eq!(
        reg.get(1).unwrap().activity,
        WorkerActivity::Spawning,
        "an untrusted Notification must not change activity"
    );
}

#[test]
fn set_awaiting_input_capable_is_a_noop_for_unregistered_slot() {
    let reg = LiveWorkerStateRegistry::new();
    // Must not panic when no entry exists for the slot (event/wiring
    // race ahead of spawn registration, or after release).
    reg.set_awaiting_input_capable(7, false);
    assert!(reg.get(7).is_none());
}

#[test]
fn session_end_marks_terminated() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::SessionEnd {
            session_id: "s".into(),
            reason: "exit".into(),
        },
    );
    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::Terminated);
}

/// Regression test for the 2026-07-26 mass husk-retirement: a
/// `SessionEnd` that arrives while a `PreToolUse` is still unbalanced
/// must NOT erase the in-flight tool.
///
/// That unbalanced tool is the evidence
/// `husk_pane_sweep::live_process_evidence` uses to prove the worker is
/// still running before an irreversible kill. Clearing it here made a
/// worker inside a multi-minute foreground `bazel` build — which emits
/// no further hook by definition — indistinguishable from a genuinely
/// dead one, and five such workers were SIGTERMed mid-work.
#[test]
fn session_end_preserves_a_tool_still_in_flight() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 4242, None);
    reg.apply_event(1, &pre_tool("Bash"));
    reg.apply_event(
        1,
        &WorkerEvent::SessionEnd {
            session_id: "s".into(),
            reason: "other".into(),
        },
    );

    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::Terminated);
    assert_eq!(
        state.current_tool.as_deref(),
        Some("Bash"),
        "an unbalanced PreToolUse must survive SessionEnd — it is the proof the process is still working",
    );
}

/// The normal path is unaffected: `Stop` already cleared the tool, so
/// a `SessionEnd` after a clean turn boundary still leaves it unset.
#[test]
fn session_end_after_stop_leaves_no_tool_in_flight() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 4242, None);
    reg.apply_event(1, &pre_tool("Bash"));
    reg.apply_event(1, &stop_event());
    reg.apply_event(
        1,
        &WorkerEvent::SessionEnd {
            session_id: "s".into(),
            reason: "other".into(),
        },
    );

    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::Terminated);
    assert!(state.current_tool.is_none());
}

#[test]
fn session_start_startup_promotes_spawning_to_idle() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::SessionStart {
            session_id: "s".into(),
            source: SessionStartSource::Startup,
            model: None,
        },
    );
    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::Idle);
}

#[test]
fn apply_event_returns_false_when_slot_not_registered() {
    let reg = LiveWorkerStateRegistry::new();
    let changed = reg.apply_event(7, &stop_event());
    assert!(!changed);
}

#[test]
fn apply_event_reports_unchanged_for_a_pure_heartbeat() {
    // A worker that is already `Idle` (no pending notification) and
    // receives a second `Stop` mutates nothing but `last_event_at`:
    // `current_tool` is already `None`, `activity` is already
    // `Idle`, `recovery_status` is already `None`. This is the
    // "hook event that advances only the timestamp" case the
    // broadcast-dedup gate exists to suppress.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(1, &pre_tool("Bash"));
    reg.apply_event(1, &post_tool("Bash"));
    let first_stop_changed = reg.apply_event(1, &stop_event());
    assert!(first_stop_changed, "Working -> Idle is a real change");
    reg.set_last_event_at_for_test(1, "2000-01-01T00:00:00Z");
    let before = reg.get(1).unwrap();

    let heartbeat_changed = reg.apply_event(1, &stop_event());

    assert!(
        !heartbeat_changed,
        "a repeated Stop while already Idle must not report a change"
    );
    let after = reg.get(1).unwrap();
    assert_ne!(before.last_event_at, after.last_event_at);
}

#[test]
fn apply_event_reports_unchanged_for_a_spurious_post_tool_use() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::UserPromptSubmit {
            session_id: "s".into(),
            prompt: "do the thing".into(),
        },
    );
    reg.apply_event(1, &post_tool("Bash"));
    reg.set_last_event_at_for_test(1, "2000-01-01T00:00:00Z");
    reg.set_last_tool_ended_at_for_test(1, "2000-01-01T00:00:00Z");
    let before = reg.get(1).unwrap();

    assert!(
        !reg.apply_event(1, &post_tool("Bash")),
        "a PostToolUse with no active tool must not report a timestamp-only change"
    );
    let after = reg.get(1).unwrap();
    assert_ne!(before.last_event_at, after.last_event_at);
    assert_ne!(before.last_tool_ended_at, after.last_tool_ended_at);
}

#[test]
fn apply_event_reports_changed_for_a_meaningful_field() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(1, &stop_event());

    let changed = reg.apply_event(1, &pre_tool("Bash"));

    assert!(changed, "Idle -> Working (current_tool set) must report a change");
}

/// Replays a representative multi-worker trace through `apply_event`.
/// Each turn has two duplicate `Stop`s while idle plus a redundant
/// `Notification` while already waiting for input; those three events
/// plus both notifications must be suppressed: Stop already requires input
/// for a worker with awaiting-input capability.
#[test]
fn apply_event_dedup_broadcast_rate_over_a_multi_worker_trace() {
    const WORKER_COUNT: u8 = 6; // matches the six-worker incident noted on `SessionEnd` above.
    const TURNS_PER_WORKER: usize = 15;
    const TOOLS_PER_TURN: usize = 3;

    let reg = LiveWorkerStateRegistry::new();
    for slot in 1..=WORKER_COUNT {
        reg.register_spawn(slot, format!("run-{slot}"), "claude-opus-4-7", slot as i32, None);
    }

    let notification = || WorkerEvent::Notification {
        session_id: "s".into(),
        message: "permission prompt".into(),
    };

    let mut total_events = 0usize;
    let mut broadcast_events = 0usize;
    for slot in 1..=WORKER_COUNT {
        for _turn in 0..TURNS_PER_WORKER {
            let mut events: Vec<WorkerEvent> = vec![WorkerEvent::UserPromptSubmit {
                session_id: "s".into(),
                prompt: "do the thing".into(),
            }];
            for t in 0..TOOLS_PER_TURN {
                let tool = format!("Tool{t}");
                events.push(pre_tool(&tool));
                events.push(post_tool(&tool));
            }
            events.push(stop_event());
            // Stop already projects WaitingForInput; both notifications
            // are redundant. Force timestamp movement before
            // every no-op so this trace cannot pass due to the clock's
            // second-level granularity.
            events.push(stop_event());
            events.push(stop_event());
            events.push(notification());
            events.push(notification());

            for (index, event) in events.iter().enumerate() {
                if matches!(index, 8 | 9 | 11) {
                    reg.set_last_event_at_for_test(slot, "2000-01-01T00:00:00Z");
                }
                total_events += 1;
                if reg.apply_event(slot, event) {
                    broadcast_events += 1;
                }
            }
        }
    }

    let suppressed = total_events - broadcast_events;
    let broadcast_rate = broadcast_events as f64 / total_events as f64;
    println!(
        "apply_event dedup: {total_events} events, {broadcast_events} broadcasts, \
         {suppressed} suppressed ({:.1}% broadcast rate)",
        broadcast_rate * 100.0,
    );

    assert!(broadcast_events < total_events);
    assert_eq!(total_events, 1080);
    assert_eq!(broadcast_events, 720);
    assert_eq!(suppressed, 360);
}

#[test]
fn snapshot_returns_entries_sorted_by_slot() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(3, "run-3", "claude-opus-4-7", 0, None);
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 0, None);
    reg.register_spawn(2, "run-2", "claude-opus-4-7", 0, None);
    let states = reg.snapshot();
    assert_eq!(states.len(), 3);
    assert_eq!(states[0].slot_id, 1);
    assert_eq!(states[1].slot_id, 2);
    assert_eq!(states[2].slot_id, 3);
}

#[test]
fn set_live_status_writes_text_and_stamps_timestamp() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    let changed = reg.set_live_status(1, Some("running tests after the layout fix".into()));
    assert!(changed);
    let state = reg.get(1).unwrap();
    assert_eq!(state.live_status.as_deref(), Some("running tests after the layout fix"),);
    assert!(state.live_status_at.is_some());
}

#[test]
fn set_live_status_clears_both_fields() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_live_status(1, Some("doing a thing".into()));
    let changed = reg.set_live_status(1, None);
    assert!(changed);
    let state = reg.get(1).unwrap();
    assert!(state.live_status.is_none());
    assert!(state.live_status_at.is_none());
}

#[test]
fn set_live_status_returns_false_when_clearing_already_empty_slot() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    let changed = reg.set_live_status(1, None);
    assert!(!changed);
}

#[test]
fn set_live_status_returns_true_on_repeated_set_to_advance_timestamp() {
    // Two consecutive sets with the same text must still return
    // true so the broadcast fires — the staleness UI keys off
    // `live_status_at`, and freezing it on text equality would
    // misfire the "no summarizer activity" warning.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    let first = reg.set_live_status(1, Some("running tests".into()));
    let second = reg.set_live_status(1, Some("running tests".into()));
    assert!(first);
    assert!(second);
}

#[test]
fn set_live_status_returns_false_when_slot_unknown() {
    let reg = LiveWorkerStateRegistry::new();
    let changed = reg.set_live_status(7, Some("orphan".into()));
    assert!(!changed);
}

#[test]
fn set_live_status_round_trips_through_snapshot() {
    // The snapshot is what the topic publisher serialises, so
    // confirm that a successful `set_live_status` shows up in
    // both the named getter and the snapshot list.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(2, "run-2", "claude-opus-4-7", 0, None);
    reg.set_live_status(2, Some("editing the redactor".into()));
    let states = reg.snapshot();
    let s = states.iter().find(|s| s.slot_id == 2).unwrap();
    assert_eq!(s.live_status.as_deref(), Some("editing the redactor"));
    assert!(s.live_status_at.is_some());
}

#[test]
fn release_slot_clears_live_status_pair() {
    // Releasing a slot drops the entry whole, so a subsequent
    // re-spawn into the same slot starts with `None`/`None`.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_live_status(1, Some("doing a thing".into()));
    reg.release_slot(1);
    assert!(reg.get(1).is_none());
    reg.register_spawn(1, "run-2", "claude-opus-4-7", 1, None);
    let state = reg.get(1).unwrap();
    assert!(state.live_status.is_none());
    assert!(state.live_status_at.is_none());
}

#[test]
fn set_recovery_status_writes_and_clears() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    let changed = reg.set_recovery_status(1, Some("recovering from API error (attempt 1/3)".into()));
    assert!(changed);
    assert_eq!(
        reg.get(1).unwrap().recovery_status.as_deref(),
        Some("recovering from API error (attempt 1/3)")
    );

    let changed = reg.set_recovery_status(1, None);
    assert!(changed);
    assert!(reg.get(1).unwrap().recovery_status.is_none());
}

#[test]
fn set_recovery_status_returns_false_when_slot_unknown_or_unchanged() {
    let reg = LiveWorkerStateRegistry::new();
    assert!(!reg.set_recovery_status(7, Some("recovering".into())));

    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    assert!(reg.set_recovery_status(1, Some("recovering".into())));
    // Setting the identical value again is a no-op.
    assert!(!reg.set_recovery_status(1, Some("recovering".into())));
}

#[test]
fn bedrock_retry_status_sets_and_clears_by_run_and_refreshes_liveness() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "bedrock", 1, None);
    let retry = "Retrying Bedrock 429 (attempt 2, backoff 4.0s)";
    assert!(reg.set_bedrock_retry_status_for_run("run-1", Some(retry.into())));
    let state = reg.get(1).unwrap();
    assert_eq!(state.recovery_status.as_deref(), Some(retry));
    assert!(state.last_event_at.is_some(), "a backing-off worker is alive");
    // Re-asserting the same text is a no-op, so a polling loop is cheap.
    assert!(!reg.set_bedrock_retry_status_for_run("run-1", Some(retry.into())));
    assert!(reg.set_bedrock_retry_status_for_run("run-1", None));
    assert!(reg.get(1).unwrap().recovery_status.is_none());
    assert!(!reg.set_bedrock_retry_status_for_run("unknown-run", Some(retry.into())));
}

#[test]
fn bedrock_retry_status_never_overwrites_or_clears_another_writers_banner() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "bedrock", 1, None);
    reg.set_recovery_status(1, Some("recovering from API error (attempt 1/3)".into()));
    assert!(
        !reg.set_bedrock_retry_status_for_run("run-1", Some("Retrying Bedrock 429 (attempt 2, backoff 4.0s)".into()))
    );
    assert!(!reg.set_bedrock_retry_status_for_run("run-1", None));
    assert_eq!(
        reg.get(1).unwrap().recovery_status.as_deref(),
        Some("recovering from API error (attempt 1/3)")
    );
}

#[test]
fn apply_event_clears_recovery_status_on_any_hook() {
    // Proof the worker's session is responsive again — any hook
    // event, not just one that flips activity to Working, must
    // clear a stale recovery banner so it never shadows real
    // progress or a normal idle-between-turns state.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_recovery_wait(1, Some("recovering from API error (attempt 1/3)".into()), Some(100));
    assert!(reg.get(1).unwrap().recovery_status.is_some());

    reg.apply_event(1, &stop_event());
    assert!(reg.get(1).unwrap().recovery_resume_at.is_none());
    assert!(
        reg.get(1).unwrap().recovery_status.is_none(),
        "recovery_status must clear on the next hook event"
    );
}

#[test]
fn release_slot_clears_recovery_status() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_recovery_wait(1, Some("recovering from API error (attempt 1/3)".into()), Some(100));
    reg.release_slot(1);
    assert!(reg.get(1).is_none());
    reg.register_spawn(1, "run-2", "claude-opus-4-7", 1, None);
    assert!(reg.get(1).unwrap().recovery_status.is_none());
    assert!(reg.get(1).unwrap().recovery_resume_at.is_none());
}

#[test]
fn mark_errored_transitions_and_returns_changed() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    assert!(reg.mark_errored(1));
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::Errored);
    // Idempotent.
    assert!(!reg.mark_errored(1));
}

#[test]
fn run_id_for_work_item_finds_live_binding() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(
        3,
        "exec-42",
        "claude-opus-4-7",
        99,
        Some(WorkItemBinding {
            work_item_id: "chore_abc".into(),
            work_item_name: "My chore".into(),
            execution_id: "exec-42".into(),
        }),
    );
    assert_eq!(reg.run_id_for_work_item("chore_abc").as_deref(), Some("exec-42"));
    assert!(reg.run_id_for_work_item("chore_other").is_none());
}

#[test]
fn run_id_for_work_item_ignores_terminal_slots() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(
        1,
        "exec-dead",
        "claude-opus-4-7",
        10,
        Some(WorkItemBinding {
            work_item_id: "chore_xyz".into(),
            work_item_name: "Terminated chore".into(),
            execution_id: "exec-dead".into(),
        }),
    );
    reg.apply_event(
        1,
        &WorkerEvent::SessionEnd {
            session_id: "s".into(),
            reason: "exit".into(),
        },
    );
    assert!(reg.run_id_for_work_item("chore_xyz").is_none());
}

// ── mark_stalled_spawns (initial directory-trust prompt detection) ────────

/// Regression test for the initial-directory-trust-prompt detection path.
///
/// The directory-trust prompt that Claude Code shows at session startup
/// (for Opus / `--permission-mode auto` workers) fires *before*
/// `SessionStart`, so no hook ever arrives and the slot stays in `Spawning`
/// with `last_event_at = None`. `mark_stalled_spawns` must detect this and
/// flip the slot to `WaitingForInput` so the kanban dot + indicator fire.
#[test]
fn stalled_spawn_with_no_events_transitions_to_waiting_for_input() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);

    // Backdate the spawn time so the threshold has elapsed.
    let old_spawn = 1_700_000_000_i64;
    reg.set_spawn_time_for_test(1, old_spawn);

    // No hooks have arrived — last_event_at is None, activity is Spawning.
    let before = reg.get(1).unwrap();
    assert_eq!(before.activity, WorkerActivity::Spawning);
    assert!(before.last_event_at.is_none());

    let now = old_spawn + STALLED_SPAWN_THRESHOLD_SECS + 1;
    let changed = reg.mark_stalled_spawns(now, STALLED_SPAWN_THRESHOLD_SECS);

    assert_eq!(changed, vec![1], "slot 1 should be reported as changed");
    let after = reg.get(1).unwrap();
    assert_eq!(after.activity, WorkerActivity::WaitingForInput);
    assert!(
        after.last_event_at.is_some(),
        "last_event_at must be stamped on the stall transition"
    );
}

/// A worker that received at least one hook event (even just `SessionStart`)
/// is NOT considered stalled, even if it is still in `Spawning` state
/// (which can't happen in practice, but is a meaningful boundary).
#[test]
fn spawn_with_events_is_not_marked_stalled() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(2, "run-2", "claude-opus-4-7", 1, None);

    // Fire SessionStart so last_event_at gets set.
    reg.apply_event(
        2,
        &WorkerEvent::SessionStart {
            session_id: "s".into(),
            source: SessionStartSource::Startup,
            model: None,
        },
    );

    // Backdate the spawn time.
    reg.set_spawn_time_for_test(2, 1_700_000_000);

    let now = 1_700_000_000 + STALLED_SPAWN_THRESHOLD_SECS + 100;
    let changed = reg.mark_stalled_spawns(now, STALLED_SPAWN_THRESHOLD_SECS);

    assert!(changed.is_empty(), "slot with events must not be flagged");
    let state = reg.get(2).unwrap();
    assert_eq!(state.activity, WorkerActivity::Idle);
}

/// A worker that spawned very recently is not yet considered stalled —
/// it just needs more time to start.
#[test]
fn freshly_spawned_worker_not_marked_stalled() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(3, "run-3", "claude-opus-4-7", 1, None);

    // The spawn time is "now", so the threshold has not elapsed.
    let now = 1_700_000_100_i64;
    reg.set_spawn_time_for_test(3, now - STALLED_SPAWN_THRESHOLD_SECS + 5);

    let changed = reg.mark_stalled_spawns(now, STALLED_SPAWN_THRESHOLD_SECS);

    assert!(changed.is_empty(), "freshly-spawned worker must not be flagged");
    assert_eq!(
        reg.get(3).unwrap().activity,
        WorkerActivity::Spawning,
        "activity must remain Spawning"
    );
}

/// Regression test for the 2026-07-03/04 false-live incident: a
/// slot that never reported a shell pid must NOT be promoted to
/// `WaitingForInput` by `mark_stalled_spawns`, no matter how long it
/// has been stuck in `Spawning`. Promoting it there previously left
/// the slot parked forever at `activity=waiting_for_input,
/// shell_pid=0` — a state with nothing for a human to attach to and
/// answer. This slot is instead left in `Spawning` for
/// `spawn_ack_sweep` to terminal-fail and redispatch.
#[test]
fn zero_pid_spawn_is_not_promoted_to_waiting_for_input() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 0, None);

    let old_spawn = 1_700_000_000_i64;
    reg.set_spawn_time_for_test(1, old_spawn);

    // Far past the threshold — if this were a shell_pid > 0 slot it
    // would have been promoted long ago.
    let now = old_spawn + STALLED_SPAWN_THRESHOLD_SECS * 10;
    let changed = reg.mark_stalled_spawns(now, STALLED_SPAWN_THRESHOLD_SECS);

    assert!(
        changed.is_empty(),
        "a pid-less slot must never be promoted by this path"
    );
    let state = reg.get(1).unwrap();
    assert_eq!(
        state.activity,
        WorkerActivity::Spawning,
        "must remain Spawning — driver-start verification owns the pid-less timeout path"
    );
    assert_eq!(state.shell_pid, 0);
}

/// Mirrors `awaiting_input_incapable_driver_never_shows_waiting_for_input`
/// for the stalled-spawn path: a slot whose driver doesn't declare
/// `Capability::AwaitingInputSignal` must never be promoted to
/// `WaitingForInput` by `mark_stalled_spawns`, even after the threshold
/// elapses with `shell_pid > 0` and no hook event — exactly the shape
/// that promotes a capable slot. It must be left in `Spawning` instead
/// of the fabricated state.
#[test]
fn awaiting_input_incapable_driver_never_marked_stalled() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_awaiting_input_capable(1, false);

    let old_spawn = 1_700_000_000_i64;
    reg.set_spawn_time_for_test(1, old_spawn);

    let now = old_spawn + STALLED_SPAWN_THRESHOLD_SECS + 1;
    let changed = reg.mark_stalled_spawns(now, STALLED_SPAWN_THRESHOLD_SECS);

    assert!(
        changed.is_empty(),
        "an awaiting-input-incapable driver's slot must never be marked stalled"
    );
    let state = reg.get(1).unwrap();
    assert_eq!(
        state.activity,
        WorkerActivity::Spawning,
        "must remain Spawning — no lower-fidelity fallback exists yet for this driver"
    );
}

/// Workers in non-Spawning states are never touched by `mark_stalled_spawns`.
#[test]
fn non_spawning_states_not_affected_by_stall_detection() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);

    // Advance to Working via PreToolUse.
    reg.apply_event(1, &pre_tool("Bash"));

    reg.set_spawn_time_for_test(1, 1_700_000_000);

    let now = 1_700_000_000 + STALLED_SPAWN_THRESHOLD_SECS + 100;
    let changed = reg.mark_stalled_spawns(now, STALLED_SPAWN_THRESHOLD_SECS);

    assert!(changed.is_empty(), "Working slot must not be flagged");
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::Working);
}

/// `mark_stalled_spawns` is idempotent: once a slot transitions to
/// `WaitingForInput`, it is no longer in `Spawning` and will not be
/// transitioned again.
#[test]
fn mark_stalled_spawns_is_idempotent() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_spawn_time_for_test(1, 1_700_000_000);

    let now = 1_700_000_000 + STALLED_SPAWN_THRESHOLD_SECS + 1;
    let first = reg.mark_stalled_spawns(now, STALLED_SPAWN_THRESHOLD_SECS);
    assert_eq!(first, vec![1]);

    let second = reg.mark_stalled_spawns(now + 10, STALLED_SPAWN_THRESHOLD_SECS);
    assert!(second.is_empty(), "should not fire again after first transition");
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
}

#[test]
fn progress_fidelity_defaults_to_rich_when_never_set() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    assert_eq!(reg.progress_fidelity_for_slot(1), ProgressFidelity::Rich);
    // Even for a slot that was never registered at all.
    assert_eq!(reg.progress_fidelity_for_slot(9), ProgressFidelity::Rich);
}

#[test]
fn set_progress_fidelity_round_trips() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_progress_fidelity(1, ProgressFidelity::Coarse);
    assert_eq!(reg.progress_fidelity_for_slot(1), ProgressFidelity::Coarse);
}

/// The trace is only useful if the `registered`/`cleared` pair balances
/// per run id. A slot re-registered without an intervening
/// `release_slot` breaks that: the prior run leaves `agents list` with
/// no `cleared` line of its own. Pin that the displacement is greppable
/// — both as a dedicated `warn` naming the displaced run, and as a
/// `replaced_run_id` field on the registration line itself.
#[test]
fn register_spawn_traces_a_displaced_entry() {
    let buffer = boss_work_db_test_support::log_capture::install();
    let start = buffer.lock().len();

    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(7, "run-displaced-first", "claude-opus-4-7", 11, None);
    reg.register_spawn(7, "run-displaced-second", "claude-opus-4-7", 22, None);

    let captured = String::from_utf8(buffer.lock()[start..].to_vec()).expect("utf8 log capture");
    let ours: Vec<&str> = captured
        .lines()
        .filter(|line| line.contains("run-displaced-"))
        .collect();

    let warn = ours
        .iter()
        .find(|line| line.contains("displaced a live entry without a release_slot"))
        .unwrap_or_else(|| panic!("no displacement warning captured; lines: {ours:#?}"));
    assert!(warn.contains("WARN"), "displacement must be a warning: {warn}");
    assert!(
        warn.contains("run_id=run-displaced-first"),
        "the warning must name the run that lost its listing: {warn}"
    );
    assert!(
        warn.contains("replaced_by_run_id=run-displaced-second"),
        "the warning must name the run that took the slot: {warn}"
    );

    let second_registration = ours
        .iter()
        .find(|line| line.contains("run is now visible") && line.contains("run_id=run-displaced-second"))
        .unwrap_or_else(|| panic!("no registration line for the second run; lines: {ours:#?}"));
    assert!(
        second_registration.contains("replaced_run_id=\"run-displaced-first\""),
        "the registration line must carry the displaced run id: {second_registration}"
    );

    // A registration onto an empty slot must not claim a displacement.
    let first_registration = ours
        .iter()
        .find(|line| line.contains("run is now visible") && line.contains("run_id=run-displaced-first"))
        .unwrap_or_else(|| panic!("no registration line for the first run; lines: {ours:#?}"));
    assert!(
        first_registration.contains("replaced_run_id=\"-\""),
        "a fresh slot must report no displacement: {first_registration}"
    );
}

#[test]
fn register_spawn_resets_fidelity_on_slot_recycle() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_progress_fidelity(1, ProgressFidelity::Minimal);
    assert_eq!(reg.progress_fidelity_for_slot(1), ProgressFidelity::Minimal);

    // Slot 1 is recycled for a new run — must not inherit the prior
    // occupant's declared tier.
    reg.register_spawn(1, "run-2", "claude-opus-4-7", 2, None);
    assert_eq!(reg.progress_fidelity_for_slot(1), ProgressFidelity::Rich);
}

#[test]
fn release_slot_clears_progress_fidelity() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.set_progress_fidelity(1, ProgressFidelity::Coarse);
    reg.release_slot(1);
    assert_eq!(reg.progress_fidelity_for_slot(1), ProgressFidelity::Rich);
}

// ── SessionStart model authority + stale-activity downgrade ──────────────

#[test]
fn session_start_model_overwrites_launch_default() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "opus", 1, None);
    assert_eq!(reg.get(1).unwrap().model, "opus");
    assert_eq!(reg.get(1).unwrap().observed_model, None);

    reg.apply_event(
        1,
        &WorkerEvent::SessionStart {
            session_id: "s".into(),
            source: SessionStartSource::Startup,
            model: Some("claude-opus-4-7".into()),
        },
    );
    let state = reg.get(1).unwrap();
    assert_eq!(state.model, "opus", "launch model stays the requested value");
    assert_eq!(
        state.observed_model.as_deref(),
        Some("claude-opus-4-7"),
        "SessionStart model is the observed confirmation, not a launch overwrite",
    );
}

#[test]
fn session_start_without_model_keeps_launch_default() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "opus", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::SessionStart {
            session_id: "s".into(),
            source: SessionStartSource::Startup,
            model: None,
        },
    );
    let state = reg.get(1).unwrap();
    assert_eq!(state.model, "opus", "absent model must not wipe the launch default",);
    assert_eq!(
        state.observed_model, None,
        "absent SessionStart model must not promote the launch fallback",
    );
}

#[test]
fn session_start_resume_stamps_model_but_leaves_spawning() {
    // Resume is the reattach proof-of-life path: stamp observed model + last_event_at
    // without claiming the worker is past spawn. The stale-activity timer
    // then downgrades Spawning → Idle once last_event_at ages out.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "opus", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::SessionStart {
            session_id: "s".into(),
            source: SessionStartSource::Resume,
            model: Some("claude-sonnet-4-6".into()),
        },
    );
    let state = reg.get(1).unwrap();
    assert_eq!(state.model, "opus");
    assert_eq!(state.observed_model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(state.activity, WorkerActivity::Spawning);
    assert!(state.last_event_at.is_some());
}

#[test]
fn session_start_mid_run_updates_observed_model() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "opus", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::SessionStart {
            session_id: "s".into(),
            source: SessionStartSource::Startup,
            model: Some("claude-opus-4-7".into()),
        },
    );
    reg.apply_event(
        1,
        &WorkerEvent::UserPromptSubmit {
            session_id: "s".into(),
            prompt: "go".into(),
        },
    );
    reg.apply_event(
        1,
        &WorkerEvent::SessionStart {
            session_id: "s".into(),
            source: SessionStartSource::Resume,
            model: Some("amazon/ergo-1.0".into()),
        },
    );
    let state = reg.get(1).unwrap();
    assert_eq!(state.model, "opus");
    assert_eq!(state.observed_model.as_deref(), Some("amazon/ergo-1.0"));
    assert_eq!(state.activity, WorkerActivity::Working);
}

#[test]
fn stale_last_event_at_downgrades_spawning_to_idle() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    // Resume leaves Spawning while stamping last_event_at.
    reg.apply_event(
        1,
        &WorkerEvent::SessionStart {
            session_id: "s".into(),
            source: SessionStartSource::Resume,
            model: None,
        },
    );
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::Spawning);

    // Age last_event_at past the downgrade threshold.
    let now = 1_700_000_100_i64;
    let stale_at = iso8601_utc(now - STALE_ACTIVITY_DOWNGRADE_SECS - 1);
    reg.set_last_event_at_for_test(1, stale_at);

    let changed = reg.downgrade_stale_activity(now, STALE_ACTIVITY_DOWNGRADE_SECS);
    assert_eq!(changed, vec![1]);
    assert_eq!(
        reg.get(1).unwrap().activity,
        WorkerActivity::Idle,
        "stale last_event_at while Spawning must not keep advertising spawning",
    );
}

#[test]
fn recent_last_event_at_does_not_downgrade_spawning() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(
        1,
        &WorkerEvent::SessionStart {
            session_id: "s".into(),
            source: SessionStartSource::Resume,
            model: None,
        },
    );
    let now = 1_700_000_100_i64;
    reg.set_last_event_at_for_test(1, iso8601_utc(now - 5));

    let changed = reg.downgrade_stale_activity(now, STALE_ACTIVITY_DOWNGRADE_SECS);
    assert!(changed.is_empty());
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::Spawning);
}

#[test]
fn downgrade_stale_activity_ignores_slots_with_no_events() {
    // No last_event_at → mark_stalled_spawns / spawn_ack_sweep, not us.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    let now = 1_700_000_100_i64;
    let changed = reg.downgrade_stale_activity(now, STALE_ACTIVITY_DOWNGRADE_SECS);
    assert!(changed.is_empty());
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::Spawning);
}

#[test]
fn downgrade_stale_activity_ignores_non_spawning() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(1, &pre_tool("Bash"));
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::Working);

    let now = 1_700_000_100_i64;
    reg.set_last_event_at_for_test(1, iso8601_utc(now - STALE_ACTIVITY_DOWNGRADE_SECS - 60));
    let changed = reg.downgrade_stale_activity(now, STALE_ACTIVITY_DOWNGRADE_SECS);
    assert!(changed.is_empty());
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::Working);
}

#[path = "tests/live_worker_state_driver_signal_tests.rs"]
mod driver_signal_tests;

#[path = "tests/live_worker_state_semantic_progress_tests.rs"]
mod semantic_progress_tests;

#[test]
fn hooks_before_registration_transfer_to_the_slot() {
    let registry = LiveWorkerStateRegistry::new();
    registry.arm_pending_hooks("run-pre");
    assert_eq!(
        registry.record_driver_signal("run-pre", DriverSignalKind::HookEvent),
        None
    );
    registry.record_hook_event_kind("run-pre", "SessionStart");
    registry.record_hook_event_kind("run-pre", "PreToolUse");
    assert!(!registry.has_driver_signal_for_run("run-pre"), "no entry yet");

    registry.register_spawn(3, "run-pre", "opus", 42, None);

    assert!(registry.has_driver_signal_for_run("run-pre"));
    assert!(registry.driver_signal_at(3).is_some());
    assert_eq!(
        registry.first_hook_event_for_run("run-pre").as_deref(),
        Some("SessionStart")
    );
}

#[test]
fn rearming_discards_evidence_from_an_earlier_attempt() {
    let registry = LiveWorkerStateRegistry::new();
    registry.arm_pending_hooks("run-retry");
    registry.record_driver_signal("run-retry", DriverSignalKind::HookEvent);
    registry.record_hook_event_kind("run-retry", "SessionStart");
    // Retry of the same run: launch re-arms before the new CLI starts.
    registry.arm_pending_hooks("run-retry");
    registry.register_spawn(4, "run-retry", "opus", 42, None);

    assert!(!registry.has_driver_signal_for_run("run-retry"));
    assert_eq!(registry.first_hook_event_for_run("run-retry"), None);
}

#[test]
fn unarmed_or_disarmed_runs_buffer_nothing() {
    let registry = LiveWorkerStateRegistry::new();
    registry.record_driver_signal("run-unarmed", DriverSignalKind::HookEvent);
    registry.register_spawn(1, "run-unarmed", "opus", 42, None);
    assert!(!registry.has_driver_signal_for_run("run-unarmed"));

    registry.arm_pending_hooks("run-failed");
    registry.record_driver_signal("run-failed", DriverSignalKind::HookEvent);
    registry.disarm_pending_hooks("run-failed");
    registry.register_spawn(2, "run-failed", "opus", 42, None);
    assert!(!registry.has_driver_signal_for_run("run-failed"));
}

#[test]
fn readoption_of_a_tracked_run_backfills_missing_metadata_without_overwriting() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn_with_capabilities(
        1,
        "run-1",
        "claude-opus-4-7",
        7,
        None,
        false,
        LiveSpawnRouting::none().with_metadata(LiveWorkerMetadata {
            agent_type: Some("coding".to_owned()),
            ..LiveWorkerMetadata::default()
        }),
    );
    reg.register_readoption(
        1,
        "run-1",
        "claude-opus-4-7",
        7,
        None,
        false,
        LiveSpawnRouting::none().with_metadata(LiveWorkerMetadata {
            agent_type: Some("review".to_owned()),
            project_id: Some("proj_1".to_owned()),
            project_name: Some("One".to_owned()),
            host_id: Some("local".to_owned()),
            started_at: Some("2026-10-09T00:00:00Z".to_owned()),
            product_id: Some("prod_1".to_owned()),
            owning_work_item_id: Some("task_owner".to_owned()),
            owning_work_item_title: Some("Owner".to_owned()),
            work_item_short_id: Some(42),
            pr_url: Some("https://github.com/spinyfin/mono/pull/12".to_owned()),
            ..LiveWorkerMetadata::default()
        }),
        ReadoptionEvidence::LiveShellPid,
    );

    let state = reg.get(1).unwrap();
    assert_eq!(
        state.agent_type.as_deref(),
        Some("coding"),
        "stamped value is never overwritten"
    );
    assert_eq!(state.project_id.as_deref(), Some("proj_1"));
    assert_eq!(state.project_name.as_deref(), Some("One"));
    assert_eq!(state.host_id.as_deref(), Some("local"));
    assert_eq!(state.started_at.as_deref(), Some("2026-10-09T00:00:00Z"));
    assert_eq!(state.product_id.as_deref(), Some("prod_1"));
    assert_eq!(state.owning_work_item_id.as_deref(), Some("task_owner"));
    assert_eq!(state.owning_work_item_title.as_deref(), Some("Owner"));
    assert_eq!(state.work_item_short_id, Some(42));
    assert_eq!(
        state.pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/12")
    );
}

#[test]
fn spawn_registration_stamps_routing_metadata_on_the_state() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn_with_capabilities(
        2,
        "run-2",
        "claude-opus-4-7",
        0,
        None,
        false,
        LiveSpawnRouting::new("review", "pr_review").with_metadata(LiveWorkerMetadata {
            agent_type: Some("review".to_owned()),
            host_id: Some("zakalwe".to_owned()),
            ..LiveWorkerMetadata::default()
        }),
    );
    let state = reg.get(2).unwrap();
    assert_eq!(state.agent_type.as_deref(), Some("review"));
    assert_eq!(state.host_id.as_deref(), Some("zakalwe"));
    assert_eq!(state.project_id, None);
}

#[test]
fn set_pr_url_for_run_updates_only_that_run() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-a", "opus", 0, None);
    reg.register_spawn(2, "run-b", "opus", 0, None);
    assert!(reg.set_pr_url_for_run("run-a", Some("https://github.com/spinyfin/mono/pull/3356".to_owned())));
    assert!(!reg.set_pr_url_for_run("run-a", Some("https://github.com/spinyfin/mono/pull/3356".to_owned())));
    assert!(!reg.set_pr_url_for_run("run-missing", Some("https://github.com/x/y/pull/1".to_owned())));
    assert_eq!(
        reg.get(1).unwrap().pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/3356")
    );
    assert_eq!(reg.get(2).unwrap().pr_url, None);
}

// ─── Resumed turns and emission-order application ─────────────────────

#[test]
fn a_tool_call_after_stop_resumes_working_without_a_user_prompt() {
    // Claude Code wakes a stopped session on its own when a background
    // command finishes. The resumed turn has no `UserPromptSubmit` — it
    // opens with tool hooks — and those alone must flip the slot back to
    // Working with the tool in hand.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_event(1, &pre_tool("Bash"));
    reg.apply_event(1, &post_tool("Bash"));
    assert!(reg.apply_event(1, &stop_event()));
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);

    assert!(reg.apply_event(1, &pre_tool("Read")));
    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::Working);
    assert_eq!(state.current_tool.as_deref(), Some("Read"));

    assert!(reg.apply_event(1, &stop_event()));
    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::WaitingForInput);
    assert!(state.current_tool.is_none());
}

#[test]
fn a_stop_that_arrives_behind_a_later_tool_event_cannot_rewind_the_slot() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    assert_eq!(
        reg.apply_sequenced_event(1, Some(1), &pre_tool("Bash")),
        ApplyEventOutcome::Applied { changed: true }
    );
    assert_eq!(
        reg.apply_sequenced_event(1, Some(2), &post_tool("Bash")),
        ApplyEventOutcome::Applied { changed: true }
    );
    // The worker's Stop (seq 3) is still in its slow pre-apply work when
    // the resumed turn's PreToolUse (seq 4) reaches the registry.
    assert_eq!(
        reg.apply_sequenced_event(1, Some(4), &pre_tool("Read")),
        ApplyEventOutcome::Applied { changed: true }
    );
    assert_eq!(
        reg.apply_sequenced_event(1, Some(3), &stop_event()),
        ApplyEventOutcome::Stale { last_applied_seq: 4 },
        "a Stop the worker emitted before its current tool call must not be applied over it",
    );
    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::Working);
    assert_eq!(state.current_tool.as_deref(), Some("Read"));
    // The resumed turn's own Stop (seq 5) still ends it.
    assert_eq!(
        reg.apply_sequenced_event(1, Some(5), &stop_event()),
        ApplyEventOutcome::Applied { changed: true }
    );
    let state = reg.get(1).unwrap();
    assert_eq!(state.activity, WorkerActivity::WaitingForInput);
    assert!(state.current_tool.is_none());
}

#[test]
fn a_refused_stale_event_reports_no_change_and_leaves_timestamps_alone() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_sequenced_event(1, Some(10), &pre_tool("Bash"));
    let before = reg.get(1).unwrap();
    assert_eq!(
        reg.apply_sequenced_event(1, Some(9), &post_tool("Bash")),
        ApplyEventOutcome::Stale { last_applied_seq: 10 }
    );
    let after = reg.get(1).unwrap();
    assert_eq!(after, before, "a refused event must not touch the slot at all");
    assert_eq!(
        reg.apply_sequenced_event(1, Some(11), &post_tool("Bash")),
        ApplyEventOutcome::Applied { changed: true },
        "the next in-order event applies as usual",
    );
}

#[test]
fn unsequenced_events_always_apply_even_after_sequenced_ones() {
    // The Codex stdout reader and engine-synthesized events carry no
    // sequence; they are already in order and must keep applying.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_sequenced_event(1, Some(7), &pre_tool("Bash"));
    assert!(reg.apply_event(1, &stop_event()));
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    // And a later sequenced event is still judged against the newest
    // sequenced one, not against the unsequenced event in between.
    assert_eq!(
        reg.apply_sequenced_event(1, Some(6), &pre_tool("Bash")),
        ApplyEventOutcome::Stale { last_applied_seq: 7 }
    );
    assert_eq!(
        reg.apply_sequenced_event(1, Some(8), &pre_tool("Bash")),
        ApplyEventOutcome::Applied { changed: true }
    );
}

#[test]
fn a_sequenced_event_for_an_unregistered_slot_is_a_benign_drop() {
    let reg = LiveWorkerStateRegistry::new();
    assert_eq!(
        reg.apply_sequenced_event(9, Some(1), &pre_tool("Bash")),
        ApplyEventOutcome::NoSlot
    );
    assert!(!reg.apply_event(9, &pre_tool("Bash")));
}

#[test]
fn a_fresh_registration_forgets_the_previous_occupants_sequence() {
    // Slot reuse: the next run in the same slot starts with no sequence
    // watermark, so its first (lower-numbered-looking in tests, but in
    // production always higher) event applies.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    reg.apply_sequenced_event(1, Some(50), &pre_tool("Bash"));
    reg.release_slot(1);
    reg.register_spawn(1, "run-2", "claude-opus-4-7", 2, None);
    assert_eq!(
        reg.apply_sequenced_event(1, Some(3), &pre_tool("Bash")),
        ApplyEventOutcome::Applied { changed: true }
    );
}

fn applied(reg: &LiveWorkerStateRegistry, seq: u64, event: &WorkerEvent, from_subagent: bool) -> HookApplied {
    reg.apply_hook_event(
        1,
        HookOrigin {
            ingress_seq: Some(seq),
            from_subagent,
            observed_at_ms: None,
        },
        event,
    )
}

#[test]
fn a_spoke_clock_ahead_of_the_hub_does_not_pin_last_event_at_in_the_future() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let future_ms = (now + 3_600) * 1000;
    reg.apply_hook_event(
        1,
        HookOrigin {
            ingress_seq: Some(1),
            from_subagent: false,
            observed_at_ms: Some(future_ms),
        },
        &pre_tool("Bash"),
    );
    let last = reg.get(1).unwrap().last_event_at.expect("activity time");
    let ceiling = iso8601_utc(now + 2);
    assert!(
        last <= ceiling,
        "a future spoke stamp must clamp to hub now, got {last} > {ceiling}"
    );
    let checkpoint = reg.semantic_progress_for_slot(1).unwrap();
    assert!(
        checkpoint.progress_at <= ceiling,
        "the monotonic checkpoint must not be pinned in the future, got {}",
        checkpoint.progress_at
    );
}

fn notification_event() -> WorkerEvent {
    WorkerEvent::Notification {
        session_id: "s".into(),
        message: "needs permission".into(),
    }
}

#[test]
fn the_first_main_session_hook_after_a_stop_reports_the_resume() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    assert_eq!(applied(&reg, 1, &pre_tool("Bash"), false).resumed_after, None);
    assert_eq!(applied(&reg, 2, &stop_event(), false).resumed_after, None);
    assert_eq!(
        applied(&reg, 3, &pre_tool("Read"), false).resumed_after,
        Some(TurnBoundary { seq: Some(2) })
    );
    assert_eq!(
        applied(&reg, 4, &post_tool("Read"), false).resumed_after,
        None,
        "the boundary is consumed by the first resume"
    );
}

#[test]
fn a_stop_overtaken_by_main_session_activity_reports_the_resume_itself() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 1, &pre_tool("Bash"), false);
    assert_eq!(applied(&reg, 4, &pre_tool("Read"), false).resumed_after, None);
    let late = applied(&reg, 3, &stop_event(), false);
    assert_eq!(late.outcome, ApplyEventOutcome::Stale { last_applied_seq: 4 });
    assert_eq!(late.resumed_after, Some(TurnBoundary { seq: Some(3) }));
}

#[test]
fn subagent_hooks_are_not_evidence_the_main_session_resumed() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 1, &pre_tool("Task"), false);
    applied(&reg, 2, &stop_event(), false);
    assert_eq!(applied(&reg, 3, &pre_tool("Grep"), true).resumed_after, None);
    assert_eq!(applied(&reg, 4, &post_tool("Grep"), true).resumed_after, None);
    assert_eq!(
        applied(&reg, 5, &pre_tool("Read"), false).resumed_after,
        Some(TurnBoundary { seq: Some(2) })
    );
    // A late Stop behind nothing but subagent hooks reports no resume, and
    // leaves the boundary open for the main session's next hook.
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 1, &pre_tool("Task"), false);
    applied(&reg, 3, &pre_tool("Grep"), true);
    assert_eq!(applied(&reg, 2, &stop_event(), false).resumed_after, None);
    assert_eq!(
        applied(&reg, 4, &pre_tool("Read"), false).resumed_after,
        Some(TurnBoundary { seq: Some(2) })
    );
}

#[test]
fn a_mid_turn_notification_is_not_a_turn_boundary() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 1, &pre_tool("Bash"), false);
    applied(&reg, 2, &notification_event(), false);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    assert_eq!(applied(&reg, 3, &post_tool("Bash"), false).resumed_after, None);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::Working);
}

#[test]
fn a_notification_overtaken_by_its_stop_still_makes_the_stop_waiting_for_input() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 1, &pre_tool("Bash"), false);
    assert_eq!(
        applied(&reg, 3, &stop_event(), false).outcome,
        ApplyEventOutcome::Applied { changed: true }
    );
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);

    let late = applied(&reg, 2, &notification_event(), false);
    assert_eq!(late.outcome, ApplyEventOutcome::Stale { last_applied_seq: 3 });
    assert!(late.repaired, "the slot changed even though the event was late");
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    // Same result as emission order: the flag was consumed by the Stop, so
    // the next turn's Stop still requires input without a wait.
    applied(&reg, 4, &pre_tool("Bash"), false);
    applied(&reg, 5, &stop_event(), false);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
}

#[test]
fn a_notification_overtaken_by_a_post_tool_use_stays_pending_for_the_next_stop() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 1, &pre_tool("Bash"), false);
    applied(&reg, 3, &post_tool("Bash"), false);
    let late = applied(&reg, 2, &notification_event(), false);
    assert!(!late.repaired);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::Working);
    applied(&reg, 4, &stop_event(), false);
    assert_eq!(
        reg.get(1).unwrap().activity,
        WorkerActivity::WaitingForInput,
        "emission order Notification, PostToolUse, Stop ends on the prompt"
    );
}

#[test]
fn a_notification_overtaken_by_a_pre_tool_use_is_moot() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 1, &pre_tool("Bash"), false);
    applied(&reg, 3, &pre_tool("Read"), false);
    assert!(!applied(&reg, 2, &notification_event(), false).repaired);
    applied(&reg, 4, &stop_event(), false);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
}

#[test]
fn late_notification_uses_first_consumer_across_stop_boundaries() {
    for repeated_stop in [false, true] {
        let reg = LiveWorkerStateRegistry::new();
        reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
        if repeated_stop {
            applied(&reg, 3, &stop_event(), false);
        } else {
            applied(&reg, 3, &pre_tool("Read"), false);
            applied(&reg, 4, &post_tool("Read"), false);
        }
        applied(&reg, 5, &stop_event(), false);
        assert!(!applied(&reg, 2, &notification_event(), false).repaired);
        assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    }
}

#[test]
fn a_consumer_arriving_after_a_repairing_notification_reverts_the_repair() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 5, &stop_event(), false);
    assert!(applied(&reg, 2, &notification_event(), false).repaired);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    assert!(applied(&reg, 3, &pre_tool("Read"), false).repaired);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    assert!(!applied(&reg, 4, &post_tool("Read"), false).repaired);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
}

#[test]
fn a_consumer_arriving_after_a_pending_late_notification_clears_it() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 4, &post_tool("Read"), false);
    assert!(!applied(&reg, 2, &notification_event(), false).repaired);
    assert!(!applied(&reg, 3, &pre_tool("Read"), false).repaired);
    applied(&reg, 5, &stop_event(), false);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
}

#[test]
fn a_newer_notification_survives_a_late_older_consumer() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 4, &post_tool("Read"), false);
    applied(&reg, 3, &notification_event(), false);
    applied(&reg, 2, &pre_tool("Read"), false);
    applied(&reg, 5, &stop_event(), false);
    assert_eq!(reg.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
}

#[test]
fn late_notification_cannot_resurrect_a_dead_or_errored_slot() {
    for activity in [WorkerActivity::Errored, WorkerActivity::Terminated] {
        let reg = LiveWorkerStateRegistry::new();
        reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
        applied(&reg, 3, &stop_event(), false);
        reg.inner.lock().unwrap().get_mut(&1).unwrap().state.activity = activity;
        assert!(!applied(&reg, 2, &notification_event(), false).repaired);
        assert_eq!(reg.get(1).unwrap().activity, activity);
    }
}

#[test]
fn stale_main_activity_preserves_a_newer_stop_boundary() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "run-1", "claude-opus-4-7", 1, None);
    applied(&reg, 2, &stop_event(), false);
    applied(&reg, 5, &stop_event(), false);
    applied(&reg, 6, &pre_tool("Grep"), true);
    assert_eq!(applied(&reg, 3, &pre_tool("Read"), false).resumed_after, None);
    assert_eq!(
        applied(&reg, 7, &pre_tool("Bash"), false).resumed_after,
        Some(TurnBoundary { seq: Some(5) }),
    );
}

#[test]
fn recovery_deadline_updates_and_clears_with_the_banner() {
    let reg = LiveWorkerStateRegistry::new();
    reg.register_spawn(1, "deadline-run", "model", 123, None);
    assert!(reg.set_recovery_wait(1, Some("provider wait".into()), Some(100)));
    assert!(!reg.set_recovery_wait(1, Some("provider wait".into()), Some(100)));
    assert!(reg.set_recovery_wait(1, Some("provider wait".into()), Some(200)));
    assert_eq!(reg.get(1).unwrap().recovery_resume_at, Some(200));
    assert!(reg.set_recovery_status(1, Some("resuming".into())));
    assert_eq!(reg.get(1).unwrap().recovery_resume_at, None);
}
