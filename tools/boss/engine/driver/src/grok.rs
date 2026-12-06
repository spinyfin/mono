//! `GrokDriver` — xAI Grok Build agent driver.
//!
//! Descriptor, capability set, model menu, Boss-owned `GROK_HOME` provisioning,
//! interactive-TUI pane spawn, hook wiring (progress forwarder + the five
//! `PreToolUse` guards behind a canonicalisation adapter — design T-09, see
//! [`hooks`]), the four ControlVerbs and Grok/xAI error classification
//! (design T-13, see [`classify_error`] and this file's `probe`/`interrupt`/
//! `stop`/`reap` overrides), and turn-end recovery for Esc-cancelled turns
//! (design T-12, see [`turn_end_recovery`]). `TranscriptAccess` (design T-11)
//! is implemented via [`transcript`]: `transcript_path_for_session` reads
//! Grok's stamped `transcriptPath` and rewrites it onto Boss's durable
//! transcript store (the per-run `$GROK_HOME/sessions` link is reclaimed),
//! and [`GrokTranscriptSession`] normalises the ACP `sessionUpdate` dialect.
//! Full permission-policy artifacts
//! (`--sandbox`/`--allow`/`--deny`, T-17) remain follow-on work — see
//! `tools/boss/docs/designs/grok-as-a-first-class-interactive-agent-driver.md`.
//!
//! Behavioural fan-out lives under the `grok/` submodule directory so
//! concurrent follow-on tasks (output capture, characterisation) do not
//! serialise on this file.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use boss_engine_structured_output::StructuredOutputKind;
use boss_engine_structured_output::fallback::FallbackCandidate;
use boss_protocol::{NormalizeError, PaneMonitorSpec, WorkerEvent};
use boss_ssh_transport::shell_quote;
use serde_json::Value;

use crate::transcript_store::{durable_transcript_containment_root, persistable_transcript_path};

/// Namespace this driver's durable transcripts are filed under in Boss's
/// worker transcript store. Every caller that resolves, provisions, or grants
/// access to that directory must agree on it, so it lives here rather than as
/// a repeated literal.
pub const TRANSCRIPT_DRIVER_SLUG: &str = "grok";

mod classify_error;
mod environment;
mod home;
mod hooks;
mod model_menu;
pub(crate) mod oauth_refresh;
mod permissions;
mod preflight;
mod progress;
mod reviewer;
mod teardown_settle;
mod transcript;
mod turn_end_recovery;

pub use teardown_settle::{
    EventsTurnState, GROK_TEARDOWN_POLL_INTERVAL, GROK_TEARDOWN_SETTLE_WINDOW, GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON,
    GrokSettleDecision, GrokSettleResult, GrokSettleStatus, GrokSettleTails, GrokSettleTransport, GrokTurnProgress,
    UpdatesTurnState, remaining_budget, settle_open_turn, timeout_remaining,
};
pub use turn_end_recovery::{
    is_turn_completed, is_turn_end, is_turn_started, session_files_for_home, session_files_for_run,
};

pub(crate) use home::GROK_HOMES_DIR_NAME;
pub use home::{
    COMPAT_SURFACES, COMPAT_VENDORS, GROK_AUTH_SOURCE_ENV, GROK_HOMES_ENV_TEST_LOCK, GROK_HOMES_ROOT_ENV,
    GROK_SKIP_POSTURE_ASSERT_ENV, GrokRuntimeState, assert_grok_home_safe_to_delete, assert_inspect_json_posture,
    grok_home_for_run, grok_homes_root, process_home_for_run, reclaim_grok_home, render_base_config_toml,
    resolve_grok_auth_source, trust_path_variants,
};

use classify_error::{classify_grok_error, extract_grok_provider_limit};
use environment::GrokProcessEnvironment;
use home::{read_session_id, read_workspace_path_stamp};
pub use oauth_refresh::{GROK_LOGIN_AFFIRMATION, GrokOauthLiveness, refresh_shared_oauth_credential_blocking};
use progress::GrokProgressSession;
use transcript::GrokTranscriptSession;
use turn_end_recovery::{is_cancelled_turn_end, prepare_snapshot};

use super::{
    AgentDriver, Capability, CapabilitySet, DriverDescriptor, DriverRuntimeState, HookWiringDestination,
    InterruptDelivery, InterruptGesture, InterruptPlan, InterruptRecoverySnapshot, LaunchOptions, ModelMenu,
    PermissionArtifacts, PermissionInput, PrUrlCaptureFeed, ProbeDelivery, ProgressFidelity, ProgressIngress,
    ProgressObservationConfig, ProgressObservationWiring, ProgressSessionNormalizer, ReapDelivery, SpawnPlan,
    SpawnRequest, StopDelivery, StructuredOutputArtifacts, StructuredOutputRequest, ToolUseInterceptionConfig,
    ToolUseInterceptionWiring, TranscriptSessionNormalizer, TurnEnd, TurnEndEvidence, WorkerErrorClass,
    default_structured_output_wiring,
};

// ---------------------------------------------------------------------------
// Descriptor
// ---------------------------------------------------------------------------
//
// Model menu refresh path: `grok models` is the machine-readable source.
// The current-default table below must be refreshed whenever xAI changes the
// catalog — update engine_default / model_for_reasoning /
// default_model_for_level together. Do not hard-freeze forever, and never
// reintroduce `grok-build-0.1` (not on the account menu) or
// `grok-code-fast-1` (retired; silently redirects).

static GROK_DESCRIPTOR: DriverDescriptor = DriverDescriptor {
    name: "grok",
    harness: crate::HARNESS_GROK,
    label: "Grok Build",
    binary: "grok",
    config_dir: ".grok",
    // Grok natively resolves workspace-root `AGENTS.md` as project
    // instructions (design §Config discovery). Same filename Codex uses.
    // Boss worker rules go to `$GROK_HOME/AGENTS.md` (global scope) via
    // [`GrokDriver::agent_rules_destination`] so they do not overwrite the
    // repo's tracked `AGENTS.md`.
    agent_rules_filename: "AGENTS.md",
    initial_prompt_filename: "initial-prompt.txt",
    model_menu: ModelMenu {
        resolve_model_effort: None,
        work_type_policy: None,
        // Authenticated `grok models` reported this as the default on
        // 2026-08-18. Step-5 fall-through and every classified row resolve
        // to the current generation.
        engine_default: "grok-4.6",
        effort_value_for_level: model_menu::effort_value_for_level,
        default_model_for_level: model_menu::default_model_for_level,
        model_for_reasoning: model_menu::model_for_reasoning,
        review_model_for_tier: model_menu::review_model_for_tier,
        design_investigation_model: None,
        investigation_routing: None,
        prompt_addendum_for_level: model_menu::prompt_addendum_for_level,
        model_requires_auto_permissions: model_menu::model_requires_auto_permissions,
        model_belongs_to_driver: model_menu::model_belongs_to_driver,
    },
};

