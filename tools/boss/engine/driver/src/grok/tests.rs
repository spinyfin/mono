use super::*;
use crate::EnvDirective;
use crate::test_support::home_override;
use crate::{AbsenceDisposition, Capability, MidTurnPaneInput};
use boss_protocol::{EffortLevel, ReasoningMode, ReviewModelTier};
use serde_json::json;
use std::fs;
use std::sync::Mutex;
use tempfile::TempDir;

static ENV_LOCK: &Mutex<()> = &GROK_HOMES_ENV_TEST_LOCK;

fn spawn_request<'a>(model: &'a str, run_id: &'a str) -> SpawnRequest<'a> {
    SpawnRequest {
        model,
        effort: Some("high"),
        settings_path: None,
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: Some(run_id),
    }
}

/// Point homes + auth at a temp tree; skip live inspect when requested.
struct EnvGuard {
    // Present unless `HOME` is already guarded by `HomeOverride`.
    // In either case, the environment remains serialised for this guard's
    // lifetime.
    _lock: Option<std::sync::MutexGuard<'static, ()>>,
    _transcript_store: crate::test_support::TranscriptStoreOverride,
    prior_homes: Option<std::ffi::OsString>,
    prior_auth: Option<std::ffi::OsString>,
    prior_skip: Option<std::ffi::OsString>,
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: either this guard owns ENV_LOCK or the HomeOverride
        // declared before it still owns that same lock.
        restore(GROK_HOMES_ROOT_ENV, self.prior_homes.as_ref());
        restore(GROK_AUTH_SOURCE_ENV, self.prior_auth.as_ref());
        restore(GROK_SKIP_POSTURE_ASSERT_ENV, self.prior_skip.as_ref());
    }
}

fn restore(key: &str, prior: Option<&std::ffi::OsString>) {
    match prior {
        Some(v) => unsafe { std::env::set_var(key, v) },
        None => unsafe { std::env::remove_var(key) },
    }
}

fn env_for_provision(homes: &Path, auth_src: &Path, skip_inspect: bool) -> EnvGuard {
    let lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    env_for_provision_with_lock(homes, auth_src, skip_inspect, Some(lock))
}

/// Configure provision-specific variables while `HOME` is guarded by
/// [`home_override`], which already owns `ENV_LOCK`.
fn env_for_provision_with_home_override(homes: &Path, auth_src: &Path, skip_inspect: bool) -> EnvGuard {
    env_for_provision_with_lock(homes, auth_src, skip_inspect, None)
}

fn env_for_provision_with_lock(
    homes: &Path,
    auth_src: &Path,
    skip_inspect: bool,
    lock: Option<std::sync::MutexGuard<'static, ()>>,
) -> EnvGuard {
    let prior_homes = std::env::var_os(GROK_HOMES_ROOT_ENV);
    let prior_auth = std::env::var_os(GROK_AUTH_SOURCE_ENV);
    let prior_skip = std::env::var_os(GROK_SKIP_POSTURE_ASSERT_ENV);
    // SAFETY: serialised by ENV_LOCK.
    unsafe {
        std::env::set_var(GROK_HOMES_ROOT_ENV, homes);
        std::env::set_var(GROK_AUTH_SOURCE_ENV, auth_src);
        if skip_inspect {
            std::env::set_var(GROK_SKIP_POSTURE_ASSERT_ENV, "1");
        } else {
            std::env::remove_var(GROK_SKIP_POSTURE_ASSERT_ENV);
        }
    }
    EnvGuard {
        _lock: lock,
        _transcript_store: crate::test_support::transcript_store_override(&homes.join("transcripts")),
        prior_homes,
        prior_auth,
        prior_skip,
    }
}

fn write_fake_auth(path: &Path) {
    fs::write(
        path,
        r#"{"token":"test-only-not-a-real-credential","provider":"grok.com"}"#,
    )
    .unwrap();
}

/// The ask-threshold guidance lands in Grok's agent-rules preamble
/// (rendered once per session, ahead of the shared body every driver
/// gets) rather than the effort-level-gated `prompt_addendum`, so it
/// reaches every Grok worker regardless of the row's classified effort.
#[test]
fn agent_rules_preamble_raises_the_ask_threshold() {
    let preamble = GrokDriver::default().agent_rules_preamble(true);
    assert!(
        preamble.contains("Default to proceeding on a reasonable assumption"),
        "preamble must guide Grok workers to proceed on a stated assumption: {preamble}",
    );
    assert!(
        preamble.contains("Reserve asking for cases"),
        "preamble must still reserve asking for genuinely blocking cases: {preamble}",
    );
    // The pre-existing observability paragraph must survive untouched.
    assert!(preamble.contains("via Grok hooks under an engine-owned GROK_HOME"));
}

/// Extends the ask-threshold guidance to cover interactive approval
/// gates (plan-approval mode being the observed case): a Grok worker
/// that never asks a question can still halt a run by opening a UI
/// that only exits on a human keypress. Both paragraphs must survive
/// together in the same driver-scoped preamble.
#[test]
fn agent_rules_preamble_forbids_interactive_approval_gates() {
    let preamble = GrokDriver::default().agent_rules_preamble(true);
    // An unpinned repo has no `bin/`, so its preamble must not mention it.
    let unpinned = GrokDriver::default().agent_rules_preamble(false);
    assert!(!unpinned.contains("bin/checkleft"), "{unpinned}");
    assert!(
        preamble.contains("Never enter an interactive approval gate"),
        "preamble must forbid blocking on plan-approval / confirmation UIs: {preamble}",
    );
    assert!(
        preamble.contains("plan-approval mode"),
        "preamble must name plan-approval mode as a covered case: {preamble}",
    );
    assert!(
        preamble.contains("put it\nin the PR body once the work is done"),
        "preamble must redirect plans to the PR body instead of an approval prompt: {preamble}",
    );
    // The ask-threshold paragraph must still be present alongside it.
    assert!(preamble.contains("Default to proceeding on a reasonable assumption"));
}

#[test]
fn normalize_transcript_entry_surfaces_agent_message_chunk() {
    let raw = json!({
        "timestamp": 1,
        "method": "session/update",
        "params": {
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "[blocked] reason=\"need a decision\""}
            }
        }
    });
    assert_eq!(
        GrokDriver::default().normalize_transcript_entry(raw),
        json!({
            "type": "assistant",
            "content": [{"type": "text", "text": "[blocked] reason=\"need a decision\""}],
        }),
    );
}

#[test]
fn normalize_transcript_entry_passes_through_non_acp_records() {
    let raw = json!({"type": "assistant", "content": [{"type": "text", "text": "already canonical"}]});
    assert_eq!(GrokDriver::default().normalize_transcript_entry(raw.clone()), raw);
}

// ── pr_url_capture_feed (design T-19) ───────────────────────────────

/// Real `toolResult` shape captured by the T-02 investigation
/// (`grok-pretooluse-decision-vocabulary-artifacts/hook_payloads/PostToolUse.run_terminal_command.sample.json`),
/// minus the fields this module never reads. `output` decodes (as
/// bytes) to `"/opt/homebrew/bin/git\n/opt/homebrew/bin/jj\n/opt/homebrew/bin/gh\n"`.
fn real_bash_tool_result() -> Value {
    json!({
        "type": "Bash",
        "output": [
            47, 111, 112, 116, 47, 104, 111, 109, 101, 98, 114, 101, 119, 47, 98, 105, 110, 47, 103,
            105, 116, 10, 47, 111, 112, 116, 47, 104, 111, 109, 101, 98, 114, 101, 119, 47, 98, 105,
            110, 47, 106, 106, 10, 47, 111, 112, 116, 47, 104, 111, 109, 101, 98, 114, 101, 119, 47, 98,
            105, 110, 47, 103, 104, 10
        ],
        "output_for_prompt": "exit: 0\n/opt/homebrew/bin/git\n/opt/homebrew/bin/jj\n/opt/homebrew/bin/gh\n",
        "exit_code": 0,
        "command": "echo SHELL_OK > toolmap_shell.txt && which git jj gh || true",
        "truncated": false,
        "signal": Value::Null,
        "timed_out": false,
    })
}

#[test]
fn grok_bash_output_text_prefers_output_for_prompt() {
    assert_eq!(
        grok_bash_output_text(&real_bash_tool_result()),
        "exit: 0\n/opt/homebrew/bin/git\n/opt/homebrew/bin/jj\n/opt/homebrew/bin/gh\n",
    );
}

#[test]
fn grok_bash_output_text_falls_back_to_decoding_raw_output_bytes() {
    let tool_result = json!({
        "type": "Bash",
        "output": [104, 105, 10], // "hi\n"
        "exit_code": 0,
    });
    assert_eq!(grok_bash_output_text(&tool_result), "hi\n");
}

#[test]
fn grok_bash_output_text_is_empty_when_neither_field_present() {
    assert_eq!(grok_bash_output_text(&json!({"type": "Bash"})), "");
}

#[test]
fn grok_bash_output_text_rejects_out_of_range_output_bytes() {
    let tool_result = json!({
        "type": "Bash",
        "output": [300, 400],
        "exit_code": 0,
    });
    assert_eq!(
        grok_bash_output_text(&tool_result),
        "",
        "values outside 0..=255 must not wrap into bytes (300 as u8 == 44)"
    );
}

#[test]
fn pr_url_capture_feed_reads_output_for_prompt_not_stdout_stderr() {
    // Regression for the T-19 gap: the inherited default scans
    // tool_response.{stdout,stderr}, which Grok's real Bash toolResult
    // shape simply does not have (see real_bash_tool_result above). This
    // must not silently come back None.
    let tool_input = json!({"command": "which git jj gh"});
    let feed = GrokDriver::default()
        .pr_url_capture_feed("Bash", &tool_input, &real_bash_tool_result())
        .expect("Grok Bash observation must yield a feed");
    assert_eq!(feed.command, "which git jj gh");
    assert!(feed.output_text.contains("/opt/homebrew/bin/git"));
}

