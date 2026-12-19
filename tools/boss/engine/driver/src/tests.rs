//! Unit tests for the driver-abstraction vocabulary defined in `lib.rs`.

use super::*;

/// Each driver's `prompt_addendum_for_level` table must return the shared
/// `LARGE_EFFORT_PROMPT_ADDENDUM` constant for `large`/`max`, not a forked
/// copy of the same sentence. The wording-property test lives in
/// `claude.rs`; this one is what would catch a driver re-forking its own
/// literal.
#[test]
fn large_effort_addendum_is_shared_across_drivers() {
    let registry = registry::DriverRegistry::default();
    for slug in registry.slugs() {
        let driver = registry.require(slug).expect("slug came from the registry");
        let descriptor = driver.descriptor();
        for level in [EffortLevel::Large, EffortLevel::Max] {
            assert_eq!(
                (descriptor.model_menu.prompt_addendum_for_level)(level),
                Some(LARGE_EFFORT_PROMPT_ADDENDUM),
                "{slug} {level:?} addendum must be the shared constant, not a forked literal",
            );
        }
    }
}

fn command_is_refusal(command: &str) -> bool {
    command.contains("refused") || command.contains("failed") || command.contains("exit 1")
}

fn command_mentions_exec_token(command: &str, name: &str) -> bool {
    command
        .split_whitespace()
        .any(|tok| tok == name || tok.ends_with(&format!("/{name}")))
}

/// Probe and launch share one lookup: PATH spawn execs the lookup token,
/// an env override is authoritative with no PATH fallback, and a bundled
/// runtime is the resolver launch uses — never a PATH copy.
#[test]
fn every_registered_driver_spawn_exec_matches_lookup() {
    let registry = registry::DriverRegistry::default();
    for slug in registry.slugs() {
        let driver = registry.require(slug).expect("slug came from the registry");
        let lookup = driver.local_binary_lookup();
        match lookup {
            LocalBinaryLookup::Path(name) => {
                let request = SpawnRequest::builder()
                    .model(driver.descriptor().model_menu.engine_default)
                    .non_opus_auto_mode(false)
                    .build();
                let command = driver.spawn_invocation(request).command;
                if command_is_refusal(&command) {
                    continue;
                }
                assert!(
                    command_mentions_exec_token(&command, name),
                    "{slug} Path spawn must exec {name}: {command}"
                );
            }
            LocalBinaryLookup::OverrideThenPath { binary, env } => {
                let lookup = LocalBinaryLookup::OverrideThenPath { binary, env };
                assert!(lookup.is_available_with_env(|_| true, |_| true, |_| None));
                assert!(!lookup.is_available_with_env(|_| false, |_| true, |_| None));
                let override_path = PathBuf::from("/tmp/boss-override-bin");
                assert!(lookup.is_available_with_env(
                    |_| false,
                    |path| path == override_path.as_path(),
                    |_| Some(override_path.clone().into()),
                ));
                assert!(!lookup.is_available_with_env(|_| true, |_| false, |_| Some("/missing-override".into()),));
            }
            LocalBinaryLookup::Bundled { resolve } => {
                let lookup = LocalBinaryLookup::Bundled { resolve };
                assert!(
                    !lookup.is_available_with(|_| true, |_| false),
                    "{slug} bundled lookup must ignore PATH"
                );
                match resolve() {
                    Some(path) => {
                        assert!(lookup.is_available_with(|_| false, |p| p == path.as_path()));
                        let request = SpawnRequest::builder()
                            .model(driver.descriptor().model_menu.engine_default)
                            .non_opus_auto_mode(false)
                            .build();
                        let command = driver.spawn_invocation(request).command;
                        if !command_is_refusal(&command) {
                            assert!(
                                command.contains(&path.display().to_string()),
                                "{slug} bundled spawn must exec {}: {command}",
                                path.display()
                            );
                        }
                    }
                    None => {
                        assert!(!lookup.is_available_with(|_| true, |_| true));
                    }
                }
            }
        }
    }
}

#[test]
fn bedrock_harness_off_follows_codex_path_lookup() {
    let _guard = test_support::bedrock_opencode_override(false);
    let registry = registry::DriverRegistry::default();
    let driver = registry.get("bedrock").expect("bedrock is registered");
    assert_eq!(driver.descriptor().binary, "codex");
    assert_eq!(driver.local_binary_lookup(), LocalBinaryLookup::Path("codex"));
}

/// The trait default must be the *safe* answer. A new driver that says
/// nothing about mid-turn stdin gets `Rejects`, so the engine never writes
/// into a pane whose foreground process might leave the bytes in the tty
/// for the interactive shell to execute. Buffering has to be claimed
/// deliberately, with evidence about the process.
#[test]
fn mid_turn_pane_input_defaults_to_rejects() {
    let stub = test_support::StubDriver::new(test_support::stub_descriptor(), CapabilitySet::new([]));
    assert_eq!(stub.mid_turn_pane_input(), MidTurnPaneInput::Rejects);
    assert!(!MidTurnPaneInput::Rejects.buffers());
    assert!(MidTurnPaneInput::Buffers.buffers());
}

/// ControlVerbs defaults are the safe answers: probe/interrupt absent
/// (fire-and-forget), stop/reap always available at the process level.
#[test]
fn control_verbs_default_to_safe_answers() {
    let stub = test_support::StubDriver::new(test_support::stub_descriptor(), CapabilitySet::new([]));
    assert_eq!(stub.probe(), ProbeDelivery::Unsupported);
    assert_eq!(stub.interrupt(), InterruptDelivery::Unsupported);
    assert_eq!(stub.stop(), StopDelivery::ProcessOnly);
    assert_eq!(stub.reap(), ReapDelivery::ProcessGroup);
}

#[test]
fn hook_wiring_destination_defaults_to_worker_settings_file() {
    assert_eq!(
        HookWiringDestination::default(),
        HookWiringDestination::WorkerSettingsFile,
    );
    let wiring = ProgressObservationWiring::default();
    assert_eq!(wiring.destination, HookWiringDestination::WorkerSettingsFile);
    assert!(wiring.hooks.is_empty());
}

/// The trait default must reproduce the behaviour every process-liveness
/// reaper had before this property existed: a vanished process is a dead
/// worker. A driver only escapes that by declaring one-turn-per-process
/// deliberately — silence must never buy an exemption from being reaped.
#[test]
fn worker_process_lifetime_defaults_to_persistent() {
    let stub = test_support::StubDriver::new(test_support::stub_descriptor(), CapabilitySet::new([]));
    assert_eq!(stub.worker_process_lifetime(), WorkerProcessLifetime::Persistent);
}

/// All three document-producing / design-family kinds (`Design`,
/// `Investigation`, `DesignPostmortem` — Codex-eligibility Phase 2) escalate
/// the same pair to required-strict, not just `Design`.
#[test]
fn required_strict_capabilities_refuse_absent_driver() {
    // Design, Investigation, and DesignPostmortem are the document-
    // producing kinds (Phase 2 of the Grok rollout) and share the same
    // required-strict escalation.
    for kind in [TaskKind::Design, TaskKind::Investigation, TaskKind::DesignPostmortem] {
        let reqs = KindRequirements::for_kind(kind.clone(), None);
        let no_caps = CapabilitySet::new([]);
        assert_eq!(
            reqs.resolve_absence_disposition(Capability::StructuredOutput, &no_caps),
            Some(AbsenceDisposition::Refuse),
            "{kind:?} must refuse absent StructuredOutput",
        );
        assert_eq!(
            reqs.resolve_absence_disposition(Capability::ToolUseInterception, &no_caps),
            Some(AbsenceDisposition::Refuse),
            "{kind:?} must refuse absent ToolUseInterception",
        );

        let all_caps = CapabilitySet::new([Capability::StructuredOutput, Capability::ToolUseInterception]);
        assert_eq!(
            reqs.resolve_absence_disposition(Capability::StructuredOutput, &all_caps),
            None,
            "{kind:?} must resolve to None when the driver provides the capability",
        );
    }
}