/// Preamble for the agent-rules file (`AGENTS.md`). Names Grok observability
/// rather than Claude hooks so the shared body below it is not lying about
/// the mechanism this session uses.
///
/// Also carries a Grok-specific paragraph raising the bar at which this
/// worker stops to ask a question rather than proceeding on a stated
/// assumption; Grok defaults to asking far more readily than the other
/// drivers on equivalent ambiguity. It lives in this driver-scoped preamble
/// (see [`crate::AgentDriver::agent_rules_preamble`]) rather than in
/// `model_menu::prompt_addendum_for_level`, which is gated by `EffortLevel`
/// and returns `None` for Trivial/Small rows, so it reaches every Grok
/// worker. The shared body is unchanged, so Claude and Codex workers see no
/// difference.
///
/// A second Grok-specific paragraph forbids entering an interactive
/// approval gate (plan-approval mode being the observed case: a worker on
/// an ordinary chore opened a `plan.md` review UI and sat idle waiting for
/// a keypress that never came). That is a distinct failure from asking a
/// question the ask-threshold paragraph above already covers — the worker
/// isn't asking anything answerable by a default, it's entered a UI whose
/// only exit is a human pressing a key. Planning and recording a plan are
/// still fine; blocking on approval of one is not.
const GROK_AGENT_RULES_PREAMBLE_TEMPLATE: &str = agent_rules_preamble!(
    "via Grok hooks under an engine-owned GROK_HOME.",
    "\n\
     \n\
     Default to proceeding on a reasonable assumption instead of stopping to\n\
     ask the human: pick the interpretation a competent engineer would\n\
     default to, implement it, and record the assumption explicitly (in your\n\
     PR body or final summary) so it is visible to whoever reviews the work.\n\
     Reserve asking for cases where proceeding either way would be unsafe,\n\
     destructive, or irreversible (e.g. data loss, an unrecoverable\n\
     production action, a missing credential), or where a wrong guess would\n\
     waste substantial work (e.g. a fork the rest of the task's shape\n\
     depends on). Ordinary ambiguity that a reasonable default resolves is\n\
     not, by itself, a reason to stop.\n\
     \n\
     Never enter an interactive approval gate that halts the run waiting on\n\
     a human keypress: plan-approval mode, a \"waiting for approval\" state,\n\
     a confirmation prompt you yourself initiate, or any other interactive\n\
     affordance whose exit condition is a human acting on it. You run\n\
     autonomously with nobody watching the pane to press a key. You may\n\
     still reason about approach and write a plan; what you must not do is\n\
     block on approval of it. If you want a human to see your plan, put it\n\
     in the PR body once the work is done — that PR is your output\n\
     surface, not an interactive prompt mid-run. This does not change the\n\
     genuinely blocking cases above (unsafe, destructive, or irreversible\n\
     actions, or a missing credential) — those remain reasons to stop\n\
     and report the blocker through `\"$BOSS_BIN\" propose`, using the one\n\
     command your run prompt gives for a run that cannot proceed (without\n\
     such a section, `\"$BOSS_BIN\" propose blocked --reason \"<blocker>\"`).\n\
     If a proposal is refused, follow its next action; never substitute a\n\
     printed marker or an interactive approval UI."
);

// ---------------------------------------------------------------------------
// GrokDriver
// ---------------------------------------------------------------------------

/// xAI Grok Build CLI driver.
///
/// Registered under the `"grok"` slug. Declares the v1 capability set from
/// the Grok driver design. Workspace provisioning, pane spawn, progress
/// wiring, and the ControlVerbs surface (probe/interrupt/stop/reap,
/// classify_error, turn-end recovery) are live; full permission artifacts
/// (`--sandbox`/`--allow`/`--deny`) remain follow-on work.
#[derive(Default)]
pub struct GrokDriver {
    // Keep this type non-unit so callers can use `Default` uniformly with
    // stateful drivers without tripping clippy's unit-default lint.
    _private: (),
}

/// Build the interactive TUI command line for a GhosttyKit pane.
///
/// Execution shape (design §Execution shape + T-03 pane mode):
/// ```text
/// python3 -I .grok/initial-prompt.py grok --model … --reasoning-effort … --no-alt-screen [--always-approve]
///      --trust --session-id <uuid> --cwd <ws> --no-subagents --no-memory
/// ```
///
/// `GROK_HOME` / scoped `HOME` / `Unset(GROK_FOLDER_TRUST)` are env
/// directives on the [`SpawnPlan`], not flags. Never emits `-w` /
/// `--worktree` / `--worktree-ref`. Never *sets* `GROK_FOLDER_TRUST=0`
/// (spawn unsets the var so a host export cannot ungate project hooks/MCP).
///
/// `--always-approve` is omitted when the engine forces a restricted
/// permission mode (`permission_mode_override`, the capability-restricted
/// kinds). Always-approve is Grok's allow-everything mode: it takes precedence
/// over the deny-by-default posture those kinds are launched with, so a
/// restricted session that also carried it would run any command no `--deny`
/// rule names. See [`permissions::render_restricted_claude_settings`].
pub fn build_grok_pane_command(request: &SpawnRequest<'_>, workspace: &Path, session_id: &str) -> String {
    build_grok_pane_command_with_options(request, workspace, session_id, &LaunchOptions::default())
}

