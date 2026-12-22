use super::*;
use boss_work_db::WorkDbTestCreators;

#[tokio::test]
async fn tmux_warning_is_in_the_health_wire_report_and_clears_when_fixed() {
    let (state, _dir) = test_server_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    for execution in ["exec_failure_a", "exec_failure_b"] {
        state.execution_coordinator.pre_start_streaks().record_failure(
            boss_engine_runtime::pre_start_streak::StreakKey::for_execution(
                Some("codex"),
                &boss_protocol::ExecutionKind::PrReviewGuide,
            ),
            execution,
            "spawn failed",
            now,
        );
    }
    for version in ["tmux 3.6a", "tmux master", "unparseable", "tmux 3.8"] {
        *state.tmux.health_issues.write().unwrap() =
            boss_engine_runtime::tmux_health::version_warning("Installed tmux", version)
                .into_iter()
                .collect();
        let report = build_engine_health_report(&state);
        assert_eq!(
            report.issues[0].kind,
            boss_engine_runtime::pre_start_streak::PRE_START_FAILURE_STREAK_ISSUE_KIND,
            "active spawn failures must retain headline priority over tmux advisories",
        );
        let event = FrontendEvent::EngineHealthResult { report };
        let wire = serde_json::to_value(&event).unwrap();
        let issues = wire["report"]["issues"]
            .as_array()
            .expect("health report carries issues");
        let warning = issues.iter().find(|issue| issue["kind"] == "tmux_focus_out_crash");
        if version == "tmux 3.8" {
            assert!(warning.is_none());
        } else {
            let warning = warning.expect("affected and unknown versions must reach the app");
            assert_eq!(warning["severity"], "warning");
            assert!(warning["body"].as_str().unwrap().contains("brew upgrade tmux"));
        }
        assert!(!state.execution_coordinator.is_dispatch_paused());
    }
}

/// Progression waiting out the cooldown after a failed agent launch must be
/// visible on the health report, and must clear when the sweep stops reporting
/// it. Without the entry that wait is indistinguishable from progression
/// having stopped.
#[tokio::test]
async fn progression_launch_backoff_is_on_the_health_report_until_the_sweep_clears_it() {
    let (state, _dir) = test_server_state();
    let kind = boss_engine_runtime::progression_sweep::LAUNCH_BACKOFF_ISSUE_KIND;
    let reported = |state: &Arc<ServerState>| {
        build_engine_health_report(state)
            .issues
            .into_iter()
            .find(|issue| issue.kind == kind)
    };
    assert!(reported(&state).is_none());

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state
        .progression_launch_backoff
        .send_replace(Some(boss_work_db::ProgressionLaunchBackoff {
            waiting_items: 4,
            next_attempt_epoch_s: now + 20 * 60,
            latest_execution_id: "exec_progression_4".to_owned(),
            latest_failure_epoch_s: now - 2 * 3600,
            latest_error: "no driver hook or session event arrived within 120s".to_owned(),
        }));
    let issue = reported(&state).expect("the backoff reaches the health report");
    assert_eq!(issue.severity, "warning");
    assert!(
        issue.title.contains("4 stuck items") && issue.title.contains("in about 20 minutes"),
        "{}",
        issue.title
    );
    assert!(
        issue.body.contains("no driver hook or session event") && issue.body.contains("exec_progression_4"),
        "{}",
        issue.body
    );

    state.progression_launch_backoff.send_replace(None);
    assert!(reported(&state).is_none());
}