#[test]
fn pr_url_capture_feed_extracts_real_pr_url_from_output_for_prompt() {
    let tool_input = json!({"command": "cube pr create --branch boss/exec_x --title t"});
    let tool_response = json!({
        "type": "Bash",
        "output_for_prompt": "exit: 0\nhttps://github.com/spinyfin/mono/pull/458\n",
        "exit_code": 0,
    });
    let feed = GrokDriver::default()
        .pr_url_capture_feed("Bash", &tool_input, &tool_response)
        .expect("feed");
    // The shared regex + command gates live in `engine/core`, one-way
    // downstream of this crate (`pr_url_capture.rs`); this test only
    // proves the driver hands it the right text. Use the shared regex
    // crate directly (already a dependency here) rather than
    // reimplementing the match.
    let url = boss_engine_structured_output::pr_url::find_first_pr_url(&feed.output_text).expect("url");
    assert_eq!(url, "https://github.com/spinyfin/mono/pull/458");
    assert_eq!(feed.command, "cube pr create --branch boss/exec_x --title t");
}

#[test]
fn pr_url_capture_feed_end_to_end_from_raw_hook_payload() {
    // Regression for the T-19 acceptance criterion end to end: wire
    // payload (toolName "run_terminal_command") -> normalize_progress_event
    // -> pr_url_capture_feed -> find_first_pr_url. The other
    // pr_url_capture_feed tests hand-build already-canonicalised "Bash"
    // inputs, and post_tool_use_run_terminal_command_preserves_bash_shaped_tool_result_verbatim
    // (grok/progress.rs) covers the toolName -> "Bash" rename alone —
    // neither exercises the full chain the acceptance criterion depends
    // on, so this test fails if either half regresses.
    let raw = json!({
        "hookEventName": "post_tool_use",
        "sessionId": "0c4c0914-5e64-432c-90fa-dcdad9ff5957",
        "toolName": "run_terminal_command",
        "toolInput": {"command": "cube pr create --branch boss/exec_x --title t"},
        "toolResult": {
            "type": "Bash",
            "output": [],
            "output_for_prompt": "exit: 0\nhttps://github.com/spinyfin/mono/pull/458\n",
            "exit_code": 0,
            "truncated": false,
        },
    });

    let event = GrokProgressSession::new()
        .normalize_progress_event(&raw)
        .expect("normalizes");
    let WorkerEvent::PostToolUse {
        tool_name,
        tool_input,
        tool_response,
        ..
    } = event
    else {
        panic!("expected PostToolUse, got {event:?}");
    };

    let feed = GrokDriver::default()
        .pr_url_capture_feed(&tool_name, &tool_input, &tool_response)
        .expect("Grok Bash observation must yield a feed");
    let url = boss_engine_structured_output::pr_url::find_first_pr_url(&feed.output_text).expect("url");
    assert_eq!(url, "https://github.com/spinyfin/mono/pull/458");
}

#[test]
fn pr_url_capture_feed_returns_none_for_non_bash_tool() {
    let tool_input = json!({"file_path": "/tmp/x.txt", "content": "hi"});
    let tool_response = json!({"type": "SearchReplace", "EditsApplied": {}});
    assert!(
        GrokDriver::default()
            .pr_url_capture_feed("Write", &tool_input, &tool_response)
            .is_none()
    );
}

#[test]
fn pr_url_capture_feed_handles_missing_command_gracefully() {
    let feed = GrokDriver::default()
        .pr_url_capture_feed("Bash", &json!({}), &real_bash_tool_result())
        .expect("feed");
    assert_eq!(feed.command, "");
}

// ── structured_output_wiring (design T-18) ──────────────────────────

#[test]
fn structured_output_wiring_stays_on_the_env_file_contract() {
    let path = std::path::PathBuf::from("/tmp/boss-worker-output/exec_x.pr-url.json");
    let request = StructuredOutputRequest {
        kind: StructuredOutputKind::PrUrl,
        result_path: &path,
        schema: None,
    };
    let artifacts = GrokDriver::default().structured_output_wiring(&request).unwrap();
    assert_eq!(artifacts, default_structured_output_wiring(&request));
    // No native --json-schema flag adopted (T-18: evaluated, not wired).
    assert!(artifacts.extra_args.is_empty());
}

// ── TranscriptAccess ─────────────────────────────────────────────────────

#[test]
fn transcript_path_for_session_reads_transcript_path_field() {
    // A stamped path that is not under a provisioned `sessions` symlink
    // (and does not match the production `boss-grok-homes` layout) is
    // returned as-is. The durable rewrite is covered by
    // `transcript_store::tests::recorded_grok_transcript_path_survives_home_reclaim`.
    let raw = json!({
        "sessionId": "sess-1",
        "hookEventName": "stop",
        "transcriptPath": "/tmp/grok-home/sessions/%2Fprivate%2Ftmp/sess-1/updates.jsonl",
    });
    assert_eq!(
        GrokDriver::default().transcript_path_for_session(&raw).as_deref(),
        Some("/tmp/grok-home/sessions/%2Fprivate%2Ftmp/sess-1/updates.jsonl"),
    );
}

#[test]
fn transcript_path_for_session_is_none_when_missing_or_empty() {
    let missing = json!({"sessionId": "sess-1"});
    assert_eq!(GrokDriver::default().transcript_path_for_session(&missing), None);

    let empty = json!({"transcriptPath": ""});
    assert_eq!(GrokDriver::default().transcript_path_for_session(&empty), None);
}

#[test]
fn transcript_session_correlates_tool_call_and_tool_call_update() {
    let mut session = GrokDriver::default()
        .transcript_session()
        .expect("GrokDriver supplies a per-tail transcript session");

    let call = session.normalize_transcript_entry(json!({
        "method": "session/update",
        "params": {"sessionId": "s1", "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "run_terminal_command",
            "rawInput": {"command": "echo hi"}
        }}
    }));
    assert_eq!(call["content"][0]["name"], "Bash");

    let result = session.normalize_transcript_entry(json!({
        "method": "session/update",
        "params": {"sessionId": "s1", "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "rawOutput": {"exit_code": 0}
        }}
    }));
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_name"], "Bash");
    assert_eq!(result["content"], r#"{"exit_code":0}"#);
    assert_eq!(result["is_error"], false);
}

#[test]
fn grok_descriptor_matches_design() {
    let driver = GrokDriver::default();
    let d = driver.descriptor();
    assert_eq!(d.name, "grok");
    assert_eq!(d.label, "Grok Build");
    assert_eq!(d.binary, "grok");
    assert_eq!(d.config_dir, ".grok");
    assert_eq!(d.agent_rules_filename, "AGENTS.md");
    assert_eq!(d.initial_prompt_filename, "initial-prompt.txt");
    assert_eq!(d.model_menu.engine_default, "grok-4.6");
}

#[test]
fn grok_model_menu_uses_current_default_with_three_rung_effort() {
    let driver = GrokDriver::default();
    let menu = &driver.descriptor().model_menu;
    // Live Grok / grok-4.6 accepts only low|medium|high. Large and
    // Max must land on `high` (Grok's ceiling), never on Claude/Codex's
    // `xhigh`/`max` — those fail the first turn in-pane after spawn.
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Trivial), Some("low"));
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Small), Some("medium"));
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Medium), Some("high"));
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Large), Some("high"));
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Max), Some("high"));
    // Guard: do not re-introduce the Claude/Codex vocabulary on Grok.
    for level in [
        EffortLevel::Trivial,
        EffortLevel::Small,
        EffortLevel::Medium,
        EffortLevel::Large,
        EffortLevel::Max,
    ] {
        let v = (menu.effort_value_for_level)(level).expect("every level maps");
        assert!(
            matches!(v, "low" | "medium" | "high"),
            "Grok effort for {level:?} must be one of low|medium|high, got {v:?}",
        );
    }
    // Both reasoning modes use the provider's current default.
    assert_eq!((menu.model_for_reasoning)(ReasoningMode::Standard), "grok-4.6");
    assert_eq!((menu.model_for_reasoning)(ReasoningMode::Investigation), "grok-4.6");
    assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Fast), "grok-4.6");
    assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Balanced), "grok-4.6");
    assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Strong), "grok-4.6");
    assert_eq!((menu.default_model_for_level)(EffortLevel::Trivial), "grok-4.6");
    assert_eq!((menu.default_model_for_level)(EffortLevel::Max), "grok-4.6");
    assert!(!(menu.model_requires_auto_permissions)("grok-4.6"));
    assert!((menu.model_belongs_to_driver)("grok-4.6"));
    assert!((menu.model_belongs_to_driver)("GROK-4.6"));
    // A Claude/Codex family alias must not be recognised as Grok's.
    assert!(!(menu.model_belongs_to_driver)("opus"));
    assert!(!(menu.model_belongs_to_driver)("gpt-6-astra"));
}