/// [`build_grok_pane_command`] with the launch knobs the runner resolved from
/// the arm set. With [`LaunchOptions::default`] the line is byte-identical to
/// [`build_grok_pane_command`]; a set [`LaunchOptions::worker_output_directive`]
/// appends `--rules <text>`, which Grok appends to its system prompt (the
/// worker rules in `$GROK_HOME/AGENTS.md` are untouched).
pub fn build_grok_pane_command_with_options(
    request: &SpawnRequest<'_>,
    workspace: &Path,
    session_id: &str,
    options: &LaunchOptions,
) -> String {
    let SpawnRequest {
        model,
        effort,
        settings_path: _,
        non_opus_auto_mode: _,
        permission_mode_override,
        run_id: _,
    } = request;

    let mut cmd = String::from("grok");
    cmd.push_str(" --model ");
    cmd.push_str(&shell_quote(model));
    if let Some(e) = effort {
        debug_assert!(
            matches!(*e, "low" | "medium" | "high"),
            "grok rejects effort {e:?} at request time; only low|medium|high are accepted",
        );
        cmd.push_str(" --reasoning-effort ");
        cmd.push_str(&shell_quote(e));
    }
    // T-03: `--no-alt-screen` is the recommended pane mode (stable
    // Esc:cancel markers; chrome retained after /quit).
    cmd.push_str(" --no-alt-screen");
    if permission_mode_override.is_none() {
        cmd.push_str(" --always-approve");
    }
    // Hidden from --help (D-3) but required; trusted_folders.toml is the belt.
    cmd.push_str(" --trust");
    cmd.push_str(" --session-id ");
    cmd.push_str(&shell_quote(session_id));
    cmd.push_str(" --cwd ");
    cmd.push_str(&shell_quote(&workspace.display().to_string()));
    // Kept because of a MEASURED progress-attribution defect, not merely as
    // v1 posture. Probed against `grok 1.0.0` in this exact pane shape —
    // `docs/investigations/grok-subagent-hook-attribution-2026-08-09.md`:
    //
    // - A subagent DOES inherit the global `$GROK_HOME/hooks/` set, and its
    //   tool calls ARE intercepted: a `PreToolUse` `deny` blocked a
    //   subagent's shell call exactly as it blocks the top-level session's.
    //   There is no safety gap, and that is not why this flag is here.
    // - It also fires `session_end` at its own turn end, with a payload
    //   whose key set and `reason` ("shutdown") are IDENTICAL to the
    //   top-level session's — only the `sessionId` value differs. Boss
    //   routes hook events by `_boss_run_id` (`events_socket.rs:340-370`),
    //   which is the same for both, and `live_worker_state.rs:1022` applies
    //   `SessionEnd` by slot, so a finishing subagent flips a live worker to
    //   `WorkerActivity::Terminated` and publishes `AnswerAgentDied`. For a
    //   background subagent, the slot sits in `Terminated` from the child's
    //   `session_end` until the parent's next event — about seven seconds in
    //   the measured run — refusing nudges, interrupts, and answer delivery
    //   while `activity_for_run` reports no live worker.
    // - `background_children.rs` cannot compensate: a Grok subagent is
    //   in-process (every hook forks from the same `grok` pid), so
    //   `count_live_descendants` reads 0 across the subagent's think/model
    //   windows. `Stop.backgroundTasks` — the documented alternative — was
    //   empirically `[]` with a background subagent already in flight.
    //
    // Removing this flag needs session-identity filtering at ingress and a
    // tracked `SubagentStart`/`SubagentStop` pair first; see the
    // investigation's "What would have to change" section.
    cmd.push_str(" --no-subagents");
    cmd.push_str(" --no-memory");
    if let Some(directive) = options.worker_output_directive {
        cmd.push_str(" --rules ");
        cmd.push_str(&shell_quote(directive));
    }
    cmd.push('\n');
    super::initial_prompt::launcher_command(GROK_DESCRIPTOR.config_dir, &cmd)
}

#[async_trait]
impl AgentDriver for GrokDriver {
    fn check_cli_admission(&self) -> anyhow::Result<()> {
        preflight::check_cli_admission()
    }

    fn model_api_base_url(&self, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        Some(env(boss_protocol::GROK_BASE_URL_ENV).unwrap_or_else(|| boss_protocol::GROK_DEFAULT_BASE_URL.into()))
    }
    fn descriptor(&self) -> &DriverDescriptor {
        &GROK_DESCRIPTOR
    }

    fn sign_in_instructions(&self) -> crate::DriverSignInInstructions {
        crate::DriverSignInInstructions {
            command: "grok login".to_owned(),
            where_to_run: "an interactive terminal on this Mac".to_owned(),
            steps: vec![
                "Run `grok login` in an interactive terminal on this Mac (with `XAI_API_KEY` unset).".to_owned(),
                "Complete the grok.com OAuth sign-in flow.".to_owned(),
                "Confirm `grok models` prints `You are logged in with grok.com.`.".to_owned(),
            ],
            supports_interactive_terminal_launch: true,
        }
    }

    fn classify_auth_failure(&self, raw_output: &str) -> Option<crate::DriverAuthFailure> {
        const MARKERS: &[&str] = &[
            "grok oauth is unavailable",
            "did not affirm a grok.com login",
            "you are not authenticated",
            "refusing oauth preflight until a non-empty credential is present",
            "authentication_failed",
            "authentication failed",
            "invalid api key",
            "invalid x-api-key",
            "not logged in",
            "login required",
            "grok login",
            "oauth token",
            "token expired",
            "expired token",
            "unauthorized",
        ];
        crate::auth::match_auth_failure(self.descriptor().name, raw_output, MARKERS, true)
    }

    async fn check_authentication(&self) -> crate::DriverAuthCheckOutcome {
        let auth_path = home::resolve_grok_auth_source();
        tokio::task::spawn_blocking(move || {
            crate::auth::check_grok_auth(Path::new("grok"), &auth_path, crate::DEFAULT_AUTH_CHECK_TIMEOUT)
        })
        .await
        .unwrap_or_else(|err| {
            crate::DriverAuthCheckOutcome::Inconclusive(crate::sanitize_auth_reason(&format!(
                "grok auth check task failed: {err}"
            )))
        })
    }