/// An abandoned merge-detection pass must reach the health report, and
/// leave it once a pass finishes. Without the entry a card whose PR has
/// merged sits in the Merging lane and nothing on screen says why.
#[tokio::test]
async fn abandoned_merge_detection_pass_is_on_the_health_report_until_a_pass_finishes() {
    use boss_engine_merge_poller::{DETECTION_STALL_ISSUE_KIND, DetectionStall, PassPhase, PassTimings, PhaseTiming};

    let (state, _dir) = test_server_state();
    let reported = |state: &Arc<ServerState>| {
        build_engine_health_report(state)
            .issues
            .into_iter()
            .find(|issue| issue.kind == DETECTION_STALL_ISSUE_KIND)
    };
    assert!(reported(&state).is_none());

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state.merge_detection_stall.send_replace(Some(DetectionStall {
        consecutive_abandoned: 3,
        first_abandoned_epoch_s: now - 12 * 60,
        latest_abandoned_epoch_s: now,
        budget: Duration::from_secs(180),
        timings: PassTimings {
            interrupted: false,
            probe_work: Default::default(),
            total: Duration::from_secs(180),
            phases: Vec::new(),
            in_flight: Some(PhaseTiming {
                phase: PassPhase::OpenWalk,
                elapsed: Duration::from_secs(179),
                items_total: 46,
                items_done: 12,
                item: Some("chore_x".to_owned()),
            }),
            ci_stall: Default::default(),
        },
    }));
    let issue = reported(&state).expect("the stall reaches the health report");
    assert_eq!(issue.severity, "error");
    assert!(issue.title.contains("last 3 detection passes"), "{}", issue.title);
    assert!(
        issue.body.contains("12 minutes ago") && issue.body.contains("`open_walk`") && issue.body.contains("12 of 46"),
        "{}",
        issue.body
    );

    state.merge_detection_stall.send_replace(None);
    assert!(reported(&state).is_none());
}

/// The engine-health helper must surface a
/// `missing_anthropic_api_key` issue when the agent config
/// resolved with no key — that's exactly the case the macOS app
/// banner exists to flag, and a silent-success regression here
/// would put us right back at the #699 failure mode.
#[tokio::test]
async fn engine_health_report_flags_missing_anthropic_api_key() {
    let (state, _dir) = test_server_state();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
        program: std::path::PathBuf::from("/usr/local/bin/tmux"),
        version: boss_tmux::MINIMUM_VERSION,
    };
    // The fixture resolves its cube from the real environment; this test is
    // about the key alone, so pin the cube state out of the picture.
    *state.cube_resolution_error.write().unwrap() = None;
    // Pin: the test fixture intentionally builds without an
    // ANTHROPIC_API_KEY so the missing-key arm is exercised.
    assert!(
        state.anthropic_api_key.is_none(),
        "test fixture should construct without ANTHROPIC_API_KEY",
    );

    let report = build_engine_health_report(&state);
    assert_eq!(report.engine_version, boss_engine_runtime::build_info::version());
    assert_ne!(report.engine_version, "0.0.0");
    assert_eq!(report.engine_git_sha, boss_engine_runtime::build_info::git_sha());
    assert!(!report.anthropic_api_key_present);
    assert_eq!(report.issues.len(), 1, "issues: {:?}", report.issues);
    let issue = &report.issues[0];
    assert_eq!(issue.kind, "missing_anthropic_api_key");
    assert_eq!(issue.severity, "warning");
    assert!(
        !issue.title.is_empty() && !issue.body.is_empty(),
        "title and body must be populated so the banner has \
         user-visible text"
    );
}

/// And the symmetric case: when the engine *does* have an API
/// key, the report must be empty so the macOS banner stays
/// hidden.
#[tokio::test]
async fn engine_health_report_is_empty_when_api_key_present() {
    let temp = tempfile::tempdir().unwrap();
    let work = boss_engine_runtime::config::WorkConfig::builder()
        .cwd(temp.path().to_path_buf())
        .db_path(temp.path().join("state.db"))
        .build();
    let agent = boss_engine_runtime::config::AgentConfig {
        anthropic_api_key: Some("sk-test".to_owned()),
        cube: boss_engine_runtime::config::CubeConfig {
            command: "cube".to_owned(),
            args: vec![],
        },
        cwd: work.cwd.clone(),
    };
    let cfg = Arc::new(RuntimeConfig::from_parts(work, Some(agent)));
    let state =
        ServerState::new_arc_with_app_pid_and_merge_probe(cfg, None, None, ServerStateOverrides::default()).unwrap();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
        program: std::path::PathBuf::from("/usr/local/bin/tmux"),
        version: boss_tmux::MINIMUM_VERSION,
    };

    let report = build_engine_health_report(&state);
    assert!(report.anthropic_api_key_present);
    assert!(
        report.issues.is_empty(),
        "healthy engine must report no issues; got {:?}",
        report.issues,
    );
}