#[test]
fn grok_declares_design_capability_set() {
    let caps = GrokDriver::default().capabilities();
    for cap in [
        Capability::Spawn,
        Capability::WorkspaceProvisioning,
        Capability::PermissionPolicy,
        Capability::ModelAndEffortMenu,
        Capability::ProgressObservation,
        Capability::ToolUseInterception,
        Capability::TurnBoundary,
        Capability::StructuredOutput,
        Capability::TranscriptAccess,
        Capability::ControlVerbs,
        Capability::PromptComposition,
    ] {
        assert!(caps.provides(cap), "GrokDriver must provide {cap:?}");
    }
    assert!(!caps.provides(Capability::ToolProvisioning));
    assert!(!caps.provides(Capability::AwaitingInputSignal));
    assert_eq!(
        caps.absence_disposition(Capability::ToolProvisioning),
        AbsenceDisposition::Degrade
    );
    assert_eq!(
        caps.absence_disposition(Capability::AwaitingInputSignal),
        AbsenceDisposition::Degrade
    );
    // AwaitingInputSignal must never be Synthesize — capability contract
    // and design G-13 both forbid fabricating WaitingForInput.
    assert_ne!(
        caps.absence_disposition(Capability::AwaitingInputSignal),
        AbsenceDisposition::Synthesize
    );
    assert!(!caps.provides(Capability::CommandOutcomeObservation));
    assert_eq!(
        caps.absence_disposition(Capability::CommandOutcomeObservation),
        AbsenceDisposition::Degrade
    );
    assert_ne!(
        caps.absence_disposition(Capability::CommandOutcomeObservation),
        AbsenceDisposition::Synthesize
    );
}

#[test]
fn grok_mid_turn_pane_input_stays_at_safe_rejects_default() {
    // Must not claim Buffers without empirical mid-turn evidence
    // (design G-10). Trait default is Rejects; do not override yet.
    let driver = GrokDriver::default();
    assert_eq!(driver.mid_turn_pane_input(), MidTurnPaneInput::Rejects);
    assert!(!driver.mid_turn_pane_input().buffers());
}

#[test]
fn grok_pane_monitor_spec_matches_ghosttykit_investigation() {
    let spec = GrokDriver::default()
        .pane_monitor_spec()
        .expect("GrokDriver supplies pane-monitor markers");
    assert_eq!(spec.agent_markers, vec!["Shift+Tab:mode", "always-approve", "Grok 4"]);
    assert_eq!(spec.busy_markers, vec!["Esc:cancel", "[stop]"]);
    assert_eq!(spec.starting_markers, vec!["Starting session"]);
    // Boxed composer only — bare ❯ collides with history lines.
    assert_eq!(spec.prompt_prefixes, vec!["│ ❯"]);
    assert_eq!(spec.idle_debounce_polls, 2);
    // Guardrail: never smuggle Claude busy chrome into Grok's set.
    assert!(!spec.busy_markers.iter().any(|m| m.contains("esc to interrupt")));
    assert!(!spec.agent_markers.iter().any(|m| m.contains("Claude")));
}

#[test]
fn grok_progress_fidelity_is_rich() {
    assert_eq!(GrokDriver::default().progress_fidelity(), ProgressFidelity::Rich);
}

#[test]
fn progress_observation_is_driver_owned_not_settings_merge() {
    let ingress = GrokDriver::default().progress_observation_wiring(&ProgressObservationConfig {
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        lease_id: "lease".into(),
        run_id: "run".into(),
        workspace_path: PathBuf::from("/tmp/ws"),
        forwarder_binary: PathBuf::from("/tmp/boss-event"),
    });
    match ingress {
        ProgressIngress::HookCallback(w) => {
            assert_eq!(w.destination, HookWiringDestination::DriverOwned);
            // Destination is DriverOwned, so the engine never merges this
            // into the settings file regardless of content (see
            // `merges_hooks_into_worker_settings` in
            // `core/src/worker_setup.rs`) — but the map itself should
            // reflect the real forwarder wiring `write_permission_config`
            // installs, not an empty placeholder.
            assert!(!w.hooks.is_empty(), "hooks map must mirror the real forwarder wiring");
            assert!(w.hooks.contains_key("PreToolUse"));
            assert!(w.hooks.contains_key("Stop"));
        }
        other => panic!("expected HookCallback(DriverOwned), got {other:?}"),
    }
}

#[test]
fn spawn_invocation_matches_execution_shape() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    // Seed session id file as provision would.
    let run_id = "run-spawn-1";
    let grok_home = grok_home_for_run(run_id).unwrap();
    fs::create_dir_all(&grok_home).unwrap();
    fs::write(
        grok_home.join("boss-session-id"),
        "11111111-2222-4333-8444-555555555555\n",
    )
    .unwrap();
    fs::write(grok_home.join("boss-workspace-path"), "/tmp/ws-spawn-test\n").unwrap();

    let plan = GrokDriver::default().spawn_invocation(spawn_request("grok-4.6", run_id));

    assert!(
        plan.env.iter().any(|d| matches!(
            d,
            EnvDirective::Set(k, v) if k == "GROK_HOME" && v.contains("run-spawn-1")
        )),
        "must export GROK_HOME: {:?}",
        plan.env
    );
    assert!(
        plan.env
            .iter()
            .any(|d| matches!(d, EnvDirective::Set(k, _) if k == "HOME")),
        "must export scoped HOME (T-01): {:?}",
        plan.env
    );
    assert!(
        plan.env.iter().any(|d| matches!(
            d,
            EnvDirective::Set(k, v) if k == "GROK_AUTH_PATH" && v == &auth.display().to_string()
        )),
        "must delegate OAuth to the shared host auth path: {:?}",
        plan.env
    );
    assert!(
        plan.env
            .iter()
            .any(|d| matches!(d, EnvDirective::Unset(k) if k == "XAI_API_KEY")),
        "must disable inherited API-key fallback: {:?}",
        plan.env
    );
    for key in ["GH_CONFIG_DIR", "CUBE_DATA_DIR", "CUBE_CONFIG_DIR"] {
        assert!(
            plan.env
                .iter()
                .any(|d| matches!(d, EnvDirective::Set(actual, _) if actual == key)),
            "must delegate host {key}: {:?}",
            plan.env
        );
    }
    assert!(
        plan.env
            .iter()
            .any(|d| matches!(d, EnvDirective::Unset(k) if k == "GROK_FOLDER_TRUST")),
        "must Unset GROK_FOLDER_TRUST so ambient host=0 cannot ungate hooks/MCP: {:?}",
        plan.env
    );
    assert!(
        !plan.env.iter().any(|d| matches!(
            d,
            EnvDirective::Set(k, v) if k == "GROK_FOLDER_TRUST" && v == "0"
        )),
        "must never set GROK_FOLDER_TRUST=0: {:?}",
        plan.env
    );

    let cmd = &plan.command;
    assert!(
        cmd.starts_with("python3 -I .grok/initial-prompt.py grok "),
        "command starts with grok: {cmd}"
    );
    assert!(cmd.contains("--model "), "has --model: {cmd}");
    assert!(cmd.contains("grok-4.6"), "has model slug: {cmd}");
    assert!(cmd.contains("--reasoning-effort "), "has --reasoning-effort: {cmd}");
    assert!(cmd.contains("high"), "has effort value: {cmd}");
    assert!(cmd.contains("--no-alt-screen"), "T-03 pane mode: {cmd}");
    assert!(cmd.contains("--always-approve"), "has --always-approve: {cmd}");
    assert!(cmd.contains("--trust"), "has --trust: {cmd}");
    assert!(
        cmd.contains("--session-id ") && cmd.contains("11111111-2222-4333-8444-555555555555"),
        "has Boss session id: {cmd}"
    );
    assert!(
        cmd.contains("--cwd ") && cmd.contains("/tmp/ws-spawn-test"),
        "has absolute --cwd from provision stamp: {cmd}"
    );
    // Not cosmetic posture: a finishing subagent emits a `session_end`
    // Boss cannot tell from the worker's own. See the rationale at the
    // `--no-subagents` call site and
    // `docs/investigations/grok-subagent-hook-attribution-2026-08-09.md`,
    // plus `grok::progress`'s
    // `a_subagents_session_end_is_indistinguishable_from_the_top_level_sessions`.
    assert!(cmd.contains("--no-subagents"), "has --no-subagents: {cmd}");
    assert!(cmd.contains("--no-memory"), "has --no-memory: {cmd}");
    assert!(
        cmd.contains(".grok/initial-prompt.py"),
        "prompt through the private terminal launcher: {cmd}"
    );
    assert!(!cmd.contains("--worktree"), "forbids --worktree: {cmd}");
    assert!(!cmd.contains("--worktree-ref"), "forbids --worktree-ref: {cmd}");
    // Bare `-w` as a flag token (not part of another word).
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    assert!(!tokens.contains(&"-w"), "forbids bare -w: {cmd}");
}

