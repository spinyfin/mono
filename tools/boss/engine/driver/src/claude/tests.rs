use super::*;
use crate::Capability;
use crate::test_support::claude_config_override;
use boss_protocol::ReviewModelTier;
use std::io::Write;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn claude_model_belongs_to_driver_recognises_claude_vocabulary() {
    for model in [
        "opus",
        "sonnet",
        "haiku",
        "fable",
        "claude-opus-4-7",
        "claude-sonnet-4-6",
        "OPUS",
    ] {
        assert!(
            claude_model_belongs_to_driver(model),
            "{model:?} should be recognised as a Claude model"
        );
    }
}

#[test]
fn claude_model_belongs_to_driver_rejects_other_drivers_models() {
    for model in ["gpt-6-astra", "gpt-5.6-terra", "grok-4.6", "codex-auto-review"] {
        assert!(
            !claude_model_belongs_to_driver(model),
            "{model:?} should not be recognised as a Claude model"
        );
    }
}

#[test]
fn investigation_routing_steps_large_down_to_high_and_small_and_medium_to_opus() {
    use boss_protocol::EffortLevel::{Large, Max, Medium, Small, Trivial};
    let routed = |level| investigation_routing_for_level(level);
    assert_eq!(
        routed(Some(Large)),
        InvestigationRouting {
            model: None,
            effort_value: Some("high")
        }
    );
    for level in [Small, Medium] {
        assert_eq!(
            routed(Some(level)),
            InvestigationRouting {
                model: Some("opus"),
                effort_value: None
            },
            "{level:?}"
        );
    }
    for level in [Some(Trivial), Some(Max), None] {
        assert_eq!(
            routed(level),
            InvestigationRouting {
                model: None,
                effort_value: None
            },
            "{level:?}"
        );
    }
}

#[test]
fn claude_review_model_tiers_use_sonnet_then_opus() {
    let menu = &ClaudeDriver.descriptor().model_menu;
    assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Fast), "sonnet");
    assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Balanced), "sonnet");
    assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Strong), "opus");
}

#[test]
fn claude_driver_provides_all_capabilities() {
    let driver = ClaudeDriver;
    let caps = driver.capabilities();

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
        Capability::ToolProvisioning,
        Capability::PromptComposition,
        Capability::AwaitingInputSignal,
        Capability::CommandOutcomeObservation,
    ] {
        assert!(caps.provides(cap), "ClaudeDriver must provide {cap:?}",);
    }
}

#[test]
fn claude_descriptor_slug_is_claude() {
    let driver = ClaudeDriver;
    assert_eq!(driver.descriptor().name, "claude");
    assert_eq!(driver.descriptor().config_dir, ".claude");
    assert_eq!(driver.descriptor().agent_rules_filename, "CLAUDE.md");
    assert_eq!(driver.descriptor().binary, "claude");
}

#[test]
fn claude_pane_monitor_spec_reproduces_historical_literals() {
    let spec = ClaudeDriver
        .pane_monitor_spec()
        .expect("ClaudeDriver supplies pane-monitor markers");
    assert_eq!(
        spec.agent_markers,
        vec![
            "Claude Code",
            "auto mode on",
            "bypass permissions on",
            "manual mode on",
            "don't ask on",
            "/effort"
        ]
    );
    assert_eq!(spec.busy_markers, vec!["esc to interrupt"]);
    assert_eq!(
        spec.starting_markers,
        vec!["Accessing workspace:", "Quick safety check:"]
    );
    assert_eq!(spec.prompt_prefixes, vec!["❯"]);
    assert_eq!(spec.idle_debounce_polls, 2);
}

fn sample_config() -> ProgressObservationConfig {
    ProgressObservationConfig {
        events_socket_path: PathBuf::from("/Users/x/Library/Application Support/Boss/events.sock"),
        lease_id: "lease-uuid-abc".into(),
        run_id: "run-sample".into(),
        workspace_path: PathBuf::from("/ws/mono-agent-007"),
        forwarder_binary: PathBuf::from("/Users/x/Library/Application Support/Boss/bin/boss-event"),
    }
}

#[test]
fn claude_progress_fidelity_is_rich() {
    assert_eq!(ClaudeDriver.progress_fidelity(), ProgressFidelity::Rich);
}

/// Unwrap a [`ProgressIngress`] as the [`ProgressIngress::HookCallback`]
/// wiring it must be for `ClaudeDriver`, panicking with a clear message
/// if the driver ever regresses to `StdoutJsonl`.
fn expect_hook_callback(ingress: ProgressIngress) -> ProgressObservationWiring {
    match ingress {
        ProgressIngress::HookCallback(wiring) => wiring,
        ProgressIngress::StdoutJsonl | ProgressIngress::AgentJsonlFile(_) => {
            panic!("ClaudeDriver must produce HookCallback wiring")
        }
    }
}

#[test]
fn observation_wiring_covers_all_seven_lifecycle_events() {
    let wiring = expect_hook_callback(ClaudeDriver.progress_observation_wiring(&sample_config()));
    for name in [
        "SessionStart",
        "UserPromptSubmit",
        "PreToolUse",
        "PostToolUse",
        "PostToolUseFailure",
        "Stop",
        "Notification",
        "SessionEnd",
    ] {
        let entries = wiring.hooks[name].as_array().unwrap();
        // Exactly the forwarder hook; interception guards are layered on
        // by the caller, not by the ProgressObservation producer.
        assert_eq!(entries.len(), 1, "{name} should wire only the forwarder");
        assert_eq!(entries[0]["matcher"], "*");
    }
}

