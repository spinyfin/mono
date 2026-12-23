use super::*;
use boss_protocol::{CreateChoreInput, CreateProductInput, DispatchPauseScope, WorkItemPatch, WorkerActivity};
use boss_work_db_fixtures::WorkDbFixtures;

#[test]
fn clear_predecessor_requires_explicit_discard_opt_in() {
    for discard in [false, true] {
        let mut args = vec!["bossctl", "work", "clear-predecessor", "chore_example"];
        if discard {
            args.push("--discard-predecessor-work");
        }
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(matches!(cli.command, Command::Work {
            action: WorkAction::ClearPredecessor { work_item_id, discard_predecessor_work },
        } if work_item_id == "chore_example" && discard_predecessor_work == discard));
    }
    assert!(Cli::try_parse_from(["bossctl", "work", "clear-predecessor", "chore_example", "--force"]).is_err());
}

fn live(slot: u8, run: &str) -> LiveWorkerState {
    LiveWorkerState {
        slot_id: slot,
        name: format!("Persona for {run}"),
        run_id: run.into(),
        model: "opus".into(),
        shell_pid: 0,
        last_event_at: None,
        current_tool: None,
        last_tool_ended_at: None,
        activity: WorkerActivity::Idle,
        work_item_id: None,
        work_item_name: None,
        owning_work_item_id: None,
        owning_work_item_title: None,
        work_item_short_id: None,
        product_id: None,
        product_name: None,
        pr_url: None,
        execution_id: None,
        pool: None,
        kind: None,
        live_status: None,
        live_status_at: None,
        recovery_status: None,
        recovery_resume_at: None,
        hung_since: None,
        held: false,
        wait_reason: None,
        wait_expires_at: None,
        tmux_hosted: None,
        conversation_feed: false,
        agent_type: None,
        review_stage: None,
        project_id: None,
        project_name: None,
        host_id: None,
        started_at: None,
        viewer_attach_error: None,
        experiments: Default::default(),
    }
}

// NOTE: unit tests for the `agents.rs` reference-resolution and
// candidate-formatting helpers (`resolve_agent_ref`, `pick_unique`,
// `live_candidates_summary`, `looks_like_name_or_slot`,
// `WorkItem::primary_id`) now live co-located in that module's own
// `#[cfg(test)] mod tests` — see `agents.rs`. This crate-level module
// keeps the tests for the `logs.rs` dispatch-tail helpers and the
// bossctl-boundary `LiveWorkerState` serialization guard.

fn ev(ts: u128, stage: &str, outcome: &str, exec: &str) -> DispatchEvent {
    DispatchEvent {
        ts_epoch_ms: ts,
        stage: stage.into(),
        outcome: outcome.into(),
        execution_id: exec.into(),
        work_item_id: None,
        worker_id: None,
        cube_repo_id: None,
        cube_lease_id: None,
        cube_workspace_id: None,
        cube_command: None,
        cube_cwd: None,
        error_message: None,
        details: serde_json::Value::Null,
    }
}

#[test]
fn filter_and_tail_returns_last_n() {
    let events = vec![
        ev(1, "request_recorded", "ok", "e1"),
        ev(2, "worker_claimed", "ok", "e1"),
        ev(3, "cube_repo_ensured", "ok", "e1"),
        ev(4, "cube_workspace_leased", "ok", "e1"),
        ev(5, "pane_spawned", "ok", "e1"),
    ];
    let slice = filter_and_tail(&events, 2, None, None);
    assert_eq!(slice.len(), 2);
    assert_eq!(slice[0].stage, "cube_workspace_leased");
    assert_eq!(slice[1].stage, "pane_spawned");
}

#[test]
fn filter_and_tail_filters_stage_and_outcome() {
    let events = vec![
        ev(1, "request_recorded", "ok", "e1"),
        ev(2, "pane_spawned", "ok", "e1"),
        ev(3, "pane_spawned", "error", "e2"),
        ev(4, "pane_spawned", "error", "e3"),
    ];
    let slice = filter_and_tail(&events, 10, Some("pane_spawned"), Some("error"));
    assert_eq!(slice.len(), 2);
    assert_eq!(slice[0].execution_id, "e2");
    assert_eq!(slice[1].execution_id, "e3");
}

#[test]
fn build_tail_json_round_trips_events_as_array() {
    let events = vec![
        ev(1, "request_recorded", "ok", "e1"),
        ev(2, "pane_spawned", "error", "e1"),
    ];
    let slice = filter_and_tail(&events, 10, None, None);
    let json = build_tail_json(slice);
    let arr = json.get("events").and_then(|v| v.as_array()).unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["stage"], "request_recorded");
    assert_eq!(arr[1]["outcome"], "error");
}

#[test]
fn build_timeline_json_attaches_stage_duration_ms_to_each_event() {
    let events = vec![
        ev(100, "request_recorded", "ok", "e1"),
        ev(450, "pane_spawned", "ok", "e1"),
    ];
    let durations = vec![350u128, 0u128];
    let json = doctor::build_timeline_json("e1", &events, &durations);
    assert_eq!(json["execution_id"], "e1");
    let arr = json["events"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["stage_duration_ms"], 350);
    assert_eq!(arr[1]["stage_duration_ms"], 0);
    assert_eq!(arr[0]["stage"], "request_recorded");
}

#[test]
fn build_timeline_json_returns_empty_events_when_none() {
    let json = doctor::build_timeline_json("exec-missing", &[], &[]);
    assert_eq!(json["execution_id"], "exec-missing");
    assert!(json["events"].as_array().unwrap().is_empty());
}