#[tokio::test]
async fn engine_health_report_flags_unavailable_tmux() {
    let (state, _dir) = test_server_state();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Unavailable {
        reason: "tmux 3.2 is required".to_owned(),
    };

    let issue = build_engine_health_report(&state)
        .issues
        .into_iter()
        .find(|issue| issue.kind == "tmux_unavailable")
        .expect("unavailable tmux must be visible in engine health");
    assert_eq!(issue.severity, "error");
    assert!(issue.body.contains("tmux 3.2"));
}

/// Pausing dispatch must surface a warning-severity `dispatch_paused`
/// engine-health issue and flip the report's top-level `dispatch_paused`
/// bool; an un-paused engine must do neither. This is the banner the
/// macOS app shows so an operator doesn't wonder why nothing new is
/// starting after `bossctl dispatch pause`.
#[tokio::test]
async fn engine_health_report_flags_dispatch_paused() {
    let (state, _dir) = test_server_state();

    let has_dispatch_issue =
        |report: &boss_protocol::EngineHealthReport| report.issues.iter().any(|i| i.kind == "dispatch_paused");

    // Default: dispatch is running, so no dispatch_paused issue and the
    // top-level bool is false.
    let report = build_engine_health_report(&state);
    assert!(
        !report.dispatch_paused,
        "fresh engine must not report dispatch as paused",
    );
    assert!(
        !has_dispatch_issue(&report),
        "running dispatch must not raise the dispatch_paused banner",
    );

    // Pause dispatch through the same coordinator API the human toggle
    // and the spawn-health circuit breaker use.
    state.execution_coordinator.pause_dispatch(
        0,
        boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
        boss_protocol::PauseReason::new("test: operator pause").unwrap(),
    );

    let report = build_engine_health_report(&state);
    assert!(
        report.dispatch_paused,
        "paused engine must set the top-level dispatch_paused bool",
    );
    let issue = report
        .issues
        .iter()
        .find(|i| i.kind == "dispatch_paused")
        .expect("dispatch_paused issue must be present once dispatch is paused");
    assert_eq!(issue.severity, "warning");
    assert!(
        !issue.title.is_empty() && !issue.body.is_empty(),
        "title and body must be populated so the banner has user-visible text",
    );
    assert!(
        issue.body.contains("test: operator pause"),
        "body must surface the stored pause reason; got {:?}",
        issue.body,
    );
    assert!(
        issue.body.contains("dispatch toggle") && issue.body.contains("dragging it to Doing"),
        "body must name the in-app actions; got {:?}",
        issue.body,
    );
    assert!(
        !issue.body.contains("bossctl"),
        "body must not instruct CLI commands; got {:?}",
        issue.body,
    );
}

/// Pausing automation must surface a warning-severity `automation_paused`
/// engine-health issue and flip the report's top-level `automation_paused`
/// bool, independently of `dispatch_paused`. This is the banner the macOS
/// app shows so an operator doesn't wonder why no new triage passes are
/// starting after `bossctl automation pause`.
#[tokio::test]
async fn engine_health_report_flags_automation_paused() {
    let (state, _dir) = test_server_state();

    let has_automation_issue =
        |report: &boss_protocol::EngineHealthReport| report.issues.iter().any(|i| i.kind == "automation_paused");

    // Default: automation is running, so no automation_paused issue and the
    // top-level bool is false.
    let report = build_engine_health_report(&state);
    assert!(
        !report.automation_paused,
        "fresh engine must not report automation as paused",
    );
    assert!(
        !has_automation_issue(&report),
        "running automation must not raise the automation_paused banner",
    );

    // Pause automation through the same coordinator API the human toggle
    // uses. Dispatch itself stays unpaused — the two flags are independent.
    // Use a real (non-zero) pause start so the banner title includes a
    // human "since" phrase rather than a bare "Automations paused".
    let paused_since = (boss_engine_utils::epoch_time::now_epoch_secs() as u64).saturating_sub(3 * 86_400);
    state.execution_coordinator.pause_automation(
        paused_since,
        boss_protocol::PauseReason::new("test: automation pause").unwrap(),
    );

    let report = build_engine_health_report(&state);
    assert!(
        report.automation_paused,
        "paused automation must set the top-level automation_paused bool",
    );
    assert!(
        !report.dispatch_paused,
        "pausing automation must not flip the independent dispatch_paused bool",
    );
    let issue = report
        .issues
        .iter()
        .find(|i| i.kind == "automation_paused")
        .expect("automation_paused issue must be present once automation is paused");
    assert_eq!(issue.severity, "warning");
    assert!(
        !issue.title.is_empty() && !issue.body.is_empty(),
        "title and body must be populated so the banner has user-visible text",
    );
    // User-facing title must never render a Zulu ISO timestamp.
    assert!(
        !issue.title.ends_with('Z') && !issue.title.contains('T'),
        "banner title must use human local/relative time, not Zulu ISO; got {:?}",
        issue.title,
    );
    assert!(
        issue.title.contains("Automations paused"),
        "title must keep the pause subject; got {:?}",
        issue.title,
    );
    assert!(
        issue.title.contains("ago") || issue.title.contains("since "),
        "title must include a human since/ago phrase; got {:?}",
        issue.title,
    );
    assert!(
        issue.body.contains("automation toggle"),
        "body must name the in-app toggle; got {:?}",
        issue.body,
    );
    assert!(
        !issue.body.contains("bossctl"),
        "body must not instruct CLI commands; got {:?}",
        issue.body,
    );
}