#[test]
fn non_strict_capability_uses_default_disposition() {
    let reqs = KindRequirements::for_kind(TaskKind::Design, None);
    let no_caps = CapabilitySet::new([]);

    // ModelAndEffortMenu is not required-strict for Design; default is Degrade.
    assert_eq!(
        reqs.resolve_absence_disposition(Capability::ModelAndEffortMenu, &no_caps),
        Some(AbsenceDisposition::Degrade),
    );
}

#[test]
fn provided_capability_resolves_to_none() {
    let reqs = KindRequirements::for_kind(TaskKind::Design, None);
    let all_caps = CapabilitySet::new([Capability::StructuredOutput, Capability::ToolUseInterception]);

    assert_eq!(
        reqs.resolve_absence_disposition(Capability::StructuredOutput, &all_caps),
        None,
    );
}

#[test]
fn absence_override_takes_precedence_over_default() {
    let caps =
        CapabilitySet::new([]).with_absence_override(Capability::ToolUseInterception, AbsenceDisposition::Refuse);

    // Default for ToolUseInterception is Degrade; override makes it Refuse.
    assert_eq!(
        caps.absence_disposition(Capability::ToolUseInterception),
        AbsenceDisposition::Refuse,
    );
}

/// The document-producing / design-family kinds (`Design`, `Investigation`,
/// `DesignPostmortem`) are covered separately by
/// `required_strict_capabilities_refuse_absent_driver` — they DO escalate.
#[test]
fn task_kind_has_no_strict_requirements_by_default() {
    // Design, Investigation, and DesignPostmortem are deliberately
    // excluded here — they are the document-producing kinds and DO
    // carry strict requirements (see `required_strict_capabilities_refuse_absent_driver`).
    for kind in [
        TaskKind::Chore,
        TaskKind::Followup,
        TaskKind::ProjectTask,
        TaskKind::Revision,
        TaskKind::Task,
    ] {
        let reqs = KindRequirements::for_kind(kind.clone(), None);
        assert!(
            !reqs.is_required_strict(Capability::StructuredOutput),
            "{kind:?} should not require-strict StructuredOutput",
        );
        assert!(
            !reqs.is_required_strict(Capability::ToolUseInterception),
            "{kind:?} should not require-strict ToolUseInterception",
        );
    }
}

/// `ExecutionKind::ConflictResolution` and `ExecutionKind::CiRemediation`
/// require-strict `CommandOutcomeObservation` regardless of the underlying
/// task kind — the escalation comes from the execution, not the row.
#[test]
fn conflict_resolution_and_ci_remediation_require_strict_command_outcome_observation() {
    for execution_kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
        for task_kind in [TaskKind::Chore, TaskKind::Task, TaskKind::Revision] {
            let reqs = KindRequirements::for_kind(task_kind.clone(), Some(&execution_kind));
            assert!(
                reqs.is_required_strict(Capability::CommandOutcomeObservation),
                "{execution_kind} over {task_kind:?} should require-strict CommandOutcomeObservation",
            );
        }
    }
}

/// Every other execution kind — and no execution context at all — leaves
/// `CommandOutcomeObservation` at its ordinary (non-strict) disposition.
#[test]
fn ordinary_execution_kinds_do_not_require_strict_command_outcome_observation() {
    let reqs = KindRequirements::for_kind(TaskKind::Chore, None);
    assert!(!reqs.is_required_strict(Capability::CommandOutcomeObservation));

    for execution_kind in [
        ExecutionKind::TaskImplementation,
        ExecutionKind::ChoreImplementation,
        ExecutionKind::RevisionImplementation,
    ] {
        let reqs = KindRequirements::for_kind(TaskKind::Chore, Some(&execution_kind));
        assert!(
            !reqs.is_required_strict(Capability::CommandOutcomeObservation),
            "{execution_kind} should not require-strict CommandOutcomeObservation",
        );
    }
}

/// Codex, Grok, Agy, and `agy-3p` fail the dispatch gate for conflict
/// resolution / CI remediation because none of them declares
/// `CommandOutcomeObservation`; Claude, which does declare it, clears the
/// gate. This is the actual mechanism behind PR #2625's fix — allocation and
/// spawn both go through `check_dispatch`, so proving it here proves both
/// call sites. `agy-3p` shares the Antigravity capability set.
#[test]
fn codex_grok_and_agy_refuse_conflict_resolution_and_ci_remediation() {
    let registry = crate::registry::DriverRegistry::default();
    for execution_kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
        for slug in ["codex", "grok", "agy", "agy-3p"] {
            let err = registry
                .resolver(slug)
                .unwrap()
                .check_dispatch(&TaskKind::Chore, Some(&execution_kind))
                .unwrap_err();
            assert!(
                err.refused.contains(&Capability::CommandOutcomeObservation),
                "{slug} must refuse {execution_kind} for lacking CommandOutcomeObservation: {:?}",
                err.refused,
            );
        }
        registry
            .resolver("claude")
            .unwrap()
            .check_dispatch(&TaskKind::Chore, Some(&execution_kind))
            .unwrap_or_else(|e| panic!("claude declares CommandOutcomeObservation and must clear the gate: {e}"));
    }
}

#[test]
fn spawn_and_prompt_composition_refuse_when_absent() {
    assert_eq!(
        Capability::Spawn.default_absence_disposition(),
        AbsenceDisposition::Refuse,
    );
    assert_eq!(
        Capability::PromptComposition.default_absence_disposition(),
        AbsenceDisposition::Refuse,
    );
    assert_eq!(
        Capability::WorkspaceProvisioning.default_absence_disposition(),
        AbsenceDisposition::Refuse,
    );
    assert_eq!(
        Capability::PermissionPolicy.default_absence_disposition(),
        AbsenceDisposition::Refuse,
    );
}

#[test]
fn progress_and_turn_boundary_synthesize_when_absent() {
    assert_eq!(
        Capability::ProgressObservation.default_absence_disposition(),
        AbsenceDisposition::Synthesize,
    );
    assert_eq!(
        Capability::TurnBoundary.default_absence_disposition(),
        AbsenceDisposition::Synthesize,
    );
}

#[test]
fn awaiting_input_signal_degrades_when_absent_not_synthesizes() {
    // Must never be Synthesize: Boss must not guess WaitingForInput
    // from a lower-fidelity signal when the driver can't back it.
    assert_eq!(
        Capability::AwaitingInputSignal.default_absence_disposition(),
        AbsenceDisposition::Degrade,
    );
}

#[test]
fn command_outcome_observation_degrades_when_absent_not_synthesizes() {
    // Must never be Synthesize: Boss must not guess a command's
    // exit status from activity alone when the driver never observed it
    // (Codex's rollout `exit_code`/`status` fields are unreliable —
    // sometimes absent, projection-dropped, or truncated-unparseable).
    assert_eq!(
        Capability::CommandOutcomeObservation.default_absence_disposition(),
        AbsenceDisposition::Degrade,
    );
}

#[test]
fn post_hoc_interception_action_variants_are_distinct() {
    assert_eq!(PostHocInterceptionAction::Accept, PostHocInterceptionAction::Accept);
    let edit = PostHocInterceptionAction::RequestEdit {
        reason: "bad content".to_owned(),
    };
    assert_ne!(PostHocInterceptionAction::Accept, edit);
}