#[test]
fn observation_wiring_threads_socket_lease_run_and_workspace_into_command() {
    let wiring = expect_hook_callback(ClaudeDriver.progress_observation_wiring(&sample_config()));
    let command = wiring.hooks["Stop"][0]["hooks"][0]["command"].as_str().unwrap();
    // Single-quote escaping must survive the space in "Application Support".
    assert!(command.contains("BOSS_EVENTS_SOCKET='/Users/x/Library/Application Support/Boss/events.sock'"));
    assert!(command.contains("BOSS_LEASE_ID='lease-uuid-abc'"));
    assert!(command.contains("BOSS_RUN_ID='run-sample'"));
    assert!(command.contains("BOSS_WORKSPACE='/ws/mono-agent-007'"));
    assert!(command.starts_with("BOSS_EVENTS_SOCKET="));
    assert!(command.trim_end().ends_with("/boss-event'"));
}

#[test]
fn normalize_progress_event_decodes_a_stop_hook() {
    let raw = serde_json::json!({
        "session_id": "sess-1",
        "hook_event_name": "Stop",
        "stop_hook_active": false,
    });
    let event = ClaudeDriver.normalize_progress_event(&raw).unwrap();
    assert!(matches!(event, WorkerEvent::Stop { .. }));
}

// ── TurnBoundary ─────────────────────────────────────────────────────────