/// Dispatch-paused banner must also use human local/relative time for
/// `paused_since`, matching the automation banner — never a Zulu ISO
/// string. Regression guard for the shared pause-banner timestamp fix.
#[tokio::test]
async fn engine_health_report_dispatch_paused_title_is_human_local() {
    let (state, _dir) = test_server_state();
    let paused_since = (boss_engine_utils::epoch_time::now_epoch_secs() as u64).saturating_sub(2 * 3600);
    state.execution_coordinator.pause_dispatch(
        paused_since,
        boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
        boss_protocol::PauseReason::new("test: operator pause").unwrap(),
    );

    let report = build_engine_health_report(&state);
    let issue = report
        .issues
        .iter()
        .find(|i| i.kind == "dispatch_paused")
        .expect("dispatch_paused issue must be present");
    assert!(
        !issue.title.ends_with('Z') && !issue.title.contains('T'),
        "banner title must use human local/relative time, not Zulu ISO; got {:?}",
        issue.title,
    );
    assert!(
        issue.title.contains("ago") || issue.title.contains("since ") || issue.title.contains("paused"),
        "title must remain user-readable; got {:?}",
        issue.title,
    );
}

/// A wedged `syspolicyd` must surface an error-severity
/// `syspolicyd_wedged` engine-health issue with the offending pid and
/// CPU% interpolated into the body so the operator gets the exact
/// `sudo kill -9 <pid>` remedy; a healthy daemon must raise nothing.
#[tokio::test]
async fn engine_health_report_flags_syspolicyd_wedged() {
    use boss_engine_runtime::syspolicyd_monitor::{SATURATION_SAMPLES_TO_ALERT, SyspolicydSample};

    let (state, _dir) = test_server_state();

    let has_wedged_issue =
        |report: &boss_protocol::EngineHealthReport| report.issues.iter().any(|i| i.kind == "syspolicyd_wedged");

    // Default: the sampler has recorded nothing, so the daemon is not
    // wedged and no issue is raised.
    assert!(
        !has_wedged_issue(&build_engine_health_report(&state)),
        "a fresh engine with no syspolicyd samples must not raise the wedged banner",
    );

    // Drive the monitor into the wedged state with the required run of
    // consecutive saturated samples, exactly as the sampler loop would.
    for i in 0..SATURATION_SAMPLES_TO_ALERT {
        state.syspolicyd_health.record_sample(
            SyspolicydSample {
                pid: 4242,
                cpu_pct: 99.0,
            },
            i as i64,
        );
    }
    assert!(
        state.syspolicyd_health.snapshot().wedged,
        "precondition: monitor must report wedged after the saturation streak",
    );

    let report = build_engine_health_report(&state);
    let issue = report
        .issues
        .iter()
        .find(|i| i.kind == "syspolicyd_wedged")
        .expect("syspolicyd_wedged issue must be present once the daemon wedges");
    assert_eq!(issue.severity, "error");
    assert!(
        !issue.title.is_empty() && !issue.body.is_empty(),
        "title and body must be populated so the banner has user-visible text",
    );
    assert!(
        issue.body.contains("4242"),
        "body must interpolate the wedged pid so the remedy is actionable; got {:?}",
        issue.body,
    );
    assert!(
        issue.body.contains("99"),
        "body must interpolate the observed CPU%; got {:?}",
        issue.body,
    );
}