/// Re-assert PR #340's invariant at the *bossctl* boundary — the
/// path the user's `agents list --json` actually flows through.
/// The protocol crate has its own test; this one catches a future
/// refactor that swaps the wire shape (or wraps it in a struct
/// that re-derives the serialization without `#[serde(default)]`).
/// The chore description specifically called out that the running
/// engine's output on the user's machine did not include these
/// keys.
#[test]
fn live_state_json_always_includes_live_status_keys_at_bossctl_boundary() {
    // `agents list --json` uses `serde_json::json!({...})` to
    // wrap a Vec<LiveWorkerState> — exercise the same wrapper.
    let states = vec![live(7, "exec_dead")];
    let payload = serde_json::json!({ "live_worker_states": states });
    let text = serde_json::to_string(&payload).unwrap();
    assert!(
        text.contains("\"live_status\":null"),
        "missing live_status key in bossctl serialization: {text}"
    );
    assert!(
        text.contains("\"live_status_at\":null"),
        "missing live_status_at key in bossctl serialization: {text}"
    );

    // `agents status <name>` uses `print_live_state` which
    // serializes a single state directly. Pin that path too.
    let single = serde_json::to_string(&states[0]).unwrap();
    assert!(
        single.contains("\"live_status\":null"),
        "missing live_status key in single-state serialization: {single}"
    );
    assert!(
        single.contains("\"live_status_at\":null"),
        "missing live_status_at key in single-state serialization: {single}"
    );
}

#[test]
fn format_age_ms_never_for_non_positive_timestamp() {
    // A zero or negative timestamp means "never seen".
    assert_eq!(format_age_ms(0, 10_000), "(never)");
    assert_eq!(format_age_ms(-5, 10_000), "(never)");
}

#[test]
fn format_age_ms_just_now_when_now_precedes_timestamp() {
    // Clock skew: `now` is earlier than the event timestamp.
    assert_eq!(format_age_ms(5_000, 1_000), "(just now)");
}

#[test]
fn format_age_ms_seconds_bucket_below_a_minute() {
    // ts = 25s, now = 30s => 5s of age.
    assert_eq!(format_age_ms(25_000, 30_000), "(5s ago)");
    // 59s is still reported in seconds.
    assert_eq!(format_age_ms(1_000, 60_000), "(59s ago)");
}

#[test]
fn format_age_ms_crosses_into_minutes_at_60s() {
    // Exactly 60s of age rolls over to "(1m ago)".
    assert_eq!(format_age_ms(1_000, 61_000), "(1m ago)");
    // 59m is still reported in minutes.
    assert_eq!(format_age_ms(1_000, 3_541_000), "(59m ago)");
}

#[test]
fn format_age_ms_crosses_into_hours_at_60m() {
    // Exactly 60m (3_600_000 ms) of age rolls over to "(1h ago)".
    assert_eq!(format_age_ms(1_000, 3_601_000), "(1h ago)");
    // 23h is still reported in hours.
    assert_eq!(format_age_ms(1_000, 82_801_000), "(23h ago)");
}

#[test]
fn format_age_ms_crosses_into_days_at_24h() {
    // Exactly 24h (86_400_000 ms) of age rolls over to "(1d ago)".
    assert_eq!(format_age_ms(1_000, 86_401_000), "(1d ago)");
}

#[test]
fn format_age_ms_reports_multiple_days() {
    // 3 days of age.
    assert_eq!(format_age_ms(1_000, 259_201_000), "(3d ago)");
}

#[test]
fn pause_system_all_covers_every_registry_variant() {
    // `PauseSystem::all()` drives the default scope of `bossctl
    // pause`/`bossctl resume` with no arguments — pin that it always
    // matches clap's enumeration of variants (the registry), not a
    // hand-maintained list that could drift when a variant is added.
    let all = PauseSystem::all();
    assert_eq!(all, <PauseSystem as clap::ValueEnum>::value_variants());
}

#[test]
fn pause_arg_targets_defaults_to_every_system_when_empty() {
    assert_eq!(pause::pause_arg_targets(&[]), PauseSystem::all());
}

#[test]
fn pause_arg_targets_filters_out_the_state_sentinel() {
    // `state` is handled before this function is ever called (it
    // dispatches to `unified_state` instead), but the filter should
    // still drop it defensively rather than mapping to a phantom system.
    let targets = pause::pause_arg_targets(&[PauseArg::Dispatch, PauseArg::State]);
    assert_eq!(targets, vec![PauseSystem::Dispatch]);
}

#[test]
fn pause_arg_targets_preserves_explicit_subset_and_order() {
    let targets = pause::pause_arg_targets(&[PauseArg::Automation]);
    assert_eq!(targets, vec![PauseSystem::Automation]);
}

#[test]
fn format_dispatch_set_line_matches_existing_dispatch_pause_text() {
    let paused = pause::DispatchPauseState {
        paused: true,
        paused_since_epoch_s: Some(123),
        reason: Some("investigating a spike in failed dispatch attempts".to_string()),
        scope: Some(DispatchPauseScope::NewWork),
        origin: Some("operator".to_string()),
    };
    assert_eq!(
        pause::format_dispatch_set_line(&paused),
        "dispatch paused (since epoch 123) — PR reviews are exempt and keep dispatching — \
         reason: investigating a spike in failed dispatch attempts"
    );

    let resumed = pause::DispatchPauseState {
        paused: false,
        paused_since_epoch_s: None,
        reason: None,
        scope: None,
        origin: None,
    };
    assert_eq!(pause::format_dispatch_set_line(&resumed), "dispatch resumed");
}

#[test]
fn format_dispatch_set_line_flags_non_exempt_breaker_pause() {
    let paused = pause::DispatchPauseState {
        paused: true,
        paused_since_epoch_s: None,
        reason: Some("spawn-capability circuit breaker tripped".to_string()),
        scope: Some(DispatchPauseScope::AllSpawns),
        origin: Some("breaker".to_string()),
    };
    assert_eq!(
        pause::format_dispatch_set_line(&paused),
        "dispatch paused — PR reviews are held too (spawn-capability breaker) — \
         reason: spawn-capability circuit breaker tripped"
    );
}