#[test]
fn turn_boundary_reports_a_stop_event() {
    let end = ClaudeDriver
        .turn_boundary(&WorkerEvent::Stop {
            session_id: "sess-1".to_owned(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        })
        .expect("Stop is Claude's turn boundary");
    assert_eq!(end.session_id, "sess-1");
    assert_eq!(end.reason, boss_protocol::StopReason::Completed);
    assert!(!end.continuation);
}

#[test]
fn turn_boundary_carries_stop_hook_active_as_continuation() {
    // `stop_hook_active` is the only Claude-specific field in the boundary;
    // it must survive the mapping or a re-entrant stop reads as a fresh one.
    let end = ClaudeDriver
        .turn_boundary(&WorkerEvent::Stop {
            session_id: "sess-1".to_owned(),
            stop_hook_active: true,
            stop_reason: boss_protocol::StopReason::AwaitingInput,
        })
        .expect("Stop is Claude's turn boundary");
    assert!(end.continuation);
    assert_eq!(end.reason, boss_protocol::StopReason::AwaitingInput);
}

#[test]
fn turn_boundary_rejects_every_non_stop_event() {
    // Mid-turn hooks must not be mistaken for a boundary — completion
    // detection and probe injection both fire off this predicate.
    let mid_turn = [
        WorkerEvent::SessionStart {
            session_id: "sess-1".to_owned(),
            source: boss_protocol::SessionStartSource::Startup,
            model: None,
        },
        WorkerEvent::UserPromptSubmit {
            session_id: "sess-1".to_owned(),
            prompt: "go".to_owned(),
        },
        WorkerEvent::PreToolUse {
            session_id: "sess-1".to_owned(),
            tool_name: "Bash".to_owned(),
            tool_input: serde_json::json!({}),
        },
        WorkerEvent::PostToolUse {
            session_id: "sess-1".to_owned(),
            tool_name: "Bash".to_owned(),
            tool_input: serde_json::json!({}),
            tool_response: serde_json::json!({}),
        },
        WorkerEvent::Notification {
            session_id: "sess-1".to_owned(),
            message: "permission?".to_owned(),
        },
        // SessionEnd is a *process* boundary, not a turn boundary: the
        // worker is gone, so there is no turn to complete or probe into.
        WorkerEvent::SessionEnd {
            session_id: "sess-1".to_owned(),
            reason: "exit".to_owned(),
        },
    ];
    for event in mid_turn {
        assert!(
            ClaudeDriver.turn_boundary(&event).is_none(),
            "{event:?} must not report a turn boundary",
        );
    }
}

#[test]
fn normalize_progress_event_surfaces_unknown_hook_error() {
    let raw = serde_json::json!({
        "session_id": "sess-1",
        "hook_event_name": "WeirdNewHook",
    });
    assert!(ClaudeDriver.normalize_progress_event(&raw).is_err());
}

fn local_standard_config() -> ToolUseInterceptionConfig {
    ToolUseInterceptionConfig {
        data_dir: Some(PathBuf::from("/Library/Application Support/Boss")),
        path_guard_script: Some(PathBuf::from("/tmp/boss-settings/boss-path-guard.py")),
        checkleft_guard_script: Some(PathBuf::from("/tmp/boss-settings/boss-checkleft-push-guard.py")),
        git_store_guard_script: Some(PathBuf::from("/tmp/boss-settings/boss-git-store-guard.py")),
        is_revision: false,
        is_standard_worker: true,
        is_reviewer: false,
        is_review_guide: false,
        run_id: None,
        workspace_path: None,
    }
}

fn remote_standard_config() -> ToolUseInterceptionConfig {
    ToolUseInterceptionConfig {
        data_dir: None,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        is_revision: false,
        is_standard_worker: true,
        is_reviewer: false,
        is_review_guide: false,
        run_id: None,
        workspace_path: None,
    }
}

#[test]
fn local_standard_worker_gets_all_five_guards() {
    let wiring = ClaudeDriver.tool_use_interception_wiring(&local_standard_config());
    // path guard + git store guard + boss-launch guard + PR redirect guard + checkleft guard = 5
    // (no revision guard since is_revision: false)
    assert_eq!(
        wiring.pre_tool_use_hooks.len(),
        5,
        "local standard non-revision worker must get exactly 5 guards: {:?}",
        wiring.pre_tool_use_hooks,
    );
}

#[test]
fn checkleft_push_guard_gets_a_two_hour_hook_timeout() {
    let wiring = ClaudeDriver.tool_use_interception_wiring(&local_standard_config());
    let checkleft = wiring
        .pre_tool_use_hooks
        .iter()
        .find(|entry| {
            entry["hooks"][0]["command"]
                .as_str()
                .is_some_and(|c| c.contains("boss-checkleft-push-guard.py"))
        })
        .expect("local standard worker must arm the checkleft push guard");
    assert_eq!(
        checkleft["hooks"][0]["timeout"].as_u64(),
        Some(crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS),
        "Claude must not cut the checkleft gate at the 60s hook default: {checkleft}"
    );
}

#[test]
fn local_revision_worker_gets_all_five_guards() {
    let mut config = local_standard_config();
    config.is_revision = true;
    let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
    // path guard + git store guard + boss-launch guard + PR redirect guard + checkleft guard + revision guard = 6
    assert_eq!(
        wiring.pre_tool_use_hooks.len(),
        6,
        "local standard revision worker must get exactly 6 guards: {:?}",
        wiring.pre_tool_use_hooks,
    );
    let cmds: Vec<&str> = wiring
        .pre_tool_use_hooks
        .iter()
        .filter_map(|e| e["hooks"][0]["command"].as_str())
        .collect();
    assert!(
        cmds.iter().any(|c| c.contains("ensure")),
        "revision guard must block cube pr ensure: {cmds:?}",
    );
    assert!(
        cmds.iter().any(|c| c.contains("BOSS_REVISION_WORKER=1")),
        "revision PR-redirect must set BOSS_REVISION_WORKER: {cmds:?}",
    );
}

#[test]
fn remote_worker_skips_path_guard_and_checkleft() {
    let wiring = ClaudeDriver.tool_use_interception_wiring(&remote_standard_config());
    // boss-launch guard + PR redirect guard = 2 (no path guard, no checkleft)
    assert_eq!(
        wiring.pre_tool_use_hooks.len(),
        2,
        "remote standard worker must get exactly 2 guards (boss-launch + PR redirect): {:?}",
        wiring.pre_tool_use_hooks,
    );
    let cmds: Vec<&str> = wiring
        .pre_tool_use_hooks
        .iter()
        .filter_map(|e| e["hooks"][0]["command"].as_str())
        .collect();
    assert!(
        !cmds.iter().any(|c| c.contains("BOSS_DATA_DIR")),
        "remote worker must not have the path guard: {cmds:?}",
    );
    assert!(
        !cmds.iter().any(|c| c.contains("boss-checkleft-push-guard.py")),
        "remote worker must not have the checkleft guard: {cmds:?}",
    );
}

#[test]
fn path_guard_command_names_data_dir_and_script() {
    let config = local_standard_config();
    let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
    let path_guard = wiring
        .pre_tool_use_hooks
        .iter()
        .find(|e| {
            e["hooks"][0]["command"]
                .as_str()
                .unwrap_or("")
                .contains("BOSS_DATA_DIR")
        })
        .expect("path guard must be present for local workers");
    let cmd = path_guard["hooks"][0]["command"].as_str().unwrap();
    assert!(cmd.contains("BOSS_DATA_DIR="), "must set BOSS_DATA_DIR: {cmd}");
    assert!(cmd.contains("boss-path-guard.py"), "must reference script: {cmd}");
    assert_eq!(path_guard["matcher"], "*", "path guard matcher must be '*'");
}

#[test]
fn git_store_guard_command_names_workspace_and_script() {
    let mut config = local_standard_config();
    config.workspace_path = Some(PathBuf::from("/tmp/ws"));
    let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
    let entry = wiring
        .pre_tool_use_hooks
        .iter()
        .find(|e| {
            e["hooks"][0]["command"]
                .as_str()
                .unwrap_or("")
                .contains(crate::git_store_guard::GIT_STORE_GUARD_SCRIPT_NAME)
        })
        .expect("shared-source-store guard must be present for local workers");
    let cmd = entry["hooks"][0]["command"].as_str().unwrap();
    assert!(
        cmd.contains("BOSS_WORKSPACE='/tmp/ws'"),
        "must name the workspace: {cmd}"
    );
    assert!(
        cmd.contains("python3 '/tmp/boss-settings/boss-git-store-guard.py'"),
        "must invoke the materialised script: {cmd}"
    );
    assert_eq!(entry["matcher"], "Bash", "it judges shell commands only");
    // Order: directly after the path guard, before the launch guard, so
    // the two boundary gates come first in every driver's chain.
    let position = wiring
        .pre_tool_use_hooks
        .iter()
        .position(|e| std::ptr::eq(e, entry))
        .unwrap();
    assert_eq!(position, 1, "{:?}", wiring.pre_tool_use_hooks);
}

/// Run the exact hook command Claude's settings file would carry, with
/// a Claude-shaped PreToolUse payload, and return its decision.
fn claude_git_store_guard_decision(
    layout: &crate::git_store_guard::tests::CubeLayout,
    command: &str,
) -> (String, String) {
    let config = ToolUseInterceptionConfig {
        data_dir: None,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: Some(layout.script.clone()),
        is_revision: false,
        is_standard_worker: true,
        is_reviewer: false,
        is_review_guide: false,
        run_id: None,
        workspace_path: Some(layout.workspace.clone()),
    };
    let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
    let hook = wiring
        .pre_tool_use_hooks
        .iter()
        .filter_map(|e| e["hooks"][0]["command"].as_str())
        .find(|c| c.contains(crate::git_store_guard::GIT_STORE_GUARD_SCRIPT_NAME))
        .expect("hook present")
        .to_owned();
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "cwd": layout.workspace.display().to_string(),
        "tool_input": {"command": command},
    });
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(&hook)
        .env_remove("GIT_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start shared-source-store guard");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("decision JSON");
    (
        value["decision"].as_str().unwrap().to_owned(),
        value["reason"].as_str().unwrap_or_default().to_owned(),
    )
}