/// Regression guard for the version-mismatch restart path: engine startup must
/// call `build_info::init()` so the binary-fingerprint OnceLock
/// is pinned to the bytes the engine launched from. Without
/// this, an in-place app upgrade could rewrite the engine's
/// own binary on disk before the first GetEngineVersion query,
/// causing the running (old) engine to report the *new*
/// fingerprint and the app to silently attach to the stale
/// engine instead of restarting it.
#[tokio::test]
async fn engine_startup_eagerly_initializes_binary_fingerprint() {
    boss_engine_runtime::build_info::reset_eager_init_for_test();
    let (_state, _dir) = test_server_state();
    assert!(
        boss_engine_runtime::build_info::eager_init_called_for_test(),
        "build_info::init() must be called during ServerState construction; \
         removing the call breaks the macOS app version-mismatch restart path"
    );
}

/// Wire-shape regression for the GetEngineVersion handler: the
/// macOS app sends a raw `{"request_id":"version-check",
/// "payload":{"type":"get_engine_version"}}` frame (no session
/// registration) and parses the response by reading the
/// top-level `request_id`, `payload.type` == "engine_version_result",
/// and `payload.binary_fingerprint`. If serde tags or envelope
/// names ever change, the Swift parser silently returns nil and
/// the version check is skipped — which looks just like an old
/// engine that doesn't speak the verb. This test holds the
/// contract pinned to the bytes-on-the-wire the Swift code
/// expects.
#[tokio::test]
async fn get_engine_version_response_matches_swift_app_parser() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (server_state, _dir) = test_server_state();
    let (engine_side, app_side) = tokio::net::UnixStream::pair().unwrap();
    let conn = tokio::spawn(handle_frontend_connection(engine_side, server_state, None));

    let (read_half, mut write_half) = app_side.into_split();
    let mut reader = BufReader::new(read_half);

    // Drain the initial Hello push the engine emits on connect.
    let mut hello = String::new();
    reader.read_line(&mut hello).await.unwrap();
    let hello_json: serde_json::Value = serde_json::from_str(&hello).unwrap();
    assert_eq!(hello_json["payload"]["type"], "hello");

    // Send the exact byte sequence EngineProcessController.swift
    // emits. Using a literal here (not a Rust struct) so a serde
    // refactor that broke wire compatibility couldn't sneak past
    // a round-trip test.
    let request = b"{\"request_id\":\"version-check\",\"payload\":{\"type\":\"get_engine_version\"}}\n";
    write_half.write_all(request).await.unwrap();
    write_half.flush().await.unwrap();

    let mut response = String::new();
    reader.read_line(&mut response).await.unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(parsed["request_id"], "version-check");
    assert_eq!(parsed["payload"]["type"], "engine_version_result");
    let fp = parsed["payload"]["binary_fingerprint"]
        .as_str()
        .expect("binary_fingerprint must be a string");
    assert!(!fp.is_empty());
    let version = parsed["payload"]["version"].as_str().expect("version must be a string");
    assert_eq!(version, boss_engine_runtime::build_info::version());
    assert_ne!(version, "0.0.0");
    assert_eq!(
        parsed["payload"]["git_sha"].as_str().expect("git_sha must be a string"),
        boss_engine_runtime::build_info::git_sha()
    );
    assert!(parsed["payload"]["build_time"].is_string());

    // Drop the writer so the engine-side reader unblocks and the
    // task exits without us having to call any shutdown verb.
    drop(write_half);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), conn).await;
}