/// A breaker pause holds PR reviews, and the scope block must say so — plus
/// name every route that can still reach a spawn while it holds. The
/// 2026-08-10 incident was a breaker pause printing `reviews: held` while
/// its own recovery canary spent PR-review rows; the canary is now
/// review-ineligible, and the bypass that remains is declared here rather
/// than left for an operator to discover from a dispatch tail.
#[test]
fn dispatch_scope_lines_declare_a_breaker_pause_scope_and_its_bypasses() {
    let block = pause::dispatch_scope_lines("breaker", DispatchPauseScope::AllSpawns).join("\n");
    assert!(block.contains("origin: breaker"), "{block}");
    assert!(block.contains("reviews: held"), "{block}");
    assert!(
        block.contains("never a PR review"),
        "the canary bypass must state that it cannot spend a review: {block}"
    );
    assert!(
        block.contains("bossctl agents launch"),
        "the explicit operator override must be declared: {block}"
    );
}

/// An operator pause genuinely exempts reviews, so the same block must say
/// *that* — the honesty requirement runs in both directions.
#[test]
fn dispatch_scope_lines_declare_an_operator_pause_review_exemption() {
    let block = pause::dispatch_scope_lines("operator", DispatchPauseScope::NewWork).join("\n");
    assert!(block.contains("origin: operator"), "{block}");
    assert!(block.contains("reviews: exempt"), "{block}");
    assert!(
        !block.contains("recovery canary"),
        "an operator pause is never auto-probed, so it must not advertise a canary: {block}"
    );
    assert!(
        block.contains("bossctl agents launch"),
        "the explicit operator override applies to every pause mode: {block}"
    );
}

/// An operator all-spawns pause holds reviews too, but it is NOT the
/// breaker's pause — the scope block must say both, and must not advertise
/// the breaker's recovery canary (an operator pause is never auto-probed).
#[test]
fn dispatch_scope_lines_declare_an_operator_all_spawns_pause() {
    let block = pause::dispatch_scope_lines("operator", DispatchPauseScope::AllSpawns).join("\n");
    assert!(block.contains("origin: operator"), "{block}");
    assert!(block.contains("scope: all_spawns"), "{block}");
    assert!(block.contains("reviews: held"), "{block}");
    assert!(
        !block.contains("breaker"),
        "an operator hold is not the breaker: {block}"
    );
    assert!(block.contains("no canary is admitted"), "{block}");
    assert!(block.contains("bossctl agents launch"), "{block}");
}

#[test]
fn dispatch_scope_lines_name_the_scope_for_every_pause() {
    for (origin, scope) in [
        ("operator", DispatchPauseScope::NewWork),
        ("breaker", DispatchPauseScope::AllSpawns),
        ("operator", DispatchPauseScope::AllSpawns),
    ] {
        let block = pause::dispatch_scope_lines(origin, scope).join("\n");
        assert!(block.contains(&format!("scope: {}", scope.as_str())), "{block}");
    }
}

#[test]
fn format_dispatch_set_line_states_operator_all_spawns_scope() {
    let paused = pause::DispatchPauseState {
        paused: true,
        paused_since_epoch_s: None,
        reason: Some("spawn path suspect".to_string()),
        scope: Some(DispatchPauseScope::AllSpawns),
        origin: Some("operator".to_string()),
    };
    assert_eq!(
        pause::format_dispatch_set_line(&paused),
        "dispatch paused — scope all_spawns: every spawn is held except explicit `bossctl agents launch` overrides, PR reviews and review guides \
         included — reason: spawn path suspect"
    );
}

/// The JSON names scope and origin separately, and reports them as `null`
/// while running rather than a stale value.
#[test]
fn dispatch_pause_state_json_reflects_the_chosen_scope() {
    let all_spawns = pause::DispatchPauseState {
        paused: true,
        paused_since_epoch_s: Some(7),
        reason: Some("r".to_string()),
        scope: Some(DispatchPauseScope::AllSpawns),
        origin: Some("operator".to_string()),
    }
    .to_json();
    assert_eq!(all_spawns["scope"], "all_spawns");
    assert_eq!(all_spawns["origin"], "operator");
    assert_eq!(all_spawns["reviews_exempt"], false);

    let default = pause::DispatchPauseState {
        paused: true,
        paused_since_epoch_s: Some(7),
        reason: Some("r".to_string()),
        scope: Some(DispatchPauseScope::NewWork),
        origin: Some("operator".to_string()),
    }
    .to_json();
    assert_eq!(default["scope"], "new_work");
    assert_eq!(default["reviews_exempt"], true);

    let running = pause::DispatchPauseState {
        paused: false,
        paused_since_epoch_s: None,
        reason: None,
        scope: None,
        origin: None,
    }
    .to_json();
    assert!(running["scope"].is_null() && running["origin"].is_null(), "{running}");
}

/// An engine that predates the scope/origin fields still gets a correct
/// report, inferred from `reviews_exempt` exactly as before — and a running
/// engine reports neither.
#[test]
fn dispatch_pause_state_infers_scope_from_a_legacy_engine_reply() {
    let legacy = |paused, reviews_exempt| {
        pause::DispatchPauseState::from_event(
            FrontendEvent::DispatchStateResult {
                paused,
                paused_since_epoch_s: None,
                reviews_exempt,
                reason: None,
                scope: None,
                origin: None,
            },
            "test",
        )
        .unwrap()
    };
    let exempting = legacy(true, true);
    assert_eq!(exempting.scope, Some(DispatchPauseScope::NewWork));
    assert_eq!(exempting.origin.as_deref(), Some("operator"));
    let holding = legacy(true, false);
    assert_eq!(holding.scope, Some(DispatchPauseScope::AllSpawns));
    assert_eq!(holding.origin.as_deref(), Some("breaker"));
    let running = legacy(false, false);
    assert_eq!((running.scope, running.origin), (None, None));
}

#[test]
fn format_automation_set_line_matches_existing_automation_pause_text() {
    let paused = pause::AutomationPauseState {
        paused: true,
        paused_since_epoch_s: Some(456),
        reason: Some("investigating a spike in failed dispatch attempts".to_string()),
    };
    assert_eq!(
        pause::format_automation_set_line(&paused),
        "automation paused (since epoch 456) — reason: investigating a spike in failed dispatch \
         attempts — new triage passes and automation-pool spawns are held; already-running \
         automation workers finish normally"
    );

    let resumed = pause::AutomationPauseState {
        paused: false,
        paused_since_epoch_s: None,
        reason: None,
    };
    assert_eq!(pause::format_automation_set_line(&resumed), "automation resumed");
}