    fn capabilities(&self) -> CapabilitySet {
        // Capability declaration for GrokDriver (v1) — design doc
        // §Capability declaration for GrokDriver (v1). Every omission
        // below is deliberate; each notes its absence disposition and why.
        //
        // Provided (all except ToolProvisioning + AwaitingInputSignal +
        // CommandOutcomeObservation):
        //   Spawn, WorkspaceProvisioning, PermissionPolicy, ModelAndEffortMenu,
        //   ProgressObservation, ToolUseInterception (deny-only), TurnBoundary,
        //   StructuredOutput, TranscriptAccess, ControlVerbs, PromptComposition.
        //
        // ToolUseInterception is **deny-only**: Grok PreToolUse accepts deny
        // but `updatedInput` rewrite did not apply (spike + design G-6). The
        // trait rewrite path is unreachable; inline-`--body` editorial cases
        // become Deny-with-reason — same call as Codex.
        //
        // Two honesty gates attach to the declarations rather than
        // qualifying them (hooks adapter / compat-permission leak); those
        // are follow-on work. The set itself is settled.
        CapabilitySet::new([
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
            // ToolProvisioning — omitted → default Degrade. Unused in v1 for
            // every driver (including Claude, which *declares* it but injects
            // nothing). Grok has MCP/plugins/skills/subagents but Boss
            // injects none; the driver will explicitly disable subagents and
            // memory at spawn. Declaring it would overclaim. Degrade is
            // correct: no dispatch refusal, no synthesised tooling.
            //
            // AwaitingInputSignal — omitted → default Degrade (never
            // Synthesize). The vocabulary is now *measured*, and the
            // omission is the measured result rather than caution:
            // `grok-notification-vocabulary-and-leader-process-2026-07-29.md`.
            //
            // An approval signal exists — `notificationType:
            // "permission_prompt"` (level `info`, "Tool permission
            // requested") — but it does not mean "waiting on a person" for
            // the sessions Boss runs:
            //
            // - Ordinary kinds spawn with `--always-approve`. There the
            //   notification still fires for a command Grok cannot check
            //   against the `--deny` rules (a variable in program position,
            //   a `$(...)` substitution), and always-approve answers it
            //   about 20ms later; the tool then runs for as long as it runs.
            // - The capability-restricted kinds spawn deny-by-default
            //   without `--always-approve`. A call outside their allowlist
            //   is refused with no notification at all.
            // - `task_complete` ("Background task completed: <id>") means
            //   the opposite of blocked.
            //
            // So there is nothing honest to bind `WaitingForInput` to, and a
            // Grok worker shows Working/Idle (design G-13 / T-24). The one
            // case where the notification does mean a pane is stuck on a
            // keypress, a restricted kind that was left asking, is a launch
            // defect rather than a wait; it is reported through
            // [`AgentDriver::approval_prompt_reported`] and the engine fails
            // the run. Measurements:
            // `grok-notification-vocabulary-and-leader-process-2026-07-29.md`
            // and `grok-restricted-permission-mode-in-the-tui-2026-11-18.md`.
            //
            // CommandOutcomeObservation — omitted → default Degrade (never
            // Synthesize). Grok's stdout stream has not been characterised
            // for a reliable per-command exit-status field the way Codex's
            // rollout `exit_code`/`status` fields were investigated and
            // found unreliable; absent that evidence, this stays
            // undeclared rather than assumed.
        ])
    }

    fn launcher_starting_markers(&self) -> Vec<String> {
        vec![
            "Connecting...".into(),
            "Waiting for approval".into(),
            "Approve in your browser".into(),
        ]
    }

    fn pane_monitor_spec(&self) -> Option<PaneMonitorSpec> {
        // Measured under GhosttyKit with `--no-alt-screen` (recommended
        // pane mode). See
        // `tools/boss/docs/investigations/grok-tui-liveness-markers-under-ghosttykit.md`.
        // Do NOT merge these into Claude's marker sets — each driver
        // owns its surface strings.
        Some(PaneMonitorSpec {
            blocking_dialog_markers: vec![],
            // OR-semantics. "always-approve" is on the footer only for the
            // kinds spawned with --always-approve; a restricted kind's
            // footer reads "Shift+Tab:mode │ Ctrl+x:shortcuts" and is
            // matched by the other two (measured on grok 1.0.70).
            // "Grok 4" matches footer "Grok 4.6 …"
            // without pinning the patch model id — the prefix is
            // deliberately generation-agnostic, so it keeps matching
            // across future SKU bumps too.
            agent_markers: vec!["Shift+Tab:mode".into(), "always-approve".into(), "Grok 4".into()],
            // Footer affordance present on every busy poll, absent idle.
            busy_markers: vec!["Esc:cancel".into(), "[stop]".into()],
            // Prefix matches "Starting session…" (unicode ellipsis) too.
            starting_markers: vec!["Starting session".into()],
            // Boxed composer only — bare "❯" collides with history
            // user-message lines (`     ❯ Use the shell…`).
            prompt_prefixes: vec!["│ ❯".into()],
            idle_debounce_polls: 2,
        })
    }