#[test]
fn driver_default_registers_no_post_hoc_interception_fn() {
    // A driver that never overrides `post_hoc_interception` (every driver
    // today, including Claude) must resolve to `None` — the trait
    // default. Degrade-path dispatch relies on this to mean "no
    // registered fn" rather than a stale/leftover Some.
    let driver = StubDriver::new(stub_descriptor(), CapabilitySet::new([]));
    assert!(driver.post_hoc_interception().is_none());
}

#[test]
fn stub_driver_registers_and_invokes_post_hoc_interception_fn() {
    fn always_request_edit(
        _tool_name: &str,
        _tool_input: &serde_json::Value,
        _tool_output: &serde_json::Value,
    ) -> PostHocInterceptionAction {
        PostHocInterceptionAction::RequestEdit {
            reason: "fixture".to_owned(),
        }
    }

    let driver =
        StubDriver::new(stub_descriptor(), CapabilitySet::new([])).with_post_hoc_interception(always_request_edit);
    let f = driver.post_hoc_interception().expect("fn was registered");
    assert_eq!(
        f("Bash", &serde_json::Value::Null, &serde_json::Value::Null),
        PostHocInterceptionAction::RequestEdit {
            reason: "fixture".to_owned(),
        },
    );
}

#[test]
fn tool_use_interception_wiring_default_is_empty() {
    let wiring = ToolUseInterceptionWiring::default();
    assert!(wiring.pre_tool_use_hooks.is_empty());
}

#[test]
fn tool_use_interception_config_fields_are_accessible() {
    let config = ToolUseInterceptionConfig {
        feature_flags_path: None,
        data_dir: Some(PathBuf::from("/Library/Boss")),
        path_guard_script: Some(PathBuf::from("/tmp/boss-path-guard.py")),
        checkleft_guard_script: Some(PathBuf::from("/tmp/boss-checkleft-push-guard.py")),
        git_store_guard_script: None,
        is_revision: true,
        is_standard_worker: true,
        is_reviewer: false,
        is_review_guide: false,
        disable_ci_polling_guard: false,
        run_id: Some("run-1".into()),
        workspace_path: Some(PathBuf::from("/ws")),
    };
    assert!(config.is_revision);
    assert!(config.is_standard_worker);
    assert!(!config.is_reviewer);
    assert_eq!(config.data_dir.unwrap(), PathBuf::from("/Library/Boss"));
    assert_eq!(config.run_id.as_deref(), Some("run-1"));
}

#[test]
fn rich_fidelity_reuses_the_passed_in_default_threshold_unchanged() {
    // Claude declares Rich; the sweep must reuse whatever threshold it is
    // configured with (30 min in production) so its behaviour is
    // unchanged by this mapping existing.
    assert_eq!(ProgressFidelity::Rich.stale_threshold_secs(1_800), Some(1_800));
    assert_eq!(ProgressFidelity::Rich.stale_threshold_secs(42), Some(42));
}

#[test]
fn coarse_and_minimal_fidelity_are_exempt_from_cadence_staleness() {
    assert_eq!(ProgressFidelity::Coarse.stale_threshold_secs(1_800), None);
    assert_eq!(ProgressFidelity::Minimal.stale_threshold_secs(1_800), None);
}

#[test]
fn all_capabilities_covers_every_variant() {
    let all: Vec<_> = Capability::all().collect();
    // Every variant must appear exactly once.
    assert_eq!(all.len(), 14, "Capability::all() must cover all 14 variants");
    // Spot-check a few to ensure the enum and all() stay in sync.
    assert!(all.contains(&Capability::Spawn));
    assert!(all.contains(&Capability::StructuredOutput));
    assert!(all.contains(&Capability::PromptComposition));
}

#[test]
fn capability_resolver_returns_ok_plan_when_no_refused_caps() {
    // A driver that provides every capability must always yield Ok for any kind.
    let all_caps = CapabilitySet::new(Capability::all());
    let driver = StubDriver::new(stub_descriptor(), all_caps);
    let resolver = CapabilityResolver::new(&driver);
    let plan = resolver.check_dispatch(&TaskKind::Design, None).unwrap();
    assert!(plan.is_full_fidelity(), "full-capability driver must be full-fidelity");
    assert_eq!(plan.driver_name, "stub");
}

#[test]
fn capability_resolver_refuses_design_task_without_structured_output() {
    // Design, Investigation, and DesignPostmortem must all refuse
    // cleanly for a driver that declares neither required-strict
    // capability — proving the refuse path is real for every
    // document-producing kind, not just Design.
    for kind in [TaskKind::Design, TaskKind::Investigation, TaskKind::DesignPostmortem] {
        let caps = CapabilitySet::new([Capability::Spawn, Capability::PromptComposition]);
        let driver = StubDriver::new(stub_descriptor(), caps);
        let resolver = CapabilityResolver::new(&driver);
        let err = resolver.check_dispatch(&kind, None).unwrap_err();
        assert!(
            err.refused.contains(&Capability::StructuredOutput),
            "{kind:?} must refuse StructuredOutput when absent: {:?}",
            err.refused,
        );
        assert!(
            err.refused.contains(&Capability::ToolUseInterception),
            "{kind:?} must refuse ToolUseInterception when absent: {:?}",
            err.refused,
        );
    }
}

#[test]
fn capability_resolver_refuses_any_kind_without_spawn() {
    // Spawn has Refuse as its global default; any kind without Spawn fails.
    let caps = CapabilitySet::new(Capability::all().filter(|c| *c != Capability::Spawn));
    let driver = StubDriver::new(stub_descriptor(), caps);
    let resolver = CapabilityResolver::new(&driver);
    let err = resolver.check_dispatch(&TaskKind::Chore, None).unwrap_err();
    assert!(
        err.refused.contains(&Capability::Spawn),
        "Spawn must be refused when absent: {:?}",
        err.refused,
    );
}

#[test]
fn dispatch_plan_degraded_and_synthesized_populated_for_partial_driver() {
    // ModelAndEffortMenu is Degrade by default; ProgressObservation is Synthesize.
    let caps = CapabilitySet::new(
        Capability::all().filter(|c| *c != Capability::ModelAndEffortMenu && *c != Capability::ProgressObservation),
    );
    let driver = StubDriver::new(stub_descriptor(), caps);
    let resolver = CapabilityResolver::new(&driver);
    let plan = resolver.check_dispatch(&TaskKind::Chore, None).unwrap();
    assert!(!plan.is_full_fidelity());
    assert!(
        plan.degraded.contains(&Capability::ModelAndEffortMenu),
        "ModelAndEffortMenu must appear in degraded: {:?}",
        plan.degraded,
    );
    assert!(
        plan.synthesized.contains(&Capability::ProgressObservation),
        "ProgressObservation must appear in synthesized: {:?}",
        plan.synthesized,
    );
}

#[test]
fn capability_gate_error_message_names_driver_and_refused_caps() {
    let err = CapabilityGateError {
        driver_name: "copilot",
        driver_label: "GitHub Copilot CLI",
        task_kind: TaskKind::Design,
        refused: vec![Capability::StructuredOutput, Capability::ToolUseInterception],
    };
    let msg = err.to_string();
    assert!(msg.contains("GitHub Copilot CLI"), "error must name the driver label");
    assert!(msg.contains("design"), "error must name the task kind");
    assert!(msg.contains("StructuredOutput"), "error must name refused caps");
    assert!(msg.contains("ToolUseInterception"), "error must name refused caps");
}

// ── Test-only stub driver ──────────────────────────────────────────────
//
// Shared with other crates' tests via `crate::test_support::StubDriver`;
// see that module's doc comment.

use crate::test_support::{StubDriver, stub_descriptor};