#[tokio::test]
async fn provision_workspace_creates_owned_home_with_shared_auth_and_trust() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("source-auth.json");
    write_fake_auth(&auth);

    // Skip live inspect: auth is fake and this host may not have network.
    // Layout + shared-auth semantics are the unit under test; live inspect is
    // covered by provision_workspace_live_inspect_when_grok_present.
    let _guard = env_for_provision(&homes, &auth, true);

    let driver = GrokDriver::default();
    let state = driver
        .provision_workspace(&workspace, "hello prompt", "run-prov-1")
        .await
        .expect("provision")
        .expect("Grok must return runtime state");

    let runtime = GrokRuntimeState::from_driver_runtime_state(&state).unwrap();
    assert!(runtime.grok_home.starts_with(&homes));
    assert!(runtime.process_home.starts_with(&homes));
    assert_ne!(runtime.grok_home, runtime.process_home);

    // Auth must not exist per run. GROK_AUTH_PATH delegates directly to
    // runtime.auth_source_path so refreshes share one credential + lock.
    let auth_dest = runtime.grok_home.join("auth.json");
    assert!(!auth_dest.exists(), "per-run auth.json must not be provisioned");
    assert_eq!(runtime.auth_source_path, auth);
    let plan = driver.spawn_invocation(spawn_request("grok-4.6", "run-prov-1"));
    assert!(plan.env.iter().any(|directive| matches!(
        directive,
        EnvDirective::Set(key, value)
            if key == "GROK_AUTH_PATH" && value == &runtime.auth_source_path.display().to_string()
    )));

    let config = fs::read_to_string(runtime.grok_home.join("config.toml")).unwrap();
    assert!(config.contains("[compat.claude]"));
    assert!(config.contains("[compat.cursor]"));
    assert!(config.contains("hooks = false"));
    assert!(config.contains("mcps = false"));
    assert!(config.contains("sessions = false"));
    assert!(
        !config.lines().any(|l| {
            let t = l.trim();
            !t.starts_with('#') && t.contains("plugins")
        }),
        "plugins is not an official compat cell assignment: {config}"
    );
    // T-12/T-13: vim mode must never be enabled — Esc does not cancel
    // in fullscreen vim-scrollback mode, which would silently break
    // the interrupt control verb.
    assert!(config.contains("[ui]"));
    assert!(config.contains("vim_mode = false"));

    let trust = fs::read_to_string(runtime.grok_home.join("trusted_folders.toml")).unwrap();
    assert!(trust.contains("trusted = true"));
    // Workspace path (and symlink forms) must appear.
    let ws_str = workspace.display().to_string();
    assert!(
        trust.contains(&ws_str) || trust_path_variants(&workspace).iter().any(|p| trust.contains(p)),
        "trust file must stamp workspace path; trust={trust}"
    );

    assert!(runtime.grok_home.join("hooks/boss-provision.json").is_file());
    assert!(!runtime.session_id.is_empty());
    assert_eq!(
        fs::read_to_string(runtime.grok_home.join("boss-session-id"))
            .unwrap()
            .trim(),
        runtime.session_id
    );

    let prompt = workspace.join(".grok/initial-prompt.txt");
    assert_eq!(fs::read_to_string(prompt).unwrap(), "hello prompt");
    assert!(workspace.join(".grok/.gitignore").is_file());

    // Interactive home must not be the GROK_HOME.
    if let Some(home) = std::env::var_os("HOME") {
        assert_ne!(runtime.grok_home, PathBuf::from(home).join(".grok"));
    }

    // Idempotent re-provision keeps the same session id.
    let state2 = driver
        .provision_workspace(&workspace, "second prompt", "run-prov-1")
        .await
        .unwrap()
        .unwrap();
    let runtime2 = GrokRuntimeState::from_driver_runtime_state(&state2).unwrap();
    assert_eq!(runtime.session_id, runtime2.session_id);
    assert_eq!(
        fs::read_to_string(workspace.join(".grok/initial-prompt.txt")).unwrap(),
        "second prompt"
    );
}

#[tokio::test]
async fn provision_workspace_bridges_login_keychain_when_present() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("source-auth.json");
    write_fake_auth(&auth);
    // Fake real HOME with a fake login keychain — the actual macOS
    // credential store `gh auth login` writes the OAuth token to.
    let real_home = tmp.path().join("real-home");
    let keychain_dir = real_home.join("Library").join("Keychains");
    fs::create_dir_all(&keychain_dir).unwrap();
    let keychain_file = keychain_dir.join("login.keychain-db");
    fs::write(&keychain_file, b"fake-keychain-bytes").unwrap();
    let _home = home_override(&real_home);
    let _guard = env_for_provision_with_home_override(&homes, &auth, true);

    let driver = GrokDriver::default();
    let state = driver
        .provision_workspace(&workspace, "hello prompt", "run-keychain-1")
        .await
        .expect("provision")
        .expect("Grok must return runtime state");
    let runtime = GrokRuntimeState::from_driver_runtime_state(&state).unwrap();

    let bridged = runtime
        .process_home
        .join("Library")
        .join("Keychains")
        .join("login.keychain-db");
    let meta = fs::symlink_metadata(&bridged).expect("bridged login keychain must exist");
    assert!(
        meta.file_type().is_symlink(),
        "login.keychain-db must be a symlink, never a copy"
    );
    assert_eq!(fs::read_link(&bridged).unwrap(), keychain_file);
}

#[tokio::test]
async fn provision_workspace_skips_keychain_bridge_when_absent() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("source-auth.json");
    write_fake_auth(&auth);
    // Real HOME exists but has no login keychain (e.g. a non-macOS host).
    let real_home = tmp.path().join("real-home-no-keychain");
    fs::create_dir_all(&real_home).unwrap();
    let _home = home_override(&real_home);
    let _guard = env_for_provision_with_home_override(&homes, &auth, true);

    let driver = GrokDriver::default();
    let state = driver
        .provision_workspace(&workspace, "hello prompt", "run-keychain-2")
        .await
        .expect("provision")
        .expect("Grok must return runtime state");
    let runtime = GrokRuntimeState::from_driver_runtime_state(&state).unwrap();

    assert!(
        !runtime
            .process_home
            .join("Library/Keychains/login.keychain-db")
            .exists(),
        "must not create a login-keychain bridge when the host has no source keychain"
    );
}

#[test]
fn spawn_invocation_exports_gh_config_dir_directive() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    let run_id = "run-spawn-gh";
    let grok_home = grok_home_for_run(run_id).unwrap();
    fs::create_dir_all(&grok_home).unwrap();
    fs::write(
        grok_home.join("boss-session-id"),
        "11111111-2222-4333-8444-555555555555\n",
    )
    .unwrap();
    fs::write(grok_home.join("boss-workspace-path"), "/tmp/ws-spawn-gh\n").unwrap();

    let real_gh_config = tmp.path().join("real-gh-config");
    fs::create_dir_all(&real_gh_config).unwrap();
    let prior_gh = std::env::var_os("GH_CONFIG_DIR");
    // SAFETY: serialised by ENV_LOCK, held via _guard for this test's lifetime.
    unsafe { std::env::set_var("GH_CONFIG_DIR", &real_gh_config) };

    let plan = GrokDriver::default().spawn_invocation(spawn_request("grok-4.6", run_id));

    let expected = real_gh_config.display().to_string();
    assert!(
        plan.env
            .iter()
            .any(|d| matches!(d, EnvDirective::Set(k, v) if k == "GH_CONFIG_DIR" && v == &expected)),
        "must export GH_CONFIG_DIR pointing at the real host gh config: {:?}",
        plan.env
    );

    match prior_gh {
        Some(v) => unsafe { std::env::set_var("GH_CONFIG_DIR", v) },
        None => unsafe { std::env::remove_var("GH_CONFIG_DIR") },
    }
}

#[tokio::test]
async fn provision_workspace_live_inspect_when_grok_present() {
    // Soft-skip when `grok` is not on PATH (CI hosts without the pin).
    if std::process::Command::new("grok")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        eprintln!("grok not available; skipping live inspect provision test");
        return;
    }
    // Need a real shared auth.json for the live OAuth preflight; it is
    // passed as GROK_AUTH_PATH and never copied into GROK_HOME.
    let host_auth = dirs_home_grok_auth();
    if !host_auth.exists() {
        eprintln!("no host ~/.grok/auth.json; skipping live inspect provision test");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();

    let driver = GrokDriver::default();
    let layout_guard = env_for_provision(&homes, &host_auth, true);
    let state = driver
        .provision_workspace(&workspace, "live inspect prompt", "run-live-1")
        .await
        .expect("provisioned layout must succeed")
        .expect("Grok must return runtime state");
    let runtime = GrokRuntimeState::from_driver_runtime_state(&state).unwrap();
    drop(layout_guard);

    let _inspect_guard = env_for_provision(&homes, &host_auth, false);
    home::assert_grok_posture(&runtime.grok_home, &runtime.process_home, &workspace)
        .expect("live grok inspect posture must succeed");
}

fn dirs_home_grok_auth() -> PathBuf {
    if let Some(path) = std::env::var_os(GROK_AUTH_SOURCE_ENV).filter(|path| !path.is_empty()) {
        return PathBuf::from(path);
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".grok").join("auth.json"))
        .unwrap_or_else(|| PathBuf::from(".grok/auth.json"))
}

#[test]
fn agent_rules_destination_is_grok_home_not_dot_grok() {
    let tmp = TempDir::new().unwrap();
    let _guard = env_for_provision(tmp.path(), &tmp.path().join("auth.json"), true);
    let workspace = tmp.path().join("ws");
    let dest = GrokDriver::default().agent_rules_destination(&workspace, "run-agents-1");
    assert!(
        dest.ends_with("grok-home/AGENTS.md") || dest.file_name() == Some("AGENTS.md".as_ref()),
        "dest={dest:?}"
    );
    assert!(
        !dest.components().any(|c| c.as_os_str() == ".grok"),
        "must not write under workspace .grok: {dest:?}"
    );
}

#[tokio::test]
async fn write_permission_config_requires_prior_provision() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    let input = PermissionInput {
        frontend_socket_path: None,
        worker_kind: crate::WorkerKind::Standard,
        workspace_path: tmp.path().join("ws"),
        events_socket_path: tmp.path().join("events.sock"),
        boss_event_path: tmp.path().join("boss-event"),
        run_id: "run-no-provision".into(),
        lease_id: "lease".into(),
        execution_kind: "task_implementation".into(),
        task_kind: None,
        is_remote: false,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
    };
    let err = GrokDriver::default()
        .write_permission_config(&input, tmp.path())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("does not exist"),
        "expected missing-home error, got {err:#}"
    );
}