#[test]
fn format_state_summary_reports_paused_with_and_without_since() {
    assert_eq!(pause::format_state_summary(true, Some(789)), "paused (since epoch 789)");
    assert_eq!(pause::format_state_summary(true, None), "paused");
    assert_eq!(pause::format_state_summary(false, None), "running");
}

#[test]
fn format_spawn_failure_streak_lines_reports_none_when_healthy() {
    assert_eq!(
        pause::format_spawn_failure_streak_lines(&[]),
        vec!["spawn alerts: none"]
    );
}

#[test]
fn format_spawn_failure_streak_lines_shows_count_and_full_latest_error() {
    let streak = boss_protocol::SpawnFailureStreak::builder()
        .driver("codex")
        .worker_kind("review-guide")
        .consecutive_failures(28)
        .first_failure_epoch_s(1_790_494_560)
        .latest_failure_epoch_s(1_790_607_235)
        .latest_error("hook-trust gate refused the spawn\nno hook entries; silence is not success")
        .latest_execution_id("exec_guide_28")
        .build();
    assert_eq!(
        pause::format_spawn_failure_streak_lines(&[streak]),
        vec![
            "spawn alerts: 1 active",
            "            codex review-guide: 28 consecutive pre-start failures, none succeeded",
            "              first failure: epoch 1790494560; latest: epoch 1790607235 (exec_guide_28)",
            "              latest error:",
            "                hook-trust gate refused the spawn",
            "                no hook entries; silence is not success",
        ]
    );
}

#[test]
fn format_quota_health_issue_lines_reports_none_when_healthy() {
    assert_eq!(pause::format_quota_health_issue_lines(&[]), vec!["quota notices: none"]);
}

#[test]
fn format_quota_health_issue_lines_shows_engine_title_and_body() {
    let issue = boss_protocol::EngineHealthIssue {
        kind: boss_protocol::DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND.to_owned(),
        severity: "warning".to_owned(),
        title: "Antigravity quota exhausted".to_owned(),
        body: "429: quota exhausted\n\nQuota resets in about 15 minutes. Allocated work is using Claude (100%) until then.".to_owned(),
    };
    assert_eq!(
        pause::format_quota_health_issue_lines(&[issue]),
        vec![
            "quota notices: 1 active",
            "            Antigravity quota exhausted",
            "              429: quota exhausted",
            "              ",
            "              Quota resets in about 15 minutes. Allocated work is using Claude (100%) until then.",
        ]
    );
}

#[test]
fn state_keeps_quota_notices_alongside_spawn_alerts_in_text_and_json() {
    let streak = boss_protocol::SpawnFailureStreak::builder()
        .driver("codex")
        .worker_kind("review-guide")
        .consecutive_failures(3)
        .first_failure_epoch_s(10)
        .latest_failure_epoch_s(20)
        .latest_error("hook-trust gate refused the spawn")
        .latest_execution_id("exec_guide_3")
        .build();
    let issue = boss_protocol::EngineHealthIssue {
        kind: boss_protocol::DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND.to_owned(),
        severity: "warning".to_owned(),
        title: "Antigravity quota exhausted".to_owned(),
        body: "429: quota exhausted\n\nQuota resets in about 15 minutes. Allocated work is using Claude (100%) until then."
            .to_owned(),
    };
    let automation = pause::AutomationPauseState {
        paused: false,
        paused_since_epoch_s: None,
        reason: None,
    };
    let json = pause::unified_state_json(
        serde_json::json!({}),
        serde_json::json!({}),
        &automation,
        serde_json::Value::Null,
        std::slice::from_ref(&streak),
        std::slice::from_ref(&issue),
        &[],
    );
    assert_eq!(json["spawn_failure_streaks"][0]["driver"], "codex");
    assert_eq!(json["quota_issues"][0]["title"], "Antigravity quota exhausted");
    let body = json["quota_issues"][0]["body"].as_str().unwrap();
    assert!(body.contains("429: quota exhausted"), "{body}");
    assert!(body.contains("Quota resets in about 15 minutes"), "{body}");

    let text: Vec<String> = pause::format_spawn_failure_streak_lines(&[streak])
        .into_iter()
        .chain(pause::format_quota_health_issue_lines(&[issue]))
        .collect();
    assert!(text.iter().any(|line| line == "spawn alerts: 1 active"), "{text:?}");
    assert!(text.iter().any(|line| line == "quota notices: 1 active"), "{text:?}");
    assert!(
        text.iter()
            .any(|line| line.contains("Quota resets in about 15 minutes")),
        "{text:?}"
    );
}