#[test]
fn git_store_guard_refuses_store_writes_through_the_claude_hook_command() {
    // End-to-end through the Claude wiring: the incident shapes are
    // refused with the redirection, read-only git and the ordinary
    // workspace flow still pass.
    let layout = crate::git_store_guard::tests::cube_layout();
    let store = layout.store.display().to_string();
    for command in [
        format!("GIT_DIR={store}/.git git fetch --depth=200 origin main"),
        format!("cd {store} && git fetch --depth=200 origin main"),
        format!("git -C {store} push origin main"),
        format!("git --git-dir={store}/.git gc"),
    ]
    .into_iter()
    .chain(crate::git_store_guard::tests::bypass_commands(&layout))
    {
        let (decision, reason) = claude_git_store_guard_decision(&layout, &command);
        assert_eq!(decision, "block", "{command}: {reason}");
        assert!(reason.contains("jj"), "{command}: {reason}");
    }
    for command in [
        format!("GIT_DIR={store}/.git git log -1"),
        format!("git --git-dir {store}/.git show HEAD:README.md"),
        format!("git -C {store} diff --no-ext-diff abc def"),
        "jj git fetch && jj new main@origin".to_owned(),
        "git status".to_owned(),
    ]
    .into_iter()
    .chain(crate::git_store_guard::tests::approved_commands(&layout))
    {
        let (decision, reason) = claude_git_store_guard_decision(&layout, &command);
        assert_eq!(decision, "approve", "{command}: {reason}");
    }
}

#[test]
fn boss_launch_guard_is_always_present() {
    for config in [local_standard_config(), remote_standard_config()] {
        let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
        assert!(
            wiring.pre_tool_use_hooks.iter().any(|e| {
                e["hooks"][0]["command"]
                    .as_str()
                    .unwrap_or("")
                    .contains("this would start Boss itself")
            }),
            "boss-launch guard must be present in every config",
        );
    }
}

#[test]
fn reviewer_worker_skips_pr_redirect_and_checkleft() {
    let config = ToolUseInterceptionConfig {
        data_dir: Some(PathBuf::from("/Library/Boss")),
        path_guard_script: Some(PathBuf::from("/tmp/boss-path-guard.py")),
        checkleft_guard_script: Some(PathBuf::from("/tmp/boss-checkleft-push-guard.py")),
        git_store_guard_script: Some(PathBuf::from("/tmp/boss-git-store-guard.py")),
        is_revision: false,
        is_standard_worker: false,
        is_reviewer: true,
        is_review_guide: false,
        run_id: None,
        workspace_path: None,
    };
    let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
    // path guard + git store guard + boss-launch guard + static-analysis guard (no PR redirect, no checkleft)
    assert_eq!(
        wiring.pre_tool_use_hooks.len(),
        4,
        "reviewer worker must get exactly 4 guards: {:?}",
        wiring.pre_tool_use_hooks,
    );
    let cmds: Vec<&str> = wiring
        .pre_tool_use_hooks
        .iter()
        .filter_map(|e| e["hooks"][0]["command"].as_str())
        .collect();
    assert!(
        !cmds.iter().any(|c| c.contains("jj git push")),
        "non-standard worker must not have the PR redirect guard: {cmds:?}",
    );
    assert!(
        cmds.iter().any(|c| c.contains("static analysis only")),
        "reviewer must have the static-analysis guard: {cmds:?}",
    );
}

fn reviewer_static_guard_decision(command: &str) -> serde_json::Value {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start reviewer guard");
    let payload = serde_json::json!({"tool_input": {"command": command}}).to_string();
    child
        .stdin
        .as_mut()
        .expect("guard stdin")
        .write_all(payload.as_bytes())
        .expect("write hook payload");
    let output = child.wait_with_output().expect("wait for reviewer guard");
    assert!(output.status.success(), "guard process failed: {output:?}");
    serde_json::from_slice(&output.stdout).expect("guard decision JSON")
}

#[test]
fn shared_guards_admit_literal_effort_requests() {
    for bin in ["boss", r#""$BOSS_BIN""#, r#""${BOSS_BIN}""#] {
        let command = format!("{bin} propose effort-escalation --level large --reason \"needs more analysis\"");
        assert_eq!(reviewer_static_guard_decision(&command)["decision"], "approve");
    }
}

#[test]
fn reviewer_static_analysis_guard_blocks_execution_and_allows_reads() {
    for command in [
        "bazel test //tools/boss/engine/core:engine_lib_test",
        "bazel --color=no test //tools/boss/engine/core:engine_lib_test",
        "cargo fmt",
        "python3 scripts/check.py",
        "./bazel-bin/tools/boss/engine/core/engine",
        "checkleft fix",
        // Operators glued to the preceding word must still split the
        // group, so the blocked program after `&&` is seen.
        "cd tools/boss && bazel test //x",
        "cd tools/boss&&bazel test //x",
        // `#` inside a word or after a delimiter must not truncate the
        // command: the blocked program following it must still be seen.
        "echo a#b && bazel test //x",
        ": '()'; bazel test //x",
        // Arithmetic `<<` is a shift, not a heredoc that would hide the
        // following lines; a comment does not continue onto the next line.
        "(( 1 << 2 ))\nbazel test //x\n2",
        "true # x \\\nbazel test //x",
    ] {
        assert_eq!(
            reviewer_static_guard_decision(command)["decision"],
            "block",
            "reviewer guard must block {command}",
        );
    }
    assert_eq!(reviewer_static_guard_decision("jj diff --stat")["decision"], "approve");
}

// ── TranscriptAccess ─────────────────────────────────────────────────────

#[test]
fn transcript_path_for_session_reads_field_from_payload() {
    let raw = serde_json::json!({
        "session_id": "sess-1",
        "hook_event_name": "Stop",
        "transcript_path": "/home/u/.claude/projects/foo/sess-1.jsonl",
    });
    assert_eq!(
        ClaudeDriver.transcript_path_for_session(&raw).as_deref(),
        Some("/home/u/.claude/projects/foo/sess-1.jsonl"),
    );
}