    fn instruction_channel(&self) -> Option<&'static str> {
        Some("--rules")
    }

    fn spawn_invocation(&self, request: SpawnRequest<'_>) -> SpawnPlan {
        self.spawn_invocation_with_options(request, &LaunchOptions::default())
    }

    fn spawn_invocation_with_options(&self, request: SpawnRequest<'_>, options: &LaunchOptions) -> SpawnPlan {
        let run_id = request.run_id.filter(|id| !id.is_empty()).unwrap_or("unknown-run");
        let grok_home =
            grok_home_for_run(run_id).unwrap_or_else(|_| grok_homes_root().join("unknown-run").join("grok-home"));
        let process_home =
            process_home_for_run(run_id).unwrap_or_else(|_| grok_homes_root().join("unknown-run").join("process-home"));
        let auth_source = resolve_grok_auth_source();

        let environment = match GrokProcessEnvironment::resolve(&grok_home, &process_home, &auth_source) {
            Ok(environment) => environment,
            Err(error) => {
                tracing::error!(run_id, error = %error, "refusing to spawn Grok worker with unresolved host tool environment");
                return SpawnPlan {
                    env: Vec::new(),
                    command: format!(
                        "echo {} >&2; exit 1\n",
                        shell_quote(&format!("Grok worker environment resolution failed: {error:#}"))
                    ),
                };
            }
        };

        // Session id + workspace path written by provision_workspace.
        // Fallbacks are for fixtures that skip provision only.
        let session_id = read_session_id(&grok_home).unwrap_or_else(|_| {
            home::new_session_uuid().unwrap_or_else(|_| "00000000-0000-4000-8000-000000000000".to_owned())
        });
        let workspace_for_cwd = read_workspace_path_stamp(&grok_home).unwrap_or_else(|_| PathBuf::from("."));

        let command = build_grok_pane_command_with_options(&request, &workspace_for_cwd, &session_id, options);

        // Defence-in-depth: never emit worktree flags (cube owns workspaces).
        debug_assert!(!command.contains("--worktree") && !command.contains(" -w ") && !command.contains("\t-w "));

        SpawnPlan {
            // `environment` preserves the T-01 HOME quarantine while
            // delegating the host Cube/gh/jj/git stores and the one shared
            // Grok OAuth path. Provisioning applied this exact same contract
            // to the fail-fast capability checks before we reached spawn.
            env: environment.directives(),
            command,
        }
    }

    async fn provision_workspace(
        &self,
        workspace: &Path,
        prompt_text: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<DriverRuntimeState>> {
        self.provision_workspace_with_kind(workspace, prompt_text, run_id, crate::ExecutionWorkspaceKind::Cube)
            .await
    }

    async fn provision_workspace_with_kind(
        &self,
        workspace: &Path,
        prompt_text: &str,
        run_id: &str,
        kind: crate::ExecutionWorkspaceKind,
    ) -> anyhow::Result<Option<DriverRuntimeState>> {
        // Provisioning shells out (`grok inspect`, the capability preflight) and
        // is synchronous, so it runs on the blocking pool: a wedged tool must
        // never occupy an async worker thread.
        let (workspace_owned, prompt_owned, run_id_owned) =
            (workspace.to_path_buf(), prompt_text.to_owned(), run_id.to_owned());
        let runtime = tokio::task::spawn_blocking(move || {
            home::provision_grok_home_with_kind(&workspace_owned, &prompt_owned, &run_id_owned, kind)
        })
        .await
        .context("Grok workspace provisioning task did not complete")?
        .with_context(|| format!("provisioning Boss-owned GROK_HOME for run_id {run_id:?}"))?;
        Ok(Some(runtime.to_driver_runtime_state()))
    }

    async fn teardown_workspace(
        &self,
        _workspace: Option<&Path>,
        _run_id: &str,
        runtime_state: Option<&DriverRuntimeState>,
    ) -> anyhow::Result<()> {
        let Some(state) = runtime_state else {
            // No payload → no-op. Do not invent a cleanup target.
            return Ok(());
        };
        let runtime = GrokRuntimeState::from_driver_runtime_state(state)?;
        // Containment check even though we do not delete here: a tampered
        // payload must surface loudly. The full transcript is already in the
        // durable sessions link; this temporary home remains reclaimable.
        assert_grok_home_safe_to_delete(&runtime.grok_home)?;
        Ok(())
    }

    /// Write the `$GROK_HOME` hook wiring (design T-09): the `boss-event`
    /// progress forwarder on every lifecycle event, plus the five
    /// `PreToolUse` guards behind [`hooks::write_hooks`]'s canonicalisation
    /// adapter. Overwrites the provisional canary `provision_workspace`
    /// wrote.
    ///
    /// Also writes the full permission-policy artifacts. Local macOS workers
    /// use `--sandbox off`: their terminal commands are not OS-confined, so
    /// repository test actions can install their own hermetic Seatbelt profile.
    /// Other platforms retain Grok's custom `sandbox.toml`. CLI `--deny` rules
    /// remain an independent belt for `rm -rf`, `sudo`, and `bossctl`.
    async fn write_permission_config(
        &self,
        input: &PermissionInput,
        _dest_dir: &Path,
    ) -> anyhow::Result<PermissionArtifacts> {
        let grok_home = grok_home_for_run(&input.run_id).with_context(|| {
            format!(
                "GrokDriver::write_permission_config: resolving GROK_HOME for run_id {:?}",
                input.run_id
            )
        })?;
        if !grok_home.exists() {
            bail!(
                "GrokDriver::write_permission_config: GROK_HOME {} does not exist; \
                 call provision_workspace first",
                grok_home.display()
            );
        }

        let obs_config = ProgressObservationConfig {
            events_socket_path: input.events_socket_path.clone(),
            lease_id: input.lease_id.clone(),
            run_id: input.run_id.clone(),
            workspace_path: input.workspace_path.clone(),
            forwarder_binary: input.boss_event_path.clone(),
        };
        // Mirrors CodexDriver::write_permission_config's construction of
        // ToolUseInterceptionConfig from PermissionInput exactly — remote
        // workers get no local sandbox/guard scripts (never shipped there).
        let interception = ToolUseInterceptionConfig::from_permission_input(input);

        let deny_by_default = permissions::permission_mode_for_worker_kind(input.worker_kind).is_some();
        let mut config_files = hooks::write_hooks(&grok_home, &obs_config, &interception, deny_by_default)
            .with_context(|| format!("writing Grok hook wiring under {}", grok_home.display()))?;
        config_files.push(grok_home.join("config.toml"));

        // The deny-by-default lever for the restricted kinds. Written (or
        // removed) on every run so the file always matches this run's kind.
        let process_home = process_home_for_run(&input.run_id).with_context(|| {
            format!(
                "GrokDriver::write_permission_config: resolving the process HOME for run_id {:?}",
                input.run_id
            )
        })?;
        if let Some(settings_path) = permissions::write_restricted_claude_settings(&process_home, input.worker_kind)? {
            config_files.push(settings_path);
        }

        // Boss data dir for the CLI Read/Edit belt — `None` on remote (see
        // `interception.data_dir` above).
        let boss_data_dir = if input.is_remote {
            None
        } else {
            input.events_socket_path.parent().map(|p| p.to_path_buf())
        };

        if !permissions::grok_sandbox_disabled(input.is_remote) && !input.is_remote {
            let sandbox_toml_path = grok_home.join("sandbox.toml");
            fs::write(
                &sandbox_toml_path,
                permissions::render_sandbox_toml(input.worker_kind, boss_data_dir.as_deref()),
            )
            .with_context(|| format!("writing {}", sandbox_toml_path.display()))?;
            config_files.push(sandbox_toml_path);
        }

        let extra_args = permissions::extra_args(
            input.worker_kind,
            boss_data_dir.as_deref(),
            &input.workspace_path,
            input.is_remote,
        );
        let sandbox_profile = extra_args
            .get(1)
            .context("Grok permission rendering omitted the required --sandbox profile")?;
        permissions::ensure_build_tool_capability(input.is_remote, sandbox_profile)?;

        Ok(PermissionArtifacts {
            config_files,
            extra_args,
            env: vec![("GROK_HOME".into(), grok_home.display().to_string())],
        })
    }

    fn progress_fidelity(&self) -> ProgressFidelity {
        // Design G-5: Rich — per-tool PreToolUse/PostToolUse events, same
        // tier as Claude. Declared even before full wiring lands so the
        // stale-worker sweep threshold is correct once a Grok worker runs.
        ProgressFidelity::Rich
    }

    fn progress_ingress_kind(&self) -> crate::ProgressIngressKind {
        crate::ProgressIngressKind::HookCallback
    }

    fn progress_observation_wiring(&self, config: &ProgressObservationConfig) -> ProgressIngress {
        // Destination is DriverOwned: `write_permission_config` (via
        // `hooks::write_hooks`) is what actually writes this wiring to
        // `$GROK_HOME/hooks/` — the engine must never merge it into the
        // Claude worker settings file the Grok agent never reads (design
        // G-5 destination hazard). The hooks map returned here mirrors what
        // gets written so this capability's declared wiring reflects
        // reality rather than an empty placeholder.
        ProgressIngress::HookCallback(ProgressObservationWiring {
            hooks: hooks::forwarder_hooks_map(config),
            destination: HookWiringDestination::DriverOwned,
        })
    }

    fn normalize_progress_event(&self, raw: &serde_json::Value) -> Result<WorkerEvent, NormalizeError> {
        // Stateless compatibility path for direct callers — mirrors
        // CodexDriver's own comment: this driver's hook payload is fully
        // self-describing per invocation, so a fresh, stateless
        // GrokProgressSession is equivalent to a durable one (see that
        // type's doc comment in `grok/progress.rs`).
        GrokProgressSession::new().normalize_progress_event(raw)
    }

    /// Design T-19. The inherited [`super::default_pr_url_capture_feed`]
    /// scans a Claude-shaped `tool_response.{stdout,stderr}` object; Grok's
    /// canonicalised Bash-shaped `tool_response` (the `toolResult` rename —
    /// see [`progress`]) carries neither key. Verified against a real
    /// capture (`grok-pretooluse-decision-vocabulary-artifacts/hook_payloads/
    /// PostToolUse.run_terminal_command.sample.json` under
    /// `tools/boss/docs/investigations/`):
    /// ```json
    /// { "type": "Bash", "output": [104, 105, 10], "output_for_prompt": "exit: 0\nhi\n",
    ///   "exit_code": 0, "command": "…", "truncated": false, … }
    /// ```
    /// Unadapted, the default's object arm hits its "neither `stdout` nor
    /// `stderr` present" early-return and comes back `None` for every single
    /// Grok Bash call — the primary path silently never fires and every PR
    /// falls onto the reconstruction fallback, exactly the failure state
    /// design T-19 forbids. Read `output_for_prompt` instead — the
    /// exit-annotated combined-output text observed on the wire — falling
    /// back to a validated UTF-8 decode of `output` (string or 0..=255 byte
    /// array) so a future toolResult shape that drops `output_for_prompt`
    /// still yields something scannable rather than going dark again.
    fn pr_url_capture_feed(
        &self,
        tool_name: &str,
        tool_input: &serde_json::Value,
        tool_response: &serde_json::Value,
    ) -> Option<PrUrlCaptureFeed> {
        if tool_name != "Bash" {
            return None;
        }
        let command = crate::command_from_tool_input(tool_input);
        Some(PrUrlCaptureFeed {
            output_text: grok_bash_output_text(tool_response),
            command,
        })
    }

    fn approval_prompt_reported(&self, event: &WorkerEvent) -> bool {
        progress::is_approval_prompt(event)
    }

    fn turn_boundary(&self, event: &WorkerEvent) -> Option<TurnEnd> {
        // Design G-7: Grok's `Stop` hook maps directly onto
        // `WorkerEvent::Stop`, structurally identical to Claude's —
        // `stopHookActive` canonicalises to `stop_hook_active`, i.e.
        // `TurnEnd::continuation`. Recovering a turn boundary for an
        // Esc-interrupted turn (which skips the `Stop` hook entirely) is a
        // separate concern (design T-12), not this event mapping.
        match event {
            WorkerEvent::Stop {
                session_id,
                stop_hook_active,
                stop_reason,
            } => Some(TurnEnd {
                session_id: session_id.clone(),
                reason: *stop_reason,
                continuation: *stop_hook_active,
            }),
            _ => None,
        }
    }

    fn tool_use_interception_wiring(&self, _config: &ToolUseInterceptionConfig) -> ToolUseInterceptionWiring {
        // Dead in practice for Grok: `progress_observation_wiring` declares
        // `HookWiringDestination::DriverOwned`, so `settings_value`
        // (`core/src/worker_setup.rs`) never calls this method — it only
        // layers interception guards into the settings file for
        // `WorkerSettingsFile`-destination drivers. The real Grok guard
        // wiring lives in `hooks::write_hooks`, called from
        // `write_permission_config`, where the materialised
        // path-guard/checkleft-guard script paths are actually available.
        // Kept empty (not `unimplemented!()`) so a future refactor that
        // *does* start calling this generically fails safe rather than
        // panicking.
        ToolUseInterceptionWiring {
            pre_tool_use_hooks: Vec::new(),
        }
    }

    fn agent_rules_preamble(&self, checkleft_pinned: bool) -> String {
        self.agent_rules_preamble_with_options(checkleft_pinned, &LaunchOptions::default())
    }

    fn agent_rules_preamble_with_options(&self, checkleft_pinned: bool, options: &LaunchOptions) -> String {
        GROK_AGENT_RULES_PREAMBLE_TEMPLATE.replace(
            "{checkleft}",
            crate::checkleft_preamble_sentence_for_options(checkleft_pinned, options.skip_prepush_checkleft_gate),
        )
    }

    /// Route Boss worker rules to `$GROK_HOME/AGENTS.md` (global scope).
    ///
    /// Grok reads project instructions from the workspace-root `AGENTS.md`
    /// and global rules from `$GROK_HOME/AGENTS.md` — never from
    /// `.grok/AGENTS.md`. Writing under the workspace root would clobber the
    /// repo's tracked file; writing under `.grok/` would be unread.
    fn agent_rules_destination(&self, _workspace: &Path, run_id: &str) -> PathBuf {
        grok_home_for_run(run_id)
            .unwrap_or_else(|_| grok_homes_root().join("unknown-run").join("grok-home"))
            .join(GROK_DESCRIPTOR.agent_rules_filename)
    }

    fn transcript_path_for_session(&self, raw: &serde_json::Value) -> Option<String> {
        // Grok stamps the absolute path to the session's ACP update stream
        // on every hook payload it emits — `transcriptPath`, pointing at
        // `$GROK_HOME/sessions/<pct-encoded-cwd>/<sid>/updates.jsonl`
        // (design §"Session, turn, and transcript identity"). Same key
        // rename ClaudeDriver's own field read is, per that section — no
        // glob, no derivation, no directory watch. Empty strings are
        // treated as missing, mirroring ClaudeDriver::transcript_path_for_session.
        //
        // `$GROK_HOME/sessions` is a symlink into Boss's durable store.
        // Record the durable target: the per-run home is reclaimed, and a
        // pointer through that link dies with it.
        let s = raw.get("transcriptPath")?.as_str()?;
        if s.is_empty() {
            None
        } else {
            Some(persistable_transcript_path(Path::new(s)).to_string_lossy().into_owned())
        }
    }

    fn transcript_session(&self) -> Option<Box<dyn TranscriptSessionNormalizer>> {
        // `tool_call` and `tool_call_update` arrive as separate ACP
        // records, joined only by `toolCallId` — GrokTranscriptSession
        // owns that per-tail correlation (see `grok/transcript.rs`).
        Some(Box::new(GrokTranscriptSession::default()))
    }

    fn transcript_containment_root(&self, run_id: &str) -> anyhow::Result<Option<PathBuf>> {
        let grok_home = grok_home_for_run(run_id)?;
        let sessions_path = grok_home.join("sessions");
        durable_transcript_containment_root(&sessions_path, TRANSCRIPT_DRIVER_SLUG, run_id)
    }

    fn normalize_transcript_entry(&self, raw: serde_json::Value) -> serde_json::Value {
        // Isolated single-record reshape for direct callers that do not
        // hold a `transcript_session()` tail. Each call starts a fresh,
        // empty correlation state, so an isolated `tool_call_update` never
        // finds its matching `tool_call` and normalises to a bare system
        // filler — the live-status tail instead calls `transcript_session()`
        // so the pairing survives across the whole tail.
        transcript::normalize_acp_update(raw)
    }

    fn extract_error_from_transcript(&self, _lines: &[serde_json::Value]) -> Option<String> {
        None
    }

    fn classify_error(&self, raw_output: &str) -> WorkerErrorClass {
        classify_grok_error(raw_output)
    }

    fn extract_provider_limit(&self, text: &str, now_epoch_s: i64) -> Option<crate::ProviderLimitSignal> {
        extract_grok_provider_limit(text, now_epoch_s)
    }

    /// Probe is typed pane input via tmux `send-keys` — Grok's interactive
    /// TUI reads stdin as the next user message, same as Claude's.
    fn probe(&self) -> ProbeDelivery {
        ProbeDelivery::PaneText
    }

    /// Interrupt is Esc delivered into the tmux pane with `send-keys Escape`
    /// — verified by the Q8 spike to cancel the in-flight turn while the
    /// process survives and accepts a subsequent turn. Esc-cancelled turns
    /// skip the `Stop` hook entirely (design G-7);
    /// [`Self::prepare_interrupt_recovery`] /
    /// [`Self::is_interrupt_recovery_turn_end`] close that gap (design T-12).
    fn interrupt(&self) -> InterruptDelivery {
        InterruptDelivery::PaneEsc
    }

    /// One Escape, confirmed through the interrupt-recovery observer rather
    /// than a `Stop` hook.
    ///
    /// Measured in `docs/investigations/ghostty-grok-pane-viability.md` Q8
    /// (`SPIKE_SCENARIO=esc_interrupt`, session telemetry committed under
    /// `ghosttykit_host/evidence/esc_interrupt/`): a single Esc at ~6s into a
    /// `sleep 45` tool call cancelled the turn with
    /// `cancellation_context.trigger = "esc"`, the process survived, and the
    /// immediately following probe landed (`redirect_kind:
    /// cancel_then_send`). That is exactly the gesture this plan encodes.
    ///
    /// The evidence is [`TurnEndEvidence::RecoveryObserver`] because a
    /// Grok turn cancelled this way **skips the `Stop` hook entirely** — the
    /// only record is `turn_ended`/`cancelled` in `events.jsonl`, which is
    /// what [`Self::prepare_interrupt_recovery`] /
    /// [`Self::is_interrupt_recovery_turn_end`] exist to read. The confirm
    /// window matches that observer's own
    /// [`crate::grok::turn_end_recovery::SETTLE_WINDOW`], so an attempt is
    /// never declared failed while the observer it depends on is still
    /// legitimately waiting.
    ///
    /// **Declared limitation:** Esc does not cancel when Grok's TUI is in
    /// fullscreen vim mode (xAI's own docs; Ctrl+C is the gesture there).
    /// Boss never enables vim mode for workers — [`crate::grok::home`] writes
    /// the worker's config with `vim_mode` off precisely so this plan holds —
    /// but if a worker ever ends up in that mode the interrupt will exhaust
    /// its attempts and fail loudly rather than silently typing into a
    /// running turn.
    fn interrupt_plan(&self) -> Option<InterruptPlan> {
        Some(InterruptPlan {
            gesture: InterruptGesture {
                key: "Escape",
                presses: 1,
                press_interval: Duration::from_millis(120),
            },
            confirm_window: turn_end_recovery::SETTLE_WINDOW,
            max_attempts: 2,
            turn_end_evidence: TurnEndEvidence::RecoveryObserver,
        })
    }

    /// Stop is `/quit` typed into the pane, then pane release — Grok has no
    /// documented signal-only graceful-quit path, but its interactive TUI
    /// accepts `/quit` as a full line and exits cleanly (Q8 spike).
    fn stop(&self) -> StopDelivery {
        StopDelivery::PaneCommand { command: "/quit" }
    }

    /// Reap is the universal SIGTERM→SIGKILL process-group ladder, which
    /// already covers tool child shells `run_terminal_command` spawns under
    /// the worker's process group — no Grok-specific reap behaviour is
    /// needed beyond the trait default.
    fn reap(&self) -> ReapDelivery {
        ReapDelivery::ProcessGroup
    }

    /// Pre-interrupt snapshot for T-12's turn-end recovery: resolves
    /// `GROK_HOME`, the stamped session id and workspace path, and the
    /// current length of `events.jsonl` (see `grok/turn_end_recovery.rs`).
    /// `None` when this run has no resolvable per-run state (never
    /// provisioned, or already torn down) — interrupt delivery itself is
    /// unaffected either way.
    fn prepare_interrupt_recovery(
        &self,
        run_id: &str,
        _claimed_session_id: Option<&str>,
    ) -> Option<InterruptRecoverySnapshot> {
        prepare_snapshot(run_id)
    }

    /// Recognise a cancelled-turn-end `events.jsonl` record — see
    /// `grok/turn_end_recovery.rs` for the exact match rule and its
    /// empirical grounding.
    fn is_interrupt_recovery_turn_end(&self, raw: &serde_json::Value) -> bool {
        is_cancelled_turn_end(raw)
    }

    // mid_turn_pane_input: intentionally NOT overridden. Trait default is
    // Rejects — the safe answer until mid-turn stdin consumption is proven
    // empirically for the interactive TUI (design G-10 / T-13). Structural
    // arguments that Grok "should" Buffer are not enough to flip the
    // default.

    /// Design T-18. The driver-neutral `BOSS_STRUCTURED_OUTPUT` /
    /// `BOSS_PR_URL_OUTPUT` env-file contract already applies to every
    /// worker — including Grok — unconditionally, from
    /// `core/src/runner/prompt.rs::structured_output_env_vars`, which calls
    /// [`default_structured_output_wiring`] directly rather than through
    /// this trait method. So the file contract needs no Grok-specific code;
    /// this override exists to record the evaluation of the native
    /// alternative rather than to change behaviour.
    ///
    /// `--json-schema <SCHEMA>` ("implies `--output-format json`") was
    /// evaluated and is **not** adopted. Evidence: `grok --help` documents
    /// `--output-format` itself as "Output format for headless mode"
    /// (default `plain`) — a headless-only concept. Probed live against a
    /// real pty (`grok 0.2.112`, `--json-schema <file> --no-alt-screen
    /// --always-approve --trust --cwd … --session-id … "<prompt>"`,
    /// isolated `GROK_HOME`): the flag combination parses and the TUI
    /// starts and renders normally — it is not rejected at the CLI-parse
    /// level. But nothing available to this driver-wiring task can drive a
    /// full turn to completion and read the rendered pane text to confirm
    /// the flag constrains output *there* rather than silently no-oping
    /// (or, worse, coercing the session toward a one-shot JSON-envelope
    /// render that would break the pane worker shape) — that needs the
    /// GhosttyKit AppKit harness the pane-viability spike used
    /// (`tools/boss/docs/investigations/ghostty-grok-pane-viability.md`
    /// Appendix A), out of scope here. Per T-18: "if it does not work,
    /// record the negative result... so a later pass does not
    /// re-investigate" — recorded. The env-file contract remains the sole
    /// `StructuredOutput` mechanism for Grok; do not wire `--json-schema`
    /// on the strength of it merely parsing.
    fn structured_output_wiring(
        &self,
        request: &StructuredOutputRequest<'_>,
    ) -> anyhow::Result<StructuredOutputArtifacts> {
        Ok(default_structured_output_wiring(request))
    }

    fn structured_output_fallback(&self, _kind: StructuredOutputKind, _text: &str) -> Vec<FallbackCandidate> {
        // No Grok-specific prose-scrape conventions yet. Empty Vec: primary
        // channel is the file contract (default structured_output_wiring).
        Vec::new()
    }
}