#[test]
fn format_coordinators_lines_and_json_report_desired_vs_running_accurately() {
    let snapshot = boss_protocol::CoordinatorsConfigSnapshot {
        interactive: boss_protocol::CoordinatorConfigStatus::builder()
            .model("sonnet")
            .effort("high")
            .configured_model("fable")
            .env_override_var("BOSS_COORDINATOR_MODEL")
            .env_override_value("sonnet")
            .running(true)
            .running_model("opus")
            .running_effort("default")
            .restart_pending(true)
            .busy(false)
            .enabled(true)
            .build(),
        background: boss_protocol::CoordinatorConfigStatus::builder()
            .model("sonnet")
            .effort("medium")
            .configured_model("sonnet")
            .running(true)
            .running_model("opus")
            .restart_pending(true)
            .busy(true)
            .enabled(true)
            .build(),
    };

    let text = pause::format_coordinators_lines(&Ok(Some(snapshot.clone())));
    assert_eq!(text[0], "coordinators:");
    assert!(
        text[1].contains("interactive:")
            && text[1].contains("desired=sonnet (effort=high)")
            && text[1].contains("[override: BOSS_COORDINATOR_MODEL=sonnet, saved=fable]")
            && text[1].contains("running=opus (effort=default)")
            && text[1].contains("[restart pending — requires confirmation]"),
        "{}",
        text[1]
    );
    assert!(
        text[2].contains("background:")
            && text[2].contains("desired=sonnet (effort=medium)")
            && text[2].contains("running=opus (effort=unspecified)")
            && text[2].contains("[busy — will rotate when idle]"),
        "{}",
        text[2]
    );

    let automation = pause::AutomationPauseState {
        paused: false,
        paused_since_epoch_s: None,
        reason: None,
    };
    let json = pause::unified_state_json(
        serde_json::json!({}),
        serde_json::json!({}),
        &automation,
        pause::coordinators_report_json(&Ok(Some(snapshot))),
        &[],
        &[],
        &[],
    );
    assert_eq!(json["coordinators"]["interactive"]["model"], "sonnet");
    assert_eq!(json["coordinators"]["interactive"]["configured_model"], "fable");
    assert_eq!(
        json["coordinators"]["interactive"]["env_override_var"],
        "BOSS_COORDINATOR_MODEL"
    );
    assert_eq!(json["coordinators"]["interactive"]["running_model"], "opus");
    assert_eq!(json["coordinators"]["interactive"]["running_effort"], "default");
    assert_eq!(json["coordinators"]["interactive"]["restart_pending"], true);
    assert_eq!(json["coordinators"]["background"]["model"], "sonnet");
    assert_eq!(json["coordinators"]["background"]["running_model"], "opus");
    assert_eq!(json["coordinators"]["background"]["busy"], true);
    assert_eq!(json["coordinators"]["background"]["restart_pending"], true);
}

#[test]
fn format_coordinators_lines_handles_disabled_idle_legacy_and_error_states() {
    let snapshot = boss_protocol::CoordinatorsConfigSnapshot {
        interactive: boss_protocol::CoordinatorConfigStatus::builder()
            .model("opus")
            .effort("default")
            .configured_model("opus")
            .running(false)
            .restart_pending(false)
            .busy(false)
            .enabled(true)
            .build(),
        background: boss_protocol::CoordinatorConfigStatus::builder()
            .model("opus")
            .effort("medium")
            .configured_model("opus")
            .running(false)
            .restart_pending(false)
            .busy(false)
            .enabled(false)
            .build(),
    };
    let text = pause::format_coordinators_lines(&Ok(Some(snapshot)));
    assert!(text[1].contains("running=not running"), "{}", text[1]);
    assert!(
        text[2].contains("disabled | desired=opus (effort=medium) | running=not running"),
        "{}",
        text[2]
    );

    let legacy = pause::format_coordinators_lines(&Ok(None));
    assert_eq!(
        legacy,
        vec!["coordinators: unavailable (engine predates coordinator config snapshot)"]
    );
    assert_eq!(pause::coordinators_report_json(&Ok(None)), serde_json::Value::Null);

    let err = pause::format_coordinators_lines(&Err("socket closed".to_owned()));
    assert_eq!(err, vec!["coordinators: unavailable (socket closed)"]);
    assert_eq!(
        pause::coordinators_report_json(&Err("socket closed".to_owned())),
        serde_json::json!({ "error": "socket closed" })
    );
}

#[test]
fn format_spawn_failure_streak_lines_shows_post_start_streak_with_work_items() {
    let streak = boss_protocol::SpawnFailureStreak::builder()
        .driver("agy")
        .worker_kind("progression")
        .consecutive_failures(23)
        .first_failure_epoch_s(1_795_215_480)
        .latest_failure_epoch_s(1_795_301_880)
        .latest_error("no disposition")
        .latest_execution_id("exec_prog_23")
        .phase(boss_protocol::FailureStreakPhase::PostStart)
        .distinct_work_items(9)
        .build();
    assert_eq!(
        pause::format_spawn_failure_streak_lines(&[streak]),
        vec![
            "spawn alerts: 1 active",
            "            agy progression: 23 consecutive post-start failures across 9 work items, none succeeded",
            "              first failure: epoch 1795215480; latest: epoch 1795301880 (exec_prog_23)",
            "              latest error:",
            "                no disposition",
        ]
    );
}
// ── metrics github: rate arithmetic ──────────────────────────────────────
//
// The rate is the whole reason this subcommand exists — GitHub's budget is
// 5000 units per rolling hour, and a monotonic counter cannot express that.
// These pin the denominator, which is the part that is easy to get wrong in
// a way that silently understates a drain.

#[test]
fn points_per_hour_divides_by_the_observed_span() {
    // 100 units over 30 observed minutes is 200/hr — regardless of how
    // many hours of look-back were requested.
    assert_eq!(points_per_hour(100, 30 * 60 * 1000), Some(200.0));
}

#[test]
fn points_per_hour_matches_the_merge_poller_estimate_shape() {
    // The figure this instrumentation exists to confirm or refute:
    // 6780 units observed over exactly one hour reads as 6780/hr, which
    // is over the 5000/hr budget.
    let rate = points_per_hour(6780, 3_600_000).expect("one hour is a usable span");
    assert!((rate - 6780.0).abs() < 0.001);
    assert!(rate > GITHUB_HOURLY_BUDGET, "6780/hr must read as over budget");
}

#[test]
fn points_per_hour_refuses_a_span_shorter_than_a_minute() {
    // Extrapolating one burst across an hour would produce a confident
    // wrong number; reporting nothing is the honest answer.
    assert_eq!(points_per_hour(500, 10_000), None);
    assert_eq!(points_per_hour(500, 0), None);
}

#[test]
fn points_per_hour_handles_zero_spend_over_a_real_span() {
    assert_eq!(points_per_hour(0, 3_600_000), Some(0.0));
}

// ── pause reason requirement ─────────────────────────────────────────────
//
// `--reason` must never be fabricated on a human's behalf: an operator, an
// agent, and a script pausing all record the same string under the old
// default, which destroys the one distinction the field exists to capture.
// `dispatch pause`/`automation pause` enforce this declaratively via clap
// (their `--reason` is a required `String`, not `Option<String>`); the
// unified `bossctl pause` enforces it in `require_pause_reason` since its
// clap field must stay optional for `bossctl pause state`.

#[test]
fn require_pause_reason_rejects_a_missing_reason() {
    assert!(pause::require_pause_reason(None).is_err());
}