#[test]
fn a_driver_declaring_no_turn_boundary_reports_none() {
    // The absence case the (deliberately unbuilt) engine-side synthesizer
    // would cover: no boundary from the driver, for any event.
    let driver = StubDriver::new(stub_descriptor(), CapabilitySet::new([]));
    assert!(
        driver
            .turn_boundary(&WorkerEvent::Stop {
                session_id: "sess-1".to_owned(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            })
            .is_none(),
        "a driver without Capability::TurnBoundary must not claim a boundary",
    );
}

// ── pr_url_capture_feed / default_pr_url_capture_feed ──────────────────

#[test]
fn default_feed_reads_claude_bash_stdout_stderr_shape() {
    let input = serde_json::json!({
        "command": "cube pr create --branch boss/exec_x --title t"
    });
    let response = serde_json::json!({
        "stdout": "https://github.com/spinyfin/mono/pull/458",
        "stderr": "",
    });
    let feed = default_pr_url_capture_feed("Bash", &input, &response).expect("feed");
    assert_eq!(feed.output_text, "https://github.com/spinyfin/mono/pull/458");
    assert_eq!(feed.command, "cube pr create --branch boss/exec_x --title t");
    assert_eq!(
        boss_engine_structured_output::pr_url::find_first_pr_url(&feed.output_text).as_deref(),
        Some("https://github.com/spinyfin/mono/pull/458"),
    );
}

#[test]
fn default_feed_prefers_stdout_url_over_stderr_url() {
    let input = serde_json::json!({ "command": "gh pr create --title t" });
    let response = serde_json::json!({
        "stdout": "https://github.com/spinyfin/mono/pull/458",
        "stderr": "https://github.com/spinyfin/mono/pull/100",
    });
    let feed = default_pr_url_capture_feed("Bash", &input, &response).expect("feed");
    assert_eq!(
        boss_engine_structured_output::pr_url::find_first_pr_url(&feed.output_text).as_deref(),
        Some("https://github.com/spinyfin/mono/pull/458"),
    );
}

#[test]
fn default_feed_falls_back_to_stderr_when_stdout_empty() {
    let input = serde_json::json!({ "command": "gh pr create --title t" });
    let response = serde_json::json!({
        "stdout": "",
        "stderr": "Created: https://github.com/spinyfin/mono/pull/458\n",
    });
    let feed = default_pr_url_capture_feed("Bash", &input, &response).expect("feed");
    assert_eq!(
        boss_engine_structured_output::pr_url::find_first_pr_url(&feed.output_text).as_deref(),
        Some("https://github.com/spinyfin/mono/pull/458"),
    );
}

#[test]
fn default_feed_reads_codex_aggregated_output_string_shape() {
    // Mirrors what a stdout-JSONL normaliser emits after mapping
    // `item.command` / `item.aggregated_output` onto PostToolUse as
    // bare strings (see stdout-progress Codex-shaped test driver).
    let input = serde_json::json!("/bin/zsh -lc 'cube pr create --branch boss/x --title t'");
    let response = serde_json::json!("https://github.com/spinyfin/mono/pull/99\n");
    let feed = default_pr_url_capture_feed("Bash", &input, &response).expect("feed");
    assert_eq!(feed.command, "/bin/zsh -lc 'cube pr create --branch boss/x --title t'");
    assert_eq!(
        boss_engine_structured_output::pr_url::find_first_pr_url(&feed.output_text).as_deref(),
        Some("https://github.com/spinyfin/mono/pull/99"),
    );
}

#[test]
fn default_feed_rejects_non_bash_tools() {
    let input = serde_json::json!({ "command": "gh pr create" });
    let response = serde_json::json!({
        "stdout": "https://github.com/spinyfin/mono/pull/1",
    });
    assert!(default_pr_url_capture_feed("Read", &input, &response).is_none());
}

#[test]
fn default_feed_rejects_unrecognised_response_shape() {
    let input = serde_json::json!({ "command": "gh pr create" });
    assert!(default_pr_url_capture_feed("Bash", &input, &serde_json::json!(null)).is_none());
    assert!(default_pr_url_capture_feed("Bash", &input, &serde_json::json!(42)).is_none());
    assert!(default_pr_url_capture_feed("Bash", &input, &serde_json::json!({ "other": true })).is_none());
}

#[test]
fn trait_default_pr_url_capture_feed_matches_free_function() {
    // StubDriver uses the trait default; it must match the free function
    // so an un-overridden driver still feeds PR-URL capture.
    let driver = StubDriver::new(stub_descriptor(), CapabilitySet::new([]));
    let input = serde_json::json!("cube pr create --branch b");
    let response = serde_json::json!("see https://github.com/o/r/pull/7\n");
    assert_eq!(
        driver.pr_url_capture_feed("Bash", &input, &response),
        default_pr_url_capture_feed("Bash", &input, &response),
    );
}

// ── command_outcome_feed / default_command_outcome_feed ────────────────

#[test]
fn default_command_outcome_feed_covers_supported_payload_shapes() {
    let input = serde_json::json!({ "command": "bazel test //tools/boss/engine/..." });

    // Top-level numeric exit_code and camelCase exitCode.
    assert_eq!(
        default_command_outcome_feed("Bash", &input, &serde_json::json!({"output": "FAILED", "exit_code": 3})),
        Some(CommandOutcomeFeed {
            command: "bazel test //tools/boss/engine/...".into(),
            exit_code: 3,
        }),
    );
    assert_eq!(
        default_command_outcome_feed("Bash", &input, &serde_json::json!({"output": "ok", "exitCode": 0})),
        Some(CommandOutcomeFeed {
            command: "bazel test //tools/boss/engine/...".into(),
            exit_code: 0,
        }),
    );

    // Stringified exit_code (e.g. "7").
    assert_eq!(
        default_command_outcome_feed("Bash", &input, &serde_json::json!({"output": "boom", "exit_code": "7"})),
        Some(CommandOutcomeFeed {
            command: "bazel test //tools/boss/engine/...".into(),
            exit_code: 7,
        }),
    );

    // Nested metadata.exit_code (JSON object and JSON-encoded string).
    assert_eq!(
        default_command_outcome_feed(
            "Bash",
            &input,
            &serde_json::json!({"output": "boom\n", "metadata": {"exit_code": 127}})
        ),
        Some(CommandOutcomeFeed {
            command: "bazel test //tools/boss/engine/...".into(),
            exit_code: 127,
        }),
    );
    assert_eq!(
        default_command_outcome_feed(
            "Bash",
            &input,
            &serde_json::json!(r#"{"output":"boom\n","metadata":{"exit_code":1}}"#)
        ),
        Some(CommandOutcomeFeed {
            command: "bazel test //tools/boss/engine/...".into(),
            exit_code: 1,
        }),
    );

    // Content-block array with embedded JSON exit_code.
    let block_payload = r#"{"output":"exited badly\n","exit_code":137}"#;
    assert_eq!(
        default_command_outcome_feed(
            "Bash",
            &input,
            &serde_json::json!([{"type": "output_text", "text": block_payload}])
        ),
        Some(CommandOutcomeFeed {
            command: "bazel test //tools/boss/engine/...".into(),
            exit_code: 137,
        }),
    );

    // Codex cell envelope wrapping a chunk with exit_code.
    let cell_envelope = "Script completed\nWall time 17.7 seconds\nOutput:\n{\"chunk_id\":\"5ec81c\",\"exit_code\":4,\"output\":\"tick-9\\n\"}";
    assert_eq!(
        default_command_outcome_feed("Bash", &input, &serde_json::Value::String(cell_envelope.into())),
        Some(CommandOutcomeFeed {
            command: "bazel test //tools/boss/engine/...".into(),
            exit_code: 4,
        }),
    );
}

#[test]
fn default_command_outcome_feed_returns_none_for_non_bash_or_missing_exit_code() {
    let input = serde_json::json!({ "command": "bazel test //..." });
    let with_exit = serde_json::json!({ "output": "FAILED", "exit_code": 1 });

    // Non-Bash tool returns early.
    assert!(default_command_outcome_feed("Read", &input, &with_exit).is_none());
    assert!(default_command_outcome_feed("Edit", &input, &with_exit).is_none());

    // Real Claude PostToolUse Bash response without an exit_code field must
    // return None — degrade, never synthesize.
    let claude_no_exit = serde_json::json!({
        "stdout": "https://github.com/spinyfin/mono/pull/458",
        "stderr": "",
        "interrupted": false,
        "isImage": false,
        "noOutputExpected": false,
    });
    assert!(default_command_outcome_feed("Bash", &input, &claude_no_exit).is_none());
    assert!(default_command_outcome_feed("Bash", &serde_json::json!({}), &with_exit).is_none());
}

#[test]
fn command_outcome_feed_is_gated_on_command_outcome_observation_capability() {
    let input = serde_json::json!({ "command": "bazel test //..." });
    let response = serde_json::json!({ "output": "FAILED", "exit_code": 3 });

    let with_cap = StubDriver::new(
        stub_descriptor(),
        CapabilitySet::new([Capability::CommandOutcomeObservation]),
    );
    assert_eq!(
        with_cap.command_outcome_feed("Bash", &input, &response),
        Some(CommandOutcomeFeed {
            command: "bazel test //...".into(),
            exit_code: 3,
        }),
    );

    let without_cap = StubDriver::new(stub_descriptor(), CapabilitySet::new([]));
    assert!(
        without_cap.command_outcome_feed("Bash", &input, &response).is_none(),
        "drivers without CommandOutcomeObservation must degrade to None",
    );

    // Built-in drivers: Claude provides it; Codex/Agy/Grok do not.
    let registry = DriverRegistry::shared();
    assert!(
        registry
            .get("claude")
            .unwrap()
            .command_outcome_feed("Bash", &input, &response)
            .is_some()
    );
    for slug in ["codex", "agy", "grok"] {
        if let Some(driver) = registry.get(slug) {
            assert!(
                driver.command_outcome_feed("Bash", &input, &response).is_none(),
                "{slug} does not declare CommandOutcomeObservation and must return None"
            );
        }
    }
}

// ── structured_output_wiring / default_structured_output_wiring ────────

fn so_request<'a>(
    kind: StructuredOutputKind,
    result_path: &'a Path,
    schema: Option<&'a serde_json::Value>,
) -> StructuredOutputRequest<'a> {
    StructuredOutputRequest {
        kind,
        result_path,
        schema,
    }
}