/// A cube that failed to resolve must be reported as its own issue, and must
/// not be conflated with (or hide) the API key state.
#[tokio::test]
async fn engine_health_report_flags_unresolved_cube_without_blaming_api_key() {
    let temp = tempfile::tempdir().unwrap();
    let work = boss_engine_runtime::config::WorkConfig::builder()
        .cwd(temp.path().to_path_buf())
        .db_path(temp.path().join("state.db"))
        .build();
    let agent = boss_engine_runtime::config::AgentConfig {
        anthropic_api_key: Some("sk-test".to_owned()),
        cube: boss_engine_runtime::config::CubeConfig {
            command: "cube".to_owned(),
            args: vec![],
        },
        cwd: work.cwd.clone(),
    };
    let cfg = Arc::new(RuntimeConfig::from_parts(work, Some(agent)));
    let state =
        ServerState::new_arc_with_app_pid_and_merge_probe(cfg, None, None, ServerStateOverrides::default()).unwrap();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
        program: std::path::PathBuf::from("/usr/local/bin/tmux"),
        version: boss_tmux::MINIMUM_VERSION,
    };
    *state.cube_resolution_error.write().unwrap() = Some("no bundled cube found".to_owned());
    let report = build_engine_health_report(&state);
    assert!(report.anthropic_api_key_present);
    assert!(
        report.issues.iter().all(|i| i.kind != "missing_anthropic_api_key"),
        "{:?}",
        report.issues
    );
    assert!(
        report.issues.iter().any(|i| i.kind == "cube_unresolved"),
        "{:?}",
        report.issues
    );
}

fn quota_signal(message: &str, reset: i64) -> boss_engine_driver::ProviderLimitSignal {
    boss_engine_driver::ProviderLimitSignal {
        kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
        provider_message: message.into(),
        reset_epoch_s: Some(reset),
        retry_after_secs: None,
    }
}

#[tokio::test]
async fn engine_health_report_one_quota_notice_per_exhausted_driver() {
    let (state, _dir) = test_server_state();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
        program: std::path::PathBuf::from("/usr/local/bin/tmux"),
        version: boss_tmux::MINIMUM_VERSION,
    };
    *state.cube_resolution_error.write().unwrap() = None;
    state
        .work_db
        .set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50))
        .unwrap();
    let reset = boss_engine_utils::epoch_time::now_epoch_secs() + 3600;
    let now = reset - 3600;
    state
        .work_db
        .record_driver_exhaustion("agy", "exec_1", &quota_signal("429: quota exhausted", reset), now)
        .unwrap();
    state
        .work_db
        .record_driver_exhaustion("agy", "exec_2", &quota_signal("429: quota exhausted", reset), now)
        .unwrap();

    let report = build_engine_health_report(&state);
    let quota: Vec<_> = report
        .issues
        .iter()
        .filter(|issue| issue.kind == boss_protocol::DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND)
        .collect();
    assert_eq!(quota.len(), 1, "{:?}", report.issues);
    assert_eq!(quota[0].severity, "warning");
    assert!(quota[0].title.contains("Antigravity"), "{}", quota[0].title);
    assert!(quota[0].body.contains("429: quota exhausted"), "{}", quota[0].body);
    assert!(
        quota[0].body.contains("Allocated work is using Claude Code (100%)"),
        "{}",
        quota[0].body
    );

    state
        .work_db
        .record_driver_exhaustion("claude", "exec_3", &quota_signal("claude quota gone", reset + 100), now)
        .unwrap();
    let report = build_engine_health_report(&state);
    let quota: Vec<_> = report
        .issues
        .iter()
        .filter(|issue| issue.kind == boss_protocol::DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND)
        .collect();
    assert_eq!(quota.len(), 2, "{:?}", report.issues);
    assert!(quota.iter().all(|issue| issue.severity == "error"));
    assert!(
        quota
            .iter()
            .any(|issue| issue.body.contains("No allocated driver remains available")),
        "{quota:?}"
    );
}