#[test]
fn require_pause_reason_passes_through_an_explicit_reason() {
    assert_eq!(
        pause::require_pause_reason(Some("disk full".to_owned())).unwrap(),
        "disk full"
    );
}

#[test]
fn dispatch_pause_fails_to_parse_without_reason() {
    let result = Cli::try_parse_from(["bossctl", "dispatch", "pause"]);
    assert!(
        result.is_err(),
        "omitting --reason must fail clap parsing, not silently pause with a fabricated reason"
    );
}

#[test]
fn dispatch_pause_parses_an_explicit_reason() {
    let cli = Cli::try_parse_from(["bossctl", "dispatch", "pause", "--reason", "disk full"]).unwrap();
    match cli.command {
        Command::Dispatch {
            action: DispatchAction::Pause { reason, all_spawns },
        } => {
            assert_eq!(reason, "disk full");
            assert!(!all_spawns, "the default pause must not hold reviews");
        }
        other => panic!("expected DispatchAction::Pause, got {other:?}"),
    }
}

#[test]
fn dispatch_pause_parses_all_spawns() {
    let cli = Cli::try_parse_from([
        "bossctl",
        "dispatch",
        "pause",
        "--reason",
        "spawn path suspect",
        "--all-spawns",
    ])
    .unwrap();
    match cli.command {
        Command::Dispatch {
            action: DispatchAction::Pause { all_spawns, .. },
        } => {
            assert!(all_spawns);
            assert_eq!(pause::dispatch_pause_scope(all_spawns), DispatchPauseScope::AllSpawns);
        }
        other => panic!("expected DispatchAction::Pause, got {other:?}"),
    }
    assert_eq!(pause::dispatch_pause_scope(false), DispatchPauseScope::NewWork);
}

#[test]
fn automation_pause_fails_to_parse_without_reason() {
    let result = Cli::try_parse_from(["bossctl", "automation", "pause"]);
    assert!(
        result.is_err(),
        "omitting --reason must fail clap parsing, not silently pause with a fabricated reason"
    );
}

#[test]
fn automation_pause_parses_an_explicit_reason() {
    let cli = Cli::try_parse_from(["bossctl", "automation", "pause", "--reason", "disk full"]).unwrap();
    match cli.command {
        Command::Automation {
            action: AutomationAction::Pause { reason },
        } => assert_eq!(reason, "disk full"),
        other => panic!("expected AutomationAction::Pause, got {other:?}"),
    }
}

#[test]
fn work_start_defaults_force_to_false() {
    let cli = Cli::try_parse_from(["bossctl", "work", "start", "task_1"]).unwrap();
    match cli.command {
        Command::Work {
            action: WorkAction::Start {
                work_item_id, force, ..
            },
        } => {
            assert_eq!(work_item_id, "task_1");
            assert!(!force, "--force must default to false");
        }
        other => panic!("expected WorkAction::Start, got {other:?}"),
    }
}

/// `agents launch`'s pool-growth `force` and `work start`'s pause-only
/// `force` must never collide on the wire: the CLI flag spelling is
/// shared, but each maps to a distinct `RequestExecutionInput` intent
/// (`force` vs `bypass_dispatch_pause`) — see `agents::agents_launch`
/// and `agents::work_start`.
#[test]
fn work_start_parses_force_flag() {
    let cli = Cli::try_parse_from(["bossctl", "work", "start", "task_1", "--force"]).unwrap();
    match cli.command {
        Command::Work {
            action: WorkAction::Start {
                work_item_id, force, ..
            },
        } => {
            assert_eq!(work_item_id, "task_1");
            assert!(force);
        }
        other => panic!("expected WorkAction::Start, got {other:?}"),
    }
}

#[test]
fn work_start_force_composes_with_priority_and_workspace() {
    let cli = Cli::try_parse_from([
        "bossctl",
        "work",
        "start",
        "task_1",
        "--force",
        "--priority",
        "5",
        "--preferred-workspace-id",
        "mono-agent-002",
    ])
    .unwrap();
    match cli.command {
        Command::Work {
            action:
                WorkAction::Start {
                    work_item_id,
                    priority,
                    preferred_workspace_id,
                    host,
                    force,
                },
        } => {
            assert_eq!(work_item_id, "task_1");
            assert!(force);
            assert_eq!(priority, Some(5));
            assert_eq!(preferred_workspace_id.as_deref(), Some("mono-agent-002"));
            assert!(host.is_none());
        }
        other => panic!("expected WorkAction::Start, got {other:?}"),
    }
}

#[test]
fn host_flag_is_available_on_both_manual_dispatch_verbs() {
    let work = Cli::try_parse_from(["bossctl", "work", "start", "task_1", "--host", "remote-a"]).unwrap();
    match work.command {
        Command::Work {
            action: WorkAction::Start { host, .. },
        } => assert_eq!(host.as_deref(), Some("remote-a")),
        other => panic!("expected WorkAction::Start, got {other:?}"),
    }

    let agents = Cli::try_parse_from(["bossctl", "agents", "launch", "task_1", "--host", "remote-a"]).unwrap();
    match agents.command {
        Command::Agents {
            action: AgentsAction::Launch { host, .. },
        } => assert_eq!(host.as_deref(), Some("remote-a")),
        other => panic!("expected AgentsAction::Launch, got {other:?}"),
    }
}

/// Walk clap collecting `(surface_path, arg_id, has_work_item_id_marker)`.
fn walk_clap_args(command: &clap::Command) -> Vec<(String, String, bool)> {
    fn walk(command: &clap::Command, path: &mut Vec<String>, out: &mut Vec<(String, String, bool)>) {
        for arg in command.get_arguments() {
            let arg_id = arg.get_id().as_str().to_owned();
            let marked = arg.get_value_names().is_some_and(|names| {
                names
                    .iter()
                    .any(|n| n.as_str() == boss_protocol::WORK_ITEM_ID_VALUE_NAME)
            });
            let mut surface = path.clone();
            surface.push(arg_id.clone());
            out.push((surface.join(" "), arg_id, marked));
        }
        for sub in command.get_subcommands() {
            path.push(sub.get_name().to_owned());
            walk(sub, path, out);
            path.pop();
        }
    }
    let mut out = Vec::new();
    walk(command, &mut Vec::new(), &mut out);
    out
}