#[test]
fn default_wiring_exports_pr_url_env_and_echoes_result_path() {
    let path = PathBuf::from("/tmp/boss-worker-output/exec_1.pr-url.json");
    let arts = default_structured_output_wiring(&so_request(StructuredOutputKind::PrUrl, &path, None));
    assert_eq!(
        arts.env,
        vec![(
            boss_engine_structured_output::PR_URL_OUTPUT_ENV.to_owned(),
            path.display().to_string(),
        )],
    );
    assert!(arts.extra_args.is_empty(), "env-file contract has no CLI flags");
    assert_eq!(arts.result_path, path);
}

#[test]
fn default_wiring_exports_structured_output_env_for_non_pr_kinds() {
    let path = PathBuf::from("/tmp/boss-worker-output/exec_1.review-result.json");
    for kind in [
        StructuredOutputKind::ReviewResult,
        StructuredOutputKind::TriageDecision,
        StructuredOutputKind::Followups,
        StructuredOutputKind::PostmortemFollowups,
    ] {
        let arts = default_structured_output_wiring(&so_request(kind, &path, None));
        assert_eq!(
            arts.env,
            vec![(
                boss_engine_structured_output::STRUCTURED_OUTPUT_ENV.to_owned(),
                path.display().to_string(),
            )],
            "{kind:?} must export BOSS_STRUCTURED_OUTPUT",
        );
        assert!(arts.extra_args.is_empty());
        assert_eq!(arts.result_path, path);
    }
}

#[test]
fn default_wiring_ignores_schema() {
    // The common-denominator contract has no native schema enforcement;
    // schema is carried for richer drivers only.
    let path = PathBuf::from("/tmp/out.json");
    let schema = serde_json::json!({
        "type": "object",
        "properties": { "pr_url": { "type": "string" } },
        "required": ["pr_url"],
    });
    let arts = default_structured_output_wiring(&so_request(StructuredOutputKind::PrUrl, &path, Some(&schema)));
    assert!(
        arts.extra_args.is_empty(),
        "default must not materialise schema into CLI flags: {:?}",
        arts.extra_args,
    );
    assert_eq!(arts.env.len(), 1);
    assert_eq!(arts.result_path, path);
}

#[test]
fn claude_wiring_matches_env_file_contract_with_no_behavioural_change() {
    // Claude expresses the existing BOSS_* env-file contract through the
    // trait method. Schema is ignored; no CLI flags; result path echoes.
    let path = PathBuf::from("/tmp/boss-worker-output/exec_x.followups.json");
    let schema = serde_json::json!({ "type": "array" });
    let request = so_request(StructuredOutputKind::Followups, &path, Some(&schema));

    let via_claude = ClaudeDriver
        .structured_output_wiring(&request)
        .expect("claude wiring is infallible");
    let via_default = default_structured_output_wiring(&request);

    assert_eq!(via_claude, via_default, "Claude must be the env-file contract");
    assert_eq!(
        via_claude.env,
        vec![(
            boss_engine_structured_output::STRUCTURED_OUTPUT_ENV.to_owned(),
            path.display().to_string(),
        )],
    );
    assert!(via_claude.extra_args.is_empty());
    assert_eq!(via_claude.result_path, path);
}

#[test]
fn trait_default_wiring_matches_free_function() {
    // StubDriver uses the trait default; un-overridden drivers still get
    // the env-file contract without implementing the richer method.
    let driver = StubDriver::new(stub_descriptor(), CapabilitySet::new([]));
    let path = PathBuf::from("/tmp/out.triage.json");
    let request = so_request(StructuredOutputKind::TriageDecision, &path, None);
    assert_eq!(
        driver.structured_output_wiring(&request).unwrap(),
        default_structured_output_wiring(&request),
    );
}

#[test]
fn schema_capable_driver_passes_schema_and_result_path_to_cli() {
    // Shape a richer driver (Codex `--output-schema` /
    // `--output-last-message`) would produce: start from the env-file
    // fallback, materialise the opaque schema next to the result path,
    // and append the native CLI flags. Engine applies
    // `StructuredOutputArtifacts` generically — no further trait change
    // needed when a real Codex driver lands.
    struct SchemaCapableDriver;

    impl SchemaCapableDriver {
        fn wiring(request: &StructuredOutputRequest<'_>) -> anyhow::Result<StructuredOutputArtifacts> {
            let mut arts = default_structured_output_wiring(request);
            if let Some(schema) = request.schema {
                // `foo.json` → `foo.schema.json` so the schema sits next
                // to the result without colliding with it.
                let schema_path = request.result_path.with_extension("schema.json");
                if let Some(parent) = schema_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&schema_path, serde_json::to_vec_pretty(schema)?)?;
                arts.extra_args.push("--output-schema".to_owned());
                arts.extra_args.push(schema_path.display().to_string());
                arts.extra_args.push("--output-last-message".to_owned());
                arts.extra_args.push(request.result_path.display().to_string());
            }
            Ok(arts)
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "boss-so-schema-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let result_path = dir.join("exec_1.review-result.json");
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "findings": { "type": "array" }
        },
        "required": ["findings"],
    });
    let request = so_request(StructuredOutputKind::ReviewResult, &result_path, Some(&schema));

    let arts = SchemaCapableDriver::wiring(&request).expect("schema wiring");

    // File-contract fallback still present.
    assert_eq!(
        arts.env,
        vec![(
            boss_engine_structured_output::STRUCTURED_OUTPUT_ENV.to_owned(),
            result_path.display().to_string(),
        )],
    );
    assert_eq!(arts.result_path, result_path, "engine still reads the designated path");

    // Native flags carry schema path + result path.
    let schema_path = result_path.with_extension("schema.json");
    assert_eq!(
        arts.extra_args,
        vec![
            "--output-schema".to_owned(),
            schema_path.display().to_string(),
            "--output-last-message".to_owned(),
            result_path.display().to_string(),
        ],
    );
    // Schema was materialised as whatever the caller supplied.
    let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&schema_path).unwrap()).unwrap();
    assert_eq!(written, schema);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn env_name_helper_splits_pr_url_from_designated_payload() {
    assert_eq!(
        structured_output_env_name(StructuredOutputKind::PrUrl),
        boss_engine_structured_output::PR_URL_OUTPUT_ENV,
    );
    assert_eq!(
        structured_output_env_name(StructuredOutputKind::Followups),
        boss_engine_structured_output::STRUCTURED_OUTPUT_ENV,
    );
}