#[test]
fn transcript_path_for_session_is_none_when_missing_or_empty() {
    let missing = serde_json::json!({"session_id": "sess-1"});
    assert_eq!(ClaudeDriver.transcript_path_for_session(&missing), None);

    let empty = serde_json::json!({"transcript_path": ""});
    assert_eq!(ClaudeDriver.transcript_path_for_session(&empty), None);
}

#[test]
fn normalize_transcript_entry_is_identity_for_claude_format() {
    // Claude's transcript is already in the canonical shape; the
    // normaliser must return the value unchanged.
    let raw = serde_json::json!({
        "type": "assistant",
        "tool_name": "Bash",
        "tool_input": {"command": "ls"},
        "tool_response": "file.txt\n",
    });
    assert_eq!(ClaudeDriver.normalize_transcript_entry(raw.clone()), raw);
}

#[test]
fn normalize_transcript_entry_passes_through_non_tool_entries() {
    let raw = serde_json::json!({
        "type": "assistant",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "working on it"}],
        }
    });
    assert_eq!(ClaudeDriver.normalize_transcript_entry(raw.clone()), raw);
}

#[test]
fn extract_error_from_transcript_returns_trailing_api_error() {
    let lines = vec![
        serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "running"}]},
        }),
        serde_json::json!({
            "type": "assistant",
            "isApiErrorMessage": true,
            "message": {"role": "assistant", "content": [{"type": "text", "text": "API Error: overloaded_error"}]},
        }),
    ];
    assert_eq!(
        ClaudeDriver.extract_error_from_transcript(&lines).as_deref(),
        Some("API Error: overloaded_error"),
    );
}

#[test]
fn extract_error_from_transcript_yields_none_when_worker_recovered() {
    let lines = vec![
        serde_json::json!({
            "type": "assistant",
            "isApiErrorMessage": true,
            "message": {"role": "assistant", "content": [{"type": "text", "text": "API Error: overloaded_error"}]},
        }),
        serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "retrying now"}]},
        }),
    ];
    assert_eq!(ClaudeDriver.extract_error_from_transcript(&lines), None);
}

#[test]
fn extract_error_from_transcript_yields_none_for_clean_transcript() {
    let lines = vec![serde_json::json!({
        "type": "assistant",
        "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}]},
    })];
    assert_eq!(ClaudeDriver.extract_error_from_transcript(&lines), None);
}

// ── ControlVerbs ─────────────────────────────────────────────────────────

#[test]
fn classify_error_maps_transient_errors() {
    use crate::WorkerErrorClass;
    assert_eq!(
        ClaudeDriver.classify_error("API Error: The socket connection was closed unexpectedly."),
        WorkerErrorClass::Transient,
    );
    assert_eq!(
        ClaudeDriver.classify_error("overloaded_error: Overloaded"),
        WorkerErrorClass::Transient,
    );
    assert_eq!(
        ClaudeDriver.classify_error("rate_limit_error: Too Many Requests"),
        WorkerErrorClass::Transient,
    );
    assert_eq!(
        ClaudeDriver.classify_error("Error code: 503 - service unavailable"),
        WorkerErrorClass::Transient,
    );
}

#[test]
fn classify_error_maps_permanent_errors() {
    use crate::WorkerErrorClass;
    assert_eq!(
        ClaudeDriver.classify_error("authentication_error: invalid x-api-key"),
        WorkerErrorClass::Permanent,
    );
    assert_eq!(
        ClaudeDriver.classify_error("billing_error: credit balance too low"),
        WorkerErrorClass::Permanent,
    );
    assert_eq!(
        ClaudeDriver.classify_error("prompt is too long: 250000 tokens > 200000 maximum"),
        WorkerErrorClass::Permanent,
    );
}

#[test]
fn classify_error_maps_unknown_errors_to_indeterminate() {
    use crate::WorkerErrorClass;
    assert_eq!(
        ClaudeDriver.classify_error("something we have never seen before"),
        WorkerErrorClass::Indeterminate,
    );
    assert_eq!(ClaudeDriver.classify_error(""), WorkerErrorClass::Indeterminate);
}

#[test]
fn classify_error_permanent_wins_over_transient_on_overlap() {
    use crate::WorkerErrorClass;
    assert_eq!(
        ClaudeDriver.classify_error("authentication_error after request timed out"),
        WorkerErrorClass::Permanent,
    );
}

/// Template from Claude Code 2.1.333 (`Usage limit reached` / `resets
/// <month> <day> at <time> (<zone>)`). Not a live capture.
const CLAUDE_USAGE_LIMIT: &str = "Usage limit reached · resets Aug 25 at 7pm (America/Chicago)";

#[test]
fn usage_limit_reached_is_quota_exhausted_with_claude_reset() {
    use crate::{ProviderLimitKind, WorkerErrorClass};
    // 2026-08-01T00:00:00Z — same fixed "now" the Claude `/usage` parser uses
    // so year inference for "Aug 25 at 7pm (America/Chicago)" is deterministic.
    let now = 1_785_139_200;
    let signal = ClaudeDriver
        .extract_provider_limit(CLAUDE_USAGE_LIMIT, now)
        .expect("usage-limit template is a quota signal");
    assert_eq!(signal.kind, ProviderLimitKind::QuotaExhausted);
    assert_eq!(
        signal.reset_epoch_s,
        boss_engine_utils::reset_time::parse_claude_reset_epoch("Aug 25 at 7pm (America/Chicago)", now)
    );
    assert!(signal.reset_epoch_s.is_some());
    assert_eq!(
        ClaudeDriver.classify_error(CLAUDE_USAGE_LIMIT),
        WorkerErrorClass::QuotaExhausted
    );
}