fn is_id_shaped_arg(arg_id: &str) -> bool {
    if arg_id.starts_with("with_") || arg_id == "comment_id" {
        return false;
    }
    matches!(
        arg_id,
        "id" | "selector" | "parent" | "dependent" | "prerequisite" | "depends_on" | "task" | "project" | "agent"
    ) || arg_id.starts_with("work_item")
        || arg_id.ends_with("_id")
}

/// Arg ids that look id-shaped but are not work-item selectors.
const NON_WORK_ITEM_ARG_IDS: &[&str] = &[
    "execution_id",
    "probe_id",
    "preferred_workspace_id",
    "host_id",
    "agent",                 // run id / slot / crew name; work-item form is optional fall-through
    "proposal_id",           // `prp_…` — the `worker_proposals` ledger's own id, not a work item
    "proposal_or_member_id", // `prp_…` proposal id or `rvm_…` review-batch member id, not a work item
    "device_id",             // a paired client device, not a work item
];

/// Surface paths for non-work-item namespaces (hosts, comments cmt_…).
fn is_non_work_item_surface(surface: &str) -> bool {
    if surface.starts_with("hosts ") {
        return true;
    }
    if surface.starts_with("comments ") && (surface.ends_with(" comment_id") || surface.contains("comment_id")) {
        return true;
    }
    false
}

/// Adversarial: every id-shaped bossctl arg is marked WORK_ITEM_ID or
/// explicitly allowlisted as a non-work-item namespace.
#[test]
fn every_id_shaped_arg_is_marked_or_allowlisted() {
    use clap::CommandFactory;
    let args = walk_clap_args(&Cli::command());
    let mut unmarked = Vec::new();
    let mut marked = Vec::new();
    for (surface, arg_id, has_marker) in &args {
        if !is_id_shaped_arg(arg_id) {
            continue;
        }
        if *has_marker {
            marked.push(surface.clone());
            continue;
        }
        if NON_WORK_ITEM_ARG_IDS.contains(&arg_id.as_str()) || is_non_work_item_surface(surface) {
            continue;
        }
        // Positional `id` under dispatch diagnose is marked; other bare
        // `id` fields (if any) must be allowlisted here intentionally.
        unmarked.push(format!("{surface} (arg={arg_id})"));
    }
    assert!(
        unmarked.is_empty(),
        "id-shaped bossctl clap args missing WORK_ITEM_ID marker: {unmarked:?}\n\
         marked: {marked:?}"
    );
    assert!(
        marked.iter().any(|s| s.contains("diagnose")),
        "dispatch diagnose must be a WORK_ITEM_ID surface; marked={marked:?}"
    );
    assert!(
        marked
            .iter()
            .any(|s| s.contains("work_item_id") || s.contains("work_item")),
        "work proposals / executions / cancel work-item filters must be marked; marked={marked:?}"
    );
}

/// Each handler module that serves WORK_ITEM_ID surfaces must call the
/// shared WorkDb choke point (`resolve_work_item_ref` /
/// `resolve_work_item_ref_strict` / `resolve_diagnose_id`).
#[test]
fn every_work_item_id_surface_routes_through_shared_resolver() {
    use clap::CommandFactory;
    let marked: Vec<String> = walk_clap_args(&Cli::command())
        .into_iter()
        .filter(|(_, _, m)| *m)
        .map(|(s, _, _)| s)
        .collect();
    assert!(!marked.is_empty(), "expected WORK_ITEM_ID surfaces on bossctl");

    const HANDLER_MODULES: &[(&str, &str, &[&str])] = &[
        (
            "lib.rs",
            include_str!("lib.rs"),
            &[
                "resolve_work_item_ref_strict",
                "resolve_work_item_ref",
                "resolve_diagnose_id",
            ],
        ),
        (
            "agents.rs",
            include_str!("agents.rs"),
            &["resolve_work_item_ref", "GetWorkItem"],
        ),
        (
            "review.rs",
            include_str!("review.rs"),
            &["resolve_work_item_ref_strict", "resolve_work_item_ref"],
        ),
    ];
    for (name, src, symbols) in HANDLER_MODULES {
        let reachable = symbols.iter().any(|sym| src.contains(sym));
        assert!(
            reachable,
            "bossctl handler {name} must call a shared resolver symbol \
             {symbols:?}; marked surfaces={marked:?}"
        );
    }
}

#[test]
fn resolve_diagnose_id_rejects_unresolvable_short_id() {
    // Without a db, friendly short ids must hard-error — never pass
    // through as a literal that yields an empty diagnose result.
    let err = resolve_diagnose_id(None, &format!("T{}", 99)).unwrap_err().to_string();
    assert!(
        err.contains("could not resolve") || err.contains("state.db"),
        "expected hard resolve failure, got: {err}"
    );
}

#[test]
fn resolve_diagnose_id_passes_through_execution_ids() {
    let resolved = resolve_diagnose_id(None, "exec_18cb2cafec048218_1e").unwrap();
    assert_eq!(resolved, "exec_18cb2cafec048218_1e");
}

fn ghost_entry(exec: &str, work_item: Option<&str>) -> dispatch_reader::GhostActiveEntry {
    dispatch_reader::GhostActiveEntry::builder()
        .execution_id(exec)
        .maybe_work_item_id(work_item.map(str::to_owned))
        .last_stage("cube_change_created")
        .last_outcome("ok")
        .last_ts_epoch_ms(1_000u128)
        .elapsed_since_last_ms(9_000u128)
        .stalled(true)
        .build()
}

#[test]
fn drop_closed_work_items_keeps_everything_when_db_is_absent() {
    let entries = vec![
        ghost_entry("exec-open", Some("task_missing")),
        ghost_entry("exec-none", None),
    ];
    let kept = drop_closed_work_items(entries.clone(), None);
    assert_eq!(kept, entries);
}