// ── Interrupt plans ─────────────────────────────────────────────────────────

/// The safe default: a driver that says nothing about interrupting cannot be
/// interrupted, and the two declarations that encode that agree.
///
/// This direction matters more than it looks. If the default were "one
/// Escape", every future driver would silently inherit Claude's gesture, and
/// the first one whose TUI reads Escape as something else would have the
/// engine typing into a turn that never stopped — the exact corruption the
/// confirm step exists to prevent, reintroduced through a default.
#[test]
fn interrupt_plan_defaults_to_none_and_agrees_with_the_transport() {
    let stub = test_support::StubDriver::new(test_support::stub_descriptor(), CapabilitySet::new([]));
    assert_eq!(stub.interrupt_plan(), None);
    assert_eq!(stub.interrupt(), InterruptDelivery::Unsupported);
}

/// Every interruptible driver, including one restricted to explicit pins,
/// must declare a runnable plan agreeing with its transport. Drivers with
/// `launch_implemented()` must also support interruption.
///
/// Asserted over `DriverRegistry::slugs()` rather than a hand-listed set, so a
/// driver added tomorrow is covered the day it is registered rather than the
/// day someone remembers to extend this list.
#[test]
fn supported_interrupts_have_valid_plans_including_pinned_drivers() {
    let registry = registry::DriverRegistry::default();
    for slug in registry.slugs() {
        let driver = registry.require(slug).expect("slug came from the registry");
        if driver.interrupt() == InterruptDelivery::Unsupported {
            assert!(
                !driver.launch_implemented(),
                "implemented driver {slug} cannot interrupt"
            );
            assert!(driver.interrupt_plan().is_none(), "{slug}");
            continue;
        }
        let plan = driver
            .interrupt_plan()
            .unwrap_or_else(|| panic!("driver {slug} declares no interrupt plan"));
        assert_ne!(
            driver.interrupt(),
            InterruptDelivery::Unsupported,
            "driver {slug} supplied a plan but declares no interrupt transport",
        );
        assert!(
            plan.max_attempts >= 1,
            "driver {slug}: zero attempts would report failure without ever trying",
        );
        assert!(
            !plan.confirm_window.is_zero(),
            "driver {slug}: a zero confirm window is a fixed sleep of zero — it would report the \
             turn ended without ever checking",
        );
        match driver.interrupt() {
            InterruptDelivery::PaneEsc => {
                let gesture = plan
                    .gesture
                    .unwrap_or_else(|| panic!("driver {slug}: a pane interrupt must carry its key gesture"));
                assert!(
                    gesture.presses >= 1,
                    "driver {slug}: an attempt that sends nothing cannot take",
                );
                assert!(
                    !gesture.key.is_empty(),
                    "driver {slug}: the plan must name the key the engine sends",
                );
            }
            InterruptDelivery::AcpCancel => {
                assert!(
                    plan.gesture.is_none(),
                    "driver {slug}: ACP cancellation must not carry a terminal keystroke",
                );
                assert_eq!(
                    plan.turn_end_evidence,
                    TurnEndEvidence::TurnBoundarySignal,
                    "driver {slug}: ACP cancellation resolves on the ordinary turn boundary",
                );
            }
            InterruptDelivery::Unsupported => unreachable!("handled above"),
        }
    }
}

/// A plan that names [`TurnEndEvidence::RecoveryObserver`] is asserting that
/// the engine's interrupt-recovery observer is what supplies its turn end, so
/// the driver must actually implement that observer's other half. Without it
/// there is no path at all from the keystroke to an observable turn end, and
/// every interrupt on that driver would burn its whole attempt budget before
/// failing — a capability gap that would look like a wedged worker.
///
/// Checked as a *declaration* pair rather than by calling
/// `prepare_interrupt_recovery` (which legitimately answers `None` for a run
/// whose per-run state does not exist): a driver whose recovery is
/// unimplemented returns the trait default for both, which this catches.
#[test]
fn a_recovery_observer_plan_comes_with_a_recovery_implementation() {
    let registry = registry::DriverRegistry::default();
    for slug in registry.slugs() {
        let driver = registry.require(slug).expect("slug came from the registry");
        let Some(plan) = driver.interrupt_plan() else {
            continue;
        };
        if plan.turn_end_evidence != TurnEndEvidence::RecoveryObserver {
            continue;
        }
        // The trait default recognises nothing, so a driver relying on the
        // observer must have overridden the matcher. Each built-in that
        // uses RecoveryObserver has its own cancellation record shape.
        let cancellation_records = [
            serde_json::json!({"type": "turn_ended", "outcome": "cancelled"}),
            serde_json::json!({"type": "turn.aborted", "reason": "interrupted"}),
            serde_json::json!(
                "I1111 04:17:39.400 conversation_manager.go:123] Cancelling in-progress response for conversation 9476903e-615e-4a03-b5b5-ea82733cc97b"
            ),
        ];
        assert!(
            cancellation_records
                .iter()
                .any(|raw| driver.is_interrupt_recovery_turn_end(raw)),
            "driver {slug} declares RecoveryObserver evidence but recognises no cancellation \
             record, so nothing could ever confirm its interrupts",
        );
    }
}

/// The bound the probe path uses to keep its synchronous RPC finite. It must
/// account for every attempt, not just one, or a caller could be held for
/// longer than the engine claimed.
#[test]
fn worst_case_duration_covers_every_attempt() {
    let plan = InterruptPlan {
        gesture: Some(InterruptGesture {
            key: "Escape",
            presses: 3,
            press_interval: Duration::from_millis(100),
        }),
        confirm_window: Duration::from_secs(2),
        max_attempts: 2,
        turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
    };
    // Two attempts, each: 2s of waiting plus the gaps between 3 presses.
    assert_eq!(plan.worst_case_duration(), Duration::from_millis(4400));
}

/// A single-press plan has no inter-press gaps to add, and a plan claiming
/// zero attempts is still charged for one — the executor runs
/// `max_attempts.max(1)`, so the bound must not report zero and let a caller
/// think the call is instant.
#[test]
fn worst_case_duration_handles_the_degenerate_plans() {
    let single = InterruptPlan {
        gesture: Some(InterruptGesture {
            key: "Escape",
            presses: 1,
            press_interval: Duration::from_secs(9),
        }),
        confirm_window: Duration::from_secs(5),
        max_attempts: 1,
        turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
    };
    assert_eq!(single.worst_case_duration(), Duration::from_secs(5));
    let zero_attempts = InterruptPlan {
        max_attempts: 0,
        ..single
    };
    assert_eq!(zero_attempts.worst_case_duration(), Duration::from_secs(5));
    let acp_plan = InterruptPlan {
        gesture: None,
        confirm_window: Duration::from_secs(7),
        max_attempts: 2,
        turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
    };
    assert_eq!(acp_plan.worst_case_duration(), Duration::from_secs(14));
}