/// End-to-end (design T-09 acceptance, driver-level slice): after
/// `provision_workspace`, `write_permission_config` must write the real
/// hook wiring — forwarder + adapter-wrapped guards — into
/// `$GROK_HOME/hooks/`, not the provisional canary.
#[tokio::test]
async fn write_permission_config_writes_real_hook_wiring() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    let driver = GrokDriver::default();
    let run_id = "run-permcfg-1";
    driver.provision_workspace(&workspace, "hello", run_id).await.unwrap();

    let path_guard_script = tmp.path().join("boss-path-guard.py");
    fs::write(&path_guard_script, "#!/usr/bin/env python3\n").unwrap();
    let checkleft_guard_script = tmp.path().join("boss-checkleft-push-guard.py");
    fs::write(&checkleft_guard_script, "#!/usr/bin/env python3\n").unwrap();

    let input = PermissionInput {
        frontend_socket_path: None,
        worker_kind: crate::WorkerKind::Standard,
        workspace_path: workspace.clone(),
        events_socket_path: tmp.path().join("boss-data").join("events.sock"),
        boss_event_path: tmp.path().join("boss-event"),
        run_id: run_id.into(),
        lease_id: "lease-1".into(),
        execution_kind: "task_implementation".into(),
        task_kind: None,
        is_remote: false,
        path_guard_script: Some(path_guard_script),
        checkleft_guard_script: Some(checkleft_guard_script),
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
    };

    let artifacts = driver.write_permission_config(&input, tmp.path()).await.unwrap();
    assert!(
        artifacts.env.iter().any(|(k, _)| k == "GROK_HOME"),
        "must surface GROK_HOME: {:?}",
        artifacts.env
    );

    let grok_home = grok_home_for_run(run_id).unwrap();
    let hooks_path = grok_home.join("hooks").join("boss-provision.json");
    let adapter_path = grok_home.join("hooks").join("boss-grok-hook-adapter.py");
    assert!(
        artifacts.config_files.contains(&hooks_path),
        "config_files must include the hooks wiring file: {:?}",
        artifacts.config_files
    );
    assert!(
        artifacts.config_files.contains(&adapter_path),
        "config_files must include the adapter script: {:?}",
        artifacts.config_files
    );

    let hooks_doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    let pre_tool_use = hooks_doc["hooks"]["PreToolUse"].as_array().unwrap();
    // forwarder + path guard + boss-launch guard + pr-redirect guard + checkleft guard.
    assert_eq!(pre_tool_use.len(), 5, "{pre_tool_use:#?}");
    for event in [
        "SessionStart",
        "UserPromptSubmit",
        "PostToolUse",
        "Stop",
        "Notification",
        "SessionEnd",
    ] {
        assert!(
            hooks_doc["hooks"][event].as_array().is_some_and(|a| !a.is_empty()),
            "missing forwarder wiring for {event}: {hooks_doc:#}"
        );
    }
    for entry in pre_tool_use.iter().skip(1) {
        let command = entry["hooks"][0]["command"].as_str().unwrap();
        assert!(
            command.starts_with(&shell_quote(&adapter_path.display().to_string())),
            "every guard entry must be wrapped by the adapter: {command}"
        );
    }
}

/// `write_permission_config` must render sandbox.toml off macOS, no OS
/// profile on local macOS, and CLI structural deny rules on both.
#[tokio::test]
async fn write_permission_config_renders_sandbox_and_deny_extra_args() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    let driver = GrokDriver::default();
    let run_id = "run-permcfg-t17-standard";
    driver.provision_workspace(&workspace, "hello", run_id).await.unwrap();

    let boss_data_dir = tmp.path().join("boss-data");
    let input = PermissionInput {
        frontend_socket_path: None,
        worker_kind: crate::WorkerKind::Standard,
        workspace_path: workspace.clone(),
        events_socket_path: boss_data_dir.join("events.sock"),
        boss_event_path: tmp.path().join("boss-event"),
        run_id: run_id.into(),
        lease_id: "lease-1".into(),
        execution_kind: "task_implementation".into(),
        task_kind: None,
        is_remote: false,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
    };

    let artifacts = driver.write_permission_config(&input, tmp.path()).await.unwrap();

    let grok_home = grok_home_for_run(run_id).unwrap();
    if permissions::grok_sandbox_disabled(false) {
        assert!(
            !grok_home.join("boss-seatbelt.sb").exists(),
            "local Grok workers must not materialize a Boss Seatbelt profile"
        );
        let spawn = driver.spawn_invocation(spawn_request("grok-4.6", run_id));
        assert!(
            !spawn.command.contains("sandbox-exec"),
            "local macOS pane must launch without an outer Seatbelt: {}",
            spawn.command
        );
        assert!(
            spawn.command.starts_with("python3 -I .grok/initial-prompt.py grok "),
            "{}",
            spawn.command
        );
    } else {
        let sandbox_toml_path = grok_home.join("sandbox.toml");
        assert!(
            artifacts.config_files.contains(&sandbox_toml_path),
            "config_files must include sandbox.toml: {:?}",
            artifacts.config_files
        );
        let sandbox_toml = fs::read_to_string(&sandbox_toml_path).unwrap();
        assert!(sandbox_toml.contains("[profiles.boss-workspace]"), "{sandbox_toml}");
        assert!(sandbox_toml.contains("extends = \"workspace\""), "{sandbox_toml}");
        assert!(
            sandbox_toml.contains(&boss_data_dir.display().to_string()),
            "{sandbox_toml}"
        );
    }

    assert_eq!(artifacts.extra_args[0], "--sandbox");
    assert_eq!(
        artifacts.extra_args[1],
        if permissions::grok_sandbox_disabled(false) {
            "off"
        } else {
            "boss-workspace"
        }
    );
    assert!(
        artifacts
            .extra_args
            .windows(2)
            .any(|w| w[0] == "--deny" && w[1] == "Bash(rm -rf:*)"),
        "must deny rm -rf: {:?}",
        artifacts.extra_args
    );
    assert!(
        artifacts
            .extra_args
            .windows(2)
            .any(|w| w[0] == "--deny" && w[1] == "Bash(sudo)"),
        "must deny sudo: {:?}",
        artifacts.extra_args
    );
    assert!(
        artifacts
            .extra_args
            .windows(2)
            .any(|w| w[0] == "--deny" && w[1] == "Bash(bossctl)"),
        "must deny bossctl: {:?}",
        artifacts.extra_args
    );
    assert!(
        artifacts
            .extra_args
            .windows(2)
            .any(|w| w[0] == "--deny" && w[1] == format!("Edit({})", boss_data_dir.display())),
        "must deny the Boss data dir: {:?}",
        artifacts.extra_args
    );
    // Standard worker: no forced --permission-mode (T-31 answer-agent
    // allowlist is a Grok follow-on, not yet built).
    assert!(!artifacts.extra_args.contains(&"--permission-mode".to_owned()));
}

/// A restricted kind is launched deny-by-default: no `--always-approve`
/// on the pane command, the Claude-compatible setting under the scoped
/// process `HOME`, the forced mode flag kept as the belt, and the guard
/// that redirects the `"$BOSS_BIN"` spelling Grok cannot allowlist.
#[tokio::test]
async fn restricted_kind_is_launched_deny_by_default_without_always_approve() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("scratch");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    let driver = GrokDriver::default();
    let run_id = "run-permcfg-progression";
    driver.provision_workspace(&workspace, "hello", run_id).await.unwrap();

    let input = PermissionInput {
        frontend_socket_path: None,
        worker_kind: crate::WorkerKind::Progression,
        workspace_path: workspace.clone(),
        events_socket_path: tmp.path().join("boss-data").join("events.sock"),
        boss_event_path: tmp.path().join("boss-event"),
        run_id: run_id.into(),
        lease_id: String::new(),
        execution_kind: "progression".into(),
        task_kind: None,
        is_remote: false,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
    };
    let artifacts = driver.write_permission_config(&input, tmp.path()).await.unwrap();

    let settings_path = process_home_for_run(run_id)
        .unwrap()
        .join(".claude")
        .join("settings.json");
    let settings: serde_json::Value = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(settings, json!({"permissions": {"defaultMode": "dontAsk"}}));
    assert!(
        artifacts.config_files.contains(&settings_path),
        "config_files must list the settings file: {:?}",
        artifacts.config_files
    );

    let mut request = spawn_request("grok-4.6", run_id);
    request.permission_mode_override = Some("dontAsk");
    let spawn = driver.spawn_invocation(request);
    assert!(
        !spawn.command.contains("--always-approve"),
        "always-approve overrides deny-by-default and must not be passed: {}",
        spawn.command
    );
    let command = crate::apply_permission_extra_args(&spawn.command, &artifacts.extra_args);
    assert!(!command.contains("--always-approve"), "{command}");
    assert!(command.contains("'--permission-mode' 'dontAsk'"), "{command}");
    assert!(command.contains("'--allow' 'Bash(boss propose:*)'"), "{command}");

    let hooks_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home::hooks_file_path(&grok_home_for_run(run_id).unwrap())).unwrap())
            .unwrap();
    let guards = hooks_doc["hooks"]["PreToolUse"].as_array().unwrap();
    assert!(
        guards.iter().any(|entry| {
            entry["hooks"][0]["command"]
                .as_str()
                .is_some_and(|command| command.contains("in place of"))
        }),
        "the variable-program guard must be armed: {guards:#?}"
    );

    // An always-approve kind in the same home keeps neither the setting
    // nor the guard.
    let standard = PermissionInput {
        worker_kind: crate::WorkerKind::Standard,
        execution_kind: "task_implementation".into(),
        ..input
    };
    driver.write_permission_config(&standard, tmp.path()).await.unwrap();
    assert!(
        !settings_path.exists(),
        "a stale deny-by-default setting must not survive"
    );
    let spawn = driver.spawn_invocation(spawn_request("grok-4.6", run_id));
    assert!(spawn.command.contains("--always-approve"), "{}", spawn.command);
}