#[tokio::test]
async fn engine_health_notices_are_product_level_never_project_questions_and_expire_when_healthy() {
    let (state, _dir) = test_server_state();
    let active_product = state
        .work_db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Active Product")
                .build(),
        )
        .unwrap();
    let archived_product = state
        .work_db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Archived Product")
                .build(),
        )
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE products SET status = 'archived' WHERE id = ?1",
            [&archived_product.id],
        )
        .unwrap();

    // Create active, finished, and archived projects under the active product.
    let mut projects = Vec::new();
    for (name, status) in [
        ("Active Project", "active"),
        ("Finished Project", "done"),
        ("Archived Project", "archived"),
    ] {
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(active_product.id.clone())
                    .name(name)
                    .no_design_task(true)
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE projects SET status = ?2 WHERE id = ?1",
                rusqlite::params![project.id, status],
            )
            .unwrap();
        projects.push(project);
    }

    // Trigger all three engine-health notices twice to verify idempotent
    // deduplication (at most one notice per active product per kind).
    for _ in 0..2 {
        crate::app::server::startup_attentions::raise_coordinator_restart_ceiling_attention(&state).await;
        crate::app::server::startup_attentions::raise_coordinator_restart_churn_attention(&state).await;
        crate::app::server::startup_attentions::raise_tmux_preflight_attention(&state, "tmux missing").await;
    }

    // Never creates per-project `question` attention groups.
    assert!(
        state
            .work_db
            .list_attention_groups(&active_product.id, None, None, None, None)
            .unwrap()
            .is_empty(),
        "engine-health notices must never become attention groups"
    );
    assert!(
        state
            .work_db
            .list_attention_groups(&archived_product.id, None, None, None, None)
            .unwrap()
            .is_empty()
    );

    // Never attaches notices to any project (active, finished, or archived) or
    // to an archived product.
    for project in &projects {
        assert!(
            state
                .work_db
                .list_attention_items_for_work_item(&project.id)
                .unwrap()
                .is_empty(),
            "engine-health notice must never attach to project {}",
            project.name
        );
    }
    assert!(
        state
            .work_db
            .list_attention_items_for_work_item(&archived_product.id)
            .unwrap()
            .is_empty(),
        "archived product must not receive engine-health notices"
    );

    // Exactly one open product-level operational notice per kind on the active product.
    let items = state
        .work_db
        .list_attention_items_for_work_item(&active_product.id)
        .unwrap();
    assert_eq!(items.len(), 3, "expected one notice per kind: {items:?}");
    assert!(items.iter().all(|item| item.status == "open"));

    // Observing a healthy coordinator clears both coordinator notices while
    // leaving the tmux notice open.
    crate::app::server::startup_attentions::clear_coordinator_restart_health_notices(&state).await;
    let after_coord_healthy = state
        .work_db
        .list_attention_items_for_work_item(&active_product.id)
        .unwrap();
    let open_kinds: Vec<&str> = after_coord_healthy
        .iter()
        .filter(|i| i.status == "open")
        .map(|i| i.kind.as_str())
        .collect();
    assert_eq!(
        open_kinds,
        vec![boss_engine_storage_values::attention_kinds::ENGINE_HEALTH_TMUX_ATTENTION_KIND]
    );

    // Observing healthy tmux expires the tmux notice too.
    crate::app::server::startup_attentions::clear_tmux_preflight_health_notices(&state).await;
    let after_tmux_healthy = state
        .work_db
        .list_attention_items_for_work_item(&active_product.id)
        .unwrap();
    assert!(
        after_tmux_healthy
            .iter()
            .all(|i| i.status == "resolved" && i.resolved_at.is_some()),
        "all notices must resolve once healthy: {after_tmux_healthy:?}"
    );
}

#[tokio::test]
async fn health_report_includes_stored_post_bind_startup_ledger() {
    let (state, _dir) = test_server_state();
    assert!(
        build_engine_health_report(&state).post_bind_startup.is_none(),
        "an engine that has not finished post-bind must omit the ledger"
    );

    let ledger = boss_protocol::StartupTimingLedger {
        phase: "post_bind".into(),
        total_ms: 42,
        steps: vec![
            boss_protocol::StartupTimingStep {
                name: "events_socket".into(),
                step_ms: 10,
                since_phase_start_ms: 10,
            },
            boss_protocol::StartupTimingStep {
                name: "accept_loop_start".into(),
                step_ms: 32,
                since_phase_start_ms: 42,
            },
        ],
    };
    state.store_post_bind_startup(ledger.clone());
    let report = build_engine_health_report(&state);
    assert_eq!(report.post_bind_startup.as_ref(), Some(&ledger));

    let wire = serde_json::to_value(FrontendEvent::EngineHealthResult { report }).unwrap();
    assert_eq!(wire["report"]["post_bind_startup"]["phase"], "post_bind");
    assert_eq!(wire["report"]["post_bind_startup"]["total_ms"], 42);
    assert_eq!(
        wire["report"]["post_bind_startup"]["steps"][1]["name"],
        "accept_loop_start"
    );
}