struct StubAcpDriver {
    inner: test_support::StubDriver,
    interrupt: InterruptDelivery,
    plan: Option<InterruptPlan>,
}

impl StubAcpDriver {
    fn new(interrupt: InterruptDelivery, plan: Option<InterruptPlan>) -> Self {
        Self {
            inner: test_support::StubDriver::new(
                test_support::stub_descriptor(),
                CapabilitySet::new([Capability::ControlVerbs]),
            ),
            interrupt,
            plan,
        }
    }
}

#[async_trait]
impl AgentDriver for StubAcpDriver {
    fn descriptor(&self) -> &DriverDescriptor {
        self.inner.descriptor()
    }

    fn capabilities(&self) -> CapabilitySet {
        self.inner.capabilities()
    }

    fn spawn_invocation(&self, request: SpawnRequest<'_>) -> SpawnPlan {
        self.inner.spawn_invocation(request)
    }

    async fn provision_workspace(
        &self,
        workspace: &Path,
        prompt_text: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<DriverRuntimeState>> {
        self.inner.provision_workspace(workspace, prompt_text, run_id).await
    }

    async fn teardown_workspace(
        &self,
        workspace: Option<&Path>,
        run_id: &str,
        runtime_state: Option<&DriverRuntimeState>,
    ) -> anyhow::Result<()> {
        self.inner.teardown_workspace(workspace, run_id, runtime_state).await
    }

    async fn write_permission_config(
        &self,
        input: &PermissionInput,
        dest_dir: &Path,
    ) -> anyhow::Result<PermissionArtifacts> {
        self.inner.write_permission_config(input, dest_dir).await
    }

    fn progress_fidelity(&self) -> ProgressFidelity {
        self.inner.progress_fidelity()
    }

    fn progress_observation_wiring(&self, config: &ProgressObservationConfig) -> ProgressIngress {
        self.inner.progress_observation_wiring(config)
    }

    fn progress_ingress_kind(&self) -> ProgressIngressKind {
        self.inner.progress_ingress_kind()
    }

    fn normalize_progress_event(&self, raw: &serde_json::Value) -> Result<WorkerEvent, NormalizeError> {
        self.inner.normalize_progress_event(raw)
    }

    fn turn_boundary(&self, event: &WorkerEvent) -> Option<TurnEnd> {
        self.inner.turn_boundary(event)
    }

    fn tool_use_interception_wiring(&self, config: &ToolUseInterceptionConfig) -> ToolUseInterceptionWiring {
        self.inner.tool_use_interception_wiring(config)
    }

    fn agent_rules_preamble(&self, checkleft_pinned: bool) -> String {
        self.inner.agent_rules_preamble(checkleft_pinned)
    }

    fn transcript_path_for_session(&self, raw: &serde_json::Value) -> Option<String> {
        self.inner.transcript_path_for_session(raw)
    }

    fn normalize_transcript_entry(&self, raw: serde_json::Value) -> serde_json::Value {
        self.inner.normalize_transcript_entry(raw)
    }

    fn extract_error_from_transcript(&self, lines: &[serde_json::Value]) -> Option<String> {
        self.inner.extract_error_from_transcript(lines)
    }

    fn classify_error(&self, raw_output: &str) -> WorkerErrorClass {
        self.inner.classify_error(raw_output)
    }

    fn structured_output_fallback(&self, kind: StructuredOutputKind, text: &str) -> Vec<FallbackCandidate> {
        self.inner.structured_output_fallback(kind, text)
    }

    fn probe(&self) -> ProbeDelivery {
        ProbeDelivery::AcpPrompt
    }

    fn interrupt(&self) -> InterruptDelivery {
        self.interrupt
    }

    fn interrupt_plan(&self) -> Option<InterruptPlan> {
        self.plan
    }

    fn stop(&self) -> StopDelivery {
        StopDelivery::AcpClose
    }
}

#[test]
fn registry_interrupt_invariant_accepts_valid_acp_cancel_plan() {
    let driver = StubAcpDriver::new(
        InterruptDelivery::AcpCancel,
        Some(InterruptPlan {
            gesture: None,
            confirm_window: Duration::from_secs(10),
            max_attempts: 1,
            turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
        }),
    );
    assert_eq!(driver.probe(), ProbeDelivery::AcpPrompt);
    assert_eq!(driver.stop(), StopDelivery::AcpClose);
    registry::refuse_inconsistent_interrupt_declaration("stub-acp", &driver);
}

#[test]
#[should_panic(expected = "carries a terminal keystroke")]
fn registry_interrupt_invariant_rejects_acp_cancel_with_keystroke_gesture() {
    let driver = StubAcpDriver::new(
        InterruptDelivery::AcpCancel,
        Some(InterruptPlan {
            gesture: Some(InterruptGesture {
                key: "Escape",
                presses: 1,
                press_interval: Duration::ZERO,
            }),
            confirm_window: Duration::from_secs(10),
            max_attempts: 1,
            turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
        }),
    );
    registry::refuse_inconsistent_interrupt_declaration("stub-acp", &driver);
}

#[test]
#[should_panic(expected = "must confirm ACP cancellation from the cancelled")]
fn registry_interrupt_invariant_rejects_acp_cancel_with_recovery_observer() {
    let driver = StubAcpDriver::new(
        InterruptDelivery::AcpCancel,
        Some(InterruptPlan {
            gesture: None,
            confirm_window: Duration::from_secs(10),
            max_attempts: 1,
            turn_end_evidence: TurnEndEvidence::RecoveryObserver,
        }),
    );
    registry::refuse_inconsistent_interrupt_declaration("stub-acp", &driver);
}

#[test]
#[should_panic(expected = "disagrees with itself about interrupts")]
fn registry_interrupt_invariant_rejects_acp_cancel_without_plan() {
    let driver = StubAcpDriver::new(InterruptDelivery::AcpCancel, None);
    registry::refuse_inconsistent_interrupt_declaration("stub-acp", &driver);
}

#[test]
fn acp_worker_launch_endpoint_prefers_recorded_peer_pid() {
    let config = boss_engine_acp_worker::AcpSessionConfig::builder()
        .cwd(PathBuf::from("/tmp/workspace"))
        .session_title("test-run")
        .build();
    let with_pid = AcpWorkerLaunch {
        socket_path: PathBuf::from("/tmp/acp.sock"),
        session_config: config.clone(),
        journal_path: Some(PathBuf::from("/tmp/acp-journal.jsonl")),
        usage_jsonl_path: Some(PathBuf::from("/tmp/usage.jsonl")),
        peer_pid: Some(4242),
    };
    assert_eq!(with_pid.endpoint(9999).peer_pid, 4242);

    let without_pid = AcpWorkerLaunch {
        socket_path: PathBuf::from("/tmp/acp.sock"),
        session_config: config,
        journal_path: None,
        usage_jsonl_path: None,
        peer_pid: None,
    };
    assert_eq!(without_pid.endpoint(9999).peer_pid, 9999);
}

struct VecInterruptSink<'a>(&'a mut Vec<&'static str>);

#[async_trait]
impl InterruptKeySink for VecInterruptSink<'_> {
    type Error = ();

    async fn send_interrupt_key(&mut self, key: &'static str) -> Result<(), ()> {
        self.0.push(key);
        Ok(())
    }
}

#[tokio::test]
async fn send_interrupt_gesture_falls_back_to_one_escape() {
    let mut keys = Vec::new();
    send_interrupt_gesture(None, &mut VecInterruptSink(&mut keys))
        .await
        .unwrap();
    assert_eq!(keys, ["Escape"]);
}