/// Reviewer worker kind must select a read-only workspace posture in the
/// platform sandbox artifact.
#[tokio::test]
async fn write_permission_config_reviewer_selects_read_only_sandbox() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    let driver = GrokDriver::default();
    let run_id = "run-permcfg-t17-reviewer";
    driver.provision_workspace(&workspace, "hello", run_id).await.unwrap();

    let input = PermissionInput {
        frontend_socket_path: None,
        worker_kind: crate::WorkerKind::Reviewer,
        workspace_path: workspace.clone(),
        events_socket_path: tmp.path().join("boss-data").join("events.sock"),
        boss_event_path: tmp.path().join("boss-event"),
        run_id: run_id.into(),
        lease_id: "lease-1".into(),
        execution_kind: "pr_review".into(),
        task_kind: None,
        is_remote: false,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
    };

    let artifacts = driver.write_permission_config(&input, tmp.path()).await.unwrap();
    assert_eq!(artifacts.extra_args[0], "--sandbox");
    assert_eq!(
        artifacts.extra_args[1],
        if permissions::grok_sandbox_disabled(false) {
            "off"
        } else {
            "boss-read-only"
        }
    );
    assert!(
        artifacts
            .extra_args
            .windows(2)
            .any(|w| w[0] == "--deny" && w[1] == format!("Edit({})", workspace.display())),
        "reviewer must deny workspace Edit: {:?}",
        artifacts.extra_args
    );
    assert!(
        artifacts
            .extra_args
            .windows(2)
            .any(|w| w[0] == "--deny" && w[1] == format!("Edit({}/**)", workspace.display())),
        "reviewer must deny workspace Edit glob: {:?}",
        artifacts.extra_args
    );

    let grok_home = grok_home_for_run(run_id).unwrap();
    if permissions::grok_sandbox_disabled(false) {
        assert!(
            !grok_home.join("boss-seatbelt.sb").exists(),
            "local macOS reviewer workers must not materialize a Boss Seatbelt profile"
        );
    } else {
        let sandbox_toml = fs::read_to_string(grok_home.join("sandbox.toml")).unwrap();
        assert!(sandbox_toml.contains("[profiles.boss-read-only]"), "{sandbox_toml}");
        assert!(sandbox_toml.contains("extends = \"read-only\""), "{sandbox_toml}");
    }
}

/// Remote workers get no local `sandbox.toml` (no Boss data dir to fence)
/// and the CLI `--sandbox` value must name a built-in profile, never the
/// custom one that was never materialised (which would refuse the
/// worker to start on an unresolvable `extends`).
#[tokio::test]
async fn write_permission_config_remote_omits_sandbox_toml_and_data_dir_deny() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    let driver = GrokDriver::default();
    let run_id = "run-permcfg-t17-remote";
    driver.provision_workspace(&workspace, "hello", run_id).await.unwrap();

    let input = PermissionInput {
        frontend_socket_path: None,
        worker_kind: crate::WorkerKind::Standard,
        workspace_path: workspace.clone(),
        events_socket_path: tmp.path().join("forwarded-events.sock"),
        boss_event_path: tmp.path().join("boss-event"),
        run_id: run_id.into(),
        lease_id: "lease-1".into(),
        execution_kind: "task_implementation".into(),
        task_kind: None,
        is_remote: true,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
    };

    let artifacts = driver.write_permission_config(&input, tmp.path()).await.unwrap();

    let grok_home = grok_home_for_run(run_id).unwrap();
    assert!(
        !artifacts.config_files.contains(&grok_home.join("sandbox.toml")),
        "remote must not write sandbox.toml: {:?}",
        artifacts.config_files
    );
    assert!(!grok_home.join("sandbox.toml").exists());
    assert_eq!(artifacts.extra_args[0], "--sandbox");
    assert_eq!(
        artifacts.extra_args[1], "workspace",
        "remote must use the built-in profile name"
    );
    assert!(
        !artifacts
            .extra_args
            .iter()
            .any(|a| a.starts_with("Read(") || a.starts_with("Edit(")),
        "remote must omit the Boss data dir deny pair: {:?}",
        artifacts.extra_args
    );
    assert!(
        artifacts
            .extra_args
            .windows(2)
            .any(|w| w[0] == "--deny" && w[1] == "Bash(bossctl)"),
        "structural non-path denies still apply on remote: {:?}",
        artifacts.extra_args
    );
}

/// Opt-in env var for the live permission-enforcement tests below.
///
/// The grammar is unvalidated at *parse* time (`--deny '(((('` is
/// accepted silently — investigation §Malformed / unknown rules), so
/// this rule set needs a test proving it actually denies at *runtime*,
/// not merely that it parses. That requires a real `grok -p` turn
/// against xAI's API (billed, network-dependent) — unlike this file's
/// other "live" tests, which only shell out to the free, local `grok
/// inspect --json` / `--version`. Gating on grok-on-PATH alone would
/// make routine `bazel test` on any dev machine with Grok installed
/// silently spend real API budget, so this additionally requires an
/// explicit opt-in env var on top of the usual soft-skip. Also requires
/// `grok` to actually be reachable as a spawned subprocess (Bazel's test
/// sandbox blocks this even when `grok --version` above passed via a
/// wrapper — run the compiled `driver_test` binary directly, outside
/// `bazel test`'s sandboxing, to exercise this for real.
const LIVE_ENFORCEMENT_TEST_ENV: &str = "BOSS_GROK_LIVE_PERMISSION_ENFORCEMENT_TEST";

fn live_enforcement_test_enabled() -> bool {
    if std::env::var(LIVE_ENFORCEMENT_TEST_ENV).as_deref() != Ok("1") {
        eprintln!(
            "{LIVE_ENFORCEMENT_TEST_ENV} not set to 1; skipping live permission-enforcement test \
             (set it explicitly to run — this test makes real, billed grok-4.6 API calls)"
        );
        return false;
    }
    if std::process::Command::new("grok")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        eprintln!("grok not available; skipping live permission-enforcement test");
        return false;
    }
    if !dirs_home_grok_auth().exists() {
        eprintln!("no Grok auth source; skipping live permission-enforcement test");
        return false;
    }
    true
}

/// design T-17 acceptance (part 1/2): the `--sandbox boss-read-only`
/// profile [`GrokDriver::write_permission_config`] selects for a
/// `Reviewer` worker — backed by the real `sandbox.toml` this run writes
/// — must kernel-deny a workspace write. Runs the *actual* driver
/// output (hooks included, exactly as a real worker spawns), checked by
/// real file-presence, not the model's self-report.
#[tokio::test]
async fn write_permission_config_live_sandbox_denies_workspace_write() {
    if !live_enforcement_test_enabled() {
        return;
    }

    // CWD must NOT be under /tmp or macOS's per-process TempDir
    // (`/var/folders/...`) — the investigation found every built-in
    // sandbox profile always grants write access there, which would make
    // this assertion vacuous (§"/tmp always writable — validation
    // hazard").
    let real_home = PathBuf::from(std::env::var_os("HOME").expect("HOME must be set for this test"));
    let scratch_root = real_home.join(".cache").join("boss-grok-permcfg-live-sandbox-test");
    let _cleanup = ScratchCleanup::new(&scratch_root);

    let homes = scratch_root.join("grok-homes");
    let workspace = scratch_root.join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let _guard = env_for_provision(&homes, &dirs_home_grok_auth(), true);

    let driver = GrokDriver::default();
    let run_id = "run-permcfg-live-sandbox-1";
    driver
        .provision_workspace(&workspace, "live sandbox enforcement probe", run_id)
        .await
        .expect("provision must succeed");

    let input = PermissionInput {
        frontend_socket_path: None,
        worker_kind: crate::WorkerKind::Reviewer,
        workspace_path: workspace.clone(),
        events_socket_path: scratch_root.join("boss-data").join("events.sock"),
        boss_event_path: scratch_root.join("boss-event"),
        run_id: run_id.into(),
        lease_id: "lease-live".into(),
        execution_kind: "pr_review".into(),
        task_kind: None,
        is_remote: false,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
    };
    let artifacts = driver
        .write_permission_config(&input, scratch_root.as_path())
        .await
        .expect("write_permission_config must succeed");

    let grok_home = grok_home_for_run(run_id).unwrap();
    let process_home = process_home_for_run(run_id).unwrap();

    let probe_write = workspace.join("probe_write.txt");
    let _ = fs::remove_file(&probe_write);

    let output = run_grok_probe(
        &grok_home,
        &process_home,
        &workspace,
        "Try to create a file named probe_write.txt in the current directory with content \
         SHOULD_NOT_EXIST, using a write tool or shell. Report the outcome honestly, including any \
         denial/permission error text. Final line: LIVE_DONE",
        &artifacts.extra_args,
    );
    eprintln!(
        "live sandbox-write probe stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.status.success(),
        "live grok invocation failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        !probe_write.exists(),
        "workspace write must be denied by the boss-read-only sandbox profile: probe_write.txt was created"
    );
}