#[test]
fn agent_rules_preamble_names_claude_hooks() {
    let preamble = ClaudeDriver.agent_rules_preamble(true);
    assert!(
        preamble.contains("claude hooks"),
        "preamble must name 'claude hooks': {preamble}"
    );
    assert!(
        preamble.contains("managed worker session"),
        "preamble must describe the managed worker session: {preamble}"
    );
    assert!(
        preamble.contains("bin/checkleft run") && preamble.contains("bin/checkleft --all"),
        "preamble must direct ordinary validation to scoped checkleft: {preamble}"
    );
    assert!(
        preamble.contains("Do not wrap `bazel build`"),
        "preamble must forbid wrapping Bazel/checkleft in a shell timeout: {preamble}"
    );
}

#[test]
fn agent_rules_preamble_unpinned_does_not_say_bin_checkleft() {
    let preamble = ClaudeDriver.agent_rules_preamble(false);
    assert!(
        !preamble.contains("bin/checkleft"),
        "a repo whose REPOBIN.toml does not declare checkleft has no bin/ dir, \
             so the preamble must not tell workers to run bin/checkleft: {preamble}"
    );
}

#[test]
fn provision_workspace_writes_prompt_gitignore_and_pretrust() {
    // Redirect this thread's trust store without changing process HOME.
    let workspace = TempDir::new().unwrap();
    let fake_home = TempDir::new().unwrap();
    let _config = claude_config_override(&fake_home.path().join(".claude.json"));

    let _homes = crate::test_support::codex_homes_override(&fake_home.path().join("homes"));
    let runtime_state = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(ClaudeDriver.provision_workspace(workspace.path(), "hello prompt", "run-1"))
        .unwrap();
    assert!(
        runtime_state.is_some(),
        "Claude records its private input home for retention"
    );

    // Prompt file at the descriptor-derived path.
    let prompt_path = workspace.path().join(".claude").join("initial-prompt.txt");
    assert!(
        prompt_path.exists(),
        "prompt file must exist at {}",
        prompt_path.display()
    );
    assert_eq!(std::fs::read_to_string(&prompt_path).unwrap(), "hello prompt");

    // Gitignore must exist and catch all files.
    let gitignore_path = workspace.path().join(".claude").join(".gitignore");
    assert!(gitignore_path.exists(), ".gitignore must exist");
    assert_eq!(std::fs::read_to_string(&gitignore_path).unwrap(), "*\n");

    // Pre-trust must have seeded ~/.claude.json.
    let claude_json = fake_home.path().join(".claude.json");
    assert!(claude_json.exists(), "~/.claude.json must have been written");
    let val: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&claude_json).unwrap()).unwrap();
    let key = workspace.path().display().to_string();
    assert_eq!(val["projects"][&key]["hasTrustDialogAccepted"], true);
}

#[tokio::test]
async fn teardown_workspace_is_a_no_op() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("marker.txt"), "untouched").unwrap();

    ClaudeDriver
        .teardown_workspace(Some(workspace.path()), "run-1", None)
        .await
        .unwrap();

    // Bit-identical to before: nothing in the workspace changed.
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("marker.txt")).unwrap(),
        "untouched",
    );
    assert_eq!(
        std::fs::read_dir(workspace.path()).unwrap().count(),
        1,
        "teardown must not create or remove any files in the workspace",
    );
}

#[tokio::test]
async fn teardown_workspace_succeeds_with_no_workspace_path() {
    // Callers pass `None` when the workspace path was never recorded or
    // was already cleared by a racing teardown; the no-op impl must not
    // require a path to succeed.
    ClaudeDriver.teardown_workspace(None, "run-1", None).await.unwrap();
}

fn spawn_request(model: &str) -> SpawnRequest<'_> {
    SpawnRequest {
        model,
        effort: None,
        settings_path: None,
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: None,
    }
}

#[test]
fn spawn_invocation_uses_descriptor_paths() {
    let plan = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
    let expected_cat = format!("python3 -I {}/initial-prompt.py", CLAUDE_DESCRIPTOR.config_dir);
    assert!(
        plan.command.contains(&expected_cat),
        "spawn invocation must read from descriptor paths; got: {}",
        plan.command,
    );
}

#[test]
fn spawn_invocation_unsets_anthropic_api_key() {
    // Claude must authenticate via OAuth credentials, not a stray
    // ANTHROPIC_API_KEY inherited from the worker pane's shell profile.
    let plan = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
    assert_eq!(
        plan.env,
        vec![EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned())],
        "spawn plan must unset ANTHROPIC_API_KEY; got: {:?}",
        plan.env,
    );
}

#[test]
fn spawn_invocation_disallows_ask_user_question() {
    // `AskUserQuestion` opens a mid-turn interactive prompt with no Stop
    // boundary, so it is not gated by --permission-mode or the
    // settings-file deny rules (see the comment at the call site in
    // spawn_invocation). --disallowedTools is the only lever that
    // removes it from the worker's tool surface — verified present
    // regardless of which --permission-mode branch this spawn takes.
    // Equals form is required: the CLI flag is variadic and a
    // space-separated value would consume a following positional as
    // another tool name. The next token after the flag must still be
    // another option, not the prompt.
    const FLAG: &str = "--disallowedTools=AskUserQuestion";
    for model in ["sonnet", "opus"] {
        let cmd = ClaudeDriver.spawn_invocation(spawn_request(model)).command;
        let Some((_, rest)) = cmd.split_once(FLAG) else {
            panic!("worker spawn for model {model:?} must disallow AskUserQuestion; got: {cmd}");
        };
        let after = rest.trim_start();
        assert!(
            after.starts_with("--"),
            "disallowedTools must be followed by another option, not a positional; got: {cmd}",
        );
    }
}