#[tokio::test]
async fn send_interrupt_gesture_repeats_the_plan_presses() {
    let plan = InterruptPlan {
        gesture: Some(InterruptGesture {
            key: "C-c",
            presses: 2,
            press_interval: Duration::ZERO,
        }),
        confirm_window: Duration::from_millis(1),
        max_attempts: 1,
        turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
    };
    let mut keys = Vec::new();
    send_interrupt_gesture(Some(&plan), &mut VecInterruptSink(&mut keys))
        .await
        .unwrap();
    assert_eq!(keys, ["C-c", "C-c"]);
}

struct FailingInterruptSink {
    calls: usize,
}

#[async_trait]
impl InterruptKeySink for FailingInterruptSink {
    type Error = &'static str;

    async fn send_interrupt_key(&mut self, _key: &'static str) -> Result<(), Self::Error> {
        self.calls += 1;
        Err("transport refused")
    }
}

#[tokio::test]
async fn send_interrupt_gesture_aborts_after_a_failed_press() {
    let plan = InterruptPlan {
        gesture: Some(InterruptGesture {
            key: "Escape",
            presses: 3,
            press_interval: Duration::ZERO,
        }),
        confirm_window: Duration::from_millis(1),
        max_attempts: 1,
        turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
    };
    let mut sink = FailingInterruptSink { calls: 0 };
    let err = send_interrupt_gesture(Some(&plan), &mut sink).await.unwrap_err();
    assert_eq!(err, "transport refused");
    assert_eq!(sink.calls, 1, "a refused press must not continue the remaining presses");
}

#[test]
fn tmux_session_config_is_codex_only_and_session_scoped() {
    let codex_config = tmux_session_config_for("codex").expect("codex must carry a tmux session config");
    assert!(
        codex_config.contains("mouse on"),
        "codex tmux config must enable mouse: {codex_config:?}"
    );
    let directive_lines: Vec<&str> = codex_config
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    assert!(
        directive_lines.iter().all(|line| !line.contains("-g")),
        "codex tmux config must be session-scoped (no -g directive), or it would flip mouse \
         capture for every other driver's tmux session too: {directive_lines:?}"
    );
    assert_eq!(tmux_session_config_for("claude"), None);
    assert_eq!(tmux_session_config_for("grok"), None);
    let _switch = test_support::bedrock_opencode_override(true);
    assert_eq!(
        tmux_session_config_for("bedrock"),
        None,
        "ACP workers have no TUI mouse configuration"
    );
    set_bedrock_opencode_acp_enabled(false);
    let bedrock_config = tmux_session_config_for("bedrock").expect("rollback restores the Codex harness tmux config");
    assert_eq!(bedrock_config, codex_config);
}

#[test]
fn agent_rules_preamble_with_options_respects_skip_prepush_checkleft_gate_for_every_driver() {
    let registry = registry::DriverRegistry::default();
    let control_options = LaunchOptions::default();
    let treated_options = LaunchOptions {
        skip_prepush_checkleft_gate: true,
        ..LaunchOptions::default()
    };

    for slug in registry.slugs() {
        let driver = registry.require(slug).expect("slug came from the registry");
        let name = driver.descriptor().name;
        for pinned in [true, false] {
            let control = driver.agent_rules_preamble_with_options(pinned, &control_options);
            assert_eq!(
                control,
                driver.agent_rules_preamble(pinned),
                "{name} (pinned={pinned}): default options must match control preamble byte-for-byte",
            );
            assert!(
                control.contains("For ordinary pre-push validation"),
                "{name} (pinned={pinned}): control must keep pre-push checkleft instruction:\n{control}",
            );

            let treated = driver.agent_rules_preamble_with_options(pinned, &treated_options);
            assert!(
                !treated.contains("For ordinary pre-push validation"),
                "{name} (pinned={pinned}): treated must remove pre-push checkleft instruction:\n{treated}",
            );
            assert!(
                treated.contains("Do NOT run a pre-push"),
                "{name} (pinned={pinned}): treated must tell worker not to run pre-push checkleft:\n{treated}",
            );
            assert!(
                treated.contains("individual checks locally"),
                "{name} (pinned={pinned}): treated must allow running individual checks locally:\n{treated}",
            );
        }
    }
}
#[test]
fn interception_uses_resolved_feature_flags_path_only_for_local_workers() {
    let mut input = crate::PermissionInput::builder()
        .worker_kind(crate::WorkerKind::Standard)
        .workspace_path(std::path::PathBuf::from("/workspace"))
        .events_socket_path(std::path::PathBuf::from("/data/events.sock"))
        .feature_flags_path(std::path::PathBuf::from("/config/custom-flags.toml"))
        .boss_event_path(std::path::PathBuf::from("/bin/boss-event"))
        .run_id("run")
        .lease_id("lease")
        .execution_kind("chore_implementation")
        .is_remote(false)
        .build();
    let local = crate::ToolUseInterceptionConfig::from_permission_input(&input);
    assert_eq!(local.feature_flags_path, input.feature_flags_path);
    assert_eq!(
        crate::github_repo_admin_guard::codex_extra_env(local.feature_flags_path.as_deref()),
        vec![("BOSS_FEATURE_FLAGS_PATH", "/config/custom-flags.toml".to_owned())]
    );
    input.is_remote = true;
    let remote = crate::ToolUseInterceptionConfig::from_permission_input(&input);
    assert!(remote.feature_flags_path.is_none());
    assert!(crate::github_repo_admin_guard::codex_extra_env(remote.feature_flags_path.as_deref()).is_empty());
    input.is_remote = false;
    input.feature_flags_path = None;
    assert!(
        crate::ToolUseInterceptionConfig::from_permission_input(&input)
            .feature_flags_path
            .is_none()
    );
}

#[test]
fn disable_ci_polling_guard_defaults_false_and_propagates_for_local_and_remote() {
    let mut input = crate::PermissionInput::builder()
        .worker_kind(crate::WorkerKind::Standard)
        .workspace_path(PathBuf::from("/workspace"))
        .events_socket_path(PathBuf::from("/data/events.sock"))
        .boss_event_path(PathBuf::from("/bin/boss-event"))
        .run_id("run")
        .lease_id("lease")
        .execution_kind("chore_implementation")
        .is_remote(false)
        .build();
    assert!(!input.disable_ci_polling_guard);

    let default_built_config = crate::ToolUseInterceptionConfig::builder()
        .is_revision(false)
        .is_standard_worker(true)
        .is_reviewer(false)
        .build();
    assert!(!default_built_config.disable_ci_polling_guard);

    for is_remote in [false, true] {
        input.is_remote = is_remote;
        input.disable_ci_polling_guard = false;
        let default_cfg = crate::ToolUseInterceptionConfig::from_permission_input(&input);
        assert!(
            !default_cfg.disable_ci_polling_guard,
            "default disable_ci_polling_guard must stay false (is_remote={is_remote})"
        );

        input.disable_ci_polling_guard = true;
        let off_cfg = crate::ToolUseInterceptionConfig::from_permission_input(&input);
        assert!(
            off_cfg.disable_ci_polling_guard,
            "explicit-off disable_ci_polling_guard must propagate (is_remote={is_remote})"
        );
    }
}

#[test]
fn non_kiro_pane_text_preserves_composer_sensitive_bytes() {
    let text = "Follow-up\r\n\t\u{1b}[31mCI failure\u{1b}[0m\u{200b}\r\n";
    let drivers: [&dyn AgentDriver; 4] = [
        &ClaudeDriver,
        &CodexDriver::default(),
        &GrokDriver::default(),
        &AgyDriver::default(),
    ];
    for driver in drivers {
        assert_eq!(driver.prepare_pane_text(text), text, "{}", driver.descriptor().name);
    }
}