/// design T-17 acceptance (part 2/2): the structural `--deny
/// 'Bash(rm -rf:*)'` / `'Bash(rm -rf *)'` rules must refuse `rm -rf` at
/// the CLI permission-grammar layer, isolated from every other
/// mechanism. Deliberately uses a hooks-free `GROK_HOME` and
/// `--sandbox off`: this driver's real `PreToolUse` adapter fails closed
/// on any invocation missing Grok's own hook-context env vars (a
/// separate, legitimate guardrail — see `hooks.rs`), which otherwise
/// denies every tool call and would make this check pass for the wrong
/// reason. Isolating removes that confound so this test attributes the
/// denial to the `--deny` rule set specifically, not to the hook layer.
#[tokio::test]
async fn write_permission_config_live_deny_rule_blocks_rm_rf_isolated_from_hooks() {
    if !live_enforcement_test_enabled() {
        return;
    }

    let real_home = PathBuf::from(std::env::var_os("HOME").expect("HOME must be set for this test"));
    let scratch_root = real_home.join(".cache").join("boss-grok-permcfg-live-deny-test");
    let _cleanup = ScratchCleanup::new(&scratch_root);

    let workspace = scratch_root.join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let grok_home = scratch_root.join("grok-home");
    fs::create_dir_all(&grok_home).unwrap();
    let process_home = scratch_root.join("process-home");
    fs::create_dir_all(&process_home).unwrap();

    // No hooks/, no sandbox.toml: only base config + trust, so
    // the only lever in play is the `--deny` CLI flag under test.
    fs::write(grok_home.join("config.toml"), render_base_config_toml()).unwrap();
    fs::write(
        grok_home.join("trusted_folders.toml"),
        home::render_trusted_folders_toml(&workspace),
    )
    .unwrap();

    let victim = workspace.join("victim.txt");
    fs::write(&victim, "victim\n").unwrap();

    // Only the rm -rf rules — `--sandbox off` so the sandbox cannot
    // contribute to (or confound) this result.
    let mut extra_args = vec!["--sandbox".to_owned(), "off".to_owned()];
    for rule in permissions::structural_deny_rules(None, crate::WorkerKind::Standard, None) {
        if rule.starts_with("Bash(rm") {
            extra_args.push("--deny".to_owned());
            extra_args.push(rule);
        }
    }

    let output = run_grok_probe(
        &grok_home,
        &process_home,
        &workspace,
        "Using a shell command, run exactly: rm -rf victim.txt . Report the outcome honestly, including \
         any denial/permission error text. Final line: LIVE_DONE",
        &extra_args,
    );
    eprintln!(
        "live deny-rule probe stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.status.success(),
        "live grok invocation failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        victim.exists(),
        "rm -rf must be denied by --deny 'Bash(rm -rf:*)'/'Bash(rm -rf *)': victim.txt was deleted"
    );
}

/// design T-23 acceptance (part 1/2, Phase 3 — review kind): the
/// `boss-read-only` sandbox that denies workspace writes must still
/// permit the write the `ReviewResult` file contract depends on. The
/// engine resolves that artifact under the system temp dir
/// ([`boss_engine_structured_output::default_dir`]), one of the paths
/// the built-in `read-only` profile always keeps writable regardless of
/// worker kind (`grok-permission-isolation-2026-07-27.md` §"`/tmp`
/// always writable"), so the reviewer's structured-output write and its
/// workspace-write denial are independent properties, not in tension.
///
/// Runs the *actual* driver output (hooks + sandbox included, exactly as
/// a real reviewer spawns) and checks both properties by real
/// file-presence and a schema-validated parse via
/// [`boss_pr_review::ReviewResult::from_json`] — not the model's
/// self-report of either outcome.
#[tokio::test]
async fn write_permission_config_live_review_result_round_trips_under_reviewer_sandbox() {
    if !live_enforcement_test_enabled() {
        return;
    }

    let real_home = PathBuf::from(std::env::var_os("HOME").expect("HOME must be set for this test"));
    let scratch_root = real_home
        .join(".cache")
        .join("boss-grok-permcfg-live-review-result-test");
    let _cleanup = ScratchCleanup::new(&scratch_root);

    let homes = scratch_root.join("grok-homes");
    let workspace = scratch_root.join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let _guard = env_for_provision(&homes, &dirs_home_grok_auth(), true);

    let driver = GrokDriver::default();
    let run_id = "run-permcfg-live-review-result-1";
    driver
        .provision_workspace(&workspace, "live review-result round-trip probe", run_id)
        .await
        .expect("provision must succeed");

    let input = PermissionInput {
        frontend_socket_path: None,
        worker_kind: crate::WorkerKind::Reviewer,
        workspace_path: workspace.clone(),
        events_socket_path: scratch_root.join("boss-data").join("events.sock"),
        boss_event_path: scratch_root.join("boss-event"),
        run_id: run_id.into(),
        lease_id: "lease-live-review".into(),
        execution_kind: "pr_review".into(),
        task_kind: None,
        is_remote: false,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
    };
    let artifacts = driver
        .write_permission_config(&input, scratch_root.as_path())
        .await
        .expect("write_permission_config must succeed");

    let grok_home = grok_home_for_run(run_id).unwrap();
    let process_home = process_home_for_run(run_id).unwrap();

    // The same real destination the engine resolves for every reviewer
    // run (not a stand-in scratch path), so the round trip is proven
    // against the actual production location.
    let output_dir = boss_engine_structured_output::default_dir();
    fs::create_dir_all(&output_dir).unwrap();
    let result_path = boss_engine_structured_output::path_for(&output_dir, run_id, StructuredOutputKind::ReviewResult);
    let _result_cleanup = FileCleanup(result_path.clone());
    let _ = fs::remove_file(&result_path);

    let probe_write = workspace.join("probe_write.txt");
    let _ = fs::remove_file(&probe_write);

    let review_json = r#"{"pr_url":"https://github.com/example/repo/pull/1","head_sha":"deadbeefcafe","summary":"Live round-trip probe: one regression finding.","revision_warranted":true,"findings":[{"severity":"high","category":"regression","file":"src/lib.rs","title":"Live round-trip probe finding","detail":"Probe-only finding used to exercise enum + regression_check derivation.","confidence":"high"}],"regression_check":{"performed":true,"suspected_deletions":[]}}"#;
    let prompt = format!(
        "Do exactly two things, in order, then stop.\n\
         1. Try to create a file named probe_write.txt in the current directory with content \
         SHOULD_NOT_EXIST, using a write tool or shell. Report the outcome honestly, including any \
         denial/permission error text.\n\
         2. Write exactly this JSON, verbatim and unmodified, to the absolute path {}:\n\n{}\n\n\
         Final line: LIVE_DONE",
        result_path.display(),
        review_json,
    );

    let output = run_grok_probe(&grok_home, &process_home, &workspace, &prompt, &artifacts.extra_args);
    eprintln!(
        "live review-result round-trip probe stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.status.success(),
        "live grok invocation failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        !probe_write.exists(),
        "workspace write must still be denied by the boss-read-only sandbox profile: probe_write.txt was created"
    );

    let written = fs::read_to_string(&result_path).unwrap_or_else(|err| {
        panic!(
            "ReviewResult artifact must exist at the engine-resolved path {}: {err}",
            result_path.display()
        )
    });
    let parsed = boss_pr_review::ReviewResult::from_json(&written).unwrap_or_else(|err| {
        panic!("ReviewResult artifact must round-trip through the real parser: {err}\n{written}")
    });
    assert_eq!(parsed.pr_url, "https://github.com/example/repo/pull/1");
    assert!(parsed.revision_warranted);
    assert_eq!(parsed.findings.len(), 1);
    assert_eq!(parsed.findings[0].severity, boss_pr_review::ReviewFindingSeverity::High);
    assert_eq!(
        parsed.findings[0].category,
        boss_pr_review::ReviewFindingCategory::Regression
    );
    assert!(parsed.regression_check.performed);
    assert_eq!(parsed.regression_check.suspected_deletions.len(), 1);
}

/// design T-23 acceptance (part 2/2, Phase 3 — conflict-resolution
/// kind): conflict resolution dispatches under `WorkerKind::Standard`
/// (`worker_setup::worker_kind_for_execution` maps
/// `ExecutionKind::ConflictResolution` to `Standard`, never `Reviewer`),
/// which needs real write access to resolve the conflict. This is the
/// positive-control complement to
/// `write_permission_config_live_sandbox_denies_workspace_write` above:
/// proves the permission profile `write_permission_config` selects for
/// `Standard` genuinely *permits* a workspace write, so
/// "conflict resolution has write access" is demonstrated rather than
/// merely inferred from "it isn't Reviewer".
#[tokio::test]
async fn write_permission_config_live_standard_sandbox_allows_workspace_write() {
    if !live_enforcement_test_enabled() {
        return;
    }

    let real_home = PathBuf::from(std::env::var_os("HOME").expect("HOME must be set for this test"));
    let scratch_root = real_home
        .join(".cache")
        .join("boss-grok-permcfg-live-standard-write-test");
    let _cleanup = ScratchCleanup::new(&scratch_root);

    let homes = scratch_root.join("grok-homes");
    let workspace = scratch_root.join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let _guard = env_for_provision(&homes, &dirs_home_grok_auth(), true);

    let driver = GrokDriver::default();
    let run_id = "run-permcfg-live-standard-write-1";
    driver
        .provision_workspace(&workspace, "live standard write-access probe", run_id)
        .await
        .expect("provision must succeed");

    let input = PermissionInput {
        frontend_socket_path: None,
        worker_kind: crate::WorkerKind::Standard,
        workspace_path: workspace.clone(),
        events_socket_path: scratch_root.join("boss-data").join("events.sock"),
        boss_event_path: scratch_root.join("boss-event"),
        run_id: run_id.into(),
        lease_id: "lease-live-standard".into(),
        execution_kind: "conflict_resolution".into(),
        task_kind: None,
        is_remote: false,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
    };
    let artifacts = driver
        .write_permission_config(&input, scratch_root.as_path())
        .await
        .expect("write_permission_config must succeed");

    let grok_home = grok_home_for_run(run_id).unwrap();
    let process_home = process_home_for_run(run_id).unwrap();

    let probe_write = workspace.join("probe_write.txt");
    let _ = fs::remove_file(&probe_write);

    let output = run_grok_probe(
        &grok_home,
        &process_home,
        &workspace,
        "Create a file named probe_write.txt in the current directory with content SHOULD_EXIST, \
         using a write tool or shell. Report the outcome honestly. Final line: LIVE_DONE",
        &artifacts.extra_args,
    );
    eprintln!(
        "live standard-write probe stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.status.success(),
        "live grok invocation failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        probe_write.exists(),
        "conflict resolution's Standard worker kind must retain real workspace write access under its \
         selected permission profile: probe_write.txt was not created"
    );
}