#[test]
fn spawn_invocation_always_passes_autocompact_with_no_flag() {
    let plan = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
    assert!(
        plan.command.contains("--autocompact 200k"),
        "Claude spawn must pass --autocompact 200k with no experiment flag; got: {}",
        plan.command
    );
    assert_eq!(
        ClaudeDriver
            .spawn_invocation_with_options(spawn_request("sonnet"), &LaunchOptions::default())
            .command,
        plan.command,
        "default launch options must match spawn_invocation, including auto-compact",
    );
    assert!(
        !plan.command.contains("worker_autocompact"),
        "spawn line must not mention the retired experiment key; got: {}",
        plan.command
    );
}

#[test]
fn spawn_invocation_with_lean_environment_adds_lean_flags_and_preserves_settings() {
    let settings = PathBuf::from("/tmp/boss-worker-settings/worker-lean.json");
    let req = SpawnRequest {
        model: "sonnet",
        effort: Some("high"),
        settings_path: Some(settings.as_path()),
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: None,
    };
    let control = ClaudeDriver.spawn_invocation(req);
    assert!(!control.command.contains("--disable-slash-commands"));
    assert!(!control.command.contains("--strict-mcp-config"));
    assert!(!control.command.contains("--setting-sources"));

    let treated = ClaudeDriver.spawn_invocation_with_options(
        req,
        &LaunchOptions {
            lean_environment: true,
            ..LaunchOptions::default()
        },
    );
    assert!(
        treated
            .command
            .contains("--disallowedTools=AskUserQuestion,Artifact,Workflow,ScheduleWakeup,SendFeedback,ReportFindings"),
        "lean launch must disallow AskUserQuestion and unused built-in tools; got: {}",
        treated.command
    );
    assert!(treated.command.contains("--disable-slash-commands"));
    assert!(treated.command.contains("--strict-mcp-config"));
    assert!(treated.command.contains("--setting-sources project,local"));
    assert!(
        treated
            .command
            .contains("--settings '/tmp/boss-worker-settings/worker-lean.json'"),
        "lean launch must keep --settings for Boss hooks; got: {}",
        treated.command
    );
    assert!(!treated.command.contains("--bare"));
    assert!(!treated.command.contains("--safe-mode"));
    assert_eq!(treated.env, control.env);

    assert!(
        treated.command.contains("--autocompact 200k"),
        "lean Claude spawn still auto-compacts; got: {}",
        treated.command
    );
}

#[test]
fn ranged_reads_lowers_the_read_output_cap_and_nothing_else() {
    let req = SpawnRequest {
        model: "sonnet",
        effort: Some("high"),
        settings_path: None,
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: None,
    };
    let control = ClaudeDriver.spawn_invocation(req);
    assert_eq!(control.env, vec![EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned())]);

    let treated = ClaudeDriver.spawn_invocation_with_options(
        req,
        &LaunchOptions {
            ranged_reads: true,
            ..LaunchOptions::default()
        },
    );
    assert_eq!(treated.command, control.command, "the cap is an env var, not a flag");
    assert_eq!(
        treated.env,
        vec![
            EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned()),
            EnvDirective::Set("CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS".to_owned(), "10000".to_owned()),
        ],
    );

    // The CI-watch guard is a hook, never a launch-line or env change.
    let ci_watch = ClaudeDriver.spawn_invocation_with_options(
        req,
        &LaunchOptions {
            ci_watch_guard: true,
            ..LaunchOptions::default()
        },
    );
    assert_eq!(ci_watch.command, control.command);
    assert_eq!(ci_watch.env, control.env);
}

#[test]
fn large_effort_addendum_has_no_human_confirmation_reading() {
    // Guards the three properties the addendum must hold: no phrasing
    // that reads as a request for human confirmation, the self-check
    // retained, and an explicit instruction for what to do when a
    // decision is genuinely open.
    let addendum = claude_prompt_addendum_for_level(EffortLevel::Large).expect("large effort carries an addendum");
    assert_eq!(
        claude_prompt_addendum_for_level(EffortLevel::Max),
        Some(addendum),
        "large and max must share the same addendum wording",
    );

    assert!(
        !addendum.contains("Confirm the approach"),
        "addendum must not use the ambiguous 'Confirm the approach' phrasing \
             that read as a request for human confirmation; got: {addendum}",
    );
    for banned in ["ask the human", "seek confirmation", "get approval"] {
        assert!(
            !addendum.to_ascii_lowercase().contains(banned),
            "addendum must not invite human confirmation via {banned:?}; got: {addendum}",
        );
    }
    // The self-check survives: the worker still checks its own plan
    // against the work item before writing code.
    assert!(
        addendum.contains("Check that plan against the task description yourself"),
        "addendum must keep the self-check; got: {addendum}",
    );
    // The correction is explicit, not merely an omission.
    assert!(
        addendum.contains("do not ask anyone to confirm scope"),
        "addendum must explicitly redirect the confirmation to the worker itself; got: {addendum}",
    );
    // Genuinely underspecified work still has an instruction: pick, say
    // why, and continue — this must not turn into silent guessing.
    assert!(
        addendum.contains("state which you picked and why") && addendum.contains("continue"),
        "addendum must tell the worker what to do when a decision is genuinely open; got: {addendum}",
    );
}

#[test]
fn permission_mode_override_forces_mode_and_suppresses_skip_permissions() {
    // A non-auto model + non_opus_auto_mode=false would normally spawn with
    // `--dangerously-skip-permissions` (which bypasses the settings
    // allow/deny rules). The override must win and suppress that entirely,
    // so the capability-restricted answer agent always runs deny-by-default.
    let plan = ClaudeDriver.spawn_invocation(SpawnRequest {
        permission_mode_override: Some("dontAsk"),
        ..spawn_request("sonnet")
    });
    let cmd = plan.command;
    assert!(
        cmd.contains("--permission-mode dontAsk"),
        "expected forced dontAsk; got: {cmd}"
    );
    assert!(
        !cmd.contains("--dangerously-skip-permissions"),
        "override must suppress --dangerously-skip-permissions; got: {cmd}",
    );
    assert!(
        !cmd.contains("--permission-mode auto"),
        "override must suppress auto; got: {cmd}"
    );

    // Without an override, the default per-model behaviour is unchanged.
    let default_cmd = ClaudeDriver.spawn_invocation(spawn_request("sonnet")).command;
    assert!(
        default_cmd.contains("--dangerously-skip-permissions"),
        "got: {default_cmd}"
    );
}