/// Extract the free text [`AgentDriver::pr_url_capture_feed`] feeds to the
/// shared PR-URL regex from a Grok Bash-shaped `tool_response` (post
/// `toolResult` → `tool_response` rename; see [`progress`]).
///
/// Prefers `output_for_prompt` — the `exit: N\n`-prefixed combined-output
/// string observed on the wire, the same text Grok's own prompt rendering
/// uses, so a PR URL printed by `gh pr create` / `cube pr create` lands in
/// it exactly as it would in a Claude `stdout` field. A present-but-empty
/// `output_for_prompt` is treated as absent so a genuinely empty capture
/// still tries the byte fallback rather than short-circuiting on `""`.
/// Falls back to a lossy UTF-8 decode of the raw `output` field (string or
/// byte array) on the chance a future toolResult shape omits
/// `output_for_prompt`, so this never regresses to silently scanning nothing.
/// Byte arrays must be 0..=255; out-of-range values are rejected rather than
/// wrapped (`300 as u8` → 44), matching transcript rendering. A bare-string
/// `tool_response` is handled first, mirroring
/// [`crate::default_pr_url_capture_feed`]'s own bare-string arm, so a future
/// Grok ingress that ever delivers free text instead of an object still
/// degrades gracefully instead of going dark.
fn grok_bash_output_text(tool_response: &Value) -> String {
    if let Some(text) = tool_response.as_str() {
        // Degrade the same way the default does if a future Grok ingress
        // ever delivers tool_response as free text instead of an object.
        return text.to_owned();
    }
    if let Some(text) = tool_response
        .get("output_for_prompt")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    {
        return text.to_owned();
    }
    tool_response
        .get("output")
        .and_then(decode_tool_utf8)
        .unwrap_or_default()
}

/// Decode a JSON string or a JSON array of bytes (each 0..=255) as UTF-8.
/// Values outside 0..=255 are not bytes — return None so callers keep the
/// original JSON instead of wrapping (`300 as u8` → 44). Empty strings and
/// empty arrays are absent, not `""`.
fn decode_tool_utf8(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return if text.is_empty() { None } else { Some(text.to_owned()) };
    }
    let bytes = value.as_array()?;
    if bytes.is_empty() {
        return None;
    }
    let mut raw = Vec::with_capacity(bytes.len());
    for n in bytes {
        let b = n.as_u64()?;
        if b > 255 {
            return None;
        }
        raw.push(b as u8);
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    if text.is_empty() { None } else { Some(text) }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests;