#[test]
fn work_item_filter_status_distinguishes_applied_from_skipped() {
    let ok: Result<(), anyhow::Error> = Ok(());
    assert_eq!(work_item_filter_status(&ok), "applied");
    let err: Result<(), anyhow::Error> = Err(anyhow::anyhow!("opening state.db"));
    assert_eq!(work_item_filter_status(&err), "skipped: state.db unavailable");
}

#[test]
fn work_item_filter_unavailable_notice_names_the_error_and_the_skip() {
    let err = anyhow::anyhow!("opening state.db");
    let notice = work_item_filter_unavailable_notice(&err);
    assert!(
        notice.starts_with("note: state.db unavailable ("),
        "expected the documented one-line prefix, got: {notice}"
    );
    assert!(
        notice.contains("opening state.db"),
        "notice must name the open error: {notice}"
    );
    assert!(
        notice.ends_with("closed work items were not filtered out"),
        "notice must say the filter did not run: {notice}"
    );
}

#[test]
fn ghost_active_json_payload_carries_work_item_filter_as_a_sibling() {
    let skipped = ghost_active_json_payload(
        &[],
        &stream_integrity::IntegrityReport::default(),
        "skipped: state.db unavailable",
    );
    assert!(skipped.get("ghost_active").is_some());
    assert!(skipped.get("stream_integrity").is_some());
    assert_eq!(skipped["work_item_filter"], "skipped: state.db unavailable");

    let applied = ghost_active_json_payload(&[], &stream_integrity::IntegrityReport::default(), "applied");
    assert_eq!(applied["work_item_filter"], "applied");
}

#[test]
fn drop_closed_work_items_drops_terminal_work_items_and_keeps_open_or_unknown() {
    let db = WorkDb::open(":memory:".into()).unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("ghost-filter")
                .repo_remote_url("git@github.com:test/ghost-filter.git")
                .build(),
        )
        .unwrap();
    let open = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("still open")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let closed = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("already done")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &closed.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let entries = vec![
        ghost_entry("exec-open", Some(&open.id)),
        ghost_entry("exec-done", Some(&closed.id)),
        ghost_entry("exec-none", None),
        ghost_entry("exec-unknown", Some("task_does_not_exist")),
    ];
    let kept = drop_closed_work_items(entries, Some(&db));
    let ids: Vec<_> = kept.iter().map(|e| e.execution_id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["exec-open", "exec-none", "exec-unknown"],
        "closed work items are dropped; missing ids and unbound executions stay: {kept:?}"
    );
}

#[test]
fn all_spawns_mutation_requires_explicit_operator_acknowledgment() {
    for reviews_exempt in [true, false] {
        let reply = boss_protocol::FrontendEvent::DispatchStateResult {
            paused: true,
            paused_since_epoch_s: Some(7),
            reviews_exempt,
            reason: Some("hold".into()),
            scope: None,
            origin: None,
        };
        assert!(pause::validate_dispatch_pause_reply(reply, true).is_err());
    }
    let reply = boss_protocol::FrontendEvent::DispatchStateResult {
        paused: true,
        paused_since_epoch_s: Some(7),
        reviews_exempt: false,
        reason: Some("hold".into()),
        scope: Some(DispatchPauseScope::AllSpawns),
        origin: Some("operator".into()),
    };
    assert!(pause::validate_dispatch_pause_reply(reply, true).is_ok());
}

#[test]
fn work_wait_parses_default_and_custom_status_lists() {
    for (args, expected) in [
        (vec!["bossctl", "work", "wait", "exec_example"], Vec::<&str>::new()),
        (
            vec![
                "bossctl",
                "work",
                "wait",
                "exec_example",
                "--until-not",
                "ready,claimed",
                "--timeout",
                "1",
            ],
            vec!["ready", "claimed"],
        ),
    ] {
        let cli = Cli::try_parse_from(args).unwrap();
        let Command::Work {
            action:
                WorkAction::Wait {
                    reference,
                    until_not,
                    timeout,
                },
        } = cli.command
        else {
            panic!("expected work wait");
        };
        assert_eq!(reference, "exec_example");
        assert_eq!(until_not, expected);
        assert_eq!(timeout, (!expected.is_empty()).then_some(1));
    }
}

#[test]
fn launch_timeout_requires_wait_for_slot() {
    assert!(Cli::try_parse_from(["bossctl", "agents", "launch", "task_example", "--timeout", "1"]).is_err());
    let cli = Cli::try_parse_from([
        "bossctl",
        "agents",
        "launch",
        "task_example",
        "--wait-for-slot",
        "--timeout",
        "1",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Command::Agents {
            action: AgentsAction::Launch {
                wait_for_slot: true,
                timeout: Some(1),
                ..
            }
        }
    ));
}

#[test]
fn traffic_split_help_uses_shared_third_party_driver_label() {
    let error = Cli::try_parse_from(["bossctl", "dispatch", "traffic-split", "--help"])
        .expect_err("--help should display help without dispatching");
    assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    let help = error.to_string();
    let third_party_help = help.split("--agy-3p").nth(1).expect("third-party flag help");
    assert!(third_party_help.contains(boss_protocol::DRIVER_LABEL_AGY_3P), "{help}");
    assert!(!third_party_help.contains("Claude/GPT"), "{help}");
}

#[test]
fn dispatch_concurrency_help_uses_current_pool_layout() {
    let error = Cli::try_parse_from(["bossctl", "dispatch", "concurrency", "--help"])
        .expect_err("--help should display help without dispatching");
    assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    let help = error.to_string();
    assert!(help.contains("32-slot interactive pool"), "{help}");
    assert!(help.contains("slots 1–16 and 45–60"), "{help}");
    assert!(help.contains("review pool (slots 25–40)"), "{help}");
    assert!(!help.contains("Bridge Crew"), "{help}");
    assert!(!help.contains("Lower Decks"), "{help}");
    assert!(!help.contains("Deck 3"), "{help}");
    assert!(!help.contains("Deck 4"), "{help}");
    assert!(!help.contains("main workers 9-32"), "{help}");
}