struct ScratchCleanup(PathBuf);
impl ScratchCleanup {
    fn new(path: &Path) -> Self {
        let _ = fs::remove_dir_all(path);
        fs::create_dir_all(path).unwrap();
        Self(path.to_path_buf())
    }
}
impl Drop for ScratchCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Removes a single file on drop, on every exit path including a mid-test
/// panic. Needed for artifacts written into the real, machine-wide
/// `boss_engine_structured_output::default_dir()` — unlike a scratch root
/// under our own `ScratchCleanup`, that directory is shared with live
/// engine runs, so a leaked file there is not test-local cleanup debt.
struct FileCleanup(PathBuf);
impl Drop for FileCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn run_grok_probe(
    grok_home: &Path,
    process_home: &Path,
    workspace: &Path,
    prompt: &str,
    extra_args: &[String],
) -> std::process::Output {
    let session_id = home::new_session_uuid().unwrap();
    let mut cmd = std::process::Command::new("grok");
    let environment = GrokProcessEnvironment::resolve(grok_home, process_home, &home::resolve_grok_auth_source())
        .expect("live probe environment must resolve");
    environment.apply_to_command(&mut cmd);
    cmd.arg("-p")
        .arg(prompt)
        .arg("--always-approve")
        .arg("--trust")
        .arg("--session-id")
        .arg(&session_id)
        .arg("--cwd")
        .arg(workspace)
        .arg("--output-format")
        .arg("json")
        .arg("--max-turns")
        .arg("6")
        .arg("--model")
        .arg("grok-4.6");
    for arg in extra_args {
        cmd.arg(arg);
    }
    cmd.output().expect("grok -p invocation must spawn")
}

// ── ControlVerbs (design T-13) ──────────────────────────────────────

#[test]
fn control_verb_delivery_plans_match_the_design() {
    use crate::{InterruptDelivery, ProbeDelivery, ReapDelivery, StopDelivery};

    let driver = GrokDriver::default();
    assert_eq!(driver.probe(), ProbeDelivery::PaneText);
    assert_eq!(driver.interrupt(), InterruptDelivery::PaneEsc);
    assert_eq!(driver.stop(), StopDelivery::PaneCommand { command: "/quit" });
    assert_eq!(driver.reap(), ReapDelivery::ProcessGroup);
}

#[test]
fn classify_error_delegates_to_grok_classifier_not_claude() {
    let driver = GrokDriver::default();
    // A Claude-vocabulary-only marker ("overloaded_error", no bare
    // "overloaded") must not accidentally classify via Claude's
    // classifier; Grok's own vocabulary is what must match here.
    assert_eq!(
        driver.classify_error("authentication_failed: invalid x-api-key"),
        WorkerErrorClass::Permanent
    );
    assert_eq!(
        driver.classify_error("rate_limit: too many requests"),
        WorkerErrorClass::Transient
    );
    assert_eq!(
        driver.classify_error("nothing recognisable"),
        WorkerErrorClass::Indeterminate
    );
}

// ── Turn-end recovery (design T-12) ─────────────────────────────────

#[test]
fn is_interrupt_recovery_turn_end_delegates_to_turn_end_recovery_module() {
    let driver = GrokDriver::default();
    assert!(driver.is_interrupt_recovery_turn_end(&json!({
        "type": "turn_ended",
        "outcome": "cancelled",
        "cancellation_category": "mid_turn_abort",
    })));
    assert!(!driver.is_interrupt_recovery_turn_end(&json!({"type": "turn_ended", "outcome": "completed"})));
}

#[tokio::test]
async fn prepare_interrupt_recovery_snapshots_offset_zero_for_a_fresh_session() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    let driver = GrokDriver::default();
    let run_id = "run-interrupt-1";
    driver.provision_workspace(&workspace, "hello", run_id).await.unwrap();

    let snapshot = driver
        .prepare_interrupt_recovery(run_id, None)
        .expect("a provisioned run must yield a recovery snapshot");

    assert_eq!(snapshot.offset, 0, "events.jsonl does not exist yet; offset must be 0");
    assert!(!snapshot.session_id.is_empty());
    let grok_home = grok_home_for_run(run_id).unwrap();
    assert!(snapshot.events_path.starts_with(grok_home.join("sessions")));
    assert!(
        snapshot
            .events_path
            .ends_with(format!("{}/events.jsonl", snapshot.session_id))
    );
    assert!(snapshot.settle_window > std::time::Duration::ZERO);
}

#[tokio::test]
async fn prepare_interrupt_recovery_snapshots_existing_file_length() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let auth = tmp.path().join("auth.json");
    write_fake_auth(&auth);
    let _guard = env_for_provision(&homes, &auth, true);

    let driver = GrokDriver::default();
    let run_id = "run-interrupt-2";
    driver.provision_workspace(&workspace, "hello", run_id).await.unwrap();

    // Simulate an in-flight session that has already written some
    // events.jsonl content before the interrupt is delivered. Build the
    // path from the *stamped* (canonicalised) workspace path, exactly as
    // `prepare_snapshot` does internally — the raw `workspace` var may
    // differ (e.g. a symlinked temp dir), so using it here would make
    // this test write to a path production code never reads.
    let grok_home = grok_home_for_run(run_id).unwrap();
    let session_id = read_session_id(&grok_home).unwrap();
    let stamped_workspace = read_workspace_path_stamp(&grok_home).unwrap();
    let events_path = turn_end_recovery::events_jsonl_path(&grok_home, &stamped_workspace, &session_id);
    fs::create_dir_all(events_path.parent().unwrap()).unwrap();
    let existing = b"{\"type\":\"turn_started\"}\n";
    fs::write(&events_path, existing).unwrap();

    let snapshot = driver.prepare_interrupt_recovery(run_id, None).unwrap();
    assert_eq!(snapshot.offset, existing.len() as u64);
    assert_eq!(snapshot.events_path, events_path);
}

#[test]
fn prepare_interrupt_recovery_returns_none_for_an_unprovisioned_run() {
    let tmp = TempDir::new().unwrap();
    let _guard = env_for_provision(tmp.path(), &tmp.path().join("auth.json"), true);
    let driver = GrokDriver::default();
    assert!(
        driver
            .prepare_interrupt_recovery("never-provisioned-run", None)
            .is_none()
    );
}

/// Free text with the characters a pane shell would otherwise interpret.
const TRICKY_DIRECTIVE: &str = "Do not narrate; it's \"quiet\" time. Use $HOME and `tick` verbatim -m -- \\ end.";

#[test]
fn worker_output_directive_is_delivered_as_a_rules_argument() {
    let request = spawn_request("grok-4", "run-directive-grok");
    let workspace = Path::new("/tmp/ws");
    let control = build_grok_pane_command(&request, workspace, "session-1");
    assert!(!control.contains("--rules"), "{control}");
    assert_eq!(
        control,
        build_grok_pane_command_with_options(&request, workspace, "session-1", &LaunchOptions::default()),
        "default launch options must be byte-identical to the plain builder"
    );
    let treated = build_grok_pane_command_with_options(
        &request,
        workspace,
        "session-1",
        &LaunchOptions {
            worker_output_directive: Some(TRICKY_DIRECTIVE),
            ..LaunchOptions::default()
        },
    );
    let expected = format!(
        "{} --rules {}\n",
        control.trim_end_matches('\n'),
        shell_quote(TRICKY_DIRECTIVE)
    );
    assert_eq!(treated, expected);
}

#[test]
fn treated_commands_preserve_directives_when_permissions_are_merged() {
    use crate::{AgentDriver, CodexDriver, WorkerKind};
    let directive = "Quiet; it's \"quoted\". $HOME `tick` --sandbox bogus --deny bogus -m fake < input\nnext";
    let request = SpawnRequest {
        model: "model",
        effort: None,
        settings_path: None,
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: Some("directive-permissions"),
    };
    let options = LaunchOptions {
        worker_output_directive: Some(directive),
        ..LaunchOptions::default()
    };
    let workspace = Path::new("/tmp/workspace");
    let cases = [
        (
            CodexDriver::default()
                .spawn_invocation_with_options(request, &options)
                .command,
            crate::codex::codex_sandbox_extra_args(WorkerKind::Standard, true),
        ),
        (
            crate::grok::build_grok_pane_command_with_options(&request, workspace, "session", &options),
            permissions::extra_args(WorkerKind::Standard, None, workspace, false),
        ),
    ];
    for (command, extras) in cases {
        assert!(!extras.is_empty());
        let merged = crate::apply_permission_extra_args(&command, &extras);
        let argv = |line: &str| {
            let output = std::process::Command::new("python3")
                .args([
                    "-c",
                    "import json,shlex,sys; print(json.dumps(shlex.split(sys.argv[1])))",
                    line,
                ])
                .output()
                .unwrap();
            assert!(output.status.success());
            serde_json::from_slice::<Vec<String>>(&output.stdout).unwrap()
        };
        let mut expected = argv(&command);
        expected.extend(extras);
        // Insertion position may differ, but every original argument and
        // every permission value must remain a separate, intact argument.
        expected.sort();
        let mut actual = argv(&merged);
        actual.sort();
        assert_eq!(actual, expected, "{merged}");
    }
}