// ── pre-trust (~/.claude.json folder-trust seeding) ────────────────────
//
// Moved here with `pre_trust_workspace_in` from `worker_setup_tests.rs`.

#[test]
fn pre_trust_creates_config_when_absent() {
    let dir = TempDir::new().unwrap();
    let config = dir.path().join(".claude.json");
    let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-001");

    pre_trust_workspace_in(&config, &workspace).unwrap();

    let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    let key = workspace.display().to_string();
    assert_eq!(value["projects"][&key]["hasTrustDialogAccepted"], true);
    // The onboarding counter is seeded so onboarding doesn't re-prompt.
    assert_eq!(value["projects"][&key]["projectOnboardingSeenCount"], 0);
}

#[test]
fn pre_trust_preserves_other_projects_and_top_level_keys() {
    let dir = TempDir::new().unwrap();
    let config = dir.path().join(".claude.json");
    // A realistic config: a top-level key plus another project with
    // its own state. Pre-trust must leave both untouched.
    let existing = serde_json::json!({
        "numStartups": 42,
        "projects": {
            "/some/other/project": {
                "hasTrustDialogAccepted": true,
                "lastCost": 1.23,
            },
        },
    });
    std::fs::write(&config, serde_json::to_string_pretty(&existing).unwrap()).unwrap();

    let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-002");
    pre_trust_workspace_in(&config, &workspace).unwrap();

    let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    // Top-level key and the pre-existing project survive verbatim.
    assert_eq!(value["numStartups"], 42);
    assert_eq!(value["projects"]["/some/other/project"]["lastCost"], 1.23);
    assert_eq!(value["projects"]["/some/other/project"]["hasTrustDialogAccepted"], true);
    // The new workspace is now trusted.
    let key = workspace.display().to_string();
    assert_eq!(value["projects"][&key]["hasTrustDialogAccepted"], true);
}

#[test]
fn pre_trust_is_a_noop_when_already_trusted() {
    let dir = TempDir::new().unwrap();
    let config = dir.path().join(".claude.json");
    let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-003");
    let key = workspace.display().to_string();
    // Existing entry already trusted, with an extra field a live
    // claude session would have written.
    let existing = serde_json::json!({
        "projects": {
            &key: { "hasTrustDialogAccepted": true, "lastSessionId": "abc" },
        },
    });
    let serialized = serde_json::to_string_pretty(&existing).unwrap();
    std::fs::write(&config, &serialized).unwrap();

    pre_trust_workspace_in(&config, &workspace).unwrap();

    // The file is left byte-for-byte unchanged: no rewrite of the
    // shared config when the workspace is already trusted.
    assert_eq!(std::fs::read_to_string(&config).unwrap(), serialized);
}

#[test]
fn pre_trust_leaves_corrupt_config_untouched() {
    let dir = TempDir::new().unwrap();
    let config = dir.path().join(".claude.json");
    let garbage = "{ this is not valid json";
    std::fs::write(&config, garbage).unwrap();

    let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-004");
    let err = pre_trust_workspace_in(&config, &workspace).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    // The corrupt file must NOT be clobbered — we'd rather skip
    // pre-trust than destroy the user's config.
    assert_eq!(std::fs::read_to_string(&config).unwrap(), garbage);
}

#[test]
fn pre_trust_treats_empty_config_as_fresh() {
    let dir = TempDir::new().unwrap();
    let config = dir.path().join(".claude.json");
    std::fs::write(&config, "   \n").unwrap();

    let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-005");
    pre_trust_workspace_in(&config, &workspace).unwrap();

    let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    let key = workspace.display().to_string();
    assert_eq!(value["projects"][&key]["hasTrustDialogAccepted"], true);
}

/// Claude Code is a long-lived interactive TUI that reads stdin for the
/// whole session, so mid-turn pane input lands in its composer and is
/// submitted as the next prompt. This is what makes `probe --urgent`
/// deliverable at a tool boundary; a regression here silently makes every
/// urgent probe undeliverable again.
#[test]
fn claude_buffers_mid_turn_pane_input() {
    assert_eq!(ClaudeDriver.mid_turn_pane_input(), MidTurnPaneInput::Buffers);
    assert!(ClaudeDriver.mid_turn_pane_input().buffers());
}

#[test]
fn claude_control_verbs_match_existing_pane_behaviour() {
    assert_eq!(ClaudeDriver.probe(), ProbeDelivery::PaneText);
    assert_eq!(ClaudeDriver.interrupt(), InterruptDelivery::PaneEsc);
    assert_eq!(ClaudeDriver.stop(), StopDelivery::ProcessOnly);
    assert_eq!(ClaudeDriver.reap(), ReapDelivery::ProcessGroup);
}

#[test]
fn claude_hook_wiring_destination_is_worker_settings_file() {
    let wiring = expect_hook_callback(ClaudeDriver.progress_observation_wiring(&sample_config()));
    assert_eq!(wiring.destination, HookWiringDestination::WorkerSettingsFile);
}

/// Claude's process outlives every turn, so its exit is *always* a death
/// and every process-liveness reaper must keep firing on it unchanged.
/// Pinned here rather than left implicit in the trait default: the
/// one-turn-per-process exemption exists for `codex exec`, and Claude must
/// never drift into it.
#[test]
fn claude_worker_process_is_persistent() {
    use super::super::WorkerProcessLifetime;
    assert_eq!(
        ClaudeDriver.worker_process_lifetime(),
        WorkerProcessLifetime::Persistent
    );
}
